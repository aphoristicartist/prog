//! `prog call --pages` must say why it stopped, and must never let a failed or
//! partial chain read as a finished one.

use std::{fs, path::Path, time::Duration};

use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path, query_param, query_param_is_missing},
};

mod support;

use support::{prog, stdout};

fn read_only_effect() -> Value {
    json!({
        "read_only": true, "mutating": false, "network": true, "shell": false,
        "sensitive": false, "cacheable": true, "requires_confirmation": false
    })
}

fn discover(dir: &Path, seed: &Value) {
    let seed_path = dir.join("seed.json");
    fs::write(&seed_path, seed.to_string()).unwrap();
    let output = prog(&[
        "--dir",
        dir.to_str().unwrap(),
        "discover",
        "api",
        "--kind",
        "http",
        "--seed",
        seed_path.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stdout(&output));
}

/// One read-only `list` operation; `extra` overrides operation fields.
fn list_seed(base_url: &str, extra: Value) -> Value {
    let mut operation = json!({
        "name": "list",
        "method": "GET",
        "path": "/items",
        "effect": read_only_effect()
    });
    for (key, value) in extra.as_object().unwrap() {
        operation[key] = value.clone();
    }
    json!({"kind": "http", "base_url": base_url, "operations": [operation]})
}

fn call(dir: &Path, args: &str, more: &[&str]) -> Value {
    let mut argv = vec![
        "--dir",
        dir.to_str().unwrap(),
        "--format",
        "full",
        "call",
        "api",
        "list",
        "--args",
        args,
    ];
    argv.extend_from_slice(more);
    let output = prog(&argv);
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", stdout(&output)))
}

fn has_warning(envelope: &Value, needle: &str) -> bool {
    envelope["warnings"].as_array().is_some_and(|warnings| {
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().contains(needle))
    })
}

fn resume_action(envelope: &Value) -> Option<&Value> {
    envelope["next_actions"]
        .as_array()?
        .iter()
        .find(|action| action["kind"] == "call" && action.get("source_id").is_some())
}

#[tokio::test]
async fn relative_link_target_resolves_against_the_request_url() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/items"))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", "</v1/items?page=2>; rel=\"next\"")
                .set_body_json(json!({"items": [1]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    // Page 2 links with a path-relative reference and an unquoted rel.
    Mock::given(method("GET"))
        .and(path("/v1/items"))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", "<items?page=3>; rel=next")
                .set_body_json(json!({"items": [2]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/items"))
        .and(query_param("page", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [3]})))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(&server.uri(), json!({"path": "/v1/items"})),
    );
    let envelope = call(dir.path(), "{}", &["--pages", "5"]);
    assert_eq!(envelope["pagination"]["pages_fetched"], 3, "{envelope}");
    assert_eq!(envelope["pagination"]["stop_reason"], "no_more");
}

#[tokio::test]
async fn relative_link_cannot_leave_the_source_origin() {
    let server = MockServer::start().await;
    let other = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": ["foreign"]})))
        .expect(0)
        .mount(&other)
        .await;
    let authority = other.uri().trim_start_matches("http://").to_string();
    // A scheme-relative reference is still a relative reference.
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", format!("<//{authority}/items>; rel=\"next\""))
                .set_body_json(json!({"items": [1]})),
        )
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    discover(dir.path(), &list_seed(&server.uri(), json!({})));
    let envelope = call(dir.path(), "{}", &["--pages", "3"]);
    assert_eq!(envelope["pagination"]["pages_fetched"], 1);
    assert_eq!(envelope["pagination"]["stop_reason"], "fetch_failed");
    assert!(has_warning(
        &envelope,
        "cross-host pagination continuation refused"
    ));
    // Following the link again would be refused again, so it is not offered.
    let offered = envelope["next_actions"].as_array().unwrap();
    assert!(
        !offered.iter().any(|action| action["kind"] == "call"),
        "{envelope}"
    );
}

#[tokio::test]
async fn a_failed_page_is_never_reported_as_the_end_of_the_chain() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("cursor", "start"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"items": [1], "next_cursor": "bad"})),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("cursor", "bad"))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(json!({"error": "upstream exploded"})),
        )
        .expect(2)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(
            &server.uri(),
            json!({"query": {"cursor": "{cursor}"}, "args": {"cursor": "string"}}),
        ),
    );
    let args = r#"{"cursor":"start"}"#;
    let envelope = call(dir.path(), args, &["--pages", "3"]);
    let pagination = &envelope["pagination"];
    assert_eq!(pagination["stop_reason"], "page_error", "{envelope}");
    assert_eq!(pagination["pages_fetched"], 1, "an error is not a page");
    assert!(has_warning(&envelope, "HTTP status 500"));
    // The error body stays readable as evidence.
    let failed = &pagination["failed_page"];
    assert_eq!(failed["page"], 2);
    assert_eq!(failed["status"], "500");
    let evidence = prog(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "expand",
        failed["cursor"].as_str().unwrap(),
        "--path",
        "/error",
    ]);
    assert!(stdout(&evidence).contains("upstream exploded"));
    // The error body taught the profile nothing.
    assert!(
        !pagination["merged_shape"].to_string().contains("error"),
        "{}",
        pagination["merged_shape"]
    );
    let resume = resume_action(&envelope).expect("an unfinished chain offers a resume");
    assert_eq!(resume["args"]["cursor"], "bad");

    // The unfinished chain is not a reusable answer to the same request.
    let again = call(dir.path(), args, &["--pages", "3"]);
    assert_eq!(again["cache"]["status"], "stored");
    assert_eq!(again["pagination"]["stop_reason"], "page_error");

    // A narrower request may reuse page 1, but keeps the original caveat.
    let hit = call(dir.path(), args, &[]);
    assert_eq!(hit["cache"]["status"], "hit");
    assert_eq!(hit["pagination"]["stop_reason"], "page_error");
    assert!(has_warning(&hit, "HTTP status 500"), "{hit}");
}

