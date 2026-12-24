//! MCP sources end to end: servers reached by URL, prompts, resource templates,
//! and which of them may run without confirmation. Local servers only.

use std::{fs, path::Path, process::Output};

use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::path};

mod support;

use support::{prog, prog_with_env, stdout};

/// A stateless MCP server that counts nothing and remembers nothing.
struct Remote;

impl Respond for Remote {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let Ok(message) = serde_json::from_slice::<Value>(&request.body) else {
            return ResponseTemplate::new(405);
        };
        let Some(id) = message.get("id") else {
            return ResponseTemplate::new(202);
        };
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap() {
            "initialize" => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {
                    "tools": {}, "resources": {}, "prompts": {},
                    "tasks": {"requests": {"tools": {"call": {}}}, "cancel": {}}
                },
                "serverInfo": {"name": "remote", "version": "1"}
            }),
            "tools/list" => json!({"tools": [
                {"name": "search", "inputSchema": {"type": "object"},
                 "annotations": {"readOnlyHint": true}},
                {"name": "broken", "inputSchema": {"type": "object"},
                 "annotations": {"readOnlyHint": true}},
                {"name": "lookup", "annotations": {"readOnlyHint": true},
                 "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}}},
                {"name": "delete", "inputSchema": {"type": "object"}}
            ]}),
            "resources/list" => json!({"resources": [{"uri": "notes://one", "name": "one"}]}),
            "resources/templates/list" => json!({"resourceTemplates": [
                {"uriTemplate": "notes://{book}/{page}", "name": "note"}
            ]}),
            "prompts/list" => json!({"prompts": [
                {"name": "review", "arguments": [{"name": "topic", "required": true}]}
            ]}),
            "prompts/get" => json!({"messages": [{
                "role": "user",
                "content": {"type": "text", "text": format!("Review {}", params["arguments"]["topic"])}
            }]}),
            "resources/read" => {
                json!({"contents": [{"uri": params["uri"], "text": format!("read {}", params["uri"])}]})
            }
            "tools/call" if params["name"] == "broken" => {
                json!({"content": [{"type": "text", "text": "index offline"}], "isError": true})
            }
            "tools/call" => {
                json!({"content": [{"type": "text", "text": params["arguments"].to_string()}]})
            }
            "tasks/get" => json!({
                "taskId": params["taskId"], "status": "working", "ttl": 1000,
                "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z"
            }),
            "tasks/result" => json!({
                "content": [{"type": "text", "text": "index offline"}],
                "isError": params["taskId"] == "failed"
            }),
            other => panic!("unexpected method {other}"),
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }
}

async fn remote() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/mcp"))
        .respond_with(Remote)
        .mount(&server)
        .await;
    server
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

fn discover(dir: &Path, seed: &Value) -> Output {
    let seed_path = dir.join("seed.json");
    fs::write(&seed_path, seed.to_string()).unwrap();
    run(
        dir,
        &[
            "discover",
            "src",
            "--kind",
            "mcp",
            "--seed",
            seed_path.to_str().unwrap(),
        ],
    )
}

fn discovered(dir: &Path, server: &MockServer) {
    let output = discover(dir, &json!({"url": format!("{}/mcp", server.uri())}));
    assert!(output.status.success(), "{}", stdout(&output));
}

fn call(dir: &Path, operation: &str, args: &str, more: &[&str]) -> Output {
    let mut argv = vec!["call", "src", operation, "--args", args];
    argv.extend_from_slice(more);
    run(dir, &argv)
}

fn error_kind(output: &Output) -> String {
    assert!(!output.status.success(), "{}", stdout(output));
    let error = parsed(output);
    error["error"]["kind"]
        .as_str()
        .or_else(|| error["kind"].as_str())
        .unwrap_or_else(|| panic!("{error:#}"))
        .to_string()
}

