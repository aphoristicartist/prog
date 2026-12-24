//! Source-profile construction, merging, and hint rendering.

use crate::*;

/// The fields a seed sets itself. Every other value of the profile built from
/// it is a default, which must not replace a stored choice.
pub(crate) fn declared_fields(seed: &Value) -> BTreeSet<String> {
    let adapters = seed
        .get("adapter")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::values);
    std::iter::once(seed)
        .chain(adapters)
        .filter_map(Value::as_object)
        .flat_map(Map::keys)
        .cloned()
        .collect()
}

/// Where the calls of a source go; `None` for commands, and while no server is
/// known.
fn endpoint(profile: &SourceProfile) -> Option<Value> {
    let adapter = profile.extra.get("adapter")?;
    match profile.kind {
        prog_core::SourceKind::Http => adapter["http"]["base_url"]
            .as_str()
            .map(|url| url.trim_end_matches('/'))
            .filter(|url| !url.is_empty())
            .map(|url| json!(url)),
        prog_core::SourceKind::Mcp => match &adapter["mcp"] {
            Value::Object(server) if server.contains_key("url") => Some(server["url"].clone()),
            server => Some(json!([server["command"], server["args"]])),
        },
        prog_core::SourceKind::Cli => None,
    }
}

/// Stored operations that `authored` does not define again are kept, and use
/// the one kind and server of the source. Refuse a profile that would send
/// them somewhere else.
fn check_kept_operations(current: &SourceProfile, authored: &SourceProfile) -> Result<()> {
    let kept = current.operations.iter().find(|existing| {
        !is_schema_only(existing)
            && !authored
                .operations
                .iter()
                .any(|operation| operation.id == existing.id)
    });
    let Some(kept) = kept else {
        return Ok(());
    };
    let (stored, new) = (endpoint(current), endpoint(authored));
    let change = if current.kind != authored.kind {
        format!(
            "is {} and not {}",
            kind_name(current.kind),
            kind_name(authored.kind)
        )
    } else if stored.is_none()
        || stored == new
        // Another command line for the same server is an ordinary update.
        || [&stored, &new]
            .iter()
            .all(|endpoint| endpoint.as_ref().is_some_and(Value::is_array))
    {
        return Ok(());
    } else {
        let name = |endpoint: Option<Value>| match endpoint {
            Some(Value::String(url)) => format!("'{}'", prog_core::redact_sensitive_text(&url).0),
            Some(_) => "a local command".to_string(),
            None => "no server".to_string(),
        };
        format!("uses {} and not {}", name(stored), name(new))
    };
    Err(CoreError::BadArgs {
        operation: "discover".to_string(),
        reason: format!(
            "source '{}' {change}, and its operation '{}' would change with it; use another source id for the new operations",
            current.id, kept.id
        ),
    })
}

fn kind_name(kind: prog_core::SourceKind) -> &'static str {
    match kind {
        prog_core::SourceKind::Http => "http",
        prog_core::SourceKind::Cli => "cli",
        prog_core::SourceKind::Mcp => "mcp",
    }
}

/// Keep the credentials and adapter settings that `authored` does not mention.
/// They belong to one server, so they never follow a source to another.
fn keep_connection_settings(
    current: &SourceProfile,
    authored: &mut SourceProfile,
    declared: &BTreeSet<String>,
    warnings: &mut Vec<String>,
) {
    let same_endpoint = current.kind == authored.kind && endpoint(current) == endpoint(authored);
    if !declared.contains("auth") && !declared.contains("auth_refs") {
        if same_endpoint && authored.auth.is_empty() {
            authored.auth = current.auth.clone();
        }
        for dropped in current
            .auth
            .iter()
            .filter(|stored| !authored.auth.iter().any(|auth| auth.name == stored.name))
        {
            warnings.push(format!(
                "the stored auth '{}', which sends the variable {}, was not kept because {}; declare it in a seed if it is still needed",
                dropped.name,
                dropped.env,
                if same_endpoint {
                    "the document declares its own"
                } else {
                    "the source now has another server"
                }
            ));
        }
    }
    let kind = kind_name(authored.kind);
    if same_endpoint
        && let Some(stored) = current
            .extra
            .get("adapter")
            .and_then(|adapter| adapter[kind].as_object())
        && let Some(adapter) = authored
            .extra
            .get_mut("adapter")
            .and_then(|adapter| adapter.get_mut(kind))
            .and_then(Value::as_object_mut)
    {
        for (field, value) in stored {
            if field != "base_url" && !declared.contains(field) {
                adapter.insert(field.clone(), value.clone());
            }
        }
    }
}

