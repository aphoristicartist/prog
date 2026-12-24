//! Run a shimmed tool, relaying every byte to where it would have gone while
//! keeping a bounded copy (#289).
//!
//! Three properties hold for the caller. Bytes are relayed unchanged and in
//! order. A stream that is a terminal stays one for the tool. The call ends
//! when the tool exits, even if a background process still holds the stream:
//! a small detached relay then keeps that process's output flowing.

use std::{
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    sync::{
        OnceLock,
        atomic::{AtomicI32, Ordering},
        mpsc,
    },
};

use crate::commands::run::{RunProcessResult, coalesce_run_chunks, empty_run_capture, exit_signal};
use crate::*;

/// Environment marker set for children of a capturing shim, so a shimmed tool
/// that invokes another shimmed tool passes straight through.
pub(crate) const SHIM_ACTIVE_ENV: &str = "PROG_SHIM_ACTIVE";

/// How long after the tool's exit its remaining children may still add to the
/// capture. A helper that is just finishing makes it; a server does not.
const BACKGROUND_GRACE: Duration = Duration::from_millis(500);
/// More than any pipe or terminal buffer holds, so everything written before
/// the exit is always read, however slowly the caller reads.
const MAX_BUFFERED_AT_EXIT: usize = 2 * 1024 * 1024;
/// How often the tool's terminal is given the size of the real one.
const RESIZE_CHECK: Duration = Duration::from_millis(50);

static CHILD: AtomicI32 = AtomicI32::new(0);
/// The controlling terminal, or -1.
static TERMINAL: AtomicI32 = AtomicI32::new(-1);

/// Hand a signal aimed at the shim to the tool. Ctrl-C and Ctrl-\ are left
/// out: the terminal sends them to the whole process group, tool included,
/// and to many test runners a second interrupt means "abort without cleanup".
extern "C" fn forward_signal_to_child(
    signal: libc::c_int,
    info: *mut libc::siginfo_t,
    _context: *mut libc::c_void,
) {
    let child = CHILD.load(Ordering::SeqCst);
    // SAFETY: the kernel passes a valid siginfo, and only async-signal-safe
    // functions are called.
    unsafe {
        let typed = matches!(signal, libc::SIGINT | libc::SIGQUIT) && sent_by_terminal(&*info);
        if child > 0 && !typed {
            libc::kill(child, signal);
        }
    }
}

#[cfg(target_os = "linux")]
fn sent_by_terminal(info: &libc::siginfo_t) -> bool {
    info.si_code == libc::SI_KERNEL
}

/// macOS does not mark the terminal's own signals, so any interrupt that
/// arrives while this group is in the foreground is taken to be one.
#[cfg(not(target_os = "linux"))]
fn sent_by_terminal(_info: &libc::siginfo_t) -> bool {
    let terminal = TERMINAL.load(Ordering::SeqCst);
    // SAFETY: both functions are async-signal-safe and take no pointers.
    terminal >= 0 && unsafe { libc::tcgetpgrp(terminal) == libc::getpgrp() }
}

