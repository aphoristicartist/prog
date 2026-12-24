//! Integration coverage for safe source onboarding.

use std::fs;

use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

mod support;

use support::*;

#[tokio::test]
async fn source_add_http_creates_working_profile_from_url() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{"id": 1, "state": "open", "body": "x".repeat(500)}]
        })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let dir_arg = dir.path().to_str().unwrap();
    let url = format!("{}/items", server.uri());

    let output = prog(&[
        "--dir",
        dir_arg,
        "source",
        "add-http",
        "api",
        "--operation",
        "list",
        "--url",
        &url,
        "--probe",
    ]);
    assert!(output.status.success(), "{}", stdout(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["source_id"], "api");
    assert_eq!(report["kind"], "http");
    assert_eq!(report["generated_seed"]["kind"], "http");
    assert_eq!(report["generated_seed"]["base_url"], server.uri());
    assert_eq!(report["generated_seed"]["operations"][0]["path"], "/items");
    assert_eq!(
        report["generated_seed"]["operations"][0]["effect"]["read_only"],
        true
    );
    assert_eq!(
        report["generated_seed"]["operations"][0]["effect"]["network"],
        true
    );
    assert_eq!(report["discovery"]["operations_found"], 1);
    assert_eq!(report["discovery"]["operations_probed"], 1);
    assert_eq!(report["discovery"]["shapes_learned"], 1);
    assert!(
        report["next_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step.as_str().unwrap()
                == format!("prog --dir {dir_arg} call api list --args '{{}}'"))
    );

    let profile = read_profile(dir.path(), "api");
    let effects = &profile["operations"][0]["effects"];
    assert_eq!(effects["read_only"], true);
    assert_eq!(effects["mutating"], false);
    assert_eq!(effects["network"], true);
    assert_eq!(effects["cacheable"], true);
    assert!(profile["operations"][0]["output_shape"].is_object());

    let call = prog(&["--dir", dir_arg, "call", "api", "list", "--args", "{}"]);
    assert!(call.status.success(), "{}", stdout(&call));
    let envelope: Value = serde_json::from_slice(&call.stdout).unwrap();
    assert_eq!(envelope["source_id"], "api");
    assert_eq!(envelope["operation"], "list");
    assert_eq!(
        envelope["observation"]["capture"]["budget"]["source"],
        "profile"
    );
    assert_eq!(
        envelope["observation"]["capture"]["budget"]["limits"][0]["scope"],
        "body"
    );
    assert_eq!(
        envelope["observation"]["capture"]["budget"]["limits"][0]["max_bytes"],
        2 * 1024 * 1024
    );
    assert_eq!(
        envelope["capture_budget"],
        envelope["observation"]["capture"]["budget"]
    );
    assert_eq!(envelope["storage_budget"]["source"], "default");
}

