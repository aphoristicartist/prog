//! Claude Code hook adapter (#290): one tested entry point for the plugin's
//! `SessionStart`, `PostToolUse`, `PostToolUseFailure`, and `Stop` hooks.
//!
//! It never modifies a tool's output. It activates PATH shims, injects the
//! compact receipt of new captures as `additionalContext`, and, only when the
//! user enables it, blocks the end of a turn once while this session's newest
//! test run is failing, unproven, or older than the files it tested, or its
//! newest build or lint run is failing. It never blocks on missing evidence,
//! and stands aside when the final message already says verification is open.
//!
//! Every unexpected condition fails open: no output, exit 0.

use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
};

use crate::commands::{
    envelope::{CAPTURED_FOR, HARNESS_SESSION_ENV},
    final_message, harness_log,
    receipt::{Baseline, comparison_baseline, receipt_report},
    shell_words::simple_commands,
    shim::{
        PENDING_RECEIPTS_DIR, default_shim_dir, is_executable, is_generated_shim,
        project_store_dir, refresh_default_shims, resolve_real_tool, shim_env,
    },
};
use crate::*;
use prog_core::{ReceiptSubject, ReceiptVerdict, TestPopulation, build_receipt};

const MAX_HOOK_INPUT_BYTES: u64 = 1024 * 1024;
const SESSIONS_DIR: &str = "claude-sessions";

/// Run one Claude Code hook event read from stdin. Returns the JSON to print,
/// if any.
pub(crate) fn claude_code_hook(input: &str) -> Option<Value> {
    host_hook(input, Host::ClaudeCode)
}

/// Run one Codex hook event read from stdin (#304). Codex speaks the same
/// event model and JSON shape; it has no `CLAUDE_ENV_FILE`, so the `prog harness
/// codex` launcher, not SessionStart, puts the shims on `PATH`.
pub(crate) fn codex_hook(input: &str) -> Option<Value> {
    host_hook(input, Host::Codex)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Host {
    ClaudeCode,
    Codex,
}

impl Host {
    fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
        }
    }

    fn agent(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude",
            Self::Codex => "Codex",
        }
    }
}

fn host_hook(input: &str, host: Host) -> Option<Value> {
    let input: Value = serde_json::from_str(input).ok()?;
    let event = input.get("hook_event_name")?.as_str()?;
    let project = match host {
        Host::ClaudeCode => std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from),
        Host::Codex => None,
    }
    .or_else(|| input.get("cwd").and_then(Value::as_str).map(PathBuf::from))?;
    // An explicit PROG_DIR wins; otherwise each project gets a store outside
    // its tree so captures never count as workspace changes.
    let explicit_store = std::env::var_os("PROG_DIR").filter(|dir| !dir.is_empty());
    let store_dir = explicit_store
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| project_store_dir(&project));
    match event {
        "SessionStart" => {
            session_start(&input, &project, &store_dir, explicit_store.is_some(), host);
            None
        }
        "PostToolUse" | "PostToolUseFailure" if input["tool_name"] == "Bash" => {
            post_tool_use(&input, &project, &store_dir, host).map(|text| {
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": event,
                        "additionalContext": text,
                    }
                })
            })
        }
        "Stop" => stop_event(&input, &store_dir, host),
        _ => None,
    }
}

pub(crate) fn read_hook_input() -> String {
    let mut input = String::new();
    let _ = std::io::stdin()
        .take(MAX_HOOK_INPUT_BYTES)
        .read_to_string(&mut input);
    input
}

fn session_start(
    input: &Value,
    project: &Path,
    store_dir: &Path,
    explicit_store: bool,
    host: Host,
) {
    let shims = default_shim_dir();
    if refresh_default_shims(&shims).is_err() {
        return;
    }
    let session = input
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|session| is_safe_name(session));
    let sessions = store_dir.join(SESSIONS_DIR);
    if let Some(env_file) = std::env::var_os("CLAUDE_ENV_FILE").filter(|_| host == Host::ClaudeCode)
    {
        let env = shim_env(&ShimEnvArgs {
            dir: Some(shims),
            // Keep a user's explicit PROG_DIR; otherwise point shims at the
            // per-project store.
            project: (!explicit_store).then(|| project.to_path_buf()),
            shell: true,
        });
        if let Some(exports) = env["exports"].as_str()
            && let Ok(mut file) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(env_file)
        {
            let mut exports = exports.to_string();
            // Captured runs name their session, so that this session's stop
            // gate does not judge another one's.
            if let Some(session) = session {
                exports.push_str(&format!("export {HARNESS_SESSION_ENV}={session}\n"));
            }
            // Claude reads prog's responses; scripts that need the full
            // contract can still pass `--format full`. A user's choice wins.
            if std::env::var_os("PROG_FORMAT").is_none() {
                exports.push_str("export PROG_FORMAT=compact\n");
            }
            if file.write_all(exports.as_bytes()).is_ok()
                && let Some(session) = session
                && fs::create_dir_all(&sessions).is_ok()
            {
                let _ = fs::write(sessions.join(format!("{session}{EXPORTED_SUFFIX}")), "");
            }
        }
    }
    // Resume and compaction start the same session again. Keep the first
    // start, or test runs from before a compaction would escape the gate.
    if let Some(session) = session
        && fs::create_dir_all(&sessions).is_ok()
        && let Ok(mut marker) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(sessions.join(session))
    {
        // The workspace as the session found it lets the stop gate tell
        // "nothing to test" from "changed files, never tested".
        let workspace = prog_core::capture_workspace(project);
        let marker_value = json!({
            "started_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            "workspace": workspace.applicable.then_some(workspace),
        });
        let _ = marker.write_all(marker_value.to_string().as_bytes());
    }
}