/// Merge a newly built profile into the stored one. `declared` names the
/// fields its seed sets (see [`declared_fields`]).
pub(crate) fn merge_profiles(
    current: Option<SourceProfile>,
    mut authored: SourceProfile,
    declared: &BTreeSet<String>,
    warnings: &mut Vec<String>,
) -> Result<SourceProfile> {
    let Some(current) = current else {
        return Ok(authored);
    };
    check_kept_operations(&current, &authored)?;
    keep_connection_settings(&current, &mut authored, declared, warnings);

    // Discovery always authors the default. A stricter choice made since then
    // must survive running it again.
    authored.trust.auto_upgrade &= current.trust.auto_upgrade;
    // With nothing to call yet, `false` was not a choice.
    let had_calls = !current.operations.iter().all(is_schema_only);
    if had_calls && authored.trust.allow_network && !current.trust.allow_network {
        authored.trust.allow_network = false;
        warnings.push(format!(
            "trust.allow_network is false in the stored profile and stays false, so network calls are refused; to allow them, set it to true in profiles/{}.json in the prog data directory",
            current.id
        ));
    }
    if authored.redaction == prog_core::RedactionConfig::default() {
        authored.redaction = current.redaction.clone();
    }
    if authored.cache == CachePolicy::default() {
        authored.cache = current.cache.clone();
    }
    if authored.effect_defaults == EffectSet::default() {
        authored.effect_defaults = current.effect_defaults.clone();
    }
    if authored.description.is_none() {
        authored.description = current.description.clone();
    }

    if authored.disclosure_budget.is_none() {
        authored.disclosure_budget = current.disclosure_budget.clone();
    }

    for operation in &mut authored.operations {
        if let Some(existing) = current
            .operations
            .iter()
            .find(|candidate| candidate.id == operation.id)
        {
            operation.output_shape = match (&operation.output_shape, &existing.output_shape) {
                (Some(left), Some(right)) => Some(join(left, right)),
                (None, Some(shape)) => Some(shape.clone()),
                (shape, None) => shape.clone(),
            };
            if operation.declared_output_schema.is_none() {
                operation.declared_output_schema = existing.declared_output_schema.clone();
            }
            if operation.pagination.is_none() {
                operation.pagination = existing.pagination.clone();
            }
            if !operation.extra.contains_key("examples")
                && let Some(value) = existing.extra.get("examples")
            {
                operation
                    .extra
                    .insert("examples".to_string(), value.clone());
            }
        }
    }

    for existing in current.operations {
        if !authored
            .operations
            .iter()
            .any(|operation| operation.id == existing.id)
        {
            authored.operations.push(existing);
        }
    }
    for (key, value) in current.extra {
        authored.extra.entry(key).or_insert(value);
    }
    Ok(authored)
}