#[test]
fn source_add_cli_creates_working_profile_from_command_line() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("emit.py");
    fs::write(
        &script,
        "import json\nprint(json.dumps({'items':[{'id': 1, 'state': 'open', 'body': 'x' * 500}]}))\n",
    )
    .unwrap();
    let dir_arg = dir.path().to_str().unwrap();

    let output = prog(&[
        "--dir",
        dir_arg,
        "source",
        "add-cli",
        "local",
        "--operation",
        "list",
        "--read-only",
        "--",
        "python3",
        script.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stdout(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["source_id"], "local");
    assert_eq!(report["kind"], "cli");
    assert_eq!(
        report["generated_seed"]["operations"][0]["command"],
        "python3"
    );
    assert_eq!(
        report["generated_seed"]["operations"][0]["args"][0],
        script.to_str().unwrap()
    );
    assert_eq!(
        report["generated_seed"]["operations"][0]["effect"]["read_only"],
        true
    );
    assert_eq!(
        report["generated_seed"]["operations"][0]["effect"]["network"],
        false
    );
    assert!(
        report["next_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step.as_str().unwrap()
                == format!("prog --dir {dir_arg} call local list --args '{{}}'"))
    );
    assert_eq!(
        report["discovery"]["effects_assumed"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let profile = read_profile(dir.path(), "local");
    let effects = &profile["operations"][0]["effects"];
    assert_eq!(effects["read_only"], true);
    assert_eq!(effects["mutating"], false);
    assert_eq!(effects["network"], false);
    assert_eq!(effects["shell"], false);
    assert_eq!(effects["cacheable"], true);

    let call = prog(&["--dir", dir_arg, "call", "local", "list", "--args", "{}"]);
    assert!(call.status.success(), "{}", stdout(&call));
    let envelope: Value = serde_json::from_slice(&call.stdout).unwrap();
    assert_eq!(envelope["data_preview"]["items"][0]["state"], "open");
    assert_eq!(
        envelope["observation"]["capture"]["budget"]["source"],
        "profile"
    );
    assert_eq!(
        envelope["observation"]["capture"]["budget"]["limits"][0]["scope"],
        "stdout"
    );
    assert_eq!(
        envelope["observation"]["capture"]["budget"]["limits"][1]["scope"],
        "stderr"
    );
}

#[test]
fn source_add_preserves_fail_closed_defaults_and_reports_invalid_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let dir_arg = dir.path().to_str().unwrap();

    let invalid = prog(&[
        "--dir",
        dir_arg,
        "source",
        "add-http",
        "api",
        "--operation",
        "list",
        "--url",
        "ftp://example.test/items",
    ]);
    assert!(!invalid.status.success());
    let error: Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(error["error"]["kind"], "bad_args");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("scheme must be http or https")
    );

    let output = prog(&[
        "--dir",
        dir_arg,
        "source",
        "add-cli",
        "danger",
        "--operation",
        "show",
        "--",
        "python3",
        "-c",
        "import json; print(json.dumps({'ok': True}))",
    ]);
    assert!(output.status.success(), "{}", stdout(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("confirmation-gated"))
    );
    assert!(
        report["next_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step.as_str().unwrap()
                == format!("prog --dir {dir_arg} call danger show --args '{{}}' --yes"))
    );
    let profile = read_profile(dir.path(), "danger");
    let effects = &profile["operations"][0]["effects"];
    assert_eq!(effects["read_only"], false);
    assert_eq!(effects["mutating"], true);
    assert_eq!(effects["requires_confirmation"], true);
    assert_eq!(effects["sensitive"], true);
    assert_eq!(effects["cacheable"], false);

    let call = prog(&["--dir", dir_arg, "call", "danger", "show", "--args", "{}"]);
    assert!(!call.status.success());
    let error: Value = serde_json::from_slice(&call.stdout).unwrap();
    assert_eq!(error["error"]["kind"], "requires_confirmation");
}

#[test]
fn source_add_cli_detects_and_optionally_applies_structured_output() {
    let dir = tempfile::tempdir().unwrap();
    let suggested = prog(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "source",
        "add-cli",
        "pods",
        "--operation",
        "list",
        "--read-only",
        "--",
        "kubectl",
        "get",
        "pods",
    ]);
    assert!(suggested.status.success(), "{}", stdout(&suggested));
    let suggested_value: Value = serde_json::from_slice(&suggested.stdout).unwrap();
    assert_eq!(
        suggested_value["structured_output"][0]["status"],
        "suggested"
    );
    assert_eq!(
        suggested_value["structured_output"][0]["flag"],
        json!(["-o", "json"])
    );

    let applied = prog(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "source",
        "add-cli",
        "pods_json",
        "--operation",
        "list",
        "--read-only",
        "--prefer-json",
        "--",
        "kubectl",
        "get",
        "pods",
    ]);
    assert!(applied.status.success(), "{}", stdout(&applied));
    let applied_value: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(
        applied_value["generated_seed"]["operations"][0]["args"],
        json!(["get", "pods", "-o", "json"])
    );
    assert_eq!(applied_value["structured_output"][0]["status"], "detected");
}

