//! OpenAPI 3.x and Swagger 2.0 import.
//!
//! An operation is imported only when every request the document allows for it
//! can be sent as declared. Anything else is refused by name, because a call
//! that silently drops a parameter or goes to another server would return
//! evidence about a different request.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::{
    DEFAULT_MAX_BYTES, DEFAULT_TIMEOUT_MS, ImportContext, ImportReport, Warnings, env_key,
    import_error, is_template_argument_name, object, required_str,
    schema::{SchemaCopier, allows, resolve},
    unique_operation_id,
};
use crate::{
    contracts::{
        AuthRef, CachePolicy, EffectSet, OperationProfile, SourceKind, SourceProfile, TrustSettings,
    },
    error::Result,
    policy::{EvidenceGrade, stamp_evidence_grade},
    redact_sensitive_text,
};

const HTTP_METHODS: &[&str] = &[
    "get", "post", "put", "patch", "delete", "head", "options", "trace",
];
const FORM: &str = "application/x-www-form-urlencoded";

/// Why an operation cannot be imported.
type Refusal = String;
type Checked<T> = std::result::Result<T, Refusal>;

/// Import a source profile from an OpenAPI 3.x or Swagger 2.0 document.
pub fn import_openapi(
    source_id: String,
    document: &Value,
    ctx: &ImportContext,
) -> Result<(SourceProfile, ImportReport)> {
    let spec = object(document, "openapi", "document")?;
    let (version, swagger) = version(spec)?;
    let info = spec
        .get("info")
        .and_then(Value::as_object)
        .ok_or_else(|| import_error("openapi", "missing info object"))?;
    let title = required_str(info, "title", "info")?;
    let description = info
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or(title)
        .to_string();
    let paths = spec
        .get("paths")
        .and_then(Value::as_object)
        .ok_or_else(|| import_error("openapi", "missing paths object"))?;

    let mut importer = Importer {
        document,
        swagger,
        ctx,
        schemas: SchemaCopier::new(document, ctx.max_schema_depth),
        warnings: Warnings::default(),
        seen_ids: BTreeSet::new(),
        base_url: String::new(),
    };
    importer.base_url = importer.document_base_url(spec);
    if ctx.base_url.is_none() && shown_url(&importer.base_url) != importer.base_url {
        return Err(import_error(
            "openapi",
            format!(
                "the server URL '{}' of the document contains a credential, and profiles are stored as plain text; pass --base-url <URL> without it",
                shown_url(&importer.base_url)
            ),
        ));
    }
    let auth = importer.security_schemes(spec);

    let mut operations = Vec::new();
    let mut errors = Vec::new();
    for (path, item) in paths {
        if path.starts_with("x-") {
            continue;
        }
        let item = match resolve(document, item) {
            Ok(Value::Object(item)) => item,
            Ok(_) => {
                errors.push(format!("failed to import {path}: it is not an object"));
                continue;
            }
            Err(reason) => {
                errors.push(format!("failed to import {path}: {reason}"));
                continue;
            }
        };
        for method in HTTP_METHODS {
            let Some(operation) = item.get(*method) else {
                continue;
            };
            if ctx.read_only_only && *method != "get" {
                importer.warnings.push(format!(
                    "skipped {method} {path} because it is not read-only"
                ));
                continue;
            }
            match importer.operation(path, method, item, operation) {
                Ok(operation) => operations.push(operation),
                Err(reason) => errors.push(format!("failed to import {method} {path}: {reason}")),
            }
        }
    }

    let schemas_imported = operations
        .iter()
        .filter(|operation| operation.declared_output_schema.is_some())
        .count();
    let mut warnings = importer.warnings.finish();
    // First, and outside the limit on their number: nothing may push it out.
    if !auth.is_empty() {
        warnings.insert(0, variables_sent(&auth, &importer.base_url));
    }
    let report = ImportReport {
        schema: crate::contracts::DISCLOSURE_SCHEMA.to_string(),
        source_id: source_id.clone(),
        kind: SourceKind::Http,
        operations_imported: operations.len(),
        schemas_imported,
        warnings,
        errors,
    };
    let info_version = info.get("version").map(scalar_label).unwrap_or_default();
    let mut extra = Map::new();
    extra.insert("import_source".to_string(), json!("openapi"));
    extra.insert("openapi_version".to_string(), json!(version));
    extra.insert("openapi_info_version".to_string(), json!(info_version));
    extra.insert(
        "adapter".to_string(),
        json!({"http": {
            "base_url": importer.base_url,
            "timeout_ms": DEFAULT_TIMEOUT_MS,
            "max_response_bytes": DEFAULT_MAX_BYTES,
            "default_headers": {},
            "response_header_allowlist": []
        }}),
    );
    let profile = SourceProfile {
        schema: crate::contracts::SOURCE_PROFILE_SCHEMA.to_string(),
        id: source_id,
        kind: SourceKind::Http,
        revision: 1,
        description: Some(description),
        operations,
        auth,
        cache: CachePolicy::default(),
        trust: TrustSettings {
            allow_network: true,
            ..TrustSettings::default()
        },
        effect_defaults: EffectSet::default(),
        redaction: crate::redaction::RedactionConfig::default(),
        disclosure_budget: None,
        extra,
    };
    Ok((profile, report))
}

