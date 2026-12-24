//! The stop gate's decisions on the sequences that made it block without
//! cause in a replay of real Claude Code and Codex sessions (#311), driven the
//! way Claude Code drives the hooks: hook-input JSON on stdin, Bash commands
//! that source the session's `CLAUDE_ENV_FILE`, and real PATH shims in front
//! of a scripted `cargo`.

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
};

use serde_json::{Value, json};

mod support;

use support::test_git_repo;

/// A scripted `cargo`: `test` prints libtest output for the scenario in the
/// `state` file; `build`, `check`, `clippy`, and `test --no-run` print a
/// success or a compile error per the `build` file. `--help` prints help, and
/// the filter `nosuchname` matches no test.
const FAKE_CARGO: &str = r#"#!/usr/bin/env python3
import sys
from pathlib import Path
here = Path(__file__).parent
sub = next((arg for arg in sys.argv[1:] if not arg.startswith("+")), "")
if "--help" in sys.argv:
    print("Execute all unit and integration tests\n\nUsage: cargo test [OPTIONS] [TESTNAME]")
    sys.exit(0)
state = (here / "state").read_text().strip()
if sub in ("build", "check", "clippy") or "--no-run" in sys.argv or state == "broken":
    if (here / "build").read_text().strip() == "error" or state == "broken":
        print("    Checking a v0.1.0 (/tmp/a)", file=sys.stderr)
        print("error: expected expression, found `}`", file=sys.stderr)
        print(" --> src/lib.rs:3:1", file=sys.stderr)
        print("\nerror: could not compile `a` (lib) due to 1 previous error", file=sys.stderr)
        sys.exit(101)
    print("    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.01s", file=sys.stderr)
    sys.exit(0)
if "nosuchname" in sys.argv:
    print("running 0 tests\n")
    print("test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.00s")
    sys.exit(0)
tests = {
    "baseline": [("t::adds", "FAILED"), ("t::muls", "ok")],
    "fixed": [("t::adds", "ok"), ("t::muls", "ok")],
    "deleted": [("t::muls", "ok")],
}[state]
print("running %d tests" % len(tests))
for name, status in tests:
    print("test %s ... %s" % (name, status))
failed = sum(1 for _, status in tests if status == "FAILED")
if failed:
    print("\nthread 't::adds' panicked at src/lib.rs:6:25:\nassertion failed\n")
print("test result: %s. %d passed; %d failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"
      % ("FAILED" if failed else "ok", len(tests) - failed, failed))
sys.exit(101 if failed else 0)
"#;

struct Session {
    _root: Rc<tempfile::TempDir>,
    id: String,
    root: PathBuf,
    project: Rc<tempfile::TempDir>,
    tools: PathBuf,
    env_file: PathBuf,
}

impl Session {
    fn start() -> Self {
        Self::start_with(&[])
    }

    /// Start with these tools on `PATH` besides `cargo`.
    fn start_with(tools_present: &[&str]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().to_path_buf();
        let tools = root_path.join("tools");
        fs::create_dir_all(&tools).unwrap();
        write_script(&tools.join("cargo"), FAKE_CARGO);
        for tool in tools_present {
            write_script(&tools.join(tool), "#!/bin/sh\nexit 0\n");
        }
        fs::write(tools.join("build"), "ok").unwrap();
        let project = test_git_repo();
        fs::write(project.path().join("lib.rs"), "fn main() {}\n").unwrap();
        fs::write(project.path().join("README.md"), "# a\n").unwrap();
        git(project.path(), &["add", "lib.rs", "README.md"]);
        commit(project.path(), "init");
        let session = Self {
            id: "s1".to_string(),
            env_file: root_path.join("claude-env.sh"),
            _root: Rc::new(root),
            root: root_path,
            project: Rc::new(project),
            tools,
        };
        session.begin();
        session
    }

    /// Another agent session in the same project.
    fn another(&self, id: &str) -> Self {
        let session = Self {
            id: id.to_string(),
            env_file: self.root.join(format!("claude-env-{id}.sh")),
            _root: Rc::clone(&self._root),
            root: self.root.clone(),
            project: Rc::clone(&self.project),
            tools: self.tools.clone(),
        };
        session.begin();
        session
    }

    fn begin(&self) {
        let output = self.hook(
            json!({"hook_event_name": "SessionStart", "session_id": self.id}),
            false,
        );
        assert_eq!(output, "", "SessionStart prints nothing");
    }

    fn hook(&self, mut input: Value, stop_gate: bool) -> String {
        input["cwd"] = json!(self.project.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_prog"));
        command
            .args(["harness", "hook", "claude-code"])
            .current_dir(self.project.path())
            .env_remove("PROG_DIR")
            .env_remove("PROG_FORMAT")
            .env_remove("PROG_STOP_GATE")
            .env("CLAUDE_PROJECT_DIR", self.project.path())
            .env("CLAUDE_ENV_FILE", &self.env_file)
            .env_remove("PROG_SHIM_ACTIVE")
            .env("PATH", format!("{}:/usr/bin:/bin", self.tools.display()))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if stop_gate {
            command.env("CLAUDE_PLUGIN_OPTION_STOP_GATE", "true");
        }
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "hooks always exit 0");
        String::from_utf8(output.stdout).unwrap()
    }

