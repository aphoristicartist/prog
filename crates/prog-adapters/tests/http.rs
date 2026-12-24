use std::{collections::BTreeMap, time::Duration};

use prog_adapters::http::{DEFAULT_MAX_RESPONSE_BYTES, HttpOperation, HttpSource, QueryStyle};
use prog_core::{
    AuthRef, Extra, RawPayload, RedactionPolicy, SOURCE_STATE_SCHEMA, SourceStateKind,
    SourceStateToken, Store, invocation_scope, new_cache_entry,
};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header, method, path, query_param},
};

#[test]
fn http_source_deserialization_uses_the_public_default_response_limit() {
    let source: HttpSource = serde_json::from_value(json!({
        "id": "default-limit",
        "base_url": "https://example.test"
    }))
    .unwrap();

    assert_eq!(source.max_response_bytes, DEFAULT_MAX_RESPONSE_BYTES);
}

#[tokio::test]
async fn redirects_are_same_origin_and_provenance_records_the_final_url() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/same"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", "/final?access_token=ordinary-redirect-secret"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/final"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    let same_origin = source(
        &server,
        HttpOperation {
            id: "same".to_string(),
            method: "GET".to_string(),
            path: "/same".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );
    let result = same_origin.execute("same", &json!({})).await.unwrap();
    assert_eq!(result.data["ok"], true);
    assert!(
        !result
            .provenance
            .final_url
            .contains("ordinary-redirect-secret")
    );
    assert!(
        result
            .provenance
            .final_url
            .contains("[REDACTED:observed_text_secret]")
    );

    let foreign = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"leaked": true})))
        .expect(0)
        .mount(&foreign)
        .await;
    Mock::given(method("GET"))
        .and(path("/cross"))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            format!(
                "{}/secret?access_token=ordinary-cross-origin-secret",
                foreign.uri()
            ),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let cross_origin = source(
        &server,
        HttpOperation {
            id: "cross".to_string(),
            method: "GET".to_string(),
            path: "/cross".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );
    let error = cross_origin.execute("cross", &json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "http_transport");
    assert!(!error.to_string().contains("ordinary-cross-origin-secret"));
    // The cause is named, so the user can tell it from a network problem.
    assert!(error.to_string().contains("origin"), "{error}");
    assert!(foreign.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_connection_names_its_cause_and_not_the_url() {
    let mut unreachable = source(
        &MockServer::start().await,
        HttpOperation {
            query: map([("ref", "{ref}")]),
            ..get("/items")
        },
    );
    unreachable.base_url = "http://127.0.0.1:9".to_string();
    let error = unreachable
        .execute("op", &json!({"ref": "ordinary-value"}))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "http_transport");
    let message = error.to_string();
    assert!(message.contains("refused"), "{message}");
    assert!(!message.contains("ordinary-value"), "{message}");
}

#[tokio::test]
async fn executes_json_request_with_encoded_path_query_and_body_template() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/a%20b/prog/issues"))
        .and(query_param("q", "state=open label:bug"))
        .and(body_json(json!({"title": "Fix it", "count": 2})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "abc")
                .set_body_json(json!({"items": [{"id": 1}], "has_more": true})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "create_issue".to_string(),
            method: "POST".to_string(),
            path: "/repos/{owner}/{repo}/issues".to_string(),
            query: map([("q", "state={state} label:{label}")]),
            headers: BTreeMap::new(),
            json_body: Some(json!({"title": "{title}", "count": "{count}"})),
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env(
            "create_issue",
            &json!({
                "owner": "a b",
                "repo": "prog",
                "state": "open",
                "label": "bug",
                "title": "Fix it",
                "count": 2
            }),
            &|_| None,
        )
        .await
        .unwrap();

    assert_eq!(result.data["items"][0]["id"], 1);
    assert_eq!(result.pagination, Some(json!({"has_more": true})));
    assert_eq!(result.provenance.status, 200);
    assert_eq!(result.provenance.selected_headers["etag"], "abc");
    assert!(
        result
            .provenance
            .final_url
            .contains("/repos/a%20b/prog/issues")
    );
    assert!(
        result
            .provenance
            .final_url
            .contains("q=state%3Dopen+label%3Abug")
    );
}

#[tokio::test]
async fn conditional_request_returns_304_as_revalidation_and_rejects_scope_mismatches() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/records/7"))
        .and(header("if-none-match", "W/\"record-7\""))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .mount(&server)
        .await;
    let source = source(
        &server,
        HttpOperation {
            id: "get".to_string(),
            method: "GET".to_string(),
            path: "/records/{id}".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: None,
            max_response_bytes: None,
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );
    let args = json!({"id": 7});
    let token = SourceStateToken {
        schema: SOURCE_STATE_SCHEMA.to_string(),
        kind: SourceStateKind::HttpEtag,
        value: "W/\"record-7\"".to_string(),
        source_id: source.id.clone(),
        operation: "get".to_string(),
        subject_scope: Some(invocation_scope(&args).unwrap()),
        captured_at: "2026-07-13T12:00:00Z".to_string(),
        validity: prog_core::SourceValidity::Unknown,
        expires_at: None,
        provider: Some("http".to_string()),
        extra: Extra::new(),
    };
    let result = source
        .execute_with_env_conditional("get", &args, &|_| None, Some(&token))
        .await
        .unwrap();
    assert!(result.not_modified);
    assert!(!result.received_error);
    assert_eq!(result.provenance.status, 304);

    let mut wrong_scope = token.clone();
    wrong_scope.subject_scope = Some(invocation_scope(&json!({"id": 8})).unwrap());
    let error = source
        .execute_with_env_conditional("get", &args, &|_| None, Some(&wrong_scope))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "bad_args");
    let mut wrong_operation = token;
    wrong_operation.operation = "other".to_string();
    let error = source
        .execute_with_env_conditional("get", &args, &|_| None, Some(&wrong_operation))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "bad_args");
}

