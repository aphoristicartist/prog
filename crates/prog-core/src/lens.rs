use std::{borrow::Cow, cmp::Ordering, collections::BTreeMap, ops::RangeInclusive};

use serde_json::{Map, Value, json};

use crate::{
    CoreError, ExpandablePayload, ExpansionScope, Extra, Finding, FindingCommandHints,
    FindingIdentityContext, FindingOptions, FindingScan, LENS_MANIFEST_SCHEMA, LensFindingRule,
    LensManifest, LensOmission, NextAction, OmissionReason, OmittedRegion, PreviewPolicy,
    Projection, RedactionPolicy, RedactionState, Result, ScopedSlice, SliceRequest,
    absence::{is_absent_value, is_passing_test_line, reports_term},
    disclosure::{expand, project},
    extract_source_spans_with_workspace_root, finding_kind_matches,
    findings::dismissed_sarif_results,
    fingerprint_finding,
    pointer::{array_index, get, is_within, parse, push},
    scan_findings,
};

#[derive(Debug, Clone, PartialEq)]
pub struct LensProjection {
    pub projection: Projection,
    pub next_actions: Vec<NextAction>,
}

/// Each field is read from every record of the view, so their number decides
/// how long a large payload takes.
const MAX_VIEW_FIELDS: usize = 256;

pub fn validate_lens_manifest(manifest: &LensManifest) -> Result<()> {
    if manifest.schema != LENS_MANIFEST_SCHEMA {
        return Err(lens_error(
            manifest,
            format!(
                "schema must be '{LENS_MANIFEST_SCHEMA}', got '{}'",
                manifest.schema
            ),
        ));
    }
    if !safe_identifier(&manifest.id, 128) {
        return Err(lens_error(
            manifest,
            "id must contain 1-128 ASCII letters, digits, '.', '_', or '-'",
        ));
    }
    if manifest.findings.len() > 100 {
        return Err(lens_error(
            manifest,
            "a lens may declare at most 100 finding rules",
        ));
    }
    if let Some(root) = &manifest.view.root {
        validate_pointer(root, false, manifest, "view.root")?;
    }
    if manifest.view.fields.len() > MAX_VIEW_FIELDS {
        return Err(lens_error(
            manifest,
            format!(
                "view.fields allows at most {MAX_VIEW_FIELDS} fields, got {}",
                manifest.view.fields.len()
            ),
        ));
    }
    for (name, selector) in &manifest.view.fields {
        if name.trim().is_empty() {
            return Err(lens_error(
                manifest,
                "view.fields keys must not be empty strings",
            ));
        }
        validate_pointer(selector, true, manifest, &format!("view.fields.{name}"))?;
    }
    for omission in &manifest.omit {
        validate_omission(manifest, omission)?;
    }
    for action in &manifest.next_actions {
        if let Some(path) = &action.path
            && !path.contains('{')
        {
            validate_pointer(path, true, manifest, "next_actions[].path")?;
        }
    }
    for rule in &manifest.findings {
        validate_finding_rule(manifest, rule)?;
    }
    Ok(())
}

/// Ranked findings of [`scan_findings_with_lens`] only.
pub fn ranked_findings_with_lens(
    payload: &Value,
    options: &FindingOptions,
    manifest: Option<&LensManifest>,
) -> Result<Vec<Finding>> {
    Ok(scan_findings_with_lens(payload, options, manifest)?.findings)
}