pub(crate) fn build_hints_document(
    profile: &SourceProfile,
    operation_filter: Option<&str>,
) -> Result<Value> {
    let mut operations = Vec::new();
    let selected: Vec<&OperationProfile> = match operation_filter {
        Some(operation) => {
            let operation = profile
                .operations
                .iter()
                .find(|candidate| candidate.id == operation)
                .ok_or_else(|| CoreError::UnknownOperation {
                    source_id: profile.id.clone(),
                    operation: operation.to_string(),
                })?;
            vec![operation]
        }
        None => profile.operations.iter().collect(),
    };

    for operation in &selected {
        let (effects, _) = effective_effects(&operation.effects, &profile.trust);
        let cache = effective_cache_policy(profile, operation);
        operations.push(operation_hint(operation, &effects, &cache));
    }

    Ok(json!({
        "source_id": profile.id,
        "kind": profile.kind,
        "revision": profile.revision,
        "operation_count": profile.operations.len(),
        "operations": operations,
        "suggested_next_calls": selected.iter().filter(|operation| !is_schema_only(operation)).take(10).map(|operation| {
            json!({"kind": "call", "operation": operation.id, "reason": "operation is available in the source profile"})
        }).collect::<Vec<_>>()
    }))
}

fn operation_hint(operation: &OperationProfile, effects: &EffectSet, cache: &CachePolicy) -> Value {
    let (required_inputs, optional_inputs) = schema_inputs(&operation.input_schema);
    let declared_fields = operation
        .declared_output_schema
        .as_ref()
        .map(declared_schema_fields)
        .unwrap_or_default();
    let observed_fields = operation
        .output_shape
        .as_ref()
        .map(|shape| render_hints(shape, ""))
        .unwrap_or_default();
    let expandable_regions = operation
        .extra
        .get("examples")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|example| {
            example
                .get("projection")
                .and_then(|projection| projection.get("omitted"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|omitted| omitted.get("path").and_then(Value::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();

    let mut risk_notes = risk_notes(effects);
    let mut next_actions = Vec::new();
    if is_schema_only(operation) {
        risk_notes.push("schema-only: there is no request or command to call".to_string());
    } else {
        next_actions.push(NextAction {
            kind: "call".to_string(),
            operation: Some(operation.id.clone()),
            path: None,
            reason: Some("run this operation with JSON args".to_string()),
            extra: Extra::new(),
            ..NextAction::default()
        });
    }

    json!({
        "id": operation.id,
        "description": operation.description,
        "inputs": {
            "required": required_inputs,
            "optional": optional_inputs
        },
        "output_fields": {
            "declared": declared_fields,
            "observed": observed_fields
        },
        "expandable_regions": expandable_regions,
        "effects": effects,
        "cache": cache,
        "risk_notes": risk_notes,
        "next_actions": next_actions,
    })
}

fn schema_inputs(schema: &Value) -> (Vec<String>, Vec<String>) {
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect::<BTreeSet<_>>())
        .unwrap_or_default();
    let optional = properties
        .difference(&required)
        .cloned()
        .collect::<Vec<_>>();
    (required.into_iter().collect(), optional)
}

fn declared_schema_fields(schema: &Value) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    collect_declared_fields(schema, "", &mut fields);
    fields
}

fn collect_declared_fields(schema: &Value, path: &str, fields: &mut BTreeMap<String, String>) {
    if let Some(schema_type) = schema.get("type").and_then(Value::as_str)
        && !path.is_empty()
    {
        fields.insert(path.to_string(), format!("{schema_type} (declared)"));
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, value) in properties {
            collect_declared_fields(value, &json_pointer_child(path, name), fields);
        }
    }
    if let Some(items) = schema.get("items") {
        collect_declared_fields(items, &json_pointer_child(path, "*"), fields);
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        fields.insert(path.to_string(), format!("$ref {reference} (declared)"));
    }
}

fn json_pointer_child(path: &str, child: &str) -> String {
    let escaped = child.replace('~', "~0").replace('/', "~1");
    if path.is_empty() {
        format!("/{escaped}")
    } else {
        format!("{path}/{escaped}")
    }
}

fn risk_notes(effects: &EffectSet) -> Vec<String> {
    let mut notes = Vec::new();
    if !effects.read_only {
        notes.push("not explicitly read-only; mutation risk fails closed".to_string());
    }
    if effects.mutating {
        notes.push("mutating operation; --yes is required for calls".to_string());
    }
    if effects.network {
        notes.push("network-backed operation may contact an upstream service".to_string());
    }
    if effects.requires_confirmation {
        notes.push("requires confirmation before call execution".to_string());
    }
    if effects.shell {
        notes.push("shell-backed operation requires trusted profile settings".to_string());
    }
    if effects.sensitive {
        notes.push("may handle sensitive data".to_string());
    }
    if !effects.cacheable {
        notes.push("result is not cacheable under the effect policy".to_string());
    }
    notes
}

pub(crate) fn required_string(value: &Value, field: &str) -> Result<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: format!("seed.{field} must be a string"),
        })
}