/// The declared version, and whether it is Swagger 2.0. YAML reads an unquoted
/// `2.0` or `3.1` as a number.
fn version(spec: &Map<String, Value>) -> Result<(String, bool)> {
    let declared = |field: &str| spec.get(field).map(scalar_label);
    match (declared("openapi"), declared("swagger")) {
        (Some(version), _) if version == "3" || version.starts_with("3.") => Ok((version, false)),
        (None, Some(version)) if version == "2" || version == "2.0" => {
            Ok(("2.0".to_string(), true))
        }
        (openapi, swagger) => Err(import_error(
            "openapi",
            format!(
                "only OpenAPI 3.x and Swagger 2.0 are supported, got '{}'",
                openapi
                    .or(swagger)
                    .unwrap_or_else(|| "no version".to_string())
            ),
        )),
    }
}

fn scalar_label(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

struct Importer<'a> {
    document: &'a Value,
    swagger: bool,
    ctx: &'a ImportContext,
    schemas: SchemaCopier<'a>,
    warnings: Warnings,
    seen_ids: BTreeSet<String>,
    base_url: String,
}

struct Parameter<'a> {
    name: &'a str,
    location: &'a str,
    fields: &'a Map<String, Value>,
}

impl Parameter<'_> {
    fn required(&self) -> bool {
        self.location == "path" || is_required(self.fields)
    }
}

