//! Importing a description of an API or command, then calling what it
//! describes. Every request goes to a local server.

use std::{fs, path::Path, process::Output};

use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

mod support;

use support::{prog, stdout};

fn run(dir: &Path, args: &[&str]) -> Output {
    let mut argv = vec!["--dir", dir.to_str().unwrap(), "--format", "full"];
    argv.extend_from_slice(args);
    prog(&argv)
}

fn parsed(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", stdout(output)))
}

fn import(dir: &Path, format: &str, document: &str, more: &[&str]) -> Output {
    let path = dir.join("document");
    fs::write(&path, document).unwrap();
    let mut argv = vec![
        "discover",
        "src",
        "--import",
        format,
        "--seed",
        path.to_str().unwrap(),
    ];
    if !more.contains(&"--kind") {
        argv.extend(["--kind", "http"]);
    }
    argv.extend_from_slice(more);
    run(dir, &argv)
}

fn imported(dir: &Path, format: &str, document: &str, more: &[&str]) -> Value {
    let output = import(dir, format, document, more);
    assert!(output.status.success(), "{}", stdout(&output));
    parsed(&output)
}

fn call(dir: &Path, operation: &str, args: &Value, more: &[&str]) -> Output {
    let args = args.to_string();
    let mut argv = vec!["call", "src", operation, "--args", &args];
    argv.extend_from_slice(more);
    run(dir, &argv)
}

fn refusal(output: &Output) -> (String, String) {
    assert!(!output.status.success(), "{}", stdout(output));
    let error = parsed(output)["error"].clone();
    (
        error["kind"].as_str().unwrap().to_string(),
        error.to_string(),
    )
}

fn warned(report: &Value, needle: &str) -> bool {
    report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning.as_str().unwrap().contains(needle))
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&server)
        .await;
    server
}

/// Method and request target of the latest request, with its body.
async fn last_request(server: &MockServer) -> (String, String) {
    let request = server.received_requests().await.unwrap().pop().unwrap();
    let query = request
        .url
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    (
        format!("{} {}{query}", request.method, request.url.path()),
        String::from_utf8(request.body).unwrap(),
    )
}

/// Unquoted versions and status codes, and an anchor, as people write them.
const YAML: &str = r#"
openapi: 3.1
info: {title: Items, version: 1.0}
servers: [{url: "SERVER/v1"}]
x-common: &ids
  type: array
  items: {type: integer}
paths:
  /items/{group}:
    parameters:
      - $ref: '#/components/parameters/Group'
    get:
      operationId: list
      parameters:
        - {name: ids, in: query, explode: false, schema: *ids}
        - {name: tags, in: query, schema: {type: array, items: {type: string}}}
        - {name: page, in: query, schema: {type: integer}}
        - {name: sid, in: cookie, schema: {type: string}}
      responses:
        200:
          content:
            application/json:
              schema: {$ref: '#/components/schemas/Status'}
    head:
      operationId: check
      responses: {}
    post:
      operationId: create
      requestBody:
        required: true
        content:
          application/x-www-form-urlencoded:
            schema: {type: object}
      responses: {}
components:
  parameters:
    Group: {name: group, in: path, required: true, schema: {type: string}}
  schemas:
    Status: {type: object, properties: {ok: {type: boolean}}}
"#;

#[tokio::test]
async fn a_yaml_document_is_imported_and_its_requests_are_sent_as_declared() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let document = YAML.replace("SERVER", &server.uri());
    for format in ["openapi", "auto"] {
        let report = imported(dir.path(), format, &document, &[]);
        assert_eq!(report["import_format"], "openapi");
        assert_eq!(report["operations_found"], 3, "{report:#}");
    }

    let plain = call(dir.path(), "list", &json!({"group": "a b"}), &[]);
    assert!(plain.status.success(), "{}", stdout(&plain));
    assert_eq!(last_request(&server).await.0, "GET /v1/items/a%20b");

    let full = call(
        dir.path(),
        "list",
        &json!({"group": "g", "ids": [1, 2], "tags": ["x", "y"], "page": 3, "sid": "cookie-value"}),
        &[],
    );
    assert!(full.status.success(), "{}", stdout(&full));
    assert!(!stdout(&full).contains("cookie-value"), "{}", stdout(&full));
    assert_eq!(
        last_request(&server).await.0,
        "GET /v1/items/g?ids=1%2C2&page=3&tags=x&tags=y"
    );
    let cookie = server.received_requests().await.unwrap().pop().unwrap();
    assert_eq!(cookie.headers["cookie"], "sid=cookie-value");

    let form = call(
        dir.path(),
        "create",
        &json!({"group": "g", "body": {"name": "a&b", "tag": [1, 2]}}),
        &["--yes"],
    );
    assert!(form.status.success(), "{}", stdout(&form));
    assert_eq!(
        last_request(&server).await,
        (
            "POST /v1/items/g".to_string(),
            "name=a%26b&tag=1&tag=2".to_string()
        )
    );
}

