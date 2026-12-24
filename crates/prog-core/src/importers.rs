//! Source profile importers for external schema formats.
//!
//! Importers preserve declared schemas as priors and keep observed shapes
//! separate, so later calls can refine profiles monotonically.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{
    contracts::{
        CachePolicy, EffectSet, OperationProfile, SourceKind, SourceProfile, TrustSettings,
    },
    error::{CoreError, Result},
    policy::{EvidenceGrade, stamp_evidence_grade},
};

mod openapi;
mod schema;

pub use openapi::import_openapi;
use schema::SchemaCopier;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_BYTES: usize = 1024 * 1024;
const MAX_WARNINGS: usize = 32;

/// Import context configuration.
#[derive(Debug, Clone)]
pub struct ImportContext {
    /// Whether to import all operations or only read-only ones.
    pub read_only_only: bool,
    /// Maximum depth retained while copying declared schemas.
    pub max_schema_depth: usize,
    /// Server for every operation, instead of the ones a document names.
    pub base_url: Option<String>,
}

impl Default for ImportContext {
    fn default() -> Self {
        Self {
            read_only_only: false,
            max_schema_depth: 10,
            base_url: None,
        }
    }
}

/// Import result with metadata.
#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    pub schema: String,
    pub source_id: String,
    pub kind: SourceKind,
    pub operations_imported: usize,
    pub schemas_imported: usize,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

/// Import a JSON Schema document. It describes a result and nothing that could
/// produce one, so the operation has no invocation: the caller adds one, or
/// reports that the operation is schema-only.
pub fn import_json_schema(
    source_id: String,
    schema: &Value,
    ctx: &ImportContext,
) -> Result<(SourceProfile, ImportReport)> {
    let mut warnings = Warnings::default();
    let declared_output_schema =
        SchemaCopier::new(schema, ctx.max_schema_depth).copy(schema, &mut warnings);
    let operation_id = format!("{}_get", sanitize_id(&source_id));
    let operation = OperationProfile {
        id: operation_id,
        description: schema
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        output_shape: None,
        declared_output_schema: Some(declared_output_schema),
        effects: {
            // The synthesized op is read-only by INFERENCE from the JSON Schema
            // shape, not by an explicit descriptor declaration, so it is graded
            // Assumed. Assumed evidence NEVER relaxes confirmation (hard fence),
            // and the op is stored gated regardless of trust.auto_upgrade.
            let mut effects = EffectSet {
                read_only: true,
                mutating: false,
                network: false,
                shell: false,
                sensitive: false,
                cacheable: true,
                requires_confirmation: true,
                extra: Map::new(),
            };
            stamp_evidence_grade(&mut effects, EvidenceGrade::Assumed);
            effects
        },
        cache: CachePolicy {
            enabled: true,
            ttl_seconds: Some(3600),
            refresh_after_seconds: None,
            extra: Map::new(),
        },
        pagination: None,
        source_state: None,
        extra: schema_prior("json_schema", false),
    };

    let profile = SourceProfile {
        schema: crate::contracts::SOURCE_PROFILE_SCHEMA.to_string(),
        id: source_id.clone(),
        kind: SourceKind::Http,
        revision: 1,
        description: schema
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| schema.get("description").and_then(Value::as_str))
            .map(str::to_string),
        operations: vec![operation],
        auth: Vec::new(),
        cache: CachePolicy::default(),
        trust: TrustSettings::default(),
        effect_defaults: EffectSet::default(),
        redaction: crate::redaction::RedactionConfig::default(),
        disclosure_budget: None,
        extra: {
            let mut extra = Map::new();
            extra.insert("import_source".to_string(), json!("json_schema"));
            extra
        },
    };

    Ok((
        profile,
        ImportReport {
            schema: crate::contracts::DISCLOSURE_SCHEMA.to_string(),
            source_id,
            kind: SourceKind::Http,
            operations_imported: 1,
            schemas_imported: 1,
            warnings: warnings.finish(),
            errors: Vec::new(),
        },
    ))
}