/// A yes-or-no field that is written out. YAML 1.1 documents also use `yes`,
/// `on`, or `y`, which arrive as text. `None` when it is neither yes nor no.
fn flag(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "y" => Some(true),
            "false" | "no" | "off" | "n" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// An unclear `required` counts as required: leaving the value out silently
/// would send another request than the document describes.
fn is_required(fields: &Map<String, Value>) -> bool {
    fields
        .get("required")
        .is_some_and(|required| !required.is_null() && flag(required).unwrap_or(true))
}

/// Where every argument of one operation goes.
struct Request {
    path: String,
    properties: Map<String, Value>,
    required: BTreeSet<String>,
    query: BTreeMap<String, String>,
    query_styles: BTreeMap<String, &'static str>,
    headers: BTreeMap<String, String>,
    cookies: BTreeMap<String, String>,
    sensitive_args: Vec<String>,
    json_body: Value,
    form_body: Value,
}

impl Request {
    /// Declare an argument. The parameter's own name is used when it can be a
    /// placeholder and is still free.
    fn argument(&mut self, name: &str, location: &str, schema: Value, required: bool) -> String {
        let taken = |candidate: &str| self.properties.contains_key(candidate);
        let mut argument = name.to_string();
        if !is_template_argument_name(name) {
            argument = name
                .chars()
                .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
                .collect();
        }
        if taken(&argument) {
            argument = format!("{location}_{argument}");
        }
        let base = argument.clone();
        let mut suffix = 2;
        while taken(&argument) {
            argument = format!("{base}_{suffix}");
            suffix += 1;
        }
        self.properties.insert(argument.clone(), schema);
        if required {
            self.required.insert(argument.clone());
        }
        argument
    }

    fn invocation(self, method: &str) -> Value {
        let mut http = json!({
            "method": method.to_ascii_uppercase(),
            "path": self.path,
            "query": self.query,
            "headers": self.headers,
            "json_body": self.json_body,
            "sensitive_args": self.sensitive_args
        });
        // Named only by operations that use them.
        if !self.query_styles.is_empty() {
            http["query_styles"] = json!(self.query_styles);
        }
        if !self.cookies.is_empty() {
            http["cookies"] = json!(self.cookies);
        }
        if !self.form_body.is_null() {
            http["form_body"] = self.form_body;
        }
        json!({"http": http})
    }
}

impl<'a> Importer<'a> {
    fn operation(
        &mut self,
        path: &str,
        method: &str,
        item: &'a Map<String, Value>,
        operation: &'a Value,
    ) -> Checked<OperationProfile> {
        let operation = operation
            .as_object()
            .ok_or("the operation is not an object")?;
        let text = |field: &str| {
            operation
                .get(field)
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let context = format!("{method} {path}");
        self.check_server(operation, item)?;
        let parameters = self.parameters(item, operation, &context)?;

        let mut request = Request {
            path: path.to_string(),
            properties: Map::new(),
            required: BTreeSet::new(),
            query: BTreeMap::new(),
            query_styles: BTreeMap::new(),
            headers: BTreeMap::new(),
            cookies: BTreeMap::new(),
            sensitive_args: Vec::new(),
            json_body: Value::Null,
            form_body: Value::Null,
        };
        for parameter in &parameters {
            if let Err(reason) = self.wire_parameter(parameter, operation, &mut request) {
                let reason = format!(
                    "{} parameter '{}' {reason}",
                    parameter.location, parameter.name
                );
                if parameter.required() {
                    return Err(reason);
                }
                self.warnings
                    .push(format!("{context}: {reason}; it cannot be passed"));
            }
        }
        for name in undeclared_path_names(path, &parameters) {
            self.warnings.push(format!(
                "{context}: path parameter '{name}' is not declared; it is imported as a required string"
            ));
            request.argument(name, "path", json!({"type": "string"}), true);
        }
        if let Some(body) = operation.get("requestBody").filter(|_| !self.swagger) {
            self.wire_body(body, &context, &mut request)?;
        }

        if operation.get("deprecated").and_then(flag) == Some(true) {
            self.warnings
                .push(format!("{context} is deprecated but was imported"));
        }
        let declared_output_schema = self.output_schema(operation, &context);
        let id = unique_operation_id(
            text("operationId").unwrap_or_else(|| format!("{method}_{path}")),
            &mut self.seen_ids,
        );
        let input_schema = json!({
            "type": "object",
            "properties": std::mem::take(&mut request.properties),
            "required": request.required,
            "additionalProperties": false
        });
        let mut extra = Map::new();
        extra.insert("invocation".to_string(), request.invocation(method));
        extra.insert("import_source".to_string(), json!("openapi"));
        if declared_output_schema.is_some() {
            extra.insert(
                "schema_prior".to_string(),
                json!({"source": "openapi.response_schema", "observed": false}),
            );
        }
        // GET is the one method whose definition the call policy accepts as
        // proof of a read. Everything is stored gated, so trust.auto_upgrade
        // stays a live runtime choice.
        let read_only = method == "get";
        let mut effects = EffectSet {
            read_only,
            mutating: !read_only,
            network: true,
            shell: false,
            sensitive: false,
            cacheable: read_only,
            requires_confirmation: true,
            extra: Map::new(),
        };
        stamp_evidence_grade(
            &mut effects,
            if read_only {
                EvidenceGrade::Proven
            } else {
                EvidenceGrade::Unproven
            },
        );
        Ok(OperationProfile {
            id,
            description: text("description").or_else(|| text("summary")),
            input_schema,
            output_shape: None,
            declared_output_schema,
            effects,
            cache: CachePolicy {
                enabled: read_only,
                ttl_seconds: read_only.then_some(86_400),
                refresh_after_seconds: None,
                extra: Map::new(),
            },
            pagination: None,
            source_state: None,
            extra,
        })
    }

    /// Parameters of the path item, overridden by those of the operation.
    fn parameters(
        &mut self,
        item: &'a Map<String, Value>,
        operation: &'a Map<String, Value>,
        context: &str,
    ) -> Checked<Vec<Parameter<'a>>> {
        let mut parameters = Vec::<Parameter>::new();
        for declared in [item.get("parameters"), operation.get("parameters")]
            .into_iter()
            .flatten()
        {
            let declared = declared.as_array().ok_or("parameters is not an array")?;
            for value in declared {
                let fields = resolve(self.document, value)
                    .map_err(|reason| format!("parameter {reason}"))?;
                let text = |field: &str| fields.get(field).and_then(Value::as_str);
                let (Some(fields), Some(name), Some(location)) =
                    (fields.as_object(), text("name"), text("in"))
                else {
                    let optional = text("in") != Some("path")
                        && fields
                            .as_object()
                            .is_some_and(|fields| !is_required(fields));
                    if !optional {
                        return Err(
                            "a required parameter has no text as its name or location".to_string()
                        );
                    }
                    self.warnings.push(format!(
                        "{context}: a parameter without a name or location was skipped"
                    ));
                    continue;
                };
                let parameter = Parameter {
                    name,
                    location,
                    fields,
                };
                match parameters
                    .iter_mut()
                    .find(|known| known.name == name && known.location == location)
                {
                    Some(known) => *known = parameter,
                    None => parameters.push(parameter),
                }
            }
        }
        // Path arguments keep their own names, which the path already uses.
        parameters.sort_by_key(|parameter| parameter.location != "path");
        Ok(parameters)
    }

    fn wire_parameter(
        &mut self,
        parameter: &Parameter<'a>,
        operation: &'a Map<String, Value>,
        request: &mut Request,
    ) -> Checked<()> {
        let Parameter { name, location, .. } = *parameter;
        if location == "body" && self.swagger {
            let schema = self.schema_of(parameter);
            let mime = self
                .consumes(operation)
                .and_then(|accepted| json_media_type(accepted.iter().copied()))?;
            let argument = request.argument(name, "body", schema, parameter.required());
            set_json_body(request, &argument, mime);
            return Ok(());
        }
        if location == "formData" && self.swagger {
            if parameter.fields.get("type").and_then(Value::as_str) == Some("file") {
                return Err("is a file upload, which prog cannot send".to_string());
            }
            let accepted = self.consumes(operation)?;
            if !accepted.is_empty() && !accepted.iter().any(|mime| media_type(mime) == FORM) {
                return Err(format!(
                    "needs {}, which prog cannot send",
                    accepted.join(" or ")
                ));
            }
        }
        if location == "header"
            && ["accept", "content-type", "authorization"]
                .contains(&name.to_ascii_lowercase().as_str())
        {
            // The specification ignores these: the media type and the
            // credential are declared elsewhere in the document.
            if name.eq_ignore_ascii_case("authorization") {
                self.warnings.push(
                    "Authorization header parameters are ignored; credentials are read from the environment variables listed under auth"
                        .to_string(),
                );
            }
            return Ok(());
        }

        let mut schema = self.schema_of(parameter);
        let style = self.style(parameter)?;
        let is_list = allows(&schema, "array");
        match location {
            "query" | "formData" | "path" | "header" | "cookie" => {}
            other => return Err(format!("has unsupported location '{other}'")),
        }
        if parameter.fields.contains_key("content") {
            // A media type instead of a schema: the value is serialized text.
            schema = as_text(schema, "JSON text");
        } else if allows(&schema, "object") && !accepts_text(&schema) && style != "deep_object" {
            return Err("is an object that would be spread over several parameters".to_string());
        } else if is_list && location == "formData" && style != "repeat" {
            schema = as_text(
                schema,
                &format!("values joined for collection format '{style}'"),
            );
        } else if is_list && matches!(location, "path" | "header" | "cookie") && style != "comma" {
            return Err(format!("is a list in unsupported style '{style}'"));
        }

        let argument = request.argument(name, location, schema, parameter.required());
        let template = format!("{{{argument}}}");
        match location {
            "query" => {
                request.query.insert(name.to_string(), template);
                if style != "repeat" && (is_list || style == "deep_object") {
                    request.query_styles.insert(name.to_string(), style);
                }
            }
            "formData" => {
                if request.form_body.is_null() {
                    request.form_body = json!({});
                }
                request.form_body[name] = json!(template);
            }
            "header" => {
                request.headers.insert(name.to_string(), template);
            }
            "cookie" => {
                request.cookies.insert(name.to_string(), template);
                request.sensitive_args.push(argument);
            }
            _ => {
                if argument != name {
                    request.path = request.path.replace(&format!("{{{name}}}"), &template);
                }
            }
        }
        Ok(())
    }

    /// How a list or object is written, named as in the HTTP adapter.
    fn style(&self, parameter: &Parameter) -> Checked<&'static str> {
        let text = |field: &str| parameter.fields.get(field).and_then(Value::as_str);
        if self.swagger {
            return Ok(match text("collectionFormat").unwrap_or("csv") {
                "multi" => "repeat",
                "ssv" => "space",
                "tsv" => "tab",
                "pipes" => "pipe",
                "csv" => "comma",
                other => return Err(format!("has unsupported collectionFormat '{other}'")),
            });
        }
        let in_query = parameter.location == "query";
        let default = if in_query { "form" } else { "simple" };
        // Cookies default to `form`, but only one value fits in one cookie.
        let style = match text("style") {
            Some("form") if parameter.location == "cookie" => default,
            style => style.unwrap_or(default),
        };
        let explode = match parameter.fields.get("explode") {
            None | Some(Value::Null) => style == "form",
            Some(explode) => {
                flag(explode).ok_or("has an explode that is neither true nor false")?
            }
        };
        Ok(match (style, explode) {
            ("simple", _) if !in_query => "comma",
            ("deepObject", _) if in_query => "deep_object",
            ("form" | "spaceDelimited" | "pipeDelimited", true) if in_query => "repeat",
            ("form", false) if in_query => "comma",
            ("spaceDelimited", false) if in_query => "space",
            ("pipeDelimited", false) if in_query => "pipe",
            _ => return Err(format!("has unsupported style '{style}'")),
        })
    }

    fn schema_of(&mut self, parameter: &Parameter<'a>) -> Value {
        let fields = parameter.fields;
        let mut schema = if let Some(schema) = fields.get("schema") {
            self.schemas.copy(schema, &mut self.warnings)
        } else if let Some(media) = fields
            .get("content")
            .and_then(Value::as_object)
            .and_then(|content| content.values().next())
        {
            match media.get("schema") {
                Some(schema) => self.schemas.copy(schema, &mut self.warnings),
                None => json!({}),
            }
        } else if self.swagger {
            // Swagger 2.0 writes the schema of a plain parameter inline.
            let inline = fields.iter().filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "name" | "in" | "required" | "collectionFormat" | "allowEmptyValue"
                ) && !key.starts_with("x-")
            });
            let mut schema = Map::new();
            for (key, value) in inline {
                schema.insert(key.clone(), self.schemas.copy(value, &mut self.warnings));
            }
            Value::Object(schema)
        } else {
            json!({"type": "string"})
        };
        if let (Some(schema), Some(description)) =
            (schema.as_object_mut(), fields.get("description"))
        {
            schema
                .entry("description".to_string())
                .or_insert_with(|| description.clone());
        }
        schema
    }

    fn wire_body(&mut self, body: &'a Value, context: &str, request: &mut Request) -> Checked<()> {
        let body =
            resolve(self.document, body).map_err(|reason| format!("request body {reason}"))?;
        let required = body.as_object().is_some_and(is_required);
        let Some(content) = body
            .get("content")
            .and_then(Value::as_object)
            .filter(|content| !content.is_empty())
        else {
            return Ok(());
        };
        let json_mime = json_media_type(content.keys().map(String::as_str));
        let form = content.keys().find(|mime| media_type(mime) == FORM);
        let (media, mime) = match (json_mime, form) {
            (Ok(mime), _) => (mime.and_then(|mime| content.get(mime)), Some(mime)),
            (Err(_), Some(form)) => (content.get(form), None),
            (Err(reason), None) if required => return Err(format!("request body {reason}")),
            (Err(reason), None) => {
                self.warnings.push(format!(
                    "{context}: request body {reason}; the operation is sent without one"
                ));
                return Ok(());
            }
        };
        // An unnamed media type can only be the first one listed.
        let schema = match media.or_else(|| content.values().next()) {
            Some(media) => match media.get("schema") {
                Some(schema) => self.schemas.copy(schema, &mut self.warnings),
                None => json!({}),
            },
            None => json!({}),
        };
        let argument = request.argument("body", "request", schema, required);
        match mime {
            Some(mime) => set_json_body(request, &argument, mime),
            None => request.form_body = json!(format!("{{{argument}}}")),
        }
        Ok(())
    }

    /// The Swagger 2.0 media types an operation accepts.
    fn consumes(&self, operation: &'a Map<String, Value>) -> Checked<Vec<&'a str>> {
        let Some(declared) = operation
            .get("consumes")
            .or_else(|| self.document.get("consumes"))
        else {
            return Ok(Vec::new());
        };
        Ok(declared
            .as_array()
            .ok_or("cannot be sent: consumes is not an array")?
            .iter()
            .filter_map(Value::as_str)
            .collect())
    }

    /// The schema of the first success response. `default` usually describes
    /// errors, so it counts only when no success response is declared.
    fn output_schema(&mut self, operation: &'a Map<String, Value>, context: &str) -> Option<Value> {
        let responses = operation.get("responses")?.as_object()?;
        let mut successes = responses
            .iter()
            .filter(|(status, _)| status.starts_with('2'))
            .collect::<Vec<_>>();
        successes.sort_by_key(|(status, _)| status.as_str());
        if successes.is_empty() {
            successes.extend(responses.get_key_value("default"));
        }
        for (status, response) in successes {
            let response = match resolve(self.document, response) {
                Ok(response) => response,
                Err(reason) => {
                    self.warnings
                        .push(format!("{context}: response {status} {reason}"));
                    continue;
                }
            };
            let schema = if self.swagger {
                response.get("schema")
            } else {
                response
                    .get("content")
                    .and_then(Value::as_object)
                    .and_then(|content| {
                        let mime = json_media_type(content.keys().map(String::as_str)).ok()?;
                        content.get(mime?)?.get("schema")
                    })
            };
            if let Some(schema) = schema {
                return Some(self.schemas.copy(schema, &mut self.warnings));
            }
        }
        None
    }

    fn document_base_url(&mut self, spec: &Map<String, Value>) -> String {
        if let Some(base_url) = &self.ctx.base_url {
            return base_url.clone();
        }
        let url = if self.swagger {
            let text = |field: &str| spec.get(field).and_then(Value::as_str);
            let base_path = text("basePath").unwrap_or("/");
            match text("host") {
                Some(host) => {
                    let schemes = spec
                        .get("schemes")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>();
                    // Without `schemes` the document's own scheme applies,
                    // which is unknown here.
                    let scheme = if schemes.contains(&"http") && !schemes.contains(&"https") {
                        "http"
                    } else {
                        "https"
                    };
                    format!("{scheme}://{host}{}", base_path.trim_end_matches('/'))
                }
                None => base_path.to_string(),
            }
        } else {
            match spec.get("servers").and_then(first_server) {
                Some(server) => self.server_url(server),
                None => "/".to_string(),
            }
        };
        if !url.contains("://") {
            self.warnings.push(format!(
                "the document names no absolute server URL (found '{url}'), so its operations cannot be called; import it again with --base-url <URL>"
            ));
        }
        url
    }

    /// A server URL with every variable replaced by its declared default.
    fn server_url(&mut self, server: &Map<String, Value>) -> String {
        let mut url = server
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("/")
            .to_string();
        let mut defaults = Vec::new();
        let variables = server.get("variables").and_then(Value::as_object);
        for (name, variable) in variables.into_iter().flatten() {
            let placeholder = format!("{{{name}}}");
            let Some(default) = variable.get("default").map(scalar_label) else {
                continue;
            };
            if url.contains(&placeholder) {
                url = url.replace(&placeholder, &default);
                defaults.push((name, default));
            }
        }
        let holds_credential = shown_url(&url) != url;
        for (name, default) in defaults {
            let default = if holds_credential {
                String::new()
            } else {
                format!(" '{default}'")
            };
            self.warnings.push(format!(
                "server variable '{name}' uses its default{default}; choose another with --base-url <URL>"
            ));
        }
        url
    }

    /// A source has one base URL, so an operation declared for another server
    /// would be sent to the wrong one.
    fn check_server(
        &mut self,
        operation: &Map<String, Value>,
        item: &Map<String, Value>,
    ) -> Checked<()> {
        if self.ctx.base_url.is_some() || self.swagger {
            return Ok(());
        }
        let Some(server) = [operation, item]
            .iter()
            .find_map(|level| level.get("servers").and_then(first_server))
        else {
            return Ok(());
        };
        let url = self.server_url(server);
        if url.trim_end_matches('/') == self.base_url.trim_end_matches('/') {
            return Ok(());
        }
        Err(format!(
            "it is served by '{}', not by this source's '{}'; pass --base-url <URL> to send every operation to one server",
            shown_url(&url),
            self.base_url
        ))
    }

    fn security_schemes(&mut self, spec: &Map<String, Value>) -> Vec<AuthRef> {
        let schemes = if self.swagger {
            spec.get("securityDefinitions")
        } else {
            spec.get("components")
                .and_then(|components| components.get("securitySchemes"))
        };
        let mut auth = Vec::new();
        for (name, value) in schemes.and_then(Value::as_object).into_iter().flatten() {
            let scheme = match resolve(self.document, value) {
                Ok(scheme) => scheme,
                Err(reason) => {
                    self.warnings
                        .push(format!("security scheme '{name}' {reason}"));
                    continue;
                }
            };
            let text = |field: &str| scheme.get(field).and_then(Value::as_str).unwrap_or("");
            let kind = text("type");
            let http_scheme = if kind == "basic" {
                kind
            } else {
                text("scheme")
            };
            let (suffix, header, format) = match kind {
                "http" if http_scheme.eq_ignore_ascii_case("bearer") => {
                    ("TOKEN", "Authorization", "Bearer {value}")
                }
                "http" | "basic" if http_scheme.eq_ignore_ascii_case("basic") => {
                    ("BASIC", "Authorization", "Basic {value}")
                }
                "apiKey" if text("in") == "header" => {
                    let header = match text("name") {
                        "" => name.as_str(),
                        header => header,
                    };
                    ("KEY", header, "{value}")
                }
                "apiKey" => {
                    self.warnings.push(format!(
                        "apiKey security scheme '{name}' is not header-based and was skipped"
                    ));
                    continue;
                }
                "oauth2" | "openIdConnect" => {
                    self.warnings.push(format!(
                        "security scheme '{name}' requires manual token configuration"
                    ));
                    continue;
                }
                other => {
                    self.warnings.push(format!(
                        "unsupported security scheme '{name}' of type '{other}'"
                    ));
                    continue;
                }
            };
            auth.push(AuthRef {
                name: name.clone(),
                env: format!("{}_{suffix}", env_key(name)),
                header: Some(header.to_string()),
                format: Some(format.to_string()),
                extra: Map::new(),
            });
        }
        auth
    }
}