#[tokio::test]
async fn declared_sensitive_arg_names_are_redacted_from_provenance_args() {
    // "service_key" is not a default secret keyword: before the fix it was
    // scrubbed from final_url (which consults sensitive_args) but leaked
    // verbatim into provenance.args, which is persisted to disk.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anything"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&server)
        .await;
    let source = source(
        &server,
        HttpOperation {
            id: "fetch".to_string(),
            method: "GET".to_string(),
            path: "/anything".to_string(),
            query: map([("service_key", "{service_key}")]),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: None,
            max_response_bytes: None,
            sensitive_args: vec!["service_key".to_string()],
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env("fetch", &json!({"service_key": "SK-LIVE-1234"}), &|_| None)
        .await
        .unwrap();

    assert_eq!(
        result.provenance.args["service_key"],
        json!("[REDACTED:declared_sensitive]")
    );
    let provenance = serde_json::to_string(&result.provenance).unwrap();
    assert!(!provenance.contains("SK-LIVE-1234"));
}

#[tokio::test]
async fn non_string_sensitive_args_are_redacted_from_final_url() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&server)
        .await;
    let source = source(
        &server,
        HttpOperation {
            id: "fetch".to_string(),
            method: "GET".to_string(),
            path: "/anything/{pin}".to_string(),
            query: map([("active", "{active}")]),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: None,
            max_response_bytes: None,
            sensitive_args: vec!["pin".to_string(), "active".to_string()],
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env("fetch", &json!({"pin": 12345, "active": true}), &|_| None)
        .await
        .unwrap();

    assert!(!result.provenance.final_url.contains("12345"));
    assert!(!result.provenance.final_url.contains("active=true"));
    assert!(result.provenance.final_url.contains("[REDACTED]"));
}

#[tokio::test]
async fn sensitive_args_never_reach_the_recorded_url_in_any_encoding() {
    let server = MockServer::start().await;
    // Matches only the unredirected requests: `/moved/...` adds a slash and
    // repeats the value, as many servers do.
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex("^/moved/[^/]+$"))
        .respond_with(|request: &wiremock::Request| {
            ResponseTemplate::new(301)
                .insert_header("location", format!("{}/", request.url.path()).as_str())
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&server)
        .await;
    let operation = |path: &str| HttpOperation {
        query: map([("ref", "{pin}"), ("kind", "{kind}")]),
        sensitive_args: vec!["pin".to_string()],
        ..get(path)
    };
    let leaked = |url: &str| url.contains("orchid") || url.contains("lamp");
    for pin in [
        // `+`, `%7E`, and `*` in the query; `%20` and `~` in the path.
        json!("orchid lamp*7~z"),
        json!(["orchidlamp77", "lamporchid88"]),
        json!("orchid/lamp%2B"),
    ] {
        let args = json!({"pin": pin, "kind": "open"});
        let run = async |path: &str| {
            source(&server, operation(path))
                .execute_with_env("op", &args, &|_| None)
                .await
                .unwrap()
                .provenance
        };
        let direct = run("/items/{pin}").await;
        assert!(
            !leaked(&serde_json::to_string(&direct).unwrap()),
            "{direct:?}"
        );
        assert_eq!(
            direct.final_url,
            format!("{}/items/[REDACTED]?kind=open&ref=[REDACTED]", server.uri())
        );
        // The server wrote this URL, so where the value went is unknown.
        let moved = run("/moved/{pin}").await;
        assert_eq!(moved.final_url, format!("{}/[REDACTED]", server.uri()));
    }

    let nested = HttpOperation {
        query: map([("filter", "{filter}")]),
        query_styles: BTreeMap::from([("filter".to_string(), QueryStyle::DeepObject)]),
        ..get("/items")
    };
    let result = source(&server, nested)
        .execute_with_env(
            "op",
            &json!({"filter": {"password": "orchidlamp77", "state": "open"}}),
            &|_| None,
        )
        .await
        .unwrap();
    assert!(
        !leaked(&result.provenance.final_url),
        "{:?}",
        result.provenance
    );
    assert!(result.provenance.final_url.contains("open"));

    // The whole object is secret, and a marker cannot take its place.
    let hidden = HttpOperation {
        query: map([("filter", "{filter}")]),
        query_styles: BTreeMap::from([("filter".to_string(), QueryStyle::DeepObject)]),
        sensitive_args: vec!["filter".to_string()],
        ..get("/items")
    };
    let result = source(&server, hidden)
        .execute_with_env("op", &json!({"filter": {"name": "orchidlamp77"}}), &|_| {
            None
        })
        .await
        .unwrap();
    assert!(!leaked(&serde_json::to_string(&result.provenance).unwrap()));

    let followed = source(&server, operation("/items/{pin}"))
        .execute_url(
            "op",
            &format!("{}/next?after=orchid%20lamp*7%7ez", server.uri()),
            &json!({"pin": "orchid lamp*7~z", "kind": "open"}),
        )
        .await
        .unwrap();
    assert_eq!(
        followed.provenance.final_url,
        format!("{}/[REDACTED]", server.uri())
    );
}

#[tokio::test]
async fn rejects_missing_and_unknown_args_with_names() {
    let server = MockServer::start().await;
    let source = source(
        &server,
        HttpOperation {
            id: "list".to_string(),
            method: "GET".to_string(),
            path: "/repos/{owner}/{repo}".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: None,
            max_response_bytes: None,
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let err = source
        .execute_with_env("list", &json!({"owner": "a", "extra": true}), &|_| None)
        .await
        .unwrap_err();

    assert_eq!(err.kind(), "bad_args");
    let message = err.to_string();
    assert!(message.contains("repo"));
    assert!(message.contains("extra"));
}

#[tokio::test]
async fn wraps_non_json_text_and_truncates_at_byte_cap() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/logs"))
        .respond_with(ResponseTemplate::new(200).set_body_string("line1\nline2\nline3\nline4"))
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "logs".to_string(),
            method: "GET".to_string(),
            path: "/logs".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(11),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env("logs", &json!({}), &|_| None)
        .await
        .unwrap();

    assert_eq!(result.data["format"], "text");
    assert_eq!(result.data["truncated"], true);
    assert_eq!(result.data["byte_count"], 11);
    assert!(
        result
            .warnings
            .iter()
            .any(|warning| warning.contains("max_response_bytes"))
    );
    assert!(result.provenance.truncated);
}

#[tokio::test]
async fn exact_size_text_response_is_not_marked_truncated() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/exact"))
        .respond_with(ResponseTemplate::new(200).set_body_string("1234567890"))
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "exact".to_string(),
            method: "GET".to_string(),
            path: "/exact".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(10),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env("exact", &json!({}), &|_| None)
        .await
        .unwrap();

    assert_eq!(result.data["format"], "text");
    assert_eq!(result.data["byte_count"], 10);
    assert_eq!(result.data["truncated"], false);
    assert!(!result.provenance.truncated);
    assert!(
        result
            .warnings
            .iter()
            .all(|warning| !warning.contains("max_response_bytes"))
    );
}

#[tokio::test]
async fn text_response_redacts_common_secret_formats() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/logs"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("Authorization: Bearer SECRET123\ntoken=abc api-key: def\nok"),
        )
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "logs".to_string(),
            method: "GET".to_string(),
            path: "/logs".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env("logs", &json!({}), &|_| None)
        .await
        .unwrap();

    let rendered = serde_json::to_string(&result.data).unwrap();
    for secret in ["Bearer SECRET123", "abc", "def"] {
        assert!(!rendered.contains(secret), "{secret} leaked in {rendered}");
    }
    assert!(rendered.contains("[REDACTED:observed_text_secret]"));
}