/// Merge deterministic generic findings with declarative lens-provided
/// candidates. Lens rules only select paths that exist in the redacted payload;
/// they never execute code or replace generic ranking wholesale.
pub fn scan_findings_with_lens(
    payload: &Value,
    options: &FindingOptions,
    manifest: Option<&LensManifest>,
) -> Result<FindingScan> {
    let Some(manifest) = manifest else {
        return scan_findings(payload, options);
    };
    validate_lens_manifest(manifest)?;
    let scope = parse(options.scope_path.as_deref().unwrap_or(""))?;
    if options.limit == 0 {
        return Ok(FindingScan::default());
    }
    // The kind filter and the limit apply to the merged result. Applying them
    // to generic findings alone would drop evidence the lens ranks higher, and
    // would show a generic kind for a path the lens classifies differently.
    let FindingScan {
        findings: generic,
        mut gaps,
        ..
    } = scan_findings(
        payload,
        &FindingOptions {
            kind: None,
            limit: usize::MAX,
            ..options.clone()
        },
    )?;

    // A lens is the domain-specific classifier for an evidence path, so it
    // gives one diagnosis per path.
    let mut by_lens = BTreeMap::<String, Finding>::new();
    for rule in &manifest.findings {
        let mut scan = RuleScan::new(&scope, rule)?;
        scan.resolve(payload, &parse(&rule.path)?, 0, "");
        gaps.extend(scan.gap());
        for (path, value) in scan.matches {
            if by_lens
                .get(&path)
                .is_some_and(|existing| existing.confidence >= rule.confidence)
            {
                continue;
            }
            let (primary_span, related_spans) =
                extract_source_spans_with_workspace_root(value, options.workspace_root.as_deref());
            let finding = Finding {
                occurrence_id: None,
                fingerprint: lens_fingerprint(manifest, rule, value, primary_span.as_ref()),
                rank: 0,
                kind: rule.kind.clone(),
                path: path.clone(),
                confidence: round_confidence(rule.confidence),
                reason: sanitize_manifest_text(&rule.reason, 180),
                title: rule
                    .title
                    .as_deref()
                    .map(|title| sanitize_manifest_text(title, 120)),
                severity: rule.severity.clone(),
                source: Some("lens.finding_provider".to_string()),
                lens_id: Some(manifest.id.clone()),
                evidence_ref: None,
                line_range: object_line_range(value),
                byte_range: None,
                primary_span,
                related_spans,
                redaction_state: redaction_state(value),
                commands: lens_command_hints(options, &path, &rule.kind),
                extra: sanitize_manifest_extra(&rule.extra),
            };
            by_lens.insert(path, finding);
        }
    }

    // A result that SARIF itself marks as suppressed, passed, or gone is not
    // brought back by the words a rule matches.
    for path in dismissed_sarif_results(payload) {
        by_lens.remove(&path);
    }

    // Where both classify a path, only the more confident one is shown instead
    // of presenting the same evidence as two root causes. The same goes for a
    // line of text that a lens finding already contains. Everything else keeps
    // all its generic findings.
    let mut lines_of = BTreeMap::<String, Vec<(RangeInclusive<u64>, String)>>::new();
    for path in by_lens.keys() {
        if let Some(value) = get(payload, path)?
            && let Some((text_path, lines)) = contained_lines(path, value)
        {
            lines_of
                .entry(text_path)
                .or_default()
                .push((lines, path.clone()));
        }
    }
    let mut findings = Vec::new();
    for finding in generic {
        match by_lens.get(&finding.path) {
            Some(lens) if lens.confidence >= finding.confidence => {}
            Some(_) => {
                by_lens.remove(&finding.path);
                findings.push(finding);
            }
            None => {
                let line = finding.line_range.as_ref().map(|range| range.start);
                let contained = line.is_some_and(|line| {
                    lines_of
                        .get(&finding.path)
                        .into_iter()
                        .flatten()
                        .filter(|(lines, _)| lines.contains(&line))
                        .filter_map(|(_, path)| by_lens.get(path))
                        .any(|lens| {
                            lens.confidence >= finding.confidence
                                && severity_priority(&lens.severity)
                                    >= severity_priority(&finding.severity)
                        })
                });
                if !contained {
                    findings.push(finding);
                }
            }
        }
    }
    findings.extend(by_lens.into_values());
    if let Some(kind) = options.kind.as_deref() {
        findings.retain(|finding| {
            finding_kind_matches(&finding.kind, finding.severity.as_deref(), kind)
        });
    }
    let total = findings.len();

    // Goal affinity is deliberately ranked *below* confidence and severity: the
    // caller's goal may reorder equally-strong evidence, but it must never
    // promote weaker evidence above stronger. Asking for one thing does not
    // make the evidence for it better.
    //
    // Two affinities apply, in order. Kind affinity separates different kinds
    // at equal confidence; lexical affinity separates findings of the *same*
    // kind, which is the common case for logs and test output and the reason
    // `--goal` used to have no observable effect on those payloads.
    let goal = options.goal.as_deref();
    let terms = goal_terms(goal);
    let lexical = goal_lexical_scores(payload, &findings, &terms);
    let lexical_of = |path: &str| lexical.get(path).copied().unwrap_or(0.0);
    let line_of = |finding: &Finding| finding.line_range.as_ref().map(|range| range.start);
    findings.sort_by(|left, right| {
        right
            .confidence
            .partial_cmp(&left.confidence)
            .unwrap_or(Ordering::Equal)
            .then_with(|| {
                severity_priority(&right.severity).cmp(&severity_priority(&left.severity))
            })
            .then_with(|| {
                crate::findings::goal_kind_bonus(&right.kind, goal)
                    .partial_cmp(&crate::findings::goal_kind_bonus(&left.kind, goal))
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| {
                lexical_of(&right.path)
                    .partial_cmp(&lexical_of(&left.path))
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| left.path.cmp(&right.path))
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| line_of(left).cmp(&line_of(right)))
    });
    findings.truncate(options.limit);
    for (index, finding) in findings.iter_mut().enumerate() {
        finding.rank = index as u64 + 1;
        finding.occurrence_id = Some(format!("fo_{:08}", index + 1));
    }
    Ok(FindingScan {
        findings,
        total,
        gaps,
    })
}

/// The text that a classified value repeats, with the lines it takes from it:
/// a numbered log line holds its own text, and a failure section of a run
/// quotes lines of one stream.
fn contained_lines(path: &str, value: &Value) -> Option<(String, RangeInclusive<u64>)> {
    let map = value.as_object()?;
    if map.get("number").is_some_and(Value::is_u64) && map.get("text").is_some_and(Value::is_string)
    {
        return Some((push(path, "text"), 0..=u64::MAX));
    }
    let stream = map.get("stream").and_then(Value::as_str)?;
    let (run, _) = path.rsplit_once("/failure_sections/")?;
    let stream_path = push(run, stream);
    let lines = object_line_range(value)?;
    Some((push(&stream_path, "text"), lines.start..=lines.end))
}

fn lens_fingerprint(
    manifest: &LensManifest,
    rule: &LensFindingRule,
    value: &Value,
    primary_span: Option<&crate::SourceSpan>,
) -> Option<String> {
    fingerprint_finding(
        &rule.kind,
        &format!("lens:{}", manifest.id),
        value,
        primary_span,
        Some(&rule.identity_selectors),
        &FindingIdentityContext {
            lens: Some(manifest.id.clone()),
            ..FindingIdentityContext::default()
        },
    )
}

pub fn lens_slice_request(
    manifest: &LensManifest,
    fallback: &SliceRequest,
) -> Result<SliceRequest> {
    validate_lens_manifest(manifest)?;
    Ok(SliceRequest {
        path: manifest.view.root.clone().or_else(|| fallback.path.clone()),
        limit: manifest.view.limit.or(fallback.limit),
        depth: manifest.view.depth.or(fallback.depth),
        fields: if manifest.view.fields.is_empty() {
            fallback.fields.clone()
        } else {
            Vec::new()
        },
        omit: fallback.omit.clone(),
        extra: Extra::new(),
    })
}

/// The view root of a lens when `payload` has nothing there. A clean report
/// often omits the very list a lens starts from, so callers then show the whole
/// document instead of failing.
pub fn missing_view_root<'m>(
    manifest: Option<&'m LensManifest>,
    payload: &Value,
) -> Result<Option<&'m str>> {
    let Some(root) = manifest.and_then(|manifest| manifest.view.root.as_deref()) else {
        return Ok(None);
    };
    Ok(get(payload, root)?.is_none().then_some(root))
}

