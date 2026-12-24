//! `prog call` end to end: what may be reused, what is retained, and which
//! configured request settings really reach the source.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{any, header, method, path, query_param},
};

mod support;

use support::{prog, prog_with_env, stdout};

fn read_only_effect(network: bool) -> Value {
    json!({
        "read_only": true, "mutating": false, "network": network, "shell": false,
        "sensitive": false, "cacheable": true, "requires_confirmation": false
    })
}

fn run(dir: &Path, args: &[&str]) -> Output {
    let mut argv = vec!["--dir", dir.to_str().unwrap(), "--format", "full"];
    argv.extend_from_slice(args);
    prog(&argv)
}

fn parsed(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", stdout(output)))
}

fn discover(dir: &Path, kind: &str, seed: &Value, more: &[&str]) -> Value {
    let seed_path = dir.join("seed.json");
    fs::write(&seed_path, seed.to_string()).unwrap();
    let mut argv = vec![
        "discover",
        "src",
        "--kind",
        kind,
        "--seed",
        seed_path.to_str().unwrap(),
    ];
    argv.extend_from_slice(more);
    let output = run(dir, &argv);
    assert!(output.status.success(), "{}", stdout(&output));
    parsed(&output)
}

fn call(dir: &Path, operation: &str, args: &str, more: &[&str]) -> Output {
    let mut argv = vec!["call", "src", operation, "--args", args];
    argv.extend_from_slice(more);
    run(dir, &argv)
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn has_warning(envelope: &Value, needle: &str) -> bool {
    envelope["warnings"].as_array().is_some_and(|warnings| {
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().contains(needle))
    })
}

fn learned_shape(dir: &Path) -> Value {
    let profile: Value =
        serde_json::from_slice(&fs::read(dir.join("profiles/src.json")).unwrap()).unwrap();
    profile["operations"][0]["output_shape"].clone()
}

#[tokio::test]
async fn an_http_error_is_evidence_and_never_the_answer_to_the_next_call() {
    let server = MockServer::start().await;
    Mock::given(path("/status"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"error": "warming up"})))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ready": true})))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        "http",
        &json!({
            "base_url": server.uri(),
            "operations": [{
                "name": "status", "path": "/status", "effect": read_only_effect(true)
            }]
        }),
        &[],
    );
    let failed = call(dir.path(), "status", "{}", &[]);
    assert!(!failed.status.success());
    let failed = parsed(&failed);
    assert_eq!(failed["received_error"], true);
    assert!(has_warning(&failed, "stored as evidence only"));
    assert!(learned_shape(dir.path()).is_null(), "learned from an error");

    // The next call reaches the source, which has recovered.
    let recovered = call(dir.path(), "status", "{}", &[]);
    assert!(recovered.status.success(), "{}", stdout(&recovered));
    let recovered = parsed(&recovered);
    assert_eq!(recovered["cache"]["status"], "stored");
    assert_eq!(recovered["data_preview"]["ready"], true);

    // Only the success is reusable.
    let hit = parsed(&call(dir.path(), "status", "{}", &[]));
    assert_eq!(hit["cache"]["status"], "hit");
    assert!(hit.get("received_error").is_none());

    // The failure is still readable by its cursor.
    let evidence = run(
        dir.path(),
        &[
            "expand",
            failed["cursor"].as_str().unwrap(),
            "--path",
            "/error",
        ],
    );
    assert!(stdout(&evidence).contains("warming up"));
}

#[test]
fn a_failed_command_is_run_again_and_its_output_stays_readable() {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("count");
    let tool = script(
        dir.path(),
        "tool",
        &format!(
            "echo x >> '{0}'; n=$(wc -l < '{0}'); echo \"attempt $n\"; [ $n -ge 2 ]",
            counter.display()
        ),
    );
    discover(
        dir.path(),
        "cli",
        &json!({"operations": [{
            "name": "run", "command": tool, "effect": read_only_effect(false)
        }]}),
        &[],
    );
    let first = call(dir.path(), "run", "{}", &[]);
    assert!(!first.status.success());
    let cursor = parsed(&first)["cursor"].as_str().unwrap().to_string();
    assert!(call(dir.path(), "run", "{}", &[]).status.success());
    assert_eq!(fs::read_to_string(&counter).unwrap().lines().count(), 2);
    let evidence = run(dir.path(), &["search", &cursor, "attempt"]);
    assert_eq!(parsed(&evidence)["hits"][0]["path"], "/stdout/lines/0");
}

