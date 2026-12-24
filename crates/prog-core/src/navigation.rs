use std::{
    cmp::Ordering,
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::{
    ByteRange, CoreError, EVIDENCE_BLOCK_SCHEMA, EvidenceBlock, EvidenceCitation, Extra,
    FindingCommandHints, FindingOptions, LensManifest, LineRange, OmissionReason, OmittedRegion,
    PreviewPolicy, RedactionState, Result, SEARCH_SCHEMA, SearchHit, SearchResponse,
    extract_source_spans_with_workspace_root, findings::keeps_full_text, pointer, project,
    ranked_findings, scan_findings_with_lens,
};

const DEFAULT_SEARCH_LIMIT: usize = 20;
/// Values and text lines one search examines. A search that stops here says so.
const DEFAULT_MAX_NODES: usize = 1_000_000;
const DEFAULT_MAX_DEPTH: usize = 64;
const MAX_PREVIEW_CHARS: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOptions {
    pub query: Option<String>,
    pub kind: Option<String>,
    pub scope_path: Option<String>,
    pub limit: usize,
    pub case_sensitive: bool,
    pub regex: bool,
    pub max_nodes: usize,
    pub max_depth: usize,
    /// Trusted root used to normalize absolute diagnostic paths. Without it,
    /// absolute source locations remain unavailable.
    pub workspace_root: Option<PathBuf>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            query: None,
            kind: None,
            scope_path: None,
            limit: DEFAULT_SEARCH_LIMIT,
            case_sensitive: false,
            regex: false,
            max_nodes: DEFAULT_MAX_NODES,
            max_depth: DEFAULT_MAX_DEPTH,
            workspace_root: None,
        }
    }
}

pub fn search_payload(
    payload: &Value,
    cursor: impl Into<String>,
    options: &SearchOptions,
) -> Result<SearchResponse> {
    search_payload_with_lens(payload, cursor, options, None)
}

pub fn search_payload_with_lens(
    payload: &Value,
    cursor: impl Into<String>,
    options: &SearchOptions,
    lens: Option<&LensManifest>,
) -> Result<SearchResponse> {
    if options.query.as_deref().is_none_or(str::is_empty) && options.kind.is_none() {
        return Err(CoreError::BadArgs {
            operation: "search".to_string(),
            reason: "provide a non-empty query or --kind".to_string(),
        });
    }
    if options.regex && options.query.as_deref().is_none_or(str::is_empty) {
        return Err(CoreError::BadArgs {
            operation: "search --regex".to_string(),
            reason: "--regex requires a non-empty query".to_string(),
        });
    }

    let scope_path = options.scope_path.as_deref().unwrap_or("");
    let target = pointer::get(payload, scope_path)?.ok_or_else(|| CoreError::PathNotFound {
        path: scope_path.to_string(),
        hint: pointer::siblings_hint(payload, scope_path),
    })?;
    let matcher = QueryMatcher::new(
        options.query.as_deref(),
        options.case_sensitive,
        options.regex,
    )?;
    let kind = KindRequest::new(options.kind.as_deref());
    let (semantic, mut gaps) = semantic_findings(payload, options, &kind, lens)?;
    let mut traversal = SearchTraversal {
        matcher,
        kind,
        semantic,
        limit: options.limit,
        max_nodes: options.max_nodes.max(1),
        max_depth: options.max_depth,
        visited: 0,
        stopped_at: None,
        too_deep_at: None,
        matched: 0,
        found: Vec::new(),
        scalars: EqualScalars::new(payload, options),
    };
    traversal.visit(target, scope_path, None, 0);
    traversal.keep_best();

    let cursor = cursor.into();
    let hits = traversal
        .found
        .iter()
        .enumerate()
        .map(|(index, found)| {
            let mut hit = traversal
                .matcher
                .hit(found, options.workspace_root.as_deref());
            hit.rank = index as u64 + 1;
            hit.commands = navigation_commands(&cursor, &hit.path, hit.finding_kind.as_deref());
            hit
        })
        .collect::<Vec<_>>();

    if let Some(path) = &traversal.stopped_at {
        gaps.push(format!(
            "search stopped after {} values at '{path}'; later values were not searched, so narrow --path to search them",
            traversal.max_nodes
        ));
    }
    if let Some(path) = &traversal.too_deep_at {
        gaps.push(format!(
            "values nested more than {} levels below the search root were not searched, first at '{path}'; use --path to search them",
            traversal.max_depth
        ));
    }
    let mut omitted = Vec::new();
    if !gaps.is_empty() || traversal.matched > hits.len() {
        omitted.push(OmittedRegion {
            path: scope_path.to_string(),
            reason: OmissionReason::NodeBudget,
            detail: Some("cached search traversal or result limit was reached".to_string()),
            extra: Extra::new(),
        });
    }
    let mut warnings = gaps;
    if traversal.matched == 0
        && let Some(EqualScalars {
            query,
            count,
            first: Some(path),
            ..
        }) = &traversal.scalars
    {
        warnings.push(format!(
            "search reads text, keys, and paths; {count} number or boolean value(s) equal '{query}', first at '{path}'; `prog select --where` compares such values"
        ));
    }
    if traversal.matched > hits.len() {
        warnings.push(matches_left_out(hits.len(), traversal.matched));
    }
    let mut extra = Extra::new();
    extra.insert("matched".to_string(), json!(traversal.matched));

    Ok(SearchResponse {
        schema: SEARCH_SCHEMA.to_string(),
        cursor,
        query: options.query.clone(),
        kind: options.kind.clone(),
        scope_path: options.scope_path.clone(),
        hits,
        omitted,
        cache: None,
        warnings,
        extra,
    })
}

