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

#[tokio::test]
async fn a_declared_sensitive_argument_is_never_written_to_disk() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(|request: &wiremock::Request| {
            // The next link repeats the value in the encoding of the server.
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(
                        "</items?{}&page=2>; rel=\"next\"",
                        request.url.query().unwrap_or_default()
                    )
                    .as_str(),
                )
                .set_body_json(json!({"items": [1]}))
        })
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(
            &server.uri(),
            json!({"query": {"ref": "{pin}"}, "sensitive_args": ["pin"]}),
        ),
    );
    for args in [
        r#"{"pin":"orchid lamp*7~z"}"#,
        r#"{"pin":["orchidlamp77","tulipdesk88"]}"#,
    ] {
        let envelope = call(dir.path(), args, &["--pages", "2"]);
        assert_eq!(envelope["pagination"]["pages_fetched"], 2, "{envelope}");
        assert!(
            !envelope["provenance"].to_string().contains("orchid"),
            "{}",
            envelope["provenance"]
        );
    }
    for entry in walk(dir.path()) {
        let bytes = fs::read(&entry).unwrap();
        for secret in ["orchid", "tulip"] {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "'{secret}' persisted in {}",
                entry.display()
            );
        }
    }
}

/// Mount one page of a list for each `(query value, body)` pair of `param`.
async fn mount_pages(server: &MockServer, param: &str, pages: &[(&str, Value)]) {
    for (value, body) in pages {
        Mock::given(method("GET"))
            .and(path("/items"))
            .and(query_param(param, *value))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }
}