/// A server URL as it may be shown and stored: without user information and
/// recognizable credentials.
fn shown_url(url: &str) -> String {
    let start = url.find("//").map_or(0, |at| at + 2);
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |at| start + at);
    let host = url[start..end]
        .rsplit_once('@')
        .map_or(&url[start..end], |(_, host)| host);
    redact_sensitive_text(&format!("{}{host}{}", &url[..start], &url[end..])).0
}

/// What the document makes every call send. It names both the variables and
/// the server, so only the user can tell whether they belong together.
fn variables_sent(auth: &[AuthRef], base_url: &str) -> String {
    let names = auth
        .iter()
        .map(|auth| auth.env.as_str())
        .collect::<BTreeSet<_>>();
    let server = if base_url.contains("://") {
        base_url
            .splitn(4, '/')
            .take(3)
            .collect::<Vec<_>>()
            .join("/")
    } else {
        "the server given with --base-url".to_string()
    };
    format!(
        "every call sends these environment variables, when they are set, to {server}: {}; the document chose their names, so check that they belong to this server",
        Vec::from_iter(names).join(", ")
    )
}

fn first_server(servers: &Value) -> Option<&Map<String, Value>> {
    servers.as_array()?.first()?.as_object()
}

/// Names in the path template that no declared parameter provides.
fn undeclared_path_names<'p>(path: &'p str, parameters: &[Parameter]) -> Vec<&'p str> {
    let mut names = Vec::new();
    let mut rest = path;
    while let Some((_, after)) = rest.split_once('{') {
        let Some((name, tail)) = after.split_once('}') else {
            break;
        };
        let declared = parameters
            .iter()
            .any(|parameter| parameter.location == "path" && parameter.name == name);
        if !declared && is_template_argument_name(name) && !names.contains(&name) {
            names.push(name);
        }
        rest = tail;
    }
    names
}

