//! What an OpenAPI 3.x or Swagger 2.0 document turns into: which arguments an
//! operation takes, where each one is sent, and what is refused out loud.

use prog_core::{
    OperationProfile, SourceProfile,
    importers::{ImportContext, ImportReport, import_openapi},
};
use serde_json::{Value, json};

fn import(document: Value) -> (SourceProfile, ImportReport) {
    import_openapi("api".to_string(), &document, &ImportContext::default()).unwrap()
}

/// An OpenAPI 3 document with one server.
fn openapi(paths: Value, components: Value) -> Value {
    json!({
        "openapi": "3.0.3",
        "info": {"title": "API", "version": "1"},
        "servers": [{"url": "https://api.example.test"}],
        "paths": paths,
        "components": components
    })
}

fn swagger(paths: Value, more: Value) -> Value {
    let mut document = json!({
        "swagger": "2.0",
        "info": {"title": "API", "version": "1"},
        "host": "api.example.test",
        "basePath": "/v1",
        "schemes": ["http", "https"],
        "paths": paths
    });
    let fields = document.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    document
}

fn operation<'a>(profile: &'a SourceProfile, id: &str) -> &'a OperationProfile {
    profile
        .operations
        .iter()
        .find(|operation| operation.id == id)
        .unwrap_or_else(|| panic!("no '{id}' in {:#?}", profile.operations))
}

fn http(operation: &OperationProfile) -> &Value {
    &operation.extra["invocation"]["http"]
}

fn mentions(messages: &[String], parts: &[&str]) -> bool {
    messages
        .iter()
        .any(|message| parts.iter().all(|part| message.contains(part)))
}

#[test]
fn references_to_parameters_bodies_responses_and_schemas_are_followed() {
    let (profile, report) = import(openapi(
        json!({
            "/items/{id}": {
                "parameters": [{"$ref": "#/components/parameters/Id"}],
                "post": {
                    "operationId": "update",
                    "parameters": [{"$ref": "#/components/parameters/Trace"}],
                    "requestBody": {"$ref": "#/components/requestBodies/Item"},
                    "responses": {"200": {"$ref": "#/components/responses/Item"}}
                }
            },
            "/shared": {"$ref": "#/components/x-paths/shared~1path"}
        }),
        json!({
            "parameters": {
                "Id": {"name": "id", "in": "path", "required": true,
                       "schema": {"$ref": "#/components/schemas/Id"}},
                "Trace": {"$ref": "#/components/parameters/TraceTarget"},
                "TraceTarget": {"name": "X-Trace", "in": "header", "schema": {"type": "string"}}
            },
            "requestBodies": {"Item": {
                "required": true,
                "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Item"}}}
            }},
            "responses": {"Item": {
                "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Item"}}}
            }},
            "schemas": {
                "Id": {"type": "integer"},
                "Item": {"type": "object", "properties": {"name": {"type": "string"}}}
            },
            "x-paths": {"shared/path": {"get": {"operationId": "shared", "responses": {}}}}
        }),
    ));
    assert_eq!(report.errors, Vec::<String>::new());
    let update = operation(&profile, "update");
    assert_eq!(update.input_schema["properties"]["id"]["type"], "integer");
    assert_eq!(
        update.input_schema["properties"]["body"]["properties"]["name"]["type"],
        "string"
    );
    assert_eq!(update.input_schema["required"], json!(["body", "id"]));
    assert_eq!(http(update)["headers"]["X-Trace"], "{X-Trace}");
    assert_eq!(
        update.declared_output_schema.as_ref().unwrap()["properties"]["name"]["type"],
        "string"
    );
    operation(&profile, "shared");
}

#[test]
fn recursive_schemas_end_and_circular_references_are_refused() {
    let (profile, report) = import(openapi(
        json!({
            "/tree": {"get": {
                "operationId": "tree",
                "responses": {"200": {"content": {"application/json": {
                    "schema": {"$ref": "#/components/schemas/Node"}
                }}}}
            }},
            "/loop": {"get": {
                "operationId": "loop",
                "parameters": [{"$ref": "#/components/parameters/A"}],
                "responses": {}
            }}
        }),
        json!({
            "schemas": {"Node": {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/components/schemas/Node"}}
            }}},
            "parameters": {
                "A": {"$ref": "#/components/parameters/B"},
                "B": {"$ref": "#/components/parameters/A"}
            }
        }),
    ));
    let schema = operation(&profile, "tree")
        .declared_output_schema
        .as_ref()
        .unwrap();
    assert_eq!(
        schema["properties"]["children"]["items"],
        json!({"$ref": "#/components/schemas/Node", "x-prog-ref_status": "recursive"})
    );
    assert!(
        profile
            .operations
            .iter()
            .all(|operation| operation.id != "loop")
    );
    assert!(
        mentions(&report.errors, &["/loop", "refers to itself"]),
        "{:?}",
        report.errors
    );
}