/// Forward every signal a caller may use to stop or poke the tool, now that
/// the tool has started with the dispositions the shim itself inherited.
fn forward_signals() {
    // SAFETY: a constant path, and dispositions with a valid handler.
    unsafe {
        let terminal = libc::open(c"/dev/tty".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        TERMINAL.store(terminal, Ordering::SeqCst);
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = forward_signal_to_child
            as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
            as libc::sighandler_t;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        for signal in [
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGUSR1,
            libc::SIGUSR2,
            libc::SIGALRM,
        ] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Whether file descriptors 1 and 2 refer to the same open file (the caller
/// wrote `2>&1`, or both go to one pipe or terminal). The child then gets one
/// shared channel so stdout/stderr interleaving is exactly what it would have
/// been.
fn stdout_and_stderr_share_target() -> bool {
    // SAFETY: fstat writes into a zeroed, correctly sized stat buffer.
    unsafe {
        let mut out: libc::stat = std::mem::zeroed();
        let mut err: libc::stat = std::mem::zeroed();
        libc::fstat(1, &mut out) == 0
            && libc::fstat(2, &mut err) == 0
            && out.st_dev == err.st_dev
            && out.st_ino == err.st_ino
    }
}

/// What the tool writes to in place of descriptor `sink`.
struct Channel {
    stream: &'static str,
    reader: OwnedFd,
    writer: OwnedFd,
    sink: RawFd,
    cap: usize,
    terminal: bool,
}

impl Channel {
    fn open(stream: &'static str, sink: RawFd, cap: usize) -> io::Result<Self> {
        let terminal = open_terminal_like(sink);
        let is_terminal = terminal.is_some();
        let (reader, writer) = match terminal {
            Some(pair) => pair,
            None => {
                let (reader, writer) = io::pipe()?;
                (reader.into(), writer.into())
            }
        };
        Ok(Self {
            stream,
            reader,
            writer,
            sink,
            cap,
            terminal: is_terminal,
        })
    }
}

/// A pseudo-terminal with the size and settings of the terminal on `fd`.
/// `None` when `fd` is not a terminal or none can be opened.
fn open_terminal_like(fd: RawFd) -> Option<(OwnedFd, OwnedFd)> {
    // SAFETY: every pointer refers to a live, correctly typed local, and the
    // descriptors returned by openpty are owned by nothing else.
    unsafe {
        let mut settings: libc::termios = std::mem::zeroed();
        if libc::isatty(fd) != 1 || libc::tcgetattr(fd, &mut settings) != 0 {
            return None;
        }
        // The real terminal already turns "\n" into "\r\n".
        settings.c_oflag &= !libc::OPOST;
        let mut size: libc::winsize = std::mem::zeroed();
        libc::ioctl(fd, libc::TIOCGWINSZ, &mut size);
        let (mut master, mut slave) = (-1, -1);
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            // `*mut` on macOS and `*const` on Linux; a raw pointer fits both.
            &raw mut settings,
            &raw mut size,
        ) != 0
        {
            return None;
        }
        let pair = (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave));
        for fd in [master, slave] {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                return None;
            }
        }
        Some(pair)
    }
}

/// Give the tool's terminal the size of the real one after a resize. The
/// kernel announced the resize to the whole process group before the new size
/// could be read here, so it is announced once more.
fn copy_window_size(from: RawFd, to: RawFd) {
    // SAFETY: the ioctls read or write one correctly typed winsize.
    unsafe {
        let mut wanted: libc::winsize = std::mem::zeroed();
        let mut current: libc::winsize = std::mem::zeroed();
        if libc::ioctl(from, libc::TIOCGWINSZ, &mut wanted) == 0
            && libc::ioctl(to, libc::TIOCGWINSZ, &mut current) == 0
            && (wanted.ws_row, wanted.ws_col) != (current.ws_row, current.ws_col)
            && libc::ioctl(to, libc::TIOCSWINSZ, &wanted) == 0
        {
            libc::kill(0, libc::SIGWINCH);
        }
    }
}

/// Wait up to `timeout_ms` (forever if negative) until `fd` can be read or
/// written, has reached its end, or failed.
fn ready(fd: RawFd, events: libc::c_short, timeout_ms: libc::c_int) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut poll, 1, timeout_ms) };
        if ready >= 0 || !interrupted() {
            return ready > 0;
        }
    }
}

/// Write all of `bytes`. The caller may have made `fd` non-blocking (Node
/// does for its children's pipes): a full pipe then means a slow reader.
/// Async-signal-safe.
fn write_fully(fd: RawFd, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        // SAFETY: the pointer and length describe `bytes`.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written >= 0 {
            bytes = &bytes[written as usize..];
        } else if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
            ready(fd, libc::POLLOUT, -1);
        } else if !interrupted() {
            return false;
        }
    }
    true
}

