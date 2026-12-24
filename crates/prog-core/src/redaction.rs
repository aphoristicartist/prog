mod exempt;
mod scan;

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use self::{
    exempt::names_a_location,
    scan::{Layer, SecretNames, TEXT_MARKER, TextSecretRange, VALUE_MARKER, secret_ranges},
};
use crate::{CoreError, Extra, Result, VerificationObligation, VerificationOperation};

/// Protect descriptive metadata, and reject sensitive identity/operation data
/// rather than silently changing the meaning of an immutable declaration.
pub(crate) fn redact_obligation(
    obligation: &VerificationObligation,
) -> Result<VerificationObligation> {
    let mut safe = obligation.clone();
    safe.intended_check = redact_metadata_text(&safe.intended_check);
    for (field, value) in [
        ("id", Some(safe.id.as_str())),
        ("session_id", Some(safe.session_id.as_str())),
        ("required_scope", Some(safe.required_scope.as_str())),
        ("comparison_family", safe.comparison_family.as_deref()),
        (
            "origin_observation_id",
            safe.origin_observation_id.as_deref(),
        ),
        (
            "expected_absent_fingerprint",
            safe.expected_absent_fingerprint.as_deref(),
        ),
        (
            "evidence_observation_id",
            safe.evidence_observation_id.as_deref(),
        ),
        ("created_at", Some(safe.created_at.as_str())),
    ] {
        if let Some(value) = value {
            require_safe_metadata(field, value)?;
        }
    }
    if let Some(operation) = &safe.expected_operation {
        match operation {
            VerificationOperation::Argv(argv) => require_safe_argv("expected argv", argv)?,
            VerificationOperation::SourceOperation(operation) => {
                require_safe_metadata("source operation", operation)?;
            }
        }
    }
    for action in &mut safe.advisory_actions {
        if let Some(reason) = &mut action.reason {
            *reason = redact_metadata_text(reason);
        }
        if let Some(argv) = &action.argv {
            require_safe_argv("advisory argv", argv)?;
        }
        for value in [
            Some(action.kind.as_str()),
            action.operation.as_deref(),
            action.path.as_deref(),
            action.derived_from.as_deref(),
            action.cwd.as_deref(),
        ]
        .into_iter()
        .flatten()
        .chain(action.does_not_satisfy.iter().map(String::as_str))
        {
            require_safe_metadata("advisory action", value)?;
        }
        action.extra = redact_metadata_extra(&action.extra);
    }
    for field in ["readback_receipt_id", "action_intent_id"] {
        if let Some(value) = safe.extra.get(field).and_then(Value::as_str) {
            require_safe_metadata(field, value)?;
        }
    }
    safe.extra = redact_metadata_extra(&safe.extra);
    Ok(safe)
}

fn redact_metadata_text(text: &str) -> String {
    let (text, _) = redact_sensitive_text(text);
    let (safe, _) = RedactionPolicy::default().apply_persistence(&Value::String(text));
    safe.as_str()
        .expect("redaction of text remains text")
        .to_string()
}

fn redact_metadata_extra(extra: &Extra) -> Extra {
    let (safe, _) = RedactionPolicy::default().apply_persistence(&Value::Object(extra.clone()));
    safe.as_object()
        .expect("redaction of an object remains an object")
        .clone()
}

fn sensitive_metadata_error(field: &str) -> CoreError {
    CoreError::BadArgs {
        operation: "verification obligation".to_string(),
        reason: format!(
            "{field} contains recognized sensitive data; use a secret-free declaration so exact verification semantics are preserved"
        ),
    }
}

fn require_safe_metadata(field: &str, text: &str) -> Result<()> {
    if redact_metadata_text(text) != text {
        return Err(sensitive_metadata_error(field));
    }
    Ok(())
}