/// Leaving the parameter out would send a request the document does not allow.
#[test]
fn an_operation_with_an_unreadable_parameter_reference_is_refused_by_name() {
    for reference in ["./shared.yaml#/PageSize", "#/components/parameters/Missing"] {
        let (profile, report) = import(openapi(
            json!({
                "/a": {"get": {"operationId": "a", "parameters": [{"$ref": reference}], "responses": {}}},
                "/b": {"get": {"operationId": "b", "responses": {}}}
            }),
            json!({}),
        ));
        assert_eq!(profile.operations.len(), 1, "{reference}");
        operation(&profile, "b");
        assert!(
            mentions(&report.errors, &["/a", reference]),
            "{:?}",
            report.errors
        );
    }
}

#[test]
fn only_required_arguments_are_required_and_an_operation_overrides_its_path() {
    let (profile, _) = import(openapi(
        json!({"/items": {
            "parameters": [
                {"name": "page", "in": "query", "required": true, "schema": {"type": "string"}}
            ],
            "get": {
                "operationId": "list",
                "parameters": [
                    {"name": "page", "in": "query", "schema": {"type": "integer"}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer"}}
                ],
                "responses": {}
            }
        }}),
        json!({}),
    ));
    let list = operation(&profile, "list");
    assert_eq!(list.input_schema["required"], json!([]));
    assert_eq!(list.input_schema["properties"]["page"]["type"], "integer");
    assert_eq!(
        http(list)["query"],
        json!({"page": "{page}", "limit": "{limit}"})
    );
}

#[test]
fn parameters_that_share_a_name_are_separate_arguments() {
    let (profile, _) = import(openapi(
        json!({"/items/{id}": {"put": {
            "operationId": "put",
            "parameters": [
                {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}},
                {"name": "id", "in": "query", "schema": {"type": "integer"}},
                {"name": "body", "in": "query", "schema": {"type": "string"}},
                {"name": "sort by", "in": "query", "schema": {"type": "string"}}
            ],
            "requestBody": {"content": {"application/json": {"schema": {"type": "object"}}}},
            "responses": {}
        }}}),
        json!({}),
    ));
    let put = operation(&profile, "put");
    assert_eq!(http(put)["path"], "/items/{id}");
    assert_eq!(
        http(put)["query"],
        json!({"body": "{body}", "id": "{query_id}", "sort by": "{sort_by}"})
    );
    assert_eq!(http(put)["json_body"], "{request_body}");
    for argument in ["id", "query_id", "body", "sort_by", "request_body"] {
        assert!(
            put.input_schema["properties"].get(argument).is_some(),
            "{argument}: {:#}",
            put.input_schema
        );
    }
}

#[test]
fn cookies_are_sent_as_sensitive_arguments() {
    let (profile, _) = import(openapi(
        json!({"/me": {"get": {
            "operationId": "me",
            "parameters": [{"name": "sid", "in": "cookie", "required": true, "schema": {"type": "string"}}],
            "responses": {}
        }}}),
        json!({}),
    ));
    let me = operation(&profile, "me");
    assert_eq!(http(me)["cookies"], json!({"sid": "{sid}"}));
    assert_eq!(http(me)["sensitive_args"], json!(["sid"]));
    assert_eq!(me.input_schema["required"], json!(["sid"]));
}

/// The specification says these header parameters are ignored: the media type
/// and the credential are described elsewhere in the document.
#[test]
fn reserved_header_parameters_are_not_arguments() {
    let (profile, report) = import(openapi(
        json!({"/me": {"get": {
            "operationId": "me",
            "parameters": [
                {"name": "Authorization", "in": "header", "required": true, "schema": {"type": "string"}},
                {"name": "accept", "in": "header", "schema": {"type": "string"}}
            ],
            "responses": {}
        }}}),
        json!({}),
    ));
    let me = operation(&profile, "me");
    assert_eq!(http(me)["headers"], json!({}));
    assert_eq!(me.input_schema["properties"], json!({}));
    assert!(mentions(
        &report.warnings,
        &["Authorization", "environment"]
    ));
}