pub(crate) fn optional_string(value: &Value, field: &str) -> Result<Option<String>> {
    value
        .get(field)
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| CoreError::BadArgs {
                    operation: "discover".to_string(),
                    reason: format!("seed.{field} must be a string"),
                })
        })
        .transpose()
}

pub(crate) fn optional_bool(value: &Value, field: &str) -> Result<Option<bool>> {
    value
        .get(field)
        .map(|value| {
            value.as_bool().ok_or_else(|| CoreError::BadArgs {
                operation: "discover".to_string(),
                reason: format!("seed.{field} must be a boolean"),
            })
        })
        .transpose()
}

pub(crate) fn required_array<'a>(value: &'a Value, field: &str) -> Result<&'a Vec<Value>> {
    value
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: format!("seed.{field} must be an array"),
        })
}

pub(crate) fn operation_id(value: &Value) -> Result<String> {
    value
        .get("id")
        .or_else(|| value.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: "seed.operations[].name must be a string".to_string(),
        })
}

/// The arguments an operation accepts: a declared schema, the `args` shorthand,
/// or, when neither is given, exactly the placeholders its templates use.
pub(crate) fn input_schema(value: &Value, placeholders: &BTreeSet<String>) -> Result<Value> {
    if let Some(schema) = value
        .get("input_schema")
        .or_else(|| value.get("inputSchema"))
    {
        return Ok(schema.clone());
    }
    let Some(args) = value.get("args").and_then(Value::as_object) else {
        let mut schema = json!({
            "type": "object",
            "properties": placeholders
                .iter()
                .map(|name| (name.clone(), json!({"description": "used by the request template"})))
                .collect::<Map<_, _>>()
        });
        if !placeholders.is_empty() {
            schema["required"] = json!(placeholders);
        }
        return Ok(schema);
    };
    let mut properties = Map::new();
    for (name, value) in args {
        let schema_type = value.as_str().ok_or_else(|| CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: format!("seed.operations[].args.{name} must be a type string"),
        })?;
        properties.insert(name.clone(), json!({"type": schema_type}));
    }
    Ok(json!({
        "type": "object",
        "required": args.keys().cloned().collect::<Vec<_>>(),
        "properties": properties
    }))
}

/// Placeholders no caller could ever fill, because the declared schema does not
/// accept them.
pub(crate) fn undeclared_placeholders(
    schema: &Value,
    placeholders: &BTreeSet<String>,
) -> Vec<String> {
    let open = matches!(
        schema
            .get("additionalProperties")
            .or_else(|| schema.get("additional_properties")),
        Some(Value::Bool(true) | Value::Object(_))
    );
    if open || schema.is_null() {
        return Vec::new();
    }
    placeholders
        .iter()
        .filter(|name| {
            schema
                .get("properties")
                .and_then(|properties| properties.get(name.as_str()))
                .is_none()
        })
        .cloned()
        .collect()
}