pub fn project_with_lens(
    payload: &impl ExpandablePayload,
    root_path: &str,
    slice: &SliceRequest,
    policy: &PreviewPolicy,
    manifest: Option<&LensManifest>,
) -> Result<LensProjection> {
    let Some(manifest) = manifest else {
        let scoped = ScopedSlice::new(ExpansionScope::new(root_path)?, slice.clone())?;
        return Ok(LensProjection {
            projection: expand(payload, &scoped, policy)?,
            next_actions: Vec::new(),
        });
    };

    validate_lens_manifest(manifest)?;
    let mut effective_policy = policy.with_limit_and_depth(slice.limit, slice.depth);
    if let Some(limit) = manifest.view.limit {
        effective_policy.array_items = limit;
    }
    if let Some(depth) = manifest.view.depth {
        effective_policy.depth = depth;
    }

    let value = payload.expansion_value();
    // Selectors are relative to the root, so they mean nothing without it.
    let whole =
        manifest.view.fields.is_empty() || missing_view_root(Some(manifest), value)?.is_some();
    let mut selectors = BTreeMap::new();
    if !whole {
        for (name, selector) in &manifest.view.fields {
            selectors.insert(name.as_str(), parse(selector)?);
        }
    }
    let projection = if whole {
        let scoped = ScopedSlice::new(ExpansionScope::new(root_path)?, slice.clone())?;
        expand(payload, &scoped, &effective_policy)?
    } else {
        let target = get(value, root_path)?.ok_or_else(|| CoreError::PathNotFound {
            path: root_path.to_string(),
            hint: crate::pointer::siblings_hint(value, root_path),
        })?;
        let selected = select_fields(target, &selectors);
        let mut projection = project(&selected, &effective_policy, root_path);
        for region in &mut projection.omitted {
            if let Some(path) = stored_path(target, &selectors, root_path, &region.path) {
                region.path = path;
            }
        }
        projection
    };

    let mut omitted = projection.omitted;
    if !whole {
        omitted.extend(manifest_omissions(manifest, value)?);
        dedupe_omitted(&mut omitted);
        if omitted.is_empty()
            && get(value, root_path)?.is_some_and(|target| !view_covers(target, &selectors))
        {
            omitted.push(OmittedRegion {
                path: root_path.to_string(),
                reason: OmissionReason::ManyFields,
                detail: Some(
                    "lens view shows only its selected fields; expand the path for the rest"
                        .to_string(),
                ),
                extra: Extra::new(),
            });
        }
    }

    Ok(LensProjection {
        projection: Projection {
            preview: projection.preview,
            omitted,
        },
        next_actions: manifest
            .next_actions
            .iter()
            .filter(|action| leads_somewhere(action, value))
            .cloned()
            .collect(),
    })
}