/// How a bounded list of search hits describes the matches it leaves out.
pub fn matches_left_out(shown: usize, matched: usize) -> String {
    format!(
        "showing {shown} of {matched} matches; raise --limit, or narrow with --path or a more specific query, to see the rest"
    )
}

pub fn evidence_block(
    payload: &Value,
    cursor: impl Into<String>,
    path: &str,
) -> Result<EvidenceBlock> {
    let cursor = cursor.into();
    let value = pointer::get(payload, path)?.ok_or_else(|| CoreError::PathNotFound {
        path: path.to_string(),
        hint: pointer::siblings_hint(payload, path),
    })?;
    let policy = PreviewPolicy {
        array_items: 6,
        object_fields: 12,
        string_chars: 800,
        depth: 4,
        node_budget: 120,
        max_envelope_bytes: PreviewPolicy::default().max_envelope_bytes,
    };
    let projection = project(value, &policy, path);
    let finding = ranked_findings(
        payload,
        &FindingOptions {
            scope_path: Some(path.to_string()),
            limit: 1,
            ..FindingOptions::default()
        },
    )?
    .into_iter()
    .next();
    let kind = finding
        .as_ref()
        .map(|finding| finding.kind.clone())
        .unwrap_or_else(|| value_kind(value).to_string());
    let redaction_state = Some(redaction_state(value).unwrap_or_else(|| RedactionState {
        redacted: false,
        redacted_paths: 0,
        lossy: false,
        extra: Extra::new(),
    }));
    let line_range = object_line_range(value);
    let byte_range = object_byte_range(value);
    let commands = navigation_commands(&cursor, path, Some(&kind));
    let excerpt = projection.preview;

    Ok(EvidenceBlock {
        schema: EVIDENCE_BLOCK_SCHEMA.to_string(),
        cursor,
        path: path.to_string(),
        kind,
        summary: evidence_summary(
            value,
            finding.as_ref().map(|finding| finding.reason.as_str()),
        ),
        excerpt: excerpt.clone(),
        citations: vec![EvidenceCitation {
            path: path.to_string(),
            label: Some("cached redacted evidence".to_string()),
            excerpt,
            line_range: line_range.clone(),
            byte_range: byte_range.clone(),
            redaction_state: redaction_state.clone(),
            extra: Extra::new(),
        }],
        evidence_ref: None,
        line_range,
        byte_range,
        source_command: None,
        provenance: None,
        redaction_state,
        commands,
        cache: None,
        warnings: if projection.omitted.is_empty() {
            Vec::new()
        } else {
            vec![
                "evidence excerpt is bounded; use commands.expand for a larger cached slice"
                    .to_string(),
            ]
        },
        extra: {
            let mut extra = Extra::new();
            if !projection.omitted.is_empty() {
                extra.insert("omitted".to_string(), json!(projection.omitted));
            }
            extra
        },
    })
}

/// What `--kind` asks for: a JSON type, or a kind of finding.
#[derive(Debug)]
enum KindRequest {
    Any,
    JsonType(String),
    Finding(String),
}

impl KindRequest {
    fn new(kind: Option<&str>) -> Self {
        let Some(kind) = kind else {
            return Self::Any;
        };
        let kind = normalize_kind(kind);
        if ["null", "boolean", "number", "string", "array", "object"].contains(&kind.as_str()) {
            Self::JsonType(kind)
        } else {
            Self::Finding(kind)
        }
    }
}

