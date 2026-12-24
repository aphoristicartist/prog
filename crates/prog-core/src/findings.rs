use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Extra, Finding, FindingCommandHints, INSPECT_SCHEMA, InspectResponse, LineRange,
    RedactionState, Result, SourceSpan, SourceSpanExactness,
    absence::{
        affirms, counts_failures, is_absent_value, is_failed_test_line, is_failure_setting_key,
        is_metric_key, is_negated, is_passing_test_line, names_a_facility, states_absence_after,
        states_zero_after, window_before,
    },
    pointer,
    report::incomplete_report,
};

const DEFAULT_LIMIT: usize = 10;
const MAX_REASON_CHARS: usize = 180;
/// Largest payload whose *missing* findings may count as proof of absence.
/// This is deliberately far below [`MAX_SCAN_NODES`]: finding more evidence is
/// always safe, claiming more absence is not.
const MAX_PROOF_NODES: usize = 10_000;
/// Values and text lines one scan examines. Text lines count because each is
/// classified on its own. A scan that stops here reports a gap.
const MAX_SCAN_NODES: usize = 1_000_000;
const MAX_FINDING_DEPTH: usize = 64;
/// Values one redaction count examines for a single finding.
const MAX_REDACTION_NODES: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindingOptions {
    pub goal: Option<String>,
    pub cursor: Option<String>,
    pub scope_path: Option<String>,
    /// Keep only findings of this kind (see [`finding_kind_matches`]). The
    /// filter runs before `limit`, so rare kinds are not crowded out.
    pub kind: Option<String>,
    pub limit: usize,
    pub hints: CommandHintConfig,
    /// Proven workspace root used solely to convert an absolute producer path
    /// into a workspace-relative source span. Without it, absolute paths fail
    /// closed rather than leaking host-specific locations.
    pub workspace_root: Option<PathBuf>,
    /// Immutable parser/provider metadata of the observation being projected.
    /// These are identity components, not model-visible finding prose.
    pub identity: FindingIdentityContext,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FindingIdentityContext {
    pub provider: Option<String>,
    pub parser: Option<String>,
    pub lens: Option<String>,
}

impl Default for FindingOptions {
    fn default() -> Self {
        Self {
            goal: None,
            cursor: None,
            scope_path: None,
            kind: None,
            limit: DEFAULT_LIMIT,
            hints: CommandHintConfig::NAV_EXPAND_ONLY,
            workspace_root: None,
            identity: FindingIdentityContext::default(),
        }
    }
}

/// Which navigation command hints `command_hints` should emit on each [`Finding`].
///
/// The minimal default emits only `prog expand` for low-overhead library
/// callers. CLI envelopes opt into [`CommandHintConfig::NAV_ALL`] so
/// every advertised navigation command is directly runnable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandHintConfig {
    pub expand: bool,
    pub inspect: bool,
    pub evidence: bool,
    pub search: bool,
}

impl CommandHintConfig {
    /// Minimal hint mode: emit only `prog expand`.
    pub const NAV_EXPAND_ONLY: Self = Self {
        expand: true,
        inspect: false,
        evidence: false,
        search: false,
    };

    /// Emit every implemented navigation hint.
    pub const NAV_ALL: Self = Self {
        expand: true,
        inspect: true,
        evidence: true,
        search: true,
    };
}

impl Default for CommandHintConfig {
    fn default() -> Self {
        Self::NAV_EXPAND_ONLY
    }
}

/// Input boundary for [`build_inspect_response`].
///
/// This is NOT a contract type and is NOT serialized as part of
/// [`InspectResponse`]; it lives at the request edge so the required `cursor`
/// (the response field is a non-optional `String`) is enforced before assembly
/// rather than panic-recovered later. The engine never fabricates cursors
/// (fail-closed `pc1_` cursors, I9); cursor existence/freshness is validated by
/// the CLI layer before calling [`build_inspect_response`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectRequest {
    pub goal: Option<String>,
    pub cursor: String,
    pub scope_path: Option<String>,
    pub limit: usize,
    pub hints: CommandHintConfig,
}

impl Default for InspectRequest {
    fn default() -> Self {
        Self {
            goal: None,
            cursor: String::new(),
            scope_path: None,
            limit: DEFAULT_LIMIT,
            hints: CommandHintConfig::NAV_EXPAND_ONLY,
        }
    }
}