/// Whether a suggested action fits this payload. `/error` needs an error, and
/// `/items/{index}/body` needs items.
fn leads_somewhere(action: &NextAction, payload: &Value) -> bool {
    let Some(path) = action.path.as_deref() else {
        return true;
    };
    let (start, is_template) = match path.find("/{") {
        Some(position) => (&path[..position], true),
        None => (path, false),
    };
    match get(payload, start) {
        Ok(Some(value)) => !is_template || !is_absent_value(value),
        Ok(None) => false,
        Err(_) => true,
    }
}

fn validate_pointer(
    pointer: &str,
    allow_wildcards: bool,
    manifest: &LensManifest,
    field: &str,
) -> Result<()> {
    let segments =
        parse(pointer).map_err(|error| lens_error(manifest, format!("{field}: {error}")))?;
    if !allow_wildcards && segments.iter().any(|segment| segment == "*") {
        return Err(lens_error(
            manifest,
            format!("{field}: wildcards are not allowed here"),
        ));
    }
    Ok(())
}

fn validate_omission(manifest: &LensManifest, omission: &LensOmission) -> Result<()> {
    validate_pointer(&omission.path, true, manifest, "omit[].path")?;
    if let Some(root) = &manifest.view.root
        && !omission.path.contains('*')
        && !is_within(root, &omission.path)?
    {
        return Err(lens_error(
            manifest,
            format!(
                "omit path '{}' is outside view.root '{}'",
                omission.path, root
            ),
        ));
    }
    Ok(())
}

fn validate_finding_rule(manifest: &LensManifest, rule: &LensFindingRule) -> Result<()> {
    if !safe_identifier(&rule.kind, 64) {
        return Err(lens_error(
            manifest,
            "findings[].kind must contain 1-64 ASCII letters, digits, '.', '_', or '-'",
        ));
    }
    if rule.reason.trim().is_empty() {
        return Err(lens_error(manifest, "findings[].reason must not be empty"));
    }
    if rule.reason.chars().count() > 2_000
        || rule
            .title
            .as_deref()
            .is_some_and(|title| title.chars().count() > 500)
    {
        return Err(lens_error(
            manifest,
            "findings[] reason/title metadata exceeds the 2000/500 character limit",
        ));
    }
    if !rule.confidence.is_finite() || !(0.0..=1.0).contains(&rule.confidence) {
        return Err(lens_error(
            manifest,
            "findings[].confidence must be finite and between 0 and 1",
        ));
    }
    validate_pointer(&rule.path, true, manifest, "findings[].path")?;
    if let Some(root) = &manifest.view.root
        && !is_within(root, &rule.path)?
    {
        return Err(lens_error(
            manifest,
            format!(
                "finding path '{}' is outside view.root '{}'",
                rule.path, root
            ),
        ));
    }
    if rule.contains_any.len() > 32
        || rule
            .contains_any
            .iter()
            .any(|term| term.trim().is_empty() || term.chars().count() > 128)
    {
        return Err(lens_error(
            manifest,
            "findings[].contains_any allows at most 32 non-empty terms of at most 128 characters",
        ));
    }
    if rule.contains_in.len() > 16 || (rule.contains_any.is_empty() && !rule.contains_in.is_empty())
    {
        return Err(lens_error(
            manifest,
            "findings[].contains_in allows at most 16 pointers and needs contains_any terms",
        ));
    }
    for pointer in &rule.contains_in {
        validate_pointer(pointer, true, manifest, "findings[].contains_in")?;
    }
    if rule.identity_selectors.len() > 4
        || rule.identity_selectors.iter().any(|(component, pointer)| {
            !matches!(
                component.as_str(),
                "subject" | "diagnostic_type" | "message_template" | "file"
            ) || pointer.is_empty()
                || pointer.contains('*')
                || validate_pointer(pointer, false, manifest, "findings[].identity_selectors")
                    .is_err()
        })
    {
        return Err(lens_error(
            manifest,
            "findings[].identity_selectors allows at most four bounded JSON pointers named subject, diagnostic_type, message_template, or file",
        ));
    }
    if rule.severity.as_deref().is_some_and(|severity| {
        !matches!(
            severity,
            "critical" | "fatal" | "error" | "warning" | "info"
        )
    }) {
        return Err(lens_error(
            manifest,
            "findings[].severity must be critical, fatal, error, warning, or info",
        ));
    }
    Ok(())
}