/// The stored profile, the hints, and the call must agree about HEAD.
#[tokio::test]
async fn an_imported_head_operation_is_gated_everywhere() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    imported(
        dir.path(),
        "openapi",
        &YAML.replace("SERVER", &server.uri()),
        &[],
    );
    let hints = parsed(&run(dir.path(), &["hints", "src", "check"]));
    let effects = &hints["hints"]["operations"][0]["effects"];
    assert_eq!(effects["requires_confirmation"], true, "{hints:#}");
    assert_eq!(effects["evidence_grade"], "unproven");
    let args = json!({"group": "g"});
    let refused = call(dir.path(), "check", &args, &[]);
    assert_eq!(refusal(&refused).0, "requires_confirmation");
    assert!(server.received_requests().await.unwrap().is_empty());
    let confirmed = call(dir.path(), "check", &args, &["--yes"]);
    assert!(confirmed.status.success(), "{}", stdout(&confirmed));
}

#[tokio::test]
async fn base_url_supplies_the_server_a_document_does_not_name() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let document = "swagger: 2.0\ninfo: {title: Old}\nbasePath: /v2\npaths:\n  /pets:\n    get:\n      operationId: pets\n      parameters:\n        - {name: tags, in: query, type: array, items: {type: string}}\n      responses: {}\n";
    let report = imported(dir.path(), "auto", document, &[]);
    assert!(warned(&report, "--base-url"), "{report:#}");

    let base_url = format!("{}/v2/", server.uri());
    let report = imported(dir.path(), "auto", document, &["--base-url", &base_url]);
    assert!(!warned(&report, "--base-url"), "{report:#}");
    let output = call(dir.path(), "pets", &json!({"tags": ["a", "b"]}), &[]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert_eq!(last_request(&server).await.0, "GET /v2/pets?tags=a%2Cb");
}

const SCHEMA: &str = r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "Item", "type": "object", "properties": {"ok": {"type": "boolean"}}
}"#;