fn edit_profile(dir: &Path, edit: impl Fn(&mut Value)) {
    let path = dir.join("profiles/src.json");
    let mut profile: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit(&mut profile);
    fs::write(&path, serde_json::to_vec_pretty(&profile).unwrap()).unwrap();
}

async fn count(server: &MockServer, rpc_method: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .filter(|message| message["method"] == rpc_method)
        .count()
}

#[tokio::test]
async fn a_server_reached_by_url_is_called_cached_and_never_served_a_failure() {
    let server = remote().await;
    let dir = tempfile::tempdir().unwrap();
    discovered(dir.path(), &server);

    let args = r#"{"query":"rust"}"#;
    let stored = parsed(&call(dir.path(), "search", args, &[]));
    assert_eq!(stored["cache"]["status"], "stored", "{stored:#}");
    assert_eq!(stored["data_preview"]["query"], "rust");
    assert_eq!(
        stored["observation"]["capture"]["stop_reason"], "complete",
        "{stored:#}"
    );
    let hit = parsed(&call(dir.path(), "search", args, &[]));
    assert_eq!(hit["cache"]["status"], "hit");
    assert_eq!(count(&server, "tools/call").await, 1);

    for attempt in 1..=2 {
        let failed = parsed(&call(dir.path(), "broken", "{}", &[]));
        assert_eq!(failed["received_error"], true, "attempt {attempt}");
        assert_eq!(count(&server, "tools/call").await, 1 + attempt);
    }
}

#[tokio::test]
async fn a_tool_that_lists_no_arguments_takes_any_and_one_that_lists_them_does_not() {
    let server = remote().await;
    let dir = tempfile::tempdir().unwrap();
    discovered(dir.path(), &server);

    let args = r#"{"query":"rust"}"#;
    let open = call(dir.path(), "search", args, &[]);
    assert!(open.status.success(), "{}", stdout(&open));
    assert_eq!(
        error_kind(&call(dir.path(), "lookup", args, &[])),
        "bad_args"
    );
    assert_eq!(count(&server, "tools/call").await, 1);
}

#[tokio::test]
async fn the_network_gate_covers_every_way_to_reach_a_url_server() {
    let server = remote().await;
    let dir = tempfile::tempdir().unwrap();
    discovered(dir.path(), &server);
    edit_profile(dir.path(), |profile| {
        profile["trust"]["allow_network"] = json!(false);
        // An edited or older profile that forgets the effect stays gated.
        for operation in profile["operations"].as_array_mut().unwrap() {
            operation["effects"]["network"] = json!(false);
        }
    });
    let before = server.received_requests().await.unwrap().len();
    for output in [
        call(dir.path(), "search", "{}", &["--yes"]),
        run(dir.path(), &["mcp-task", "get", "src", "task-1"]),
        run(dir.path(), &["mcp-task", "result", "src", "task-1"]),
        run(dir.path(), &["mcp-task", "cancel", "src", "task-1"]),
        run(
            dir.path(),
            &[
                "mcp-task", "start", "src", "search", "--args", "{}", "--yes",
            ],
        ),
    ] {
        assert_eq!(error_kind(&output), "network_not_trusted");
    }
    assert_eq!(server.received_requests().await.unwrap().len(), before);
}