#[tokio::test]
async fn captures_non_success_status_as_navigable_error_evidence() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/missing"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": "not found",
            "body": "x".repeat(4096)
        })))
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "missing".to_string(),
            method: "GET".to_string(),
            path: "/missing".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env("missing", &json!({}), &|_| None)
        .await
        .unwrap();
    assert!(result.received_error);
    assert_eq!(result.provenance.status, 404);
    let rendered = serde_json::to_string(&result).unwrap();
    assert!(rendered.contains("not found"));
    assert!(rendered.len() < 16 * 1024);
}

#[tokio::test]
async fn request_timeout_is_structured() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(100)))
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "slow".to_string(),
            method: "GET".to_string(),
            path: "/slow".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(10),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let err = source
        .execute_with_env("slow", &json!({}), &|_| None)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), "http_timeout");
}

#[tokio::test]
async fn pagination_signals_are_hints_and_not_auto_followed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", "<https://example.test/items?page=2>; rel=\"next\"")
                .set_body_json(json!({"items": [1], "next_page": 2})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "items".to_string(),
            method: "GET".to_string(),
            path: "/items".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env("items", &json!({}), &|_| None)
        .await
        .unwrap();

    // Pagination signals surface as normalized hints, not auto-followed. The
    // numeric `next_page` body field is not a usable cursor token and is no
    // longer copied through raw; the Link header is surfaced as link_rel_next.
    let pagination = result.pagination.as_ref().unwrap();
    assert!(
        pagination.get("next_page").is_none(),
        "raw numeric next_page must not be copied through"
    );
    assert!(
        pagination["link_rel_next"]
            .as_str()
            .unwrap()
            .contains("rel=\"next\"")
    );
}