fn safe_identifier(value: &str, max_chars: usize) -> bool {
    let count = value.chars().count();
    count > 0
        && count <= max_chars
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn sanitize_manifest_text(value: &str, max_chars: usize) -> String {
    let (redacted, _) =
        RedactionPolicy::default().apply_persistence(&Value::String(value.to_string()));
    truncate_chars(
        redacted.as_str().unwrap_or("[REDACTED:lens_metadata]"),
        max_chars,
    )
}

fn sanitize_manifest_extra(extra: &Extra) -> Extra {
    let (redacted, _) = RedactionPolicy::default().apply_persistence(&Value::Object(extra.clone()));
    redacted.as_object().cloned().unwrap_or_default()
}

/// Maximum lens findings accepted from one rule. Bounds the *output*.
const LENS_RULE_MATCH_LIMIT: usize = 10_000;

/// Maximum values a single rule may examine, candidates and the values inside
/// them together. Bounds the *work* on adversarial deeply nested payloads.
const LENS_RULE_VISIT_BUDGET: usize = 1_000_000;

/// Nesting below a matched value that a rule reads for its terms.
const LENS_VALUE_DEPTH: usize = 64;

/// Content-directed scan state for one lens finding rule.
///
/// Rules select by content, not by position: a root cause late in a long log
/// must still be classified. Reaching a bound is therefore reported to the
/// caller through [`RuleScan::gap`].
struct RuleScan<'a, 'r> {
    scope: &'r [String],
    rule: &'r LensFindingRule,
    terms: Vec<String>,
    contains_in: Vec<Vec<String>>,
    matches: Vec<(String, &'a Value)>,
    visited: usize,
    /// First path not examined because a bound was reached.
    stopped_at: Option<String>,
    /// First path holding values too deeply nested to read.
    too_deep_at: Option<String>,
}

impl<'a, 'r> RuleScan<'a, 'r> {
    fn new(scope: &'r [String], rule: &'r LensFindingRule) -> Result<Self> {
        Ok(Self {
            scope,
            rule,
            terms: rule
                .contains_any
                .iter()
                .map(|term| term.to_lowercase())
                .collect(),
            contains_in: rule
                .contains_in
                .iter()
                .map(|pointer| parse(pointer))
                .collect::<Result<_>>()?,
            matches: Vec::new(),
            visited: 0,
            stopped_at: None,
            too_deep_at: None,
        })
    }

    fn gap(&self) -> Option<String> {
        let Some(path) = self.stopped_at.as_deref() else {
            return self.too_deep_at.as_deref().map(|path| {
                format!(
                    "lens rule '{}' did not read values nested more than {LENS_VALUE_DEPTH} levels below '{path}'",
                    self.rule.kind
                )
            });
        };
        let bound = if self.matches.len() >= LENS_RULE_MATCH_LIMIT {
            format!("{LENS_RULE_MATCH_LIMIT} matches")
        } else {
            format!("{LENS_RULE_VISIT_BUDGET} values")
        };
        Some(format!(
            "lens rule '{}' stopped after {bound} at '{path}'; narrow --path to check the rest",
            self.rule.kind
        ))
    }

    /// Walk to every value the rule path selects inside the scope.
    fn resolve(&mut self, value: &'a Value, segments: &[String], depth: usize, path: &str) {
        if self.stopped_at.is_some() {
            return;
        }
        let Some((head, tail)) = segments.split_first() else {
            if depth >= self.scope.len() {
                self.offer(path, value);
            }
            return;
        };
        // Above the scope only the scope's own branch can lead to a match.
        let scoped = self.scope.get(depth);
        let head = if head == "*" { scoped } else { Some(head) };
        if let (Some(head), Some(scoped)) = (head, scoped)
            && head != scoped
        {
            return;
        }
        match (value, head) {
            (_, Some(key)) => {
                if let Some(child) = child(value, key) {
                    self.resolve(child, tail, depth + 1, &push(path, key));
                }
            }
            (Value::Array(items), None) => {
                for (index, item) in items.iter().enumerate() {
                    self.resolve(item, tail, depth + 1, &push(path, &index.to_string()));
                }
            }
            (Value::Object(map), None) => {
                let mut keys = map.keys().collect::<Vec<_>>();
                keys.sort();
                for key in keys {
                    self.resolve(&map[key], tail, depth + 1, &push(path, key));
                }
            }
            _ => {}
        }
    }

    /// Test one resolved value and keep it only when the rule actually matches.
    fn offer(&mut self, path: &str, value: &'a Value) {
        let matched = !is_absent_value(value)
            && (self.terms.is_empty()
                || if self.contains_in.is_empty() {
                    self.contains_term(path, value, 0)
                } else {
                    let pointers = std::mem::take(&mut self.contains_in);
                    let matched = pointers
                        .iter()
                        .any(|segments| self.contains_term_at(path, value, segments));
                    self.contains_in = pointers;
                    matched
                });
        self.visited += 1;
        let full = self.matches.len() >= LENS_RULE_MATCH_LIMIT;
        if (matched && full) || (!matched && self.visited > LENS_RULE_VISIT_BUDGET) {
            self.stopped_at = Some(path.to_string());
        } else if matched {
            self.matches.push((path.to_string(), value));
        }
    }

    fn contains_term_at(&mut self, path: &str, value: &Value, segments: &[String]) -> bool {
        let Some((head, tail)) = segments.split_first() else {
            return self.contains_term(path, value, 0);
        };
        match (value, head.as_str()) {
            (Value::Array(items), "*") => items
                .iter()
                .any(|item| self.contains_term_at(path, item, tail)),
            (Value::Object(map), "*") => map
                .values()
                .any(|item| self.contains_term_at(path, item, tail)),
            _ => child(value, head).is_some_and(|child| self.contains_term_at(path, child, tail)),
        }
    }

    /// Whether any string inside `value` reports one of the rule's terms. Field
    /// names are structure, not evidence: every JUnit case has a `failures`
    /// count, and that must not make every case a failure.
    fn contains_term(&mut self, path: &str, value: &Value, depth: usize) -> bool {
        if depth > LENS_VALUE_DEPTH {
            self.too_deep_at.get_or_insert_with(|| path.to_string());
            return false;
        }
        if self.visited > LENS_RULE_VISIT_BUDGET {
            return false;
        }
        self.visited += 1;
        match value {
            Value::String(text) => {
                let lower = text.to_lowercase();
                !is_passing_test_line(text)
                    && self.terms.iter().any(|term| reports_term(&lower, term))
            }
            Value::Array(items) => items
                .iter()
                .any(|item| self.contains_term(path, item, depth + 1)),
            Value::Object(map) => map
                .values()
                .any(|value| self.contains_term(path, value, depth + 1)),
            _ => false,
        }
    }
}

fn child<'v>(value: &'v Value, segment: &str) -> Option<&'v Value> {
    match value {
        Value::Object(map) => map.get(segment),
        Value::Array(items) => array_index(segment).and_then(|index| items.get(index)),
        _ => None,
    }
}