fn require_safe_argv(field: &str, argv: &[String]) -> Result<()> {
    for arg in argv {
        // Check standalone flags as well as inline/embedded values. An argv
        // vector must not lose the association between --password and its value.
        let name = arg.split(['=', ':']).next().unwrap_or(arg);
        if name.starts_with('-') && is_sensitive_name(name.trim_start_matches('-')) {
            return Err(sensitive_metadata_error(field));
        }
        require_safe_metadata(field, arg)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct RedactionPolicy {
    #[serde(default)]
    pub rules: Vec<RedactionRule>,
    /// Normalized field names that are never redacted even when they would
    /// match a keyword (e.g. `max_tokens`, `session_timeout`). Wins over any
    /// rule match, so benign fields whose names happen to contain a secret
    /// keyword can be exempted without narrowing the matcher.
    #[serde(default)]
    pub allowlist: Vec<String>,
    /// When true (default), string values are scanned for high-confidence
    /// embedded secret shapes (vendor tokens, Bearer and Basic credentials, PEM
    /// blocks, JWTs, URL passwords, `name=secret` / `name: secret` pairs), so a
    /// secret living under a benign key is still redacted before persistence.
    /// Only the secret is replaced; the text around it stays.
    #[serde(default = "default_true")]
    pub scan_values: bool,
    /// When true, low-confidence value-secret shapes (ambiguous long
    /// base64/JWT-like blobs that are not clearly a known secret shape) are
    /// ALSO redacted. Defaults to false: such shapes are preserved verbatim
    /// and only *flagged* via observation metadata (`value_scan.lossy`), so a
    /// value the scanner is unsure about is never silently mutated. High-
    /// confidence shapes are always redacted regardless of this flag.
    #[serde(default)]
    pub redact_low_confidence_values: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct RedactionRule {
    pub name: String,
    pub class: RedactionClass,
    #[serde(default)]
    pub field_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RedactionClass {
    Persistence,
    Display,
    Expansion,
}

/// Per-source redaction tuning, attached to a `SourceProfile`. Allows callers
/// to widen redaction (extra keywords), narrow it (allowlist), or replace the
/// default keyword set entirely — without code changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct RedactionConfig {
    /// Extra sensitive field names added on top of the defaults. Ignored when
    /// `keywords` is `Some`.
    #[serde(default)]
    pub extra_keywords: Vec<String>,
    /// Field names never redacted, added to the built-in allowlist.
    #[serde(default)]
    pub allowlist: Vec<String>,
    /// Replace the default keyword set entirely when set; `None` keeps the
    /// defaults and merges `extra_keywords`.
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
    /// Scan string values for embedded secret shapes (Bearer, PEM, JWT,
    /// sensitive URL params). Defaults to true.
    #[serde(default = "default_true")]
    pub scan_values: bool,
    /// Also redact low-confidence value-secret shapes (ambiguous long blobs).
    /// Defaults to false (preserve-and-flag via observation metadata).
    #[serde(default)]
    pub redact_low_confidence_values: bool,
    #[serde(default)]
    pub extra: Extra,
}

impl Default for RedactionConfig {
    fn default() -> Self {
        Self {
            extra_keywords: Vec::new(),
            allowlist: Vec::new(),
            keywords: None,
            scan_values: true,
            redact_low_confidence_values: false,
            extra: Extra::new(),
        }
    }
}

impl Default for RedactionPolicy {
    fn default() -> Self {
        Self {
            rules: vec![RedactionRule {
                name: "secret_field".to_string(),
                class: RedactionClass::Persistence,
                field_names: DEFAULT_SECRET_FIELDS
                    .iter()
                    .map(|field| field.to_string())
                    .collect(),
            }],
            allowlist: DEFAULT_ALLOWLIST
                .iter()
                .map(|field| normalize_field(field))
                .collect(),
            scan_values: true,
            redact_low_confidence_values: false,
        }
    }
}

impl RedactionPolicy {
    pub fn apply_persistence(&self, value: &Value) -> (Value, Vec<String>) {
        let detail = self.apply_persistence_detailed(value);
        (detail.value, detail.redacted_paths)
    }

    /// Like [`apply_persistence`](Self::apply_persistence) but also reports the
    /// value-scan outcome: how many high-confidence value-secrets were redacted
    /// and how many low-confidence secret-like shapes were observed (and, unless
    /// `redact_low_confidence_values` is set, preserved verbatim). Pure: no I/O,
    /// no global state (stays a valid Kani target alongside `apply_persistence`).
    pub fn apply_persistence_detailed(&self, value: &Value) -> RedactionDetail {
        let mut redacted_paths = Vec::new();
        let mut low_confidence_paths = Vec::new();
        let mut report = ValueScanReport::ZERO;
        let names = self.secret_names();
        let value = self.apply_persistence_at(
            value,
            "",
            &names,
            &mut redacted_paths,
            &mut low_confidence_paths,
            &mut report,
        );
        RedactionDetail {
            value,
            redacted_paths,
            low_confidence_paths,
            value_scan: report,
        }
    }

    /// Default persistence policy extended with one extra Persistence-class
    /// rule covering `extra` field names (for example, an operation's declared
    /// `sensitive_args`). The default keyword rule is retained, so both
    /// keyword-substring matches and explicitly declared names are redacted.
    pub fn with_extra_persistence_names(extra: &[String]) -> Self {
        let mut policy = Self::default();
        if !extra.is_empty() {
            policy.rules.push(RedactionRule {
                name: "declared_sensitive".to_string(),
                class: RedactionClass::Persistence,
                field_names: extra.to_vec(),
            });
        }
        policy
    }

    /// Build a persistence policy from a per-source `RedactionConfig`. The
    /// built-in allowlist is always applied on top of any caller allowlist so
    /// benign token/session fields stay visible by default.
    pub fn from_config(config: &RedactionConfig) -> Self {
        let field_names: Vec<String> = match &config.keywords {
            Some(keywords) => keywords.clone(),
            None => DEFAULT_SECRET_FIELDS
                .iter()
                .map(|field| field.to_string())
                .chain(config.extra_keywords.iter().cloned())
                .collect(),
        };
        let mut allowlist: Vec<String> = DEFAULT_ALLOWLIST
            .iter()
            .map(|field| normalize_field(field))
            .collect();
        allowlist.extend(config.allowlist.iter().map(|field| normalize_field(field)));
        Self {
            rules: vec![RedactionRule {
                name: "secret_field".to_string(),
                class: RedactionClass::Persistence,
                field_names,
            }],
            allowlist,
            scan_values: config.scan_values,
            redact_low_confidence_values: config.redact_low_confidence_values,
        }
    }

    /// Redact credentials in free text with this policy's names. Returns the
    /// text and the number of redactions, counting markers that were already
    /// there. Idempotent.
    pub fn redact_text(&self, input: &str) -> (String, usize) {
        redact_text_with(&self.secret_names(), input)
    }

    /// [`redact_sensitive_text_fragments`] with this policy's names.
    pub fn redact_text_fragments(&self, fragments: &[&str]) -> (Vec<String>, usize) {
        redact_fragments_with(&self.secret_names(), fragments)
    }

    /// Redact a complete text and return exactly one entry per
    /// [`str::lines`] line, so line numbers keep pointing at the source.
    ///
    /// Use this instead of redacting line by line: a PEM body, a YAML block,
    /// or a value on the line after its name is only recognizable with the
    /// whole text in view. A secret spanning several lines leaves one marker
    /// on each of them.
    pub fn redact_text_lines(&self, input: &str) -> (Vec<String>, usize) {
        let lines: Vec<&str> = input.lines().collect();
        // Keep the separators as fragments of their own, so a marker never
        // swallows a line break.
        let mut fragments = Vec::with_capacity(lines.len() * 2);
        let mut offset = 0;
        for line in &lines {
            fragments.push(*line);
            let end = offset + line.len();
            let rest = &input[end..];
            let separator = if rest.starts_with("\r\n") {
                2
            } else {
                rest.len().min(1)
            };
            fragments.push(&rest[..separator]);
            offset = end + separator;
        }
        let (redacted, count) = self.redact_text_fragments(&fragments);
        (redacted.into_iter().step_by(2).collect(), count)
    }

    /// Redact credentials in a command's argument vector, keeping its length.
    /// The value of a sensitive flag (`--token …`, `--token=…`) becomes
    /// `[REDACTED:run_arg_secret]`; every other argument is redacted as text.
    pub fn redact_argv(&self, argv: &[String]) -> Vec<String> {
        const MARKER: &str = "[REDACTED:run_arg_secret]";
        let names = self.secret_names();
        let program = argv.first().map_or("", |program| {
            program.rsplit(['/', '\\']).next().unwrap_or(program)
        });
        let mut previous = "";
        let mut redact_next = false;
        argv.iter()
            .map(|arg| {
                let flag = std::mem::replace(&mut previous, arg);
                if std::mem::take(&mut redact_next) {
                    return MARKER.to_string();
                }
                if arg.starts_with('-')
                    && !arg.contains(['=', ':'])
                    && names.is_sensitive(arg)
                    && !names_a_location(arg)
                {
                    redact_next = true;
                    return arg.clone();
                }
                if let Some((at, _)) = arg.char_indices().find(|(_, ch)| matches!(ch, '=' | ':')) {
                    let (name, value) = (&arg[..at], &arg[at + 1..]);
                    // `session::case` is a path and `token==x` a comparison.
                    if !value.is_empty()
                        && !value.starts_with(['=', ':'])
                        && !name.contains(['/', '?', '&', ' ', '\n'])
                        && names.is_sensitive(name)
                        && !(name.starts_with('-') && names_a_location(name))
                    {
                        return format!("{name}{}{MARKER}", &arg[at..=at]);
                    }
                }
                if matches!(flag, "-u" | "-U" | "--user" | "--proxy-user")
                    && let Some((user, password)) = arg.split_once(':')
                    && scan::is_user_password(program, user, password)
                {
                    return format!("{user}:{MARKER}");
                }
                redact_text_with(&names, arg).0
            })
            .collect()
    }

    /// Names that mark a neighboring value as secret inside text: the built-in
    /// keywords plus every configured persistence name, minus the allowlist.
    /// A profile that replaces the field keywords does not switch off the
    /// built-in names inside strings.
    fn secret_names(&self) -> SecretNames {
        let is_default = |name: &String| {
            DEFAULT_SECRET_FIELDS
                .iter()
                .any(|field| normalize_field(field) == *name)
        };
        SecretNames {
            defaults: DEFAULT_SECRET_FIELDS
                .iter()
                .map(|field| normalize_field(field))
                .collect(),
            extra: self
                .rules
                .iter()
                .filter(|rule| rule.class == RedactionClass::Persistence)
                .flat_map(|rule| &rule.field_names)
                .map(|name| normalize_field(name))
                .filter(|name| !name.is_empty() && !is_default(name))
                .collect(),
            allowlist: self
                .allowlist
                .iter()
                .map(|name| normalize_field(name))
                .collect(),
        }
    }

    fn apply_persistence_at(
        &self,
        value: &Value,
        path: &str,
        names: &SecretNames,
        redacted_paths: &mut Vec<String>,
        low_confidence_paths: &mut Vec<String>,
        report: &mut ValueScanReport,
    ) -> Value {
        match value {
            Value::Array(items) => {
                let key_lines = if self.scan_values {
                    scan::pem_items(items)
                } else {
                    Vec::new()
                };
                let items = items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let item_path = push_path(path, &index.to_string());
                        // `["--token", "…"]`: an argument vector as data.
                        if key_lines.binary_search(&index).is_ok()
                            || self.scan_values
                                && index > 0
                                && is_flag_value(&items[index - 1], item, names)
                        {
                            redacted_paths.push(item_path);
                            report.high_confidence_redactions += 1;
                            return Value::String(VALUE_MARKER.to_string());
                        }
                        self.apply_persistence_at(
                            item,
                            &item_path,
                            names,
                            redacted_paths,
                            low_confidence_paths,
                            report,
                        )
                    })
                    .collect();
                Value::Array(items)
            }
            Value::Object(map) => {
                let mut output = Map::new();
                let holds_named_secret = self.scan_values && is_named_secret_entry(map, names);
                for (key, child) in map {
                    // A map keyed by a credential (`{"ghp_…": 1}`) leaks it
                    // through the key, and through any reported path.
                    let (key, key_is_secret) = if self.scan_values {
                        redact_object_key(key, names, &output)
                    } else {
                        (key.clone(), false)
                    };
                    let child_path = push_path(path, &key);
                    if key_is_secret {
                        redacted_paths.push(child_path.clone());
                        report.high_confidence_redactions += 1;
                    }
                    let redacted = if let Some(rule) = self.persistence_rule_for_field(&key) {
                        redacted_paths.push(child_path);
                        Value::String(format!("[REDACTED:{}]", rule.name))
                    } else if holds_named_secret && key == "value"
                        || self.scan_values && is_named_storage_key(&key, child)
                    {
                        redacted_paths.push(child_path);
                        report.high_confidence_redactions += 1;
                        Value::String(VALUE_MARKER.to_string())
                    } else {
                        self.apply_persistence_at(
                            child,
                            &child_path,
                            names,
                            redacted_paths,
                            low_confidence_paths,
                            report,
                        )
                    };
                    output.insert(key, redacted);
                }
                Value::Object(output)
            }
            Value::String(text) if self.scan_values => {
                let (redacted, found) = redact_value_string(text, names);
                if found > 0 {
                    redacted_paths.push(path.to_string());
                    report.high_confidence_redactions =
                        report.high_confidence_redactions.saturating_add(found);
                }
                if !contains_ambiguous_long_blob(&redacted) {
                    return Value::String(redacted);
                }
                report.low_confidence_observations += 1;
                low_confidence_paths.push(path.to_string());
                if self.redact_low_confidence_values {
                    if found == 0 {
                        redacted_paths.push(path.to_string());
                    }
                    Value::String("[REDACTED:value_secret_low_confidence]".to_string())
                } else {
                    // Preserve verbatim: only observed, never silently mutated
                    // without the explicit `redact_low_confidence_values` flag.
                    Value::String(redacted)
                }
            }
            scalar => scalar.clone(),
        }
    }

    fn persistence_rule_for_field(&self, field: &str) -> Option<&RedactionRule> {
        // The marker's own words ("secret") must not make a redacted key match.
        let normalized = normalize_field(&scan::strip_markers(field));
        if self.is_allowlisted(&normalized) {
            return None;
        }
        self.rules.iter().find(|rule| {
            rule.class == RedactionClass::Persistence
                && rule
                    .field_names
                    .iter()
                    .any(|candidate| field_matches_keyword(&normalized, candidate))
        })
    }

    fn is_allowlisted(&self, normalized_field: &str) -> bool {
        self.allowlist
            .iter()
            .any(|allowed| normalize_field(allowed) == normalized_field)
    }
}

const DEFAULT_SECRET_FIELDS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "credential",
    "private_key",
    "session",
    "cookie",
    "bearer",
    "pwd",
    "access_key",
    "signing_key",
];