#[tokio::test]
async fn auth_header_is_injected_but_never_lands_in_provenance_or_store() {
    let server = MockServer::start().await;
    let secret = "SECRET_TOKEN_123";
    Mock::given(method("GET"))
        .and(path("/secure"))
        .and(header("authorization", format!("Bearer {secret}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("set-cookie", format!("session={secret}"))
                .insert_header("x-ratelimit-remaining", "42")
                .set_body_json(json!({"token": secret, "ok": true})),
        )
        .mount(&server)
        .await;

    let mut source = source(
        &server,
        HttpOperation {
            id: "secure".to_string(),
            method: "GET".to_string(),
            path: "/secure".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );
    source.auth = vec![AuthRef {
        name: "api".to_string(),
        env: "API_TOKEN".to_string(),
        header: Some("authorization".to_string()),
        format: Some("Bearer {value}".to_string()),
        extra: serde_json::Map::new(),
    }];

    let result = source
        .execute_with_env("secure", &json!({}), &|name| {
            (name == "API_TOKEN").then(|| secret.to_string())
        })
        .await
        .unwrap();

    let provenance = serde_json::to_string(&result.provenance).unwrap();
    assert!(!provenance.contains(secret));
    assert!(
        !result
            .provenance
            .selected_headers
            .contains_key("set-cookie")
    );
    assert_eq!(
        result.provenance.selected_headers["x-ratelimit-remaining"],
        "42"
    );

    let redacted = RawPayload::new(result.data)
        .redact(&RedactionPolicy::default())
        .payload;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let payload_hash = store.put_payload(&redacted).unwrap();
    let entry = new_cache_entry(
        "auth-call".to_string(),
        payload_hash,
        "http".to_string(),
        "secure".to_string(),
        serde_json::to_vec(redacted.as_value()).unwrap().len() as u64,
        60,
    );
    store.put_entry("auth-call", &entry).unwrap();

    let stored = std::fs::read_dir(dir.path())
        .unwrap()
        .flat_map(|entry| walk(entry.unwrap().path()))
        .flat_map(|path| std::fs::read(path).unwrap_or_default())
        .collect::<Vec<_>>();
    assert!(!String::from_utf8_lossy(&stored).contains(secret));
}

#[tokio::test]
async fn extract_pagination_hints_covers_all_conventions_via_adapter() {
    // One response advertises pagination three ways at once: a cursor token in
    // the body, an echoed page/per_page pair, and a Link rel="next" header. The
    // adapter (a one-line caller over core::extract_pagination_hints) must
    // surface the normalized next_cursor + cursor_param, the page_strategy, and
    // the link_rel_next raw header.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!("<{}/items?page=2>; rel=\"next\"", server.uri()),
                )
                .set_body_json(json!({
                    "items": [1],
                    "next_cursor": "CURSOR-2",
                    "page": 1,
                    "per_page": 25
                })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "items".to_string(),
            method: "GET".to_string(),
            path: "/items".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_with_env("items", &json!({}), &|_| None)
        .await
        .unwrap();

    let pagination = result.pagination.as_ref().unwrap();
    assert_eq!(pagination["next_cursor"], json!("CURSOR-2"));
    assert_eq!(pagination["cursor_param"], json!("next_cursor"));
    assert_eq!(pagination["page_strategy"], json!("page_number"));
    assert!(
        pagination["link_rel_next"]
            .as_str()
            .unwrap()
            .contains("rel=\"next\"")
    );
}

#[tokio::test]
async fn sends_package_user_agent_for_normal_and_url_continuation_requests() {
    let server = MockServer::start().await;
    let user_agent = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
    let next_url = format!("{}/items?page=2", server.uri());

    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("page", "2"))
        .and(header("user-agent", user_agent))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [2]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(header("user-agent", user_agent))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [1]})))
        .expect(1)
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "items".to_string(),
            method: "GET".to_string(),
            path: "/items".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let first = source.execute("items", &json!({})).await.unwrap();
    assert_eq!(first.data["items"], json!([1]));

    let second = source
        .execute_url("items", &next_url, &json!({}))
        .await
        .unwrap();
    assert_eq!(second.data["items"], json!([2]));
}

