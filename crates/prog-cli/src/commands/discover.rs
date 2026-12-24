//! Source discovery command orchestration.

use crate::commands::source::{
    HttpUrlParts, credential_place, refuse_literal_credentials, split_http_url,
};
use crate::*;

fn read_seed(seed: &str) -> Result<Value> {
    let trimmed = seed.trim_start();
    let raw = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        seed.to_string()
    } else {
        std::fs::read_to_string(seed).map_err(|error| CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: format!("seed path '{seed}' could not be read: {error}"),
        })?
    };
    serde_json::from_str(&raw).map_err(|error| CoreError::BadArgs {
        operation: "discover".to_string(),
        reason: format!("seed must be valid JSON: {error}"),
    })
}

fn read_import_raw(seed: &str) -> Result<String> {
    let path = Path::new(seed);
    if path.exists() {
        std::fs::read_to_string(path).map_err(|error| CoreError::BadArgs {
            operation: "discover --import".to_string(),
            reason: format!("import path '{seed}' could not be read: {error}"),
        })
    } else {
        Ok(seed.to_string())
    }
}

fn import_profile_from_raw(
    args: &DiscoverArgs,
    format: ImportFormat,
    raw: &str,
    ctx: ImportContext,
) -> Result<(SourceProfile, ImportReport, &'static str)> {
    let format = match format {
        ImportFormat::Auto => detect_import_format(args.kind, raw)?,
        named => named,
    };
    let refuse = |reason: &str| {
        Err(CoreError::BadArgs {
            operation: format!("discover --import {}", format.as_str()),
            reason: reason.to_string(),
        })
    };
    let source_id = args.source_id.clone();
    let (profile, report) = match format {
        ImportFormat::Openapi | ImportFormat::Auto => {
            require_import_kind(args.kind, SourceKind::Http, format)?;
            if args.command_base.is_some() {
                return refuse("--command-base does not apply to an HTTP API");
            }
            let ctx = ImportContext {
                base_url: args.base_url.as_deref().map(api_base_url).transpose()?,
                ..ctx
            };
            import_openapi(source_id, &parse_import_document(raw, format)?, &ctx)?
        }
        ImportFormat::JsonSchema => {
            let document = parse_import_document(raw, format)?;
            let (profile, mut report) = import_json_schema(source_id, &document, &ctx)?;
            let profile = match (args.kind, &args.base_url, &args.command_base) {
                (SourceKind::Http, Some(url), None) => schema_from_url(profile, url)?,
                (SourceKind::Cli, None, Some(command)) => schema_from_command(profile, command)?,
                (SourceKind::Http, None, None) => {
                    report.warnings.push(format!(
                        "'{}' is schema-only: it describes a value but not how to get one, so it cannot be called. To make it callable, import it again with --base-url <URL>, or with --kind cli --command-base <command>",
                        profile.operations[0].id
                    ));
                    profile
                }
                (SourceKind::Http, _, Some(_)) => {
                    return refuse("--command-base needs --kind cli");
                }
                (SourceKind::Cli, _, _) => {
                    return refuse("--kind cli needs --command-base <command>, and no --base-url");
                }
                (SourceKind::Mcp, _, _) => return refuse("--kind must be http or cli"),
            };
            report.kind = profile.kind;
            (profile, report)
        }
        ImportFormat::CliHelp => {
            require_import_kind(args.kind, SourceKind::Cli, format)?;
            if args.base_url.is_some() {
                return refuse("--base-url does not apply to a command");
            }
            let Some(command_base) = args.command_base.as_deref() else {
                return refuse(
                    "pass --command-base <command> so the generated profile has an explicit executable",
                );
            };
            refuse_command_credentials(command_base)?;
            import_cli_help(source_id, raw, command_base, &ctx)?
        }
    };
    Ok((profile, report, format.as_str()))
}

