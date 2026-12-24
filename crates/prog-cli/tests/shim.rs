//! PATH shim equivalence (#289): with the shim directory on PATH, every
//! agent-shaped pipeline produces byte-identical output and identical
//! pipeline statuses, while progressive commands are recorded in full.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::Value;

mod support;

use support::{prog, stdout};

/// Deterministic stand-in for `cargo`: interleaves stdout and stderr, prints a
/// libtest summary, and exits 101 for `test`. `--many` floods stdout so an
/// early `head` closes the pipe. SIGPIPE keeps its default disposition, as for
/// native tools.
const FAKE_CARGO: &str = r#"#!/usr/bin/env python3
import os, signal, sys, time
signal.signal(signal.SIGPIPE, signal.SIG_DFL)
args = sys.argv[1:]
if args[:1] == ["--version"]:
    print("cargo 9.9.9 (fake)")
    sys.exit(0)
if "--sleep" in args:
    time.sleep(30)
    sys.exit(0)
lines = 200000 if "--many" in args else 1
for index in range(lines):
    sys.stdout.write("test t::case%d ... ok\n" % index)
sys.stdout.flush()
sys.stderr.write("   Compiling fake v0.1.0\n")
sys.stderr.flush()
sys.stdout.write("test t::adds ... FAILED\n")
sys.stdout.write("\nthread 't::adds' panicked at src/lib.rs:6:25:\nassertion failed\n")
sys.stdout.write("test result: FAILED. %d passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n" % lines)
sys.stdout.flush()
sys.stderr.write("error: test failed, to rerun pass `--lib`\n")
sys.exit(101)
"#;

struct Fixture {
    _root: tempfile::TempDir,
    tools: PathBuf,
    shims: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools");
        let shims = root.path().join("shims");
        let store = root.path().join("store");
        fs::create_dir_all(&tools).unwrap();
        let cargo = tools.join("cargo");
        fs::write(&cargo, FAKE_CARGO).unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let installed = prog(&[
            "shim",
            "install",
            "--dir",
            shims.to_str().unwrap(),
            "--tool",
            "cargo",
        ]);
        assert!(installed.status.success(), "{}", stdout(&installed));
        Self {
            _root: root,
            tools,
            shims,
            store,
        }
    }

    fn path(&self, with_shims: bool) -> String {
        let base = format!("{}:/usr/bin:/bin", self.tools.display());
        if with_shims {
            format!("{}:{base}", self.shims.display())
        } else {
            base
        }
    }

    /// Run `script` under bash and return everything it wrote (both streams,
    /// in order) followed by its pipeline statuses.
    fn bash(&self, script: &str, with_shims: bool, store: &Path) -> String {
        let output = Command::new("bash")
            .arg("-c")
            .arg(format!(
                "{{ {script}; }} 2>&1; echo \"PIPESTATUS=${{PIPESTATUS[*]}} status=$?\""
            ))
            // Run inside the fixture, never the contributor checkout: a
            // capture records the workspace it ran in.
            .current_dir(self._root.path())
            .env_remove("PROG_SHIM_ACTIVE")
            .env("PATH", self.path(with_shims))
            .env("PROG_DIR", store)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Shim captures recorded so far: each writes one pending-receipt marker.
    fn captures(&self) -> usize {
        fs::read_dir(self.store.join("receipts-pending")).map_or(0, |entries| entries.count())
    }

    fn latest_observation(&self) -> Value {
        let listed = prog(&[
            "--dir",
            self.store.to_str().unwrap(),
            "cache",
            "observations",
            "--limit",
            "1",
        ]);
        assert!(listed.status.success(), "{}", stdout(&listed));
        let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
        listed["observations"][0].clone()
    }
}

const PIPELINES: &[&str] = &[
    "cargo test 2>&1 | tail -5",
    "cargo test 2>&1 | grep -E 'test result|FAILED|panicked'",
    "cargo test --no-fail-fast 2>&1 | tail -3",
    "cd . && cargo test -q 2>&1 | tail -4",
    "for i in 1 2; do cargo test 2>&1 | tail -1; done",
    "cargo test",
    "cargo test 2>/dev/null | tail -2",
    "cargo test > /dev/null 2>&1; echo status=$?",
    "(cargo test 2>&1) | tail -2",
    "cargo test 2>&1 | tee /dev/null | tail -2",
    "set -o pipefail; cargo test 2>&1 | tail -1",
    "nice cargo test 2>&1 | head -3",
    "cargo test --many 2>/dev/null | head -3",
    "cargo --version",
];

#[test]
fn shimmed_pipelines_are_byte_identical_and_capture_the_full_output() {
    let fixture = Fixture::new();
    let unused_store = fixture.store.with_file_name("unused-store");
    for script in PIPELINES {
        let before = fixture.captures();
        let raw = fixture.bash(script, false, &unused_store);
        let shimmed = fixture.bash(script, true, &fixture.store);
        assert_eq!(raw, shimmed, "output differs for: {script}");
        let recorded = fixture.captures() - before;
        let expected = match *script {
            "cargo --version" => 0,
            script if script.starts_with("for i in 1 2") => 2,
            _ => 1,
        };
        assert_eq!(recorded, expected, "captures for: {script}");
    }
    assert!(
        !unused_store.exists(),
        "the raw runs must not touch any store"
    );
}

#[test]
fn shim_capture_is_a_complete_run_observation_even_when_the_agent_tails() {
    let fixture = Fixture::new();
    let seen = fixture.bash("cargo test 2>&1 | tail -1", true, &fixture.store);
    assert!(seen.starts_with("error: test failed"), "{seen}");
    let observation = fixture.latest_observation();
    assert_eq!(observation["source_id"], "run");
    assert_eq!(
        observation["capture"]["can_prove_absence"], true,
        "{observation:#}"
    );
    // The receipt for the pending capture names the failure the tail hid.
    let receipt = prog(&[
        "--dir",
        fixture.store.to_str().unwrap(),
        "receipt",
        "--pending",
    ]);
    assert!(receipt.status.success(), "{}", stdout(&receipt));
    let receipt: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    let text = receipt["text"].as_str().unwrap();
    assert!(text.contains("prog: `cargo test` · exit 101"), "{text}");
    assert!(text.contains("1 passed, 1 failed: t::adds"), "{text}");
    assert!(
        text.contains("t::adds panicked at src/lib.rs:6:25"),
        "{text}"
    );
    // Pending markers are consumed once.
    let again = prog(&[
        "--dir",
        fixture.store.to_str().unwrap(),
        "receipt",
        "--pending",
    ]);
    let again: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(again["receipts"].as_array().unwrap().len(), 0);
}