#[tokio::test]
async fn execute_url_follows_link_rel_next_same_host() {
    // Page 1 is fetched via the base operation; it advertises a Link rel="next"
    // pointing at a second page on the SAME mock server (same scheme+host+port).
    // execute_url must follow it, forcing GET, and return page 2's body.
    let server = MockServer::start().await;
    let next_url = format!("{}/items?page=2", server.uri());
    // wiremock checks the first matching mock, so register the more specific
    // page-2 matcher first; the bare /items page-1 matcher is the fallback.
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [2, 3]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", format!("<{next_url}>; rel=\"next\""))
                .set_body_json(json!({"items": [1]})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "items".to_string(),
            method: "GET".to_string(),
            path: "/items".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    // Base call returns page 1 + the Link header hint.
    let first = source
        .execute_with_env("items", &json!({}), &|_| None)
        .await
        .unwrap();
    assert!(
        first.pagination.unwrap()["link_rel_next"]
            .as_str()
            .unwrap()
            .contains("page=2")
    );

    // URL continuation follows the same-host Link target.
    let second = source
        .execute_url("items", &next_url, &json!({}))
        .await
        .unwrap();
    assert_eq!(second.data["items"], json!([2, 3]));
    assert_eq!(second.provenance.method, "GET");
}

#[tokio::test]
async fn execute_url_refuses_cross_host() {
    // SSRF guard: an attacker-controlled Link rel="next" pointing at a
    // different host must be refused before any connection is made.
    let server = MockServer::start().await;
    let source = source(
        &server,
        HttpOperation {
            id: "items".to_string(),
            method: "GET".to_string(),
            path: "/items".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let err = source
        .execute_url("items", "https://evil.example.com/leak", &json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), "bad_args");
    assert!(err.to_string().contains("cross-host"));
}

#[tokio::test]
async fn execute_url_same_origin_guard_blocks_bypass_classes() {
    // The SSRF same-origin guard must reject every common bypass class BEFORE any
    // connection is made. Base is http://<host>:<port>.
    let server = MockServer::start().await;
    let base = reqwest::Url::parse(&server.uri()).unwrap();
    let host = base.host_str().unwrap();
    let port = base.port().unwrap();
    let source = source(
        &server,
        HttpOperation {
            id: "items".to_string(),
            method: "GET".to_string(),
            path: "/items".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );
    // Each of these must be rejected as bad_args without contacting the server:
    let bypasses = [
        format!("http://{host}:{port}@evil.example.com/leak"), // userinfo -> real host is evil
        format!("https://{host}:{port}/leak"),                 // scheme change (base is http)
        format!("http://{host}/leak"), // default-port (80) vs the base's custom port
        "//evil.example.com/leak".to_string(), // protocol-relative (no base -> parse error)
        "/leak".to_string(),           // path-only (no base -> parse error)
    ];
    for url in &bypasses {
        let err = source
            .execute_url("items", url, &json!({}))
            .await
            .unwrap_err();
        assert_eq!(
            err.kind(),
            "bad_args",
            "SSRF bypass should be rejected: {url}"
        );
    }
}

#[tokio::test]
async fn execute_url_forces_get_even_for_non_get_base_operation() {
    // Defensive: the base operation may be POST, but URL continuation always
    // issues a GET. The mock only matches GET, so a POST would never hit it.
    let server = MockServer::start().await;
    let next_url = format!("{}/items?page=2", server.uri());
    Mock::given(method("GET"))
        .and(path("/items"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [9]})))
        .expect(1)
        .mount(&server)
        .await;
    // A POST matcher that should NEVER be hit.
    Mock::given(method("POST"))
        .and(path("/items"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"would_be": "post"})))
        .expect(0)
        .mount(&server)
        .await;

    let source = source(
        &server,
        HttpOperation {
            id: "create".to_string(),
            method: "POST".to_string(),
            path: "/items".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: Some(json!({})),
            timeout_ms: Some(2_000),
            max_response_bytes: Some(64 * 1024),
            sensitive_args: Vec::new(),
            ..HttpOperation::default()
        },
    );

    let result = source
        .execute_url("create", &next_url, &json!({}))
        .await
        .unwrap();
    assert_eq!(result.data["items"], json!([9]));
    assert_eq!(result.provenance.method, "GET");
}