#[tokio::test]
async fn a_page_that_times_out_reports_a_failed_fetch() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("cursor", "start"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"items": [1], "next_cursor": "slow"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("cursor", "slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(20))
                .set_body_json(json!({"items": [2]})),
        )
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let mut seed = list_seed(
        &server.uri(),
        json!({"query": {"cursor": "{cursor}"}, "args": {"cursor": "string"}}),
    );
    seed["timeout_ms"] = json!(1500);
    discover(dir.path(), &seed);
    let envelope = call(dir.path(), r#"{"cursor":"start"}"#, &["--pages", "2"]);
    assert_eq!(envelope["pagination"]["pages_fetched"], 1);
    assert_eq!(envelope["pagination"]["stop_reason"], "fetch_failed");
    assert!(resume_action(&envelope).is_some());
}

#[tokio::test]
async fn explicit_end_markers_stop_the_chain_and_empty_tokens_do_not_restart_it() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [1], "page": 1, "per_page": 1, "has_more": false
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/empty"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"items": [1], "next_cursor": ""})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let paged = tempfile::tempdir().unwrap();
    discover(
        paged.path(),
        &list_seed(
            &server.uri(),
            json!({"query": {"page": "{page}"}, "args": {"page": "integer"}}),
        ),
    );
    let envelope = call(paged.path(), r#"{"page":1}"#, &["--pages", "4"]);
    assert_eq!(envelope["pagination"]["pages_fetched"], 1);
    assert_eq!(envelope["pagination"]["stop_reason"], "no_more");

    let empty = tempfile::tempdir().unwrap();
    discover(
        empty.path(),
        &list_seed(
            &server.uri(),
            json!({
                "path": "/empty",
                "query": {"cursor": "{cursor}"},
                "args": {"cursor": "string"}
            }),
        ),
    );
    let envelope = call(empty.path(), r#"{"cursor":"start"}"#, &["--pages", "4"]);
    assert_eq!(envelope["pagination"]["pages_fetched"], 1);
    assert_eq!(envelope["pagination"]["stop_reason"], "no_more");
}

#[tokio::test]
async fn a_source_that_repeats_its_cursor_is_not_followed_in_circles() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"items": [1], "next_cursor": "same"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(
            &server.uri(),
            json!({"query": {"cursor": "{cursor}"}, "args": {"cursor": "string"}}),
        ),
    );
    let envelope = call(dir.path(), r#"{"cursor":"same"}"#, &["--pages", "4"]);
    assert_eq!(envelope["pagination"]["pages_fetched"], 1);
    assert_eq!(envelope["pagination"]["stop_reason"], "unresolved");
}

#[tokio::test]
async fn more_pages_without_a_way_to_ask_for_them_is_not_the_end() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"items": [1], "has_more": true})),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    discover(dir.path(), &list_seed(&server.uri(), json!({})));
    let envelope = call(dir.path(), "{}", &["--pages", "3"]);
    assert_eq!(envelope["pagination"]["stop_reason"], "unresolved");
    assert!(has_warning(&envelope, "more pages"), "{envelope}");
}

#[tokio::test]
async fn a_truncated_page_cannot_prove_the_chain_ended() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": ["x".repeat(4000)], "next_cursor": "lost-behind-the-byte-limit"
        })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut seed = list_seed(&server.uri(), json!({}));
    seed["max_response_bytes"] = json!(1000);
    discover(dir.path(), &seed);
    let envelope = call(dir.path(), "{}", &["--pages", "3"]);
    assert_eq!(envelope["pagination"]["stop_reason"], "unresolved");
}