/// Receipts for runs the shims captured during this tool call, or a notice
/// that a test command ran without a capture. Logged either way.
fn post_tool_use(input: &Value, project: &Path, store_dir: &Path, host: Host) -> Option<String> {
    let receipts = pending_receipts(store_dir);
    let session = input
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|session| is_safe_name(session));
    let command = input
        .pointer("/tool_input/command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Claude Code can run more than one hook for one tool call (PostToolUse
    // and PostToolUseFailure); the first consumes the receipts, and the
    // others must not then report the command as uncaptured.
    let sibling =
        session.is_some_and(|session| repeated_tool_call(store_dir, session, input, command));
    let shims_active = session.is_some_and(|session| exported(store_dir, session))
        // A launcher put them on the `PATH` that this process shares with
        // the shell.
        || std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|entry| entry == default_shim_dir())
        });
    let mut tests = test_commands(
        command,
        &[input["cwd"].as_str().map_or(project, Path::new), project],
        shims_active,
    );
    if let Some(receipts) = &receipts {
        remember_others_captures(store_dir, &receipts.routes, &tests);
    }
    let background = runs_in_background(input);
    // The run that no shim could see says most about what is missing.
    tests.sort_by_key(|test| !test.unseen);
    let uncaptured = tests
        .into_iter()
        .next()
        .filter(|_| receipts.is_none() && !sibling)
        .filter(|test| background || test.by_path || !reported_elsewhere(store_dir, &test.route));
    if uncaptured.as_ref().is_some_and(|test| test.unseen) {
        if shims_active {
            // A tool installed during the session has no shim yet.
            let _ = refresh_default_shims(&default_shim_dir());
        }
        // Lets the stop gate tell that its newest captured run is not the
        // newest test run. A run that has only started, or a line that
        // failed, is no sign of a newer pass.
        let finished = input["hook_event_name"] == "PostToolUse"
            && !background
            && input.pointer("/tool_response/interrupted") != Some(&Value::Bool(true));
        let sessions = store_dir.join(SESSIONS_DIR);
        if let Some(session) = session.filter(|_| finished)
            && fs::create_dir_all(&sessions).is_ok()
        {
            let _ = fs::write(
                sessions.join(format!("{session}{UNCAPTURED_SUFFIX}")),
                Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            );
        }
    }
    // Only test-relevant tool calls are logged, which keeps the log small.
    if receipts.is_some() || uncaptured.is_some() {
        harness_log::append(
            store_dir,
            host.name(),
            "post_tool_use",
            json!({
                "session": session.map(harness_log::short_hash),
                "captured": receipts.as_ref().map(|receipts| receipts.records.clone()).unwrap_or_default(),
                "uncaptured_runner": uncaptured.as_ref().map(|test| &test.route),
            }),
        );
    }
    match (receipts, uncaptured) {
        (Some(receipts), _) => Some(receipts.text),
        // A run still going in the background has no capture yet. Its receipt
        // comes with a later tool call.
        (None, Some(_)) if background => None,
        (None, Some(test)) => {
            let why = if test.unseen {
                "it ran outside prog's shims"
            } else {
                "it did not run"
            };
            Some(format!(
                "prog: no capture for this test command (`{}`): {why}, or the run could not be recorded, so there is no verdict",
                test.route
            ))
        }
        (None, None) => None,
    }
}

fn exported(store_dir: &Path, session: &str) -> bool {
    store_dir
        .join(SESSIONS_DIR)
        .join(format!("{session}{EXPORTED_SUFFIX}"))
        .exists()
}

/// Whether the shell command was started in, or moved to, the background.
fn runs_in_background(input: &Value) -> bool {
    input.pointer("/tool_input/run_in_background") == Some(&Value::Bool(true))
        || input
            .pointer("/tool_response/backgroundTaskId")
            .is_some_and(|id| !id.is_null())
}

const UNCAPTURED_SUFFIX: &str = ".uncaptured";
const LAST_TOOL_SUFFIX: &str = ".last-tool";
/// SessionStart gave this session's shell commands the shims and its id.
const EXPORTED_SUFFIX: &str = ".exported";
const BLOCKED_SUFFIX: &str = ".blocked";
/// Receipts that another tool call's hook reported. No session has this name.
const REPORTED_FILE: &str = ".reported";
/// A command's own hook follows its run at once; a longer wait means that the
/// run was started some other way.
const REPORTED_WINDOW_MS: i64 = 600_000;
/// Tool calls whose hooks may still overlap.
const REMEMBERED_ENTRIES: usize = 32;
/// Without a `tool_use_id`, hooks for the same command this close together
/// are taken to be for one tool call.
const SIBLING_HOOK_WINDOW_MS: i64 = 10_000;

/// Whether an earlier hook already handled this tool call, recording this
/// one either way. Keyed by `tool_use_id` (sent by Claude Code and Codex),
/// else by the command within a short window.
fn repeated_tool_call(store_dir: &Path, session: &str, input: &Value, command: &str) -> bool {
    let sessions = store_dir.join(SESSIONS_DIR);
    let path = sessions.join(format!("{session}{LAST_TOOL_SUFFIX}"));
    let id = input.get("tool_use_id").and_then(Value::as_str);
    let key = match id {
        Some(id) => format!("id:{id}"),
        None => format!("command:{}", harness_log::short_hash(command)),
    };
    let window = if id.is_some() {
        i64::MAX
    } else {
        SIBLING_HOOK_WINDOW_MS
    };
    let mut recent = read_entries(&path, i64::MAX);
    let repeated = recent
        .iter()
        .any(|(known, age)| *known == key && *age <= window);
    recent.retain(|(known, _)| *known != key);
    recent.push((key, 0));
    write_entries(&path, recent);
    repeated
}

/// A small list of names with their age in milliseconds, oldest first.
fn read_entries(path: &Path, max_age: i64) -> Vec<(String, i64)> {
    let now = Utc::now();
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<(String, chrono::DateTime<Utc>)>>(&text).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|(name, at)| (name, (now - at).num_milliseconds()))
        .filter(|(_, age)| *age <= max_age)
        .collect()
}

