//! The stdio side of an MCP connection: the server process, its message pipes,
//! and what is known about it once something goes wrong.

use std::{
    io,
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use prog_core::{CoreError, Result};
use rmcp::{
    RoleClient,
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{Transport, async_rw::AsyncRwTransport},
};
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncRead, BufReader, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};

use super::{
    McpSource,
    stderr::{Capture, StderrDrain, StderrStopReason, excerpt},
    tasks::{mentions_task, rename_task_fields},
};
use crate::{
    execution_context::ExecutionContext,
    process::{OwnedProcessGroup, configure_capture_process},
};

/// How long a server may take to exit after its input closed.
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// How long to wait for a process that already closed its output. Its exit
/// status and last diagnostics are normally available at once.
const CRASH_GRACE: Duration = Duration::from_millis(250);

/// The server process. The transport and `ServerProcess` share it, because a
/// server can die before the transport ever reads from it.
struct ServerChild {
    child: Child,
    /// prog ended it, so its exit status says nothing about the server.
    killed: bool,
}

impl ServerChild {
    async fn exited(&mut self, wait: Duration) -> Option<ExitStatus> {
        tokio::time::timeout(wait, self.child.wait())
            .await
            .ok()?
            .ok()
    }
}

/// What outlives the transport: diagnostics, the process group, and the
/// process itself.
pub(super) struct ServerProcess {
    stderr: Option<StderrDrain>,
    group: OwnedProcessGroup,
    child: Arc<Mutex<ServerChild>>,
}

pub(super) fn spawn(
    source: &McpSource,
    operation: &str,
    context: &ExecutionContext,
) -> Result<(StdioTransport, ServerProcess)> {
    let transport_error = |message: String| CoreError::McpTransport {
        operation: operation.to_string(),
        message,
    };
    let mut command = Command::new(&source.command);
    context.configure(&mut command);
    command
        .args(&source.args)
        .envs(&source.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_capture_process(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| transport_error(error.to_string()))?;
    let group = OwnedProcessGroup::new(child.id());
    let stderr = child
        .stderr
        .take()
        .map(|stderr| StderrDrain::spawn(stderr, source.max_stderr_bytes));
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(transport_error("server pipes are unavailable".to_string()));
    };
    let child = Arc::new(Mutex::new(ServerChild {
        child,
        killed: false,
    }));
    let limit = source.max_message_bytes.max(1);
    Ok((
        StdioTransport {
            child: Arc::clone(&child),
            pipes: AsyncRwTransport::new(TaskFieldReader::new(stdout, limit), stdin)
                .with_max_line_length(limit),
        },
        ServerProcess {
            stderr,
            group,
            child,
        },
    ))
}

impl ServerProcess {
    /// Collect diagnostics after the connection closed. `interrupted` names why
    /// shutdown itself did not finish.
    pub(super) async fn finish(
        &mut self,
        wait: Duration,
        interrupted: Option<StderrStopReason>,
    ) -> Capture {
        let capture = match self.stderr.as_mut() {
            Some(stderr) => match interrupted {
                None => stderr.finish(wait, StderrStopReason::Timeout).await,
                Some(reason) => stderr.finish(Duration::ZERO, reason).await,
            },
            None => Capture::default(),
        };
        // Stop the reader before terminating the group: EOF caused by cleanup
        // must not turn interrupted diagnostics into a complete capture.
        if interrupted.is_none() && capture.complete() {
            self.group.disarm();
        } else {
            self.group.terminate();
        }
        capture
    }

    /// Say what the server itself reported about a broken connection, then stop
    /// whatever is left of it.
    pub(super) async fn describe_failure(&mut self, message: &str) -> String {
        let capture = match self.stderr.as_mut() {
            Some(stderr) => stderr.finish(CRASH_GRACE, StderrStopReason::Timeout).await,
            None => Capture::default(),
        };
        // Ask before terminating the group, or the status would be prog's own.
        let exit = tokio::time::timeout(CRASH_GRACE * 2, async {
            let mut server = self.child.lock().await;
            if server.killed {
                return None;
            }
            server.exited(CRASH_GRACE).await
        })
        .await
        .ok()
        .flatten();
        self.group.terminate();
        let exit = exit
            .map(|status| format!("; the server process ended with {status}"))
            .unwrap_or_default();
        let stderr = excerpt(&capture)
            .map(|text| format!("; server stderr: {text}"))
            .unwrap_or_default();
        format!("{message}{exit}{stderr}")
    }
}

pub(super) struct StdioTransport {
    child: Arc<Mutex<ServerChild>>,
    pipes: AsyncRwTransport<RoleClient, TaskFieldReader<ChildStdout>, ChildStdin>,
}