#[tokio::test]
async fn link_pagination_keeps_templated_headers_past_the_second_page() {
    let server = MockServer::start().await;
    for (page, next) in [(1, Some(2)), (2, Some(3)), (3, None)] {
        let mut response = ResponseTemplate::new(200).set_body_json(json!({"items": [page]}));
        if let Some(next) = next {
            response = response.insert_header(
                "link",
                format!("<{}/items?page={next}>; rel=\"next\"", server.uri()),
            );
        }
        let mock = Mock::given(method("GET"))
            .and(path("/items"))
            .and(header("x-tenant", "acme"));
        let mock = if page == 1 {
            mock.and(query_param_is_missing("page"))
        } else {
            mock.and(query_param("page", page.to_string()))
        };
        mock.respond_with(response).expect(1).mount(&server).await;
    }
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(
            &server.uri(),
            json!({"headers": {"X-Tenant": "{tenant}"}, "args": {"tenant": "string"}}),
        ),
    );
    let envelope = call(dir.path(), r#"{"tenant":"acme"}"#, &["--pages", "5"]);
    assert_eq!(envelope["pagination"]["pages_fetched"], 3, "{envelope}");
    assert_eq!(envelope["pagination"]["stop_reason"], "no_more");
}

#[tokio::test]
async fn a_paused_link_chain_resumes_with_the_exact_offered_command() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", "</items?page=2>; rel=\"next\"")
                .set_body_json(json!({"items": ["first"]})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", "</items?page=3>; rel=\"next\"")
                .set_body_json(json!({"items": ["second"]})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("page", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": ["third"]})))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    discover(dir.path(), &list_seed(&server.uri(), json!({})));
    let envelope = call(dir.path(), "{}", &["--pages", "2"]);
    assert_eq!(envelope["pagination"]["stop_reason"], "page_cap");
    let resume = resume_action(&envelope).expect("resume");
    let argv: Vec<String> = serde_json::from_value(resume["argv"].clone()).unwrap();
    assert_eq!(argv[0], "prog");
    let mut command = vec!["--dir", dir.path().to_str().unwrap(), "--format", "full"];
    command.extend(argv[1..].iter().map(String::as_str));
    let resumed = prog(&command);
    assert!(resumed.status.success(), "{}", stdout(&resumed));
    let resumed: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(resumed["data_preview"]["items"][0], "third");
}

#[tokio::test]
async fn page_url_is_bound_to_the_source_origin_and_to_safe_reads() {
    let server = MockServer::start().await;
    let other = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": ["foreign"]})))
        .expect(0)
        .mount(&other)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut seed = list_seed(&server.uri(), json!({}));
    seed["operations"].as_array_mut().unwrap().push(json!({
        "name": "create", "method": "POST", "path": "/items"
    }));
    discover(dir.path(), &seed);
    let dir_arg = dir.path().to_str().unwrap();
    let foreign = format!("{}/items", other.uri());
    let refused = prog(&[
        "--dir",
        dir_arg,
        "call",
        "api",
        "list",
        "--args",
        "{}",
        "--page-url",
        &foreign,
    ]);
    assert!(!refused.status.success());
    assert!(stdout(&refused).contains("cross-host"));

    let own = format!("{}/items", server.uri());
    let mutating = prog(&[
        "--dir",
        dir_arg,
        "call",
        "api",
        "create",
        "--args",
        "{}",
        "--yes",
        "--page-url",
        &own,
    ]);
    assert!(!mutating.status.success());
    assert!(
        stdout(&mutating).contains("read-only"),
        "{}",
        stdout(&mutating)
    );
}

#[tokio::test]
async fn an_optional_cursor_argument_receives_the_token_from_the_first_page() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param_is_missing("pageToken"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"items": [1], "nextPageToken": "second"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("pageToken", "second"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [2]})))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(
            &server.uri(),
            json!({
                "query": {"pageToken": "{pageToken}"},
                "input_schema": {
                    "type": "object",
                    "properties": {"pageToken": {"type": "string"}}
                }
            }),
        ),
    );
    let envelope = call(dir.path(), "{}", &["--pages", "3"]);
    assert_eq!(envelope["pagination"]["pages_fetched"], 2, "{envelope}");
    assert_eq!(envelope["pagination"]["stop_reason"], "no_more");
}

#[tokio::test]
async fn stored_resume_arguments_never_contain_caller_secrets() {
    let server = MockServer::start().await;
    for (cursor, next) in [("one", "two"), ("two", "three")] {
        Mock::given(method("GET"))
            .and(path("/items"))
            .and(query_param("cursor", cursor))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"items": [1], "next_cursor": next})),
            )
            .mount(&server)
            .await;
    }
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(
            &server.uri(),
            json!({
                "query": {"cursor": "{cursor}", "api_key": "{api_key}"},
                "args": {"cursor": "string", "api_key": "string"}
            }),
        ),
    );
    let secret = "caller-supplied-value-93417";
    let envelope = call(
        dir.path(),
        &format!(r#"{{"cursor":"one","api_key":"{secret}"}}"#),
        &["--pages", "2"],
    );
    assert_eq!(envelope["pagination"]["stop_reason"], "page_cap");
    for entry in walk(dir.path()) {
        let bytes = fs::read(&entry).unwrap();
        assert!(
            !bytes
                .windows(secret.len())
                .any(|window| window == secret.as_bytes()),
            "secret persisted in {}",
            entry.display()
        );
    }
}

fn walk(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}