fn source(server: &MockServer, operation: HttpOperation) -> HttpSource {
    HttpSource {
        id: "test-http".to_string(),
        base_url: server.uri(),
        timeout_ms: 30_000,
        max_response_bytes: 2 * 1024 * 1024,
        default_headers: BTreeMap::new(),
        response_header_allowlist: vec![
            "etag".to_string(),
            "x-ratelimit-remaining".to_string(),
            "content-type".to_string(),
            "set-cookie".to_string(),
        ],
        auth: Vec::new(),
        operations: vec![operation],
    }
}

fn map<const N: usize>(values: [(&str, &str); N]) -> BTreeMap<String, String> {
    values
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn walk(path: std::path::PathBuf) -> Vec<std::path::PathBuf> {
    if path.is_file() {
        return vec![path];
    }
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            files.extend(walk(entry.path()));
        }
    }
    files
}

fn get(path: &str) -> HttpOperation {
    HttpOperation {
        id: "op".to_string(),
        path: path.to_string(),
        ..HttpOperation::default()
    }
}

async fn received(server: &MockServer) -> wiremock::Request {
    server.received_requests().await.unwrap().pop().unwrap()
}

async fn accept_everything(server: &MockServer) {
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(server)
        .await;
}

#[tokio::test]
async fn a_request_without_query_parameters_has_no_question_mark() {
    let server = MockServer::start().await;
    accept_everything(&server).await;
    let source = source(&server, get("/items"));
    let result = source.execute("op", &json!({})).await.unwrap();
    assert!(!result.provenance.final_url.contains('?'));
    assert_eq!(received(&server).await.url.query(), None);
}