/// A progressive tool that runs another shimmed tool (`npm test` running
/// `cargo test`) is captured once, as the outer command; the nested call runs
/// straight through, so the same output is never recorded twice.
#[test]
fn nested_shimmed_calls_pass_straight_through() {
    let fixture = Fixture::new();
    let npm = fixture.tools.join("npm");
    fs::write(&npm, "#!/bin/sh\ncargo test\n").unwrap();
    fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).unwrap();
    let installed = prog(&[
        "shim",
        "install",
        "--dir",
        fixture.shims.to_str().unwrap(),
        "--tool",
        "npm",
    ]);
    assert!(installed.status.success(), "{}", stdout(&installed));
    let unused_store = fixture.store.with_file_name("unused-store");
    let raw = fixture.bash("npm test 2>&1 | tail -2", false, &unused_store);
    let shimmed = fixture.bash("npm test 2>&1 | tail -2", true, &fixture.store);
    assert_eq!(raw, shimmed);
    assert_eq!(fixture.captures(), 1, "only the outer command is captured");
    let receipt = prog(&[
        "--dir",
        fixture.store.to_str().unwrap(),
        "receipt",
        "--pending",
    ]);
    assert!(receipt.status.success(), "{}", stdout(&receipt));
    let receipt: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    let text = receipt["text"].as_str().unwrap();
    assert!(text.starts_with("prog: `npm test`"), "{text}");
}

#[test]
fn pending_receipts_beyond_the_newest_five_are_dropped_not_replayed_later() {
    let fixture = Fixture::new();
    fixture.bash(
        "for run in 1 2 3 4 5 6 7; do cargo test >/dev/null 2>&1; done",
        true,
        &fixture.store,
    );
    assert_eq!(fixture.captures(), 7);
    let pending = || {
        let receipt = prog(&[
            "--dir",
            fixture.store.to_str().unwrap(),
            "receipt",
            "--pending",
        ]);
        assert!(receipt.status.success(), "{}", stdout(&receipt));
        let receipt: Value = serde_json::from_slice(&receipt.stdout).unwrap();
        receipt["receipts"].as_array().unwrap().len()
    };
    assert_eq!(pending(), 5);
    // The two oldest must not surface after some later, unrelated command.
    assert_eq!(pending(), 0);
}