impl Transport<RoleClient> for StdioTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        self.pipes.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        self.pipes.receive().await
    }

    async fn close(&mut self) -> io::Result<()> {
        let closed = self.pipes.close().await;
        let mut server = self.child.lock().await;
        if server.exited(EXIT_GRACE).await.is_none() {
            server.killed = true;
            server.child.kill().await?;
        }
        closed
    }
}

/// Passes server output through unchanged, except for the two task fields
/// `rename_task_fields` explains.
struct TaskFieldReader<R> {
    inner: BufReader<R>,
    line: Vec<u8>,
    /// Bytes of `line` already handed out, once the line is complete.
    sent: usize,
    ready: bool,
    /// The current line exceeded `limit` and is streamed as it arrives; the
    /// transport above enforces the limit.
    oversized: bool,
    limit: usize,
}

impl<R: AsyncRead> TaskFieldReader<R> {
    fn new(inner: R, limit: usize) -> Self {
        Self {
            inner: BufReader::new(inner),
            line: Vec::new(),
            sent: 0,
            ready: false,
            oversized: false,
            limit,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for TaskFieldReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while !this.ready {
            let available = ready!(Pin::new(&mut this.inner).poll_fill_buf(cx))?;
            if available.is_empty() {
                if this.line.is_empty() {
                    return Poll::Ready(Ok(()));
                }
                this.ready = true;
                break;
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let take = newline.map_or(available.len(), |index| index + 1);
            this.line.extend_from_slice(&available[..take]);
            Pin::new(&mut this.inner).consume(take);
            if newline.is_some() {
                if !this.oversized {
                    translate_line(&mut this.line);
                }
                this.oversized = false;
                this.ready = true;
            } else if this.line.len() > this.limit {
                this.oversized = true;
                this.ready = true;
            }
        }
        let take = output.remaining().min(this.line.len() - this.sent);
        output.put_slice(&this.line[this.sent..this.sent + take]);
        this.sent += take;
        if this.sent == this.line.len() {
            this.line.clear();
            this.sent = 0;
            this.ready = false;
        }
        Poll::Ready(Ok(()))
    }
}

fn translate_line(line: &mut Vec<u8>) {
    if !mentions_task(line) {
        return;
    }
    if let Ok(mut message) = serde_json::from_slice::<Value>(line)
        && rename_task_fields(&mut message)
        && let Ok(mut translated) = serde_json::to_vec(&message)
    {
        translated.push(b'\n');
        *line = translated;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn a_server_that_died_before_the_first_message_still_names_its_exit_status() {
        let source: McpSource = serde_json::from_value(json!({
            "id": "early",
            "command": "sh",
            "args": ["-c", "echo no config >&2; exit 7"],
        }))
        .unwrap();
        let context = ExecutionContext::inherit(None).unwrap();
        let (transport, mut process) = spawn(&source, "discover", &context).unwrap();
        // A write to a dead server fails, and then nothing is ever read.
        drop(transport);
        let message = process.describe_failure("broken pipe").await;
        assert!(message.contains("exit status: 7"), "{message}");
        assert!(message.contains("no config"), "{message}");
    }

    async fn read(input: &[u8], limit: usize) -> Vec<u8> {
        let mut output = Vec::new();
        TaskFieldReader::new(input, limit)
            .read_to_end(&mut output)
            .await
            .unwrap();
        output
    }

    #[tokio::test]
    async fn only_task_snapshots_are_rewritten() {
        let task = json!({"id": 1, "result": {"taskId": "t", "status": "working", "ttl": 5, "pollInterval": 7}});
        let translated: Value =
            serde_json::from_slice(&read(format!("{task}\n").as_bytes(), 1 << 20).await).unwrap();
        assert_eq!(
            translated["result"],
            json!({"taskId": "t", "status": "working", "ttlMs": 5, "pollIntervalMs": 7})
        );

        // Tool content that merely mentions a task keeps every byte.
        for untouched in [
            r#"{"id":1, "result":{"structuredContent":{"taskId":"t","status":"x","ttl":5}}}"#,
            r#"{"id":1,"result":{"taskId":"t","ttl":5}}"#,
            r#"{"taskId":"t","status":"x","ttl":5}"#,
            "not json \"taskId\"",
        ] {
            let input = format!("{untouched}\n");
            assert_eq!(read(input.as_bytes(), 1 << 20).await, input.as_bytes());
        }
    }

    #[tokio::test]
    async fn long_lines_missing_newlines_and_empty_input_pass_through() {
        let long = format!("{}\nshort\n", "x".repeat(100_000));
        for limit in [10, 99_999, 1 << 20] {
            assert_eq!(read(long.as_bytes(), limit).await, long.as_bytes());
        }
        assert_eq!(read(b"no newline", 1 << 20).await, b"no newline");
        assert_eq!(read(b"", 1 << 20).await, b"");
    }
}