/// One match, holding references until it is known to be shown.
#[derive(Debug)]
struct Found<'a> {
    /// Position in document order, which breaks ties between equal scores.
    order: usize,
    path: String,
    field: Option<String>,
    /// The matched value, or the matched line of a longer text.
    value: &'a Value,
    line: Option<(u64, &'a str)>,
    score: f64,
    match_kind: &'static str,
    semantic: Option<SemanticMatch>,
}

#[derive(Debug)]
struct SearchTraversal<'a> {
    matcher: QueryMatcher,
    kind: KindRequest,
    semantic: SemanticMatches,
    limit: usize,
    max_nodes: usize,
    max_depth: usize,
    visited: usize,
    stopped_at: Option<String>,
    too_deep_at: Option<String>,
    /// Every match, including the ones not kept in `found`.
    matched: usize,
    found: Vec<Found<'a>>,
    scalars: Option<EqualScalars>,
}

/// Numbers and booleans that equal the query. They are not matches, but an
/// empty result must not read as if the value were absent.
#[derive(Debug)]
struct EqualScalars {
    query: String,
    /// Whether the payload is a capture that prog wrapped. Its line numbers and
    /// counts are prog's own; the tool's values are below these paths.
    is_wrapped: bool,
    count: usize,
    first: Option<String>,
}

impl EqualScalars {
    fn new(payload: &Value, options: &SearchOptions) -> Option<Self> {
        let query = options.query.as_deref()?.trim();
        let is_scalar = matches!(
            serde_json::from_str(&query.to_ascii_lowercase()),
            Ok(Value::Number(_) | Value::Bool(_))
        );
        (is_scalar && !options.regex).then(|| Self {
            query: query.to_string(),
            is_wrapped: payload.get("format").is_some_and(Value::is_string)
                && ["byte_count", "command", "stdout"]
                    .iter()
                    .any(|key| payload.get(*key).is_some()),
            count: 0,
            first: None,
        })
    }

    fn visit(&mut self, value: &Value, path: &str) {
        let equals = match value {
            Value::Number(number) => number.to_string().eq_ignore_ascii_case(&self.query),
            Value::Bool(value) => value.to_string().eq_ignore_ascii_case(&self.query),
            _ => false,
        };
        let is_captured = !self.is_wrapped
            || ["/records/", "/stdout/json", "/stderr/json"]
                .iter()
                .any(|prefix| path.starts_with(prefix));
        if equals && is_captured {
            self.count += 1;
            self.first.get_or_insert_with(|| path.to_string());
        }
    }
}

impl<'a> SearchTraversal<'a> {
    /// Count one value or text line. Returns `false` when the budget is spent.
    fn count(&mut self, path: &str) -> bool {
        if self.visited >= self.max_nodes {
            self.stopped_at.get_or_insert_with(|| path.to_string());
            return false;
        }
        self.visited += 1;
        true
    }