fn detect_import_format(kind: SourceKind, raw: &str) -> Result<ImportFormat> {
    // Help text can happen to be valid YAML, so for a command only JSON counts.
    let document = if kind == SourceKind::Cli {
        serde_json::from_str(raw).ok()
    } else {
        Some(parse_import_document(raw, ImportFormat::Auto)?)
    };
    let has = |field: &str| {
        document
            .as_ref()
            .is_some_and(|document: &Value| document.get(field).is_some())
    };
    if has("openapi") || has("swagger") {
        return Ok(ImportFormat::Openapi);
    }
    if has("$schema") || has("type") {
        return Ok(ImportFormat::JsonSchema);
    }
    if kind == SourceKind::Cli {
        return Ok(ImportFormat::CliHelp);
    }
    Err(CoreError::BadArgs {
        operation: "discover --import auto".to_string(),
        reason: "could not detect an OpenAPI 3.x, Swagger 2.0, or JSON Schema document".to_string(),
    })
}

fn parse_import_document(raw: &str, format: ImportFormat) -> Result<Value> {
    let bad_document = |reason: String| CoreError::BadArgs {
        operation: format!("discover --import {}", format.as_str()),
        reason,
    };
    let document = match serde_json::from_str::<Value>(raw) {
        Ok(document) => document,
        Err(error) if raw.trim_start().starts_with(['{', '[']) => {
            return Err(bad_document(format!(
                "import input must be valid JSON: {error}"
            )));
        }
        // Only `true` and `false` are booleans: `y`, `no`, and `on` are names.
        Err(_) => serde_saphyr::from_str_with_options(
            raw,
            serde_saphyr::options! { strict_booleans: true },
        )
        .map_err(|error| {
            bad_document(format!("import input must be valid JSON or YAML: {error}"))
        })?,
    };
    if !document.is_object() {
        return Err(bad_document(
            "import input is neither an existing file nor a JSON or YAML object".to_string(),
        ));
    }
    Ok(document)
}

fn split_base_url(raw: &str) -> Result<HttpUrlParts> {
    let url = split_http_url(raw).map_err(|error| CoreError::BadArgs {
        operation: "discover --import".to_string(),
        reason: match error {
            CoreError::BadArgs { reason, .. } => {
                format!("--base-url: {}", reason.replace("--url", "--base-url"))
            }
            other => format!("--base-url: {other}"),
        },
    })?;
    match credential_place(&url) {
        Some(place) => Err(CoreError::BadArgs {
            operation: "discover --import".to_string(),
            reason: format!(
                "--base-url: {place} looks like a literal credential, and profiles are stored as plain text; import without it and add an \"auth\" entry to the profile that names an environment variable"
            ),
        }),
        None => Ok(url),
    }
}

fn api_base_url(raw: &str) -> Result<String> {
    let url = split_base_url(raw)?;
    if !url.query.is_empty() {
        return Err(CoreError::BadArgs {
            operation: "discover --import openapi".to_string(),
            reason: "--base-url must not have a query: each operation adds its own".to_string(),
        });
    }
    Ok(format!(
        "{}{}",
        url.base_url,
        url.path.trim_end_matches('/')
    ))
}

/// The schema's operation, fetched with a GET of `url`. Its effects stay an
/// assumption, because neither the schema nor the URL declares them.
fn schema_from_url(profile: SourceProfile, url: &str) -> Result<SourceProfile> {
    let url = split_base_url(url)?;
    let mut effects = profile.operations[0].effects.clone();
    effects.network = true;
    let seed = json!({
        "kind": "http",
        "base_url": url.base_url,
        "operations": [{
            "name": profile.operations[0].id,
            "path": url.path,
            "query": url.query,
            "effect": effects
        }]
    });
    let prepared = prepare_http_seed(&profile.id, &seed)?;
    Ok(described_by_schema(prepared.profile, profile, effects))
}

fn refuse_command_credentials(command_base: &str) -> Result<()> {
    let argv = command_base
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    refuse_literal_credentials("discover --import", &argv, "of --command-base")
}