/// Benign field names that would otherwise match a default keyword. Compared
/// in normalized (separator-stripped, lowercased) form, so a single entry such
/// as `max_tokens` also exempts `maxTokens`, `MAX_TOKENS`, and `max-tokens`.
const DEFAULT_ALLOWLIST: &[&str] = &[
    "max_tokens",
    "total_tokens",
    "token_count",
    "tokenizer",
    "tokenization",
    "session_timeout",
    "session_count",
    "cookie_consent",
    "secretary",
    "secretary_email",
];

fn normalize_field(field: &str) -> String {
    field
        .chars()
        .filter(|ch| *ch != '-' && *ch != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// A field is sensitive when a configured keyword appears as a substring of
/// its normalized form. Substring matching is intentionally conservative:
/// over-redaction is safe, under-redaction leaks. Compound names like
/// `access_token`, `client_secret`, `refresh_token`, and `x_api_key` are
/// therefore caught by the default keywords `token`, `secret`, and `apikey`.
/// Benign collisions (e.g. `max_tokens`, `session_timeout`) are handled by the
/// allowlist rather than by narrowing the matcher, so a compound-within-a-
/// segment name like `mytoken_field` is still redacted.
fn field_matches_keyword(normalized_field: &str, candidate: &str) -> bool {
    let candidate = normalize_field(candidate);
    !candidate.is_empty() && normalized_field.contains(&candidate)
}

/// True when `name` looks secret-bearing: any default secret keyword appears
/// as a substring of the normalized name, unless the name is in the built-in
/// allowlist. Adapters use this to decide which argv elements and flag values
/// to redact. Conservative by design.
pub fn is_sensitive_name(name: &str) -> bool {
    let normalized = normalize_field(name);
    if DEFAULT_ALLOWLIST
        .iter()
        .any(|allowed| normalize_field(allowed) == normalized)
    {
        return false;
    }
    DEFAULT_SECRET_FIELDS
        .iter()
        .any(|keyword| field_matches_keyword(&normalized, keyword))
}

/// Redact credentials in free text using the built-in names. Prefer
/// [`RedactionPolicy::redact_text`] where a configured policy is available.
pub fn redact_sensitive_text(input: &str) -> (String, usize) {
    redact_text_with(&DEFAULT_NAMES, input)
}

/// Redact fragments of one logical stream using the whole stream as context.
/// A secret crossing fragment boundaries is replaced with an explicit marker
/// in each affected fragment. Benign bytes and fragment order are preserved.
pub fn redact_sensitive_text_fragments(fragments: &[&str]) -> (Vec<String>, usize) {
    redact_fragments_with(&DEFAULT_NAMES, fragments)
}

static DEFAULT_NAMES: LazyLock<SecretNames> =
    LazyLock::new(|| RedactionPolicy::default().secret_names());

fn redact_text_with(names: &SecretNames, input: &str) -> (String, usize) {
    let (mut fragments, redactions) = redact_fragments_with(names, &[input]);
    (fragments.remove(0), redactions)
}

fn redact_fragments_with(names: &SecretNames, fragments: &[&str]) -> (Vec<String>, usize) {
    let (redacted, found, evidence) =
        redact_until_stable(names, Layer::Text, TEXT_MARKER, fragments);
    (redacted, found + evidence)
}

/// More rounds than any real text needs.
const MAX_ROUNDS: usize = 8;

/// Redact, then scan the result again until nothing new is found. Replacing a
/// secret changes the text around it, so a second scan can see a pair the
/// first one could not. Stopping only at a fixed point makes redaction
/// idempotent (I4) by construction. Every round removes unredacted bytes, so
/// this ends; text without a secret is scanned once, and other text twice.
///
/// Text built so that each round uncovers one more secret would take a round
/// per secret. After [`MAX_ROUNDS`] everything from the first new one is
/// redacted at once.
///
/// Returns the fragments, the number of secrets replaced, and the number of
/// markers that were already present.
fn redact_until_stable(
    names: &SecretNames,
    layer: Layer,
    marker: &str,
    fragments: &[&str],
) -> (Vec<String>, usize, usize) {
    let mut input = fragments.concat();
    let mut ranges = secret_ranges(&input, names, layer);
    let evidence = ranges.iter().filter(|range| range.evidence).count();
    let mut redacted: Vec<String> = fragments.iter().map(ToString::to_string).collect();
    let mut found = 0;
    for round in 1.. {
        let new = ranges.iter().filter(|range| !range.evidence).count();
        if new == 0 {
            break;
        }
        if round > MAX_ROUNDS
            && let Some(first) = ranges.iter().position(|range| !range.evidence)
        {
            ranges.truncate(first + 1);
            ranges[first].value_end = input.len();
        }
        found += new;
        let borrowed: Vec<&str> = redacted.iter().map(String::as_str).collect();
        redacted = replace_ranges(&input, &borrowed, &ranges, marker);
        input = redacted.concat();
        ranges = secret_ranges(&input, names, layer);
    }
    (redacted, found, evidence)
}

/// Replace `ranges` of `input` with `marker`, fragment by fragment. `input` is
/// the concatenation of `fragments`.
fn replace_ranges(
    input: &str,
    fragments: &[&str],
    ranges: &[TextSecretRange],
    marker: &str,
) -> Vec<String> {
    let mut offset = 0;
    let mut next_range = 0;
    fragments
        .iter()
        .map(|fragment| {
            if fragment.is_empty() {
                return String::new();
            }
            let start = offset;
            offset += fragment.len();
            let end = offset;
            let mut cursor = start;
            let mut output = String::with_capacity(fragment.len());
            while let Some(range) = ranges.get(next_range) {
                if range.value_start >= end {
                    break;
                }
                if range.value_end <= start {
                    next_range += 1;
                    continue;
                }
                let value_start = range.value_start.max(start);
                let value_end = range.value_end.min(end);
                output.push_str(&input[cursor..value_start]);
                if range.evidence {
                    output.push_str(&input[value_start..value_end]);
                } else {
                    if range.wrap_marker && range.value_start >= start {
                        output.push('"');
                    }
                    output.push_str(marker);
                    if range.wrap_marker && range.value_end <= end {
                        output.push('"');
                    }
                }
                cursor = value_end;
                if range.value_end > end {
                    break;
                }
                next_range += 1;
            }
            output.push_str(&input[cursor..end]);
            output
        })
        .collect()
}

/// Redact the credentials inside one JSON string and count them.
fn redact_value_string(text: &str, names: &SecretNames) -> (String, u32) {
    let (mut redacted, found, _) = redact_until_stable(names, Layer::Value, VALUE_MARKER, &[text]);
    (redacted.remove(0), u32::try_from(found).unwrap_or(u32::MAX))
}

/// Redact credentials in an object key, keeping keys distinct.
fn redact_object_key(key: &str, names: &SecretNames, taken: &Map<String, Value>) -> (String, bool) {
    let (redacted, found) = redact_value_string(key, names);
    if found == 0 {
        return (redacted, false);
    }
    let mut unique = redacted.clone();
    let mut copy = 2;
    while taken.contains_key(&unique) {
        unique = format!("{redacted}#{copy}");
        copy += 1;
    }
    (unique, true)
}

/// True when `item` is the value of a preceding sensitive `--flag`.
fn is_flag_value(previous: &Value, item: &Value, names: &SecretNames) -> bool {
    let (Some(flag), Some(value)) = (previous.as_str(), item.as_str()) else {
        return false;
    };
    flag.starts_with('-')
        && flag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && names.is_sensitive(flag)
        && !scan::is_next_option(value)
        && !value.is_empty()
        && !value.starts_with("[REDACTED")
}

/// True for `{"name": "DB_PASSWORD", "value": "…"}` with an unredacted value.
fn is_named_secret_entry(map: &Map<String, Value>, names: &SecretNames) -> bool {
    let name = map.get("name").or_else(|| map.get("key"));
    let value = map.get("value").and_then(Value::as_str);
    name.and_then(Value::as_str).is_some_and(|name| {
        name.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            && names.is_sensitive(name)
    }) && value.is_some_and(|value| !value.is_empty() && !value.starts_with("[REDACTED"))
}

/// Azure names a storage credential `accountKey`, which is also a common name
/// for a plain identifier. Only base64 key material counts.
fn is_named_storage_key(key: &str, value: &Value) -> bool {
    normalize_field(key).ends_with("accountkey")
        && value.as_str().is_some_and(|text| {
            text.len() >= 40
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        })
}

fn push_path(base: &str, segment: &str) -> String {
    if base.is_empty() {
        format!("/{}", escape(segment))
    } else {
        format!("{base}/{}", escape(segment))
    }
}

fn escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn default_true() -> bool {
    true
}

/// Outcome of scanning string values for embedded secret shapes during a
/// persistence redaction pass. Engine-internal: it is carried out of the pure
/// redaction layer via [`RedactionDetail`] and surfaced (additively) in
/// observation metadata, but it is NOT a public JSON contract type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueScanReport {
    /// Credentials redacted from string values and object keys. One string
    /// can hold several.
    pub high_confidence_redactions: u32,
    /// Ambiguous long base64/JWT-like blobs observed. Redacted only when
    /// `redact_low_confidence_values` is set; otherwise preserved verbatim.
    pub low_confidence_observations: u32,
}

impl ValueScanReport {
    /// Empty report (nothing observed).
    pub const ZERO: Self = Self {
        high_confidence_redactions: 0,
        low_confidence_observations: 0,
    };

    /// True when at least one low-confidence secret-like shape was observed.
    /// This is the lossy signal surfaced to observation metadata
    /// (`parser.lossy` / `confidence`).
    pub fn lossy(&self) -> bool {
        self.low_confidence_observations > 0
    }
}

/// Result of [`RedactionPolicy::apply_persistence_detailed`]: the redacted
/// value, the paths that were actually mutated (key-name + high-confidence
/// value-secret + optional low-confidence value-secret), the low-confidence
/// paths observed, and the value-scan report.
#[derive(Debug, Clone, PartialEq)]
pub struct RedactionDetail {
    pub value: Value,
    pub redacted_paths: Vec<String>,
    pub low_confidence_paths: Vec<String>,
    pub value_scan: ValueScanReport,
}

/// Low-confidence: a contiguous run of >= 40 base64/JWT-like characters
/// (`[A-Za-z0-9+/=_-]`) that is not itself a JWT. Genuinely ambiguous (could
/// be a hash, an image payload, or a secret), so it is observed-and-flagged
/// rather than silently redacted by default. Recognizable credentials are
/// already replaced when this runs.
fn contains_ambiguous_long_blob(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if !is_blob_byte(bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_blob_byte(bytes[index]) {
            index += 1;
        }
        if index - start >= 40 {
            return true;
        }
    }
    false
}

fn is_blob_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'_' | b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug, PartialEq)]
    enum ValueSecretClass {
        High,
        Low,
        None,
    }

    fn classify_value_secret(text: &str) -> ValueSecretClass {
        let (redacted, found) = redact_value_string(text, &DEFAULT_NAMES);
        if found > 0 {
            ValueSecretClass::High
        } else if contains_ambiguous_long_blob(&redacted) {
            ValueSecretClass::Low
        } else {
            ValueSecretClass::None
        }
    }

    fn contains_sensitive_name_value_pair(text: &str) -> bool {
        redact_value_string(text, &DEFAULT_NAMES).1 > 0
    }

    /// No vendor rule fires on this repository's own code, docs, fixtures,
    /// or lenses: real-world text full of hashes, ids, and base64 is not
    /// mistaken for credentials.
    #[test]
    fn vendor_token_rules_have_no_false_positives_on_the_repository() {
        fn walk(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, files);
                } else {
                    files.push(path);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        for dir in ["crates", "docs", "fixtures", "lenses", "skills"] {
            walk(&root.join(dir), &mut files);
        }
        let mut scanned_bytes = 0usize;
        let mut hits = Vec::new();
        for file in &files {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            scanned_bytes += text.len();
            if !scan::vendor_token_ranges(&text).is_empty() {
                hits.push(file.display().to_string());
            }
        }
        assert!(
            scanned_bytes > 1_000_000,
            "corpus too small: {scanned_bytes}"
        );
        assert!(hits.is_empty(), "vendor rules fired on: {hits:?}");
    }

    #[test]
    fn name_value_pair_detects_equals_form() {
        assert!(contains_sensitive_name_value_pair(
            "accessToken=topsecretvalue1234"
        ));
    }

    #[test]
    fn name_value_pair_detects_colon_form() {
        assert!(contains_sensitive_name_value_pair(
            "password: hunter2xxxxxxx"
        ));
    }

    #[test]
    fn name_value_pair_rejects_benign_name() {
        assert!(!contains_sensitive_name_value_pair("username=johndoe12345"));
    }

    #[test]
    fn name_value_pair_rejects_short_value() {
        assert!(!contains_sensitive_name_value_pair("token=abc"));
    }

    #[test]
    fn name_value_pair_rejects_path_value() {
        // Bare path under a sensitive name is not a secret (mirrors bearer-path
        // exclusion): no `/` in the value's first segment.
        assert!(!contains_sensitive_name_value_pair(
            "key=/usr/local/bin/tool"
        ));
    }

    #[test]
    fn classify_high_for_known_shapes() {
        assert_eq!(
            classify_value_secret("Authorization: Bearer mF_9.B5f-4.1Zxoqw"),
            ValueSecretClass::High
        );
        assert_eq!(
            classify_value_secret("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----"),
            ValueSecretClass::High
        );
        assert_eq!(
            classify_value_secret("eyJhbGci.eyJzdWI.signatureabcd"),
            ValueSecretClass::High
        );
        assert_eq!(
            classify_value_secret("https://api.example.com/data?api_key=sk-live-1234"),
            ValueSecretClass::High
        );
        assert_eq!(
            classify_value_secret("config: accessToken=topsecretvalue1234"),
            ValueSecretClass::High
        );
    }

    #[test]
    fn classify_low_for_ambiguous_long_blob() {
        // 46 base64-like chars, no jwt/bearer/pem shape.
        let blob = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(classify_value_secret(blob), ValueSecretClass::Low);
    }

    #[test]
    fn classify_none_for_benign_long_sentence() {
        assert_eq!(
            classify_value_secret("the quick brown fox jumps over the lazy dog again and again"),
            ValueSecretClass::None
        );
    }

    #[test]
    fn redaction_markers_are_not_reclassified() {
        // I4 extension: an already-redacted marker is never itself reclassified
        // as a secret, so redaction is idempotent.
        assert_eq!(
            classify_value_secret("[REDACTED:value_secret]"),
            ValueSecretClass::None
        );
        assert_eq!(
            classify_value_secret("[REDACTED:value_secret_low_confidence]"),
            ValueSecretClass::None
        );
        assert_eq!(
            classify_value_secret("[REDACTED:secret_field]"),
            ValueSecretClass::None
        );
        // A text-redacted `name=[REDACTED:observed_text_secret]` line must not
        // be re-caught by the name=secret value matcher (idempotency).
        assert_eq!(
            classify_value_secret("token=[REDACTED:observed_text_secret]"),
            ValueSecretClass::None
        );
        assert!(!contains_sensitive_name_value_pair(
            "api-key: [REDACTED:observed_text_secret]"
        ));
    }

    #[test]
    fn apply_persistence_detailed_counts_high_and_low_separately() {
        let policy = RedactionPolicy::default();
        let value = json!({
            "note": "accessToken=topsecretvalue1234",                          // high: name pair
            "blob": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",          // low: ambiguous blob
            "benign": "the quick brown fox jumps over"
        });
        let detail = policy.apply_persistence_detailed(&value);
        assert_eq!(detail.value_scan.high_confidence_redactions, 1);
        assert_eq!(detail.value_scan.low_confidence_observations, 1);
        assert!(detail.value_scan.lossy());
        assert_eq!(detail.redacted_paths, vec!["/note".to_string()]);
        assert_eq!(detail.low_confidence_paths, vec!["/blob".to_string()]);
        // Low-confidence is preserved verbatim by default; high is redacted.
        assert_eq!(
            detail.value["blob"],
            json!("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
        );
        assert_eq!(
            detail.value["note"],
            json!("accessToken=[REDACTED:value_secret]")
        );
    }

    #[test]
    fn low_confidence_blob_redacted_when_flag_set() {
        let policy = RedactionPolicy {
            redact_low_confidence_values: true,
            ..RedactionPolicy::default()
        };
        let value = json!({ "blob": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" });
        let detail = policy.apply_persistence_detailed(&value);
        assert_eq!(detail.value_scan.low_confidence_observations, 1);
        assert!(detail.redacted_paths.contains(&"/blob".to_string()));
        assert_eq!(
            detail.value["blob"],
            json!("[REDACTED:value_secret_low_confidence]")
        );
    }

    #[test]
    fn lossy_flag_false_when_only_high_confidence_hits() {
        let policy = RedactionPolicy::default();
        let detail = policy.apply_persistence_detailed(&json!({
            "note": "accessToken=topsecretvalue1234"
        }));
        assert!(!detail.value_scan.lossy());
        assert_eq!(detail.value_scan.high_confidence_redactions, 1);
    }

    #[test]
    fn default_config_keeps_low_confidence_flag_false() {
        assert!(!RedactionConfig::default().redact_low_confidence_values);
        assert!(!RedactionPolicy::default().redact_low_confidence_values);
    }

    #[test]
    fn config_round_trips_low_confidence_flag() {
        let config = RedactionConfig {
            extra_keywords: Vec::new(),
            allowlist: Vec::new(),
            keywords: None,
            scan_values: true,
            redact_low_confidence_values: true,
            extra: Extra::new(),
        };
        let serialized = serde_json::to_string(&config).unwrap();
        let back: RedactionConfig = serde_json::from_str(&serialized).unwrap();
        assert!(back.redact_low_confidence_values);
        // The current empty configuration keeps the opt-in flag false.
        let empty: RedactionConfig = serde_json::from_str("{}").unwrap();
        assert!(!empty.redact_low_confidence_values);
    }

    #[test]
    fn name_value_pair_composes_with_key_name_redaction() {
        let policy = RedactionPolicy::default();
        let value = json!({
            "password": "x",                       // key-name redaction
            "note": "password: hunter2xxxxxxx"     // value name-pair redaction
        });
        let (redacted, paths) = policy.apply_persistence(&value);
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"/password".to_string()));
        assert!(paths.contains(&"/note".to_string()));
        assert_eq!(redacted["password"], json!("[REDACTED:secret_field]"));
        assert_eq!(redacted["note"], json!("password: [REDACTED:value_secret]"));
    }

    #[test]
    fn apply_persistence_detailed_is_pure_and_idempotent() {
        let policy = RedactionPolicy::default();
        let value = json!({ "note": "accessToken=topsecretvalue1234" });
        let first = policy.apply_persistence_detailed(&value);
        let second = policy.apply_persistence_detailed(&first.value);
        // Re-applying to the already-redacted value changes nothing and observes
        // no further secrets (markers are not reclassified).
        assert_eq!(second.value, first.value);
        assert_eq!(second.value_scan, ValueScanReport::ZERO);
    }
}