#[tokio::test]
async fn long_text_is_searchable_past_the_preview_and_the_preview_stays_small() {
    let server = MockServer::start().await;
    let text = (0..4_000)
        .map(|line| {
            if line == 2_345 {
                "the needle is here\n".to_string()
            } else {
                format!("ordinary line {line}\n")
            }
        })
        .collect::<String>();
    Mock::given(path("/log"))
        .respond_with(ResponseTemplate::new(200).set_body_string(text.clone()))
        .mount(&server)
        .await;
    let http = tempfile::tempdir().unwrap();
    discover(
        http.path(),
        "http",
        &json!({
            "base_url": server.uri(),
            "operations": [{"name": "log", "path": "/log", "effect": read_only_effect(true)}]
        }),
        &[],
    );
    let cli = tempfile::tempdir().unwrap();
    let log = cli.path().join("log.txt");
    fs::write(&log, &text).unwrap();
    discover(
        cli.path(),
        "cli",
        &json!({"operations": [{
            "name": "log", "command": "cat", "args": [log], "effect": read_only_effect(false)
        }]}),
        &[],
    );
    for dir in [http.path(), cli.path()] {
        let output = call(dir, "log", "{}", &[]);
        assert!(output.status.success(), "{}", stdout(&output));
        assert!(output.stdout.len() < 16 * 1024, "preview must stay bounded");
        let envelope = parsed(&output);
        let cursor = envelope["cursor"].as_str().unwrap();
        let hits = parsed(&run(dir, &["search", cursor, "needle"]));
        assert_eq!(hits["hits"][0]["path"], "/lines/2345", "{hits}");
        let line = parsed(&run(dir, &["expand", cursor, "--path", "/lines/2345"]));
        assert_eq!(line["data_preview"], "the needle is here");
        assert_eq!(
            envelope["observation"]["capture"]["stop_reason"], "complete",
            "{}",
            envelope["observation"]["capture"]
        );
    }
}

#[test]
fn text_cut_by_the_byte_limit_still_says_so_on_a_cache_hit() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log.txt");
    fs::write(&log, "0123456789\n".repeat(1_000)).unwrap();
    discover(
        dir.path(),
        "cli",
        &json!({
            "max_stdout_bytes": 100_000,
            "operations": [{
                "name": "log", "command": "cat", "args": [log],
                "max_stdout_bytes": 500, "effect": read_only_effect(false)
            }]
        }),
        &[],
    );
    for status in ["stored", "hit"] {
        let envelope = parsed(&call(dir.path(), "log", "{}", &[]));
        assert_eq!(envelope["cache"]["status"], status);
        assert!(
            has_warning(&envelope, "max_stdout_bytes (500)"),
            "{envelope}"
        );
        let capture = &envelope["observation"]["capture"];
        assert_eq!(capture["can_prove_absence"], false);
        assert_eq!(capture["stop_reason"], "byte_limit");
        assert_eq!(capture["total_bytes"], 11_000);
    }
}

#[test]
fn json_lines_from_a_command_are_records() {
    let dir = tempfile::tempdir().unwrap();
    let tool = script(
        dir.path(),
        "tool",
        r#"for i in 1 2 3; do echo "{\"id\":$i}"; done"#,
    );
    discover(
        dir.path(),
        "cli",
        &json!({"operations": [{
            "name": "rows", "command": tool, "effect": read_only_effect(false)
        }]}),
        &[],
    );
    let envelope = parsed(&call(dir.path(), "rows", "{}", &[]));
    assert_eq!(envelope["summary"]["kind"], "array");
    assert_eq!(envelope["summary"]["item_count"], 3);
}