fn set_json_body(request: &mut Request, argument: &str, mime: Option<&str>) {
    request.json_body = json!(format!("{{{argument}}}"));
    // The adapter labels JSON bodies `application/json` unless told otherwise.
    if let Some(mime) = mime.filter(|mime| media_type(mime) != "application/json") {
        request
            .headers
            .insert("Content-Type".to_string(), mime.to_string());
    }
}

fn media_type(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// The JSON media type to use out of those accepted: `Ok(None)` when plain
/// JSON fits without being named, and an error listing the types when none is
/// JSON.
fn json_media_type<'m>(accepted: impl Iterator<Item = &'m str>) -> Checked<Option<&'m str>> {
    let accepted = accepted.collect::<Vec<_>>();
    let find = |matches: fn(&str) -> bool| {
        accepted
            .iter()
            .copied()
            .find(|mime| matches(&media_type(mime)))
    };
    if accepted.is_empty() {
        return Ok(None);
    }
    find(|mime| mime == "application/json")
        .or_else(|| find(|mime| mime.ends_with("+json") || mime == "text/json"))
        .map(Some)
        .or_else(|| find(|mime| matches!(mime, "*/*" | "application/*")).map(|_| None))
        .ok_or_else(|| format!("needs {}, which prog cannot send", accepted.join(" or ")))
}

fn accepts_text(schema: &Value) -> bool {
    ["string", "integer", "number", "boolean"]
        .iter()
        .any(|kind| allows(schema, kind))
}

/// The argument becomes text the caller has already serialized.
fn as_text(schema: Value, format: &str) -> Value {
    let description = schema
        .get("description")
        .and_then(Value::as_str)
        .map_or_else(
            || format!("({format})"),
            |text| format!("{text} ({format})"),
        );
    json!({"type": "string", "description": description})
}
