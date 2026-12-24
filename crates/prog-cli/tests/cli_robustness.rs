//! Small command-line behaviours that must hold in any shell: closed pipes,
//! extreme option values, option-like arguments, and private output files.

use std::{
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

use serde_json::Value;

mod support;

use support::{prog, stdout};

/// `prog … | head` closes the pipe early. That is not an error of prog's and
/// never a panic, and the exit code still reports the command's result.
#[test]
fn a_closed_output_pipe_is_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    for (args, code) in [
        (vec!["run", "--", "seq", "1", "5000"], 0),
        (
            vec![
                "run",
                "--preserve-exit-code",
                "--",
                "sh",
                "-c",
                "seq 1 5000; exit 7",
            ],
            7,
        ),
        (vec!["meta"], 0),
        // An error response.
        (vec!["expand", "pc1_missing"], 1),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_prog"))
            .args(["--dir", store.to_str().unwrap(), "--budget-bytes", "200000"])
            .args(&args)
            .current_dir(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Closed before prog writes anything.
        drop(child.stdout.take());
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        let status = child.wait().unwrap();
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        assert_eq!(status.code(), Some(code), "{args:?}: {stderr}");
    }
}

#[test]
fn extreme_since_values_are_rejected_not_a_panic() {
    let project = tempfile::tempdir().unwrap();
    for since in ["99999999999999999d", "9223372036854775807d", "-3d"] {
        let output = prog(&[
            "harness",
            "log",
            "--project",
            project.path().to_str().unwrap(),
            &format!("--since={since}"),
        ]);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{since}: {}",
            stdout(&output)
        );
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(error["error"]["kind"], "bad_args", "{since}: {error}");
    }
}

/// The expected command of an obligation can contain options, written after
/// `--` exactly as for `prog run`.
#[test]
fn an_obligation_accepts_a_command_with_options() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let store = store.to_str().unwrap();
    let base = [
        "--dir",
        store,
        "session",
        "obligation-add",
        "suite-passes",
        "--check",
        "suite",
        "--scope",
        "target",
    ];
    let mut args = base.to_vec();
    args.extend(["--", "cargo", "test", "--all", "-q"]);
    let added = prog(&args);
    assert!(added.status.success(), "{}", stdout(&added));
    let added = stdout(&added);
    let compact = added.split_whitespace().collect::<String>();
    assert!(
        compact.contains(r#"["cargo","test","--all","-q"]"#),
        "{added}"
    );
    // The two spellings are alternatives, never merged.
    let mut args = base.to_vec();
    args.extend(["--expected-argv", "cargo", "--", "test"]);
    assert!(!prog(&args).status.success());
}

/// `--out` files hold captured output: private from the first byte, also when
/// they replace a readable file.
#[test]
fn out_files_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let out = dir.path().join("out.json");
    fs::write(&out, "old and much longer than nothing").unwrap();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o644)).unwrap();
    let output = prog(&[
        "--dir",
        store.to_str().unwrap(),
        "run",
        "--out",
        out.to_str().unwrap(),
        "--",
        "echo",
        "hi",
    ]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert_eq!(
        fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let written: Value = serde_json::from_slice(&fs::read(&out).unwrap()).unwrap();
    assert_eq!(written["stdout"]["text"], "hi");
}

/// Codex and the generic Agent Skills target share one skill file. Removing
/// one integration must leave the other working.
#[test]
fn uninstalling_one_host_keeps_a_skill_another_host_uses() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().to_str().unwrap();
    for agent in ["codex", "agent-skills"] {
        let output = prog(&["init", "--agent", agent, "--project", "--root", root]);
        assert!(output.status.success(), "{}", stdout(&output));
    }
    let skill = project.path().join(".agents/skills/prog/SKILL.md");
    let uninstall = |hook_dir: &str| {
        let result = Command::new("sh")
            .arg(project.path().join(hook_dir).join("uninstall.sh"))
            .current_dir(project.path())
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(!project.path().join(hook_dir).exists(), "{hook_dir}");
    };
    uninstall(".codex/prog-hooks");
    assert!(skill.exists(), "the other integration still uses the skill");
    uninstall(".agents/prog-hooks");
    assert!(!skill.exists());
    assert!(!project.path().join(".agents").exists());
}