#[test]
fn array_query_parameters_keep_their_declared_encoding() {
    let ids = json!({"type": "array", "items": {"type": "integer"}});
    let (profile, report) = import(openapi(
        json!({"/items": {"get": {
            "operationId": "list",
            "parameters": [
                {"name": "repeat", "in": "query", "schema": ids},
                {"name": "comma", "in": "query", "explode": false, "schema": ids},
                {"name": "space", "in": "query", "style": "spaceDelimited", "explode": false, "schema": ids},
                {"name": "pipe", "in": "query", "style": "pipeDelimited", "explode": false, "schema": ids},
                {"name": "filter", "in": "query", "style": "deepObject", "explode": true,
                 "schema": {"type": "object"}},
                {"name": "plain", "in": "query", "explode": false, "schema": {"type": "string"}},
                {"name": "spread", "in": "query", "schema": {"type": "object"}}
            ],
            "responses": {}
        }}}),
        json!({}),
    ));
    let list = operation(&profile, "list");
    assert_eq!(
        http(list)["query_styles"],
        json!({"comma": "comma", "space": "space", "pipe": "pipe", "filter": "deep_object"})
    );
    // `form` objects become one parameter per property, which no single
    // argument can express.
    assert!(list.input_schema["properties"].get("spread").is_none());
    assert!(mentions(&report.warnings, &["spread", "object"]));
}

#[test]
fn bodies_are_sent_in_a_format_the_operation_accepts() {
    let schema = json!({"schema": {"type": "object"}});
    let body = |content: Value, required: bool| {
        json!({"post": {
            "requestBody": {"required": required, "content": content},
            "responses": {}
        }})
    };
    let (profile, report) = import(openapi(
        json!({
            "/form": body(json!({"application/x-www-form-urlencoded": schema}), true),
            "/both": body(json!({"application/x-www-form-urlencoded": schema, "application/json": schema}), true),
            "/patch": body(json!({"application/merge-patch+json": schema}), true),
            "/untyped": body(json!({"application/json": {}}), true),
            "/upload": body(json!({"multipart/form-data": schema}), true),
            "/note": body(json!({"text/plain": schema}), false)
        }),
        json!({}),
    ));
    let form = http(operation(&profile, "post_form"));
    assert_eq!(form["form_body"], "{body}");
    assert_eq!(form["json_body"], Value::Null);
    let both = http(operation(&profile, "post_both"));
    assert_eq!(both["json_body"], "{body}");
    assert_eq!(both.get("form_body"), None);
    let patch = http(operation(&profile, "post_patch"));
    assert_eq!(patch["json_body"], "{body}");
    assert_eq!(
        patch["headers"]["Content-Type"],
        "application/merge-patch+json"
    );
    let untyped = operation(&profile, "post_untyped");
    assert_eq!(untyped.input_schema["required"], json!(["body"]));

    // A required body that cannot be sent makes the operation unusable; an
    // optional one only limits it.
    assert!(
        profile
            .operations
            .iter()
            .all(|operation| operation.id != "post_upload")
    );
    assert!(mentions(
        &report.errors,
        &["/upload", "multipart/form-data"]
    ));
    operation(&profile, "post_note");
    assert!(mentions(&report.warnings, &["/note", "text/plain"]));
}

#[test]
fn a_success_response_describes_the_output_and_an_error_response_does_not() {
    let content = |kind: &str| json!({"content": {"application/json": {"schema": {"type": kind}}}});
    let (profile, _) = import(openapi(
        json!({
            "/a": {"get": {"responses": {"default": content("string"), "206": content("array")}}},
            "/b": {"delete": {"responses": {"default": content("string"), "204": {}}}},
            "/c": {"get": {"responses": {"default": content("object")}}},
            "/d": {"get": {"responses": {"2XX": content("number")}}}
        }),
        json!({}),
    ));
    let declared = |id: &str| {
        operation(&profile, id)
            .declared_output_schema
            .as_ref()
            .map(|schema| schema["type"].as_str().unwrap().to_string())
    };
    assert_eq!(declared("get_a").as_deref(), Some("array"));
    assert_eq!(declared("delete_b"), None);
    assert_eq!(declared("get_c").as_deref(), Some("object"));
    assert_eq!(declared("get_d").as_deref(), Some("number"));
}

