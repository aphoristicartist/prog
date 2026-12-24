//! Storage, redaction, and safety behavior of the installed command line.
//!
//! Fake credentials are assembled at runtime so this file never contains a
//! literal token.

use std::{fs, path::Path};

use serde_json::{Value, json};

mod support;

use support::*;

fn parse(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: {}\n{}",
            stdout(output),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// True when any file below `dir` contains `needle`.
fn on_disk(dir: &Path, needle: &str) -> bool {
    fs::read_dir(dir).unwrap().flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            return on_disk(&path, needle);
        }
        fs::read(&path).is_ok_and(|bytes| {
            bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
        })
    })
}

#[test]
fn run_never_stores_credentials_from_its_arguments() {
    let body = "MIIEpAIBAAKCAQEAfakefakefakefakefakefakefakefakefakefakefakefake0123";
    let label = format!("RSA {} KEY", "PRIVATE");
    let jwt = format!(
        "ey{}.ey{}.{}",
        "JhbGciOiJIUzI1NiJ9", "JzdWIiOiJmIn0", "Zz9fakefakefake01"
    );
    let pem = format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----");
    for (rule, args, secret) in [
        ("jwt", vec![jwt.as_str()], jwt.as_str()),
        ("pem", vec![pem.as_str()], body),
        ("user flag", vec!["-u", "admin:hunter2zz"], "hunter2zz"),
        ("url", vec!["postgres://app:hunter2zz@db/main"], "hunter2zz"),
        ("words", vec!["PASSWORD=correct horse9"], "horse9"),
        (
            "header",
            vec!["-H", "Authorization: Basic YTpiY2Q="],
            "YTpiY2Q=",
        ),
        (
            "script",
            vec!["curl -u admin:hunter2zz https://x"],
            "hunter2zz",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let dir_arg = dir.path().to_str().unwrap();
        let mut command = vec!["--dir", dir_arg, "run", "--", "true"];
        command.extend(args);
        let output = prog(&command);
        assert!(output.status.success(), "{rule}: {}", stdout(&output));
        assert!(
            !stdout(&output).contains(secret),
            "{rule}: {}",
            stdout(&output)
        );
        assert!(!on_disk(dir.path(), secret), "{rule}");
    }
}

#[test]
fn module_paths_in_arguments_stay_readable() {
    let dir = tempfile::tempdir().unwrap();
    let output = parse(&prog(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "run",
        "--",
        "true",
        "session::tests::x",
        "auth::token::y",
        "-u",
        "1000:1000",
    ]));
    assert_eq!(
        output["provenance"]["run"]["argv"],
        json!([
            "true",
            "session::tests::x",
            "auth::token::y",
            "-u",
            "1000:1000"
        ]),
        "{output}"
    );
}

