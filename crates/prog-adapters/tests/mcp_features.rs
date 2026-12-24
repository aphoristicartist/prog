//! MCP prompts, resource templates, open tool schemas, full text retention, and
//! what an error says when the server itself is the problem.

use prog_adapters::mcp::McpSource;
use prog_core::OperationProfile;
use serde_json::json;
use tempfile::TempDir;

fn server(mode: &str) -> (TempDir, McpSource) {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("server.py");
    std::fs::write(&script, include_str!("fixtures/mcp_features.py")).unwrap();
    let source = McpSource {
        id: "features".to_string(),
        command: "python3".to_string(),
        args: vec![script.to_string_lossy().into_owned(), mode.to_string()],
        timeout_ms: 5_000,
        ..McpSource::default()
    };
    (dir, source)
}

fn find<'a>(operations: &'a [OperationProfile], id: &str) -> &'a OperationProfile {
    operations
        .iter()
        .find(|operation| operation.id == id)
        .unwrap_or_else(|| panic!("no '{id}' in {operations:#?}"))
}

#[tokio::test]
async fn resources_that_share_a_name_stay_separately_callable() {
    let (_dir, source) = server("normal");
    let operations = source.discover().await.unwrap().profile.operations;
    for (id, uri) in [
        ("resource:notes://a/readme", "notes://a/readme"),
        ("resource:notes://b/readme", "notes://b/readme"),
        ("resource:todo", "notes://a/todo"),
    ] {
        assert_eq!(find(&operations, id).extra["invocation"]["mcp"]["uri"], uri);
    }
}

#[tokio::test]
async fn resource_templates_are_listed_and_expand_into_a_read() {
    let (_dir, source) = server("normal");
    let discovery = source.discover().await.unwrap();
    let operations = discovery.profile.operations;
    let note = find(&operations, "resource-template:note");
    assert_eq!(note.input_schema["required"], json!(["book", "page"]));
    assert!(note.input_schema["properties"].get("lang").is_some());
    assert!(note.effects.read_only && !note.effects.mutating);

    let result = source
        .read_resource_template_in_context(
            "notes://{book}/{+page}{?lang}",
            &json!({"book": "a b", "page": "x/y", "lang": "en"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        result.data["lines"][0],
        "contents of notes://a%20b/x/y?lang=en"
    );
    let missing = source
        .read_resource_template_in_context("notes://{book}", &json!({}), None)
        .await
        .unwrap_err();
    assert_eq!(missing.kind(), "bad_args");

    // Listed, and honest about not being callable.
    find(&operations, "resource-template:prefix");
    assert!(
        discovery
            .warnings
            .iter()
            .any(|warning| warning.contains("prefix") && warning.contains("not callable"))
    );
}

#[tokio::test]
async fn a_secret_template_argument_is_not_recorded_with_the_read() {
    let (_dir, source) = server("normal");
    let result = source
        .read_resource_template_in_context(
            "notes://{token}/{+page}",
            &json!({"token": "orchid lamp", "page": "x/mixed"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        result.provenance.operation,
        "resources/read:notes://[REDACTED]/x/mixed"
    );
    // The server repeats the URI beside each content.
    assert_eq!(result.data[0]["uri"], "notes://[REDACTED]/x/mixed");
}

#[tokio::test]
async fn a_resource_with_text_and_binary_contents_keeps_both() {
    let (_dir, source) = server("normal");
    let result = source.read_resource("notes://a/mixed").await.unwrap();
    assert_eq!(result.data[0]["text"], "contents of a mixed note");
    assert_eq!(result.data[1]["blob"], "AAEC");
    assert_eq!(result.data[1]["mimeType"], "image/png");
    assert!(!result.provenance.truncated);
}

#[tokio::test]
async fn a_server_without_resource_templates_is_still_discovered() {
    let (_dir, source) = server("no_templates");
    let discovery = source.discover().await.unwrap();
    find(&discovery.profile.operations, "resource:todo");
    find(&discovery.profile.operations, "prompt:review");
    assert!(
        discovery
            .warnings
            .iter()
            .any(|warning| warning.contains("templates were not listed"))
    );
}

#[tokio::test]
async fn prompts_are_rendered_by_the_server() {
    let (_dir, source) = server("normal");
    let result = source
        .get_prompt_in_context("review", &json!({"topic": "caching"}), None)
        .await
        .unwrap();
    assert_eq!(result.data["description"], "A review request");
    assert_eq!(
        result.data["messages"][0]["content"]["text"],
        "Review caching (neutral)"
    );
    assert_eq!(result.data.get("resultType"), None);
    let error = source
        .get_prompt_in_context("review", &json!({"topic": 5}), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "bad_args");
}

#[tokio::test]
async fn long_text_keeps_every_line() {
    let (_dir, source) = server("normal");
    let result = source.call_tool("long_text", &json!({})).await.unwrap();
    assert_eq!(result.data["lines"].as_array().unwrap().len(), 1_500);
    assert_eq!(result.data["lines"][777], "the needle");
    assert_eq!(result.data["head"].as_array().unwrap().len(), 10);
    assert!(!result.provenance.truncated);
}

#[tokio::test]
async fn a_server_that_dies_at_startup_is_explained_by_its_own_output() {
    let (_dir, source) = server("startup_crash");
    let error = source.discover().await.unwrap_err();
    assert_eq!(error.kind(), "mcp_transport");
    let message = error.to_string();
    assert!(message.contains("missing API_KEY setting"), "{message}");
    assert!(message.contains("exit status: 7"), "{message}");
    assert!(!message.contains("startup-secret"), "{message}");
}

#[tokio::test]
async fn a_server_that_dies_during_a_call_is_explained_by_its_own_output() {
    let (_dir, source) = server("normal");
    let error = source.call_tool("crash", &json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "mcp_transport");
    let message = error.to_string();
    assert!(message.contains("index out of range"), "{message}");
    assert!(message.contains("exit status: 9"), "{message}");
}

#[tokio::test]
async fn an_oversized_message_fails_and_names_the_limit() {
    let (_dir, mut source) = server("normal");
    source.max_message_bytes = 50_000;
    let error = source
        .call_tool("huge_message", &json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "mcp_transport");
    assert!(
        error.to_string().contains("max_message_bytes (50000)"),
        "{error}"
    );
}

#[tokio::test]
async fn a_source_needs_exactly_one_way_to_reach_its_server() {
    for source in [
        json!({"id": "neither"}),
        json!({"id": "both", "command": "true", "url": "http://127.0.0.1:9/mcp"}),
    ] {
        let source: McpSource = serde_json::from_value(source).unwrap();
        let error = source.discover().await.unwrap_err();
        assert_eq!(error.kind(), "bad_args");
    }
}