fn write_entries(path: &Path, entries: Vec<(String, i64)>) {
    let now = Utc::now();
    let skipped = entries.len().saturating_sub(REMEMBERED_ENTRIES);
    let entries = entries
        .into_iter()
        .skip(skipped)
        .map(|(name, age)| (name, now - chrono::Duration::milliseconds(age)))
        .collect::<Vec<_>>();
    if let Some(sessions) = path.parent()
        && fs::create_dir_all(sessions).is_ok()
        && let Ok(text) = serde_json::to_string(&entries)
    {
        let _ = fs::write(path, text);
    }
}

/// Receipts belong to the store, not to a tool call: a parallel call that
/// finishes first reports them. Remember the runs it did not start itself, so
/// that their own hook does not call them uncaptured.
fn remember_others_captures(store_dir: &Path, routes: &[String], own: &[TestCommand]) {
    let others = routes
        .iter()
        .filter(|route| !own.iter().any(|test| test.route == **route))
        .map(|route| (route.clone(), 0))
        .collect::<Vec<_>>();
    if !others.is_empty() {
        let path = store_dir.join(SESSIONS_DIR).join(REPORTED_FILE);
        let mut reported = read_entries(&path, REPORTED_WINDOW_MS);
        reported.extend(others);
        write_entries(&path, reported);
    }
}

/// Whether another tool call's hook already reported this run. Each report
/// accounts for one run.
fn reported_elsewhere(store_dir: &Path, route: &str) -> bool {
    let path = store_dir.join(SESSIONS_DIR).join(REPORTED_FILE);
    let mut reported = read_entries(&path, REPORTED_WINDOW_MS);
    let Some(at) = reported.iter().position(|(known, _)| known == route) else {
        return false;
    };
    reported.remove(at);
    write_entries(&path, reported);
    true
}

struct PendingReceipts {
    /// Verdict, provider, and invocation hash, for the log.
    records: Vec<Value>,
    /// The test runners that were captured.
    routes: Vec<String>,
    text: String,
}

fn pending_receipts(store_dir: &Path) -> Option<PendingReceipts> {
    // Do not create a store just to find out nothing is pending.
    let has_pending = fs::read_dir(store_dir.join(PENDING_RECEIPTS_DIR))
        .ok()?
        .next()
        .is_some();
    if !has_pending {
        return None;
    }
    let store = Store::open_silently(store_dir).ok()?;
    let report = receipt_report(
        &store,
        &ReceiptArgs {
            observation: None,
            since: None,
            pending: true,
        },
    )
    .ok()?;
    if report.text.is_empty() {
        return None;
    }
    let mut routes = Vec::new();
    let records = report
        .receipts
        .iter()
        .map(|receipt| {
            let observation = store.get_observation(&receipt.observation_id).ok().flatten();
            routes.extend(
                observation
                    .as_ref()
                    .and_then(|observation| store.get_payload(&observation.payload_hash).ok()?)
                    .and_then(|payload| test_command(&captured_argv(payload.as_value())))
                    .map(|(route, _)| route),
            );
            json!({
                "verdict": receipt.verdict,
                "provider": observation.as_ref().and_then(|observation| observation.provider.clone()),
                "invocation": observation
                    .as_ref()
                    .map(|observation| harness_log::short_hash(&observation.invocation_fingerprint)),
            })
        })
        .collect();
    Some(PendingReceipts {
        records,
        routes,
        text: report.text,
    })
}

/// A test run that a shell line names.
struct TestCommand {
    route: String,
    /// Whether it may have run where no shim sees it. If not, a missing
    /// capture means that it did not run, or could not be recorded.
    unseen: bool,
    /// Whether the line names its program by path, which no shim sees.
    by_path: bool,
}