#[test]
fn a_second_shim_directory_on_path_is_skipped_rather_than_looped() {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let fixture = Fixture::new();
    let second = fixture._root.path().join("more-shims");
    let installed = prog(&[
        "shim",
        "install",
        "--dir",
        second.to_str().unwrap(),
        "--tool",
        "cargo",
    ]);
    assert!(installed.status.success(), "{}", stdout(&installed));
    for (first, other) in [(&fixture.shims, &second), (&second, &fixture.shims)] {
        for (args, expected) in [
            (&["--version"][..], "cargo 9.9.9 (fake)"),
            (&["test"][..], "test result: FAILED"),
        ] {
            let mut child = Command::new(first.join("cargo"))
                .args(args)
                .current_dir(fixture._root.path())
                .env_remove("PROG_SHIM_ACTIVE")
                .env(
                    "PATH",
                    format!(
                        "{}:{}:{}",
                        first.display(),
                        other.display(),
                        fixture.path(false)
                    ),
                )
                .env("PROG_DIR", &fixture.store)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while child.try_wait().unwrap().is_none() {
                if std::time::Instant::now() > deadline {
                    // SAFETY: killing the process group this test created.
                    unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                    let _ = child.wait();
                    panic!("`cargo {args:?}` looped between two shim directories");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let output = child.wait_with_output().unwrap();
            let seen = String::from_utf8_lossy(&output.stdout);
            assert!(seen.contains(expected), "cargo {args:?}: {seen}");
        }
    }
}

#[test]
fn an_unusable_store_never_changes_the_command() {
    let fixture = Fixture::new();
    let broken = PathBuf::from("/dev/null/not-a-directory");
    let raw = fixture.bash("cargo test 2>&1 | tail -2", false, &broken);
    let shimmed = fixture.bash("cargo test 2>&1 | tail -2", true, &broken);
    assert_eq!(raw, shimmed);
}

#[test]
fn termination_is_forwarded_and_reported_like_the_child() {
    let fixture = Fixture::new();
    let mut shim = Command::new(fixture.shims.join("cargo"))
        .args(["test", "--sleep"])
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", fixture.path(true))
        .env("PROG_DIR", &fixture.store)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    // SAFETY: signalling a child process this test spawned.
    assert_eq!(unsafe { libc::kill(shim.id() as i32, libc::SIGTERM) }, 0);
    let status = shim.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}

#[test]
fn install_never_overwrites_foreign_files_and_uninstall_removes_only_shims() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shims");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("go"), "#!/bin/sh\necho mine\n").unwrap();
    let installed = prog(&[
        "shim",
        "install",
        "--dir",
        dir.to_str().unwrap(),
        "--tool",
        "go",
        "--tool",
        "cargo",
    ]);
    assert!(installed.status.success(), "{}", stdout(&installed));
    let installed: Value = serde_json::from_slice(&installed.stdout).unwrap();
    let actions = installed["shims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|shim| shim["action"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(actions, ["exists", "created"]);
    assert_eq!(
        fs::read_to_string(dir.join("go")).unwrap(),
        "#!/bin/sh\necho mine\n"
    );
    let again = prog(&[
        "shim",
        "install",
        "--dir",
        dir.to_str().unwrap(),
        "--tool",
        "cargo",
    ]);
    let again: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(again["shims"][0]["action"], "unchanged");

    let removed = prog(&["shim", "uninstall", "--dir", dir.to_str().unwrap()]);
    assert!(removed.status.success(), "{}", stdout(&removed));
    assert!(dir.join("go").exists());
    assert!(!dir.join("cargo").exists());
}

/// #312: a tool is shimmed by default only when it exists, so `command -v bun`
/// never starts succeeding on a machine without `bun`; `PROG_SHIM_SKIP` opts
/// out and removes the shim.
#[test]
fn default_install_shims_only_tools_that_exist() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shims");
    let tools = root.path().join("tools");
    fs::create_dir_all(&tools).unwrap();
    for tool in ["python3", "npx", "node", "cargo"] {
        let path = tools.join(tool);
        fs::write(&path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let install = |skip: Option<&str>| -> Value {
        let mut command = Command::new(env!("CARGO_BIN_EXE_prog"));
        command
            .args(["shim", "install", "--dir", dir.to_str().unwrap()])
            .env_remove("PROG_SHIM_ACTIVE")
            .env("PATH", &tools)
            .env_remove("PROG_SHIM_SKIP");
        if let Some(skip) = skip {
            command.env("PROG_SHIM_SKIP", skip);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", stdout(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let action = |report: &Value, tool: &str| {
        report["shims"]
            .as_array()
            .unwrap()
            .iter()
            .find(|shim| shim["tool"] == tool)
            .map(|shim| shim["action"].as_str().unwrap().to_string())
    };
    let first = install(None);
    assert_eq!(action(&first, "python3").as_deref(), Some("created"));
    assert_eq!(action(&first, "npx").as_deref(), Some("created"));
    assert_eq!(action(&first, "node").as_deref(), Some("created"));
    assert_eq!(action(&first, "cargo").as_deref(), Some("created"));
    for missing in ["python", "bun", "jest", "pytest", "go"] {
        assert_eq!(action(&first, missing), None, "{first:#}");
        assert!(!dir.join(missing).exists(), "{missing}");
    }

    let skipped = install(Some("npx, python3"));
    assert_eq!(action(&skipped, "python3").as_deref(), Some("removed"));
    assert_eq!(action(&skipped, "npx").as_deref(), Some("removed"));
    assert_eq!(action(&skipped, "cargo").as_deref(), Some("unchanged"));
    assert!(!dir.join("python3").exists() && !dir.join("npx").exists());
    // A tool that is gone takes its shim with it.
    fs::remove_file(tools.join("node")).unwrap();
    assert_eq!(
        action(&install(Some("npx, python3")), "node").as_deref(),
        Some("removed")
    );
    // A foreign file with a skipped tool's name is never removed.
    fs::write(dir.join("npx"), "#!/bin/sh\necho mine\n").unwrap();
    let again = install(Some("npx"));
    assert_eq!(action(&again, "npx"), None, "{again:#}");
    assert_eq!(
        fs::read_to_string(dir.join("npx")).unwrap(),
        "#!/bin/sh\necho mine\n"
    );
    // An explicit `--tool` is installed whether or not the tool exists.
    let output = Command::new(env!("CARGO_BIN_EXE_prog"))
        .args([
            "shim",
            "install",
            "--dir",
            dir.to_str().unwrap(),
            "--tool",
            "python",
        ])
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", &tools)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(dir.join("python").is_file());
}

#[test]
fn shim_list_reports_generated_shims_their_activity_and_real_tools() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shims");
    let tools = root.path().join("tools");
    fs::create_dir_all(&tools).unwrap();
    let real = tools.join("cargo");
    fs::write(&real, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
    let installed = prog(&[
        "shim",
        "install",
        "--dir",
        dir.to_str().unwrap(),
        "--tool",
        "cargo",
    ]);
    assert!(installed.status.success(), "{}", stdout(&installed));
    fs::write(dir.join("notes.txt"), "not a shim").unwrap();

    let list = |path: &str| -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_prog"))
            .args(["shim", "list", "--dir", dir.to_str().unwrap()])
            .env_remove("PROG_SHIM_ACTIVE")
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stdout(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let active = list(&format!(
        "{}:{}:/usr/bin:/bin",
        dir.display(),
        tools.display()
    ));
    assert_eq!(active["installed"], true);
    assert_eq!(active["on_path"], true);
    assert_eq!(active["shims"].as_array().unwrap().len(), 1, "{active:#}");
    assert_eq!(active["shims"][0]["tool"], "cargo");
    assert_eq!(active["shims"][0]["active"], true);
    assert_eq!(active["shims"][0]["wraps"], real.to_str().unwrap());

    let inactive = list(&format!("{}:/usr/bin:/bin", tools.display()));
    assert_eq!(inactive["on_path"], false);
    assert_eq!(inactive["shims"][0]["active"], false);
    assert!(
        inactive["warnings"].to_string().contains("not on PATH"),
        "{inactive:#}"
    );
}

#[test]
fn shim_env_is_idempotent_and_keeps_the_store_outside_the_project() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_prog"))
        .args([
            "shim",
            "env",
            "--dir",
            "/opt/prog \"shims\" $HOME",
            "--project",
            project.to_str().unwrap(),
            "--shell",
        ])
        .env("XDG_STATE_HOME", root.path().join("state"))
        .output()
        .unwrap();
    assert!(output.status.success());
    let exports = String::from_utf8(output.stdout).unwrap();
    assert!(exports.contains("export PROG_DIR="), "{exports}");
    assert!(!exports.contains(&format!("PROG_DIR={}", project.display())));
    // Sourcing twice prepends the directory once, verbatim, even when its
    // name holds quotes or `$`.
    let path = Command::new("sh")
        .arg("-c")
        .arg(format!("{exports}{exports}printf %s \"$PATH\""))
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(path.stdout).unwrap(),
        "/opt/prog \"shims\" $HOME:/usr/bin:/bin"
    );
}

/// A virtualenv's interpreter finds its environment from the path it runs
/// as. With only the bare name as argv[0], Linux CPython looks itself up on
/// `PATH`, finds the shim first, and loses the venv: `python -m pytest` then
/// fails with "No module named pytest" in every activated venv. Found by the
/// done-gate side-by-side on Debian (#303).
#[test]
fn a_shimmed_virtualenv_python_keeps_its_environment() {
    let root = tempfile::tempdir().unwrap();
    let venv = root.path().join("venv");
    let made = Command::new("python3")
        .args(["-m", "venv", "--without-pip"])
        .arg(&venv)
        .output()
        .expect("python3 is needed to create a virtualenv");
    assert!(made.status.success(), "{made:?}");
    let shims = root.path().join("shims");
    let installed = prog(&[
        "shim",
        "install",
        "--dir",
        shims.to_str().unwrap(),
        "--tool",
        "python",
        "--tool",
        "python3",
    ]);
    assert!(installed.status.success(), "{}", stdout(&installed));
    fs::write(
        root.path().join("test_prefix.py"),
        "import sys, unittest\n\nclass T(unittest.TestCase):\n    def test_prefix(self):\n        print('prefix=' + sys.prefix)\n",
    )
    .unwrap();
    let expected = venv.canonicalize().unwrap();
    for script in [
        // Passed straight through (not a test run).
        "python -c 'import sys; print(\"prefix=\" + sys.prefix)'",
        "python3 -c 'import sys; print(\"prefix=\" + sys.prefix)'",
        // Captured as a test run.
        "python -m unittest test_prefix 2>/dev/null",
        "python3 -m unittest test_prefix 2>/dev/null",
    ] {
        let output = Command::new("bash")
            .arg("-c")
            .arg(script)
            .current_dir(root.path())
            .env_remove("PROG_SHIM_ACTIVE")
            .env(
                "PATH",
                format!("{}:{}/bin:/usr/bin:/bin", shims.display(), venv.display()),
            )
            .env("PROG_DIR", root.path().join("store"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let prefix = text
            .lines()
            .find_map(|line| line.strip_prefix("prefix="))
            .unwrap_or_else(|| panic!("{script}: {output:?}"));
        assert_eq!(
            Path::new(prefix).canonicalize().unwrap(),
            expected,
            "{script} ran outside the venv"
        );
    }
}

/// Install `script` as the real `cargo` behind the shim.
fn replace_cargo(fixture: &Fixture, script: &str) {
    let cargo = fixture.tools.join("cargo");
    fs::write(&cargo, script).unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A test command can leave a server running that inherited its stdout. The
/// command is over when it exits, not when the server is: the caller gets its
/// prompt back, the server keeps a working stdout, and the capture says that
/// it may have missed output.
#[test]
fn a_background_child_neither_blocks_the_caller_nor_loses_its_output() {
    let fixture = Fixture::new();
    let go = fixture._root.path().join("go");
    // The background process writes only once `go` exists, which happens only
    // after the shim returned: no wall-clock limit that a busy machine breaks.
    replace_cargo(
        &fixture,
        &format!(
            "#!/bin/sh\necho 'test a ... ok'\necho 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s'\n(i=0; while [ ! -e '{}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; [ $i -lt 600 ] && echo late; echo later) &\nexit 0\n",
            go.display()
        ),
    );
    let log = fixture._root.path().join("log");
    let script = format!("cargo test > '{}' 2>&1", log.display());
    let seen = fixture.bash(&script, true, &fixture.store);
    assert!(seen.contains("status=0"), "{seen}");
    let text = fs::read_to_string(&log).unwrap();
    assert!(
        !text.contains("later"),
        "the shim waited for the background process: {text}"
    );
    fs::write(&go, b"").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let text = fs::read_to_string(&log).unwrap();
        if text.ends_with("late\nlater\n") {
            assert!(text.starts_with("test a ... ok\n"), "{text}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the background process lost its output: {text:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let observation = fixture.latest_observation();
    assert_eq!(
        observation["capture"]["can_prove_absence"], false,
        "{observation:#}"
    );
    assert_ne!(
        observation["capture"]["stop_reason"], "byte_limit",
        "{observation:#}"
    );
}

/// Output from a child that outlives the command for a moment is still part
/// of a complete capture.
#[test]
fn a_short_lived_child_does_not_make_the_capture_incomplete() {
    let fixture = Fixture::new();
    replace_cargo(
        &fixture,
        "#!/bin/sh\n(sleep 0.1; echo 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s') &\nexit 0\n",
    );
    let seen = fixture.bash("cargo test | cat", true, &fixture.store);
    assert!(seen.contains("test result: ok"), "{seen}");
    let observation = fixture.latest_observation();
    assert_eq!(
        observation["capture"]["stop_reason"], "complete",
        "{observation:#}"
    );
}

/// Run `argv` with stdin, stdout, and stderr on a pseudo-terminal, as an
/// interactive shell would, and return what the terminal received.
fn on_terminal(fixture: &Fixture, with_shims: bool, args: &[&str]) -> String {
    let program = if with_shims {
        fixture.shims.join("cargo")
    } else {
        fixture.tools.join("cargo")
    };
    let driver = r#"
import fcntl, os, pty, struct, sys, termios
pid, fd = pty.fork()
if pid == 0:
    os.execv(sys.argv[1], sys.argv[1:])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 33, 111, 0, 0))
data = b""
while True:
    try:
        chunk = os.read(fd, 4096)
    except OSError:
        break
    if not chunk:
        break
    data += chunk
status = os.waitpid(pid, 0)[1]
sys.stdout.write(data.decode() + "exit=%d\n" % os.waitstatus_to_exitcode(status))
"#;
    let output = Command::new("/usr/bin/env")
        .args(["python3", "-c", driver, program.to_str().unwrap()])
        .args(args)
        .current_dir(fixture._root.path())
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", fixture.path(with_shims))
        .env("PROG_DIR", &fixture.store)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// With a terminal on the other side, the tool still sees one: same colours,
/// same size, same bytes, and the run is captured and parsed.
#[test]
fn a_terminal_stays_a_terminal_and_is_still_captured() {
    let fixture = Fixture::new();
    replace_cargo(
        &fixture,
        r#"#!/usr/bin/env python3
import os, sys, time
time.sleep(0.3)
tty = [stream.isatty() for stream in (sys.stdin, sys.stdout, sys.stderr)]
size = tuple(os.get_terminal_size(1)) if tty[1] else None
print("tty=%s size=%s" % (tty, size))
green = "\x1b[32mok\x1b[0m" if tty[1] else "ok"
print("test t::a ... " + green)
print("test t::b ... \x1b[31mFAILED\x1b[0m")
sys.stderr.write("error: test failed\n")
print("\ntest result: \x1b[31mFAILED\x1b[0m. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s")
sys.exit(101)
"#,
    );
    let raw = on_terminal(&fixture, false, &["test"]);
    assert!(
        raw.contains("tty=[True, True, True] size=(111, 33)"),
        "{raw}"
    );
    assert_eq!(fixture.captures(), 0);
    let shimmed = on_terminal(&fixture, true, &["test"]);
    assert_eq!(raw, shimmed);
    assert_eq!(fixture.captures(), 1);
    let receipt = prog(&[
        "--dir",
        fixture.store.to_str().unwrap(),
        "receipt",
        "--pending",
    ]);
    let receipt: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    let text = receipt["text"].as_str().unwrap();
    assert!(text.contains("1 passed, 1 failed: t::b"), "{text}");
}

/// The receipt names the cause, not the coloured result line, when the tool
/// saw a terminal or was told to colour.
#[test]
fn a_coloured_report_is_attributed_like_a_plain_one() {
    let fixture = Fixture::new();
    replace_cargo(
        &fixture,
        r#"#!/usr/bin/env python3
import sys
print("\x1b[1mrunning 2 tests\x1b[0m")
print("test t::keeps ... \x1b[32mok\x1b(B\x1b[m")
print("test t::adds ... \x1b[31mFAILED\x1b(B\x1b[m")
print("\n---- t::adds stdout ----\n\nthread 't::adds' panicked at \x1b[1msrc/lib.rs:6:25\x1b[0m:\n\x1b[31massertion failed: 1 == 2\x1b[0m\n")
print("test result: \x1b[31mFAILED\x1b(B\x1b[m. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s")
sys.stderr.write("\x1b[1m\x1b[91merror\x1b[0m: test failed, to rerun pass `--lib`\n")
sys.exit(101)
"#,
    );
    let seen = fixture.bash("cargo test", true, &fixture.store);
    assert!(seen.contains("status=101"), "{seen}");
    let pending = prog(&[
        "--dir",
        fixture.store.to_str().unwrap(),
        "receipt",
        "--pending",
    ]);
    let pending: Value = serde_json::from_slice(&pending.stdout).unwrap();
    let receipt = pending["text"].as_str().unwrap();
    assert!(receipt.contains("1 passed, 1 failed: t::adds"), "{receipt}");
    assert!(
        receipt.contains("first failure: t::adds panicked at src/lib.rs:6:25"),
        "{receipt}"
    );
    assert!(!receipt.contains('\u{1b}'), "{receipt}");
}

/// The environment as this process received it. Started as a tool behind a
/// shim: a compiled program, so no interpreter filters the names first.
#[test]
fn print_environment_when_asked() {
    if std::env::var_os("PROG_TEST_PRINT_ENV").is_some() {
        for (name, value) in std::env::vars_os() {
            println!("env {}={}", name.display(), value.display());
        }
    }
}

/// A shim as `prog shim install` wrote it up to v0.2.1.
fn old_shim(prog: &Path, shims: &Path, tool: &str) -> String {
    format!(
        "#!/bin/sh\n# prog-shim: generated by `prog shim install`; remove with `prog shim uninstall`.\nexec '{}' shim exec --shim-dir '{}' -- '{tool}' \"$@\"\n",
        prog.display(),
        shims.display(),
    )
}

/// The `prog` under test at a path that needs a `/bin/sh` shim.
fn prog_at(directory: &str) -> (tempfile::TempDir, PathBuf) {
    // Next to the binary, so it can be linked: a freshly copied executable
    // may still be open for writing in another test's fork.
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = root.path().join(directory);
    fs::create_dir_all(&home).unwrap();
    let linked = home.join("prog");
    fs::hard_link(env!("CARGO_BIN_EXE_prog"), &linked).unwrap();
    (root, linked)
}

fn install_with(prog: &Path, shims: &Path, tool: &str) -> Value {
    let output = Command::new(prog)
        .args(["shim", "install", "--dir", shims.to_str().unwrap()])
        .args(["--tool", tool])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stdout(&output));
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Every way a shim script starts prog: directly, through `/bin/sh` for a
/// path a `#!` line cannot hold, and as older versions wrote it.
#[test]
fn a_tool_receives_the_arguments_and_environment_it_would_have_without_prog() {
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::new();
    replace_cargo(
        &fixture,
        "#!/bin/sh\nfor argument; do printf '<%s>' \"$argument\"; done\necho oops >&2\nexit 7\n",
    );
    let shim = fixture.shims.join("cargo");
    let (_spaced, spaced_prog) = prog_at("with space");
    let long = "x".repeat(120);
    let (_long, long_prog) = prog_at(&long);
    let forms: [(&str, &dyn Fn()); 4] = [
        ("direct", &|| {}),
        ("a path with a space", &|| {
            install_with(&spaced_prog, &fixture.shims, "cargo");
        }),
        ("a long path", &|| {
            install_with(&long_prog, &fixture.shims, "cargo");
        }),
        ("as v0.2.1 wrote it", &|| {
            let old = old_shim(
                Path::new(env!("CARGO_BIN_EXE_prog")),
                &fixture.shims,
                "cargo",
            );
            fs::write(&shim, old).unwrap();
        }),
    ];
    let latin1 = std::ffi::OsStr::from_bytes(b"caf\xe9");
    for (form, prepare) in forms {
        prepare();
        let first_line = fs::read_to_string(&shim).unwrap();
        let first_line = first_line.lines().next().unwrap();
        let expected = if form == "direct" {
            format!("#!{}", env!("CARGO_BIN_EXE_prog"))
        } else {
            "#!/bin/sh".to_string()
        };
        assert!(first_line.starts_with(&expected), "{form}: {first_line}");
        // `test` is captured, `metadata` is only passed through.
        for subcommand in ["test", "metadata"] {
            for (name, value) in [
                ("UNRELATED", "1"),
                ("PROG_FORMAT", "yaml"),
                ("PROG_FORMAT", ""),
                ("PROG_DIR", ""),
                ("PROG_LENS_DIR", ""),
                ("RUST_LOG", "trace"),
            ] {
                let output = Command::new(&shim)
                    .args([subcommand, "--", "", "a b", "--dir", "--help"])
                    .arg(latin1)
                    .current_dir(fixture._root.path())
                    .env_remove("PROG_SHIM_ACTIVE")
                    .env("PATH", fixture.path(true))
                    .env("PROG_DIR", &fixture.store)
                    .env(name, value)
                    .output()
                    .unwrap();
                let case = format!("{form}: cargo {subcommand} with {name}={value}");
                let mut expected =
                    format!("<{subcommand}><--><><a b><--dir><--help><").into_bytes();
                expected.extend_from_slice(b"caf\xe9>");
                assert_eq!(output.stdout, expected, "{case}: {output:?}");
                assert_eq!(output.stderr, b"oops\n", "{case}: {output:?}");
                assert_eq!(output.status.code(), Some(7), "{case}");
            }
        }
    }
}

/// `/bin/sh` is not transparent: dash drops variables whose names are not
/// shell identifiers (GitHub's `INPUT_WHO-TO-GREET`), macOS strips `DYLD_*`
/// for it, and bash complains when the working directory is gone.
#[test]
fn no_shell_stands_between_the_caller_and_the_tool() {
    let fixture = Fixture::new();
    let cargo = fixture.tools.join("cargo");
    fs::remove_file(&cargo).unwrap();
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &cargo).unwrap();
    let output = Command::new(fixture.shims.join("cargo"))
        .args(["--exact", "print_environment_when_asked", "--nocapture"])
        .current_dir(fixture._root.path())
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", fixture.path(true))
        .env("PROG_DIR", &fixture.store)
        .env("PROG_TEST_PRINT_ENV", "1")
        .env("INPUT_WHO-TO-GREET", "world")
        .env("DYLD_PROG_TEST", "kept")
        .output()
        .unwrap();
    let seen = String::from_utf8_lossy(&output.stdout);
    assert!(seen.contains("env INPUT_WHO-TO-GREET=world"), "{seen}");
    assert!(seen.contains("env DYLD_PROG_TEST=kept"), "{seen}");

    fs::remove_file(&cargo).unwrap();
    replace_cargo(&fixture, FAKE_CARGO);
    for subcommand in ["--version", "test"] {
        let script = format!("mkdir gone && cd gone && rmdir ../gone; cargo {subcommand}");
        let raw = fixture.bash(&script, false, &fixture.store);
        let shimmed = fixture.bash(&script, true, &fixture.store);
        assert_eq!(raw, shimmed, "cargo {subcommand}");
    }
}

/// A `/bin/sh` shim keeps the tool working after prog was removed.
#[test]
fn a_shell_shim_runs_the_tool_when_prog_is_gone() {
    let fixture = Fixture::new();
    let (_root, prog) = prog_at("with space");
    install_with(&prog, &fixture.shims, "cargo");
    let raw = fixture.bash("cargo test 'a b' '*'", false, &fixture.store);
    assert_eq!(
        fixture.bash("cargo test 'a b' '*'", true, &fixture.store),
        raw
    );
    assert_eq!(fixture.captures(), 1);
    fs::remove_file(&prog).unwrap();
    assert_eq!(
        fixture.bash("cargo test 'a b' '*'", true, &fixture.store),
        raw
    );
    // The same directory under another name must not lead back to the shim.
    let alias = fixture._root.path().join("alias");
    std::os::unix::fs::symlink(&fixture.shims, &alias).unwrap();
    let output = Command::new(alias.join("cargo"))
        .arg("--version")
        .env_remove("PROG_SHIM_ACTIVE")
        .env(
            "PATH",
            format!("{}:{}", alias.display(), fixture.path(true)),
        )
        .output()
        .unwrap();
    assert_eq!(stdout(&output), "cargo 9.9.9 (fake)\n", "{output:?}");
}

/// A shim reached through a link is still that shim.
#[test]
fn a_link_to_a_shim_runs_the_tool_it_stands_for() {
    let fixture = Fixture::new();
    let bin = fixture._root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(fixture.shims.join("cargo"), bin.join("cargo")).unwrap();
    std::os::unix::fs::symlink(fixture.shims.join("cargo"), bin.join("my-cargo")).unwrap();
    for name in ["cargo", "my-cargo"] {
        let output = Command::new(bin.join(name))
            .arg("--version")
            .env_remove("PROG_SHIM_ACTIVE")
            .env("PATH", format!("{}:{}", bin.display(), fixture.path(true)))
            .output()
            .unwrap();
        assert_eq!(
            stdout(&output),
            "cargo 9.9.9 (fake)\n",
            "{name}: {output:?}"
        );
    }
}

/// Only what `prog shim install` generated is replaced or removed: a regular
/// file whose second line is the marker. Quoting the marker is not enough,
/// and nothing is written through a link.
#[test]
fn files_that_only_mention_the_shim_marker_are_not_shims() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shims");
    fs::create_dir_all(&dir).unwrap();
    let marker =
        "# prog-shim: generated by `prog shim install`; remove with `prog shim uninstall`.";
    let notes = format!("Shims start with\n\n    {marker}\n\nand live here.\n");
    let wrapper = format!("#!/bin/sh\n# replaces the script with\n{marker}\nexec real-go \"$@\"\n");
    fs::write(dir.join("NOTES.md"), &notes).unwrap();
    fs::write(dir.join("go"), &wrapper).unwrap();
    let elsewhere = root.path().join("elsewhere");
    std::os::unix::fs::symlink(&elsewhere, dir.join("npm")).unwrap();
    fs::write(
        dir.join("cargo"),
        old_shim(Path::new("/old/bin/prog"), &dir, "cargo"),
    )
    .unwrap();
    // A link to a real shim is the user's own arrangement.
    let own = root.path().join("own-shim");
    let old = old_shim(Path::new("/old/bin/prog"), &dir, "yarn");
    fs::write(&own, &old).unwrap();
    std::os::unix::fs::symlink(&own, dir.join("yarn")).unwrap();

    let installed = prog(&[
        "shim",
        "install",
        "--dir",
        dir.to_str().unwrap(),
        "--tool",
        "go",
        "--tool",
        "npm",
        "--tool",
        "yarn",
        "--tool",
        "cargo",
    ]);
    assert!(installed.status.success(), "{}", stdout(&installed));
    let installed: Value = serde_json::from_slice(&installed.stdout).unwrap();
    let actions = installed["shims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|shim| shim["action"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(actions, ["exists", "exists", "exists", "updated"]);
    assert_eq!(fs::read_to_string(dir.join("go")).unwrap(), wrapper);
    assert!(!elsewhere.exists(), "install wrote through a dangling link");
    assert_eq!(fs::read_to_string(&own).unwrap(), old);

    let removed = prog(&["shim", "uninstall", "--dir", dir.to_str().unwrap()]);
    let removed: Value = serde_json::from_slice(&removed.stdout).unwrap();
    assert_eq!(
        removed["removed"].as_array().unwrap().len(),
        1,
        "{removed:#}"
    );
    assert!(!dir.join("cargo").exists());
    assert_eq!(fs::read_to_string(dir.join("NOTES.md")).unwrap(), notes);
    assert_eq!(fs::read_to_string(dir.join("go")).unwrap(), wrapper);
    assert!(dir.join("npm").is_symlink() && dir.join("yarn").is_symlink());

    // Shims from an older version are removed too.
    fs::write(
        dir.join("cargo"),
        old_shim(Path::new("/old/bin/prog"), &dir, "cargo"),
    )
    .unwrap();
    prog(&["shim", "uninstall", "--dir", dir.to_str().unwrap()]);
    assert!(!dir.join("cargo").exists());
}

/// `--dir` is also prog's store option, set by `PROG_DIR`. The store is never
/// where shims go.
#[test]
fn the_shim_directory_does_not_follow_the_store() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let tools = root.path().join("tools");
    let shims = root.path().join("data/prog/shims");
    let store = root.path().join("store");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&tools).unwrap();
    let cargo = tools.join("cargo");
    fs::write(&cargo, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    for prog_dir in [None, Some(&store)] {
        let shim = |args: &[&str]| -> Value {
            let mut command = Command::new(env!("CARGO_BIN_EXE_prog"));
            command
                .arg("shim")
                .args(args)
                .current_dir(&project)
                .env_remove("PROG_SHIM_ACTIVE")
                .env("PATH", &tools)
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env_remove("PROG_DIR");
            if let Some(store) = prog_dir {
                command.env("PROG_DIR", store);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{}", stdout(&output));
            serde_json::from_slice(&output.stdout).unwrap()
        };
        let expected = shims.to_str().unwrap();
        assert_eq!(shim(&["install"])["dir"], expected);
        assert!(shims.join("cargo").is_file());
        assert_eq!(shim(&["list"])["dir"], expected);
        assert_eq!(shim(&["list"])["installed"], true);
        assert_eq!(shim(&["env"])["shim_dir"], expected);
        let elsewhere = root.path().join("elsewhere");
        assert_eq!(
            shim(&["list", "--dir", elsewhere.to_str().unwrap()])["dir"],
            elsewhere.to_str().unwrap()
        );
        assert_eq!(shim(&["uninstall"])["dir"], expected);
        assert!(!shims.exists());
        assert!(!store.exists() && !project.join(".prog").exists());
    }
}

/// Drive a shim from a pseudo-terminal. Each step waits for a text in the
/// output and then resizes the terminal, types, or signals the shim by pid.
/// Returns everything the terminal received, then the exit status.
fn terminal_session(fixture: &Fixture, command: &[&str], steps: Value) -> String {
    let driver = r#"
import fcntl, json, os, pty, select, signal, struct, sys, termios, time
steps = json.loads(sys.argv[1])
command = sys.argv[2:]
KEYS = (signal.SIGINT, signal.SIGQUIT)
report, reported = os.pipe()
leader, fd = pty.fork()
if leader == 0:
    # Like a shell, stay behind the command: macOS throws away what was not
    # read yet about a second after the first process of a terminal ends.
    for key in KEYS:
        signal.signal(key, signal.SIG_IGN)
    pid = os.fork()
    if pid == 0:
        for key in KEYS:
            signal.signal(key, signal.SIG_DFL)
        os.execvp(command[0], command)
    os.write(reported, b"%d\n" % pid)
    os.write(reported, b"%d\n" % os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
    signal.pause()
def number():
    line = b""
    while not line.endswith(b"\n"):
        line += os.read(report, 1)
    return int(line)
pid, status = number(), None
data, seen = b"", 0
deadline = time.monotonic() + 60
while True:
    while steps and steps[0][0].encode() in data[seen:]:
        wanted, action, value = steps.pop(0)
        seen = data.index(wanted.encode(), seen) + len(wanted)
        if action == "resize":
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", *value, 0, 0))
        elif action == "type":
            os.write(fd, value.encode())
        else:
            os.kill(pid, getattr(signal, value))
    if time.monotonic() > deadline:
        data += b"TIMEOUT"
        break
    if status is None and select.select([report], [], [], 0)[0]:
        status = number()
    if not select.select([fd], [], [], 0.1 if status is None else 0)[0]:
        if status is None:
            continue
        break
    try:
        chunk = os.read(fd, 4096)
    except OSError:
        break
    if not chunk:
        break
    data += chunk
os.killpg(leader, signal.SIGKILL)
sys.stdout.write(data.decode() + "exit=%s\n" % status)
"#;
    let output = Command::new("/usr/bin/env")
        .args(["python3", "-c", driver, &steps.to_string()])
        .args(command)
        .current_dir(fixture._root.path())
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", fixture.path(true))
        .env("PROG_DIR", &fixture.store)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Counts the signals it gets and reports each one. A signal may arrive while
/// the line before is still being written, where Python refuses a second
/// `print`.
const SIGNAL_TOOL: &str = r#"#!/usr/bin/env python3
import os, signal, sys, time
seen = []
def say(line):
    os.write(1, (line + "\n").encode())
def report(number, frame):
    seen.append(signal.Signals(number).name)
    say("got " + " ".join(seen))
    if number == signal.SIGTERM:
        sys.exit(9)
for name in ("SIGINT", "SIGQUIT", "SIGUSR1", "SIGUSR2", "SIGALRM", "SIGHUP", "SIGTERM"):
    signal.signal(getattr(signal, name), report)
say("ready")
while True:
    time.sleep(1)
"#;

/// A caller that stops a run (`timeout -s INT`, a harness) knows only the
/// shim's pid.
#[test]
fn signals_sent_to_the_shim_reach_the_tool() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;

    let fixture = Fixture::new();
    replace_cargo(&fixture, SIGNAL_TOOL);
    let mut shim = Command::new(fixture.shims.join("cargo"))
        .arg("test")
        .current_dir(fixture._root.path())
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", fixture.path(true))
        .env("PROG_DIR", &fixture.store)
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let group = shim.id() as i32;
    let output = shim.stdout.take().unwrap();
    let (sender, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            let _ = sender.send(line.unwrap());
        }
    });
    let expect = |wanted: &str| {
        let line = lines.recv_timeout(std::time::Duration::from_secs(30));
        if line.as_deref() != Ok(wanted) {
            // SAFETY: killing the process group this test created.
            unsafe { libc::killpg(group, libc::SIGKILL) };
            panic!("expected {wanted:?}, got {line:?}");
        }
    };
    expect("ready");
    let mut seen = "got".to_string();
    for (signal, name) in [
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
        (libc::SIGUSR1, "SIGUSR1"),
        (libc::SIGUSR2, "SIGUSR2"),
        (libc::SIGALRM, "SIGALRM"),
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGTERM, "SIGTERM"),
    ] {
        // SAFETY: signalling a child process this test spawned.
        assert_eq!(unsafe { libc::kill(group, signal) }, 0);
        seen.push_str(&format!(" {name}"));
        expect(&seen);
    }
    assert_eq!(shim.wait().unwrap().code(), Some(9));
    assert_eq!(fixture.captures(), 1, "the interrupted run is recorded");
}

/// Ctrl-C already reaches the tool through the terminal's process group; a
/// second one means "abort now" to many test runners.
#[test]
fn an_interrupt_from_the_keyboard_reaches_the_tool_once() {
    let fixture = Fixture::new();
    replace_cargo(&fixture, SIGNAL_TOOL);
    let seen = terminal_session(
        &fixture,
        &["cargo", "test"],
        serde_json::json!([
            ["ready", "type", "\u{3}"],
            ["got SIGINT", "signal", "SIGUSR1"],
            ["SIGUSR1", "signal", "SIGTERM"],
        ]),
    );
    assert!(seen.contains("got SIGINT SIGUSR1 SIGTERM"), "{seen}");
    assert!(seen.contains("exit=9"), "{seen}");
}

/// The tool hears about a new size once it can read it.
#[test]
fn a_resized_terminal_reaches_the_tool() {
    let fixture = Fixture::new();
    // Quiet, and printing all the time.
    for busy in ["False", "True"] {
        replace_cargo(
            &fixture,
            &format!(
                r#"#!/usr/bin/env python3
import os, signal, sys, time
size = None
def resized(number, frame):
    global size
    size = tuple(os.get_terminal_size(1))
signal.signal(signal.SIGWINCH, resized)
print("ready", flush=True)
while size != (123, 45):
    if {busy}:
        print("working", flush=True)
    else:
        time.sleep(0.02)
print("size", size, flush=True)
"#
            ),
        );
        let seen = terminal_session(
            &fixture,
            &["cargo", "test"],
            serde_json::json!([["ready", "resize", [45, 123]]]),
        );
        assert!(
            seen.ends_with("size (123, 45)\r\nexit=0\n"),
            "busy={busy}: {}",
            &seen[seen.len().saturating_sub(300)..]
        );
    }
}

/// At a keyboard, `cargo run` or `npm run dev` starts a program of the
/// user's, which needs the real terminal. Test, build, and lint runs keep
/// being captured there.
#[test]
fn programs_started_at_a_terminal_get_that_terminal() {
    let fixture = Fixture::new();
    for tool in ["npm", "uv"] {
        install_with(Path::new(env!("CARGO_BIN_EXE_prog")), &fixture.shims, tool);
    }
    for tool in ["cargo", "npm", "uv"] {
        let path = fixture.tools.join(tool);
        fs::write(
            &path,
            "#!/usr/bin/env python3\nimport os\nprint('real terminal:', os.ttyname(1) == os.ttyname(0))\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (command, direct) in [
        (&["cargo", "run"][..], true),
        (&["npm", "run", "dev"], true),
        (&["uv", "run", "app.py"], true),
        (&["cargo", "build"], false),
        (&["npm", "run", "test:unit"], false),
        (&["npm", "run", "build"], false),
        (&["uv", "run", "pytest"], false),
    ] {
        let before = fixture.captures();
        let seen = terminal_session(&fixture, command, serde_json::json!([]));
        let expected = if direct { "True" } else { "False" };
        assert!(
            seen.contains(&format!("real terminal: {expected}")),
            "{command:?}: {seen}"
        );
        assert_eq!(
            fixture.captures() - before,
            usize::from(!direct),
            "{command:?}"
        );
    }
    // Without a terminal, a program's output is evidence like any other.
    let before = fixture.captures();
    let output = Command::new(fixture.shims.join("cargo"))
        .arg("run")
        .current_dir(fixture._root.path())
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", fixture.path(true))
        .env("PROG_DIR", &fixture.store)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(fixture.captures() - before, 1);
}

/// Node and others hand their children non-blocking pipes. A full one is a
/// slow reader, not a closed one.
#[test]
fn a_non_blocking_stdout_receives_everything() {
    let fixture = Fixture::new();
    replace_cargo(
        &fixture,
        "#!/usr/bin/env python3\nimport sys\nsys.stdout.write(('x' * 99 + '\\n') * 4000)\nsys.stdout.flush()\nprint('end')\n",
    );
    let driver = r#"
import os, select, subprocess, sys, time
reader, writer = os.pipe()
os.set_blocking(writer, False)
child = subprocess.Popen(sys.argv[1:], stdout=writer)
deadline = time.monotonic() + 60
while select.select([], [writer], [], 0)[1] and time.monotonic() < deadline:
    time.sleep(0.01)
os.close(writer)
total, last = 0, b""
while True:
    chunk = os.read(reader, 65536)
    if not chunk:
        break
    total, last = total + len(chunk), (last + chunk)[-4:]
print(total, last, child.wait())
"#;
    let output = Command::new("/usr/bin/env")
        .args(["python3", "-c", driver])
        .arg(fixture.shims.join("cargo"))
        .arg("test")
        .current_dir(fixture._root.path())
        .env_remove("PROG_SHIM_ACTIVE")
        .env("PATH", fixture.path(true))
        .env("PROG_DIR", &fixture.store)
        .output()
        .unwrap();
    assert_eq!(stdout(&output), "400004 b'end\\n' 0\n", "{output:?}");
    let observation = fixture.latest_observation();
    assert_eq!(
        observation["capture"]["captured_bytes"], 400004,
        "{observation:#}"
    );
}
