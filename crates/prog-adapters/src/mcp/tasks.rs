//! The experimental task messages of MCP 2025-11-25.
//!
//! rmcp 3 models only the later tasks extension, which has no `tasks/result`
//! and renames two fields. Servers that offer `capabilities.tasks` speak the
//! 2025-11-25 form, so these messages are sent and decoded here.

use prog_core::{CoreError, Result};
use rmcp::model::{
    CallToolResult, ClientRequest, CustomRequest, JsonObject, ServerPeerInfo, ServerResult,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{McpTask, McpTaskStatus};

/// Advertised on every connection: a prerequisite for a later, explicit task
/// command. Nothing in the synchronous path adds task fields, polls, or
/// cancels.
pub(super) fn client_capability() -> Value {
    json!({"requests": {"tools": {"call": {}}}, "list": {}, "cancel": {}})
}

#[derive(Clone, Copy)]
pub(super) enum TaskAction {
    CallTool,
    Get,
    Cancel,
}

pub(super) fn require_capability(
    server: Option<&ServerPeerInfo>,
    operation: &str,
    action: TaskAction,
) -> Result<()> {
    let refuse = |reason: &str| {
        Err(CoreError::BadArgs {
            operation: operation.to_string(),
            reason: reason.to_string(),
        })
    };
    let Some(tasks) = server.and_then(|info| info.capabilities.extra.get("tasks")) else {
        return refuse("MCP peer did not negotiate the Tasks extension");
    };
    let supported = match action {
        TaskAction::CallTool => tasks.pointer("/requests/tools/call").is_some(),
        TaskAction::Get => true,
        TaskAction::Cancel => tasks.get("cancel").is_some(),
    };
    if supported {
        Ok(())
    } else {
        refuse("MCP peer did not negotiate support for this task action")
    }
}

pub(super) fn start_request(
    tool: &str,
    args: &Map<String, Value>,
    ttl_ms: Option<u64>,
) -> ClientRequest {
    let mut task = JsonObject::new();
    if let Some(ttl) = ttl_ms {
        task.insert("ttl".to_string(), json!(ttl));
    }
    request(
        "tools/call",
        json!({"name": tool, "arguments": args, "task": task}),
    )
}

pub(super) fn task_request(method: &str, task_id: &str) -> ClientRequest {
    request(method, json!({"taskId": task_id}))
}

fn request(method: &str, params: Value) -> ClientRequest {
    ClientRequest::CustomRequest(CustomRequest::new(method, Some(params)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTask {
    task_id: String,
    status: McpTaskStatus,
    #[serde(default)]
    status_message: Option<String>,
    created_at: String,
    last_updated_at: String,
    #[serde(default, alias = "ttl")]
    ttl_ms: Option<u64>,
    #[serde(default, alias = "pollInterval")]
    poll_interval_ms: Option<u64>,
}

/// Decode a task snapshot from whichever result variant rmcp chose for it.
pub(super) fn decode_task(operation: &str, result: &ServerResult) -> Result<McpTask> {
    let value = serde_json::to_value(result)?;
    let task: WireTask = serde_json::from_value(value.get("task").unwrap_or(&value).clone())
        .map_err(|_| unexpected_response(operation))?;
    Ok(McpTask {
        task_id: task.task_id,
        status: task.status,
        status_message: task.status_message,
        created_at: task.created_at,
        last_updated_at: task.last_updated_at,
        ttl_ms: task.ttl_ms,
        poll_interval_ms: task.poll_interval_ms,
    })
}

pub(super) fn decode_tool_result(operation: &str, result: ServerResult) -> Result<CallToolResult> {
    match result {
        ServerResult::CallToolResult(result) => Ok(result),
        // Other valid task payloads land in rmcp's open catch-all; accept them
        // only when they really are a tools/call result.
        ServerResult::CustomResult(result) => {
            serde_json::from_value(result.0).map_err(|error| CoreError::McpProtocol {
                operation: operation.to_string(),
                message: "task result was not a tools/call result".to_string(),
                preview: json!({"error": error.to_string()}),
            })
        }
        _ => Err(unexpected_response(operation)),
    }
}

fn unexpected_response(operation: &str) -> CoreError {
    CoreError::McpProtocol {
        operation: operation.to_string(),
        message: "MCP server returned an unexpected task response".to_string(),
        preview: Value::Null,
    }
}

/// rmcp decodes a bare task snapshot with the later field names and drops
/// `ttl` and `pollInterval`. Rename them in the raw message first, so the
/// server's retention and polling hints survive. Returns whether anything
/// changed.
pub(super) fn rename_task_fields(message: &mut Value) -> bool {
    let Some(task) = message.get_mut("result").and_then(Value::as_object_mut) else {
        return false;
    };
    if !(task.get("taskId").is_some_and(Value::is_string)
        && task.get("status").is_some_and(Value::is_string))
    {
        return false;
    }
    let mut changed = false;
    for (from, to) in [("ttl", "ttlMs"), ("pollInterval", "pollIntervalMs")] {
        if !task.contains_key(to)
            && let Some(value) = task.remove(from)
        {
            task.insert(to.to_string(), value);
            changed = true;
        }
    }
    changed
}

/// Whether raw message bytes could hold a task snapshot at all.
pub(super) fn mentions_task(message: &[u8]) -> bool {
    const FIELD: &[u8] = b"\"taskId\"";
    message.windows(FIELD.len()).any(|window| window == FIELD)
}