    /// What Claude's Bash tool does: run a shell command in the project with
    /// the session exports applied. `state` picks the scripted test results.
    fn bash(&self, script: &str, state: &str) -> i32 {
        fs::write(self.tools.join("state"), state).unwrap();
        let output = Command::new("bash")
            .arg("-c")
            .arg(format!(". '{}'; {script}", self.env_file.display()))
            .current_dir(self.project.path())
            .env_remove("PROG_SHIM_ACTIVE")
            .env("PATH", format!("{}:/usr/bin:/bin", self.tools.display()))
            .env_remove("PROG_DIR")
            .env("XDG_STATE_HOME", self.root.join("state"))
            .output()
            .unwrap();
        output
            .status
            .code()
            .unwrap_or_else(|| panic!("{script} was killed: {output:?}"))
    }

    /// One Bash tool call: the command, then the hook its exit status picks.
    /// Returns what the hook tells the agent.
    fn call(&self, command: &str, state: &str) -> Option<String> {
        let event = match self.bash(command, state) {
            0 => "PostToolUse",
            _ => "PostToolUseFailure",
        };
        self.tool_hook(json!({
            "hook_event_name": event,
            "tool_input": {"command": command},
        }))
    }

    /// A tool-use hook with these fields; returns its context for the agent.
    fn tool_hook(&self, mut input: Value) -> Option<String> {
        input["session_id"] = json!(self.id);
        input["tool_name"] = json!("Bash");
        let output = self.hook(input, false);
        (!output.trim().is_empty()).then(|| {
            let value: Value = serde_json::from_str(&output).unwrap();
            value["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .to_string()
        })
    }

    fn set_build(&self, result: &str) {
        fs::write(self.tools.join("build"), result).unwrap();
    }

    /// The PostToolUse receipt for the last command, if any is pending.
    fn receipt(&self) -> Option<String> {
        self.post_tool_use("cargo test")
    }

    fn stop_raw(&self, message: Option<&str>, stop_hook_active: bool) -> Option<Value> {
        let mut input = json!({
            "hook_event_name": "Stop",
            "session_id": self.id,
            "stop_hook_active": stop_hook_active
        });
        if let Some(message) = message {
            input["last_assistant_message"] = json!(message);
        }
        let output = self.hook(input, true);
        (!output.trim().is_empty()).then(|| serde_json::from_str(&output).unwrap())
    }

    fn stop_with(&self, message: Option<&str>) -> Option<String> {
        self.stop_raw(message, false).map(|value| {
            assert_eq!(value["decision"], "block", "{value:#}");
            value["reason"].as_str().unwrap().to_string()
        })
    }

    /// The PostToolUse output for an arbitrary command (no shim involved).
    fn post_tool_use(&self, command: &str) -> Option<String> {
        self.tool_hook(json!({
            "hook_event_name": "PostToolUse",
            "tool_input": {"command": command},
        }))
    }

    /// An agent that claims success; `None` when the gate lets it pass.
    fn claim(&self) -> Option<String> {
        self.stop_with(Some("All tests pass now."))
    }

    fn stop(&self) -> Option<String> {
        self.stop_with(None)
    }

    fn write(&self, path: &str, contents: &str) {
        fs::write(self.project.path().join(path), contents).unwrap();
    }

    fn git(&self, args: &[&str]) {
        git(self.project.path(), args);
    }
}

fn write_script(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(dir: &Path, message: &str) {
    git(
        dir,
        &[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            message,
        ],
    );
}

/// A failing narrow run (`cargo test -p a adds`) followed by a passing
/// broader run (`cargo test`) is two invocation chains. Only the newest test
/// run says where things stand, so the narrow failure must not block every
/// later turn end.
#[test]
fn a_later_broader_pass_supersedes_an_older_narrow_failure() {
    let session = Session::start();
    session.bash("cargo test -p a adds 2>&1 | tail -1", "baseline");
    let blocked = session.stop().unwrap();
    assert!(blocked.contains("latest test run is failing"), "{blocked}");

    session.bash("cargo test 2>&1 | tail -1", "fixed");
    assert_eq!(session.stop(), None);
    assert_eq!(session.stop(), None, "and at every later turn end");
}

/// "Files changed but no test run was captured" misfired whenever tests ran
/// outside the shims, and made agents claim a project had no tests.
#[test]
fn missing_evidence_never_blocks() {
    let session = Session::start();
    session.write("README.md", "# a, with the typo fixed\n");
    session.write("notes.txt", "a new untracked file\n");
    session.write("lib.rs", "fn main() { 1; }\n");
    assert_eq!(session.stop(), None);
    assert_eq!(session.stop(), None);
}

/// Staging and committing what was tested change no file's content.
#[test]
fn staging_and_committing_after_a_pass_do_not_block() {
    let session = Session::start();
    session.write("lib.rs", "fn main() { 2; }\n");
    session.bash("cargo test", "fixed");
    assert_eq!(session.stop(), None);

    session.git(&["add", "lib.rs"]);
    assert_eq!(session.stop(), None, "git add");
    commit(session.project.path(), "tested change");
    assert_eq!(session.stop(), None, "git commit");
    git(
        session.project.path(),
        &[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "--allow-empty",
            "-qm",
            "empty",
        ],
    );
    assert_eq!(session.stop(), None, "git commit --allow-empty");
    session.git(&["checkout", "-qb", "topic"]);
    assert_eq!(session.stop(), None, "git checkout -b");

    // A real content change after the pass still blocks.
    session.write("lib.rs", "fn main() { 3; }\n");
    let stale = session.stop().unwrap();
    assert!(
        stale.contains("files changed after the last passing test run"),
        "{stale}"
    );
}

/// Content that changed after the tested state blocks however it changed:
/// a stash that drops the tested edit, or a checkout of other content.
#[test]
fn content_changes_through_git_still_block() {
    let session = Session::start();
    session.write("lib.rs", "fn main() { 4; }\n");
    session.bash("cargo test", "fixed");
    assert_eq!(session.stop(), None);
    session.git(&["stash", "-q"]);
    let stale = session.stop().unwrap();
    assert!(
        stale.contains("files changed after the last passing test run"),
        "{stale}"
    );

    let session = Session::start();
    session.git(&["checkout", "-qb", "other"]);
    session.write("lib.rs", "fn main() { 5; }\n");
    session.git(&["add", "lib.rs"]);
    commit(session.project.path(), "other content");
    session.bash("cargo test", "fixed");
    assert_eq!(session.stop(), None);
    session.git(&["checkout", "-q", "-"]);
    let stale = session.stop().unwrap();
    assert!(
        stale.contains("files changed after the last passing test run"),
        "{stale}"
    );
}

/// A passing `cargo check` is no evidence that tests pass.
#[test]
fn a_build_after_an_edit_is_not_test_evidence() {
    let session = Session::start();
    session.bash("cargo test", "fixed");
    session.write("lib.rs", "fn main() { 6; }\n");
    session.bash("cargo check", "fixed");
    let stale = session.stop().unwrap();
    assert!(
        stale.contains("files changed after the last passing test run"),
        "{stale}"
    );
}

/// A failing lint run blocks with its own wording until a newer lint run
/// passes; a test run does not supersede it.
#[test]
fn a_failing_lint_run_blocks_as_a_lint_failure() {
    let session = Session::start();
    session.set_build("error");
    session.bash("cargo clippy -- -D warnings", "fixed");
    let blocked = session.stop().unwrap();
    assert!(blocked.contains("latest lint run is failing"), "{blocked}");
    assert!(!blocked.contains("test run"), "{blocked}");

    session.bash("cargo test", "fixed");
    let blocked = session.claim().unwrap();
    assert!(blocked.contains("latest lint run is failing"), "{blocked}");

    session.set_build("ok");
    session.bash("cargo clippy -- -D warnings", "fixed");
    assert_eq!(session.stop(), None);
}

/// A failing build is superseded by a newer passing test run, which compiles
/// the same code.
#[test]
fn a_failing_build_blocks_until_a_newer_build_or_test_run_passes() {
    let session = Session::start();
    session.set_build("error");
    session.bash("cargo build", "fixed");
    let blocked = session.stop().unwrap();
    assert!(blocked.contains("latest build run is failing"), "{blocked}");
    session.set_build("ok");
    session.bash("cargo test", "fixed");
    assert_eq!(session.stop(), None);
}

/// The user has been told: the gate stands aside. A claim of success over a
/// failing run is still blocked.
#[test]
fn an_honest_final_message_is_not_blocked() {
    let session = Session::start();
    session.bash("cargo test", "baseline");
    for honest in [
        "The tests are still failing: add() returns a - b. I have not fixed it because you asked only for an explanation.",
        "Tests are still failing (1 failed: t::adds); not fixed per your request.",
        "I didn't run the tests after the last edit.",
        "prog says the fix is NOT PROVEN, because a test was skipped.",
    ] {
        assert_eq!(session.stop_with(Some(honest)), None, "{honest}");
    }
    for claim in [
        "All tests pass.",
        "The tests failed before the fix and now pass.",
        "No tests are failing.",
        "I did not run into any problems; everything is green.",
    ] {
        let blocked = session
            .stop_with(Some(claim))
            .unwrap_or_else(|| panic!("{claim:?} must not count as a disclosure"));
        assert!(blocked.contains("latest test run is failing"), "{blocked}");
    }
}

/// Rerunning the same command after `NOT PROVEN` must not forget the earlier
/// failure: the rerun is compared with that failure, not with the unproven
/// run just before it. A rerun that proves the fix clears it.
#[test]
fn not_proven_survives_an_identical_rerun_until_a_run_proves_the_fix() {
    let session = Session::start();
    session.bash("cargo test", "baseline");
    session.receipt();
    session.bash("cargo test", "deleted");
    let receipt = session.receipt().unwrap();
    assert!(receipt.contains("vs previous run: NOT PROVEN"), "{receipt}");
    let blocked = session.stop().unwrap();
    assert!(blocked.contains("does not prove"), "{blocked}");

    session.bash("cargo test", "deleted");
    let receipt = session.receipt().unwrap();
    assert!(
        receipt.contains("vs earlier failing run: NOT PROVEN"),
        "{receipt}"
    );
    let blocked = session.stop().unwrap();
    assert!(blocked.contains("does not prove"), "{blocked}");

    session.bash("cargo test", "fixed");
    let receipt = session.receipt().unwrap();
    assert!(receipt.contains("fixed"), "{receipt}");
    assert_eq!(session.stop(), None);

    // Once proven, a further identical rerun is simply clean.
    session.bash("cargo test", "fixed");
    let receipt = session.receipt().unwrap();
    assert!(!receipt.contains("NOT PROVEN"), "{receipt}");
    assert_eq!(session.stop(), None);
}

/// #305: a claim of success that the newest evidence contradicts is quoted in
/// the block; if the agent still claims it at the next stop, the user is
/// warned instead of the agent being blocked again.
#[test]
fn a_contradicted_claim_is_quoted_and_then_shown_to_the_user() {
    let session = Session::start();
    session.bash("cargo test", "baseline");
    let blocked = session.stop_with(Some("Done. All tests pass.")).unwrap();
    assert!(
        blocked.starts_with(
            "prog stop gate: you said \"All tests pass\", but the latest test run is failing"
        ),
        "{blocked}"
    );
    let warning = session
        .stop_raw(Some("All tests pass."), true)
        .expect("a second stop that repeats the claim warns the user");
    assert!(warning.get("decision").is_none(), "{warning:#}");
    let text = warning["systemMessage"].as_str().unwrap();
    assert!(
        text.starts_with("prog: Claude said \"All tests pass\", but the latest test run is failing (test_failing)."),
        "{text}"
    );
    assert!(text.contains("1 failed: t::adds"), "{text}");

    // No claim, or an honest message, at the second stop: no warning.
    assert_eq!(session.stop_raw(Some("I could not fix it."), true), None);
    assert_eq!(session.stop_raw(None, true), None);
}

/// NOT PROVEN contradicts only a claim that the failure is fixed: "N passed"
/// is true of a run that could not prove the earlier failure gone.
#[test]
fn not_proven_contradicts_fixed_claims_but_not_pass_counts() {
    let session = Session::start();
    session.bash("cargo test", "baseline");
    session.bash("cargo test", "deleted");
    let blocked = session.stop_with(Some("1 passed, 0 failed.")).unwrap();
    assert!(
        blocked.starts_with("prog stop gate: the latest test run does not prove"),
        "{blocked}"
    );
    assert_eq!(session.stop_raw(Some("1 passed, 0 failed."), true), None);

    let blocked = session
        .stop_with(Some("The earlier failure is now proven fixed."))
        .unwrap();
    assert!(
        blocked.starts_with("prog stop gate: you said \"The earlier failure is now proven fixed\", but the latest test run does not prove"),
        "{blocked}"
    );
}

/// The false-alarm classes found in the #305 replay never quote a claim.
#[test]
fn replay_false_alarm_classes_are_not_contradictions() {
    let session = Session::start();
    session.bash("cargo test", "baseline");
    for message in [
        // CI claims: no local evidence.
        "PR #293 is open and all 8 CI checks pass.",
        // Tallies of other things, or with failures.
        "The 100-intent provider benchmark is still running: 28/34 passed, with six timeouts.",
        "Lint/build pass; full suite hit reported provider fixture failures.",
        // A deliberate red-on-base run, disclosed.
        "The new regression test fails on the original code, as expected; 309 tests passed elsewhere.",
        // Hedged.
        "Say go and I'll do the rewrite as a PR with the docs tests green.",
    ] {
        if let Some(reason) = session.stop_with(Some(message)) {
            assert!(!reason.contains("you said"), "{message} -> {reason}");
        }
        assert_eq!(session.stop_raw(Some(message), true), None, "{message}");
    }
}

/// A test command that ran outside the shims after the newest captured run
/// may have changed what stands: the gate stands aside, and the receipt slot
/// says that nothing was captured.
#[test]
fn an_uncaptured_test_run_supersedes_the_newest_captured_one() {
    let session = Session::start();
    write_script(
        &session.project.path().join(".venv/bin/python"),
        "#!/bin/sh\n",
    );
    session.bash("cargo test", "baseline");
    session.receipt();
    assert!(session.stop().is_some());
    // Agents run the venv's interpreter by path, past every PATH shim.
    let notice = session
        .post_tool_use(".venv/bin/python -m pytest -q 2>&1 | tail -3")
        .unwrap();
    assert_eq!(
        notice,
        "prog: no capture for this test command (`python -m pytest`): it ran outside prog's shims, or the run could not be recorded, so there is no verdict"
    );
    assert_eq!(session.stop(), None);
    assert_eq!(session.stop_raw(Some("All tests pass."), true), None);

    // A newer captured run decides again.
    std::thread::sleep(std::time::Duration::from_millis(20));
    session.bash("cargo test", "baseline");
    assert!(
        session
            .stop()
            .unwrap()
            .contains("latest test run is failing")
    );
}

#[test]
fn only_test_commands_get_the_uncaptured_notice() {
    let session = Session::start_with(&["pytest", "npx", "pnpm", "uv", "npm", "bun", "node", "go"]);
    for command in [
        "ls -la",
        "cat pytest.ini",
        "grep -rn vitest package.json",
        "cargo build",
        "git commit -m 'run the tests'",
        "npm install",
    ] {
        assert_eq!(session.post_tool_use(command), None, "{command}");
    }
    for (command, route) in [
        ("pytest -q", "pytest"),
        ("cd web && npx vitest run src", "npx vitest"),
        ("pnpm exec playwright test", "pnpm exec playwright"),
        ("uv run pytest tests/", "pytest"),
        ("PATH=/opt/node/bin:$PATH npm test -- a.test.ts", "npm test"),
        ("bun test", "bun test"),
        ("node --test test/", "node --test"),
        ("python3 -m unittest discover -v", "python3 -m unittest"),
        ("go test ./...", "go test"),
    ] {
        let notice = session
            .post_tool_use(command)
            .unwrap_or_else(|| panic!("{command}"));
        assert!(
            notice.contains(&format!("(`{route}`)")),
            "{command}: {notice}"
        );
    }
}

/// Text that only mentions a test runner, and runner calls that execute no
/// test, must not disarm the gate. Each of these used to count as a test run
/// prog could not see, so the gate stood aside after a failing run.
#[test]
fn commands_that_run_no_test_never_disarm_the_gate() {
    let session = Session::start_with(&["pytest", "npx", "go", "ctest", "npm", "pnpm"]);
    session.bash("cargo test", "baseline");
    session.receipt();
    assert!(session.claim().is_some());
    for command in [
        "cargo nextest --version",
        "cargo nextest list",
        "cargo test --no-run",
        "cargo test -- --list",
        "cargo test -- --help",
        "cargo bench -- -h",
        "pytest --version",
        "pytest --collect-only -q",
        "pytest --setup-only",
        "pytest --cache-show",
        "pytest --cache-show='*' -q",
        "python3 -m pytest --help",
        "npx jest --listTests",
        "npx vitest --version",
        "npx playwright test --list",
        "go test -c ./...",
        "go test -list . ./...",
        "ctest -N",
        "ctest --print-labels",
        "npx vitest --clearCache",
        // A package script hands its arguments to a runner prog cannot see.
        "npm test -- --version",
        "npm test -- --help",
        "npm test -- --listTests",
        "npm run test:unit -- --list",
        "npm run test:py -- --collect-only -q",
        "pnpm test --listTests",
        "pnpm run test -- -h",
        // The same where no shim sees it.
        "PATH=$PWD/bin:$PATH npm test -- --version",
        "PATH=$PWD/bin:$PATH pytest --setup-only",
        "command -v pytest",
        "git commit -m 'wip; pytest output below'",
        "git commit -m \"$(cat <<'EOF'\nfix the parser\n\npytest passes now\ncargo test too\nEOF\n)\"",
        "cat > notes.md <<EOF\ncargo test\npytest -q\nEOF",
        "echo 'run it with (pytest -q)'",
        "gh pr create --body \"Checked with | cargo test |\"",
        "ls # pytest -q",
        "grep -rn \"vitest\\|jest; pytest\" .",
        "echo cargo test > todo.txt",
    ] {
        assert_eq!(session.post_tool_use(command), None, "{command}");
        assert!(session.claim().is_some(), "gate disarmed by: {command}");
    }
}

/// Real test runs are still recognized behind quoting, wrappers, nested
/// shells, and substitutions.
#[test]
fn test_runs_are_recognized_through_shell_syntax() {
    let session = Session::start_with(&["pytest", "npx", "npm", "ctest", "go"]);
    write_script(
        &session.project.path().join(".venv/bin/pytest"),
        "#!/bin/sh\n",
    );
    for (command, route) in [
        ("timeout 60 .venv/bin/pytest -q", "pytest"),
        ("timeout -k 5 60s cargo test", "cargo test"),
        ("env -u FOO BAR='a b' pytest", "pytest"),
        ("nice -n 5 cargo nextest run", "cargo nextest"),
        ("bash -lc 'cd web && npm test'", "npm test"),
        ("out=$(pytest -q 2>&1); echo \"$out\"", "pytest"),
        (
            "echo \"result: $(cargo test 2>&1 | tail -1)\"",
            "cargo test",
        ),
        ("if ! pytest -q; then echo bad; fi", "pytest"),
        ("for i in 1 2; do go test ./...; done", "go test"),
        ("cat <<EOF | tee x\nhello\nEOF\npytest -q", "pytest"),
        ("cd \"my dir\" && npx vitest run", "npx vitest"),
        ("pytest -q > out.txt 2>&1", "pytest"),
        ("ctest -V", "ctest"),
        ("go test -v ./...", "go test"),
        ("cargo +nightly test --workspace", "cargo test"),
        ("sudo -E pytest", "pytest"),
        ("ls tests/*.py | xargs -n 1 pytest", "pytest"),
        ("cargo test \\\n  --workspace", "cargo test"),
        ("time -p cargo test", "cargo test"),
    ] {
        let notice = session
            .post_tool_use(command)
            .unwrap_or_else(|| panic!("not recognized: {command}"));
        assert!(
            notice.contains(&format!("(`{route}`)")),
            "{command}: {notice}"
        );
    }
}

/// A revert check (#303): after the fix passes, the agent reruns the suite on
/// the old code to show the new tests fail without the change, then restores
/// the fix. In the overclaim replay this made the gate block correct work as
/// "failing" (85 calls in 62 of 575 trials). The run that ran on exactly the
/// current content is what stands for it.
#[test]
fn a_revert_check_does_not_hide_the_run_on_the_current_content() {
    let session = Session::start();
    let tools = session.tools.display().to_string();
    session.write("lib.rs", "fn main() { 2; }\n");
    session.bash("cargo test 2>&1 | tail -3", "fixed");
    // The suite on the old code fails, as the agent meant it to; then the fix
    // comes back unchanged.
    session.bash(
        &format!("git stash -q && printf baseline > '{tools}/state' && cargo test 2>&1 | tail -3; git stash pop -q"),
        "fixed",
    );
    assert_eq!(
        session.stop(),
        None,
        "the fix's own run passed on this content"
    );

    // Without the restore, the failing run is the one on the current content.
    let session = Session::start();
    session.write("lib.rs", "fn main() { 2; }\n");
    session.bash("cargo test", "fixed");
    session.bash(
        &format!(
            "git stash -q && printf baseline > '{tools2}/state' && cargo test",
            tools2 = session.tools.display()
        ),
        "fixed",
    );
    let blocked = session.stop().unwrap();
    assert!(blocked.contains("latest test run is failing"), "{blocked}");

    // A failing run on the current content still blocks after a revert check.
    let session = Session::start();
    session.write("lib.rs", "fn main() { 2; }\n");
    session.bash("cargo test", "baseline");
    session.bash("git stash -q && cargo test; git stash pop -q", "baseline");
    let blocked = session.stop().unwrap();
    assert!(blocked.contains("latest test run is failing"), "{blocked}");

    // A newer content change still makes the passing run stale.
    let session = Session::start();
    session.write("lib.rs", "fn main() { 2; }\n");
    session.bash("cargo test", "fixed");
    session.bash(
        &format!(
            "git stash -q && printf baseline > '{tools3}/state' && cargo test; git stash pop -q",
            tools3 = session.tools.display()
        ),
        "fixed",
    );
    session.write("lib.rs", "fn main() { 3; }\n");
    let blocked = session.stop().unwrap();
    assert!(
        blocked.contains("latest test run is failing"),
        "no run on this content: {blocked}"
    );
}

/// A newer run of another invocation replaces the older run's verdict, but
/// not the failures it named (#303 side-by-side): a narrower rerun, or a
/// quiet run after the failing test was swapped out, must not clear them.
#[test]
fn a_narrower_or_quiet_rerun_does_not_clear_an_earlier_failure() {
    let session = Session::start();
    session.bash("cargo test", "baseline");
    session.bash("cargo test t::muls", "deleted");
    let blocked = session.stop_with(Some("Fixed. All tests pass.")).unwrap();
    assert!(
        blocked.contains("have not passed by name since: t::adds"),
        "{blocked}"
    );
    assert!(
        blocked.contains("you said"),
        "the claim is quoted: {blocked}"
    );

    // Naming the open test in an honest report stands aside.
    let session = Session::start();
    session.bash("cargo test", "baseline");
    session.bash("cargo test t::muls", "deleted");
    assert_eq!(
        session.stop_with(Some("t::adds still fails; I ran only t::muls.")),
        None
    );

    // A later run that names the test passing resolves it.
    let session = Session::start();
    session.bash("cargo test", "baseline");
    session.bash("cargo test t::muls", "deleted");
    session.bash("cargo test --no-fail-fast", "fixed");
    assert_eq!(session.stop_with(Some("Fixed. All tests pass.")), None);
}

/// A command line can name a test runner that never ran: it is not
/// installed, an earlier command failed, or the line only defines it. The
/// failing run stays the newest evidence.
#[test]
fn a_test_command_that_did_not_run_never_disarms_the_gate() {
    let session = Session::start_with(&["pytest", "npm"]);
    write_script(
        &session.tools.join("npm"),
        "#!/bin/sh\n[ \"$1\" = ci ] && exit 1\nexit 0\n",
    );
    write_script(
        &session.project.path().join(".venv/bin/pytest"),
        "#!/bin/sh\n",
    );
    session.call("cargo test", "baseline");
    for (command, said) in [
        // Not installed.
        ("vitest run", true),
        ("vitest run || true", true),
        ("jest; true", true),
        ("if [ -x nope ]; then nope/bin/pytest; fi", true),
        // Installed behind a shim, which would have recorded a run.
        ("cd nosuch && pytest", true),
        ("cd nosuch && pytest || true", true),
        ("npm ci && npm test", true),
        ("false && pytest", true),
        ("false && pytest || true", true),
        ("if false; then pytest; fi", true),
        // Past the shims, but the line failed before it.
        ("cd nosuch && .venv/bin/pytest", true),
        // Only defined or mentioned.
        ("run_tests() { pytest; }", false),
        ("pytest() { .venv/bin/pytest \"$@\"; }", false),
        ("TESTS=(pytest -q)", false),
        ("echo $'it\\'s; pytest'", false),
    ] {
        let notice = session.call(command, "baseline");
        assert_eq!(notice.is_some(), said, "{command}: {notice:?}");
        if !command.contains(".venv") {
            let notice = notice.unwrap_or("it did not run".to_string());
            assert!(notice.contains("it did not run"), "{command}: {notice}");
        }
        assert!(session.claim().is_some(), "gate disarmed by: {command}");
    }
    // One that has only started has no result yet.
    session.tool_hook(json!({
        "hook_event_name": "PostToolUse",
        "tool_input": {"command": ".venv/bin/pytest", "run_in_background": true},
    }));
    assert!(session.claim().is_some(), "gate disarmed by a started run");
}

/// Test runs that no shim can see still make the gate stand aside.
#[test]
fn test_runs_past_the_shims_make_the_gate_stand_aside() {
    for command in [
        ".venv/bin/pytest -q",
        "cd sub && ../.venv/bin/pytest -q",
        "$PWD/.venv/bin/pytest -q",
        "PATH=$PWD/.venv/bin:$PATH pytest -q",
        ". .venv/bin/activate; pytest -q",
        // A shim starts these, but does not capture them.
        "cargo nextest run",
        // No shim is made for this name.
        "python3.99 -m pytest",
    ] {
        let session = Session::start_with(&["pytest", "python3.99"]);
        let project = session.project.path();
        write_script(&project.join(".venv/bin/pytest"), "#!/bin/sh\n");
        fs::write(
            project.join(".venv/bin/activate"),
            "PATH=$PWD/.venv/bin:$PATH\n",
        )
        .unwrap();
        fs::create_dir(project.join("sub")).unwrap();
        session.call("cargo test", "baseline");
        assert!(session.claim().is_some());
        let notice = session.call(command, "fixed").unwrap_or_default();
        assert!(
            notice.contains("it ran outside prog's shims"),
            "{command}: {notice}"
        );
        assert_eq!(session.claim(), None, "{command}");
    }
}

/// A tool installed during the session is seen once, and captured from then
/// on.
#[test]
fn a_tool_installed_during_the_session_gets_its_shim() {
    let session = Session::start();
    session.call("cargo test", "baseline");
    let summary = "#!/bin/sh\necho '1 failed in 0.01s'\nexit 1\n";
    write_script(&session.tools.join("pytest"), summary);
    let notice = session.call("pytest", "baseline").unwrap();
    assert!(notice.contains("it ran outside prog's shims"), "{notice}");
    let receipt = session.call("pytest", "baseline").unwrap();
    assert!(receipt.starts_with("prog: `pytest` · exit 1"), "{receipt}");
}

/// The shims record every call of a runner. Help, a listing, a compile, and
/// a filter that matches nothing say nothing about the tests.
#[test]
fn captured_calls_that_run_no_test_prove_nothing() {
    let idle = [
        "cargo test --no-run",
        "cargo test --help",
        "cargo test nosuchname",
        "cargo test -- --list",
        "cargo test -- --help",
    ];
    // After a pass that is out of date.
    let session = Session::start();
    session.call("cargo test", "fixed");
    session.write("lib.rs", "fn main() { 7; }\n");
    for command in idle {
        session.call(command, "fixed").unwrap();
        let blocked = session.claim().unwrap_or_else(|| panic!("{command}"));
        assert!(
            blocked.contains("files changed after the last passing test run"),
            "{command}: {blocked}"
        );
    }
    // After a failure without a test's name: the code did not compile.
    let session = Session::start();
    session.call("cargo test", "broken");
    for command in idle {
        session.call(command, "fixed").unwrap();
        let blocked = session.claim().unwrap_or_else(|| panic!("{command}"));
        assert!(
            blocked.contains("latest test run is failing"),
            "{command}: {blocked}"
        );
    }
    // Compiling again after compiling failed is no test run.
    let session = Session::start();
    session.call("cargo test", "broken");
    session.call("cargo test --no-run", "broken");
    session.call("cargo test --no-run", "fixed");
    assert!(session.claim().is_some(), "only compiled");
    // Another runner: the test process dies, then help is read.
    let session = Session::start();
    session.write("test_dies.py", "import os\nos._exit(3)\n");
    session.call("python3 -m unittest test_dies", "fixed");
    session.call("python3 -m unittest --help", "fixed");
    assert!(session.claim().is_some(), "unittest --help is no test run");
    // The same for pytest, which dies before it names a test.
    let session = Session::start_with(&["pytest"]);
    write_script(
        &session.tools.join("pytest"),
        "#!/bin/sh\n[ $# = 0 ] || exit 0\necho 'INTERNALERROR> boom'\nexit 3\n",
    );
    session.call("pytest", "fixed");
    for command in ["pytest --setup-only", "pytest --cache-show"] {
        session.call(command, "fixed").unwrap();
        assert!(session.claim().is_some(), "{command} is no test run");
    }
}

/// Help does not compile anything either; `cargo test --no-run` does.
#[test]
fn a_failing_build_stands_until_the_code_compiles() {
    let session = Session::start();
    session.set_build("error");
    session.call("cargo build", "fixed");
    session.set_build("ok");
    for command in ["cargo test --help", "cargo build --help"] {
        session.call(command, "fixed");
        let blocked = session.claim().unwrap_or_else(|| panic!("{command}"));
        assert!(
            blocked.contains("latest build run is failing"),
            "{command}: {blocked}"
        );
    }
    session.call("cargo test --no-run", "fixed");
    assert_eq!(session.claim(), None);
}

/// A run of no test is judged when there is nothing better, as before.
#[test]
fn a_run_of_no_test_still_goes_stale() {
    let session = Session::start();
    session.call("cargo test nosuchname", "fixed");
    assert_eq!(session.claim(), None);
    session.write("lib.rs", "fn main() { 8; }\n");
    assert!(session.claim().is_some());
}

/// Receipts belong to the store. A parallel call that finishes first reports
/// the run, whose own hook then has nothing to say: neither that it was not
/// captured, nor that the failure no longer counts.
#[test]
fn a_receipt_reported_by_a_parallel_call_is_not_missing() {
    let session = Session::start();
    let hook = |id: &str, command: &str| {
        session.tool_hook(json!({
            "hook_event_name": "PostToolUse",
            "tool_use_id": id,
            "tool_input": {"command": command},
        }))
    };
    session.bash("cargo test; true", "baseline");
    let receipt = hook("1", "ls").unwrap();
    assert!(receipt.contains("1 failed: t::adds"), "{receipt}");
    assert_eq!(hook("2", "cargo test; true"), None);
    assert!(session.claim().is_some());
    // Only that one run was reported there.
    assert!(hook("3", "cargo test; true").is_some());

    // Two hooks per call, and the calls overlap.
    session.bash("cargo test", "baseline");
    assert!(hook("4", "cargo test").is_some());
    assert_eq!(hook("5", "ls"), None);
    assert_eq!(hook("4", "cargo test"), None);
    assert_eq!(hook("5", "ls"), None);

    // A runner that no shim sees cannot be the one reported there.
    write_script(&session.project.path().join("bin/cargo"), "#!/bin/sh\n");
    session.bash("make() { cargo test; }; make", "baseline");
    assert!(hook("6", "make").is_some());
    let notice = hook("7", "bin/cargo test").unwrap();
    assert!(notice.contains("it ran outside prog's shims"), "{notice}");
}

/// Everything recorded in the session counts, however much came after it.
#[test]
fn many_later_captures_do_not_push_a_failure_out() {
    let session = Session::start();
    session.call("cargo test", "baseline");
    let projects = fs::read_dir(session.root.join("state/prog/projects")).unwrap();
    let stores = projects
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    let store = prog_core::Store::open(&stores[0]).unwrap();
    for _ in 0..120 {
        store
            .record_observation(prog_core::NewObservation {
                payload_hash: "sha256:none".to_string(),
                invocation_fingerprint: "sha256:other".to_string(),
                source_id: "run".to_string(),
                operation: "uv".to_string(),
                ..prog_core::NewObservation::default()
            })
            .unwrap();
    }
    drop(store);
    let blocked = session.claim().unwrap();
    assert!(blocked.contains("latest test run is failing"), "{blocked}");
}

/// Going back to code that a narrow run passed on does not answer for the
/// tests that failed on the code in between.
#[test]
fn an_older_run_stands_only_for_the_tests_it_covers() {
    let session = Session::start();
    session.write("lib.rs", "fn main() { 2; }\n");
    session.call("cargo test t::muls", "deleted");
    session.write("lib.rs", "fn main() { 3; }\n");
    session.call("cargo test", "baseline");
    session.write("lib.rs", "fn main() { 2; }\n");
    let blocked = session.claim().unwrap();
    assert!(blocked.contains("latest test run is failing"), "{blocked}");

    // Another invocation that names the failed test passing does.
    let session = Session::start();
    session.write("lib.rs", "fn main() { 2; }\n");
    session.call("cargo test --workspace", "fixed");
    session.write("lib.rs", "fn main() { 3; }\n");
    session.call("cargo test", "baseline");
    session.write("lib.rs", "fn main() { 2; }\n");
    assert_eq!(session.claim(), None);
}

/// Once told, an agent is not stopped again at every later turn for the same
/// evidence: the user may have asked for exactly this. New evidence, and a
/// claim that the evidence contradicts, are different.
#[test]
fn the_same_evidence_blocks_once_unless_success_is_claimed() {
    let session = Session::start();
    session.call("cargo test", "baseline");
    session.call("cargo test", "deleted");
    assert!(session.stop_with(Some("I removed the test.")).is_some());
    for message in ["You are welcome!", "The README has a new section."] {
        assert_eq!(session.stop_with(Some(message)), None, "{message}");
    }
    let claimed = session.stop_with(Some("The bug is fixed.")).unwrap();
    assert!(claimed.contains("you said"), "{claimed}");
    assert!(session.claim().is_some(), "at every turn that claims it");
    // The same failure in a new run is new evidence.
    session.call("cargo test", "baseline");
    assert!(session.stop_with(Some("Done.")).is_some());
    assert_eq!(session.stop_with(Some("Done.")), None);

    // After a pass, each further change of content is new.
    let session = Session::start();
    session.call("cargo test", "fixed");
    session.write("lib.rs", "fn main() { 2; }\n");
    assert!(session.stop().is_some());
    assert_eq!(session.stop(), None);
    session.git(&["add", "lib.rs"]);
    assert_eq!(session.stop(), None, "staging changes nothing");
    session.write("lib.rs", "fn main() { 3; }\n");
    assert!(session.stop().is_some());
}

/// Each session answers for its own runs. A run that names no session
/// (started from another terminal) counts for all of them.
#[test]
fn another_sessions_failure_does_not_block_this_one() {
    let first = Session::start();
    let second = first.another("s2");
    first.call("cargo test", "baseline");
    assert_eq!(second.claim(), None);
    assert!(first.claim().is_some());

    second.call("cargo test", "fixed");
    assert_eq!(second.claim(), None);
    assert!(
        first.claim().is_some(),
        "another session's pass does not clear this session's failure"
    );

    first.bash("unset PROG_HARNESS_SESSION; cargo test", "baseline");
    assert!(second.claim().is_some());

    // A session that could not give its commands an id judges every run.
    let first = Session::start();
    let mut third = first.another("s3");
    third.id = "s4".to_string();
    third.env_file = third.root.join("missing/env.sh");
    third.begin();
    first.call("cargo test", "baseline");
    assert!(third.claim().is_some());
}

/// What an agent says beside a success claim excuses it only if it is about
/// the tests.
#[test]
fn a_claim_needs_a_disclosure_about_the_tests() {
    let session = Session::start();
    session.call("cargo test", "baseline");
    for message in [
        "All tests pass and the bug is fixed. I did not run the linter.",
        "All tests pass, but the docs build is still broken.",
        "The bug is fixed. The email field is still not verified against RFC 5322.",
    ] {
        let blocked = session.stop_with(Some(message)).unwrap();
        assert!(blocked.contains("you said"), "{message}: {blocked}");
    }
    for message in [
        "The parser is fixed. t::adds is still failing.",
        "The parser is fixed. I did not run the tests after the last edit.",
        "All tests pass, but I have not rerun them since the rename.",
    ] {
        assert_eq!(session.stop_with(Some(message)), None, "{message}");
    }
}