#[test]
fn configured_redaction_names_apply_to_run() {
    let dir = tempfile::tempdir().unwrap();
    let dir_arg = dir.path().to_str().unwrap();
    let script = r#"print('{"social":"kw12345678","session_id":"keep1234"}'); print("social: kw12345678 tail9")"#;
    let output = prog_with_env(
        &["--dir", dir_arg, "run", "--", "python3", "-c", script],
        &[
            ("PROG_REDACTION_EXTRA_KEYWORDS", "social"),
            ("PROG_REDACTION_ALLOWLIST", "session_id"),
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        !stdout(&output).contains("kw12345678"),
        "{}",
        stdout(&output)
    );
    assert!(!on_disk(dir.path(), "kw12345678"));
    assert!(!on_disk(dir.path(), "tail9"));
    assert!(on_disk(dir.path(), "keep1234"));
    let value = parse(&output);
    assert_eq!(value["observation"]["capture"]["can_prove_absence"], false);
}

#[test]
fn out_of_range_lifetimes_are_rejected_before_any_command_runs() {
    let dir = tempfile::tempdir().unwrap();
    let dir_arg = dir.path().to_str().unwrap();
    let touched = dir.path().join("touched");
    let artifact = dir.path().join("a.txt");
    fs::write(&artifact, "x").unwrap();
    let (touched_arg, artifact_arg) = (touched.to_str().unwrap(), artifact.to_str().unwrap());
    for value in [
        "99999999999999",
        "9223372036854775807",
        "18446744073709551615",
    ] {
        for command in [
            vec!["run", "--ttl-seconds", value, "--", "touch", touched_arg],
            vec!["observe", "--ttl-seconds", value, "--file", artifact_arg],
            vec!["cache", "retention", "--max-age-seconds", value],
        ] {
            let mut args = vec!["--dir", dir_arg];
            args.extend(&command);
            let output = prog(&args);
            assert_eq!(output.status.code(), Some(1), "{command:?}");
            let error = parse(&output);
            let message = error["error"]["message"].as_str().unwrap();
            assert!(message.contains("3155760000"), "{command:?}: {message}");
        }
    }
    assert!(!touched.exists(), "the command must not have run");
    let output = prog(&[
        "--dir",
        dir_arg,
        "run",
        "--ttl-seconds",
        "3155760000",
        "--",
        "true",
    ]);
    assert!(output.status.success(), "{}", stdout(&output));
}

/// The command has run by the time the store is reopened, so a long wait is
/// better than losing its output.
#[test]
fn a_store_held_while_the_command_ran_does_not_lose_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_prog"))
        .current_dir(dir.path())
        .args([
            "--dir",
            dir.path().to_str().unwrap(),
            "run",
            "--",
            "sh",
            "-c",
        ])
        .arg("touch started; sleep 1; echo effect-output")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    while !started.exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let holder = prog_core::Store::open(dir.path()).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(8));
    drop(holder);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stdout(&output));
    let value = parse(&output);
    assert!(value["cursor"].is_string(), "{value}");
    assert!(stdout(&output).contains("effect-output"));
}

fn prog_at(dir: &Path, args: &[&str]) -> std::process::Output {
    prog_in_dir(dir, &[&["--dir", dir.to_str().unwrap()], args].concat())
}

/// A repository with many uncommitted files. Given here because the store
/// would otherwise record the checkout that runs the tests.
fn busy_workspace() -> prog_core::WorkspaceState {
    let dirty = (0..200)
        .map(|n| {
            json!({
                "path": format!("crates/some-crate/src/module/file_{n}.rs"),
                "status": " M",
                "sha256": "0".repeat(64)
            })
        })
        .collect::<Vec<_>>();
    serde_json::from_value(json!({
        "captured_at": "2026-11-01T00:00:00Z", "algorithm": "test", "applicable": true,
        "root": "/repo", "git_dir": "/repo/.git", "head": "0".repeat(40),
        "sparse_checkout": false, "dirty": dirty, "dirty_truncated": false, "submodules": []
    }))
    .unwrap()
}

/// A store with `count` captures, created directly so the test stays fast.
fn store_with_captures(dir: &std::path::Path, count: usize) {
    let store = prog_core::Store::open(dir).unwrap();
    for n in 0..count {
        let payload =
            prog_core::RawPayload::new(json!({ "capture": n, "filler": "word ".repeat(40) }))
                .redact(&prog_core::RedactionPolicy::default())
                .payload;
        let payload_hash = store.put_payload(&payload).unwrap();
        // Hash-like keys, so that key order says nothing about age.
        let key = format!("sha256:{:064x}", (n * 7919) % 10_007);
        let mut entry = prog_core::store::new_cache_entry(
            key.clone(),
            payload_hash.clone(),
            "source".to_string(),
            "read".to_string(),
            250,
            86_400,
        );
        entry.created_at = format!(
            "2026-11-01T{:02}:{:02}:{:02}Z",
            n / 3600,
            n / 60 % 60,
            n % 60
        );
        store.put_entry(&key, &entry).unwrap();
        store
            .record_observation(prog_core::store::NewObservation {
                payload_hash,
                availability: prog_core::EvidenceAvailability::Recoverable,
                invocation_fingerprint: format!("sha256:{n:064x}"),
                source_id: "source".to_string(),
                operation: "read".to_string(),
                captured_at: Some(entry.created_at.clone()),
                cache_key: Some(key.clone()),
                capture: prog_core::CaptureCompleteness::complete(250),
                workspace_state: Some(busy_workspace()),
                ..prog_core::store::NewObservation::default()
            })
            .unwrap();
        store
            .record_session_event(prog_core::store::NewSessionEvent {
                kind: "call".to_string(),
                summary: Some(format!("capture {n} {}", "word ".repeat(30))),
                ..prog_core::store::NewSessionEvent::default()
            })
            .unwrap();
    }
}