#[tokio::test]
async fn only_proven_reads_run_without_confirmation() {
    let server = remote().await;
    let dir = tempfile::tempdir().unwrap();
    discovered(dir.path(), &server);

    let note = call(
        dir.path(),
        "resource-template:note",
        r#"{"book":"a","page":"1"}"#,
        &[],
    );
    assert!(note.status.success(), "{}", stdout(&note));
    assert!(stdout(&note).contains("notes://a/1"), "{}", stdout(&note));
    // The operation names its resource, so no argument is needed.
    let one = call(dir.path(), "resource:one", "{}", &[]);
    assert!(one.status.success(), "{}", stdout(&one));

    for (operation, args, sent) in [
        ("delete", "{}", "tools/call"),
        ("prompt:review", r#"{"topic":"cache"}"#, "prompts/get"),
    ] {
        let refused = call(dir.path(), operation, args, &[]);
        assert_eq!(error_kind(&refused), "requires_confirmation", "{operation}");
        assert_eq!(count(&server, sent).await, 0, "{operation}");
        let confirmed = call(dir.path(), operation, args, &["--yes"]);
        assert!(confirmed.status.success(), "{}", stdout(&confirmed));
    }
    let missing = call(dir.path(), "prompt:review", "{}", &["--yes"]);
    assert_eq!(error_kind(&missing), "bad_args");
}

#[tokio::test]
async fn a_credential_is_read_from_the_environment_and_never_stored() {
    let server = remote().await;
    let dir = tempfile::tempdir().unwrap();
    let seed = json!({
        "url": format!("{}/mcp", server.uri()),
        "auth": [{
            "name": "api", "env": "PROG_TEST_MCP_TOKEN",
            "header": "Authorization", "format": "Bearer {value}"
        }],
        "default_headers": {"X-Team": "platform"}
    });
    let seed_path = dir.path().join("seed.json");
    fs::write(&seed_path, seed.to_string()).unwrap();
    let dir_arg = dir.path().to_str().unwrap();
    let env = [("PROG_TEST_MCP_TOKEN", "mcp-token-value")];
    for args in [
        vec![
            "--dir",
            dir_arg,
            "discover",
            "src",
            "--kind",
            "mcp",
            "--seed",
            seed_path.to_str().unwrap(),
        ],
        vec!["--dir", dir_arg, "call", "src", "search", "--args", "{}"],
    ] {
        let output = prog_with_env(&args, &env);
        assert!(output.status.success(), "{}", stdout(&output));
        assert!(!stdout(&output).contains("mcp-token-value"));
    }
    for request in server.received_requests().await.unwrap() {
        assert_eq!(request.headers["authorization"], "Bearer mcp-token-value");
        assert_eq!(request.headers["x-team"], "platform");
    }
    let profile = fs::read_to_string(dir.path().join("profiles/src.json")).unwrap();
    assert!(profile.contains("PROG_TEST_MCP_TOKEN"));
    assert!(!profile.contains("mcp-token-value"));
    // A different credential is a different caller, so nothing is reused.
    let other = prog_with_env(
        &[
            "--dir", dir_arg, "--format", "full", "call", "src", "search", "--args", "{}",
        ],
        &[("PROG_TEST_MCP_TOKEN", "someone-else")],
    );
    assert_eq!(parsed(&other)["cache"]["status"], "stored");
}

#[tokio::test]
async fn an_unusable_seed_is_refused_and_stores_no_profile() {
    let server = remote().await;
    let url = format!("{}/mcp", server.uri());
    for seed in [
        json!({"url": url, "command": "python3"}),
        json!({"url": url, "timeout_ms": 0}),
        json!({"url": url, "max_message_bytes": "large"}),
        json!({"url": format!("{url}?token=abc")}),
        json!({"url": url, "default_headers": {"Authorization": "Bearer abc"}}),
        json!({"url": "notes://local"}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            error_kind(&discover(dir.path(), &seed)),
            "bad_args",
            "{seed}"
        );
        assert!(!dir.path().join("profiles/src.json").exists());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn discovering_again_keeps_an_opt_out_of_automatic_confirmation() {
    let server = remote().await;
    let dir = tempfile::tempdir().unwrap();
    discovered(dir.path(), &server);
    edit_profile(dir.path(), |profile| {
        profile["trust"]["auto_upgrade"] = json!(false);
    });
    discovered(dir.path(), &server);
    let refused = call(dir.path(), "resource:one", "{}", &[]);
    assert_eq!(error_kind(&refused), "requires_confirmation");
}

#[tokio::test]
async fn discovering_again_keeps_the_credentials_and_the_server_of_a_source() {
    let (server, other) = (remote().await, remote().await);
    let dir = tempfile::tempdir().unwrap();
    let auth = json!([
        {"name": "api", "env": "PROG_TEST_MCP", "header": "Authorization", "format": "Bearer {value}"}
    ]);
    let url = |server: &MockServer| format!("{}/mcp", server.uri());
    let first = discover(
        dir.path(),
        &json!({"url": url(&server), "auth": auth, "timeout_ms": 9000}),
    );
    assert!(first.status.success(), "{}", stdout(&first));
    edit_profile(dir.path(), |profile| {
        profile["trust"]["allow_network"] = json!(false);
        // A tool that the server no longer offers.
        let mut gone = profile["operations"][0].clone();
        gone["id"] = json!("tool:gone");
        profile["operations"].as_array_mut().unwrap().push(gone);
    });
    let profile = || {
        serde_json::from_slice::<Value>(&fs::read(dir.path().join("profiles/src.json")).unwrap())
            .unwrap()
    };

    let again = discover(dir.path(), &json!({"url": url(&server)}));
    assert!(again.status.success(), "{}", stdout(&again));
    assert!(stdout(&again).contains("trust.allow_network"));
    assert_eq!(profile()["auth"][0]["env"], "PROG_TEST_MCP");
    assert_eq!(profile()["trust"]["allow_network"], false);
    assert_eq!(profile()["adapter"]["mcp"]["timeout_ms"], 9000);

    let before = profile();
    let moved = discover(dir.path(), &json!({"url": url(&other)}));
    assert_eq!(error_kind(&moved), "bad_args");
    assert!(stdout(&moved).contains("another source id"));
    assert_eq!(profile(), before);
}

#[tokio::test]
async fn a_credential_is_refused_by_its_form_when_its_name_is_ordinary() {
    let server = remote().await;
    let url = format!("{}/mcp", server.uri());
    let token = format!("ghp_{}", "a1B2".repeat(9));
    for seed in [
        json!({"url": url, "default_headers": {"X-Auth": format!("Bearer {}", "k".repeat(24))}}),
        json!({"url": url, "default_headers": {"X-Team": token}}),
        json!({"url": format!("{url}/{token}")}),
        json!({"url": format!("{url}?t={token}")}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let output = discover(dir.path(), &seed);
        assert_eq!(error_kind(&output), "bad_args", "{seed}");
        let text = stdout(&output);
        assert!(text.contains("auth"), "{text}");
        assert!(!text.contains(&token) && !text.contains("kkkk"), "{text}");
        assert!(!dir.path().join("profiles/src.json").exists());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_task_result_fails_the_command() {
    let server = remote().await;
    let dir = tempfile::tempdir().unwrap();
    discovered(dir.path(), &server);
    for (task, succeeded) in [("done", true), ("failed", false)] {
        let output = run(dir.path(), &["mcp-task", "result", "src", task]);
        assert_eq!(output.status.success(), succeeded, "{}", stdout(&output));
        // The failure is captured evidence, not a command that broke.
        let result = parsed(&output);
        assert_eq!(result["payload"]["received_error"], !succeeded, "{result}");
        assert!(result["observation_id"].is_string());
    }
}

#[tokio::test]
async fn a_listed_resource_reads_only_its_own_uri() {
    let server = remote().await;
    let dir = tempfile::tempdir().unwrap();
    discovered(dir.path(), &server);
    let other = call(
        dir.path(),
        "resource:one",
        r#"{"uri":"file:///etc/passwd"}"#,
        &[],
    );
    assert_eq!(error_kind(&other), "bad_args");
    assert_eq!(count(&server, "resources/read").await, 0);
    for args in ["{}", r#"{"uri":"notes://one"}"#] {
        let own = call(dir.path(), "resource:one", args, &["--refresh"]);
        assert!(own.status.success(), "{}", stdout(&own));
    }
}