/// The schema's operation, printed by `command`, which is argv and never a
/// shell string.
fn schema_from_command(profile: SourceProfile, command: &str) -> Result<SourceProfile> {
    refuse_command_credentials(command)?;
    let mut argv = command.split_whitespace();
    let effects = cli_adapter_effects(false);
    let seed = json!({
        "kind": "cli",
        "operations": [{
            "name": profile.operations[0].id,
            "command": argv.next().unwrap_or_default(),
            "args": argv.collect::<Vec<_>>(),
            "effect": effects
        }]
    });
    let prepared = prepare_cli_seed(&profile.id, &seed)?;
    Ok(described_by_schema(prepared.profile, profile, effects))
}

fn described_by_schema(
    mut callable: SourceProfile,
    schema: SourceProfile,
    effects: EffectSet,
) -> SourceProfile {
    let described = schema.operations.into_iter().next();
    if let (Some(operation), Some(described)) = (callable.operations.first_mut(), described) {
        operation.description = described.description;
        operation.declared_output_schema = described.declared_output_schema;
        operation.extra.extend(described.extra);
        operation.effects = effects;
    }
    callable.description = schema.description;
    callable.extra.extend(schema.extra);
    callable
}

fn require_import_kind(
    actual: SourceKind,
    expected: SourceKind,
    format: ImportFormat,
) -> Result<()> {
    if actual == expected {
        return Ok(());
    }
    Err(CoreError::BadArgs {
        operation: format!("discover --import {}", format.as_str()),
        reason: format!("--kind must be {expected:?} for this import format"),
    })
}

fn validate_seed_kind(kind: SourceKind, seed: &Value) -> Result<()> {
    let generic: GenericSeed =
        serde_json::from_value(seed.clone()).map_err(|error| CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: format!("seed.kind is malformed: {error}"),
        })?;
    let Some(seed_kind) = generic.kind else {
        return Ok(());
    };
    let expected = match kind {
        SourceKind::Http => "http",
        SourceKind::Cli => "cli",
        SourceKind::Mcp => "mcp",
    };
    if seed_kind != expected {
        return Err(CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: format!("seed.kind must be '{expected}', got '{seed_kind}'"),
        });
    }
    Ok(())
}

async fn prepare_discovery(
    source_id: &str,
    kind: SourceKind,
    seed: Value,
) -> Result<PreparedDiscovery> {
    if seed.get("schema_version").is_some() {
        return Err(CoreError::BadArgs {
            operation: "source discovery seed".to_string(),
            reason: "schema_version is unsupported; regenerate this pre-release profile"
                .to_string(),
        });
    }
    if seed.get("schema").is_some() {
        let mut profile: SourceProfile = serde_json::from_value(seed)?;
        profile.id = source_id.to_string();
        profile.kind = core_kind(kind);
        return Ok(PreparedDiscovery {
            profile,
            probe: None,
            warnings: Vec::new(),
            effects_assumed: Vec::new(),
        });
    }

    match kind {
        SourceKind::Http => prepare_http_seed(source_id, &seed),
        SourceKind::Cli => prepare_cli_seed(source_id, &seed),
        SourceKind::Mcp => prepare_mcp_seed(source_id, seed).await,
    }
}