/// Run `program` with the exact authored arguments, relaying every byte to the
/// destination it would have reached without prog, and keep a bounded copy.
///
/// Nothing is added to or removed from the relayed streams, the exit status is
/// reported unchanged, and prog imposes no deadline (the harness owns it). If
/// the downstream reader goes away (`| head`), that stream's pipe is closed so
/// the child observes the same broken pipe it would have, and the capture is
/// marked incomplete. It is also incomplete when a background process still
/// held a stream after the tool exited.
pub(crate) fn capture_passthrough(
    program: &Path,
    arg0: &std::ffi::OsStr,
    argv: &[std::ffi::OsString],
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
) -> RunProcessResult {
    let mut command = std::process::Command::new(program);
    // argv[0] is chosen by the caller (`shim_arg0`): multi-call proxies
    // (rustup's `cargo`) dispatch on it, and Python finds its venv from it.
    command
        .arg0(arg0)
        .args(&argv[1..])
        .stdin(Stdio::inherit())
        .env(SHIM_ACTIVE_ENV, "1");
    let started = (|| -> io::Result<_> {
        let mut channels = Vec::new();
        if stdout_and_stderr_share_target() {
            let cap = max_stdout_bytes.saturating_add(max_stderr_bytes);
            let channel = Channel::open("stdout", 1, cap)?;
            command
                .stdout(channel.writer.try_clone()?)
                .stderr(channel.writer.try_clone()?);
            channels.push(channel);
        } else {
            let stdout = Channel::open("stdout", 1, max_stdout_bytes)?;
            let stderr = Channel::open("stderr", 2, max_stderr_bytes)?;
            command
                .stdout(stdout.writer.try_clone()?)
                .stderr(stderr.writer.try_clone()?);
            channels.extend([stdout, stderr]);
        }
        Ok((command.spawn()?, channels))
    })();
    // Release the command's copies of the write ends, or a relay would never
    // see end-of-file.
    drop(command);
    let (mut child, channels) = match started {
        Ok(started) => started,
        Err(error) => {
            return RunProcessResult {
                stdout: empty_run_capture("stdout"),
                stderr: empty_run_capture("stderr"),
                combined: Vec::new(),
                status: RunProcessStatus::SpawnError(error.to_string()),
            };
        }
    };
    CHILD.store(child.id() as i32, Ordering::SeqCst);
    forward_signals();

    let (chunks, received) = mpsc::channel::<RunChunk>();
    let exited = OnceLock::new();
    let (status, relayed) = std::thread::scope(|scope| {
        let relays = channels
            .into_iter()
            .map(|channel| {
                let (chunks, exited) = (chunks.clone(), &exited);
                scope.spawn(move || relay(channel, &chunks, exited))
            })
            .collect::<Vec<_>>();
        let status = child.wait();
        let _ = exited.set(Instant::now());
        CHILD.store(0, Ordering::SeqCst);
        let relayed = relays
            .into_iter()
            .filter_map(|relay| relay.join().ok())
            .collect::<Vec<_>>();
        (status, relayed)
    });
    drop(chunks);

    let mut stdout = empty_run_capture("stdout");
    let mut stderr = empty_run_capture("stderr");
    let mut held = Vec::new();
    for (capture, open) in relayed {
        held.extend(open);
        match capture.stream {
            "stderr" => stderr = capture,
            _ => stdout = capture,
        }
    }
    hand_over(held);
    RunProcessResult {
        stdout,
        stderr,
        combined: coalesce_run_chunks(received.into_iter().collect()),
        status: match status {
            Ok(status) => RunProcessStatus::Exited {
                success: status.success(),
                code: status.code(),
                signal: exit_signal(&status),
            },
            Err(error) => RunProcessStatus::SpawnError(error.to_string()),
        },
    }
}