/// Required arguments with nothing to base an example on. Probing with invented
/// values would call the source with a request nobody described.
pub(crate) fn arguments_without_examples(schema: &Value) -> Vec<String> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| {
            let property = schema
                .get("properties")
                .and_then(|properties| properties.get(*name));
            !property.is_some_and(|property| {
                property.get("type").is_some() || property.get("default").is_some()
            })
        })
        .map(str::to_string)
        .collect()
}

pub(crate) fn auth_refs(seed: &Value) -> Result<Vec<AuthRef>> {
    let values = seed
        .get("auth_refs")
        .or_else(|| seed.get("auth"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    values
        .into_iter()
        .map(|value| serde_json::from_value(value).map_err(CoreError::from))
        .collect()
}

pub(crate) fn string_map(value: Option<&Value>, field: &str) -> Result<BTreeMap<String, String>> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let object = value.as_object().ok_or_else(|| CoreError::BadArgs {
        operation: "discover".to_string(),
        reason: format!("seed.{field} must be an object"),
    })?;
    object
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_string()))
                .ok_or_else(|| CoreError::BadArgs {
                    operation: "discover".to_string(),
                    reason: format!("seed.{field}.{key} must be a string"),
                })
        })
        .collect()
}

pub(crate) fn string_vec(value: Option<&Value>, field: &str) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let array = value.as_array().ok_or_else(|| CoreError::BadArgs {
        operation: "discover".to_string(),
        reason: format!("seed.{field} must be an array"),
    })?;
    array
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| CoreError::BadArgs {
                    operation: "discover".to_string(),
                    reason: format!("seed.{field} entries must be strings"),
                })
        })
        .collect()
}

pub(crate) fn effects_from_seed(
    value: Option<&Value>,
    adapter_default: EffectSet,
    hardening: EffectSet,
    field: &str,
) -> Result<(EffectSet, bool)> {
    let Some(value) = value else {
        return Ok((adapter_default, true));
    };
    let seed: EffectSet =
        serde_json::from_value(value.clone()).map_err(|error| CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: format!("seed.{field} must be an effect object: {error}"),
        })?;
    Ok((tighten_effects(&seed, &hardening), false))
}

pub(crate) fn example_args(schema: &Value) -> Value {
    let mut args = Map::new();
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for name in required {
        let schema = properties.get(name).unwrap_or(&Value::Null);
        args.insert(name.to_string(), example_value(schema));
    }
    Value::Object(args)
}

fn example_value(schema: &Value) -> Value {
    if let Some(value) = schema.get("default") {
        return value.clone();
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("integer") => json!(0),
        Some("number") => json!(0.0),
        Some("boolean") => json!(false),
        Some("array") => json!([]),
        Some("object") => json!({}),
        _ => json!(""),
    }
}

pub(crate) fn adapter_seed_extra(kind: &str, seed: &Value, adapter: Value) -> Extra {
    let mut extra = Extra::new();
    extra.insert("seed_kind".to_string(), json!(kind));
    if let Some(value) = seed.get("base_url").or_else(|| seed.get("command")) {
        extra.insert("seed_origin".to_string(), value.clone());
    }
    extra.insert("adapter".to_string(), adapter);
    extra
}

pub(crate) fn core_kind(kind: SourceKind) -> prog_core::SourceKind {
    match kind {
        SourceKind::Http => prog_core::SourceKind::Http,
        SourceKind::Cli => prog_core::SourceKind::Cli,
        SourceKind::Mcp => prog_core::SourceKind::Mcp,
    }
}

pub(crate) fn write_success<T: Serialize>(
    value: &T,
    pretty: bool,
    ctx: &InvocationContext,
) -> Result<()> {
    let rendered = render_budgeted_json(serde_json::to_value(value)?, pretty, ctx)?;
    print_response(&rendered)?;
    Ok(())
}

/// Write one response line to stdout. A reader that went away (`| head`) is
/// its own decision, not a failure of the command; any other write error is.
pub(crate) fn print_response(text: &str) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    let written = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush());
    match written {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        written => written,
    }
}