fn prepare_http_seed(source_id: &str, seed: &Value) -> Result<PreparedDiscovery> {
    let base_url = required_string(seed, "base_url")?;
    let auth = auth_refs(seed)?;
    let limits = seed_limits(seed, &["timeout_ms", "max_response_bytes"])?;
    let timeout_ms = operation_limit(&limits, "timeout_ms")?.unwrap_or(30_000);
    let max_response_bytes =
        operation_limit(&limits, "max_response_bytes")?.unwrap_or(DEFAULT_MAX_RESPONSE_BYTES);
    let default_headers = string_map(seed.get("default_headers"), "default_headers")?;
    let response_header_allowlist = string_vec(
        seed.get("response_header_allowlist"),
        "response_header_allowlist",
    )?;
    let default_header_placeholders = HttpOperation {
        headers: default_headers.clone(),
        ..HttpOperation::default()
    }
    .placeholders();
    let operations_value = required_array(seed, "operations")?;
    let mut operations = Vec::new();
    let mut http_operations = Vec::new();
    let mut effects_assumed = Vec::new();
    let mut warnings = Vec::new();

    for operation_value in operations_value {
        let id = operation_id(operation_value)?;
        let method =
            optional_string(operation_value, "method")?.unwrap_or_else(|| "GET".to_string());
        let path = required_string(operation_value, "path")?;
        let (effects, assumed) = effects_from_seed(
            operation_value
                .get("effect")
                .or_else(|| operation_value.get("effects")),
            http_adapter_effects(&method),
            http_hardening_effects(&method),
            "operations[].effects",
        )?;
        if assumed {
            effects_assumed.push(format!("{id}: no effect metadata, assumed unsafe"));
        }
        let query = string_map(operation_value.get("query"), "operations[].query")?;
        let headers = string_map(operation_value.get("headers"), "operations[].headers")?;
        let json_body = operation_value
            .get("json_body")
            .or_else(|| operation_value.get("body"))
            .cloned();
        let limits = seed_limits(operation_value, &["timeout_ms", "max_response_bytes"])?;
        let sensitive_args = string_vec(
            operation_value.get("sensitive_args"),
            "operations[].sensitive_args",
        )?;
        let mut configured = HttpOperation {
            id: id.clone(),
            method: method.clone(),
            path,
            query,
            headers,
            json_body,
            cookies: string_map(operation_value.get("cookies"), "operations[].cookies")?,
            form_body: operation_value.get("form_body").cloned(),
            query_styles: operation_value
                .get("query_styles")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| CoreError::BadArgs {
                    operation: "discover".to_string(),
                    reason: format!("seed.operations[].query_styles is malformed: {error}"),
                })?
                .unwrap_or_default(),
            optional_args: Vec::new(),
            timeout_ms: operation_limit(&limits, "timeout_ms")?,
            max_response_bytes: operation_limit(&limits, "max_response_bytes")?,
            sensitive_args,
        };
        let mut placeholders = configured.placeholders();
        placeholders.extend(default_header_placeholders.iter().cloned());
        let input_schema = input_schema(operation_value, &placeholders)?;
        warn_undeclared_placeholders(&id, &input_schema, &placeholders, &mut warnings);
        configured.optional_args = optional_template_args(&input_schema, &placeholders);
        let mut invocation = serde_json::to_value(&configured)?;
        if let Some(invocation) = invocation.as_object_mut() {
            // `id` and `optional_args` are derived from the operation profile.
            // Empty extensions stay out of the stored profile.
            invocation.remove("id");
            invocation.remove("optional_args");
            for field in ["cookies", "query_styles"] {
                if invocation[field].as_object().is_some_and(Map::is_empty) {
                    invocation.remove(field);
                }
            }
            for field in ["form_body", "timeout_ms", "max_response_bytes"] {
                if invocation[field].is_null() {
                    invocation.remove(field);
                }
            }
        }
        let mut extra = Extra::new();
        extra.insert("invocation".to_string(), json!({"http": invocation}));
        operations.push(OperationProfile {
            id,
            description: optional_string(operation_value, "description")?,
            input_schema,
            output_shape: None,
            declared_output_schema: operation_value.get("declared_output_schema").cloned(),
            effects,
            cache: CachePolicy::default(),
            pagination: None,
            source_state: operation_value
                .get("source_state")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?,
            extra,
        });
        http_operations.push(configured);
    }

    Ok(PreparedDiscovery {
        profile: SourceProfile {
            schema: SOURCE_PROFILE_SCHEMA.to_string(),
            id: source_id.to_string(),
            kind: prog_core::SourceKind::Http,
            revision: 1,
            description: optional_string(seed, "description")?,
            operations,
            auth: auth.clone(),
            cache: CachePolicy::default(),
            trust: TrustSettings {
                allow_network: true,
                ..TrustSettings::default()
            },
            effect_defaults: EffectSet::default(),
            redaction: prog_core::RedactionConfig::default(),
            disclosure_budget: None,
            extra: adapter_seed_extra(
                "http",
                seed,
                json!({"http": {
                    "base_url": base_url.clone(),
                    "timeout_ms": timeout_ms,
                    "max_response_bytes": max_response_bytes,
                    "default_headers": default_headers.clone(),
                    "response_header_allowlist": response_header_allowlist.clone()
                }}),
            ),
        },
        probe: Some(ProbeSource::Http(HttpSource {
            id: source_id.to_string(),
            base_url,
            timeout_ms,
            max_response_bytes,
            default_headers,
            response_header_allowlist,
            auth,
            operations: http_operations,
        })),
        warnings,
        effects_assumed,
    })
}