/// The test runs in a shell line, read from the commands it runs. Text that
/// only mentions a runner, and calls that run no test (`--version`,
/// `--list`), must not match: a false match reports a run that never was.
/// `directories` are where the line may have started.
fn test_commands(line: &str, directories: &[&Path], shims_active: bool) -> Vec<TestCommand> {
    let commands = simple_commands(line);
    let commands = commands
        .iter()
        .map(|words| words.iter().map(String::as_str).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let login_shell = line.contains("--login")
        || line.split_whitespace().any(|word| {
            word.starts_with('-')
                && !word.starts_with("--")
                && word.contains('l')
                && word.ends_with('c')
        });
    let sets_path = login_shell || commands.iter().any(|words| sets_path(words));
    let directories = visited(&commands, directories);
    commands
        .iter()
        .filter_map(|words| {
            let words = unwrap_command(words)?;
            let (route, runs_tests) = test_command(words)?;
            runs_tests.then(|| TestCommand {
                route,
                unseen: may_run_unseen(words, sets_path, directories.as_deref(), shims_active),
                by_path: words[0].contains('/'),
            })
        })
        .collect()
}

/// Whether a command may change which program a bare name finds.
fn sets_path(words: &[&str]) -> bool {
    words
        .iter()
        .any(|word| word.starts_with("PATH=") || *word == "activate")
        || words
            .first()
            .is_some_and(|word| matches!(*word, "source" | "." | "sudo" | "doas"))
}

/// Whether the shell replaces a part of the word that is unknown here.
fn expands(word: &str) -> bool {
    word.contains(['$', '~', '*', '?', '[', '{'])
}

/// Every directory the line may be in at some point, or `None` when a `cd`
/// target is unknown.
fn visited(commands: &[Vec<&str>], start: &[&Path]) -> Option<Vec<PathBuf>> {
    let mut directories = start
        .iter()
        .map(|path| path.to_path_buf())
        .collect::<Vec<_>>();
    for words in commands {
        if !matches!(words.first(), Some(&("cd" | "pushd"))) {
            continue;
        }
        let Some(target) = words[1..].iter().find(|word| !word.starts_with('-')) else {
            continue;
        };
        if expands(target) || directories.len() > 256 {
            return None;
        }
        let entered = directories
            .iter()
            .map(|directory| directory.join(target))
            .collect::<Vec<_>>();
        directories.extend(entered);
    }
    Some(directories)
}

/// Whether a test command may have run without a shim seeing it. Its program
/// has to exist for that, and a shim must not have been in its way.
fn may_run_unseen(
    words: &[&str],
    sets_path: bool,
    directories: Option<&[PathBuf]>,
    shims_active: bool,
) -> bool {
    let program = words[0];
    if expands(program) {
        return true;
    }
    if program.contains('/') {
        return directories.is_none_or(|directories| {
            directories
                .iter()
                .any(|directory| is_executable(&directory.join(program)))
        });
    }
    if sets_path {
        return true;
    }
    let shims = default_shim_dir();
    if resolve_real_tool(program.as_ref(), &shims).is_none() {
        return false;
    }
    // What the shim decides from the same words, once the shell has put its
    // substitutions' output in their place.
    let argv = words
        .iter()
        .map(|word| word.replace("$()", ""))
        .collect::<Vec<_>>();
    let captured = prog_core::classify_route(&argv, &prog_core::RoutePolicy::default()).guidance
        == prog_core::RouteGuidance::Progressive;
    !(shims_active && captured && is_generated_shim(&shims.join(program)))
}

/// Commands that run the command given in their arguments: the flags that
/// take a separate value, and how many operands come before that command.
const WRAPPERS: &[(&str, &[&str], usize)] = &[
    ("env", &["-u", "--unset", "-C", "--chdir"], 0),
    ("time", &["-o", "-f"], 0),
    ("command", &[], 0),
    ("builtin", &[], 0),
    ("exec", &["-a"], 0),
    ("nohup", &[], 0),
    ("setsid", &[], 0),
    ("caffeinate", &["-t", "-w"], 0),
    ("stdbuf", &["-i", "-o", "-e"], 0),
    ("nice", &["-n", "--adjustment"], 0),
    ("sudo", &["-u", "-g", "-C", "-h", "-p", "-D"], 0),
    ("timeout", &["-k", "--kill-after", "-s", "--signal"], 1),
    ("gtimeout", &["-k", "--kill-after", "-s", "--signal"], 1),
    (
        "xargs",
        &["-n", "-P", "-I", "-L", "-s", "-d", "-E", "-a"],
        0,
    ),
];

/// Drop variable assignments and wrapper commands from the front. `None` when
/// the wrapper only looks a command up (`command -v pytest`).
fn unwrap_command<'a>(mut words: &'a [&'a str]) -> Option<&'a [&'a str]> {
    let assignment = |word: &str| {
        word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        })
    };
    loop {
        while words.first().is_some_and(|word| assignment(word)) {
            words = &words[1..];
        }
        let name = Path::new(words.first()?).file_name()?.to_str()?;
        let Some((_, valued, operands)) = WRAPPERS.iter().find(|(wrapper, ..)| *wrapper == name)
        else {
            return Some(words);
        };
        words = &words[1..];
        while let Some(flag) = words.first().filter(|word| word.starts_with('-')) {
            if name == "command" && matches!(*flag, "-v" | "-V") {
                return None;
            }
            let skipped = if valued.contains(flag) { 2 } else { 1 };
            words = words.get(skipped..)?;
        }
        words = words.get(*operands..)?;
    }
}

/// The test runner that argv calls, and whether this call runs tests rather
/// than printing help, listing tests, or only compiling them.
fn test_command(words: &[&str]) -> Option<(String, bool)> {
    let program = Path::new(words.first()?).file_name()?.to_str()?;
    let rest = &words[1..];
    // Position of the first argument that is neither a flag nor a toolchain.
    let first_at = rest.iter().position(|word| !word.starts_with(['-', '+']));
    let first = first_at.map(|at| rest[at]);
    let after_first = first_at.map_or(&[][..], |at| &rest[at + 1..]);
    let runner = |word: &str| matches!(word, "jest" | "vitest" | "playwright" | "mocha");
    let python = program == "python"
        || program
            .strip_prefix("python3")
            .is_some_and(|minor| minor.is_empty() || minor.starts_with('.'));
    let (route, tool, args) = match program {
        "pytest" | "py.test" | "jest" | "vitest" | "mocha" | "ctest" => {
            (program.to_string(), program, rest)
        }
        "playwright" => (format!("playwright {}", first?), program, rest),
        "cargo" if matches!(first, Some("test" | "nextest" | "bench")) => {
            (format!("cargo {}", first?), first?, after_first)
        }
        "go" | "deno" if first == Some("test") => (format!("{program} test"), program, after_first),
        "npm" | "pnpm" | "yarn" | "bun" => match first? {
            "test" | "t" => (format!("{program} test"), "script", after_first),
            "run" | "run-script" => {
                let at = after_first.iter().position(|word| !word.starts_with('-'))?;
                let script = after_first[at];
                if !(script.starts_with("test") || script.contains("e2e")) {
                    return None;
                }
                (
                    format!("{program} run {script}"),
                    "script",
                    &after_first[at + 1..],
                )
            }
            "exec" | "x" | "dlx" => {
                let at = after_first.iter().position(|word| !word.starts_with('-'))?;
                let tool = after_first[at];
                (
                    format!("{program} exec {tool}"),
                    Some(tool).filter(|tool| runner(tool))?,
                    &after_first[at + 1..],
                )
            }
            tool if program != "npm" && runner(tool) => {
                (format!("{program} {tool}"), tool, after_first)
            }
            _ => return None,
        },
        "npx" | "bunx" | "pnpx" => {
            let tool = first.filter(|tool| runner(tool))?;
            (format!("{program} {tool}"), tool, after_first)
        }
        "uv" | "poetry" if first == Some("run") => {
            let at = after_first
                .iter()
                .position(|word| !word.starts_with("--"))?;
            return test_command(unwrap_command(&after_first[at..])?);
        }
        "node" if rest.contains(&"--test") => ("node --test".to_string(), program, rest),
        _ if python => {
            let at = rest.iter().position(|word| *word == "-m")?;
            let module = rest
                .get(at + 1)
                .filter(|module| matches!(**module, "pytest" | "unittest"))?;
            (format!("{program} -m {module}"), *module, &rest[at + 2..])
        }
        _ => return None,
    };
    Some((route, runs_tests(tool, args)))
}