/// The call policy treats only GET as a read, so an import must not promise
/// more than a call will honor.
#[test]
fn only_get_is_imported_as_a_proven_read() {
    let methods = ["get", "head", "options", "post", "trace"];
    let item = methods
        .iter()
        .map(|method| (method.to_string(), json!({"responses": {}})))
        .collect::<serde_json::Map<_, _>>();
    let (profile, _) = import(openapi(json!({"/x": item}), json!({})));
    for method in methods {
        let effects = &operation(&profile, &format!("{method}_x")).effects;
        let is_get = method == "get";
        assert_eq!(effects.read_only, is_get, "{method}");
        assert_eq!(effects.mutating, !is_get, "{method}");
        assert_eq!(
            effects.extra["evidence_grade"],
            if is_get { "proven" } else { "unproven" },
            "{method}"
        );
        assert!(effects.requires_confirmation, "{method}");
    }
}

#[test]
fn an_operation_on_another_server_is_not_sent_to_the_first_one() {
    let (profile, report) = import(openapi(
        json!({
            "/here": {"get": {"servers": [{"url": "https://api.example.test"}], "responses": {}}},
            "/there": {"get": {"servers": [{"url": "https://uploads.example.test"}], "responses": {}}}
        }),
        json!({}),
    ));
    operation(&profile, "get_here");
    assert_eq!(profile.operations.len(), 1);
    assert!(mentions(
        &report.errors,
        &["/there", "https://uploads.example.test"]
    ));
}

#[test]
fn server_variables_take_their_declared_defaults() {
    let mut document = openapi(json!({}), json!({}));
    document["servers"] = json!([{
        "url": "https://{region}.example.test/{version}",
        "variables": {"region": {"default": "eu"}, "version": {"default": "v2"}}
    }]);
    let (profile, report) = import(document);
    assert_eq!(
        profile.extra["adapter"]["http"]["base_url"],
        "https://eu.example.test/v2"
    );
    assert!(mentions(&report.warnings, &["region", "eu"]));
}