fn prepare_cli_seed(source_id: &str, seed: &Value) -> Result<PreparedDiscovery> {
    let operations_value = required_array(seed, "operations")?;
    let trust: TrustSettings = seed
        .get("trust")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    let limits = seed_limits(
        seed,
        &["timeout_ms", "max_stdout_bytes", "max_stderr_bytes"],
    )?;
    let timeout_ms = operation_limit(&limits, "timeout_ms")?.unwrap_or(30_000);
    let max_stdout_bytes = operation_limit(&limits, "max_stdout_bytes")?.unwrap_or(1024 * 1024);
    let max_stderr_bytes = operation_limit(&limits, "max_stderr_bytes")?.unwrap_or(1024 * 1024);
    let mut operations = Vec::new();
    let mut cli_operations = Vec::new();
    let mut effects_assumed = Vec::new();
    let mut warnings = Vec::new();

    for operation_value in operations_value {
        let id = operation_id(operation_value)?;
        let command = required_string(operation_value, "command")?;
        let args = string_vec(operation_value.get("args"), "operations[].args")?;
        let shell = optional_bool(operation_value, "shell")?.unwrap_or(false);
        let (effects, assumed) = effects_from_seed(
            operation_value
                .get("effect")
                .or_else(|| operation_value.get("effects")),
            cli_adapter_effects(shell),
            cli_hardening_effects(shell),
            "operations[].effects",
        )?;
        if assumed {
            effects_assumed.push(format!("{id}: no effect metadata, assumed unsafe"));
        }
        let env = string_map(operation_value.get("env"), "operations[].env")?;
        let working_dir = operation_value
            .get("working_dir")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        let sensitive_args = string_vec(
            operation_value.get("sensitive_args"),
            "operations[].sensitive_args",
        )?;
        let limits = seed_limits(
            operation_value,
            &["timeout_ms", "max_stdout_bytes", "max_stderr_bytes"],
        )?;
        let mut configured = CliOperation {
            id: id.clone(),
            input_schema: Value::Null,
            command,
            args,
            env,
            working_dir,
            shell,
            timeout_ms: operation_limit(&limits, "timeout_ms")?,
            max_stdout_bytes: operation_limit(&limits, "max_stdout_bytes")?,
            max_stderr_bytes: operation_limit(&limits, "max_stderr_bytes")?,
            sensitive_args,
        };
        let placeholders = configured.placeholders();
        let input_schema = input_schema(operation_value, &placeholders)?;
        warn_undeclared_placeholders(&id, &input_schema, &placeholders, &mut warnings);
        configured.input_schema = input_schema.clone();
        let mut invocation = serde_json::to_value(&configured)?;
        if let Some(invocation) = invocation.as_object_mut() {
            invocation.remove("id");
            invocation.remove("input_schema");
            for field in ["timeout_ms", "max_stdout_bytes", "max_stderr_bytes"] {
                if invocation[field].is_null() {
                    invocation.remove(field);
                }
            }
        }
        let mut extra = Extra::new();
        extra.insert("invocation".to_string(), json!({"cli": invocation}));
        operations.push(OperationProfile {
            id,
            description: optional_string(operation_value, "description")?,
            input_schema,
            output_shape: None,
            declared_output_schema: operation_value.get("declared_output_schema").cloned(),
            effects,
            cache: CachePolicy::default(),
            pagination: None,
            source_state: operation_value
                .get("source_state")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?,
            extra,
        });
        cli_operations.push(configured);
    }

    Ok(PreparedDiscovery {
        profile: SourceProfile {
            schema: SOURCE_PROFILE_SCHEMA.to_string(),
            id: source_id.to_string(),
            kind: prog_core::SourceKind::Cli,
            revision: 1,
            description: optional_string(seed, "description")?,
            operations,
            auth: Vec::new(),
            cache: CachePolicy::default(),
            trust: trust.clone(),
            effect_defaults: EffectSet::default(),
            redaction: prog_core::RedactionConfig::default(),
            disclosure_budget: None,
            extra: adapter_seed_extra(
                "cli",
                seed,
                json!({"cli": {
                    "timeout_ms": timeout_ms,
                    "max_stdout_bytes": max_stdout_bytes,
                    "max_stderr_bytes": max_stderr_bytes
                }}),
            ),
        },
        probe: Some(ProbeSource::Cli(CliSource {
            id: source_id.to_string(),
            timeout_ms,
            max_stdout_bytes,
            max_stderr_bytes,
            trust,
            operations: cli_operations,
        })),
        warnings,
        effects_assumed,
    })
}