fn lens_command_hints(options: &FindingOptions, _path: &str, _kind: &str) -> FindingCommandHints {
    if options.cursor.is_none() {
        return FindingCommandHints::default();
    }
    let mut available = Vec::new();
    available.extend(
        options
            .hints
            .inspect
            .then_some(crate::NavigationCommand::Inspect),
    );
    available.extend(
        options
            .hints
            .expand
            .then_some(crate::NavigationCommand::Expand),
    );
    available.extend(
        options
            .hints
            .evidence
            .then_some(crate::NavigationCommand::Evidence),
    );
    available.extend(
        options
            .hints
            .search
            .then_some(crate::NavigationCommand::Search),
    );
    FindingCommandHints { available }
}

fn object_line_range(value: &Value) -> Option<crate::LineRange> {
    let map = value.as_object()?;
    Some(crate::LineRange {
        start: map.get("line_start")?.as_u64()?,
        end: map.get("line_end")?.as_u64()?,
        extra: Extra::new(),
    })
}

fn redaction_state(value: &Value) -> Option<RedactionState> {
    let mut visited = 0usize;
    let count = count_redactions(value, 0, &mut visited);
    (count > 0).then(|| RedactionState {
        redacted: true,
        redacted_paths: count,
        lossy: false,
        extra: Extra::new(),
    })
}

