//! MCP over Streamable HTTP, against local servers only. The rules are those of
//! HTTP sources: credentials from the environment, same-origin redirects, and
//! limits on time and size.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use prog_adapters::mcp::{McpSource, McpTaskStatus};
use prog_core::{AuthRef, Extra};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, Request, Respond, ResponseTemplate,
    matchers::{any, header, method, path},
};

/// A variable Cargo always sets for a running test, so no test has to change
/// the process environment.
const PRESENT_ENV: &str = "CARGO_MANIFEST_DIR";

/// A stateless MCP server. `sse` picks the response form.
#[derive(Clone, Default)]
struct Mcp {
    sse: bool,
    session: Option<&'static str>,
}

impl Mcp {
    fn result(&self, message: &Value) -> Value {
        match message["method"].as_str().unwrap() {
            "initialize" => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {
                    "tools": {}, "resources": {},
                    "tasks": {"requests": {"tools": {"call": {}}}, "cancel": {}}
                },
                "serverInfo": {"name": "remote", "version": "1"}
            }),
            "tools/list" => json!({"tools": [
                {"name": "search", "inputSchema": {"type": "object"},
                 "annotations": {"readOnlyHint": true}},
                {"name": "delete", "inputSchema": {"type": "object"}}
            ]}),
            "resources/list" => {
                json!({"resources": [{"uri": "notes://one", "name": "one"}]})
            }
            "resources/templates/list" => json!({"resourceTemplates": []}),
            "resources/read" => {
                json!({"contents": [{"uri": message["params"]["uri"], "text": "note body"}]})
            }
            "tools/call" if message["params"].get("task").is_some() => {
                json!({"task": task("working")})
            }
            "tools/call" => json!({
                "content": [{"type": "text", "text": message["params"]["arguments"].to_string()}]
            }),
            "tasks/get" => task("working"),
            "tasks/cancel" => task("cancelled"),
            other => panic!("unexpected method {other}"),
        }
    }
}

fn task(status: &str) -> Value {
    json!({
        "taskId": "remote-task", "status": status, "ttl": 60_000, "pollInterval": 250,
        "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z"
    })
}

impl Respond for Mcp {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if request.method.as_str() != "POST" {
            return ResponseTemplate::new(405);
        }
        let message: Value = serde_json::from_slice(&request.body).unwrap();
        let Some(id) = message.get("id") else {
            return ResponseTemplate::new(202);
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": self.result(&message)});
        let mut response = ResponseTemplate::new(200);
        if message["method"] == "initialize"
            && let Some(session) = self.session
        {
            response = response.insert_header("mcp-session-id", session);
        }
        if self.sse {
            let progress = json!({
                "jsonrpc": "2.0", "method": "notifications/message",
                "params": {"level": "info", "data": "working"}
            });
            response.set_body_raw(
                format!("event: message\ndata: {progress}\n\nevent: message\ndata: {reply}\n\n"),
                "text/event-stream; charset=utf-8",
            )
        } else {
            response.set_body_json(reply)
        }
    }
}

async fn serve(responder: impl Respond + 'static) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/mcp"))
        .respond_with(responder)
        .mount(&server)
        .await;
    server
}

fn source(server: &MockServer) -> McpSource {
    McpSource {
        id: "remote".to_string(),
        url: Some(format!("{}/mcp", server.uri())),
        timeout_ms: 5_000,
        ..McpSource::default()
    }
}

fn auth(env: &str) -> AuthRef {
    AuthRef {
        name: "api".to_string(),
        env: env.to_string(),
        header: Some("Authorization".to_string()),
        format: Some("Bearer {value}".to_string()),
        extra: Extra::new(),
    }
}

/// JSON-RPC methods received, in order.
async fn methods(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            serde_json::from_slice::<Value>(&request.body)
                .ok()
                .and_then(|message| message["method"].as_str().map(str::to_string))
                .unwrap_or_else(|| request.method.to_string())
        })
        .collect()
}

#[tokio::test]
async fn discovers_and_calls_with_json_and_with_event_streams() {
    for sse in [false, true] {
        let server = serve(Mcp {
            sse,
            session: Some("session-1"),
        })
        .await;
        let source = source(&server);
        let discovery = source.discover().await.unwrap();
        let profile = discovery.profile;
        assert!(profile.trust.allow_network);
        assert!(
            profile
                .operations
                .iter()
                .all(|operation| operation.effects.network),
            "every operation of a remote server uses the network"
        );
        let delete = profile
            .operations
            .iter()
            .find(|operation| operation.id == "delete")
            .unwrap();
        assert!(delete.effects.mutating && delete.effects.requires_confirmation);

        let result = source
            .call_tool("search", &json!({"query": "rust"}))
            .await
            .unwrap();
        assert_eq!(result.data["query"], "rust");
        assert_eq!(result.diagnostics.stderr, Value::Null);
        assert!(result.provenance.server_command.is_empty());
        assert_eq!(result.provenance.server_url, source.url);
        assert_eq!(result.warnings, Vec::<String>::new());

        let requests = server.received_requests().await.unwrap();
        for request in &requests {
            let message = serde_json::from_slice::<Value>(&request.body).unwrap_or_default();
            if message["method"] == "initialize" {
                assert!(!request.headers.contains_key("mcp-session-id"));
            } else {
                assert_eq!(request.headers["mcp-session-id"], "session-1");
                assert_eq!(request.headers["mcp-protocol-version"], "2025-11-25");
            }
        }
        // Sessions are closed, and nothing listens for unrelated messages.
        assert!(
            requests
                .iter()
                .any(|request| request.method.as_str() == "DELETE")
        );
        assert!(
            requests
                .iter()
                .all(|request| request.method.as_str() != "GET")
        );
    }
}