#[test]
fn source_add_mcp_matches_discover_profile_and_preserves_argv() {
    let add_dir = tempfile::tempdir().unwrap();
    let discover_dir = tempfile::tempdir().unwrap();
    let fixture = repo_root().join("fixtures/mcp/fixture_mcp.py");
    let fixture_arg = fixture.to_str().unwrap();

    let added = prog(&[
        "--dir",
        add_dir.path().to_str().unwrap(),
        "source",
        "add-mcp",
        "docs",
        "--",
        "python3",
        fixture_arg,
    ]);
    assert!(added.status.success(), "{}", stdout(&added));
    let added_report: Value = serde_json::from_slice(&added.stdout).unwrap();
    assert_eq!(added_report["generated_seed"]["kind"], "mcp");
    assert_eq!(added_report["generated_seed"]["command"], "python3");
    assert_eq!(added_report["generated_seed"]["args"], json!([fixture_arg]));
    assert_eq!(added_report["operations"], json!(["search_docs"]));

    let seed_path = discover_dir.path().join("seed.json");
    fs::write(
        &seed_path,
        serde_json::to_vec_pretty(&added_report["generated_seed"]).unwrap(),
    )
    .unwrap();
    let discovered = prog(&[
        "--dir",
        discover_dir.path().to_str().unwrap(),
        "discover",
        "docs",
        "--kind",
        "mcp",
        "--seed",
        seed_path.to_str().unwrap(),
    ]);
    assert!(discovered.status.success(), "{}", stdout(&discovered));
    assert_eq!(
        read_profile(add_dir.path(), "docs"),
        read_profile(discover_dir.path(), "docs")
    );
}

/// True when any file below `dir` contains `needle`.
fn stored(dir: &std::path::Path, needle: &str) -> bool {
    fs::read_dir(dir).unwrap().flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            stored(&path, needle)
        } else {
            String::from_utf8_lossy(&fs::read(&path).unwrap()).contains(needle)
        }
    })
}

/// A profile is stored as plain text, so a literal credential must never get
/// into one. The error names the place, never the value.
#[test]
fn source_add_refuses_literal_credentials() {
    let secret = format!("Fake{}Value", "Zx81Qw93Lm");
    let slack = format!(
        "https://hooks.{}.com/services/T0FAKE00/B0FAKE00/{secret}{secret}",
        "slack"
    );
    let header = format!("X-Api-Key: {secret}");
    let bearer = format!("Authorization: Bearer {secret}{secret}");
    let user = format!("alice:{secret}");
    let database = format!("postgres://app:{secret}@db.example.test/app");
    let url_query = format!("https://api.example.test/items?page=1&api_key={secret}");
    let encoded_name = format!("https://api.example.test/items?api%5Fkey={secret}");
    let cli = |args: &[&str]| -> Vec<String> {
        ["add-cli", "s", "--operation", "op", "--read-only", "--"]
            .iter()
            .chain(args)
            .map(ToString::to_string)
            .collect()
    };
    let http = |url: &str| -> Vec<String> {
        ["add-http", "s", "--operation", "op", "--url", url]
            .map(str::to_string)
            .to_vec()
    };
    let cases = [
        (cli(&["tool", "--token", &secret]), "argument 3 after --"),
        (
            cli(&["tool", &format!("--password={secret}")]),
            "argument 2 after --",
        ),
        (
            cli(&["curl", "-H", &header, "https://x.test"]),
            "argument 3 after --",
        ),
        (
            cli(&["curl", "-H", &bearer, "https://x.test"]),
            "argument 3 after --",
        ),
        (
            cli(&["curl", "-u", &user, "https://x.test"]),
            "argument 3 after --",
        ),
        (cli(&["psql", &database]), "argument 2 after --"),
        (
            [
                "add-mcp",
                "s",
                "--",
                "python3",
                "server.py",
                "--api-key",
                &secret,
            ]
            .map(str::to_string)
            .to_vec(),
            "argument 4 after --",
        ),
        (http(&url_query), "query parameter 'api_key'"),
        (http(&encoded_name), "query parameter 'api_key'"),
        (http(&slack), "the URL path"),
    ];
    for (args, place) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut argv = vec!["--dir", dir.path().to_str().unwrap(), "source"];
        argv.extend(args.iter().map(String::as_str));
        let output = prog(&argv);
        let text = stdout(&output);
        assert!(!output.status.success(), "{text}");
        assert!(!text.contains(&secret), "{text}");
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(error["error"]["kind"], "bad_args", "{text}");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains(place), "{message}");
        assert!(message.contains("environment"), "{message}");
        assert!(!stored(dir.path(), &secret), "{args:?}");
        assert!(!dir.path().join("profiles/s.json").exists());
    }
}