    fn visit(&mut self, value: &'a Value, path: &str, field: Option<&str>, depth: usize) {
        if depth > self.max_depth {
            self.too_deep_at.get_or_insert_with(|| path.to_string());
            return;
        }
        if !self.count(path) {
            return;
        }
        if let Some(scalars) = &mut self.scalars {
            scalars.visit(value, path);
        }
        let semantic = self.semantic.remove(path).unwrap_or_default();
        match &self.kind {
            KindRequest::Finding(_) => self.offer_findings(value, path, field, semantic),
            KindRequest::JsonType(kind) if kind != value_kind(value) => {}
            KindRequest::Any | KindRequest::JsonType(_) => {
                self.offer_value(value, path, field, semantic);
            }
        }

        match value {
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    let index = index.to_string();
                    self.visit(child, &pointer::push(path, &index), Some(&index), depth + 1);
                    if self.stopped_at.is_some() {
                        return;
                    }
                }
            }
            Value::Object(map) => {
                let mut keys = map.keys().collect::<Vec<_>>();
                keys.sort();
                let windows_are_copies = keeps_full_text(map);
                for key in keys {
                    // A line is one match, at the path that has its number.
                    if windows_are_copies && matches!(key.as_str(), "head" | "tail") {
                        continue;
                    }
                    self.visit(&map[key], &pointer::push(path, key), Some(key), depth + 1);
                    if self.stopped_at.is_some() {
                        return;
                    }
                }
            }
            _ => {}
        }
    }

    /// The findings at this path already have the requested kind. A query, if
    /// any, must match the path or the line the finding is about.
    fn offer_findings(
        &mut self,
        value: &'a Value,
        path: &str,
        field: Option<&str>,
        findings: Vec<SemanticMatch>,
    ) {
        let lines = match value {
            Value::String(text) if findings.iter().any(|finding| finding.line.is_some()) => {
                text.lines().collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };
        for finding in findings {
            let line = finding.line.and_then(|number| {
                let index = usize::try_from(number).ok()?.checked_sub(1)?;
                Some((number, *lines.get(index)?))
            });
            let matched = match line {
                Some((_, text)) => self.matcher.matches_text(path, field, text),
                None => self.matcher.matches(path, field, value),
            };
            if let Some((score, match_kind)) = matched {
                self.keep(path, field, value, line, score, match_kind, Some(finding));
            }
        }
    }

    fn offer_value(
        &mut self,
        value: &'a Value,
        path: &str,
        field: Option<&str>,
        mut findings: Vec<SemanticMatch>,
    ) {
        // Each matching line of a long text is its own match with its own line
        // number. One match for the whole text would hide the others.
        if let Value::String(text) = value
            && text.contains('\n')
            && self.matcher.matches_text(path, field, "").is_none()
        {
            let mut any = false;
            for (index, line) in text.lines().enumerate() {
                if index > 0 && !self.count(path) {
                    return;
                }
                if let Some((score, match_kind)) = self.matcher.matches_text(path, field, line) {
                    let number = index as u64 + 1;
                    let finding = findings
                        .iter()
                        .position(|finding| finding.line == Some(number))
                        .map(|index| findings.swap_remove(index));
                    self.keep(
                        path,
                        field,
                        value,
                        Some((number, line)),
                        score,
                        match_kind,
                        finding,
                    );
                    any = true;
                }
            }
            if any {
                return;
            }
        }
        if let Some((score, match_kind)) = self.matcher.matches(path, field, value) {
            let best = findings.into_iter().reduce(|best, finding| {
                if finding.confidence > best.confidence {
                    finding
                } else {
                    best
                }
            });
            self.keep(path, field, value, None, score, match_kind, best);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn keep(
        &mut self,
        path: &str,
        field: Option<&str>,
        value: &'a Value,
        line: Option<(u64, &'a str)>,
        score: f64,
        match_kind: &'static str,
        semantic: Option<SemanticMatch>,
    ) {
        let boost = semantic
            .as_ref()
            .map_or(0.0, |finding| finding.confidence * 0.5);
        self.found.push(Found {
            order: self.matched,
            path: path.to_string(),
            field: field.map(str::to_string),
            value,
            line,
            score: round_score((score + boost).clamp(0.0, 1.0)),
            match_kind,
            semantic,
        });
        self.matched += 1;
        // Bounded memory: matches that can no longer be shown are only counted.
        if self.found.len() >= self.limit.saturating_mul(2).max(1_024) {
            self.keep_best();
        }
    }

    fn keep_best(&mut self) {
        self.found.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| left.order.cmp(&right.order))
        });
        self.found.truncate(self.limit);
    }
}

#[derive(Debug, Clone)]
struct SemanticMatch {
    kind: String,
    confidence: f64,
    line: Option<u64>,
    primary_span: Option<crate::SourceSpan>,
    related_spans: Vec<crate::SourceSpan>,
}

/// Findings of the requested kind, by the path they point at.
type SemanticMatches = BTreeMap<String, Vec<SemanticMatch>>;

/// Findings by path, already filtered to the requested kind, and what the scan
/// could not check. Scan gaps matter only when findings decide what matches.
fn semantic_findings(
    payload: &Value,
    options: &SearchOptions,
    kind: &KindRequest,
    lens: Option<&LensManifest>,
) -> Result<(SemanticMatches, Vec<String>)> {
    let mut semantic = BTreeMap::<String, Vec<SemanticMatch>>::new();
    let kind = match kind {
        KindRequest::Any => None,
        KindRequest::JsonType(_) => return Ok((semantic, Vec::new())),
        KindRequest::Finding(kind) => Some(kind.clone()),
    };
    let gaps_matter = kind.is_some();
    let scan = scan_findings_with_lens(
        payload,
        &FindingOptions {
            scope_path: options.scope_path.clone(),
            kind,
            limit: usize::MAX,
            workspace_root: options.workspace_root.clone(),
            ..FindingOptions::default()
        },
        lens,
    )?;
    for finding in scan.findings {
        semantic
            .entry(finding.path)
            .or_default()
            .push(SemanticMatch {
                kind: finding.kind,
                confidence: finding.confidence,
                line: finding.line_range.map(|range| range.start),
                primary_span: finding.primary_span,
                related_spans: finding.related_spans,
            });
    }
    Ok((semantic, if gaps_matter { scan.gaps } else { Vec::new() }))
}