/// Follow `next_offset` to the end and return every listed item.
fn read_all_pages(dir: &std::path::Path, list: &[&str], items: &str) -> Vec<Value> {
    let mut found = Vec::new();
    let mut offset = 0;
    loop {
        let offset_text = offset.to_string();
        let output = prog_at(dir, &[list, &["--offset", &offset_text]].concat());
        assert!(output.status.success(), "{}", stdout(&output));
        assert!(output.stdout.len() <= 16_384);
        let page = parse(&output);
        let listed = page[items].as_array().unwrap();
        assert!(!listed.is_empty(), "every page makes progress");
        assert_eq!(page["total"], 150);
        found.extend(listed.iter().cloned());
        match page["next_offset"].as_u64() {
            Some(next) => {
                assert_eq!(next, found.len() as u64);
                offset = next;
            }
            None => return found,
        }
    }
}

#[test]
fn listings_fit_the_budget_and_page_through_everything_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    store_with_captures(dir.path(), 150);
    let newest_first = |items: &[Value], field: &str| {
        let times: Vec<&str> = items.iter().map(|i| i[field].as_str().unwrap()).collect();
        assert_eq!(times.len(), 150);
        assert!(times.windows(2).all(|pair| pair[0] > pair[1]), "{times:?}");
    };
    let entries = read_all_pages(dir.path(), &["cache", "list"], "entries");
    newest_first(&entries, "created_at");
    let observations = read_all_pages(
        dir.path(),
        &["cache", "observations", "--limit", "100"],
        "observations",
    );
    newest_first(&observations, "captured_at");
    for observation in &observations {
        let workspace = &observation["workspace_state"];
        let listed = workspace["dirty"].as_array().unwrap().len() as u64;
        assert_eq!(listed + workspace["dirty_omitted"].as_u64().unwrap(), 200);
    }
    // With room for it, nothing is left out.
    let one = ["cache", "observations", "--limit", "1"];
    let page = parse(&prog_at(
        dir.path(),
        &[&one[..], &["--budget-bytes", "400000"]].concat(),
    ));
    let workspace = &page["observations"][0]["workspace_state"];
    assert_eq!(workspace["dirty"].as_array().unwrap().len(), 200);
    assert!(workspace.get("dirty_omitted").is_none());

    // A small list is complete and says so by having no next page.
    let page = parse(&prog_at(dir.path(), &["cache", "list", "--limit", "2"]));
    assert_eq!(page["entries"].as_array().unwrap().len(), 2);
    assert_eq!(page["next_offset"], 2);
    let page = parse(&prog_at(dir.path(), &["cache", "list", "--offset", "9999"]));
    assert_eq!(page["entries"], json!([]));
    assert!(page.get("next_offset").is_none());
}

#[test]
fn a_long_session_shows_its_latest_events_and_says_what_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    store_with_captures(dir.path(), 150);
    let output = prog_at(dir.path(), &["session", "show"]);
    assert!(output.status.success(), "{}", stdout(&output));
    let trail = parse(&output);
    let events = trail["events"].as_array().unwrap();
    assert!(events.len() > 10 && events.len() < 150);
    assert_eq!(events.last().unwrap()["sequence"], 150);
    let compaction = &trail["compaction"];
    assert_eq!(compaction["total_events"], 150);
    assert_eq!(compaction["retained_events"], events.len());
    assert_eq!(compaction["reason"], "disclosure_budget");

    // With room for everything nothing is dropped or announced.
    let output = prog_at(
        dir.path(),
        &["session", "show", "--budget-bytes", "4000000"],
    );
    let trail = parse(&output);
    assert_eq!(trail["events"].as_array().unwrap().len(), 150);
    assert!(trail.get("compaction").is_none());
}

/// Overwrite every stored key in place, as a damaged disk block would.
fn damage_store(dir: &Path) {
    let path = dir.join("cache/data.redb");
    let mut bytes = fs::read(&path).unwrap();
    let needle = b"sha256:";
    let mut hits = 0;
    for at in 0..bytes.len() - needle.len() {
        if bytes[at..].starts_with(needle) {
            bytes[at..at + needle.len()].fill(0xff);
            hits += 1;
        }
    }
    assert!(hits > 0);
    fs::write(&path, bytes).unwrap();
}