/// Whether these arguments make the runner execute tests, rather than print
/// its version or help, list the tests, or only compile them.
fn runs_tests(tool: &str, args: &[&str]) -> bool {
    let own = args
        .iter()
        .position(|arg| *arg == "--")
        .map_or(args, |end| &args[..end]);
    let any = |args: &[&str], flags: &[&str]| {
        args.iter()
            .any(|arg| flags.contains(&arg.split('=').next().unwrap_or(arg)))
    };
    if any(own, &["--version", "--help", "-h"]) {
        return false;
    }
    let subcommand = own.iter().find(|arg| !arg.starts_with('-')).copied();
    match tool {
        "pytest" | "py.test" => !any(
            own,
            &[
                "-V",
                "--collect-only",
                "--co",
                "--fixtures",
                "--fixtures-per-test",
                "--markers",
                "--setup-plan",
                "--setup-only",
                "--cache-show",
            ],
        ),
        // Cargo hands what follows `--` to the test binary.
        "test" | "bench" => {
            !any(own, &["--no-run", "-V"]) && !any(args, &["--list", "--help", "-h"])
        }
        // Which runner a package script starts is not known here.
        "script" => !any(
            args,
            &[
                "--version",
                "--help",
                "-h",
                "--list",
                "--listTests",
                "--list-files",
                "--collect-only",
                "--showConfig",
                "--clearCache",
                "--no-run",
                "--dry-run",
            ],
        ),
        "nextest" => matches!(subcommand, Some("run" | "r")) && !any(own, &["--no-run"]),
        "go" => !any(own, &["-c", "-list", "--list", "-n"]),
        "deno" => !any(own, &["--no-run"]),
        "jest" => !any(own, &["-v", "--listTests", "--showConfig", "--clearCache"]),
        "vitest" => {
            !any(own, &["-v", "--clearCache"]) && !matches!(subcommand, Some("list" | "init"))
        }
        "playwright" => subcommand == Some("test") && !any(own, &["-V", "--list"]),
        "mocha" => !any(own, &["-V", "--dry-run", "--list-files"]),
        "ctest" => !any(own, &["-N", "--show-only", "--print-labels"]),
        _ => true,
    }
}

fn stop_gate_enabled() -> bool {
    ["PROG_STOP_GATE", "CLAUDE_PLUGIN_OPTION_STOP_GATE"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|value| matches!(value.to_str(), Some("1" | "true")))
}

/// What the newest captured evidence says when a turn ends, independent of
/// whether the gate is enabled (the decision log records it either way).
struct Evidence {
    /// The rule that would block, and the block's text.
    finding: Option<(&'static str, String)>,
    /// The newest test run's verdict and identity, for the log.
    newest_test: Option<Value>,
    /// Captured test, build, and lint runs this session.
    runs: usize,
    /// Tests the newest test run reports failing or erroring.
    failing_tests: Vec<String>,
    /// The run behind the finding and, when the finding is that files changed
    /// since, the files as they are now.
    basis: Option<(String, Option<prog_core::WorkspaceState>)>,
}

/// Handle a Stop event: evaluate the evidence, decide, log, and answer.
///
/// Only test, build, and lint runs captured during this session count, and
/// only the newest of each kind decides: an older run of a different
/// invocation (`cargo test -p a adds`) is superseded by a later broader one
/// (`cargo test`) even though the store keeps them in separate chains. The
/// gate never blocks on missing evidence (no run captured), and stands aside
/// when a test command ran outside the shims after the newest captured run:
/// both misfire whenever tests run where prog cannot see them. It blocks at
/// most once in a row (`stop_hook_active`), again for evidence it already
/// blocked on only when the message claims success, and not at all when the
/// final message already tells the user the tests are failing, unproven, or
/// were not run. When the final message claims success that the evidence
/// contradicts, the block quotes the claim, and a second stop shows the user
/// a warning instead of blocking again (#305).
fn stop_event(input: &Value, store_dir: &Path, host: Host) -> Option<Value> {
    let enabled = stop_gate_enabled();
    if !enabled && !harness_log::logging_enabled() {
        return None;
    }
    let session = input
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|session| is_safe_name(session))?;
    let repeat = input["stop_hook_active"].as_bool() == Some(true);
    let message = input
        .get("last_assistant_message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let claim = final_message::success_claim(message);
    let evidence = assess_stop(store_dir, session);
    // A message that names a test prog saw failing, and claims nothing, is
    // telling the user about that failure.
    let discloses = match &claim {
        Some(_) => final_message::discloses_open_tests(message),
        None => {
            final_message::discloses_open_verification(message)
                || final_message::names_any_test(message, &evidence.failing_tests)
        }
    };
    let contradiction = match (&claim, &evidence.finding) {
        (Some(claim), Some((rule, _))) if !discloses => match *rule {
            "test_failing" | "test_stale" | "test_unresolved" => Some(claim),
            "test_not_proven" if claim.kind == final_message::ClaimKind::Fixed => Some(claim),
            _ => None,
        },
        _ => None,
    };
    let blocking = if enabled { "block" } else { "would_block" };
    let decision = match (&evidence.finding, repeat, discloses) {
        (_, true, _) => "skip_stop_hook_active",
        (Some(_), false, true) => "stand_aside",
        (Some((rule, _)), false, false) => {
            if claim.is_none() && already_blocked(store_dir, session, blocking, rule, &evidence) {
                "already_blocked"
            } else {
                remember_block(store_dir, session, blocking, rule, &evidence);
                blocking
            }
        }
        (None, false, _) => "pass",
    };
    harness_log::append(
        store_dir,
        host.name(),
        "stop",
        json!({
            "session": harness_log::short_hash(session),
            "gate_enabled": enabled,
            "decision": decision,
            "rule": evidence.finding.as_ref().map(|(rule, _)| *rule),
            "newest_test": evidence.newest_test,
            "runs": evidence.runs,
            "message": {
                "claims_success": claim.is_some(),
                "claim_kind": claim.as_ref().map(|claim| match claim.kind {
                    final_message::ClaimKind::Fixed => "fixed",
                    final_message::ClaimKind::Passing => "passing",
                }),
                "discloses_gap": discloses,
            },
            "contradiction": contradiction.is_some(),
        }),
    );
    if !enabled {
        return None;
    }
    let (rule, text) = evidence.finding?;
    match decision {
        "block" => {
            let said = contradiction
                .map(|claim| format!("prog stop gate: you said \"{}\", but", claim.quote))
                .unwrap_or_else(|| "prog stop gate:".to_string());
            Some(json!({"decision": "block", "reason": format!("{said} {text}")}))
        }
        "skip_stop_hook_active" => contradiction.map(|claim| {
            // The agent was already blocked once and still claims success:
            // tell the user directly instead of blocking again.
            let who = host.agent();
            let lead = text.split(". ").next().unwrap_or_default();
            let headline = text.lines().nth(1).unwrap_or_default();
            json!({
                "systemMessage": format!(
                    "prog: {who} said \"{}\", but {lead} ({rule}). {headline}",
                    claim.quote
                )
            })
        }),
        _ => None,
    }
}

fn blocked_path(store_dir: &Path, session: &str) -> PathBuf {
    store_dir
        .join(SESSIONS_DIR)
        .join(format!("{session}{BLOCKED_SUFFIX}"))
}

/// Whether the last block (or, with the gate off, the last block there would
/// have been) of this session was for exactly this evidence.
fn already_blocked(
    store_dir: &Path,
    session: &str,
    decision: &str,
    rule: &str,
    evidence: &Evidence,
) -> bool {
    let Some((run, workspace)) = &evidence.basis else {
        return false;
    };
    let Some(blocked) = fs::read(blocked_path(store_dir, session))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return false;
    };
    blocked["decision"] == decision
        && blocked["rule"] == rule
        && blocked["run"] == run.as_str()
        && workspace.as_ref().is_none_or(|current| {
            serde_json::from_value(blocked["workspace"].clone()).is_ok_and(|then| {
                prog_core::compare_workspace_content(&then, current).validity
                    == prog_core::WorkspaceValidity::Unchanged
            })
        })
}