impl InspectRequest {
    /// Begin a builder, pinning the required `cursor` at construction time.
    pub fn builder(cursor: impl Into<String>) -> InspectRequestBuilder {
        InspectRequestBuilder {
            request: Self {
                cursor: cursor.into(),
                ..Self::default()
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct InspectRequestBuilder {
    request: InspectRequest,
}

impl InspectRequestBuilder {
    pub fn goal(mut self, goal: impl Into<String>) -> Self {
        self.request.goal = Some(goal.into());
        self
    }

    pub fn scope_path(mut self, scope_path: impl Into<String>) -> Self {
        self.request.scope_path = Some(scope_path.into());
        self
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.request.limit = limit;
        self
    }

    pub fn hints(mut self, hints: CommandHintConfig) -> Self {
        self.request.hints = hints;
        self
    }

    pub fn build(self) -> InspectRequest {
        self.request
    }
}

pub fn normalized_goal(goal: Option<&str>) -> Option<String> {
    let goal = goal?.trim();
    if goal.is_empty() {
        return None;
    }
    Some(GoalIntent::from_text(goal).as_str().to_string())
}

/// Whether the current deterministic finding derivation can examine every
/// persisted value that could produce a finding.
///
/// This is intentionally separate from disclosure completeness: a payload
/// may be stored in full while a bounded normalizer or traversal sees only a
/// subset. Callers that use missing findings as evidence of absence must
/// require this function to return `true`.
pub fn finding_derivation_is_complete(payload: &Value) -> bool {
    fn visit(value: &Value, depth: usize, visited: &mut usize) -> bool {
        if depth > MAX_FINDING_DEPTH || *visited >= MAX_PROOF_NODES {
            return false;
        }
        *visited += 1;

        // Exact `text` fields are classified line-by-line so separate
        // diagnostics keep separate semantic identities. Count those virtual
        // derivation nodes in the same bound as structural JSON nodes.
        if let Some(text) = value
            .as_object()
            .and_then(|map| map.get("text"))
            .and_then(Value::as_str)
        {
            let additional_lines = text.lines().count().saturating_sub(1);
            if visited.saturating_add(additional_lines) > MAX_PROOF_NODES {
                return false;
            }
            *visited = visited.saturating_add(additional_lines);
        }

        // CLI/MCP text normalizers retain only disjoint head/tail windows.
        // A full `text` scalar (prog run) or addressable `lines` array
        // (prog observe) makes the wrapper complete despite also carrying
        // preview windows.
        if value
            .as_object()
            .is_some_and(|map| unkept_text_lines(map).is_some())
        {
            return false;
        }
        if value.as_object().is_some_and(|map| {
            map.get("schema").and_then(Value::as_str) == Some("prog.coding_provider")
                && map.get("complete").and_then(Value::as_bool) != Some(true)
        }) {
            return false;
        }

        // A report that does not list every result cannot say what is absent.
        if value
            .as_object()
            .filter(|map| is_junit_report(map))
            .is_some_and(|map| {
                incomplete_report(value).is_some()
                    || map
                        .get("testcases")
                        .and_then(Value::as_array)
                        .is_some_and(|cases| {
                            cases.iter().any(|case| case["status"] == "incomplete")
                        })
            })
        {
            return false;
        }

        match value {
            Value::Array(items) => items.iter().all(|item| visit(item, depth + 1, visited)),
            Value::Object(map) => map.values().all(|item| visit(item, depth + 1, visited)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
        }
    }

    let mut visited = 0;
    visit(payload, 0, &mut visited)
}

/// Whether a normalized text holds every line, as one `text` or as numbered
/// `lines`. Its `head` and `tail` windows then only repeat some of them.
pub(crate) fn keeps_full_text(map: &Map<String, Value>) -> bool {
    let Some(format) = map.get("format").and_then(Value::as_str) else {
        return false;
    };
    let has_every_line = map
        .get("lines")
        .and_then(Value::as_array)
        .is_some_and(|lines| {
            map.get("line_count").and_then(Value::as_u64) == Some(lines.len() as u64)
        });
    has_every_line || (format == "text" && map.get("text").is_some_and(Value::is_string))
}

/// Lines of a normalized text that the store did not keep, when it kept only a
/// head and tail window. Returns `(missing, total)`.
fn unkept_text_lines(map: &Map<String, Value>) -> Option<(u64, u64)> {
    if map.get("format").and_then(Value::as_str) != Some("text")
        || map.get("text").is_some_and(Value::is_string)
    {
        return None;
    }
    let total = map.get("line_count").and_then(Value::as_u64)?;
    let length = |key: &str| {
        map.get(key)
            .and_then(Value::as_array)
            .map_or(0, |lines| lines.len() as u64)
    };
    let kept = length("head")
        .saturating_add(length("tail"))
        .max(length("lines"));
    (total > kept).then(|| (total - kept, total))
}

/// Whether a finding answers a request for `requested`.
///
/// `error` covers every finding of error severity or worse, so `fatal` and
/// `critical` evidence is never filtered out of a search for errors. Findings
/// without a severity are judged by their kind name.
pub fn finding_kind_matches(kind: &str, severity: Option<&str>, requested: &str) -> bool {
    let normalize = |kind: &str| kind.trim().to_ascii_lowercase().replace('-', "_");
    let (kind, requested) = (normalize(kind), normalize(requested));
    if kind == requested {
        return true;
    }
    match (requested.as_str(), severity) {
        ("error", Some(severity)) => matches!(severity, "error" | "fatal" | "critical"),
        ("error", None) => ["error", "failure", "exception", "panic", "timeout", "fatal"]
            .iter()
            .any(|term| kind.contains(term)),
        ("fatal" | "critical", Some(severity)) => matches!(severity, "fatal" | "critical"),
        ("warning", Some(severity)) => severity == "warning",
        ("warning", None) => kind.contains("warning"),
        ("info", Some(severity)) => severity == "info",
        _ => false,
    }
}

/// The result of one finding scan: the requested findings, how many there are
/// in total, and what the scan could not check.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FindingScan {
    /// Ranked findings, at most `FindingOptions::limit`.
    pub findings: Vec<Finding>,
    /// Distinct findings of the requested kind before `limit` was applied.
    pub total: usize,
    /// One sentence for each part of the scope that was not checked. Empty
    /// means every stored value in scope was examined.
    pub gaps: Vec<String>,
}

/// Ranked findings only. Use [`scan_findings`] when the caller reports results
/// to someone who must know what was left out.
pub fn ranked_findings(payload: &Value, options: &FindingOptions) -> Result<Vec<Finding>> {
    Ok(scan_findings(payload, options)?.findings)
}

/// Scan the scoped value for failure evidence and rank it.
pub fn scan_findings(payload: &Value, options: &FindingOptions) -> Result<FindingScan> {
    let scope_path = options.scope_path.as_deref().unwrap_or("");
    let Some(scoped) = pointer::get(payload, scope_path)? else {
        return Ok(FindingScan::default());
    };
    if options.limit == 0 {
        return Ok(FindingScan::default());
    }

    let mut scanner = Scanner::new(options);
    scanner.passing_case_lines = junit_passing_case_lines(payload);
    scanner.is_junit_report = payload.as_object().is_some_and(is_junit_report);
    scanner.run_signals(scoped, scope_path);
    // Whether a value is part of a SARIF log shows only at its root.
    match payload.as_object().and_then(sarif_runs) {
        Some(runs) if pointer::is_within("/runs", scope_path)? => {
            scanner.visit_sarif(runs, "/runs", scope_path, scoped, 1);
        }
        _ => scanner.visit(scoped, scope_path, 0),
    }
    let gaps = scanner.gaps.into_sentences();

    let intent = GoalIntent::from_text(options.goal.as_deref().unwrap_or(""));
    let mut candidates = scanner.candidates;
    for candidate in &mut candidates {
        candidate.fingerprint = candidate.identity.fingerprint(
            candidate.signal.kind,
            candidate.signal.source,
            candidate.primary_span.as_ref(),
            &options.identity,
        );
        candidate.score = score_candidate(candidate, intent);
    }
    candidates.sort_by(compare_candidates);
    // Best first, so the first of several equal occurrences is the one kept.
    let mut seen = HashSet::with_capacity(candidates.len());
    let distinct = candidates
        .iter()
        .map(|candidate| {
            seen.insert((
                candidate.path.as_str(),
                candidate.signal.kind,
                candidate.fingerprint.as_deref(),
            ))
        })
        .collect::<Vec<_>>();
    drop(seen);
    let total = distinct.iter().filter(|kept| **kept).count();
    let findings = candidates
        .into_iter()
        .zip(distinct)
        .filter_map(|(candidate, kept)| kept.then_some(candidate))
        .take(options.limit)
        .enumerate()
        .map(|(index, candidate)| {
            let ordinal = index as u64 + 1;
            candidate.into_finding(ordinal, ordinal, options)
        })
        .collect();
    Ok(FindingScan {
        findings,
        total,
        gaps,
    })
}

/// Assemble a full [`InspectResponse`] over an already-redacted, stored payload.
///
/// This is the single boundary the `prog inspect` CLI command calls.
/// The engine is pure and store-less: it projects a ranked view over `payload`
/// (consumed AFTER redact -> infer -> store -> project), stamps `schema`
/// from [`INSPECT_SCHEMA`], and derives `normalized_goal` via
/// [`normalized_goal`]. `warnings` names findings beyond the limit and anything
/// the scan could not check; `omitted` / `cache` are left default. The bounded
/// 16 KiB envelope is preserved via `request.limit` (default
/// [`DEFAULT_LIMIT`]) and [`MAX_REASON_CHARS`] truncation. Each [`Finding`]
/// carries `redaction_state` derived from the projected payload, preserving
/// redaction visibility (I2/I4).
pub fn build_inspect_response(
    payload: &Value,
    request: &InspectRequest,
) -> Result<InspectResponse> {
    let options = FindingOptions {
        goal: request.goal.clone(),
        cursor: Some(request.cursor.clone()),
        scope_path: request.scope_path.clone(),
        limit: request.limit,
        hints: request.hints,
        ..FindingOptions::default()
    };
    Ok(inspect_response(request, scan_findings(payload, &options)?))
}

/// Wrap a finished scan as an [`InspectResponse`].
pub fn inspect_response(request: &InspectRequest, scan: FindingScan) -> InspectResponse {
    let mut warnings = scan.gaps;
    if scan.total > scan.findings.len() {
        warnings.push(findings_left_out(scan.findings.len(), scan.total));
    }
    let mut extra = Extra::new();
    extra.insert("findings_total".to_string(), json!(scan.total));
    InspectResponse {
        schema: INSPECT_SCHEMA.to_string(),
        cursor: request.cursor.clone(),
        goal: request.goal.clone().unwrap_or_default(),
        normalized_goal: normalized_goal(request.goal.as_deref()),
        scope_path: request.scope_path.clone(),
        findings: scan.findings,
        omitted: Vec::new(),
        cache: None,
        warnings,
        extra,
    }
}

/// How a bounded list of findings describes the ones it leaves out.
pub fn findings_left_out(shown: usize, total: usize) -> String {
    format!(
        "showing {shown} of {total} findings; raise --limit, or narrow with --kind or --path, to see the rest"
    )
}

/// Evidence a candidate refers to: a stored value, or one line of a stored
/// text. Borrowed, because a large log can produce many candidates.
#[derive(Debug, Clone, Copy)]
enum Evidence<'a> {
    Value(&'a Value),
    Line(&'a str),
}

impl Evidence<'_> {
    fn source_spans(self, workspace_root: Option<&Path>) -> (Option<SourceSpan>, Vec<SourceSpan>) {
        match self {
            Self::Value(value) => extract_source_spans_with_workspace_root(value, workspace_root),
            Self::Line(_) => (None, Vec::new()),
        }
    }

    fn redaction_state(self) -> Option<RedactionState> {
        match self {
            Self::Value(value) => redaction_state(value),
            Self::Line(line) => redaction_state(&Value::String(line.to_string())),
        }
    }

    fn fingerprint(
        self,
        kind: &str,
        source: &str,
        primary_span: Option<&SourceSpan>,
        identity: &FindingIdentityContext,
    ) -> Option<String> {
        let line;
        let value = match self {
            Self::Value(value) => value,
            Self::Line(text) => {
                line = Value::String(text.to_string());
                &line
            }
        };
        fingerprint_finding(kind, source, value, primary_span, None, identity)
    }
}

#[derive(Debug, Clone)]
struct Candidate<'a> {
    signal: Signal,
    path: String,
    confidence: f64,
    score: f64,
    /// Replaces the signal's fixed reason.
    reason: Option<String>,
    line_range: Option<LineRange>,
    primary_span: Option<SourceSpan>,
    related_spans: Vec<SourceSpan>,
    evidence: Evidence<'a>,
    /// What cross-observation identity is computed from: the evidence itself,
    /// or the object around a named field.
    identity: Evidence<'a>,
    fingerprint: Option<String>,
    extra: Extra,
}

impl<'a> Candidate<'a> {
    fn from_signal(
        path: String,
        evidence: Evidence<'a>,
        signal: Signal,
        workspace_root: Option<&Path>,
    ) -> Self {
        let (primary_span, related_spans) = evidence.source_spans(workspace_root);
        Self {
            signal,
            path,
            confidence: signal.confidence,
            score: 0.0,
            reason: None,
            line_range: None,
            primary_span,
            related_spans,
            evidence,
            identity: evidence,
            fingerprint: None,
            extra: Extra::new(),
        }
    }

    fn inherit_source_spans(&mut self, context: &Value, workspace_root: Option<&Path>) {
        if self.primary_span.is_some() || !self.related_spans.is_empty() {
            return;
        }
        let (primary_span, related_spans) =
            extract_source_spans_with_workspace_root(context, workspace_root);
        self.primary_span = primary_span;
        self.related_spans = related_spans;
    }

    fn into_finding(self, rank: u64, occurrence: u64, options: &FindingOptions) -> Finding {
        let commands = command_hints(
            options.cursor.as_deref(),
            &self.path,
            self.signal.kind,
            options.hints,
        );
        Finding {
            // This is observation-local, never an alias for the cross-run
            // fingerprint: equal findings in one observation remain distinct.
            occurrence_id: Some(format!("fo_{occurrence:08}")),
            fingerprint: self.fingerprint,
            rank,
            kind: self.signal.kind.to_string(),
            path: self.path,
            confidence: round_confidence(self.confidence),
            reason: truncate_reason(self.reason.as_deref().unwrap_or(self.signal.reason)),
            title: Some(self.signal.title.to_string()),
            severity: self.signal.severity.map(str::to_string),
            source: Some(self.signal.source.to_string()),
            lens_id: None,
            evidence_ref: None,
            line_range: self.line_range,
            byte_range: None,
            primary_span: self.primary_span,
            related_spans: self.related_spans,
            redaction_state: self.evidence.redaction_state(),
            commands,
            extra: self.extra,
        }
    }
}

const MAX_SOURCE_SPANS: usize = 16;

/// Extract source locations without a workspace root.
///
/// Relative paths remain usable; absolute producer paths fail closed. Call
/// [`extract_source_spans_with_workspace_root`] when a trusted root is known.
pub fn extract_source_spans(value: &Value) -> (Option<SourceSpan>, Vec<SourceSpan>) {
    extract_source_spans_with_workspace_root(value, None)
}

/// Extract source locations only from explicit structured location fields.
///
/// It never reads a referenced file. Apart from explicit structured location
/// objects, it accepts only strict, domain-specific records: Go/Jest location
/// lines and unified-diff headers/hunks. Arbitrary tracebacks and log prose do
/// not become source locations. Input is expected to have crossed the
/// redaction-before-persistence boundary already.
pub fn extract_source_spans_with_workspace_root(
    value: &Value,
    workspace_root: Option<&Path>,
) -> (Option<SourceSpan>, Vec<SourceSpan>) {
    let Some(map) = value.as_object() else {
        return (None, Vec::new());
    };

    let mut spans = Vec::new();
    // rustc/Cargo JSON diagnostics: the primary span is explicit and related
    // spans retain the producer's original order.
    if let Some(items) = map.get("spans").and_then(Value::as_array) {
        for item in items.iter().take(MAX_SOURCE_SPANS) {
            let Some(item) = item.as_object() else {
                continue;
            };
            let role = if item
                .get("is_primary")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "primary"
            } else if item
                .get("is_generated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "generated"
            } else {
                "related"
            };
            push_span(
                &mut spans,
                build_span(item, role, "structured.rustc", workspace_root),
            );
        }
    }

    // SARIF results use locations/relatedLocations with a physicalLocation
    // wrapper; we retain URI locations without resolving them locally.
    if let Some(items) = map.get("locations").and_then(Value::as_array) {
        for (index, item) in items.iter().take(MAX_SOURCE_SPANS).enumerate() {
            let Some(item) = item.as_object() else {
                continue;
            };
            let mut span = build_span(
                item.get("physicalLocation")
                    .and_then(Value::as_object)
                    .unwrap_or(item),
                if index == 0 { "primary" } else { "related" },
                "structured.sarif",
                workspace_root,
            );
            if let Some(span) = span.as_mut()
                && span.label.is_none()
            {
                span.label = span_label(map);
            }
            push_span(&mut spans, span);
        }
    }
    for key in ["related_locations", "relatedLocations"] {
        if let Some(items) = map.get(key).and_then(Value::as_array) {
            for item in items.iter().take(MAX_SOURCE_SPANS) {
                let Some(item) = item.as_object() else {
                    continue;
                };
                push_span(
                    &mut spans,
                    build_span(
                        item.get("physicalLocation")
                            .and_then(Value::as_object)
                            .unwrap_or(item),
                        "related",
                        "structured.related_location",
                        workspace_root,
                    ),
                );
            }
        }
    }

    // Common structured diagnostic wrappers. Do not recurse through arbitrary
    // object fields: a name such as `path` is not source evidence by itself.
    for key in ["primary_location", "primaryLocation", "location", "span"] {
        if let Some(location) = map.get(key).and_then(Value::as_object) {
            push_span(
                &mut spans,
                build_span(location, "primary", "structured.location", workspace_root),
            );
        }
    }
    extract_typescript_spans(map, workspace_root, &mut spans);
    extract_go_test_spans(map, workspace_root, &mut spans);
    extract_jest_vitest_spans(map, workspace_root, &mut spans);
    extract_unified_diff_spans(map, workspace_root, &mut spans);
    push_span(
        &mut spans,
        build_span(map, "primary", "structured.direct", workspace_root),
    );

    let mut primary = None;
    let mut related = Vec::new();
    for mut span in spans {
        if primary.is_none() && span.role == "primary" {
            primary = Some(span);
        } else {
            if span.role == "primary" {
                span.role = "related".to_string();
            }
            related.push(span);
        }
    }
    if primary.is_none()
        && let Some(index) = related.iter().position(|span| span.role == "related")
    {
        let mut span = related.remove(index);
        span.role = "primary".to_string();
        primary = Some(span);
    }
    related.truncate(MAX_SOURCE_SPANS.saturating_sub(primary.is_some() as usize));
    (primary, related)
}

fn push_span(target: &mut Vec<SourceSpan>, span: Option<SourceSpan>) {
    let Some(span) = span else {
        return;
    };
    if target.len() >= MAX_SOURCE_SPANS || target.iter().any(|existing| existing == &span) {
        return;
    }
    target.push(span);
}

fn build_span(
    map: &Map<String, Value>,
    role: &str,
    origin: &str,
    workspace_root: Option<&Path>,
) -> Option<SourceSpan> {
    let region = map.get("region").and_then(Value::as_object).unwrap_or(map);
    let start_line = field_u64(region, &["start_line", "startLine", "line_start", "line"])?;
    if start_line == 0 {
        return None;
    }
    let start_column = field_u64(
        region,
        &["start_column", "startColumn", "column_start", "column"],
    );
    let end_line = field_u64(region, &["end_line", "endLine", "line_end"]);
    let end_column = field_u64(region, &["end_column", "endColumn", "column_end"]);
    if start_column == Some(0)
        || end_column == Some(0)
        || end_line.is_some_and(|end| end < start_line)
        || (end_line == Some(start_line)
            && start_column
                .zip(end_column)
                .is_some_and(|(start, end)| end < start))
    {
        return None;
    }

    let locator_map = map
        .get("artifactLocation")
        .and_then(Value::as_object)
        .unwrap_or(map);
    let path = ["file_name", "file", "path", "filename"]
        .into_iter()
        .find_map(|key| locator_map.get(key).and_then(Value::as_str))
        .and_then(|raw| normalize_workspace_path(raw, workspace_root));
    let uri = if path.is_none() {
        ["uri", "url"]
            .into_iter()
            .find_map(|key| locator_map.get(key).and_then(Value::as_str))
            .and_then(safe_external_uri)
    } else {
        None
    };
    if path.is_none() && uri.is_none() {
        return None;
    }
    let exactness = if end_line.is_some() && start_column.is_some() && end_column.is_some() {
        SourceSpanExactness::Exact
    } else if end_line.is_some() || start_column.is_some() {
        SourceSpanExactness::Range
    } else {
        SourceSpanExactness::Approximate
    };
    Some(SourceSpan {
        path,
        uri,
        start_line,
        start_column,
        end_line,
        end_column,
        role: role.to_string(),
        label: span_label(map),
        origin: origin.to_string(),
        exactness,
        redaction_state: redaction_state(&Value::Object(map.clone())),
        extra: Extra::new(),
    })
}

fn extract_typescript_spans(
    map: &Map<String, Value>,
    workspace_root: Option<&Path>,
    spans: &mut Vec<SourceSpan>,
) {
    let Some(file) = map.get("file").and_then(Value::as_object) else {
        return;
    };
    let Some(path) = file
        .get("fileName")
        .or_else(|| file.get("file_name"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let start = map.get("start").and_then(Value::as_object).unwrap_or(map);
    // TypeScript's `line` and `character` values are zero-based. Only its
    // structured form is accepted; textual compiler renderings are ignored.
    let Some(line) = start
        .get("line")
        .or_else(|| start.get("lineNumber"))
        .and_then(Value::as_u64)
        .and_then(|line| line.checked_add(1))
    else {
        return;
    };
    let column = start
        .get("character")
        .or_else(|| start.get("column"))
        .and_then(Value::as_u64)
        .and_then(|column| column.checked_add(1));
    push_span(
        spans,
        text_span(
            path,
            line,
            column,
            "primary",
            "structured.typescript",
            span_label(map),
            workspace_root,
        ),
    );
}

fn extract_go_test_spans(
    map: &Map<String, Value>,
    workspace_root: Option<&Path>,
    spans: &mut Vec<SourceSpan>,
) {
    let Some(lines) = map.get("lines").and_then(Value::as_array) else {
        return;
    };
    for line in lines
        .iter()
        .filter_map(Value::as_str)
        .take(MAX_SOURCE_SPANS)
    {
        let Some((path, line_number, column)) = parse_colon_location(line) else {
            continue;
        };
        if !path.ends_with(".go") {
            continue;
        }
        push_span(
            spans,
            text_span(
                path,
                line_number,
                Some(column),
                "primary",
                "structured.go_test",
                None,
                workspace_root,
            ),
        );
    }
}

fn extract_jest_vitest_spans(
    map: &Map<String, Value>,
    workspace_root: Option<&Path>,
    spans: &mut Vec<SourceSpan>,
) {
    let Some(lines) = map.get("lines").and_then(Value::as_array) else {
        return;
    };
    for line in lines
        .iter()
        .filter_map(Value::as_str)
        .take(MAX_SOURCE_SPANS)
    {
        let candidate = line
            .rsplit_once('(')
            .and_then(|(_, location)| location.strip_suffix(')'))
            .unwrap_or(line);
        let Some((path, line_number, column)) = parse_colon_location(candidate) else {
            continue;
        };
        if !matches!(
            path.rsplit('.').next(),
            Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs")
        ) {
            continue;
        }
        push_span(
            spans,
            text_span(
                path,
                line_number,
                Some(column),
                "primary",
                "structured.jest_vitest",
                None,
                workspace_root,
            ),
        );
    }
}

fn extract_unified_diff_spans(
    map: &Map<String, Value>,
    workspace_root: Option<&Path>,
    spans: &mut Vec<SourceSpan>,
) {
    let Some(lines) = map
        .get("lines")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .or_else(|| {
            map.get("text")
                .and_then(Value::as_str)
                .map(|text| text.lines().collect())
        })
    else {
        return;
    };
    let mut old_path = None;
    let mut new_path = None;
    for line in lines.into_iter().take(MAX_SOURCE_SPANS * 8) {
        if let Some(path) = line.strip_prefix("--- ") {
            old_path = diff_path(path);
        } else if let Some(path) = line.strip_prefix("+++ ") {
            new_path = diff_path(path);
        } else if let Some((old_line, new_line)) = diff_hunk_lines(line) {
            push_span(
                spans,
                new_path.as_deref().and_then(|path| {
                    text_span(
                        path,
                        new_line,
                        None,
                        "primary",
                        "structured.unified_diff",
                        Some("new".to_string()),
                        workspace_root,
                    )
                }),
            );
            push_span(
                spans,
                old_path.as_deref().and_then(|path| {
                    text_span(
                        path,
                        old_line,
                        None,
                        "related",
                        "structured.unified_diff",
                        Some("old".to_string()),
                        workspace_root,
                    )
                }),
            );
        }
    }
}

fn text_span(
    raw_path: &str,
    start_line: u64,
    start_column: Option<u64>,
    role: &str,
    origin: &str,
    label: Option<String>,
    workspace_root: Option<&Path>,
) -> Option<SourceSpan> {
    let path = normalize_workspace_path(raw_path, workspace_root)?;
    Some(SourceSpan {
        path: Some(path),
        uri: None,
        start_line,
        start_column,
        end_line: None,
        end_column: None,
        role: role.to_string(),
        label,
        origin: origin.to_string(),
        exactness: if start_column.is_some() {
            SourceSpanExactness::Range
        } else {
            SourceSpanExactness::Approximate
        },
        redaction_state: None,
        extra: Extra::new(),
    })
}

fn parse_colon_location(value: &str) -> Option<(&str, u64, u64)> {
    let value = value.trim();
    let (prefix, tail) = value.rsplit_once(':')?;
    let (path, line, column) = match (
        prefix.rsplit_once(':'),
        tail.parse::<u64>().ok().filter(|column| *column > 0),
    ) {
        (Some((path, line)), Some(column)) => {
            let line = line.parse::<u64>().ok().filter(|line| *line > 0)?;
            (path, line, column)
        }
        _ => {
            let (prefix, column) = prefix.rsplit_once(':')?;
            let (path, line) = prefix.rsplit_once(':')?;
            let line = line.parse::<u64>().ok().filter(|line| *line > 0)?;
            let column = column.parse::<u64>().ok().filter(|column| *column > 0)?;
            (path, line, column)
        }
    };
    (!path.is_empty() && !path.contains(char::is_whitespace)).then_some((path, line, column))
}

fn diff_path(value: &str) -> Option<String> {
    let path = value.split_whitespace().next()?;
    (!matches!(path, "/dev/null" | "a/dev/null" | "b/dev/null"))
        .then(|| {
            path.strip_prefix("a/")
                .or_else(|| path.strip_prefix("b/"))
                .unwrap_or(path)
        })
        .map(str::to_string)
}

fn diff_hunk_lines(value: &str) -> Option<(u64, u64)> {
    let hunk = value.strip_prefix("@@ ")?.split_once(" @@")?.0;
    let mut ranges = hunk.split_whitespace();
    let old = ranges.next()?.strip_prefix('-')?;
    let new = ranges.next()?.strip_prefix('+')?;
    Some((
        range_start(old)
            .parse::<u64>()
            .ok()
            .filter(|line| *line > 0)?,
        range_start(new)
            .parse::<u64>()
            .ok()
            .filter(|line| *line > 0)?,
    ))
}

fn range_start(range: &str) -> &str {
    range.split_once(',').map_or(range, |(start, _)| start)
}

fn span_label(map: &Map<String, Value>) -> Option<String> {
    let label = ["label", "message", "text"]
        .into_iter()
        .find_map(|key| map.get(key))
        .and_then(|value| match value {
            Value::String(text) => Some(text.as_str()),
            Value::Object(object) => object
                .get("text")
                .or_else(|| object.get("message"))
                .and_then(Value::as_str),
            _ => None,
        })?;
    (!contains_redaction_marker(label)).then(|| truncate_span_label(label))
}

fn contains_redaction_marker(value: &str) -> bool {
    value.contains("[REDACTED:") || value.contains("\u{00ab}redacted\u{00bb}")
}

fn truncate_span_label(value: &str) -> String {
    const LIMIT: usize = 500;
    if value.chars().count() <= LIMIT {
        return value.to_string();
    }
    let mut output = value.chars().take(LIMIT - 3).collect::<String>();
    output.push_str("...");
    output
}

fn field_u64(map: &Map<String, Value>, names: &[&str]) -> Option<u64> {
    names
        .iter()
        .find_map(|name| map.get(*name).and_then(Value::as_u64))
}

fn normalize_workspace_path(raw: &str, workspace_root: Option<&Path>) -> Option<String> {
    if raw.is_empty()
        || raw.contains('\0')
        || raw.contains("[REDACTED:")
        || raw.contains("\u{00ab}redacted\u{00bb}")
    {
        return None;
    }
    let normalized = raw.replace('\\', "/");
    let absolute = normalized.starts_with('/')
        || normalized.starts_with("//")
        || normalized.as_bytes().get(1) == Some(&b':');
    let relative = if absolute {
        let root = workspace_root?.to_string_lossy().replace('\\', "/");
        let root = normalize_path_components(&root, true)?;
        let absolute = normalize_path_components(&normalized, true)?;
        absolute
            .strip_prefix(&format!("{root}/"))
            .or_else(|| (absolute == root).then_some(""))?
            .to_string()
    } else {
        normalized
    };
    normalize_path_components(&relative, false)
}

fn normalize_path_components(raw: &str, absolute: bool) -> Option<String> {
    let mut output = Vec::new();
    for component in raw.split('/') {
        match component {
            "" | "." => {}
            ".." => return None,
            value => output.push(value),
        }
    }
    let joined = output.join("/");
    if absolute {
        (!joined.is_empty()).then(|| format!("/{joined}"))
    } else {
        (!joined.is_empty()).then_some(joined)
    }
}

fn safe_external_uri(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > 2_048
        || raw.contains(char::is_whitespace)
        || raw.contains("[REDACTED:")
        || raw.contains("\u{00ab}redacted\u{00bb}")
    {
        return None;
    }
    let colon = raw.find(':')?;
    let scheme = &raw[..colon];
    if scheme.is_empty()
        || scheme == "file"
        || !scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return None;
    }
    Some(raw.to_string())
}

/// Generic identities intentionally preserve every non-whitespace character in
/// the selected message. Domain packs may introduce proven templates later;
/// generic value stripping would merge distinct failures.
const MAX_IDENTITY_CHARS: usize = 1_024;

/// Compute a cross-observation fingerprint from an already-redacted value.
/// The hashed bytes are canonical JSON with explicitly tagged components;
/// delimiter concatenation cannot make component boundaries ambiguous.
pub fn fingerprint_finding(
    kind: &str,
    provider: &str,
    value: &Value,
    primary_span: Option<&SourceSpan>,
    selectors: Option<&BTreeMap<String, String>>,
    identity: &FindingIdentityContext,
) -> Option<String> {
    let message = identity_component(value, selectors, "message_template")
        .or_else(|| message_component(value))?;
    let message = canonical_identity_text(&message);
    if message.is_empty() {
        return None;
    }

    let subject = identity_component(value, selectors, "subject").or_else(|| {
        named_identity_component(
            value,
            &[
                "nodeid",
                "node_id",
                "test_id",
                "ruleId",
                "rule_id",
                "diagnostic_code",
                "code",
            ],
        )
    });
    let diagnostic_type = identity_component(value, selectors, "diagnostic_type").or_else(|| {
        named_identity_component(
            value,
            &["exception_type", "diagnostic_type", "error_type", "type"],
        )
    });
    // File is a fallback subject only; raw line/column values never take part
    // in cross-run equivalence.
    let file = if subject.is_none() {
        identity_component(value, selectors, "file").or_else(|| {
            primary_span.and_then(|span| span.path.clone().or_else(|| span.uri.clone()))
        })
    } else {
        None
    };

    let mut components = Vec::new();
    push_identity_component(&mut components, "finding_kind", kind);
    push_identity_component(&mut components, "classifier", provider);
    if let Some(value) = identity.provider.as_deref() {
        push_identity_component(&mut components, "provider", value);
    }
    if let Some(value) = identity.parser.as_deref() {
        push_identity_component(&mut components, "parser", value);
    }
    if let Some(value) = identity.lens.as_deref() {
        push_identity_component(&mut components, "lens", value);
    }
    if let Some(value) = subject
        .as_deref()
        .map(canonical_identity_text)
        .filter(|value| !value.is_empty())
    {
        push_identity_component(&mut components, "subject", &value);
    }
    if let Some(value) = diagnostic_type
        .as_deref()
        .map(canonical_identity_text)
        .filter(|value| !value.is_empty())
    {
        push_identity_component(&mut components, "diagnostic_type", &value);
    }
    if let Some(value) = file
        .as_deref()
        .map(canonical_identity_text)
        .filter(|value| !value.is_empty())
    {
        push_identity_component(&mut components, "file", &value);
    }
    push_identity_component(&mut components, "message_template", &message);

    let mut document = BTreeMap::new();
    document.insert(
        "algorithm".to_string(),
        Value::String("prog.finding_identity.v1".to_string()),
    );
    document.insert("components".to_string(), Value::Array(components));
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&document).expect("identity document serializes"));
    Some(format!("sha256:{:x}", hash.finalize()))
}

fn push_identity_component(components: &mut Vec<Value>, tag: &str, value: &str) {
    let mut component = BTreeMap::new();
    component.insert("tag".to_string(), Value::String(tag.to_string()));
    component.insert("value".to_string(), Value::String(value.to_string()));
    components.push(serde_json::to_value(component).expect("identity component serializes"));
}

fn identity_component(
    value: &Value,
    selectors: Option<&BTreeMap<String, String>>,
    key: &str,
) -> Option<String> {
    let pointer = selectors?.get(key)?;
    pointer::get(value, pointer)
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn message_component(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Object(object) => ["message", "reason", "summary"]
            .into_iter()
            .find_map(|field| {
                object
                    .get(field)
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            }),
        _ => None,
    }
}

fn named_identity_component(value: &Value, names: &[&str]) -> Option<String> {
    let object = value.as_object()?;
    names.iter().find_map(|name| {
        object
            .get(*name)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    })
}

fn canonical_identity_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_IDENTITY_CHARS)
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct Signal {
    kind: &'static str,
    confidence: f64,
    reason: &'static str,
    title: &'static str,
    severity: Option<&'static str>,
    source: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoalIntent {
    RootCause,
    TestFailure,
    SummarizeIssues,
    Security,
    Logs,
    DiffReview,
    General,
}

impl GoalIntent {
    fn from_text(goal: &str) -> Self {
        let normalized = normalize_text(goal);
        if normalized.contains("root cause")
            || normalized.contains("why")
            || normalized.contains("debug")
            || normalized.contains("fix")
        {
            Self::RootCause
        } else if normalized.contains("test")
            || normalized.contains("pytest")
            || normalized.contains("cargo")
            || normalized.contains("fail")
        {
            Self::TestFailure
        } else if normalized.contains("issue")
            || normalized.contains("summar")
            || normalized.contains("triage")
        {
            Self::SummarizeIssues
        } else if normalized.contains("security")
            || normalized.contains("secret")
            || normalized.contains("vulnerab")
            || normalized.contains("cve")
        {
            Self::Security
        } else if normalized.contains("log") {
            Self::Logs
        } else if normalized.contains("diff") || normalized.contains("review") {
            Self::DiffReview
        } else {
            Self::General
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::RootCause => "root_cause",
            Self::TestFailure => "test_failure",
            Self::SummarizeIssues => "summarize_issues",
            Self::Security => "security",
            Self::Logs => "logs",
            Self::DiffReview => "diff_review",
            Self::General => "general",
        }
    }
}

/// What one scan could not examine.
#[derive(Debug, Default)]
struct ScanGaps {
    /// Path at which the node budget ran out.
    stopped_at: Option<String>,
    /// First path below the depth bound, and how many values were cut there.
    too_deep: Option<(String, usize)>,
    /// First text of which only a window was kept: path, missing, total lines.
    unkept: Option<(String, u64, u64)>,
}

impl ScanGaps {
    fn into_sentences(self) -> Vec<String> {
        let mut sentences = Vec::new();
        if let Some(path) = self.stopped_at {
            sentences.push(format!(
                "finding scan stopped after {MAX_SCAN_NODES} values at '{path}'; later values were not checked for failures, so narrow --path to scan them"
            ));
        }
        if let Some((path, count)) = self.too_deep {
            sentences.push(format!(
                "{count} value(s) nested more than {MAX_FINDING_DEPTH} levels below the scan root were not checked for failures, first at '{path}'; use --path to scan them"
            ));
        }
        if let Some((path, missing, total)) = self.unkept {
            let path = if path.is_empty() { "/" } else { &path };
            sentences.push(format!(
                "{missing} of {total} text lines at '{path}' were not kept and not checked for failures; capture the output with `prog run` to keep every line"
            ));
        }
        sentences
    }
}

/// One bounded walk over a redacted payload that collects failure candidates.
struct Scanner<'a, 'o> {
    workspace_root: Option<&'o Path>,
    kind: Option<&'o str>,
    candidates: Vec<Candidate<'a>>,
    visited: usize,
    gaps: ScanGaps,
    /// See [`junit_passing_case_lines`].
    passing_case_lines: HashMap<usize, bool>,
    is_junit_report: bool,
}

impl<'a, 'o> Scanner<'a, 'o> {
    fn new(options: &'o FindingOptions) -> Self {
        Self {
            workspace_root: options.workspace_root.as_deref(),
            kind: options.kind.as_deref(),
            candidates: Vec::new(),
            visited: 0,
            gaps: ScanGaps::default(),
            passing_case_lines: HashMap::new(),
            is_junit_report: false,
        }
    }

    fn wants(&self, signal: Signal) -> bool {
        self.kind
            .is_none_or(|kind| finding_kind_matches(signal.kind, signal.severity, kind))
    }

    fn push(&mut self, path: &str, evidence: Evidence<'a>, signal: Signal) {
        if self.wants(signal) {
            self.candidates.push(Candidate::from_signal(
                path.to_string(),
                evidence,
                signal,
                self.workspace_root,
            ));
        }
    }

    /// Count one value or text line. Returns `false` when the budget is spent.
    fn count(&mut self, path: &str) -> bool {
        if self.visited >= MAX_SCAN_NODES {
            self.gaps.stopped_at.get_or_insert_with(|| path.to_string());
            return false;
        }
        self.visited += 1;
        true
    }

    fn exhausted(&self) -> bool {
        self.gaps.stopped_at.is_some()
    }

    fn run_signals(&mut self, value: &'a Value, path: &str) {
        let Value::Object(map) = value else {
            return;
        };
        if let Some(command) = map.get("command")
            && let Value::Object(fields) = command
        {
            self.command_signals(command, fields, &pointer::push(path, "command"));
        }
        if let Some(sections) = map.get("failure_sections").and_then(Value::as_array) {
            self.failure_sections(sections, &pointer::push(path, "failure_sections"));
        }
    }

    fn command_signals(&mut self, command: &'a Value, fields: &'a Map<String, Value>, path: &str) {
        if fields.get("timed_out").and_then(Value::as_bool) == Some(true) {
            self.push(
                path,
                Evidence::Value(command),
                Signal {
                    kind: "command_timeout",
                    confidence: 0.98,
                    reason: "command metadata reports a timeout",
                    title: "command timed out",
                    severity: Some("error"),
                    source: "generic.run.command",
                },
            );
        }
        if let Some(message) = fields.get("spawn_error")
            && message.as_str().is_some_and(|message| !message.is_empty())
        {
            self.push(
                &pointer::push(path, "spawn_error"),
                Evidence::Value(message),
                Signal {
                    kind: "command_spawn_error",
                    confidence: 0.98,
                    reason: "command metadata reports a spawn error",
                    title: "command spawn error",
                    severity: Some("error"),
                    source: "generic.run.command",
                },
            );
        }
        if fields.get("success").and_then(Value::as_bool) == Some(false) {
            self.push(
                path,
                Evidence::Value(command),
                Signal {
                    kind: "nonzero_exit",
                    confidence: 0.72,
                    reason: "command metadata reports an unsuccessful exit",
                    title: "command exited unsuccessfully",
                    severity: Some("error"),
                    source: "generic.run.command",
                },
            );
        }
    }

    fn failure_sections(&mut self, sections: &'a [Value], path: &str) {
        for (index, section) in sections.iter().enumerate() {
            let section_path = pointer::push(path, &index.to_string());
            if !self.count(&section_path) {
                return;
            }
            let Value::Object(map) = section else {
                continue;
            };
            let kind = map.get("kind").and_then(Value::as_str).unwrap_or("generic");
            let signal = failure_section_signal(kind, &section_text(map));
            if !self.wants(signal) {
                continue;
            }
            let priority = map.get("priority").and_then(Value::as_u64).unwrap_or(60);
            let mut candidate = Candidate::from_signal(
                section_path,
                Evidence::Value(section),
                signal,
                self.workspace_root,
            );
            candidate.confidence =
                (0.78 + priority.min(100) as f64 * 0.002).clamp(signal.confidence, 0.99);
            candidate.reason = Some(failure_section_reason(map, signal.reason));
            candidate.line_range = line_range(map);
            if let Some(safe_kind) = allowlisted_identifier(kind, SAFE_SECTION_KINDS) {
                candidate
                    .extra
                    .insert("section_kind".to_string(), json!(safe_kind));
            }
            if let Some(stream) = map
                .get("stream")
                .and_then(Value::as_str)
                .and_then(|stream| allowlisted_identifier(stream, SAFE_SECTION_STREAMS))
            {
                candidate.extra.insert("stream".to_string(), json!(stream));
            }
            candidate
                .extra
                .insert("priority".to_string(), json!(priority));
            self.candidates.push(candidate);
        }
    }

    fn visit(&mut self, value: &'a Value, path: &str, depth: usize) {
        if depth > MAX_FINDING_DEPTH {
            self.gaps
                .too_deep
                .get_or_insert_with(|| (path.to_string(), 0))
                .1 += 1;
            return;
        }
        if !self.count(path) {
            return;
        }
        match value {
            Value::Object(map) => self.visit_object(value, map, path, depth),
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    self.visit(child, &pointer::push(path, &index.to_string()), depth + 1);
                    if self.exhausted() {
                        return;
                    }
                }
            }
            Value::String(text) => self.visit_text(value, text, path),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn visit_object(
        &mut self,
        value: &'a Value,
        map: &'a Map<String, Value>,
        path: &str,
        depth: usize,
    ) {
        if let Some(runs) = sarif_runs(map) {
            let runs_path = pointer::push(path, "runs");
            self.visit_sarif(runs, &runs_path, path, value, depth + 1);
            return;
        }
        if let Some((missing, total)) = unkept_text_lines(map) {
            self.gaps
                .unkept
                .get_or_insert_with(|| (path.to_string(), missing, total));
        }
        if object_reports_failure(map) {
            self.push(
                path,
                Evidence::Value(value),
                Signal {
                    kind: "diagnostic",
                    confidence: 0.68,
                    reason: "object severity indicates an error or failure",
                    title: "error diagnostic",
                    severity: Some("error"),
                    source: "generic.object.severity",
                },
            );
        } else if let Some(signal) = outcome_signal(map, path) {
            self.push(path, Evidence::Value(value), signal);
        }
        let names_a_passed_test = is_passed_jest_assertion(map);
        let windows_are_copies = keeps_full_text(map);
        let run_payload = map.get("format").and_then(Value::as_str) == Some("run");
        for (key, child) in map {
            // These are derived representations of evidence that is already
            // traversed through the canonical stream text or the run-specific
            // failure-section collector. Reclassifying them creates duplicate
            // occurrences with path-dependent identity.
            if (windows_are_copies && matches!(key.as_str(), "head" | "tail"))
                || (run_payload && matches!(key.as_str(), "combined" | "failure_sections"))
                || (key == crate::coding_provider::MORE_TESTS
                    && path.ends_with("/provider/normalized"))
            {
                continue;
            }
            // Notes that prog's own parser wrote are in the response's
            // `warnings` already; the program did not print them.
            if key == "warnings"
                && map.get("schema").and_then(Value::as_str) == Some("prog.coding_provider")
            {
                continue;
            }
            // What a test is called says nothing about its result.
            if names_a_passed_test
                && matches!(key.as_str(), "title" | "fullName" | "ancestorTitles")
            {
                continue;
            }
            // The JUnit parser's tally of the cases listed next to it.
            if key == "counts" && is_junit_report(map) {
                continue;
            }
            let child_path = pointer::push(path, key);
            let key_signal = key_signal(key, child);
            if let Some(signal) = key_signal
                && self.wants(signal)
            {
                let mut candidate = Candidate::from_signal(
                    child_path.clone(),
                    Evidence::Value(child),
                    signal,
                    self.workspace_root,
                );
                candidate.inherit_source_spans(value, self.workspace_root);
                candidate.identity = Evidence::Value(value);
                self.candidates.push(candidate);
            }
            let key_already_classifies_string = key_signal.is_some_and(|key_signal| {
                child
                    .as_str()
                    .and_then(string_signal)
                    .is_some_and(|string_signal| string_signal.kind == key_signal.kind)
            });
            if !key_already_classifies_string {
                self.visit(child, &child_path, depth + 1);
            }
            if self.exhausted() {
                return;
            }
        }
    }

    /// Whether `path` is a report line that only passing cases touch, and if so
    /// whether the line begins inside one of them.
    fn starts_in_passing_case(&self, path: &str) -> Option<bool> {
        if self.passing_case_lines.is_empty() {
            return None;
        }
        let index = path.strip_prefix("/lines/")?.strip_suffix("/text")?;
        self.passing_case_lines
            .get(&pointer::array_index(index)?)
            .copied()
    }

    fn visit_text(&mut self, value: &'a Value, text: &'a str, path: &str) {
        // Command argv is provenance, not observed output. Treating a shell
        // snippet containing words like "error" as causal evidence creates
        // false findings and can outrank the actual stream data.
        if is_command_argv_path(path) {
            return;
        }
        if let Some(starts_inside) = self.starts_in_passing_case(path)
            && string_signal(&text_outside_test_cases(text, starts_inside)).is_none()
        {
            return;
        }
        if is_canonical_text_path(path) {
            let mut emitted = false;
            for (index, line) in text.lines().enumerate() {
                if index > 0 && !self.count(path) {
                    break;
                }
                let Some(signal) = string_signal(line) else {
                    continue;
                };
                emitted = true;
                if !self.wants(signal) {
                    continue;
                }
                let mut candidate = Candidate::from_signal(
                    path.to_string(),
                    Evidence::Line(line),
                    signal,
                    self.workspace_root,
                );
                candidate.line_range = Some(LineRange {
                    start: index as u64 + 1,
                    end: index as u64 + 1,
                    extra: Extra::new(),
                });
                self.candidates.push(candidate);
            }
            // Every line was judged above, each with its own identity. Only diff
            // headers can span lines (`--- a` after a line break).
            if emitted || !is_diff_hunk(text) {
                return;
            }
        }
        if is_name_path(path)
            && (!text.contains(char::is_whitespace)
                || (self.is_junit_report && path.starts_with("/testcases/")))
        {
            // The name of a test or file says what it is about, not what
            // happened to it: `returns_error_when_login_failed`.
            return;
        }
        if let Some(signal) = string_signal(text) {
            self.push(path, Evidence::Value(value), signal);
        }
    }

    /// SARIF states each result's severity, so words in its message and in rule
    /// descriptions never decide it. Only what lies in `scope` is reported.
    fn visit_sarif(
        &mut self,
        runs: &'a [Value],
        path: &str,
        scope: &str,
        scoped: &'a Value,
        depth: usize,
    ) {
        let covers = |outer: &str, inner: &str| {
            inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        for (index, run) in runs.iter().enumerate() {
            let run_path = pointer::push(path, &index.to_string());
            let defaults = sarif_rule_levels(run);
            let results = run.get("results").and_then(Value::as_array);
            let results_path = pointer::push(&run_path, "results");
            for (index, result) in results.into_iter().flatten().enumerate() {
                let result_path = pointer::push(&results_path, &index.to_string());
                if !self.count(&result_path) {
                    return;
                }
                if covers(scope, &result_path)
                    && let Some(signal) = sarif_result_signal(result, &defaults)
                {
                    self.push(&result_path, Evidence::Value(result), signal);
                }
            }
            let invocations = run.get("invocations").and_then(Value::as_array);
            let invocations_path = pointer::push(&run_path, "invocations");
            for (index, invocation) in invocations.into_iter().flatten().enumerate() {
                let invocation_path = pointer::push(&invocations_path, &index.to_string());
                if !covers(scope, &invocation_path) {
                    if covers(&invocation_path, scope) {
                        self.visit(scoped, scope, depth + 3);
                    }
                    continue;
                }
                if invocation.get("executionSuccessful") == Some(&Value::Bool(false)) {
                    self.push(
                        &invocation_path,
                        Evidence::Value(invocation),
                        Signal {
                            kind: "diagnostic",
                            confidence: 0.8,
                            reason: "the analysis tool reports that it did not finish successfully",
                            title: "analysis did not complete",
                            severity: Some("error"),
                            source: "generic.sarif.invocation",
                        },
                    );
                }
                self.visit(invocation, &invocation_path, depth + 3);
                if self.exhausted() {
                    return;
                }
            }
        }
    }
}

/// The runs of a SARIF log, or `None` for any other object.
fn sarif_runs(map: &Map<String, Value>) -> Option<&Vec<Value>> {
    let runs = map.get("runs")?.as_array()?;
    let declares_sarif = map
        .get("$schema")
        .and_then(Value::as_str)
        .is_some_and(|schema| schema.to_ascii_lowercase().contains("sarif"))
        || (map.get("version").is_some_and(Value::is_string)
            && runs
                .iter()
                .any(|run| run.pointer("/tool/driver").is_some_and(Value::is_object)));
    declares_sarif.then_some(runs)
}

/// Paths of the results that a SARIF log itself dismisses: passed checks,
/// results gone since the baseline, and accepted suppressions.
pub(crate) fn dismissed_sarif_results(payload: &Value) -> Vec<String> {
    let runs = payload.as_object().and_then(sarif_runs);
    let mut dismissed = Vec::new();
    for (run_index, run) in runs.into_iter().flatten().enumerate() {
        let results = run.get("results").and_then(Value::as_array);
        for (index, result) in results.into_iter().flatten().enumerate() {
            if !sarif_result_applies(result) || sarif_result_is_suppressed(result) {
                dismissed.push(format!("/runs/{run_index}/results/{index}"));
            }
        }
    }
    dismissed
}

/// Whether a SARIF result reports a problem that is there now.
fn sarif_result_applies(result: &Value) -> bool {
    let text = |key: &str| result.get(key).and_then(Value::as_str);
    text("kind").is_none_or(|kind| kind == "fail") && text("baselineState") != Some("absent")
}

fn sarif_result_is_suppressed(result: &Value) -> bool {
    result
        .get("suppressions")
        .and_then(Value::as_array)
        .is_some_and(|suppressions| {
            !suppressions.is_empty()
                && suppressions.iter().all(|suppression| {
                    suppression
                        .get("status")
                        .and_then(Value::as_str)
                        .is_none_or(|status| status == "accepted")
                })
        })
}

/// Default levels of the rules a SARIF run declares, by rule id.
fn sarif_rule_levels(run: &Value) -> BTreeMap<&str, &str> {
    let driver = run.pointer("/tool/driver");
    let extensions = run
        .pointer("/tool/extensions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    driver
        .into_iter()
        .chain(extensions)
        .filter_map(|component| component.get("rules").and_then(Value::as_array))
        .flatten()
        .filter_map(|rule| {
            Some((
                rule.get("id")?.as_str()?,
                rule.pointer("/defaultConfiguration/level")?.as_str()?,
            ))
        })
        .collect()
}

/// Severity of one SARIF result. An omitted `level` takes the rule's default,
/// then `warning`; a result that is not a failure (`kind: pass`) has none.
fn sarif_result_signal(result: &Value, defaults: &BTreeMap<&str, &str>) -> Option<Signal> {
    let text = |pointer: &str| result.pointer(pointer).and_then(Value::as_str);
    if !sarif_result_applies(result) {
        return None;
    }
    let level = text("/level").unwrap_or_else(|| {
        text("/ruleId")
            .or_else(|| text("/rule/id"))
            .and_then(|rule| defaults.get(rule).copied())
            .unwrap_or("warning")
    });
    let suppressed = sarif_result_is_suppressed(result);
    let (kind, confidence, reason, title, severity) = match level {
        "error" | "warning" if suppressed => (
            "diagnostic",
            0.3,
            "analysis result is suppressed in the source or the tool configuration",
            "suppressed analysis result",
            "info",
        ),
        "error" => (
            "diagnostic",
            0.9,
            "analysis result has the level error",
            "analysis error",
            "error",
        ),
        "warning" => (
            "warning",
            0.6,
            "analysis result has the level warning",
            "analysis warning",
            "warning",
        ),
        _ => return None,
    };
    Some(Signal {
        kind,
        confidence,
        reason,
        title,
        severity: Some(severity),
        source: "generic.sarif.level",
    })
}

/// Known-safe stream identifiers that may be echoed into finding metadata.
/// Anything else is omitted so a payload-controlled stream value cannot carry
/// a secret the persistence value-redactor did not classify as high-confidence
/// into the agent-facing `extra`/`reason`.
const SAFE_SECTION_STREAMS: &[&str] = &[
    "stdout",
    "stderr",
    "combined",
    "all",
    "stdout_head",
    "stderr_head",
    "stdout_tail",
    "stderr_tail",
    "combined_head",
    "combined_tail",
];

/// Known-safe upstream section-kind labels that may be echoed into finding
/// metadata. Exotic or attacker-controlled kinds are omitted for the same
/// reason as `SAFE_SECTION_STREAMS`.
const SAFE_SECTION_KINDS: &[&str] = &[
    "generic",
    "timeout",
    "spawn_error",
    "build",
    "compile",
    "rust_compile",
    "test",
    "python",
    "rust",
    "go",
    "c",
    "cpp",
    "csharp",
    "java",
    "javascript",
    "typescript",
    "ruby",
    "kotlin",
    "swift",
    "php",
    "scala",
    "exception",
    "diagnostic",
    "warning",
    "error",
];

/// Return the identifier only when it exactly matches a known-safe label, so
/// payload-controlled text is never echoed verbatim into agent-facing metadata.
fn allowlisted_identifier<'a>(value: &'a str, allowed: &[&'static str]) -> Option<&'a str> {
    allowed.contains(&value).then_some(value)
}

fn failure_section_signal(kind: &str, text: &str) -> Signal {
    let lower = normalize_text(text);
    if kind == "timeout" {
        Signal {
            kind: "command_timeout",
            confidence: 0.98,
            reason: "run failure section reports a timeout",
            title: "command timed out",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else if kind == "spawn_error" {
        Signal {
            kind: "command_spawn_error",
            confidence: 0.98,
            reason: "run failure section reports a spawn error",
            title: "command spawn error",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else if lower.contains("error[") {
        Signal {
            kind: "rust_compile_error",
            confidence: 0.94,
            reason: "run failure section contains a Rust compiler diagnostic",
            title: "Rust compiler diagnostic",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else if lower.contains("panicked at") {
        Signal {
            kind: "rust_panic",
            confidence: 0.92,
            reason: "run failure section contains a Rust panic",
            title: "Rust panic",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else if lower.contains("traceback (most recent call last)") {
        Signal {
            kind: "python_traceback",
            confidence: 0.92,
            reason: "run failure section contains a Python traceback",
            title: "Python traceback",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else if lower.contains("assertionerror") || lower.contains("assertion failed") {
        Signal {
            kind: "test_failure",
            confidence: 0.9,
            reason: "run failure section contains an assertion failure",
            title: "test assertion failure",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else if is_compile_error(&lower) {
        // Generic build/compile framing (cargo/rustc/gmake/ninja). Placed AFTER
        // rust_compile_error so an `error[E0308]` diagnostic is not double-counted.
        Signal {
            kind: "compile_error",
            confidence: 0.9,
            reason: "run failure section contains a build or compile error",
            title: "compile error",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else if is_test_name(&lower) {
        Signal {
            kind: "test_name",
            confidence: 0.82,
            reason: "run failure section references a failing test",
            title: "failing test",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else if lower.contains("exception") {
        Signal {
            kind: "exception",
            confidence: 0.84,
            reason: "run failure section contains an exception",
            title: "exception",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    } else {
        Signal {
            kind: "stderr_error",
            confidence: 0.78,
            reason: "run failure section contains captured diagnostics",
            title: "failure diagnostics",
            severity: Some("error"),
            source: "generic.run.failure_sections",
        }
    }
}

fn failure_section_reason(section: &Map<String, Value>, fallback: &str) -> String {
    // Only interpolate a stream identifier when it is a known-safe label; a
    // payload-controlled stream value could otherwise echo a secret the value
    // redactor did not classify as high-confidence into the agent-facing reason.
    let stream = section
        .get("stream")
        .and_then(Value::as_str)
        .and_then(|s| allowlisted_identifier(s, SAFE_SECTION_STREAMS));
    let line_start = section.get("line_start").and_then(Value::as_u64);
    let line_end = section.get("line_end").and_then(Value::as_u64);
    match (stream, line_start, line_end) {
        (Some(stream), Some(start), Some(end)) => {
            format!("{fallback}; inspect {stream} lines {start}-{end}")
        }
        _ => fallback.to_string(),
    }
}

fn section_text(section: &Map<String, Value>) -> String {
    section
        .get("lines")
        .and_then(Value::as_array)
        .map(|lines| {
            lines
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn line_range(map: &Map<String, Value>) -> Option<LineRange> {
    Some(LineRange {
        start: map.get("line_start")?.as_u64()?,
        end: map.get("line_end")?.as_u64()?,
        extra: Extra::new(),
    })
}

/// A stream's canonical text field, classified line by line.
fn is_canonical_text_path(path: &str) -> bool {
    path.ends_with("/text")
}

fn object_reports_failure(map: &Map<String, Value>) -> bool {
    map.get("severity")
        .or_else(|| map.get("level"))
        .or_else(|| map.get("status"))
        .and_then(Value::as_str)
        .map(normalize_text)
        .is_some_and(|value| {
            matches!(
                value.as_str(),
                "error" | "err" | "failed" | "failure" | "critical" | "fatal"
            )
        })
}

/// A failure that an object states in the fixed form of a known format: a
/// numeric log level, a test event, or the outcome of a request or CI job.
fn outcome_signal(map: &Map<String, Value>, path: &str) -> Option<Signal> {
    let text = |key: &str| map.get(key).and_then(Value::as_str);
    let number = |key: &str| map.get(key).and_then(Value::as_u64);
    let log = |is_fatal: bool, reason: &'static str| Signal {
        kind: if is_fatal { "log_fatal" } else { "log_error" },
        confidence: if is_fatal { 0.82 } else { 0.72 },
        reason,
        title: if is_fatal { "log fatal" } else { "log error" },
        severity: Some(if is_fatal { "fatal" } else { "error" }),
        source: "generic.object.level",
    };
    // pino and bunyan. Other documents have numeric levels too.
    let is_log_record = text("msg").is_some()
        || (map.contains_key("time") && (map.contains_key("pid") || map.contains_key("hostname")));
    if let Some(level @ (50 | 60)) = number("level")
        && is_log_record
    {
        return Some(log(
            level == 60,
            "log record has the numeric level 50 (error) or 60 (fatal)",
        ));
    }
    // OpenTelemetry: 17 to 20 are ERROR, 21 to 24 are FATAL. A severity text
    // next to the number is reported at its own path.
    if let Some(severity @ 17..=24) = number("severityNumber").or(number("severity_number"))
        && !["severityText", "severity_text"]
            .iter()
            .any(|key| text(key).is_some_and(|level| string_signal(level).is_some()))
    {
        return Some(log(
            severity > 20,
            "OpenTelemetry severity number is 17 (error) or higher",
        ));
    }
    if text("Action") == Some("fail") && (text("Package").is_some() || text("Test").is_some()) {
        return Some(Signal {
            kind: "test_failure",
            confidence: 0.8,
            reason: "go test event reports a failed test or package",
            title: "failed test",
            severity: Some("error"),
            source: "generic.object.outcome",
        });
    }
    let is_unsuccessful = ["success", "ok"]
        .iter()
        .any(|key| map.get(*key) == Some(&Value::Bool(false)));
    // prog reports the exit of its own command as `nonzero_exit`, and a field
    // that names the error is the better evidence.
    let is_reported_elsewhere = path.ends_with("/command")
        || map.iter().any(|(key, child)| {
            key_signal(key, child).is_some_and(|signal| signal.severity == Some("error"))
        });
    (text("conclusion") == Some("failure") || (is_unsuccessful && !is_reported_elsewhere))
        .then_some(Signal {
            kind: "diagnostic",
            confidence: 0.66,
            reason: "object states that the operation did not succeed",
            title: "unsuccessful result",
            severity: Some("error"),
            source: "generic.object.outcome",
        })
}

/// An entry of `assertionResults` in Jest's or Vitest's JSON report.
fn is_passed_jest_assertion(map: &Map<String, Value>) -> bool {
    map.get("status").and_then(Value::as_str) == Some("passed")
        && (map.contains_key("ancestorTitles") || map.contains_key("fullName"))
}

fn key_signal(key: &str, value: &Value) -> Option<Signal> {
    if key == "failure_sections" || is_absent_value(value) {
        return None;
    }
    let normalized = normalize_key(key);
    let names_failure = ["error", "failure", "failed", "exception", "warning"]
        .iter()
        .any(|term| normalized.contains(term));
    if names_failure && is_failure_setting_key(key) {
        None
    } else if names_failure && value.is_number() && is_metric_key(key) {
        // A rate or threshold is healthy or not depending on its normal range,
        // which the payload does not state. Show it without calling it an error.
        Some(Signal {
            kind: "error_metric",
            confidence: 0.3,
            reason: "numeric field measures or limits failures; compare it with its normal range",
            title: "error metric",
            severity: Some("info"),
            source: "generic.field_name",
        })
    } else if normalized.contains("error") {
        Some(Signal {
            kind: "generic_error_field",
            confidence: 0.72,
            reason: "field name indicates error evidence",
            title: "error field",
            severity: Some("error"),
            source: "generic.field_name",
        })
    } else if normalized.contains("failure") || normalized.contains("failed") {
        Some(Signal {
            kind: "test_failure",
            confidence: 0.7,
            reason: "field name indicates failure evidence",
            title: "failure field",
            severity: Some("error"),
            source: "generic.field_name",
        })
    } else if normalized.contains("exception") {
        Some(Signal {
            kind: "exception",
            confidence: 0.72,
            reason: "field name indicates exception evidence",
            title: "exception field",
            severity: Some("error"),
            source: "generic.field_name",
        })
    } else if normalized.contains("diagnostic") {
        Some(Signal {
            kind: "diagnostic",
            confidence: 0.62,
            reason: "field name indicates diagnostic evidence",
            title: "diagnostic field",
            severity: Some("error"),
            source: "generic.field_name",
        })
    } else if normalized.contains("warning") {
        Some(Signal {
            kind: "warning",
            confidence: 0.42,
            reason: "field name indicates warning evidence",
            title: "warning field",
            severity: Some("warning"),
            source: "generic.field_name",
        })
    } else if (normalized.contains("diff")
        || normalized.contains("patch")
        || normalized.contains("hunks"))
        && value.as_str().is_some_and(is_diff_hunk)
    {
        // Field name + value shape together indicate a unified diff hunk; a diff
        // is evidence to review, not an error, so severity stays None.
        value.as_str().map(|_| Signal {
            kind: "diff_hunk",
            confidence: 0.6,
            reason: "field name and value indicate a unified diff hunk",
            title: "diff hunk",
            severity: None,
            source: "generic.field_name",
        })
    } else if matches!(normalized.as_str(), "message" | "reason" | "summary") {
        value.as_str().and_then(string_signal)
    } else {
        None
    }
}

fn string_signal(text: &str) -> Option<Signal> {
    // A coloured `ERROR` is the same word.
    let text = &*crate::strip_terminal_escapes(text);
    let normalized = normalize_text(text);
    if normalized.contains("error[") {
        Some(Signal {
            kind: "rust_compile_error",
            confidence: 0.86,
            reason: "string contains a Rust compiler diagnostic marker",
            title: "Rust compiler diagnostic",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if normalized.contains("panicked at") {
        Some(Signal {
            kind: "rust_panic",
            confidence: 0.84,
            reason: "string contains a Rust panic marker",
            title: "Rust panic",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if normalized.contains("traceback (most recent call last)") {
        Some(Signal {
            kind: "stack_trace",
            confidence: 0.84,
            reason: "string contains a traceback marker",
            title: "stack trace",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if normalized.contains("assertionerror") || normalized.contains("assertion failed") {
        Some(Signal {
            kind: "test_failure",
            confidence: 0.8,
            reason: "string contains an assertion failure marker",
            title: "assertion failure",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if is_compile_error(&normalized) {
        // Generic build/compile framing (cargo/rustc/gmake/ninja). Placed AFTER
        // rust_compile_error (`error[`) so a rustc diagnostic is not double-counted,
        // and BEFORE the generic `error:`/` failed` stderr branch.
        Some(Signal {
            kind: "compile_error",
            confidence: 0.82,
            reason: "string contains a build or compile error marker",
            title: "compile error",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if is_failing_test_reference(text, &normalized) {
        Some(Signal {
            kind: "test_name",
            confidence: 0.74,
            reason: "string references a failing test",
            title: "failing test",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if text.lines().any(is_failed_test_line) {
        Some(Signal {
            kind: "test_failure",
            confidence: 0.8,
            reason: "string contains the result line of a failed test",
            title: "failed test",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if is_test_name(&normalized) {
        Some(Signal {
            kind: "test_reference",
            confidence: 0.5,
            reason: "string references a test without evidence that it failed",
            title: "test reference",
            severity: Some("info"),
            source: "generic.string_pattern",
        })
    } else if has_explicit_log_fatal_line(text) {
        // A FATAL/PANIC line reports an unrecoverable condition; an ERROR line
        // is frequently a retried, non-causal step. Ranking them equally buried
        // real root causes underneath transient retry noise, so they are now
        // distinct signals with distinct severities.
        Some(Signal {
            kind: "log_fatal",
            confidence: 0.82,
            reason: "string contains an explicit FATAL or PANIC log line",
            title: "log fatal",
            severity: Some("fatal"),
            source: "generic.string_pattern",
        })
    } else if has_explicit_log_error_line(text) {
        Some(Signal {
            kind: "log_error",
            confidence: 0.72,
            reason: "string contains an explicit ERROR log line",
            title: "log error",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if has_critical_or_crash_line(text) {
        Some(Signal {
            kind: "log_fatal",
            confidence: 0.8,
            reason: "string contains a CRITICAL log line or a crash marker",
            title: "log fatal",
            severity: Some("fatal"),
            source: "generic.string_pattern",
        })
    } else {
        // The remaining patterns are single words, which test names contain.
        word_signal(&without_passing_tests(text))
    }
}

fn word_signal(text: &str) -> Option<Signal> {
    let normalized = normalize_text(text);
    if affirms(&normalized, "exception") || names_an_error_type(text) {
        Some(Signal {
            kind: "exception",
            confidence: 0.7,
            reason: "string contains an exception marker",
            title: "exception",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if contains_label(&normalized, "error:")
        || contains_failure_word(text)
        || counts_failures(&normalized)
        || is_build_tool_failure(&normalized)
    {
        Some(Signal {
            kind: "stderr_error",
            confidence: 0.58,
            reason: "string contains generic error text",
            title: "error text",
            severity: Some("error"),
            source: "generic.string_pattern",
        })
    } else if is_diff_hunk(text) {
        // Unified-diff hunk markers. Diffs are evidence to review, not errors,
        // so severity stays None and confidence is intentionally moderate.
        Some(Signal {
            kind: "diff_hunk",
            confidence: 0.6,
            reason: "string contains unified diff hunk markers",
            title: "diff hunk",
            severity: None,
            source: "generic.string_pattern",
        })
    } else if contains_warning(&normalized) {
        Some(Signal {
            kind: "warning",
            confidence: 0.34,
            reason: "string contains warning text",
            title: "warning text",
            severity: Some("warning"),
            source: "generic.string_pattern",
        })
    } else {
        None
    }
}

fn is_command_argv_path(path: &str) -> bool {
    path.ends_with("/command/argv") || path.contains("/command/argv/")
}

fn score_candidate(candidate: &Candidate<'_>, intent: GoalIntent) -> f64 {
    let mut score = candidate.confidence;
    score += kind_bonus(candidate.signal.kind, intent);
    if candidate.signal.source == "generic.run.failure_sections" {
        score += 0.08;
    }
    if candidate.path.ends_with("/text") {
        score -= 0.04;
    }
    score.clamp(0.0, 1.25)
}

/// Goal-affinity weight for a finding kind.
///
/// Exposed for the lens merge in [`crate::lens`] so lens-provided findings
/// participate in goal-directed ordering. Lens findings previously sorted on
/// declared confidence alone, which made `--goal` inert for exactly the
/// payloads lenses cover (logs, test output).
pub(crate) fn goal_kind_bonus(kind: &str, goal: Option<&str>) -> f64 {
    kind_bonus(kind, GoalIntent::from_text(goal.unwrap_or("")))
}

fn kind_bonus(kind: &str, intent: GoalIntent) -> f64 {
    match intent {
        GoalIntent::RootCause => match kind {
            "rust_compile_error"
            | "compile_error"
            | "rust_panic"
            | "python_traceback"
            | "command_timeout"
            | "command_spawn_error"
            | "log_fatal"
            | "test_failure" => 0.12,
            "test_name" => 0.04,
            "diff_hunk" => -0.05,
            "nonzero_exit" => 0.02,
            "warning" => -0.08,
            _ => 0.04,
        },
        GoalIntent::TestFailure => match kind {
            "test_failure" | "rust_panic" | "python_traceback" | "rust_compile_error"
            | "compile_error" => 0.14,
            "test_name" => 0.10,
            "warning" => -0.08,
            _ => 0.02,
        },
        GoalIntent::SummarizeIssues => match kind {
            "generic_error_field" | "diagnostic" | "warning" => 0.06,
            _ => 0.0,
        },
        GoalIntent::Security => match kind {
            "generic_error_field" | "diagnostic" => 0.04,
            _ => 0.0,
        },
        GoalIntent::Logs => match kind {
            "log_fatal" => 0.10,
            "stack_trace" | "stderr_error" | "exception" | "warning" => 0.08,
            _ => 0.0,
        },
        GoalIntent::DiffReview => match kind {
            "diff_hunk" => 0.14,
            "diagnostic" | "warning" => 0.04,
            _ => 0.0,
        },
        GoalIntent::General => 0.0,
    }
}

fn compare_candidates(left: &Candidate<'_>, right: &Candidate<'_>) -> Ordering {
    let line = |candidate: &Candidate<'_>| candidate.line_range.as_ref().map(|range| range.start);
    right
        .score
        .partial_cmp(&left.score)
        .unwrap_or(Ordering::Equal)
        .then_with(|| {
            right
                .confidence
                .partial_cmp(&left.confidence)
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| left.path.cmp(&right.path))
        .then_with(|| left.signal.kind.cmp(right.signal.kind))
        .then_with(|| line(left).cmp(&line(right)))
}

fn command_hints(
    cursor: Option<&str>,
    _path: &str,
    _kind: &str,
    hints: CommandHintConfig,
) -> FindingCommandHints {
    if cursor.is_none() {
        return FindingCommandHints::default();
    }
    let mut available = Vec::new();
    available.extend(hints.inspect.then_some(crate::NavigationCommand::Inspect));
    available.extend(hints.expand.then_some(crate::NavigationCommand::Expand));
    available.extend(hints.evidence.then_some(crate::NavigationCommand::Evidence));
    available.extend(hints.search.then_some(crate::NavigationCommand::Search));
    FindingCommandHints { available }
}

fn redaction_state(value: &Value) -> Option<RedactionState> {
    let mut visited = 0usize;
    let count = count_redacted_values(value, 0, &mut visited);
    (count > 0).then(|| RedactionState {
        redacted: true,
        redacted_paths: count,
        lossy: false,
        extra: Extra::new(),
    })
}

fn count_redacted_values(value: &Value, depth: usize, visited: &mut usize) -> u64 {
    if *visited >= MAX_REDACTION_NODES || depth > MAX_FINDING_DEPTH {
        return 0;
    }
    *visited += 1;
    match value {
        Value::String(text)
            if text.contains("[REDACTED:") || text.contains("\u{00ab}redacted\u{00bb}") =>
        {
            1
        }
        Value::Array(items) => items
            .iter()
            .map(|value| count_redacted_values(value, depth + 1, visited))
            .sum(),
        Value::Object(map) => map
            .values()
            .map(|value| count_redacted_values(value, depth + 1, visited))
            .sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => 0,
    }
}

fn round_confidence(value: f64) -> f64 {
    (value.clamp(0.0, 1.0) * 100.0).round() / 100.0
}

fn truncate_reason(reason: &str) -> String {
    if reason.chars().count() <= MAX_REASON_CHARS {
        return reason.to_string();
    }
    let mut output = reason
        .chars()
        .take(MAX_REASON_CHARS.saturating_sub(1))
        .collect::<String>();
    output.push_str("...");
    output
}

fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|ch| *ch != '-' && *ch != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

fn normalize_text(text: &str) -> String {
    text.to_ascii_lowercase().replace(['_', '-'], " ")
}

/// Detect generic build/compile error framing (cargo, rustc, gmake, ninja).
/// `error[E0nnn]` rustc diagnostics are matched earlier as `rust_compile_error`
/// so a real rustc diagnostic is never double-counted here.
fn is_compile_error(normalized: &str) -> bool {
    normalized.contains("could not compile")
        || normalized.contains("cargo: error")
        || normalized.contains("rustc: error")
        || (normalized.contains("gmake") && normalized.contains("error"))
        || (normalized.contains("ninja") && normalized.contains("error"))
}

/// Detect a reference to a failing test: pytest nodeids (`test_x.py::test_case`),
/// cargo result lines (`test foo ... FAILED`), gtest filters, and mocha/jest
/// summary counts (`2 passing`, `1 failing`).
fn is_test_name(normalized: &str) -> bool {
    normalized.contains(".py::")
        || normalized.contains("::test")
        // "test filter" catches both `--gtest_filter` (underscore -> space) and
        // the runtime banner "Google Test filter = ...".
        || normalized.contains("test filter")
        || (normalized.contains("test ") && normalized.contains("... failed"))
        || has_counted_label(normalized, "passing")
        || has_counted_label(normalized, "failing")
}

fn is_failing_test_reference(text: &str, normalized: &str) -> bool {
    (is_test_name(normalized) && contains_failure_word(&without_passing_tests(text)))
        || has_positive_counted_label(normalized, "failing")
}

/// Whether a path holds the name of something instead of a report about it.
fn is_name_path(path: &str) -> bool {
    let key = path.rsplit('/').next().unwrap_or_default();
    matches!(
        normalize_key(key).as_str(),
        "name" | "nodeid" | "classname" | "testname" | "fullname" | "file" | "filename"
    )
}

/// Whether a positive count stands right before `label`: `1 failing`. Walks the
/// label's occurrences, not the text's numbers, so large logs stay linear.
fn has_positive_counted_label(normalized: &str, label: &str) -> bool {
    normalized.match_indices(label).any(|(position, _)| {
        window_before(&normalized[..position])
            .split_whitespace()
            .next_back()
            .and_then(|word| word.parse::<u64>().ok())
            .is_some_and(|count| count > 0)
    })
}

/// Whether `failed` occurs as a word of its own that is not negated. `xfailed`
/// is another word, and `login_failed_test` is a name. A text that is nothing
/// but one such name is a code: `payment_failed`.
fn contains_failure_word(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let lower = lower.trim();
    let is_code = !lower.contains(|character: char| {
        !character.is_ascii_alphanumeric() && !matches!(character, '_' | '-')
    });
    let joins = |character: char| {
        character.is_ascii_alphabetic() || (!is_code && matches!(character, '_' | '-'))
    };
    lower.match_indices("failed").any(|(position, term)| {
        let (before, after) = (&lower[..position], &lower[position + term.len()..]);
        !before.ends_with(joins)
            && !after.starts_with(joins)
            && !is_negated(&window_before(before).replace(['_', '-'], " "))
            && !states_absence_after(after)
    })
}

fn is_junit_report(map: &Map<String, Value>) -> bool {
    map.get("format").and_then(Value::as_str) == Some("junit_xml")
}

/// Lines of a parsed JUnit report that belong to passed or skipped cases only,
/// by index, with whether the line begins inside such a case.
///
/// A case states its own result. What a passing test printed, or why another
/// was skipped, must not overrule it. Lines of any other case are not listed.
fn junit_passing_case_lines(payload: &Value) -> HashMap<usize, bool> {
    let mut passing = HashMap::new();
    let mut others = Vec::new();
    let mut covered = 0u64;
    let (Some(cases), Some(line_count)) = (
        payload
            .as_object()
            .filter(|map| is_junit_report(map))
            .and_then(|map| map.get("testcases"))
            .and_then(Value::as_array),
        payload
            .get("lines")
            .and_then(Value::as_array)
            .map(|lines| lines.len() as u64),
    ) else {
        return passing;
    };
    for case in cases {
        let line = |key: &str| case.get(key).and_then(Value::as_u64);
        let (Some(start), Some(end)) = (line("line_start"), line("line_end")) else {
            continue;
        };
        let range = start.max(1)..=end.min(line_count);
        // Cases follow each other and share at most a line. Anything else was
        // not written by the parser, and its claims are not used.
        covered = covered.saturating_add((range.end() + 1).saturating_sub(*range.start()));
        if covered > line_count.saturating_add(cases.len() as u64) {
            return HashMap::new();
        }
        match case.get("status").and_then(Value::as_str) {
            Some("passed" | "skipped") => {
                for number in range {
                    let starts_inside = passing.entry(number as usize - 1).or_insert(false);
                    *starts_inside |= number > start;
                }
            }
            _ => others.push(range),
        }
    }
    for number in others.into_iter().flatten() {
        passing.remove(&(number as usize - 1));
    }
    passing
}

/// The parts of one report line that lie outside `<testcase>` elements. Markup
/// that cannot be followed counts as outside, so it is reported, not hidden.
fn text_outside_test_cases(line: &str, starts_inside: bool) -> String {
    const OPEN: &str = "<testcase";
    const CLOSE: &str = "</testcase>";
    let mut outside = String::new();
    let mut rest = line;
    if starts_inside {
        let Some(end) = rest.find(CLOSE) else {
            return outside;
        };
        rest = &rest[end + CLOSE.len()..];
    }
    while let Some(start) = rest.find(OPEN) {
        outside.push_str(&rest[..start]);
        outside.push(' ');
        let element = &rest[start + OPEN.len()..];
        let mut quote = None;
        let tag_end = element.char_indices().find(|(_, character)| {
            match (quote, character) {
                (Some(open), character) if open == *character => quote = None,
                (None, '"' | '\'') => quote = Some(*character),
                (None, '>') => return true,
                _ => {}
            }
            false
        });
        // A tag that goes on in the next line has nothing after it in this one.
        let Some((tag_end, _)) = tag_end else {
            return outside;
        };
        let content = &element[tag_end + 1..];
        rest = if element[..tag_end].ends_with('/') {
            content
        } else {
            match content.find(CLOSE) {
                Some(end) => &content[end + CLOSE.len()..],
                None => return outside,
            }
        };
    }
    outside.push_str(rest);
    outside
}

/// Whether a line reports a typed error: `ValueError: empty`,
/// `java.lang.OutOfMemoryError: Java heap space`.
fn names_an_error_type(text: &str) -> bool {
    text.match_indices("Error:").any(|(position, term)| {
        let before = &text[..position];
        let start = before
            .char_indices()
            .rev()
            .find(|(_, character)| !character.is_alphanumeric() && !matches!(character, '.' | '_'))
            .map_or(0, |(index, character)| index + character.len_utf8());
        // Only a zero matters here, so the case of the text does not.
        let after = &text[position + term.len() - 1..];
        before.ends_with(|character: char| character.is_ascii_lowercase())
            && before[start..].contains(|character: char| character.is_ascii_uppercase())
            && !is_negated(&window_before(&before[..start]).to_ascii_lowercase())
            && !states_zero_after(after)
    })
}

/// How make and npm say that a step failed. Neither writes `error:`.
fn is_build_tool_failure(normalized: &str) -> bool {
    normalized.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("npm err! ")
            || line.starts_with("npm error ")
            || (line.contains("make") && line.contains(": *** ") && !line.contains("(ignored)"))
    })
}

/// `text` without the lines that report a passing test.
fn without_passing_tests(text: &str) -> Cow<'_, str> {
    if !text.lines().any(is_passing_test_line) {
        return Cow::Borrowed(text);
    }
    let kept = text.lines().filter(|line| !is_passing_test_line(line));
    Cow::Owned(kept.collect::<Vec<_>>().join("\n"))
}

/// Whether `label` (`error:`) starts a word and introduces an actual message.
fn contains_label(normalized: &str, label: &str) -> bool {
    normalized.match_indices(label).any(|(position, _)| {
        let before = &normalized[..position];
        // Keep the colon in `after`: it decides how the value is read.
        let after = &normalized[position + label.len() - 1..];
        (before.is_empty() || before.ends_with(char::is_whitespace))
            && !is_negated(before)
            && !states_absence_after(after)
    })
}

fn contains_warning(normalized: &str) -> bool {
    normalized.match_indices("warning").any(|(position, term)| {
        let (before, after) = (
            &normalized[..position],
            &normalized[position + term.len()..],
        );
        (before.ends_with(' ') || after.starts_with(':'))
            && !is_negated(before)
            && !states_absence_after(after.strip_prefix('s').unwrap_or(after))
    })
}

fn has_explicit_log_error_line(text: &str) -> bool {
    has_explicit_log_line(text, &["error"], &["ERROR"])
        || text.lines().any(|line| {
            structured_level(line).is_some_and(|level| matches!(level.as_str(), "error" | "err"))
        })
}

/// A CRITICAL level, a structured fatal level, or a process that crashed.
fn has_critical_or_crash_line(text: &str) -> bool {
    const LEVELS: &[&str] = &["fatal", "panic", "critical", "emergency", "emerg", "alert"];
    const CRASHES: &[&str] = &[
        "segmentation fault",
        "core dumped",
        "kernel panic",
        "sigsegv",
        "sigabrt",
        "sigbus",
    ];
    has_explicit_log_line(text, &[], &["CRITICAL"])
        || without_passing_tests(text).lines().any(|line| {
            let lower = line.to_ascii_lowercase();
            structured_level(line).is_some_and(|level| LEVELS.contains(&level.as_str()))
                || CRASHES.iter().any(|crash| {
                    lower
                        .match_indices(crash)
                        .any(|(position, _)| !is_negated(&lower[..position]))
                })
        })
}

/// The level a structured log line states: `level=error`, `"severity": "ERROR"`.
/// `log_level=error` is a setting.
fn structured_level(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    ["level", "lvl", "severity"].iter().find_map(|key| {
        lower.match_indices(key).find_map(|(position, _)| {
            let before = &lower[..position];
            if before.ends_with(|character: char| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
            }) {
                return None;
            }
            // `level: error` without quotes is how configuration files look.
            let after = &lower[position + key.len()..];
            let value = after.strip_prefix('=').or_else(|| {
                let quoted = after.trim_start_matches('\\').strip_prefix('"')?;
                quoted.trim_start().strip_prefix(':')
            })?;
            let value = value.trim_start_matches([' ', '"', '\\', '\'']);
            let end = value
                .find(|character: char| !character.is_ascii_alphabetic())
                .unwrap_or(value.len());
            (end > 0).then(|| value[..end].to_string())
        })
    })
}

/// Fatal-severity counterpart of [`has_explicit_log_error_line`]. Kept disjoint
/// from it so one line yields exactly one severity classification.
fn has_explicit_log_fatal_line(text: &str) -> bool {
    has_explicit_log_line(text, &["fatal", "panic"], &["FATAL", "PANIC"])
}

/// Whether a line starts with one of `words` as its level (`error: …`), or
/// carries one of the upper-case `tokens` anywhere (`12:01 ERROR …`).
fn has_explicit_log_line(text: &str, words: &[&str], tokens: &[&str]) -> bool {
    text.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        let start = lower.len() - lower.trim_start().len();
        words.iter().any(|word| {
            lower[start..].strip_prefix(word).is_some_and(|after| {
                after.starts_with([' ', ':'])
                    && !states_absence_after(after)
                    && !names_a_facility(after)
            })
        }) || tokens.iter().any(|token| {
            line.match_indices(token).any(|(position, _)| {
                let after = &lower[position + token.len()..];
                is_level_token(line, position, token.len())
                    && !is_negated(&lower[..position])
                    && !states_absence_after(after)
            })
        })
    })
}

/// Whether the text at `position` is the only letters of its
/// whitespace-separated token: `[ERROR]` and `ERROR:`, but not `ERROR_COUNT`.
/// Markup around it does not belong to the token: `<system-err>FATAL: …`.
fn is_level_token(line: &str, position: usize, length: usize) -> bool {
    let (before, after) = (&line[..position], &line[position + length..]);
    let follows_markup = before.ends_with("<![CDATA[")
        || (before.ends_with('>') && !before.ends_with("->") && !before.ends_with("=>"));
    // Both scans stop at the first letter, so a line without spaces is read once
    // and not once for each level in it.
    let continues_a_word = before
        .chars()
        .rev()
        .take_while(|character| !character.is_whitespace())
        .any(|character| character.is_ascii_alphabetic());
    let is_continued = after
        .chars()
        .take_while(|character| !character.is_whitespace() && *character != '<')
        .any(|character| character.is_ascii_alphabetic());
    (follows_markup || !continues_a_word) && !is_continued
}

/// True when `label` (`"passing"`/`"failing"`) is preceded by a decimal count,
/// matching mocha/jest summary lines like `"  2 passing (3s)"`.
fn has_counted_label(normalized: &str, label: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = normalized[start..].find(label) {
        let pos = start + rel;
        let before = normalized[..pos].trim_end();
        if before
            .bytes()
            .next_back()
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            return true;
        }
        start = pos + label.len();
    }
    false
}

/// Detect unified-diff hunk markers on the raw (un-normalized) text. Normalization
/// would erase the leading `+`/`-` runes, so `@@` hunk headers and the git header
/// are the load-bearing signals.
fn is_diff_hunk(text: &str) -> bool {
    text.contains("@@")
        || text.contains("diff --git")
        || text.contains("\n+++ ")
        || text.contains("\n--- ")
}