#[tokio::test]
async fn configured_timeouts_limits_and_default_headers_take_effect() {
    let server = MockServer::start().await;
    Mock::given(path("/slow"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    Mock::given(path("/headers"))
        .and(header("x-team", "platform"))
        .and(header("x-kind", "operation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"seen": true})))
        .mount(&server)
        .await;
    Mock::given(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(5_000)))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        "http",
        &json!({
            "base_url": server.uri(),
            "timeout_ms": 20_000,
            "max_response_bytes": 2_000,
            "default_headers": {"X-Team": "platform", "X-Kind": "default"},
            "operations": [
                {"name": "slow", "path": "/slow", "timeout_ms": 300, "effect": read_only_effect(true)},
                {"name": "headers", "path": "/headers", "headers": {"x-kind": "operation"},
                 "effect": read_only_effect(true)},
                {"name": "big", "path": "/big", "effect": read_only_effect(true)}
            ]
        }),
        &[],
    );
    let slow = call(dir.path(), "slow", "{}", &[]);
    assert!(!slow.status.success());
    assert!(stdout(&slow).contains("300"), "{}", stdout(&slow));
    let slow = parsed(&slow);
    assert_eq!(slow["error"]["kind"], "http_timeout");
    assert_eq!(slow["capture_budget"]["source"], "unavailable");

    let headers = parsed(&call(dir.path(), "headers", "{}", &[]));
    assert_eq!(headers["data_preview"]["seen"], true, "{headers}");
    assert_eq!(headers["capture_budget"]["source"], "profile");

    let big = parsed(&call(dir.path(), "big", "{}", &[]));
    assert!(has_warning(&big, "max_response_bytes (2000)"));
    assert_eq!(big["capture_budget"]["limits"][0]["max_bytes"], 2_000);
}

#[test]
fn a_limit_that_is_not_a_positive_integer_is_refused_at_discovery() {
    let dir = tempfile::tempdir().unwrap();
    for (field, value) in [
        ("timeout_ms", json!(0)),
        ("timeout_ms", json!("5s")),
        ("max_response_bytes", json!(-1)),
    ] {
        let mut seed = json!({
            "base_url": "http://127.0.0.1:9",
            "operations": [{"name": "get", "path": "/"}]
        });
        seed[field] = value.clone();
        let path = dir.path().join("bad.json");
        fs::write(&path, seed.to_string()).unwrap();
        let output = run(
            dir.path(),
            &[
                "discover",
                "src",
                "--kind",
                "http",
                "--seed",
                path.to_str().unwrap(),
            ],
        );
        assert!(!output.status.success(), "{field}={value}");
        assert!(stdout(&output).contains(field), "{}", stdout(&output));
    }
}

#[tokio::test]
async fn a_templated_url_from_add_http_is_callable_with_its_placeholders() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/issues"))
        .and(query_param("state", "open"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": 1}])))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/repos/{{owner}}/issues?state={{state}}", server.uri());
    let added = run(
        dir.path(),
        &[
            "source",
            "add-http",
            "src",
            "--operation",
            "issues",
            "--url",
            &url,
            "--probe",
        ],
    );
    assert!(added.status.success(), "{}", stdout(&added));
    let added = parsed(&added);
    // Nothing was invented to probe with, and the suggested command names the
    // arguments it needs.
    assert!(has_warning(&added, "no example value"), "{added}");
    let next = added["next_steps"].to_string();
    assert!(next.contains("owner") && next.contains("state"), "{next}");

    let missing = call(dir.path(), "issues", r#"{"owner":"acme"}"#, &[]);
    assert!(stdout(&missing).contains("missing parameters: state"));
    let extra = call(
        dir.path(),
        "issues",
        r#"{"owner":"acme","state":"open","typo":1}"#,
        &[],
    );
    assert!(stdout(&extra).contains("unknown parameters: typo"));
    let issues = call(
        dir.path(),
        "issues",
        r#"{"owner":"acme","state":"open"}"#,
        &[],
    );
    assert!(issues.status.success(), "{}", stdout(&issues));
}

#[test]
fn a_templated_command_from_add_cli_is_callable_and_json_braces_stay_literal() {
    let dir = tempfile::tempdir().unwrap();
    let added = run(
        dir.path(),
        &[
            "source",
            "add-cli",
            "src",
            "--operation",
            "echo",
            "--read-only",
            "--",
            "printf",
            "%s",
            r#"{"filter":{"id":"{id}"},"limit":{limit}}"#,
        ],
    );
    assert!(added.status.success(), "{}", stdout(&added));
    let output = call(dir.path(), "echo", r#"{"id":"abc","limit":5}"#, &[]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert_eq!(
        parsed(&output)["data_preview"],
        json!({"filter": {"id": "abc"}, "limit": 5})
    );
}

#[test]
fn a_template_argument_missing_from_a_declared_schema_is_reported_at_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let report = discover(
        dir.path(),
        "http",
        &json!({
            "base_url": "http://127.0.0.1:9",
            "operations": [{
                "name": "get", "path": "/items/{identifier}",
                "input_schema": {"type": "object", "properties": {"id": {"type": "string"}}}
            }]
        }),
        &[],
    );
    assert!(has_warning(&report, "{identifier}"), "{report}");
}

#[tokio::test]
async fn a_probe_that_returns_an_error_teaches_no_shape() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let report = discover(
        dir.path(),
        "http",
        &json!({
            "base_url": server.uri(),
            "operations": [{"name": "get", "path": "/x", "effect": read_only_effect(true)}]
        }),
        &["--probe"],
    );
    assert_eq!(report["operations_probed"], 1);
    assert_eq!(report["shapes_learned"], 0);
    assert!(has_warning(&report, "error result"));
    assert!(learned_shape(dir.path()).is_null());
}

#[tokio::test]
async fn an_unauthenticated_request_says_which_credential_was_missing() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"public": true})))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        "http",
        &json!({
            "base_url": server.uri(),
            "auth": [{"name": "api", "env": "PROG_TEST_ABSENT_TOKEN",
                      "header": "Authorization", "format": "Bearer {value}"}],
            "operations": [{"name": "get", "path": "/", "effect": read_only_effect(true)}]
        }),
        &[],
    );
    for status in ["stored", "hit"] {
        let envelope = parsed(&call(dir.path(), "get", "{}", &[]));
        assert_eq!(envelope["cache"]["status"], status);
        assert!(
            has_warning(&envelope, "PROG_TEST_ABSENT_TOKEN"),
            "{envelope}"
        );
    }
    let authenticated = prog_with_env(
        &[
            "--dir",
            dir.path().to_str().unwrap(),
            "--format",
            "full",
            "call",
            "src",
            "get",
            "--args",
            "{}",
        ],
        &[("PROG_TEST_ABSENT_TOKEN", "value-1")],
    );
    assert!(!has_warning(
        &parsed(&authenticated),
        "PROG_TEST_ABSENT_TOKEN"
    ));
}
