use prog_core::{
    SourceKind,
    importers::{ImportContext, import_cli_help, import_json_schema, import_openapi},
};
use serde_json::{Value, json};

#[test]
fn openapi_import_builds_callable_profile_without_observed_shape() {
    let spec = json!({
        "openapi": "3.1.0",
        "info": {"title": "Issues", "version": "2026-07"},
        "servers": [{"url": "https://api.example.test/v1"}],
        "components": {
            "securitySchemes": {
                "bearerAuth": {"type": "http", "scheme": "bearer"},
                "queryKey": {"type": "apiKey", "in": "query", "name": "api_key"}
            }
        },
        "paths": {
            "/issues/{id}": {
                "parameters": [{
                    "name": "id",
                    "in": "path",
                    "required": true,
                    "schema": {"type": "string"}
                }],
                "get": {
                    "operationId": "getIssue",
                    "parameters": [{
                        "name": "include",
                        "in": "query",
                        "schema": {"type": "string"}
                    }],
                    "responses": {
                        "200": {
                            "content": {
                                "application/json": {
                                    "schema": {
                                        "type": "object",
                                        "properties": {"id": {"type": "string"}}
                                    }
                                }
                            }
                        }
                    }
                },
                "post": {
                    "operationId": "updateIssue",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"type": "object", "properties": {"title": {"type": "string"}}}
                            }
                        }
                    },
                    "responses": {"200": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Issue"}}}}}
                }
            }
        }
    });

    let (profile, report) =
        import_openapi("issues".to_string(), &spec, &ImportContext::default()).unwrap();
    assert_eq!(profile.kind, SourceKind::Http);
    assert_eq!(report.operations_imported, 2);
    assert_eq!(report.schemas_imported, 2);
    assert_eq!(
        profile.extra["adapter"]["http"]["base_url"],
        "https://api.example.test/v1"
    );
    assert_eq!(profile.auth.len(), 1);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("queryKey"))
    );

    let get = operation(&profile.operations, "getissue");
    assert!(get.output_shape.is_none());
    assert!(get.declared_output_schema.is_some());
    assert!(get.effects.read_only);
    // GET is graded Proven and stored confirmation-gated; trust policy relaxes
    // it to requires_confirmation=false at call time under trust.auto_upgrade.
    assert!(get.effects.requires_confirmation);
    assert_eq!(get.effects.extra["evidence_grade"].as_str(), Some("proven"));
    assert_eq!(get.extra["invocation"]["http"]["path"], "/issues/{id}");
    assert_eq!(
        get.extra["invocation"]["http"]["query"]["include"],
        "{include}"
    );
    assert_eq!(
        get.input_schema["required"],
        Value::Array(vec![Value::String("id".to_string())])
    );

    let post = operation(&profile.operations, "updateissue");
    assert!(!post.effects.read_only);
    assert!(post.effects.requires_confirmation);
    // Non-GET methods are Unproven and stay gated (current behavior preserved).
    assert_eq!(
        post.effects.extra["evidence_grade"].as_str(),
        Some("unproven")
    );
    assert_eq!(post.extra["invocation"]["http"]["json_body"], "{body}");
    assert_eq!(
        post.declared_output_schema.as_ref().unwrap()["x-prog-ref_status"],
        "preserved_not_dereferenced"
    );
}

#[test]
fn schema_import_is_depth_bounded_and_preserves_external_refs() {
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Deep",
        "type": "object",
        "properties": {
            "external": {"$ref": "https://example.test/schema.json"},
            "nested": {"type": "object", "properties": {"a": {"type": "object", "properties": {"b": {"type": "string"}}}}}
        }
    });
    let ctx = ImportContext {
        max_schema_depth: 2,
        ..ImportContext::default()
    };

    let (profile, report) = import_json_schema("deep".to_string(), &schema, &ctx).unwrap();
    let declared = profile.operations[0]
        .declared_output_schema
        .as_ref()
        .unwrap();
    assert_eq!(
        declared["properties"]["external"]["x-prog-ref_status"],
        "preserved_not_dereferenced"
    );
    assert!(
        serde_json::to_string(declared)
            .unwrap()
            .contains("x-prog-truncated_schema")
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("without dereferencing"))
    );
}