fn count_redactions(value: &Value, depth: usize, visited: &mut usize) -> u64 {
    if *visited >= 10_000 || depth > 64 {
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
            .map(|value| count_redactions(value, depth + 1, visited))
            .sum(),
        Value::Object(map) => map
            .values()
            .map(|value| count_redactions(value, depth + 1, visited))
            .sum(),
        _ => 0,
    }
}

/// Words ignored when deriving goal terms. Deliberately tiny: this is a
/// tiebreaker, not a retrieval engine, and a longer list would be one more
/// thing that silently changes ranking.
const GOAL_STOP_WORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "this", "that", "find", "show", "list", "what", "which",
    "why", "how", "into", "over", "only", "all", "any", "get",
];

/// Bytes of a candidate value scanned for goal terms. Bounds the work; the
/// scan is a ranking hint, not evidence, so a partial scan is acceptable.
const GOAL_TEXT_SCAN_BYTES: usize = 4_096;

/// Maximum distinct goal terms considered.
const GOAL_TERM_LIMIT: usize = 8;

/// Deterministic, model-free goal terms: lowercase alphanumeric words of at
/// least three characters, minus stop words, deduplicated, in first-seen order.
fn goal_terms(goal: Option<&str>) -> Vec<String> {
    let Some(goal) = goal else {
        return Vec::new();
    };
    let mut terms: Vec<String> = Vec::new();
    for word in goal.split(|character: char| !character.is_ascii_alphanumeric()) {
        if word.len() < 3 {
            continue;
        }
        let word = word.to_ascii_lowercase();
        if GOAL_STOP_WORDS.contains(&word.as_str()) || terms.contains(&word) {
            continue;
        }
        terms.push(word);
        if terms.len() >= GOAL_TERM_LIMIT {
            break;
        }
    }
    terms
}

/// Fraction of goal terms present in each finding's own value, keyed by path.
/// Empty when no usable goal terms exist, which keeps ordering byte-identical
/// to the no-goal case.
fn goal_lexical_scores(
    payload: &Value,
    findings: &[Finding],
    terms: &[String],
) -> BTreeMap<String, f64> {
    let mut scores = BTreeMap::new();
    if terms.is_empty() {
        return scores;
    }
    for finding in findings {
        if scores.contains_key(&finding.path) {
            continue;
        }
        let score = get(payload, &finding.path)
            .ok()
            .flatten()
            .map_or(0.0, |value| goal_overlap(value, terms));
        scores.insert(finding.path.clone(), score);
    }
    scores
}

fn goal_overlap(value: &Value, terms: &[String]) -> f64 {
    let text = match value {
        Value::String(text) => Cow::Borrowed(text.as_str()),
        other => Cow::Owned(other.to_string()),
    };
    let mut cut = text.len().min(GOAL_TEXT_SCAN_BYTES);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let text = text[..cut].to_ascii_lowercase();
    let hits = terms
        .iter()
        .filter(|term| text.contains(term.as_str()))
        .count();
    hits as f64 / terms.len() as f64
}

fn severity_priority(severity: &Option<String>) -> u8 {
    match severity.as_deref() {
        Some("critical" | "fatal") => 3,
        Some("error") => 2,
        Some("warning") => 1,
        _ => 0,
    }
}