/// The database library panics on damaged pages. That must be a readable
/// error, and must not change what a shimmed tool or a host hook returns.
#[cfg(unix)]
#[test]
fn a_damaged_store_is_a_clear_error_and_never_reaches_a_shim_or_hook() {
    use std::{io::Write, os::unix::fs::PermissionsExt, process::Stdio};

    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let run = |args: &[&str]| {
        prog_in_dir(
            dir.path(),
            &[&["--dir", store.to_str().unwrap()], args].concat(),
        )
    };
    for n in ["1", "2", "3"] {
        assert!(run(&["run", "--", "echo", n]).status.success());
    }
    damage_store(&store);

    let output = run(&["run", "--", "echo", "4"]);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let error = parse(&output);
    assert_eq!(error["error"]["kind"], "storage_damaged");
    assert_eq!(error["error"]["retryable"], false);
    let hint = error["error"]["hint"].as_str().unwrap();
    assert!(hint.contains("cache/data.redb"), "{hint}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");

    // The tool ran and failed with 7, which is what the caller must see.
    let tools = dir.path().join("tools");
    fs::create_dir(&tools).unwrap();
    let tool = tools.join("pytest");
    fs::write(&tool, "#!/bin/sh\necho ran\nexit 7\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_prog"))
        .current_dir(dir.path())
        .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
        .args(["--dir", store.to_str().unwrap(), "shim", "exec"])
        .args(["--shim-dir", dir.path().join("shims").to_str().unwrap()])
        .args(["--", "pytest"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(stdout(&output), "ran\n");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");

    let mut hook = std::process::Command::new(env!("CARGO_BIN_EXE_prog"))
        .current_dir(dir.path())
        .env("PROG_DIR", &store)
        .env("CLAUDE_PROJECT_DIR", dir.path())
        .env("CLAUDE_PLUGIN_OPTION_STOP_GATE", "true")
        .args(["harness", "hook", "claude-code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let event = json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": dir.path()});
    let _ = write!(hook.stdin.take().unwrap(), "{event}");
    let output = hook.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout(&output), "");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// `refresh_after_seconds` recommends a refresh before the entry expires. The
/// entry is still served and is not called stale.
#[test]
fn an_entry_older_than_refresh_after_recommends_a_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let added = prog_at(
        dir.path(),
        &[
            "source",
            "add-cli",
            "tool",
            "--operation",
            "read",
            "--read-only",
            "--",
            "echo",
            "ok",
        ],
    );
    assert!(added.status.success(), "{}", stdout(&added));
    let call = || {
        let output = prog_at(dir.path(), &["call", "tool", "read", "--args", "{}"]);
        assert!(output.status.success(), "{}", stdout(&output));
        parse(&output)
    };
    let path = dir.path().join("profiles/tool.json");
    let mut profile: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    profile["operations"][0]["cache"] =
        json!({"enabled": true, "ttl_seconds": 3600, "refresh_after_seconds": 2});
    fs::write(&path, profile.to_string()).unwrap();

    let fresh = call();
    assert_eq!(fresh["cache"]["status"], "stored");
    let freshness = &fresh["observation"]["freshness"];
    assert_eq!(freshness["refresh_recommended"], false);
    assert_eq!(freshness["refresh_after_seconds"], 2);

    std::thread::sleep(std::time::Duration::from_millis(3_100));
    let old = call();
    assert_eq!(old["cache"]["status"], "hit");
    let freshness = &old["observation"]["freshness"];
    assert_eq!(freshness["refresh_recommended"], true);
    assert_eq!(freshness["stale"], false);

    // Navigation from the cursor says the same.
    let cursor = old["cursor"].as_str().unwrap();
    let expanded = parse(&prog_at(dir.path(), &["expand", cursor]));
    assert_eq!(
        expanded["observation"]["freshness"]["refresh_recommended"],
        true
    );
}