/// The query strings the server received, in order.
async fn requested(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.url.query().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn a_response_without_a_paging_signal_is_never_called_complete() {
    for (body, args, seed) in [
        // Paged by a name prog does not know.
        (json!({"items": [1], "more_after": "c2"}), "{}", json!({})),
        // A bare array says nothing about paging, even when asked by page.
        (
            json!([{"id": 1}, {"id": 2}]),
            r#"{"page":1}"#,
            json!({"query": {"page": "{page}"}}),
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        discover(dir.path(), &list_seed(&server.uri(), seed));
        let envelope = call(dir.path(), args, &["--pages", "5"]);
        assert_eq!(envelope["pagination"]["pages_fetched"], 1);
        assert_eq!(
            envelope["pagination"]["stop_reason"], "unresolved",
            "{envelope}"
        );
        assert!(
            has_warning(&envelope, "no paging signal"),
            "the reader must learn why: {envelope}"
        );
    }
}

#[tokio::test]
async fn next_links_and_tokens_in_common_styles_are_followed_to_the_end() {
    let link = |target: &str| match target {
        "" => Value::Null,
        target => json!(target),
    };
    type Style = fn(Value) -> Value;
    let styles: [(&str, bool, Style); 6] = [
        (
            "slack",
            false,
            |next| json!({"ok": true, "response_metadata": {"next_cursor": next.as_str().unwrap_or("")}}),
        ),
        ("camel case", false, |next| json!({"nextCursor": next})),
        ("snake case", false, |next| json!({"next_page_token": next})),
        ("odata", true, |next| match next {
            Value::Null => json!({"value": [2]}),
            next => json!({"value": [1], "@odata.nextLink": next}),
        }),
        (
            "json api",
            true,
            |next| json!({"data": [], "links": {"next": next}}),
        ),
        ("hal", true, |next| match next {
            Value::Null => json!({"_links": {"self": {"href": "/items"}}}),
            next => json!({"_links": {"next": {"href": next}}}),
        }),
    ];
    for (name, by_link, body) in styles {
        let server = MockServer::start().await;
        let next = if by_link { "/items?cursor=c2" } else { "c2" };
        mount_pages(
            &server,
            "cursor",
            &[("start", body(link(next))), ("c2", body(link("")))],
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        discover(
            dir.path(),
            &list_seed(&server.uri(), json!({"query": {"cursor": "{cursor}"}})),
        );
        let envelope = call(dir.path(), r#"{"cursor":"start"}"#, &["--pages", "5"]);
        assert_eq!(
            requested(&server).await,
            ["cursor=start", "cursor=c2"],
            "{name}"
        );
        assert_eq!(envelope["pagination"]["pages_fetched"], 2, "{name}");
        assert_eq!(
            envelope["pagination"]["stop_reason"], "no_more",
            "{name}: {envelope}"
        );
    }
}

#[tokio::test]
async fn next_links_in_a_body_cannot_leave_the_source_origin() {
    let other = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": ["foreign"]})))
        .expect(0)
        .mount(&other)
        .await;
    let foreign = format!("{}/items", other.uri());
    for body in [
        json!({"@odata.nextLink": foreign}),
        json!({"links": {"next": foreign}}),
        json!({"_links": {"next": {"href": foreign}}}),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        discover(dir.path(), &list_seed(&server.uri(), json!({})));
        let envelope = call(dir.path(), "{}", &["--pages", "3"]);
        assert_eq!(
            envelope["pagination"]["stop_reason"], "fetch_failed",
            "{body}: {envelope}"
        );
    }
}

#[tokio::test]
async fn a_next_page_in_an_unusable_form_is_not_the_end() {
    for next in [
        json!({"_links": {"next": {"href": "/items{?page}", "templated": true}}}),
        json!({"links": {"next": 2}}),
        json!({"next": {"page": 3}}),
    ] {
        let server = MockServer::start().await;
        mount_pages(
            &server,
            "cursor",
            &[
                ("start", json!({"next_cursor": "c2"})),
                ("c2", next.clone()),
            ],
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        discover(
            dir.path(),
            &list_seed(&server.uri(), json!({"query": {"cursor": "{cursor}"}})),
        );
        let envelope = call(dir.path(), r#"{"cursor":"start"}"#, &["--pages", "5"]);
        assert_eq!(envelope["pagination"]["pages_fetched"], 2);
        assert_eq!(
            envelope["pagination"]["stop_reason"], "unresolved",
            "{next}: {envelope}"
        );
    }
}

#[tokio::test]
async fn a_page_that_is_not_json_does_not_end_a_json_chain() {
    let server = MockServer::start().await;
    mount_pages(
        &server,
        "cursor",
        &[("start", json!({"items": [1], "next_cursor": "c2"}))],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("cursor", "c2"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("<html>Please sign in</html>", "text/html"),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(&server.uri(), json!({"query": {"cursor": "{cursor}"}})),
    );
    let envelope = call(dir.path(), r#"{"cursor":"start"}"#, &["--pages", "5"]);
    assert_eq!(
        envelope["pagination"]["stop_reason"], "unresolved",
        "{envelope}"
    );
}

/// A server that returns at most 100 of its 250 records, whatever is asked.
async fn capped_server(body: fn(&str, u64, Vec<u64>) -> Value) -> MockServer {
    let server = MockServer::start().await;
    let origin = server.uri();
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(move |request: &wiremock::Request| {
            let offset = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "offset")
                .and_then(|(_, value)| value.parse::<u64>().ok())
                .unwrap_or(0);
            let records = (offset.min(250)..(offset + 100).min(250)).collect();
            ResponseTemplate::new(200).set_body_json(body(&origin, offset, records))
        })
        .mount(&server)
        .await;
    server
}

fn offset_seed(server: &MockServer) -> Value {
    list_seed(
        &server.uri(),
        json!({"query": {"limit": "{limit}", "offset": "{offset}"}}),
    )
}

#[tokio::test]
async fn a_counted_page_without_a_signal_does_not_prove_the_end() {
    // Page 1 only said that more exists, and page 2 was computed from it.
    let server = MockServer::start().await;
    mount_pages(
        &server,
        "page",
        &[
            ("1", json!({"items": [1, 2], "has_more": true})),
            ("2", json!({"items": [3]})),
        ],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(&server.uri(), json!({"query": {"page": "{page}"}})),
    );
    let envelope = call(dir.path(), r#"{"page":1}"#, &["--pages", "5"]);
    assert_eq!(requested(&server).await, ["page=1", "page=2"]);
    assert_eq!(
        envelope["pagination"]["stop_reason"], "unresolved",
        "{envelope}"
    );
    assert!(has_warning(&envelope, "no paging signal"));
}

#[tokio::test]
async fn a_next_link_wins_over_offset_arithmetic() {
    let server = capped_server(|origin, offset, records| {
        let next = offset + 100;
        json!({
            "count": 250,
            "next": (next < 250).then(|| format!("{origin}/items?limit=100&offset={next}")),
            "results": records
        })
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    discover(dir.path(), &offset_seed(&server));
    let envelope = call(
        dir.path(),
        r#"{"limit":1000,"offset":0}"#,
        &["--pages", "10"],
    );
    assert_eq!(
        requested(&server).await,
        [
            "limit=1000&offset=0",
            "limit=100&offset=100",
            "limit=100&offset=200"
        ]
    );
    assert_eq!(envelope["pagination"]["pages_fetched"], 3);
    assert_eq!(envelope["pagination"]["stop_reason"], "no_more");
}

#[tokio::test]
async fn offset_arithmetic_advances_by_what_the_page_held() {
    // The page itself, or the limit it says it applied, shows the real step.
    for body in [
        (|_, offset, records| json!({"items": records, "has_more": offset + 100 < 250}))
            as fn(&str, u64, Vec<u64>) -> Value,
        |_, offset, records| json!({"data": {"rows": records}, "has_more": offset + 100 < 250}),
        |_, offset, records| {
            json!({
                "items": records, "errors": [], "offset": offset, "limit": 100,
                "has_more": offset + 100 < 250
            })
        },
    ] {
        let server = capped_server(body).await;
        let dir = tempfile::tempdir().unwrap();
        discover(dir.path(), &offset_seed(&server));
        let envelope = call(
            dir.path(),
            r#"{"limit":1000,"offset":0}"#,
            &["--pages", "10"],
        );
        assert_eq!(
            requested(&server).await,
            [
                "limit=1000&offset=0",
                "limit=1000&offset=100",
                "limit=1000&offset=200"
            ],
            "{envelope}"
        );
        assert_eq!(envelope["pagination"]["stop_reason"], "no_more");
    }
}

#[tokio::test]
async fn an_offset_chain_with_an_unknown_page_size_is_not_called_complete() {
    let server = capped_server(|_, offset, records| {
        json!({"items": records, "errors": [], "has_more": offset + 100 < 250})
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    discover(dir.path(), &offset_seed(&server));
    let envelope = call(
        dir.path(),
        r#"{"limit":1000,"offset":0}"#,
        &["--pages", "10"],
    );
    assert_eq!(
        envelope["pagination"]["stop_reason"], "unresolved",
        "{envelope}"
    );
    assert!(has_warning(&envelope, "may have been skipped"));
}

#[tokio::test]
async fn after_a_followed_link_the_first_arguments_no_longer_describe_the_page() {
    // Page 2 has more but no link. Counting up from `page: 1` would read page 2
    // again.
    let server = MockServer::start().await;
    mount_pages(
        &server,
        "page",
        &[
            ("1", json!({"items": [1], "next": "/items?page=2"})),
            ("2", json!({"items": [2], "has_more": true})),
        ],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(&server.uri(), json!({"query": {"page": "{page}"}})),
    );
    let envelope = call(dir.path(), r#"{"page":1}"#, &["--pages", "5"]);
    assert_eq!(requested(&server).await, ["page=1", "page=2"]);
    assert_eq!(envelope["pagination"]["stop_reason"], "unresolved");
}

#[tokio::test]
async fn refreshing_several_pages_reads_them_all_again() {
    let server = MockServer::start().await;
    // The first page never changes and can prove it; the second one changed.
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("page", "1"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("page", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .set_body_json(json!({"items": ["one"], "next": "/items?page=2"})),
        )
        .mount(&server)
        .await;
    for (times, body) in [
        (Some(1), json!({"items": ["old"], "next": null})),
        (None, json!({"items": ["new"], "next": null})),
    ] {
        let mock = Mock::given(method("GET"))
            .and(path("/items"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body));
        match times {
            Some(times) => mock.up_to_n_times(times).mount(&server).await,
            None => mock.mount(&server).await,
        }
    }
    let dir = tempfile::tempdir().unwrap();
    discover(
        dir.path(),
        &list_seed(&server.uri(), json!({"query": {"page": "{page}"}})),
    );
    let args = r#"{"page":1}"#;
    let first = call(dir.path(), args, &["--pages", "5"]);
    assert_eq!(first["pagination"]["stop_reason"], "no_more", "{first}");

    let refreshed = call(dir.path(), args, &["--pages", "5", "--refresh"]);
    assert_eq!(refreshed["pagination"]["pages_fetched"], 2, "{refreshed}");
    let second = refreshed["pagination"]["pages"][1]["cursor"]
        .as_str()
        .unwrap();
    let page = prog(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "expand",
        second,
        "--path",
        "/items",
    ]);
    assert!(stdout(&page).contains("new"), "{}", stdout(&page));

    // Refreshing one page may use the validator, and then says that the other
    // stored pages were not looked at.
    let one = call(dir.path(), args, &["--refresh"]);
    assert_eq!(one["source_validity"], "confirmed_unchanged", "{one}");
    assert_eq!(one["pagination"]["pages_fetched"], 2);
    assert!(has_warning(&one, "only the first page"), "{one}");
}

#[tokio::test]
async fn an_unchanged_source_keeps_the_caveats_of_the_stored_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .set_body_json(json!({"items": ["x".repeat(4000)]})),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut seed = list_seed(&server.uri(), json!({}));
    seed["max_response_bytes"] = json!(1000);
    discover(dir.path(), &seed);
    let first = call(dir.path(), "{}", &[]);
    assert!(has_warning(&first, "body was truncated"), "{first}");
    for more in [&["--refresh"][..], &[]] {
        let envelope = call(dir.path(), "{}", more);
        assert_eq!(envelope["cache"]["status"], "hit");
        assert!(
            has_warning(&envelope, "body was truncated"),
            "{more:?}: {envelope}"
        );
        assert_eq!(
            envelope["provenance"]["adapter"]["truncated"], true,
            "{more:?}: {envelope}"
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