#[tokio::test]
async fn a_task_outlives_the_connection_that_started_it() {
    let server = serve(Mcp::default()).await;
    let source = source(&server);
    let started = source
        .call_tool_as_task("search", &json!({}), Some(60_000))
        .await
        .unwrap();
    assert_eq!(started.warnings, Vec::<String>::new());
    let fetched = source.get_task(&started.task.task_id).await.unwrap();
    assert_eq!(fetched.task.status, McpTaskStatus::Working);
    assert_eq!(fetched.task.ttl_ms, Some(60_000));
    assert_eq!(fetched.task.poll_interval_ms, Some(250));
}

#[tokio::test]
async fn credentials_come_from_the_environment_and_never_reach_results() {
    let secret = std::env::var(PRESENT_ENV).unwrap();
    let server = MockServer::start().await;
    Mock::given(path("/mcp"))
        .and(header("authorization", format!("Bearer {secret}").as_str()))
        .and(header("x-team", "platform"))
        .respond_with(Mcp::default())
        .mount(&server)
        .await;
    let source = McpSource {
        auth: vec![auth(PRESENT_ENV)],
        default_headers: BTreeMap::from([("X-Team".to_string(), "platform".to_string())]),
        ..source(&server)
    };
    let result = source.call_tool("search", &json!({})).await.unwrap();
    assert!(!format!("{result:?}").contains(&secret));
}

#[tokio::test]
async fn a_refused_credential_names_the_missing_variable() {
    let server = serve(ResponseTemplate::new(401).set_body_string("token required")).await;
    let source = McpSource {
        auth: vec![auth("PROG_TEST_ABSENT_TOKEN")],
        ..source(&server)
    };
    let error = source.discover().await.unwrap_err();
    assert_eq!(error.kind(), "mcp_transport");
    let message = error.to_string();
    assert!(message.contains("HTTP 401"), "{message}");
    assert!(message.contains("PROG_TEST_ABSENT_TOKEN"), "{message}");
}

#[tokio::test]
async fn an_inline_credential_is_refused_before_any_request() {
    let server = serve(Mcp::default()).await;
    let host = server.uri().trim_start_matches("http://").to_string();
    let with_url = |url: String| McpSource {
        url: Some(url),
        ..source(&server)
    };
    for source in [
        with_url(format!("http://user:hunter2@{host}/mcp")),
        with_url(format!("http://{host}/mcp?api_key=hunter2")),
        with_url(format!("ftp://{host}/mcp?hunter2")),
        McpSource {
            default_headers: BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer hunter2".to_string(),
            )]),
            ..source(&server)
        },
    ] {
        let error = source.discover().await.unwrap_err();
        assert_eq!(error.kind(), "bad_args");
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn redirects_stay_on_the_origin_and_keep_the_request() {
    let elsewhere = serve(Mcp::default()).await;
    let target = format!("{}/mcp", elsewhere.uri());
    let crossing = serve(ResponseTemplate::new(307).insert_header("location", target)).await;
    let error = McpSource {
        auth: vec![auth(PRESENT_ENV)],
        ..source(&crossing)
    }
    .discover()
    .await
    .unwrap_err();
    assert!(error.to_string().contains("cross-origin"), "{error}");
    assert!(elsewhere.received_requests().await.unwrap().is_empty());

    // A 302 would turn the message into a GET without a body.
    let downgrade = serve(ResponseTemplate::new(302).insert_header("location", "/moved")).await;
    let error = source(&downgrade).discover().await.unwrap_err();
    assert!(error.to_string().contains("with a GET"), "{error}");

    let same = MockServer::start().await;
    Mock::given(path("/mcp"))
        .respond_with(ResponseTemplate::new(308).insert_header("location", "/v2/mcp"))
        .mount(&same)
        .await;
    Mock::given(path("/v2/mcp"))
        .respond_with(Mcp::default())
        .mount(&same)
        .await;
    source(&same).discover().await.unwrap();
}

#[tokio::test]
async fn oversized_responses_fail_and_name_the_limit() {
    for sse in [false, true] {
        let server = serve(Mcp { sse, session: None }).await;
        let source = McpSource {
            max_message_bytes: 4_000,
            ..source(&server)
        };
        source.call_tool("search", &json!({})).await.unwrap();
        let error = source
            .call_tool("search", &json!({"query": "x".repeat(8_000)}))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), "mcp_transport");
        assert!(
            error.to_string().contains("max_message_bytes (4000)"),
            "sse={sse}: {error}"
        );
    }
}