#[tokio::test]
async fn path_arguments_cannot_leave_their_segment() {
    let server = MockServer::start().await;
    accept_everything(&server).await;
    let source = source(&server, get("/users/{id}/posts"));
    for id in ["..", ".", ""] {
        let error = source.execute("op", &json!({"id": id})).await.unwrap_err();
        assert_eq!(error.kind(), "bad_args", "{id:?}");
        assert!(error.to_string().contains("'id'"), "{error}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());

    // Values that only look like traversal stay inside the segment, encoded.
    for (id, segment) in [
        ("../admin", "..%2Fadmin"),
        ("%2e%2e", "%252e%252e"),
        ("a.b", "a.b"),
        ("...", "..."),
    ] {
        source.execute("op", &json!({"id": id})).await.unwrap();
        assert_eq!(
            received(&server).await.url.path(),
            format!("/users/{segment}/posts")
        );
    }

    // A dot written in the template joins the argument in one segment.
    let source = self::source(&server, get("/files/.{name}"));
    assert!(
        source
            .execute("op", &json!({"name": "."}))
            .await
            .unwrap_err()
            .to_string()
            .contains("path segment")
    );
}

#[tokio::test]
async fn omitted_optional_arguments_are_left_out_of_every_part_of_the_request() {
    let server = MockServer::start().await;
    accept_everything(&server).await;
    let operation = HttpOperation {
        method: "POST".to_string(),
        query: map([("q", "{q}"), ("limit", "{limit}"), ("fixed", "yes")]),
        headers: map([("x-tenant", "{tenant}"), ("x-trace", "id-{trace}")]),
        cookies: map([("theme", "{theme}")]),
        json_body: Some(json!({"title": "{title}", "note": "{note}", "tags": ["{tag}", "always"]})),
        optional_args: ["limit", "tenant", "trace", "theme", "note", "tag"]
            .map(str::to_string)
            .to_vec(),
        ..get("/items")
    };
    let source = source(&server, operation);
    source
        .execute("op", &json!({"q": "a", "title": "t"}))
        .await
        .unwrap();
    let request = received(&server).await;
    assert_eq!(request.url.query(), Some("fixed=yes&q=a"));
    for absent in ["x-tenant", "x-trace", "cookie"] {
        assert!(!request.headers.contains_key(absent), "{absent}");
    }
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        json!({"title": "t", "tags": ["always"]})
    );

    // Required arguments are still required, and named.
    let error = source
        .execute("op", &json!({"q": "a"}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("missing parameters: title"), "{error}");
}

#[tokio::test]
async fn a_path_argument_is_required_even_when_declared_optional() {
    let server = MockServer::start().await;
    let source = source(
        &server,
        HttpOperation {
            optional_args: vec!["id".to_string()],
            ..get("/items/{id}")
        },
    );
    let error = source.execute("op", &json!({})).await.unwrap_err();
    assert!(error.to_string().contains("missing parameters: id"));
}

#[tokio::test]
async fn arrays_and_objects_follow_the_declared_query_style() {
    use prog_adapters::http::QueryStyle;
    let server = MockServer::start().await;
    accept_everything(&server).await;
    for (style, expected) in [
        (None, "ids=1&ids=b%26c"),
        (Some(QueryStyle::Comma), "ids=1%2Cb%26c"),
        (Some(QueryStyle::Space), "ids=1+b%26c"),
        (Some(QueryStyle::Pipe), "ids=1%7Cb%26c"),
        (Some(QueryStyle::Tab), "ids=1%09b%26c"),
    ] {
        let source = source(
            &server,
            HttpOperation {
                query: map([("ids", "{ids}")]),
                query_styles: style
                    .map(|style| ("ids".to_string(), style))
                    .into_iter()
                    .collect(),
                ..get("/items")
            },
        );
        source
            .execute("op", &json!({"ids": [1, "b&c"]}))
            .await
            .unwrap();
        assert_eq!(received(&server).await.url.query(), Some(expected));
        let nested = source
            .execute("op", &json!({"ids": [[1]]}))
            .await
            .unwrap_err();
        assert_eq!(nested.kind(), "bad_args");
    }

    let source = source(
        &server,
        HttpOperation {
            query: map([("filter", "{filter}")]),
            query_styles: BTreeMap::from([("filter".to_string(), QueryStyle::DeepObject)]),
            ..get("/items")
        },
    );
    source
        .execute("op", &json!({"filter": {"status": "open"}}))
        .await
        .unwrap();
    assert_eq!(
        received(&server).await.url.query(),
        Some("filter%5Bstatus%5D=open")
    );
}

#[tokio::test]
async fn cookies_share_one_header_and_cannot_inject_another_pair() {
    let server = MockServer::start().await;
    accept_everything(&server).await;
    let source = source(
        &server,
        HttpOperation {
            cookies: map([("a", "{a}"), ("b", "fixed")]),
            ..get("/items")
        },
    );
    source
        .execute("op", &json!({"a": "x; admin=1"}))
        .await
        .unwrap();
    let request = received(&server).await;
    assert_eq!(request.headers.get_all("cookie").iter().count(), 1);
    assert_eq!(request.headers["cookie"], "a=x%3B%20admin=1; b=fixed");
}

#[tokio::test]
async fn form_bodies_are_url_encoded() {
    let server = MockServer::start().await;
    accept_everything(&server).await;
    let source = source(
        &server,
        HttpOperation {
            method: "POST".to_string(),
            form_body: Some(json!("{body}")),
            ..get("/token")
        },
    );
    source
        .execute(
            "op",
            &json!({"body": {"grant": "a b", "n": 2, "scope": ["r", "w"]}}),
        )
        .await
        .unwrap();
    let request = received(&server).await;
    assert_eq!(
        request.headers["content-type"],
        "application/x-www-form-urlencoded"
    );
    assert_eq!(
        String::from_utf8(request.body).unwrap(),
        "grant=a+b&n=2&scope=r&scope=w"
    );
    let nested = source
        .execute("op", &json!({"body": {"a": {"b": 1}}}))
        .await
        .unwrap_err();
    assert_eq!(nested.kind(), "bad_args");
}

#[tokio::test]
async fn one_deadline_covers_headers_and_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0u8; 2048];
        let _ = socket.read(&mut buffer).await;
        // Each phase alone fits the limit; together they do not.
        tokio::time::sleep(Duration::from_millis(700)).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nab")
            .await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        let _ = socket.write_all(b"cd").await;
    });
    let source = HttpSource {
        base_url: format!("http://{address}"),
        timeout_ms: 1_000,
        ..self::source(&MockServer::start().await, get("/slow"))
    };
    let mut source = source;
    source.operations[0].timeout_ms = Some(1_000);
    let started = std::time::Instant::now();
    let error = source.execute("op", &json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "http_timeout");
    assert!(started.elapsed() < Duration::from_millis(1_350));
}