/// References and ordinary arguments are not credentials.
#[test]
fn source_add_accepts_references_and_ordinary_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let sha = "3f786850e387550fdab836ed7e6dc881de23001b";
    for (n, args) in [
        &["tool", "--token", "$API_TOKEN"][..],
        &["tool", "--token=${API_TOKEN}"],
        &["tool", "--token", "{token}"],
        &[
            "curl",
            "-H",
            "Authorization: Bearer {token}",
            "https://x.test",
        ],
        &["git", "show", sha],
        &["cargo", "test", "auth::session::tests"],
        &["tool", "--token-file", "/etc/tool/credentials"],
        &["kubectl", "get", "secrets", "-n", "prod"],
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("s{n}");
        let output = prog(
            &[
                &[
                    "--dir",
                    dir.path().to_str().unwrap(),
                    "source",
                    "add-cli",
                    &id,
                ],
                &["--operation", "op", "--"][..],
                args,
            ]
            .concat(),
        );
        assert!(output.status.success(), "{args:?}: {}", stdout(&output));
        let profile = read_profile(dir.path(), &id);
        assert!(!profile.to_string().contains("[REDACTED"), "{args:?}");
    }
    let output = prog(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "source",
        "add-http",
        "templated",
        "--operation",
        "op",
        "--url",
        "https://api.example.test/items/{id}?api_key={key}&page=2&sort=author",
    ]);
    assert!(output.status.success(), "{}", stdout(&output));

    // A reference next to a literal does not excuse the literal.
    let literal = format!("Authorization: Bearer {{token}}{}", "Zx81Qw93LmZx81Qw93Lm");
    let output = prog(&[
        "--dir",
        dir.path().to_str().unwrap(),
        "source",
        "add-cli",
        "mixed",
        "--operation",
        "op",
        "--",
        "curl",
        "-H",
        &literal,
    ]);
    assert!(!output.status.success(), "{}", stdout(&output));
}

/// The URL is already encoded, so its query is decoded before it is stored and
/// encoded once when it is sent.
#[tokio::test]
async fn source_add_http_sends_encoded_query_values_once() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let dir_arg = dir.path().to_str().unwrap();
    let url = format!(
        "{}/items?q=a%20b&t=c+d&plus=1%2B1&name=%C3%A9&odd=100%&fil%74er=x%26y%3Dz",
        server.uri()
    );
    let added = prog(&[
        "--dir",
        dir_arg,
        "source",
        "add-http",
        "api",
        "--operation",
        "list",
        "--url",
        &url,
    ]);
    assert!(added.status.success(), "{}", stdout(&added));
    let called = prog(&["--dir", dir_arg, "call", "api", "list", "--args", "{}"]);
    assert!(called.status.success(), "{}", stdout(&called));
    let requests = server.received_requests().await.unwrap();
    let mut pairs: Vec<(String, String)> = requests[0].url.query_pairs().into_owned().collect();
    pairs.sort();
    let expected = [
        ("filter", "x&y=z"),
        ("name", "é"),
        ("odd", "100%"),
        ("plus", "1+1"),
        ("q", "a b"),
        ("t", "c d"),
    ];
    assert_eq!(
        pairs,
        expected.map(|(name, value)| (name.to_string(), value.to_string()))
    );

    // A decoded brace would turn data into a template placeholder.
    for (query, hint) in [
        ("filter=%7B%22a%22:1%7D", "filter={filter}"),
        ("name=%FF", "UTF-8"),
    ] {
        let url = format!("{}/items?{query}", server.uri());
        let output = prog(&[
            "--dir",
            dir_arg,
            "source",
            "add-http",
            "other",
            "--operation",
            "list",
            "--url",
            &url,
        ]);
        assert!(!output.status.success());
        assert!(stdout(&output).contains(hint), "{}", stdout(&output));
    }
}