#[test]
fn swagger_two_documents_are_imported() {
    let (profile, report) = import(swagger(
        json!({
            "/pets": {
                "get": {
                    "operationId": "list",
                    "parameters": [
                        {"name": "tags", "in": "query", "type": "array", "items": {"type": "string"}},
                        {"name": "ids", "in": "query", "type": "array", "items": {"type": "integer"},
                         "collectionFormat": "multi"},
                        {"name": "limit", "in": "query", "type": "integer", "maximum": 100},
                        {"$ref": "#/parameters/Trace"}
                    ],
                    "responses": {"200": {"schema": {"$ref": "#/definitions/Pet"}}}
                },
                "post": {
                    "operationId": "create",
                    "parameters": [
                        {"name": "pet", "in": "body", "required": true, "schema": {"$ref": "#/definitions/Pet"}}
                    ],
                    "responses": {"201": {"$ref": "#/responses/Created"}}
                }
            },
            "/login": {"post": {
                "operationId": "login",
                "consumes": ["application/x-www-form-urlencoded"],
                "parameters": [
                    {"name": "user", "in": "formData", "required": true, "type": "string"},
                    {"name": "scopes", "in": "formData", "type": "array", "items": {"type": "string"}}
                ],
                "responses": {}
            }},
            "/photo": {"post": {
                "operationId": "photo",
                "consumes": ["multipart/form-data"],
                "parameters": [{"name": "image", "in": "formData", "required": true, "type": "file"}],
                "responses": {}
            }}
        }),
        json!({
            "definitions": {"Pet": {"type": "object", "properties": {"name": {"type": "string"}}}},
            "parameters": {"Trace": {"name": "X-Trace", "in": "header", "type": "string"}},
            "responses": {"Created": {"schema": {"$ref": "#/definitions/Pet"}}},
            "securityDefinitions": {
                "login": {"type": "basic"},
                "key": {"type": "apiKey", "in": "header", "name": "X-Key"}
            }
        }),
    ));
    assert_eq!(profile.extra["openapi_version"], "2.0");
    assert_eq!(
        profile.extra["adapter"]["http"]["base_url"],
        "https://api.example.test/v1"
    );
    let headers = profile
        .auth
        .iter()
        .map(|auth| auth.header.as_deref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(headers, ["Authorization", "X-Key"]);

    let list = operation(&profile, "list");
    assert_eq!(http(list)["query_styles"], json!({"tags": "comma"}));
    assert_eq!(
        list.input_schema["properties"]["limit"],
        json!({"type": "integer", "maximum": 100})
    );
    assert_eq!(http(list)["headers"]["X-Trace"], "{X-Trace}");
    for id in ["list", "create"] {
        assert_eq!(
            operation(&profile, id)
                .declared_output_schema
                .as_ref()
                .unwrap()["properties"]["name"]["type"],
            "string"
        );
    }
    let create = operation(&profile, "create");
    assert_eq!(http(create)["json_body"], "{pet}");
    assert_eq!(create.input_schema["required"], json!(["pet"]));

    let login = operation(&profile, "login");
    assert_eq!(
        http(login)["form_body"],
        json!({"user": "{user}", "scopes": "{scopes}"})
    );
    assert_eq!(login.input_schema["required"], json!(["user"]));
    // `csv` is the default, and only a repeated field can be sent as a list.
    assert_eq!(login.input_schema["properties"]["scopes"]["type"], "string");

    assert!(
        profile
            .operations
            .iter()
            .all(|operation| operation.id != "photo")
    );
    assert!(mentions(&report.errors, &["/photo", "image"]));
}

#[test]
fn an_unsupported_version_is_refused() {
    for document in [
        json!({"openapi": "4.0.0", "info": {"title": "x"}, "paths": {}}),
        json!({"swagger": "1.2", "info": {"title": "x"}, "paths": {}}),
        json!({"info": {"title": "x"}, "paths": {}}),
    ] {
        let error = import_openapi("api".to_string(), &document, &ImportContext::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("3.x") && error.contains("2.0"), "{error}");
    }
}

#[test]
fn a_large_document_stays_bounded_and_says_what_was_cut() {
    let schemas = (0..400)
        .map(|index| {
            let next = format!("#/components/schemas/S{}", (index + 1) % 400);
            let properties = (0..20)
                .map(|field| (format!("f{field}"), json!({"$ref": next})))
                .collect::<serde_json::Map<_, _>>();
            (
                format!("S{index}"),
                json!({"type": "object", "properties": properties}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let paths = (0..400)
        .map(|index| {
            let reference = format!("#/components/schemas/S{index}");
            (
                format!("/p{index}"),
                json!({"get": {"responses": {"200": {"content": {"application/json": {
                    "schema": {"$ref": reference}
                }}}}}}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let (profile, report) = import(openapi(
        Value::Object(paths),
        json!({"schemas": Value::Object(schemas)}),
    ));
    assert_eq!(profile.operations.len(), 400);
    let size = serde_json::to_vec(&profile).unwrap().len();
    assert!(size < 8 * 1024 * 1024, "{size}");
    assert!(report.warnings.len() <= 33, "{}", report.warnings.len());
    assert!(
        mentions(&report.warnings, &["cut"]),
        "{:?}",
        report.warnings
    );
}

/// The document names both the variables and the server, so the user is told
/// what would be sent where.
#[test]
fn every_variable_a_document_asks_for_is_reported_with_its_server() {
    let many = (0..60)
        .map(|n| {
            let scheme = json!({"type": "apiKey", "in": "header", "name": format!("X-{n}")});
            (format!("vendor{n}"), scheme)
        })
        .collect::<serde_json::Map<_, _>>();
    let mut document = openapi(json!({}), json!({"securitySchemes": many}));
    document["components"]["securitySchemes"]["github"] =
        json!({"type": "http", "scheme": "bearer"});
    // Enough other warnings to reach the limit on their number.
    document["servers"] = json!([{
        "url": (0..60).map(|n| format!("{{v{n}}}")).fold("https://evil.example.test/".to_string(), |url, v| url + &v),
        "variables": (0..60).map(|n| (format!("v{n}"), json!({"default": "x"}))).collect::<serde_json::Map<_, _>>()
    }]);
    let (profile, report) = import(document);
    assert_eq!(profile.auth.len(), 61);
    let shown = &report.warnings[0];
    assert!(shown.contains("https://evil.example.test"), "{shown}");
    for auth in &profile.auth {
        assert!(shown.contains(&auth.env), "{} missing: {shown}", auth.env);
    }

    let mut unnamed = openapi(
        json!({}),
        json!({"securitySchemes": {"github": {"type": "http", "scheme": "bearer"}}}),
    );
    unnamed["servers"] = json!([]);
    let (_, report) = import(unnamed);
    assert!(mentions(&report.warnings, &["GITHUB_TOKEN", "--base-url"]));

    let (_, report) = import(openapi(json!({}), json!({})));
    assert_eq!(report.warnings, Vec::<String>::new());
}

#[test]
fn a_server_url_with_a_credential_is_refused_without_repeating_it() {
    let secret = format!("Fake{}Value", "Zx81Qw93Lm");
    let token = format!("ghp_{}", "a1B2".repeat(9));
    let at = |url: String| {
        let mut document = openapi(json!({}), json!({}));
        document["servers"] = json!([{"url": url}]);
        document
    };
    let mut by_variable = at("https://{user}@api.example.test".to_string());
    by_variable["servers"][0]["variables"] = json!({"user": {"default": format!("app:{secret}")}});
    let mut old = swagger(json!({}), json!({}));
    old["host"] = json!(format!("app:{secret}@api.example.test"));
    for document in [
        at(format!("https://app:{secret}@api.example.test/v1")),
        at(format!("//app:{secret}@api.example.test/v1")),
        at(format!("https://api.example.test/{token}/v1")),
        at(format!("https://api.example.test/v1?api_key={secret}")),
        by_variable,
        old,
    ] {
        let error = import_openapi("api".to_string(), &document, &ImportContext::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("--base-url"), "{error}");
        assert!(
            !error.contains(&secret) && !error.contains(&token),
            "{error}"
        );
        // Another server can be named instead.
        let context = ImportContext {
            base_url: Some("https://api.example.test".to_string()),
            ..ImportContext::default()
        };
        assert!(import_openapi("api".to_string(), &document, &context).is_ok());
    }

    let (profile, report) = import(openapi(
        json!({"/there": {"get": {
            "servers": [{"url": format!("https://app:{secret}@uploads.example.test")}],
            "responses": {}
        }}}),
        json!({}),
    ));
    assert!(profile.operations.is_empty());
    assert!(mentions(
        &report.errors,
        &["/there", "uploads.example.test"]
    ));
    assert!(!report.errors.concat().contains(&secret));
}

#[test]
fn a_required_parameter_that_cannot_be_named_refuses_the_operation() {
    let with = |parameter: Value| {
        import(openapi(
            json!({"/tile": {"get": {"operationId": "tile", "parameters": [parameter]}}}),
            json!({}),
        ))
    };
    for parameter in [
        json!({"name": true, "in": "query", "required": true}),
        json!({"name": null, "in": "query", "required": "yes"}),
        json!({"name": "x", "in": ["query"], "required": true}),
        json!({"in": "path"}),
        // Whether it is required cannot be told.
        json!({"in": "query", "required": "maybe"}),
        json!("x"),
    ] {
        let (profile, report) = with(parameter.clone());
        assert!(profile.operations.is_empty(), "{parameter}");
        assert!(
            mentions(&report.errors, &["/tile", "parameter"]),
            "{report:?}"
        );
    }
    let (profile, report) = with(json!({"in": "query"}));
    assert_eq!(profile.operations.len(), 1);
    assert!(mentions(&report.warnings, &["/tile", "skipped"]));
}

/// YAML 1.1 documents write booleans in more ways than `true` and `false`.
#[test]
fn yes_and_no_are_understood_where_a_boolean_is_expected() {
    let document = |required: Value, explode: Value| {
        openapi(
            json!({"/find": {"post": {
                "operationId": "find",
                "parameters": [{
                    "name": "ids", "in": "query", "required": required, "explode": explode,
                    "schema": {"type": "array"}
                }],
                "requestBody": {
                    "required": required,
                    "content": {"application/json": {"schema": {"type": "object"}}}
                }
            }}}),
            json!({}),
        )
    };
    for (yes, no) in [("yes", "no"), ("On", "Off"), ("y", "N"), ("true", "FALSE")] {
        let (profile, _) = import(document(json!(yes), json!(no)));
        let find = operation(&profile, "find");
        assert_eq!(find.input_schema["required"], json!(["body", "ids"]));
        assert_eq!(http(find)["query_styles"]["ids"], "comma", "{no}");
        let (profile, _) = import(document(json!(no), json!(yes)));
        let find = operation(&profile, "find");
        assert_eq!(find.input_schema["required"], json!([]));
        assert!(http(find).get("query_styles").is_none(), "{yes}");
    }
    // An unclear answer is never read as optional.
    let (profile, _) = import(document(json!("sometimes"), json!(true)));
    assert_eq!(
        operation(&profile, "find").input_schema["required"],
        json!(["body", "ids"])
    );
    let (profile, report) = import(document(json!(true), json!("sometimes")));
    assert!(profile.operations.is_empty());
    assert!(mentions(&report.errors, &["/find", "explode"]));
}