#[derive(Debug)]
struct QueryMatcher {
    raw: Option<String>,
    normalized: Option<String>,
    regex: Option<Regex>,
    /// Locates the first match for previews.
    finder: Option<Regex>,
    case_sensitive: bool,
}

impl QueryMatcher {
    fn new(query: Option<&str>, case_sensitive: bool, regex: bool) -> Result<Self> {
        let raw = query.map(str::to_string);
        let finder = query.filter(|_| !regex).and_then(|query| {
            RegexBuilder::new(&regex::escape(query))
                .case_insensitive(!case_sensitive)
                .build()
                .ok()
        });
        let compiled = if regex {
            Some(
                RegexBuilder::new(query.unwrap_or_default())
                    .case_insensitive(!case_sensitive)
                    .size_limit(1 << 20)
                    .dfa_size_limit(1 << 20)
                    .build()
                    .map_err(|error| CoreError::BadArgs {
                        operation: "search --regex".to_string(),
                        reason: error.to_string(),
                    })?,
            )
        } else {
            None
        };
        Ok(Self {
            normalized: raw.as_ref().map(|query| {
                if case_sensitive {
                    query.clone()
                } else {
                    query.to_lowercase()
                }
            }),
            raw,
            finder: finder.or_else(|| compiled.clone()),
            regex: compiled,
            case_sensitive,
        })
    }

    /// Score and kind of a match on the field name, the path, or the value.
    fn matches(
        &self,
        path: &str,
        field: Option<&str>,
        value: &Value,
    ) -> Option<(f64, &'static str)> {
        self.matches_text(path, field, value.as_str().unwrap_or_default())
    }

    /// Like [`Self::matches`] for one text. An empty `text` matches by name only.
    fn matches_text(
        &self,
        path: &str,
        field: Option<&str>,
        text: &str,
    ) -> Option<(f64, &'static str)> {
        if self.raw.is_none() {
            Some((0.5, "kind"))
        } else if field.is_some_and(|field| self.is_match(field)) {
            Some((0.95, "key"))
        } else if self.is_match(path) {
            Some((0.8, "path"))
        } else if !text.is_empty() && self.is_match(text) {
            Some((if self.equals(text) { 1.0 } else { 0.9 }, "value"))
        } else {
            None
        }
    }

    fn hit(&self, found: &Found<'_>, workspace_root: Option<&Path>) -> SearchHit {
        let (primary_span, related_spans) = found
            .semantic
            .as_ref()
            .map(|item| (item.primary_span.clone(), item.related_spans.clone()))
            .unwrap_or_else(|| {
                extract_source_spans_with_workspace_root(found.value, workspace_root)
            });
        let line = found
            .line
            .map(|(number, text)| (number, Value::String(text.to_string())));
        let shown = line.as_ref().map_or(found.value, |(_, text)| text);
        SearchHit {
            rank: 0,
            path: found.path.clone(),
            score: found.score,
            match_kind: found.match_kind.to_string(),
            preview: self.preview(shown, found.match_kind),
            field: found.field.clone(),
            finding_kind: found.semantic.as_ref().map(|item| item.kind.clone()),
            line_range: line.as_ref().map_or_else(
                || object_line_range(found.value),
                |(number, _)| {
                    Some(LineRange {
                        start: *number,
                        end: *number,
                        extra: Extra::new(),
                    })
                },
            ),
            byte_range: object_byte_range(found.value),
            primary_span,
            related_spans,
            redaction_state: redaction_state(shown),
            commands: FindingCommandHints::default(),
            extra: Extra::new(),
        }
    }

    fn is_match(&self, candidate: &str) -> bool {
        if let Some(regex) = &self.regex {
            return regex.is_match(candidate);
        }
        let Some(query) = &self.normalized else {
            return true;
        };
        if self.case_sensitive {
            candidate.contains(query)
        } else {
            candidate.to_lowercase().contains(query)
        }
    }