#[test]
fn cli_help_import_is_conservative_and_does_not_invent_read_only_ops() {
    let help = "\
Usage: taskctl <COMMAND>

Commands:
  list      list tasks
  delete    delete a task

Options:
  -h, --help
";
    let (profile, report) = import_cli_help(
        "taskctl".to_string(),
        help,
        "taskctl --profile prod",
        &ImportContext::default(),
    )
    .unwrap();
    assert_eq!(report.operations_imported, 2);
    assert_eq!(profile.kind, SourceKind::Cli);
    assert!(!profile.trust.allow_shell);
    for operation in &profile.operations {
        assert!(!operation.effects.read_only);
        assert!(operation.effects.mutating);
        assert!(operation.effects.requires_confirmation);
        assert!(!operation.effects.shell);
    }
    let list = operation(&profile.operations, "taskctl_list");
    assert_eq!(list.extra["invocation"]["cli"]["command"], "taskctl");
    assert_eq!(list.extra["invocation"]["cli"]["args"][0], "--profile");
    assert_eq!(list.extra["invocation"]["cli"]["args"][1], "prod");
    assert_eq!(list.extra["invocation"]["cli"]["args"][2], "list");
}

fn operation<'a>(
    operations: &'a [prog_core::OperationProfile],
    id: &str,
) -> &'a prog_core::OperationProfile {
    operations
        .iter()
        .find(|operation| operation.id == id)
        .expect("operation should be imported")
}

#[test]
fn json_schema_synthesized_op_is_assumed_and_gated() {
    // JSON Schema synthesized ops have no explicit effect descriptor: the
    // importer only infers read-only, so they are graded Assumed and HARD-fenced
    // — Assumed NEVER relaxes, so storing them gated keeps them callable only
    // with --yes even under trust.auto_upgrade=true.
    let schema = json!({"type": "object", "properties": {"id": {"type": "integer"}}});
    let (profile, _) =
        import_json_schema("items".to_string(), &schema, &ImportContext::default()).unwrap();
    let op = &profile.operations[0];
    assert!(op.effects.read_only);
    assert!(op.effects.requires_confirmation);
    assert_eq!(op.effects.extra["evidence_grade"].as_str(), Some("assumed"));
}

#[test]
fn cli_help_ops_are_unproven_and_gated() {
    let help = "\
Commands:
  list      list tasks
  delete    delete a task

Options:
  -h, --help
";
    let (profile, _) = import_cli_help(
        "taskctl".to_string(),
        help,
        "taskctl",
        &ImportContext::default(),
    )
    .unwrap();
    for op in &profile.operations {
        assert_eq!(
            op.effects.extra["evidence_grade"].as_str(),
            Some("unproven")
        );
        assert!(op.effects.requires_confirmation);
    }
}

#[test]
fn cli_subcommands_that_differ_only_in_punctuation_stay_separate() {
    let help = "Commands:\n  sync-all   one\n  sync:all   two\n  sync_all   three\n";
    let (profile, _) =
        import_cli_help("tool".to_string(), help, "tool", &ImportContext::default()).unwrap();
    let commands = profile
        .operations
        .iter()
        .map(|operation| {
            let args = &operation.extra["invocation"]["cli"]["args"];
            (operation.id.as_str(), args[0].as_str().unwrap())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        commands,
        [
            ("tool_sync_all", "sync-all"),
            ("tool_sync_all_2", "sync:all"),
            ("tool_sync_all_3", "sync_all"),
        ]
    );
}

#[test]
fn a_json_schema_follows_its_own_definitions() {
    let schema = json!({
        "$defs": {"Id": {"type": "integer"}},
        "type": "object",
        "properties": {"id": {"$ref": "#/$defs/Id"}}
    });
    let (profile, _) =
        import_json_schema("items".to_string(), &schema, &ImportContext::default()).unwrap();
    let declared = profile.operations[0]
        .declared_output_schema
        .as_ref()
        .unwrap();
    assert_eq!(declared["properties"]["id"]["type"], "integer");
}