/// Parse CLI help text into operations with fail-closed effects.
pub fn import_cli_help(
    source_id: String,
    help_text: &str,
    command_base: &str,
    _ctx: &ImportContext,
) -> Result<(SourceProfile, ImportReport)> {
    let (command, base_args) = split_command_base(command_base)?;
    let mut warnings = vec![
        "CLI help import is conservative: operations are confirmation-gated and not marked read-only"
            .to_string(),
    ];
    let mut operations = Vec::new();
    let mut seen_ids = BTreeSet::new();

    for subcommand in parse_cli_subcommands(help_text) {
        operations.push(cli_operation(
            &mut seen_ids,
            &source_id,
            &command,
            base_args.iter().chain([&subcommand]).cloned().collect(),
            Some(format!("CLI subcommand: {subcommand}")),
        ));
    }

    if operations.is_empty() {
        warnings
            .push("no unambiguous subcommands detected; imported base command only".to_string());
        operations.push(cli_operation(
            &mut seen_ids,
            &source_id,
            &command,
            base_args,
            Some(format!("Execute CLI: {command_base}")),
        ));
    }

    let operations_imported = operations.len();
    let profile = SourceProfile {
        schema: crate::contracts::SOURCE_PROFILE_SCHEMA.to_string(),
        id: source_id.clone(),
        kind: SourceKind::Cli,
        revision: 1,
        description: Some(format!("CLI help import: {command_base}")),
        operations,
        auth: Vec::new(),
        cache: CachePolicy::default(),
        trust: TrustSettings {
            allow_shell: false,
            allow_network: false,
            auto_upgrade: true,
            extra: Map::new(),
        },
        effect_defaults: EffectSet::default(),
        redaction: crate::redaction::RedactionConfig::default(),
        disclosure_budget: None,
        extra: {
            let mut extra = Map::new();
            extra.insert("import_source".to_string(), json!("cli_help"));
            extra.insert("cli_base".to_string(), json!(command_base));
            extra.insert(
                "adapter".to_string(),
                json!({"cli": {
                    "timeout_ms": DEFAULT_TIMEOUT_MS,
                    "max_stdout_bytes": DEFAULT_MAX_BYTES,
                    "max_stderr_bytes": DEFAULT_MAX_BYTES
                }}),
            );
            extra
        },
    };

    Ok((
        profile,
        ImportReport {
            schema: crate::contracts::DISCLOSURE_SCHEMA.to_string(),
            source_id,
            kind: SourceKind::Cli,
            operations_imported,
            schemas_imported: 0,
            warnings,
            errors: Vec::new(),
        },
    ))
}

fn cli_operation(
    seen_ids: &mut BTreeSet<String>,
    source_id: &str,
    command: &str,
    args: Vec<String>,
    description: Option<String>,
) -> OperationProfile {
    let name = args.last().map_or("run", String::as_str);
    // `sync-all` and `sync:all` are different commands with one spelling here.
    let id = unique_operation_id(format!("{source_id}_{name}"), seen_ids);
    let mut extra = Map::new();
    extra.insert(
        "invocation".to_string(),
        json!({"cli": {
            "command": command,
            "args": args,
            "env": {},
            "working_dir": null,
            "shell": false,
            "sensitive_args": []
        }}),
    );
    extra.insert("import_source".to_string(), json!("cli_help"));

    OperationProfile {
        id,
        description,
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        output_shape: None,
        declared_output_schema: None,
        effects: {
            // CLI help text is ambiguous: "list" could mutate, so parsed
            // commands are graded Unproven and stay confirmation-gated.
            let mut effects = EffectSet {
                read_only: false,
                mutating: true,
                network: false,
                shell: false,
                sensitive: false,
                cacheable: false,
                requires_confirmation: true,
                extra: Map::new(),
            };
            stamp_evidence_grade(&mut effects, EvidenceGrade::Unproven);
            effects
        },
        cache: CachePolicy::default(),
        pagination: None,
        source_state: None,
        extra,
    }
}