    /// Preview for a hit. A long string matched by value shows the window
    /// around its first match, labelled with `...` on each cut side, rather
    /// than a prefix that may not contain the match at all.
    fn preview(&self, value: &Value, kind: &str) -> Value {
        let Value::String(text) = value else {
            return search_preview(value);
        };
        if kind != "value" || text.chars().count() <= MAX_PREVIEW_CHARS {
            return search_preview(value);
        }
        let Some(match_start) = self.first_match_start(text) else {
            return search_preview(value);
        };
        let match_char = text[..match_start].chars().count();
        Value::String(window_chars(text, match_char, MAX_PREVIEW_CHARS))
    }

    fn first_match_start(&self, text: &str) -> Option<usize> {
        Some(self.finder.as_ref()?.find(text)?.start())
    }

    fn equals(&self, candidate: &str) -> bool {
        let Some(query) = &self.normalized else {
            return false;
        };
        if self.case_sensitive {
            candidate == query
        } else {
            candidate.to_lowercase() == *query
        }
    }
}

fn normalize_kind(kind: &str) -> String {
    kind.trim().to_ascii_lowercase().replace('-', "_")
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn search_preview(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(truncate_chars(text, MAX_PREVIEW_CHARS)),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::Array(items) => json!({"kind": "array", "item_count": items.len()}),
        Value::Object(map) => json!({
            "kind": "object",
            "field_count": map.len(),
            "fields": map.keys().take(12).collect::<Vec<_>>()
        }),
    }
}

fn evidence_summary(value: &Value, finding_reason: Option<&str>) -> String {
    if let Some(reason) = finding_reason {
        return truncate_chars(reason, 180);
    }
    match value {
        Value::Array(items) => format!("cached redacted array with {} item(s)", items.len()),
        Value::Object(map) => format!("cached redacted object with {} field(s)", map.len()),
        Value::String(text) => format!(
            "cached redacted string with {} character(s)",
            text.chars().count()
        ),
        Value::Null => "cached null value".to_string(),
        Value::Bool(_) => "cached boolean value".to_string(),
        Value::Number(_) => "cached numeric value".to_string(),
    }
}

fn navigation_commands(_cursor: &str, _path: &str, kind: Option<&str>) -> FindingCommandHints {
    let mut available = vec![
        crate::NavigationCommand::Inspect,
        crate::NavigationCommand::Expand,
        crate::NavigationCommand::Evidence,
    ];
    available.extend(kind.map(|_| crate::NavigationCommand::Search));
    FindingCommandHints { available }
}

fn redaction_state(value: &Value) -> Option<RedactionState> {
    let count = count_redactions(value);
    (count > 0).then(|| RedactionState {
        redacted: true,
        redacted_paths: count,
        lossy: false,
        extra: Extra::new(),
    })
}

fn count_redactions(value: &Value) -> u64 {
    match value {
        Value::String(text)
            if text.contains("[REDACTED:") || text.contains("\u{00ab}redacted\u{00bb}") =>
        {
            1
        }
        Value::Array(items) => items.iter().map(count_redactions).sum(),
        Value::Object(map) => map.values().map(count_redactions).sum(),
        _ => 0,
    }
}

fn object_line_range(value: &Value) -> Option<LineRange> {
    let map = value.as_object()?;
    Some(LineRange {
        start: map.get("line_start")?.as_u64()?,
        end: map.get("line_end")?.as_u64()?,
        extra: Extra::new(),
    })
}

fn object_byte_range(value: &Value) -> Option<ByteRange> {
    let map = value.as_object()?;
    Some(ByteRange {
        start: map.get("byte_start")?.as_u64()?,
        end: map.get("byte_end")?.as_u64()?,
        extra: Extra::new(),
    })
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let mut output = value
        .chars()
        .take(limit.saturating_sub(3))
        .collect::<String>();
    output.push_str("...");
    output
}

/// `limit` characters of `value` around character `focus`, starting a third
/// of the window before it. Each cut side is marked with `...`.
fn window_chars(value: &str, focus: usize, limit: usize) -> String {
    let total = value.chars().count();
    let body = limit.saturating_sub(6).max(1);
    let start = focus
        .saturating_sub(body / 3)
        .min(total.saturating_sub(body));
    let end = (start + body).min(total);
    let mut output = String::with_capacity(limit + 6);
    if start > 0 {
        output.push_str("...");
    }
    output.extend(value.chars().skip(start).take(end - start));
    if end < total {
        output.push_str("...");
    }
    output
}

fn round_score(score: f64) -> f64 {
    (score * 100.0).round() / 100.0
}