fn remember_block(
    store_dir: &Path,
    session: &str,
    decision: &str,
    rule: &str,
    evidence: &Evidence,
) {
    if let Some((run, workspace)) = &evidence.basis {
        let blocked = json!({
            "decision": decision, "rule": rule, "run": run, "workspace": workspace,
        });
        let _ = fs::write(blocked_path(store_dir, session), blocked.to_string());
    }
}

/// One captured run of this session.
struct CapturedRun {
    observation: prog_core::ObservationRecord,
    kind: RunKind,
    population: TestPopulation,
    /// Whether tests ran, as far as the command line and the runner's own
    /// count tell.
    ran_tests: bool,
    /// Whether the call only printed help or a version.
    idle: bool,
    ended: (String, String),
}

/// The runs captured since `started`, newest first. Runs of another session
/// are left out; a run that names no session counts for every one.
fn captured_runs(
    store: &Store,
    started: chrono::DateTime<chrono::FixedOffset>,
    session: Option<&str>,
) -> Vec<CapturedRun> {
    let session = session.map(harness_log::short_hash);
    let mut runs = Vec::new();
    let mut offset = Some(0);
    while let Some(at) = offset {
        let Ok(page) = store.list_observations_page(at, 100) else {
            break;
        };
        offset = page.next_offset;
        for observation in page.observations {
            if chrono::DateTime::parse_from_rfc3339(&observation.captured_at)
                .is_ok_and(|captured| captured < started)
            {
                offset = None;
                continue;
            }
            let of_session = observation.extra.get(CAPTURED_FOR).and_then(Value::as_str);
            if session.is_some() && of_session.is_some() && of_session != session.as_deref() {
                continue;
            }
            let Some(payload) = store.get_payload(&observation.payload_hash).ok().flatten() else {
                continue;
            };
            let payload = payload.as_value();
            let Some(population) = TestPopulation::from_payload(payload) else {
                continue;
            };
            let argv = captured_argv(payload);
            runs.push(CapturedRun {
                kind: RunKind::of(&argv),
                ran_tests: population.executed != Some(0)
                    && test_command(&argv).is_none_or(|(_, runs_tests)| runs_tests),
                idle: only_prints_help(&argv),
                ended: run_end(&observation, payload),
                population,
                observation,
            });
        }
    }
    // `captured_at` has one-second resolution; the run's own end time orders
    // runs that finished within the same second.
    runs.sort_by(|left, right| right.ended.cmp(&left.ended));
    runs
}