fn parse_cli_subcommands(help_text: &str) -> Vec<String> {
    let mut in_commands = false;
    let mut subcommands = BTreeSet::new();
    for raw in help_text.lines() {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "commands:" | "subcommands:" | "available commands:"
        ) {
            in_commands = true;
            continue;
        }
        if in_commands
            && (lower.ends_with(':') || lower.starts_with("options") || lower.starts_with("flags"))
        {
            in_commands = false;
        }
        if !in_commands || trimmed.is_empty() || trimmed.starts_with('-') {
            continue;
        }
        let leading_spaces = raw.len().saturating_sub(raw.trim_start().len());
        if leading_spaces < 2 {
            continue;
        }
        let Some(token) = trimmed.split_whitespace().next() else {
            continue;
        };
        let token = token.trim_matches(',');
        if is_safe_cli_token(token) {
            subcommands.insert(token.to_string());
        }
    }
    subcommands.into_iter().collect()
}

fn split_command_base(command_base: &str) -> Result<(String, Vec<String>)> {
    let mut parts = command_base.split_whitespace();
    let command = parts
        .next()
        .ok_or_else(|| import_error("cli_help", "command base must not be empty"))?
        .to_string();
    Ok((command, parts.map(str::to_string).collect()))
}

fn is_safe_cli_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 64
        && !token.starts_with('-')
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':'))
}

/// True for text usable as an argument name in a request template. OpenAPI
/// parameter names such as `filter[status]` and `X-Request-ID` qualify; JSON
/// fragments do not.
pub fn is_template_argument_name(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(|ch| {
            ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '{' | '}' | '"' | '\'' | '`' | ',' | '\\')
        })
}

fn schema_prior(source: &str, present: bool) -> Map<String, Value> {
    let mut extra = Map::new();
    extra.insert("import_source".to_string(), json!(source));
    extra.insert(
        "schema_prior".to_string(),
        json!({"source": source, "present": present, "observed": false}),
    );
    extra
}

fn unique_operation_id(raw: String, seen_ids: &mut BTreeSet<String>) -> String {
    let base = sanitize_id(&raw);
    if seen_ids.insert(base.clone()) {
        return base;
    }
    for suffix in 2usize.. {
        let candidate = format!("{base}_{suffix}");
        if seen_ids.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded suffix search must eventually find a unique id")
}

fn sanitize_id(raw: &str) -> String {
    let mut output = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    while output.contains("__") {
        output = output.replace("__", "_");
    }
    let output = output.trim_matches('_').to_string();
    if output.is_empty() {
        "operation".to_string()
    } else {
        output
    }
}

fn env_key(raw: &str) -> String {
    sanitize_id(raw).to_ascii_uppercase()
}

fn object<'a>(value: &'a Value, format: &str, field: &str) -> Result<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| import_error(format, format!("{field} must be an object")))
}

fn required_str<'a>(map: &'a Map<String, Value>, field: &str, context: &str) -> Result<&'a str> {
    map.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| import_error("openapi", format!("{context}.{field} must be a string")))
}

fn import_error(format: impl Into<String>, reason: impl Into<String>) -> CoreError {
    CoreError::ImportError {
        format: format.into(),
        reason: reason.into(),
    }
}

/// Distinct warnings in order. A large document can repeat one problem in
/// every operation, so the list is bounded, and says so when it is cut.
#[derive(Debug, Default)]
struct Warnings {
    shown: Vec<String>,
    hidden: BTreeSet<String>,
}

impl Warnings {
    fn push(&mut self, warning: String) {
        if self.shown.contains(&warning) {
            return;
        }
        if self.shown.len() < MAX_WARNINGS {
            self.shown.push(warning);
        } else {
            self.hidden.insert(warning);
        }
    }

    fn finish(self) -> Vec<String> {
        let mut warnings = self.shown;
        if !self.hidden.is_empty() {
            warnings.push(format!("{} more import warnings", self.hidden.len()));
        }
        warnings
    }
}