#[tokio::test]
async fn a_schema_alone_is_reported_as_not_callable() {
    let dir = tempfile::tempdir().unwrap();
    let report = imported(dir.path(), "json-schema", SCHEMA, &[]);
    assert!(warned(&report, "schema-only"), "{report:#}");
    assert!(warned(&report, "--base-url") && warned(&report, "--command-base"));

    let (kind, message) = refusal(&call(dir.path(), "src_get", &json!({}), &["--yes"]));
    assert_eq!(kind, "bad_args");
    assert!(message.contains("schema-only"), "{message}");

    let hints = parsed(&run(dir.path(), &["hints", "src"]));
    assert_eq!(
        hints["hints"]["suggested_next_calls"],
        json!([]),
        "{hints:#}"
    );
    assert_eq!(
        hints["hints"]["operations"][0]["next_actions"],
        json!([]),
        "{hints:#}"
    );

    // It does not get in the way of the operations that can be called.
    let server = server().await;
    let output = run(
        dir.path(),
        &[
            "source",
            "add-http",
            "src",
            "--operation",
            "status",
            "--url",
            &format!("{}/status", server.uri()),
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let output = call(dir.path(), "status", &json!({}), &[]);
    assert!(output.status.success(), "{}", stdout(&output));
}

#[tokio::test]
async fn a_schema_with_a_url_is_callable_with_the_arguments_of_that_url() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/items/{{id}}?view={{view}}", server.uri());
    let report = imported(dir.path(), "auto", SCHEMA, &["--base-url", &url]);
    assert!(!warned(&report, "schema-only"), "{report:#}");

    let args = json!({"id": "7", "view": "full"});
    // Nothing declares this read safe, so it is not assumed to be.
    let refused = call(dir.path(), "src_get", &args, &[]);
    assert_eq!(refusal(&refused).0, "requires_confirmation");
    let output = call(dir.path(), "src_get", &args, &["--yes"]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert_eq!(last_request(&server).await.0, "GET /items/7?view=full");
    let profile: Value =
        serde_json::from_slice(&fs::read(dir.path().join("profiles/src.json")).unwrap()).unwrap();
    let operation = &profile["operations"][0];
    assert_eq!(operation["input_schema"]["required"], json!(["id", "view"]));
    assert_eq!(operation["effects"]["evidence_grade"], "assumed");
    assert_eq!(
        operation["declared_output_schema"]["properties"]["ok"]["type"],
        "boolean"
    );
}

#[tokio::test]
async fn an_encoded_query_in_the_url_is_sent_once_encoded() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/a%20b/{{id}}?q=x%20y%26z&w=c+d&v={{v}}", server.uri());
    imported(dir.path(), "json-schema", SCHEMA, &["--base-url", &url]);
    let args = json!({"id": "7", "v": "1%2"});
    let output = call(dir.path(), "src_get", &args, &["--yes"]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert_eq!(
        last_request(&server).await.0,
        "GET /a%20b/7?q=x+y%26z&v=1%252&w=c+d"
    );

    // Escaped braces are text. Decoded, they would become an argument.
    for query in ["q=%7Bid%7D", "q=%FF", "a%20b=1&a+b=2"] {
        let url = format!("{}/items?{query}", server.uri());
        let output = import(dir.path(), "json-schema", SCHEMA, &["--base-url", &url]);
        let (kind, message) = refusal(&output);
        assert_eq!(kind, "bad_args", "{query}");
        assert!(message.contains("--base-url: query parameter"), "{message}");
    }
}

#[test]
fn a_schema_with_a_command_is_callable_with_the_arguments_of_that_command() {
    let dir = tempfile::tempdir().unwrap();
    let base = ["--kind", "cli", "--command-base", "echo {text} fixed"];
    let report = imported(dir.path(), "json-schema", SCHEMA, &base);
    assert_eq!(report["kind"], "cli");
    // One argv element: the shell never sees it.
    let args = json!({"text": "a; echo injected"});
    let refused = call(dir.path(), "src_get", &args, &[]);
    assert_eq!(refusal(&refused).0, "requires_confirmation");
    let output = call(dir.path(), "src_get", &args, &["--yes"]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert_eq!(
        parsed(&output)["data_preview"]["lines"][0],
        "a; echo injected fixed"
    );
}

#[test]
fn options_that_do_not_apply_are_refused_instead_of_ignored() {
    let url = ["--base-url", "http://127.0.0.1:9"];
    let command = ["--command-base", "tool"];
    let cli = ["--kind", "cli"];
    let openapi = YAML.replace("SERVER", "http://127.0.0.1:9");
    let help = "Commands:\n  list   x\n";
    for (format, document, options, expected) in [
        (
            "openapi",
            openapi.as_str(),
            command.to_vec(),
            "--command-base",
        ),
        (
            "cli-help",
            help,
            [&cli[..], &command, &url].concat(),
            "--base-url",
        ),
        ("json-schema", SCHEMA, command.to_vec(), "--kind cli"),
        (
            "json-schema",
            SCHEMA,
            [&cli[..], &url].concat(),
            "--command-base",
        ),
        ("json-schema", SCHEMA, cli.to_vec(), "--command-base"),
        (
            "openapi",
            openapi.as_str(),
            vec!["--base-url", "http://u:p@127.0.0.1"],
            "--base-url",
        ),
        (
            "openapi",
            openapi.as_str(),
            vec!["--base-url", "http://127.0.0.1/?a=1"],
            "--base-url",
        ),
        ("openapi", "no-such-file.yaml", vec![], "existing file"),
        ("openapi", "a: [", vec![], "YAML"),
        ("openapi", "{\"a\": ", vec![], "JSON"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let output = import(dir.path(), format, document, &options);
        let (kind, message) = refusal(&output);
        assert_eq!(kind, "bad_args", "{format} {options:?}");
        assert!(
            message.contains(expected),
            "{format} {options:?}: {message}"
        );
        assert!(!dir.path().join("profiles/src.json").exists());
    }
    let dir = tempfile::tempdir().unwrap();
    let output = run(
        dir.path(),
        &[
            "discover",
            "src",
            "--kind",
            "http",
            "--seed",
            "{}",
            "--base-url",
            "http://127.0.0.1:9",
        ],
    );
    assert!(refusal(&output).1.contains("--import"));
}

/// Aliases can multiply a tiny document into an enormous one.
#[test]
fn an_alias_bomb_is_refused_quickly() {
    let mut document = "a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n".to_string();
    for level in 1..12 {
        let previous = format!("*a{}", level - 1);
        let items = [previous.as_str(); 10].join(", ");
        document.push_str(&format!("a{level}: &a{level} [{items}]\n"));
    }
    let dir = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let output = import(dir.path(), "openapi", &document, &[]);
    assert_eq!(refusal(&output).0, "bad_args");
    assert!(started.elapsed().as_secs() < 20);
}

/// `y`, `no`, and `on` are ordinary words in the YAML version OpenAPI uses.
#[tokio::test]
async fn yaml_words_that_look_like_booleans_stay_text() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let document = format!(
        r#"
openapi: 3.0.3
info: {{title: Tiles, version: "1"}}
servers: [{{url: "{}"}}]
paths:
  /tile:
    get:
      operationId: tile
      parameters:
        - {{name: x, in: query, required: yes, schema: {{type: integer}}}}
        - {{name: y, in: query, required: yes, schema: {{type: integer}}}}
        - {{name: no, in: query, schema: {{type: string, enum: [no, yes, on, off]}}}}
      responses: {{}}
"#,
        server.uri()
    );
    let report = imported(dir.path(), "openapi", &document, &[]);
    assert_eq!(report["warnings"], json!([]), "{report}");
    let missing = call(dir.path(), "tile", &json!({"x": 1}), &[]);
    assert_eq!(refusal(&missing).0, "bad_args");
    assert!(server.received_requests().await.unwrap().is_empty());
    let args = json!({"x": 1, "y": 2, "no": "off"});
    let sent = call(dir.path(), "tile", &args, &[]);
    assert!(sent.status.success(), "{}", stdout(&sent));
    assert_eq!(last_request(&server).await.0, "GET /tile?no=off&x=1&y=2");
    let profile: Value =
        serde_json::from_slice(&fs::read(dir.path().join("profiles/src.json")).unwrap()).unwrap();
    assert_eq!(
        profile["operations"][0]["input_schema"]["properties"]["no"]["enum"],
        json!(["no", "yes", "on", "off"])
    );
}

/// An import stores the URL or command it is given, as `source add-*` does.
#[test]
fn import_options_with_a_literal_credential_are_refused() {
    let secret = format!("Fake{}Value", "Zx81Qw93Lm");
    let token = format!("ghp_{}", "a1B2".repeat(9));
    let openapi = YAML.replace("SERVER", "http://127.0.0.1:9");
    let by_name = format!("http://127.0.0.1:9/x?api_key={secret}");
    let by_form = format!("http://127.0.0.1:9/{token}/x");
    let command = format!("tool --token {secret}");
    for (format, document, options, place) in [
        (
            "json-schema",
            SCHEMA,
            vec!["--base-url", &by_name],
            "query parameter 'api_key'",
        ),
        (
            "json-schema",
            SCHEMA,
            vec!["--base-url", &by_form],
            "the URL path",
        ),
        (
            "openapi",
            openapi.as_str(),
            vec!["--base-url", &by_form],
            "the URL path",
        ),
        (
            "json-schema",
            SCHEMA,
            vec!["--kind", "cli", "--command-base", &command],
            "argument 3 of --command-base",
        ),
        (
            "cli-help",
            "Commands:\n  list   x\n",
            vec!["--kind", "cli", "--command-base", &command],
            "argument 3 of --command-base",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let output = import(dir.path(), format, document, &options);
        let (kind, message) = refusal(&output);
        assert_eq!(kind, "bad_args", "{format} {options:?}");
        assert!(message.contains(place), "{format}: {message}");
        assert!(message.contains("environment"), "{message}");
        let text = stdout(&output);
        assert!(!text.contains(&secret) && !text.contains(&token), "{text}");
        assert!(!dir.path().join("profiles/src.json").exists());
    }
    // A reference is not a credential.
    let dir = tempfile::tempdir().unwrap();
    let placeholder = ["--base-url", "http://127.0.0.1:9/x?api_key={api_key}"];
    imported(dir.path(), "json-schema", SCHEMA, &placeholder);
}