/// Answers the handshake normally and `tools/call` with `call`.
struct OnCall<F>(F);

impl<F: Fn(&Value) -> ResponseTemplate + Send + Sync> Respond for OnCall<F> {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(message) if message["method"] == "tools/call" => (self.0)(&message),
            _ => Mcp::default().respond(request),
        }
    }
}

#[tokio::test]
async fn a_slow_server_times_out() {
    let server = serve(OnCall(|_: &Value| {
        ResponseTemplate::new(200).set_delay(Duration::from_secs(30))
    }))
    .await;
    let source = McpSource {
        timeout_ms: 400,
        ..source(&server)
    };
    let started = Instant::now();
    let error = source.call_tool("search", &json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "mcp_timeout");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_stream_that_ends_without_an_answer_fails_and_never_repeats_the_call() {
    let server = serve(OnCall(|_: &Value| {
        ResponseTemplate::new(200).set_body_raw(": nothing\n\n", "text/event-stream")
    }))
    .await;
    let source = McpSource {
        timeout_ms: 3_000,
        ..source(&server)
    };
    let started = Instant::now();
    let error = source.call_tool("delete", &json!({})).await.unwrap_err();
    assert!(
        matches!(
            error.kind(),
            "mcp_transport" | "mcp_timeout" | "mcp_protocol"
        ),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(8));
    let calls = methods(&server).await;
    assert_eq!(
        calls
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        1,
        "{calls:?}"
    );
}

#[tokio::test]
async fn an_interrupted_stream_resumes_from_its_last_event() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header("last-event-id", "event-7"))
        .respond_with(|_: &Request| {
            // The call is the third request of its connection, so its id is
            // read from the log rather than assumed.
            ResponseTemplate::new(200).set_body_raw(
                "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"resumed\"}]}}\n\n",
                "text/event-stream",
            )
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(OnCall(|message: &Value| {
            assert_eq!(message["id"], 1, "the resumed reply answers this id");
            ResponseTemplate::new(200)
                .set_body_raw("id: event-7\nretry: 10\ndata:\n\n", "text/event-stream")
        }))
        .mount(&server)
        .await;
    let result = source(&server)
        .call_tool("search", &json!({}))
        .await
        .unwrap();
    assert_eq!(result.data["lines"][0], "resumed");
}

#[tokio::test]
async fn an_expired_session_is_reported_and_the_call_is_not_replayed() {
    struct Expiring;
    impl Respond for Expiring {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let sessions = Mcp {
                sse: false,
                session: Some("short-lived"),
            };
            match serde_json::from_slice::<Value>(&request.body) {
                Ok(message) if message["method"] == "tools/call" => ResponseTemplate::new(404),
                _ => sessions.respond(request),
            }
        }
    }
    let server = serve(Expiring).await;
    let error = source(&server)
        .call_tool("delete", &json!({}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("session"), "{error}");
    let calls = methods(&server).await;
    assert_eq!(
        calls
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        1,
        "{calls:?}"
    );
}

#[tokio::test]
async fn server_errors_keep_their_status_and_json_rpc_errors_keep_their_code() {
    let server = serve(OnCall(|_: &Value| {
        ResponseTemplate::new(502).set_body_raw("<h1>bad gateway</h1>", "text/html")
    }))
    .await;
    let error = source(&server)
        .call_tool("search", &json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "mcp_transport");
    assert!(
        error.to_string().contains("HTTP 502: <h1>bad gateway"),
        "{error}"
    );

    let server = serve(OnCall(|message: &Value| {
        ResponseTemplate::new(400).set_body_json(json!({
            "jsonrpc": "2.0", "id": message["id"],
            "error": {"code": -32602, "message": "query is required"}
        }))
    }))
    .await;
    let error = source(&server)
        .call_tool("search", &json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "mcp_protocol");
    assert!(error.to_string().contains("query is required"), "{error}");

    let server = serve(ResponseTemplate::new(200).set_body_raw("<html>", "text/html")).await;
    let error = source(&server).discover().await.unwrap_err();
    assert!(error.to_string().contains("without JSON"), "{error}");
}

#[tokio::test]
async fn an_unreachable_server_is_a_transport_error_without_its_url() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let source = McpSource {
        id: "gone".to_string(),
        url: Some(format!("http://127.0.0.1:{port}/private-path")),
        timeout_ms: 3_000,
        ..McpSource::default()
    };
    let error = source.discover().await.unwrap_err();
    assert_eq!(error.kind(), "mcp_transport");
    assert!(!error.to_string().contains("private-path"), "{error}");
}