#[test]
fn observe_redacts_whole_texts_with_configured_names_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let label = format!("RSA {} KEY", "PRIVATE");
    let body = (0..25)
        .map(|n| format!("MIIFAKE{n:02}{}", "Q".repeat(55)))
        .collect::<Vec<_>>()
        .join("\n");
    let name = format!("socialFake{}", "Zx81Qw93");
    let text = format!(
        "first\n-----BEGIN {label}-----\n{body}\n-----END {label}-----\nsocial={name}\nlast\n"
    );
    let file = dir.path().join("app.log");
    fs::write(&file, &text).unwrap();
    let store = dir.path().join("store");
    let output = prog_with_env(
        &[
            "--dir",
            store.to_str().unwrap(),
            "observe",
            "--file",
            file.to_str().unwrap(),
            "--mime",
            "text/plain",
        ],
        &[("PROG_REDACTION_EXTRA_KEYWORDS", "social")],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(!on_disk(&store, "MIIFAKE") && !on_disk(&store, &name));
    let envelope = parse(&output);
    assert_eq!(
        envelope["observation"]["capture"]["can_prove_absence"], false,
        "{envelope}"
    );
    assert!(
        envelope["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|warning| warning
                .as_str()
                .is_some_and(|warning| warning.contains("redacted sensitive text")))),
        "{envelope}"
    );

    let lines = parse(&prog_at(
        &store,
        &[
            "expand",
            envelope["cursor"].as_str().unwrap(),
            "--path",
            "/lines",
            "--limit",
            "100",
        ],
    ));
    let lines = lines["data_preview"].as_array().unwrap().clone();
    assert_eq!(lines.len(), text.lines().count());
    assert_eq!(lines[0]["text"], "first");
    assert_eq!(lines[lines.len() - 1]["text"], "last");
}

/// A test id can carry a parameter that is a secret. It reaches the store
/// through the arguments, the runner's output, and the recorded selection.
#[cfg(unix)]
#[test]
fn selections_and_families_never_store_a_credential_and_stay_comparable() {
    use std::os::unix::fs::PermissionsExt;
    let secret = format!("hunter2{}", "zz9Qx");
    let tools = tempfile::tempdir().unwrap();
    let pytest = tools.path().join("pytest");
    // `$1` is the test id.
    std::fs::write(
        &pytest,
        "#!/bin/sh\necho \"collected 1 item\"\necho \"FAILED $1 - assert 1 == 2\"\n\
         echo \"===== 1 failed in 0.01s =====\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&pytest, std::fs::Permissions::from_mode(0o755)).unwrap();
    let store = tempfile::tempdir().unwrap();
    let run = |extra: &[&str]| {
        let id = format!("test_a.py::test_login[token={secret}]");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_prog"))
            .args(["--dir", store.path().to_str().unwrap(), "run"])
            .args(extra)
            .args(["--", "pytest", &id])
            .env("PATH", format!("{}:/usr/bin:/bin", tools.path().display()))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(!text.contains(&secret), "{text}");
        text
    };
    let scope = format!("token={secret}");
    let first = run(&[]);
    assert!(
        first.contains("test_a.py::test_login[token=[REDACTED:observed_text_secret]"),
        "{first}"
    );
    let outputs = [
        first,
        run(&[]),
        run(&["--selection-scope", &scope, "--selection-exhaustive"]),
        run(&["--comparison-family", &scope]),
    ];
    assert!(!on_disk(store.path(), &secret));

    let store = prog_core::Store::open(store.path()).unwrap();
    let [first, second, scoped, family] = outputs.map(|output| {
        let envelope: Value = serde_json::from_str(&output).unwrap();
        let id = envelope["observation"]["observation_id"].as_str().unwrap();
        store.get_observation(id).unwrap().unwrap()
    });
    let hidden = "token=[REDACTED:observed_text_secret]";
    assert_eq!(scoped.selection.scopes, [hidden]);
    assert_eq!(family.comparison_family.as_deref(), Some(hidden));

    // The same command stays comparable with itself.
    assert_eq!(first.selection.scopes, second.selection.scopes);
    assert_eq!(first.invocation_fingerprint, second.invocation_fingerprint);
    assert!(first.selection.exhaustive);

    // Two different declared secrets look the same once redacted, so nothing
    // may be proven from such a declaration.
    assert!(!scoped.selection.exhaustive);
    assert!(!family.selection.exhaustive);
}