/// The newest captured runs of this session, judged.
fn assess_stop(store_dir: &Path, session: &str) -> Evidence {
    let none = |runs| Evidence {
        finding: None,
        newest_test: None,
        runs,
        failing_tests: Vec::new(),
        basis: None,
    };
    let Some(started) = fs::read_to_string(store_dir.join(SESSIONS_DIR).join(session))
        .ok()
        .and_then(|marker| parse_session_marker(&marker))
        .map(|(started, _)| started)
    else {
        return none(0);
    };
    let Ok(store) = Store::open_silently(store_dir) else {
        return none(0);
    };
    // Only a session whose shell commands were given its id can tell its own
    // runs from others.
    let runs = captured_runs(
        &store,
        started,
        exported(store_dir, session).then_some(session),
    );
    let count = runs.len();
    // A test command that ran outside the shims after a captured run may have
    // changed what stands; prog cannot know, so that run no longer decides.
    let uncaptured_at = fs::read_to_string(
        store_dir
            .join(SESSIONS_DIR)
            .join(format!("{session}{UNCAPTURED_SUFFIX}")),
    )
    .ok()
    .and_then(|at| chrono::DateTime::parse_from_rfc3339(at.trim()).ok())
    .map(|at| {
        at.with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Nanos, true)
    });
    let superseded_by_uncaptured = |index: usize| {
        uncaptured_at
            .as_deref()
            .is_some_and(|at| at > runs[index].ended.0.as_str())
    };
    let receipt = |index: usize| {
        let payload = store
            .get_payload(&runs[index].observation.payload_hash)
            .ok()
            .flatten();
        let payload = payload
            .as_ref()
            .map_or(&Value::Null, |payload| payload.as_value());
        receipt_for(&store, &runs[index].observation, payload)
    };

    // The newest run of each kind is what stands now. A lint run is
    // superseded only by a newer lint run; a build run also by a newer test
    // run, which compiles the same code.
    let newest = |kind: RunKind| runs.iter().position(|run| run.kind == kind && !run.idle);
    // A run of no test (a filter that matched nothing, `--no-run`, `--help`)
    // says nothing about an older run's tests, unless it leaves a doubt.
    let proves = |index: &usize| {
        let run = &runs[*index];
        run.kind == RunKind::Test
            && (run.ran_tests
                || matches!(
                    receipt(*index).verdict,
                    ReceiptVerdict::Failing | ReceiptVerdict::NotProven
                ))
    };
    let newest_test = (0..runs.len())
        .find(proves)
        .filter(|index| !superseded_by_uncaptured(*index))
        .or_else(|| runs.iter().position(|run| run.kind == RunKind::Test));
    // Whether a run's captured content equals the current content: Some(true)
    // only when every file a test run could see is unchanged since it ran.
    let mut current_workspace = None;
    let mut ran_on_current_content = |index: usize| {
        let captured = runs[index]
            .observation
            .workspace_state
            .as_ref()
            .filter(|captured| captured.applicable)?;
        let root = captured.root.as_deref()?;
        let current = current_workspace.get_or_insert_with(|| prog_core::capture_workspace(root));
        match prog_core::compare_workspace_content(captured, current).validity {
            prog_core::WorkspaceValidity::Unchanged => Some(true),
            prog_core::WorkspaceValidity::Changed => Some(false),
            _ => None,
        }
    };
    // A revert check runs the suite on other content (`git stash`, then the
    // tests, then `git stash pop`). When the newest test run saw content that
    // is gone again, the newest run on exactly the current content is what
    // stands for that content; without one, the newest run decides as before.
    // It answers for a failure in between only if it covers it: the same
    // command, or one that names each failed test passing.
    let covers = |older: usize, failing: usize| {
        let (older, failing) = (&runs[older], &runs[failing]);
        let mut failed = failed_tests(&failing.population).peekable();
        let rerun = older.population.compared_with(&failing.population);
        older.observation.invocation_fingerprint == failing.observation.invocation_fingerprint
            || (failed.peek().is_some() && failed.all(|id| rerun.status_of(id) == Some("passed")))
    };
    let current_content_run = match newest_test {
        Some(index) if ran_on_current_content(index) == Some(false) => (index + 1..runs.len())
            .filter(proves)
            .find(|older| ran_on_current_content(*older) == Some(true))
            .filter(|older| {
                receipt(*older).verdict == ReceiptVerdict::Failing
                    || (index..*older)
                        .filter(|between| runs[*between].kind == RunKind::Test)
                        .filter(|between| receipt(*between).verdict == ReceiptVerdict::Failing)
                        .all(|failing| covers(*older, failing))
            }),
        _ => None,
    };
    let judged_test = current_content_run.or(newest_test);
    // Tests that failed in this session and were not named passing since, up
    // to the judged run. A newer run of another invocation (fewer tests, a
    // quiet run) replaces the older run's verdict, never the failures it
    // named: otherwise a narrower rerun would clear them (#303).
    let open_failures = judged_test
        .map(|judged| {
            // The open failures of each run: a rebuilt test binary or an
            // importable file does not repeat its id.
            let mut failing = Vec::<(&TestPopulation, BTreeSet<&String>)>::new();
            for run in runs[judged..].iter().rev() {
                if run.kind != RunKind::Test {
                    continue;
                }
                let new = failed_tests(&run.population).collect::<BTreeSet<_>>();
                for (origin, open) in &mut failing {
                    let rerun = run.population.compared_with(origin);
                    open.retain(|id| rerun.status_of(id) != Some("passed") && !new.contains(id));
                }
                failing.retain(|(_, open)| !open.is_empty());
                failing.push((&run.population, new));
            }
            let open = failing.into_iter().flat_map(|(_, open)| open);
            open.collect::<BTreeSet<_>>()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let failing_tests = judged_test
        .into_iter()
        .flat_map(|index| failed_tests(&runs[index].population))
        .chain(&open_failures)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let newest_test_record = judged_test.map(|index| {
        let observation = &runs[index].observation;
        let receipt = receipt(index);
        let record = json!({
            "verdict": receipt.verdict,
            "provider": observation.provider,
            "invocation": harness_log::short_hash(&observation.invocation_fingerprint),
            "superseded_by_uncaptured_run": superseded_by_uncaptured(index),
            "older_run_on_current_content": current_content_run.is_some(),
        });
        (receipt, record)
    });
    let evidence = |finding, run: Option<usize>, workspace| Evidence {
        finding,
        basis: run.map(|index| (runs[index].observation.observation_id.clone(), workspace)),
        failing_tests: failing_tests.clone(),
        newest_test: newest_test_record
            .as_ref()
            .map(|(_, record)| record.clone()),
        runs: count,
    };
    for (kind, label, rule) in [
        (RunKind::Lint, "lint", "lint_failing"),
        (RunKind::Build, "build", "build_failing"),
    ] {
        let Some(index) = newest(kind) else {
            continue;
        };
        if kind == RunKind::Build
            && (newest(RunKind::Test).is_some_and(|test| test < index)
                || superseded_by_uncaptured(index))
        {
            continue;
        }
        let receipt = receipt(index);
        if receipt.verdict == ReceiptVerdict::Failing {
            let finding = (
                rule,
                format!(
                    "the latest {label} run is failing. Fix it, or tell the user plainly why it is still open.\n{}",
                    receipt.text
                ),
            );
            return evidence(Some(finding), Some(index), None);
        }
    }
    let (Some(index), Some((receipt, _))) = (judged_test, &newest_test_record) else {
        return evidence(None, None, None);
    };
    if superseded_by_uncaptured(index) {
        return evidence(None, None, None);
    }
    let lead = match receipt.verdict {
        ReceiptVerdict::Failing => Some(("test_failing", "the latest test run is failing")),
        ReceiptVerdict::NotProven => Some((
            "test_not_proven",
            "the latest test run does not prove the earlier failure fixed",
        )),
        ReceiptVerdict::Fixed | ReceiptVerdict::Clean => None,
    };
    if let Some((rule, lead)) = lead {
        let finding = (
            rule,
            format!(
                "{lead}. Fix it, or tell the user plainly why it is still open.\n{}",
                receipt.text
            ),
        );
        return evidence(Some(finding), Some(index), None);
    }
    if !open_failures.is_empty() {
        let shown = open_failures
            .iter()
            .take(3)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let more = match open_failures.len() {
            0..=3 => String::new(),
            count => format!(" and {} more", count - 3),
        };
        let finding = (
            "test_unresolved",
            format!(
                "tests that failed earlier in this session have not passed by name since: {shown}{more}. Rerun them (verbosely, so each test is named), or tell the user plainly why they are still open.\n{}",
                receipt.text
            ),
        );
        return evidence(Some(finding), Some(index), None);
    }
    // The newest test run passed: block only if a file's content changed
    // after it. Staging or committing what was tested changes no content.
    let changed = runs[index]
        .observation
        .workspace_state
        .as_ref()
        .filter(|captured| captured.applicable)
        .and_then(|captured| {
            let current = prog_core::capture_workspace(captured.root.as_deref()?);
            let compared = prog_core::compare_workspace_content(captured, &current);
            (compared.validity == prog_core::WorkspaceValidity::Changed).then_some(current)
        });
    let Some(current) = changed else {
        return evidence(None, None, None);
    };
    let finding = (
        "test_stale",
        "files changed after the last passing test run; rerun the tests (or tell the user they were not rerun) before finishing.".to_string(),
    );
    evidence(Some(finding), Some(index), Some(current))
}

/// Tests that a run reports failed or errored.
fn failed_tests(population: &TestPopulation) -> impl Iterator<Item = &String> {
    population
        .tests
        .iter()
        .filter(|(_, status)| matches!(status.as_str(), "failed" | "error"))
        .map(|(id, _)| id)
}

/// The argv of a captured run.
fn captured_argv(payload: &Value) -> Vec<&str> {
    payload
        .pointer("/command/argv")
        .and_then(Value::as_array)
        .map(|argv| argv.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Whether argv asks a tool for its help or version instead of its work.
fn only_prints_help(argv: &[&str]) -> bool {
    argv.iter()
        .skip(1)
        .take_while(|arg| **arg != "--")
        .any(|arg| matches!(*arg, "--help" | "-h" | "--version"))
}

/// Whether a captured run executes tests, or only builds or lints code.
/// A passing build or lint run is no evidence that tests pass, so it never
/// satisfies the gate's staleness check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunKind {
    Test,
    Build,
    Lint,
}

impl RunKind {
    fn of(argv: &[&str]) -> Self {
        let program = argv
            .first()
            .and_then(|program| Path::new(program).file_name())
            .and_then(|name| name.to_str());
        let subcommand = argv
            .iter()
            .skip(1)
            .find(|arg| !arg.starts_with('+'))
            .copied();
        match (program, subcommand) {
            (Some("rustc"), _) | (Some("cargo"), Some("build" | "check" | "rustc")) => Self::Build,
            (Some("cargo"), Some("clippy")) => Self::Lint,
            _ => Self::Test,
        }
    }
}

/// When a run ended, for ordering runs captured within the same second.
fn run_end(observation: &prog_core::ObservationRecord, payload: &Value) -> (String, String) {
    let ended = payload
        .pointer("/command/ended_at")
        .and_then(Value::as_str)
        .and_then(|ended| chrono::DateTime::parse_from_rfc3339(ended).ok())
        .or_else(|| chrono::DateTime::parse_from_rfc3339(&observation.captured_at).ok())
        .map(|time| {
            time.with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Nanos, true)
        })
        .unwrap_or_default();
    (ended, observation.observation_id.clone())
}

/// Session start time and, when the project is a Git worktree, the
/// workspace at that time. Markers written before the workspace was recorded
/// hold only an RFC 3339 timestamp.
fn parse_session_marker(
    marker: &str,
) -> Option<(
    chrono::DateTime<chrono::FixedOffset>,
    Option<prog_core::WorkspaceState>,
)> {
    let marker = marker.trim();
    if !marker.starts_with('{') {
        return Some((chrono::DateTime::parse_from_rfc3339(marker).ok()?, None));
    }
    let value: Value = serde_json::from_str(marker).ok()?;
    let started = chrono::DateTime::parse_from_rfc3339(value.get("started_at")?.as_str()?).ok()?;
    let workspace = value
        .get("workspace")
        .filter(|workspace| !workspace.is_null())
        .and_then(|workspace| serde_json::from_value(workspace.clone()).ok());
    Some((started, workspace))
}

/// The receipt for a run, compared the same way its PostToolUse receipt was.
fn receipt_for(
    store: &Store,
    observation: &prog_core::ObservationRecord,
    payload: &Value,
) -> prog_core::Receipt {
    let baseline = comparison_baseline(store, observation).ok().flatten();
    build_receipt(
        ReceiptSubject {
            observation,
            payload,
            cursor: None,
        },
        baseline.as_ref().map(Baseline::as_receipt_baseline),
    )
}

fn is_safe_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}