/// The limit fields present on a seed object, each checked to be usable.
fn seed_limits(value: &Value, fields: &[&str]) -> Result<Map<String, Value>> {
    let mut limits = Map::new();
    for field in fields {
        if let Some(limit) = value.get(*field) {
            limits.insert((*field).to_string(), limit.clone());
        }
        operation_limit::<u64>(&limits, field)?;
    }
    Ok(limits)
}

fn warn_undeclared_placeholders(
    operation: &str,
    schema: &Value,
    placeholders: &BTreeSet<String>,
    warnings: &mut Vec<String>,
) {
    let undeclared = undeclared_placeholders(schema, placeholders);
    if !undeclared.is_empty() {
        warnings.push(format!(
            "operation '{operation}' uses {} in a template but does not declare it as an argument; calls cannot supply it",
            undeclared
                .iter()
                .map(|name| format!("{{{name}}}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
}

async fn prepare_mcp_seed(source_id: &str, mut seed: Value) -> Result<PreparedDiscovery> {
    seed_limits(
        &seed,
        &[
            "timeout_ms",
            "max_content_bytes",
            "max_stderr_bytes",
            "max_schema_depth",
            "max_message_bytes",
        ],
    )?;
    let auth = auth_refs(&seed)?;
    let object = seed.as_object_mut().ok_or_else(|| CoreError::BadArgs {
        operation: "discover".to_string(),
        reason: "MCP seed must be a JSON object".to_string(),
    })?;
    object.insert("id".to_string(), json!(source_id));
    object.insert("auth".to_string(), serde_json::to_value(auth)?);
    let source: McpSource = serde_json::from_value(seed).map_err(|error| CoreError::BadArgs {
        operation: "discover".to_string(),
        reason: format!("MCP seed is malformed: {error}"),
    })?;
    let discovery = source.discover().await?;
    let mut profile = discovery.profile;
    let mut adapter = json!({
        "timeout_ms": source.timeout_ms,
        "max_content_bytes": source.max_content_bytes,
        "max_stderr_bytes": source.max_stderr_bytes,
        "max_schema_depth": source.max_schema_depth,
        "max_message_bytes": source.max_message_bytes
    });
    let endpoint = match &source.url {
        Some(url) => json!({"url": url, "default_headers": source.default_headers}),
        None => json!({"command": source.command, "args": source.args, "env": source.env}),
    };
    if let (Some(adapter), Value::Object(endpoint)) = (adapter.as_object_mut(), endpoint) {
        adapter.extend(endpoint);
    }
    profile
        .extra
        .insert("adapter".to_string(), json!({"mcp": adapter}));
    Ok(PreparedDiscovery {
        profile,
        probe: Some(ProbeSource::Mcp(source)),
        warnings: discovery.warnings,
        effects_assumed: Vec::new(),
    })
}

pub(crate) fn profile_operation<'a>(
    profile: &'a SourceProfile,
    operation: &str,
) -> Result<&'a OperationProfile> {
    profile
        .operations
        .iter()
        .find(|candidate| candidate.id == operation)
        .ok_or_else(|| CoreError::UnknownOperation {
            source_id: profile.id.clone(),
            operation: operation.to_string(),
        })
}

async fn probe_profile(
    profile: &mut SourceProfile,
    probe: &ProbeSource,
    warnings: &mut Vec<String>,
    operations_probed: &mut usize,
    shapes_learned: &mut usize,
) {
    for index in 0..profile.operations.len() {
        let operation = &profile.operations[index];
        // Discovery now evaluates the EFFECTIVE effect set: under default
        // trust a *proven* read-only op is probeable (its confirmation is
        // relaxed); flipping trust.auto_upgrade=false re-gates it and the I6
        // skip fires (strict-when-disabled).
        if let Err(error) = check_discovery(operation, &profile.trust) {
            warnings.push(format!("I6: skipped probe for '{}': {error}", operation.id));
            continue;
        }
        let unknown = arguments_without_examples(&operation.input_schema);
        if !unknown.is_empty() {
            warnings.push(format!(
                "skipped probe for '{}': no example value for required argument(s) {}",
                operation.id,
                unknown.join(", ")
            ));
            continue;
        }
        let args = example_args(&operation.input_schema);
        let result = match probe {
            ProbeSource::Http(source) => source
                .execute_with_env(&operation.id, &args, &|name| std::env::var(name).ok())
                .await
                .map(|result| (result.data, result.received_error)),
            ProbeSource::Cli(source) => source
                .execute(&operation.id, &args)
                .await
                .map(|result| (result.data, result.received_error)),
            ProbeSource::Mcp(source) => {
                let mcp_invocation = operation
                    .extra
                    .get("invocation")
                    .and_then(|value| value.get("mcp"))
                    .and_then(Value::as_object);
                if mcp_invocation
                    .and_then(|value| value.get("kind"))
                    .and_then(Value::as_str)
                    == Some("tool")
                    && let Some(tool_name) = mcp_invocation
                        .and_then(|value| value.get("name"))
                        .and_then(Value::as_str)
                {
                    source
                        .call_tool(tool_name, &args)
                        .await
                        .map(|result| (result.data, result.received_error))
                } else {
                    warnings.push(format!(
                        "I6: skipped probe for '{}' because no MCP tool invocation was derivable",
                        operation.id
                    ));
                    continue;
                }
            }
        };

        match result {
            // An error body says nothing about what a successful call returns.
            Ok((_, true)) => {
                *operations_probed += 1;
                warnings.push(format!(
                    "probe for '{}' returned an error result; no output shape was learned",
                    operation.id
                ));
            }
            Ok((data, false)) => {
                *operations_probed += 1;
                *shapes_learned += 1;
                learn_from_probe(&mut profile.operations[index], &args, &data);
            }
            Err(error) => warnings.push(format!("probe for '{}' failed: {}", operation.id, error)),
        }
    }
}

fn learn_from_probe(operation: &mut OperationProfile, args: &Value, data: &Value) {
    let redacted = RawPayload::new(data.clone()).redact(&RedactionPolicy::default());
    let redacted = redacted.payload;
    let observed = infer(redacted.as_value());
    operation.output_shape = Some(match &operation.output_shape {
        Some(current) => join(current, &observed),
        None => observed,
    });
    // Infer the pagination shape from the probe response body and record it as
    // a capability hint on the operation (discover never auto-fetches, per I6).
    // `call` reads live hints first and falls back to this stored hint.
    if operation.pagination.is_none()
        && let Some(hint) = prog_core::extract_pagination_hints(redacted.as_value(), None)
    {
        operation.pagination = Some(hint);
    }
    let projection = project(redacted.as_value(), &PreviewPolicy::default(), "");
    let redacted_args = redacted_profile_args(operation, args);
    let examples = operation
        .extra
        .entry("examples".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(examples) = examples {
        examples.push(json!({
            "args": redacted_args,
            "projection": projection
        }));
    }
}

pub(crate) async fn discover_source(store: &Store, args: &DiscoverArgs) -> Result<DiscoverReport> {
    if let Some(format) = args.import {
        return discover_from_import(store, args, format).await;
    }
    if args.base_url.is_some() || args.command_base.is_some() {
        return Err(CoreError::BadArgs {
            operation: "discover".to_string(),
            reason: "--base-url and --command-base apply only with --import; a seed names its own server or command".to_string(),
        });
    }
    let seed = read_seed(&args.seed)?;
    discover_from_seed(store, &args.source_id, args.kind, seed, args.probe).await
}

async fn discover_from_import(
    store: &Store,
    args: &DiscoverArgs,
    format: ImportFormat,
) -> Result<DiscoverReport> {
    let raw = read_import_raw(&args.seed)?;
    let ctx = ImportContext {
        max_schema_depth: args.max_schema_depth,
        ..ImportContext::default()
    };
    let (profile, report, import_format) = import_profile_from_raw(args, format, &raw, ctx)?;
    let expected = core_kind(args.kind);
    if profile.kind != expected {
        return Err(CoreError::BadArgs {
            operation: "discover --import".to_string(),
            reason: format!(
                "--kind {:?} does not match imported profile kind {:?}",
                expected, profile.kind
            ),
        });
    }
    let mut warnings = report.warnings.clone();
    warnings.extend(
        report
            .errors
            .iter()
            .map(|error| format!("import warning: {error}")),
    );
    if args.probe {
        warnings.push(
            "probe is skipped for imported profiles; import never executes upstream calls"
                .to_string(),
        );
    }
    let source_id = args.source_id.clone();
    let profile = store.try_update_profile(&source_id, |current| {
        merge_profiles(current, profile, &BTreeSet::new(), &mut warnings)
    })?;
    Ok(DiscoverReport {
        schema: DISCLOSURE_SCHEMA,
        source_id,
        kind: profile.kind,
        profile_revision: profile.revision,
        operations_found: report.operations_imported,
        operations_probed: 0,
        shapes_learned: 0,
        import_format: Some(import_format.to_string()),
        schemas_imported: report.schemas_imported,
        examples_inferred: 0,
        warnings,
        effects_assumed: Vec::new(),
    })
}

pub(crate) async fn discover_from_seed(
    store: &Store,
    source_id: &str,
    kind: SourceKind,
    seed: Value,
    probe: bool,
) -> Result<DiscoverReport> {
    validate_seed_kind(kind, &seed)?;
    let declared = declared_fields(&seed);
    store.release()?;
    // An MCP seed starts its server here.
    let mut prepared = until_interrupted(prepare_discovery(source_id, kind, seed)).await?;
    // A profile that would be refused is not probed.
    merge_profiles(
        store.read_profile(source_id)?,
        prepared.profile.clone(),
        &declared,
        &mut Vec::new(),
    )?;
    let operations_found = prepared.profile.operations.len();
    let mut operations_probed = 0usize;
    let mut shapes_learned = 0usize;

    if probe {
        let probe = prepared.probe.take();
        if let Some(probe) = &probe {
            until_interrupted(async {
                probe_profile(
                    &mut prepared.profile,
                    probe,
                    &mut prepared.warnings,
                    &mut operations_probed,
                    &mut shapes_learned,
                )
                .await;
                Ok(())
            })
            .await?;
        } else {
            prepared.warnings.push(
                "probe requested, but this seed cannot be executed by the V1 probe path"
                    .to_string(),
            );
        }
    }

    let mut warnings = prepared.warnings;
    let profile = store.try_update_profile(source_id, |current| {
        merge_profiles(current, prepared.profile, &declared, &mut warnings)
    })?;

    Ok(DiscoverReport {
        schema: DISCLOSURE_SCHEMA,
        source_id: source_id.to_string(),
        kind: profile.kind,
        profile_revision: profile.revision,
        operations_found,
        operations_probed,
        shapes_learned,
        import_format: None,
        schemas_imported: 0,
        examples_inferred: 0,
        warnings,
        effects_assumed: prepared.effects_assumed,
    })
}