/// Copy one channel to its destination until end-of-file, keeping up to its
/// cap. Returns the channel's read end and destination when a background
/// process still holds it after the tool's exit.
fn relay(
    channel: Channel,
    chunks: &mpsc::Sender<RunChunk>,
    exited: &OnceLock<Instant>,
) -> (RunCapture, Option<(OwnedFd, RawFd)>) {
    let Channel {
        stream,
        reader,
        writer,
        sink: sink_fd,
        cap,
        terminal,
    } = channel;
    // Some systems discard a terminal's unread output once its last writer
    // closes, so keep one writer until the tool has exited and is drained.
    let mut writer = terminal.then_some(writer);
    let mut reader = File::from(reader);
    let mut capture = empty_run_capture(stream);
    let mut after_exit = 0usize;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut size_checked = Instant::now();
    loop {
        if terminal && size_checked.elapsed() >= RESIZE_CHECK {
            copy_window_size(sink_fd, reader.as_raw_fd());
            size_checked = Instant::now();
        }
        let exit = exited.get();
        let overdue = exit.is_some_and(|at| at.elapsed() >= BACKGROUND_GRACE);
        let wait = match (overdue, exit) {
            (true, _) => 0,
            (false, Some(_)) => 5,
            (false, None) => 50,
        };
        if !ready(reader.as_raw_fd(), libc::POLLIN, wait) {
            if overdue && writer.is_none() {
                capture.lose(CaptureGap::BackgroundProcess);
                return (capture, Some((reader.into(), sink_fd)));
            }
            if exit.is_some() {
                writer = None;
            }
            continue;
        }
        if overdue && after_exit > MAX_BUFFERED_AT_EXIT {
            capture.lose(CaptureGap::BackgroundProcess);
            return (capture, Some((reader.into(), sink_fd)));
        }
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // How Linux reports that a terminal's last writer closed.
            Err(error) if terminal && error.raw_os_error() == Some(libc::EIO) => break,
            Err(_) => {
                capture.lose(CaptureGap::ReadError);
                break;
            }
        };
        if exit.is_some() {
            after_exit = after_exit.saturating_add(read);
        }
        capture.total_bytes = capture.total_bytes.saturating_add(read);
        let chunk = &buffer[..read];
        if !write_fully(sink_fd, chunk) {
            // Downstream closed: stop reading so the child sees the broken
            // pipe it would have seen directly.
            capture.lose(CaptureGap::DownstreamClosed);
            break;
        }
        let stored = read.min(cap.saturating_sub(capture.bytes.len()));
        if stored > 0 {
            capture.bytes.extend_from_slice(&chunk[..stored]);
            let _ = chunks.send(RunChunk {
                stream,
                bytes: chunk[..stored].to_vec(),
            });
        }
        capture.truncated |= stored < read;
    }
    (capture, None)
}

/// Leave one small process per channel that a background process still holds,
/// relaying its output exactly as before. Without it, that process would lose
/// its stdout, and be killed by its next write, the moment the shim exits.
fn hand_over(held: Vec<(OwnedFd, RawFd)>) {
    for (index, (reader, sink)) in held.iter().enumerate() {
        // SAFETY: the forked child only calls async-signal-safe functions
        // (close, read, write, poll, _exit) on descriptors it inherited, and
        // never returns.
        unsafe {
            if libc::fork() != 0 {
                continue;
            }
            for fd in 0..3 {
                if fd != *sink {
                    libc::close(fd);
                }
            }
            for (other, (reader, _)) in held.iter().enumerate() {
                if other != index {
                    libc::close(reader.as_raw_fd());
                }
            }
            let mut buffer = [0u8; 16 * 1024];
            loop {
                let read = libc::read(reader.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len());
                if read < 0 && interrupted() {
                    continue;
                }
                if read <= 0 || !write_fully(*sink, &buffer[..read as usize]) {
                    libc::_exit(0);
                }
            }
        }
    }
}

fn interrupted() -> bool {
    io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
}