fn round_confidence(value: f64) -> f64 {
    (value.clamp(0.0, 1.0) * 100.0).round() / 100.0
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

/// Parsed view fields: shown name to stored location below the view root.
type Selectors<'m> = BTreeMap<&'m str, Vec<String>>;

fn select_fields(value: &Value, selectors: &Selectors<'_>) -> Value {
    let select = |item: &Value| {
        Value::Object(
            selectors
                .iter()
                .filter_map(|(name, segments)| {
                    Some((name.to_string(), select_segments(item, segments)?))
                })
                .collect::<Map<_, _>>(),
        )
    };
    match value {
        Value::Array(items) => Value::Array(items.iter().map(select).collect()),
        _ => select(value),
    }
}

/// Resolve one selector. A `*` yields one entry per element, `null` where the
/// element has no such value, so columns selected from the same array stay
/// aligned. A column that no element has is left out like any missing field.
fn select_segments(value: &Value, segments: &[String]) -> Option<Value> {
    let Some((head, tail)) = segments.split_first() else {
        return Some(value.clone());
    };
    if head != "*" {
        return select_segments(child(value, head)?, tail);
    }
    let selected = match value {
        Value::Array(items) => items
            .iter()
            .map(|item| select_segments(item, tail))
            .collect::<Vec<_>>(),
        Value::Object(map) => map
            .values()
            .map(|item| select_segments(item, tail))
            .collect(),
        _ => return None,
    };
    (selected.is_empty() || selected.iter().any(Option::is_some)).then(|| {
        Value::Array(
            selected
                .into_iter()
                .map(|value| value.unwrap_or(Value::Null))
                .collect(),
        )
    })
}

/// Translate a path inside the lens view (`/items/0/messages/2`) to where the
/// value is stored (`/items/0/status/conditions/2/message`), which is the only
/// address navigation commands accept. `None` when the path is not below a
/// selected field, because such a path is already a stored one.
fn stored_path(
    target: &Value,
    selectors: &Selectors<'_>,
    root_path: &str,
    shown: &str,
) -> Option<String> {
    let depth = parse(root_path).ok()?.len();
    let segments = parse(shown).ok()?;
    let mut rest = segments.get(depth..)?.iter();
    let mut path = root_path.to_string();
    let mut value = target;
    if target.is_array() {
        let index = rest.next()?;
        path = push(&path, index);
        value = child(target, index)?;
    }
    for segment in selectors.get(rest.next()?.as_str())? {
        let key = if segment == "*" {
            let Some(shown_index) = rest.next() else {
                // The column as a whole: its values live in this container.
                return Some(path);
            };
            match value {
                Value::Object(map) => map.keys().nth(array_index(shown_index)?)?,
                _ => shown_index,
            }
        } else {
            segment
        };
        path = push(&path, key);
        value = child(value, key)?;
    }
    for segment in rest {
        path = push(&path, segment);
    }
    Some(path)
}

/// Whether the selected fields show everything stored below the view root.
fn view_covers(target: &Value, selectors: &Selectors<'_>) -> bool {
    fn covers(value: &Value, selectors: &[&[String]]) -> bool {
        if selectors.iter().any(|segments| segments.is_empty()) {
            return true;
        }
        let below = |key: &str| {
            selectors
                .iter()
                .filter(|segments| segments[0] == "*" || segments[0] == key)
                .map(|segments| &segments[1..])
                .collect::<Vec<_>>()
        };
        match value {
            _ if selectors.is_empty() => false,
            Value::Object(map) => map.iter().all(|(key, child)| covers(child, &below(key))),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .all(|(index, child)| covers(child, &below(&index.to_string()))),
            _ => false,
        }
    }
    let selectors = selectors.values().map(Vec::as_slice).collect::<Vec<_>>();
    match target {
        Value::Array(items) => items.iter().all(|item| covers(item, &selectors)),
        _ => covers(target, &selectors),
    }
}

/// The declared omissions that this payload actually has. A pattern such as
/// `/items/*/body` keeps its form and names its first match as `example`,
/// because only a concrete path can be expanded.
fn manifest_omissions(manifest: &LensManifest, payload: &Value) -> Result<Vec<OmittedRegion>> {
    let mut omitted = Vec::new();
    for omission in &manifest.omit {
        let Some(example) = first_match(payload, &parse(&omission.path)?, "") else {
            continue;
        };
        let mut extra = omission.extra.clone();
        extra.insert("expandable".to_string(), json!(omission.expandable));
        if example != omission.path {
            extra.insert("example".to_string(), json!(example));
        }
        omitted.push(OmittedRegion {
            path: omission.path.clone(),
            reason: omission.reason,
            detail: omission.detail.clone(),
            extra,
        });
    }
    Ok(omitted)
}

/// The first stored path that `segments` select. `*` stands for any item.
fn first_match(value: &Value, segments: &[String], path: &str) -> Option<String> {
    let Some((head, tail)) = segments.split_first() else {
        return Some(path.to_string());
    };
    if head != "*" {
        return first_match(child(value, head)?, tail, &push(path, head));
    }
    match value {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(index, item)| first_match(item, tail, &push(path, &index.to_string()))),
        Value::Object(map) => {
            let mut keys = map.keys().collect::<Vec<_>>();
            keys.sort();
            keys.into_iter()
                .find_map(|key| first_match(&map[key], tail, &push(path, key)))
        }
        _ => None,
    }
}

fn dedupe_omitted(omitted: &mut Vec<OmittedRegion>) {
    let mut seen = std::collections::BTreeSet::new();
    omitted.retain(|entry| seen.insert((entry.path.clone(), entry.reason)));
}

fn lens_error(manifest: &LensManifest, reason: impl Into<String>) -> CoreError {
    CoreError::BadArgs {
        operation: format!("lens {}", manifest.id),
        reason: reason.into(),
    }
}