#[tokio::test]
async fn a_missing_credential_is_reported_and_one_header_carries_one_credential() {
    let server = MockServer::start().await;
    accept_everything(&server).await;
    let auth = |name: &str, env: &str, format: &str| AuthRef {
        name: name.to_string(),
        env: env.to_string(),
        header: Some("Authorization".to_string()),
        format: Some(format.to_string()),
        extra: Extra::new(),
    };
    let mut source = source(&server, get("/items"));
    source.auth = vec![
        auth("bearer", "ABSENT_TOKEN", "Bearer {value}"),
        auth("basic", "BASIC_VALUE", "Basic {value}"),
        auth("spare", "SPARE_VALUE", "Bearer {value}"),
    ];

    let none = source
        .execute_with_env("op", &json!({}), &|_| None)
        .await
        .unwrap();
    assert!(
        none.warnings.iter().any(|warning| {
            warning.contains("without the credential header") && warning.contains("ABSENT_TOKEN")
        }),
        "{:?}",
        none.warnings
    );
    assert!(
        !received(&server)
            .await
            .headers
            .contains_key("authorization")
    );

    let one = source
        .execute_with_env("op", &json!({}), &|name| match name {
            "BASIC_VALUE" => Some("first-credential".to_string()),
            "SPARE_VALUE" => Some("second-credential".to_string()),
            _ => None,
        })
        .await
        .unwrap();
    let request = received(&server).await;
    assert_eq!(request.headers.get_all("authorization").iter().count(), 1);
    assert_eq!(request.headers["authorization"], "Basic first-credential");
    assert!(
        one.warnings
            .iter()
            .any(|warning| warning.contains("'spare'"))
    );
    assert!(!format!("{:?}", one.warnings).contains("credential\""));

    // A value that cannot be a header is refused without echoing it.
    let error = source
        .execute_with_env("op", &json!({}), &|_| Some("bad\nvalue".to_string()))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("ABSENT_TOKEN") && !error.contains("bad"),
        "{error}"
    );
}

#[tokio::test]
async fn long_text_is_kept_whole_and_json_lines_become_records() {
    let server = MockServer::start().await;
    let text = (0..5_000)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    Mock::given(path("/text"))
        .respond_with(ResponseTemplate::new(200).set_body_string(text))
        .mount(&server)
        .await;
    Mock::given(path("/ndjson"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/x-ndjson")
                .set_body_string("{\"id\":1}\n{\"id\":2}\n{\"id\":3}\n"),
        )
        .mount(&server)
        .await;
    let result = source(&server, get("/text"))
        .execute("op", &json!({}))
        .await
        .unwrap();
    assert_eq!(result.data["lines"].as_array().unwrap().len(), 5_000);
    assert_eq!(result.data["lines"][4_321], "line 4321");
    assert_eq!(result.data["head"].as_array().unwrap().len(), 10);

    let records = source(&server, get("/ndjson"))
        .execute("op", &json!({}))
        .await
        .unwrap();
    assert_eq!(records.data, json!([{"id": 1}, {"id": 2}, {"id": 3}]));
}

#[tokio::test]
async fn relative_next_links_become_absolute_against_the_answered_url() {
    let server = MockServer::start().await;
    Mock::given(path("/v1/items"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("link", "<https://docs.example/>; rel=\"help\"")
                .append_header("link", "<items?page=2>; rel=\"next\"")
                .set_body_json(json!([1])),
        )
        .mount(&server)
        .await;
    let result = source(&server, get("/v1/items"))
        .execute("op", &json!({}))
        .await
        .unwrap();
    assert_eq!(
        result.pagination.unwrap()["link_rel_next"],
        format!("<{}/v1/items?page=2>; rel=\"next\"", server.uri())
    );
}
