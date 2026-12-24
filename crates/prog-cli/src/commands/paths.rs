//! Cursor-path navigation command.

use std::collections::BTreeSet;

use crate::*;

/// Which bound left paths out of a listing. They need different advice.
#[derive(Debug, Default, Clone, Copy)]
struct PathBounds {
    limit: bool,
    depth: bool,
}

/// Lists the paths that match the filters. Filtering happens during the walk,
/// so that `limit` counts matches and not everything that precedes them.
struct PathCollector<'a> {
    filters: &'a PathFilters,
    omitted: BTreeMap<&'a str, &'a OmittedRegion>,
    limit: usize,
    paths: Vec<PathEntry>,
    reached: PathBounds,
}

impl<'a> PathCollector<'a> {
    fn new(filters: &'a PathFilters, omitted: &'a [OmittedRegion], limit: usize) -> Self {
        Self {
            filters,
            omitted: omitted
                .iter()
                .map(|region| (region.path.as_str(), region))
                .collect(),
            limit,
            paths: Vec::new(),
            reached: PathBounds::default(),
        }
    }

    fn visit(&mut self, value: &Value, path: &str, depth: usize) {
        self.offer(
            path,
            value_kind(value),
            value.is_array() || value.is_object(),
        );
        let children = match value {
            Value::Array(items) => items.len(),
            Value::Object(map) => map.len(),
            _ => 0,
        };
        if children == 0 || self.reached.limit {
            return;
        }
        if depth == 0 {
            self.reached.depth = true;
            return;
        }
        match value {
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.visit(
                        item,
                        &prog_core::pointer::push(path, &index.to_string()),
                        depth - 1,
                    );
                    if self.reached.limit {
                        return;
                    }
                }
            }
            Value::Object(map) => {
                let mut keys = map.keys().collect::<Vec<_>>();
                keys.sort();
                for key in keys {
                    self.visit(&map[key], &prog_core::pointer::push(path, key), depth - 1);
                    if self.reached.limit {
                        return;
                    }
                }
            }
            _ => {}
        }
    }

    fn offer(&mut self, path: &str, kind: &str, has_parts: bool) {
        let region = self.omitted.get(path);
        let entry = PathEntry {
            path: path.to_string(),
            kind: kind.to_string(),
            expandable: has_parts || region.is_some(),
            omitted_reason: region.map(|region| region.reason),
            detail: region.and_then(|region| region.detail.clone()),
            evidence_ref: None,
        };
        if !path_matches_filters(&entry, self.filters) {
            return;
        }
        if self.paths.len() >= self.limit {
            self.reached.limit = true;
            return;
        }
        self.paths.push(entry);
    }

    /// Omitted regions that the walk did not reach, for example below `depth`.
    fn offer_unlisted(&mut self, omitted: &[OmittedRegion]) {
        let listed = self
            .paths
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<BTreeSet<_>>();
        for region in omitted {
            if !listed.contains(&region.path) {
                self.offer(&region.path, "omitted", true);
            }
        }
    }
}

fn attach_path_evidence_refs(
    paths: &mut [PathEntry],
    payload: &Value,
    context: PathEvidenceContext<'_>,
) -> Result<()> {
    for path in paths {
        if !path.expandable && path.omitted_reason.is_none() {
            continue;
        }
        if let Some(value) = prog_core::pointer::get(payload, &path.path)? {
            path.evidence_ref = Some(evidence_ref(EvidenceRefInput {
                source_id: &context.record.source_id,
                operation: &context.record.operation,
                cursor: Some(context.cursor),
                path: &path.path,
                value,
                observation: context.observation,
                provenance: context.entry.provenance.as_ref(),
                cache: Some(context.cache),
                omitted: context.omitted,
                redacted_paths: 0,
            }));
        }
    }
    Ok(())
}

pub(crate) fn expansion_next_actions(
    cursor: Option<&str>,
    operation: Option<&str>,
    omitted: &[OmittedRegion],
    limit: usize,
) -> Vec<NextAction> {
    if cursor.is_none() {
        return Vec::new();
    }
    let mut ranked = omitted.iter().collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        omission_priority(right.reason)
            .cmp(&omission_priority(left.reason))
            .then_with(|| left.path.cmp(&right.path))
    });
    ranked
        .into_iter()
        .take(limit)
        .map(|region| expansion_next_action(operation, region))
        .collect()
}

fn expansion_next_action(operation: Option<&str>, region: &OmittedRegion) -> NextAction {
    let action_kind = if region.reason == OmissionReason::LargeString {
        "evidence"
    } else {
        "expand"
    };
    let mut extra = Extra::new();
    extra.insert(
        "priority".to_string(),
        json!(omission_priority(region.reason)),
    );
    extra.insert(
        "omitted_reason".to_string(),
        json!(omission_reason_name(region.reason)),
    );
    if let Some(detail) = &region.detail {
        extra.insert("detail".to_string(), json!(detail));
    }
    NextAction {
        kind: action_kind.to_string(),
        operation: operation.map(str::to_string),
        // A pattern such as `/items/*/body` cannot be expanded; its first match can.
        path: Some(
            region
                .extra
                .get("example")
                .and_then(Value::as_str)
                .unwrap_or(&region.path)
                .to_string(),
        ),
        reason: None,
        scope: None,
        exactness: None,
        derived_from: None,
        extra,
        ..NextAction::default()
    }
}

pub(crate) fn action_templates(
    actions: &[NextAction],
) -> BTreeMap<String, prog_core::ActionTemplate> {
    let mut templates = BTreeMap::new();
    for kind in ["evidence", "expand"] {
        if actions.iter().any(|action| action.kind == kind) {
            templates.insert(
                kind.to_string(),
                prog_core::ActionTemplate {
                    argv: vec![
                        "prog".to_string(),
                        kind.to_string(),
                        "{cursor}".to_string(),
                        "--path".to_string(),
                        "{path}".to_string(),
                    ],
                    scope: prog_core::ActionScope::CachedEvidence,
                    exactness: prog_core::ActionExactness::Exact,
                },
            );
        }
    }
    templates
}

fn omission_priority(reason: OmissionReason) -> u8 {
    match reason {
        OmissionReason::LargeString => 90,
        OmissionReason::DeepObject => 80,
        OmissionReason::ManyFields => 70,
        OmissionReason::LongArray => 60,
        OmissionReason::NodeBudget => 50,
        OmissionReason::Redacted => 10,
    }
}

fn omission_reason_name(reason: OmissionReason) -> &'static str {
    match reason {
        OmissionReason::LargeString => "large_string",
        OmissionReason::LongArray => "long_array",
        OmissionReason::ManyFields => "many_fields",
        OmissionReason::DeepObject => "deep_object",
        OmissionReason::NodeBudget => "node_budget",
        OmissionReason::Redacted => "redacted",
    }
}

struct PathFilters {
    reason: Option<OmissionReason>,
    fields: BTreeSet<String>,
    omitted_only: bool,
    expandable_only: bool,
}

pub(crate) fn paths_cursor(
    store: &Store,
    args: &PathsArgs,
    ctx: &InvocationContext,
) -> Result<PathsResponse> {
    let filters = path_filters(args)?;
    let record = store.get_cursor(&args.cursor)?;
    let mut entry = store
        .get_entry(&record.cache_key)?
        .ok_or_else(|| CoreError::CacheMiss(record.cache_key.clone()))?;
    let observation = record
        .observation_id
        .as_deref()
        .map(|observation_id| store.get_observation(observation_id))
        .transpose()?
        .flatten();
    if let Some(observation) = &observation {
        entry.payload_hash.clone_from(&observation.payload_hash);
        entry.payload_bytes = observation.capture.stored_bytes;
        entry.observation_id = Some(observation.observation_id.clone());
        entry.provenance.clone_from(&observation.provenance);
        entry.created_at.clone_from(&record.created_at);
        entry.expires_at.clone_from(&record.expires_at);
    }
    let payload = store
        .get_payload(&entry.payload_hash)?
        .ok_or_else(|| CoreError::CacheMiss(record.cache_key.clone()))?;
    let requested_prefix = if args.prefix.is_empty() {
        record.root_path.clone()
    } else {
        args.prefix.clone()
    };
    let scoped = ScopedSlice::new(
        ExpansionScope::from_cursor(&record)?,
        SliceRequest {
            path: Some(requested_prefix),
            limit: None,
            depth: None,
            fields: Vec::new(),
            omit: Vec::new(),
            extra: Extra::new(),
        },
    )?;
    let prefix = scoped.target_path().as_str().to_string();
    let value = payload.as_value();
    let target =
        prog_core::pointer::get(value, &prefix)?.ok_or_else(|| CoreError::PathNotFound {
            path: prefix.clone(),
            hint: prog_core::pointer::siblings_hint(value, &prefix),
        })?;
    let projection = project(target, &PreviewPolicy::default(), &prefix);
    let projected_omitted = projection.omitted.clone();
    let mut collector = PathCollector::new(&filters, &projected_omitted, args.limit);
    collector.visit(target, &prefix, args.depth);
    collector.offer_unlisted(&projected_omitted);
    let PathCollector {
        mut paths, reached, ..
    } = collector;
    let omitted = projection
        .omitted
        .into_iter()
        .filter(|region| omitted_matches_filters(region, &filters))
        .collect::<Vec<_>>();
    let next_actions = expansion_next_actions(
        Some(args.cursor.as_str()),
        Some(record.operation.as_str()),
        &omitted,
        args.limit.min(10),
    );
    let age = age_seconds(&entry.created_at)?;
    let mut warnings = Vec::new();
    if reached.limit {
        warnings.push(format!(
            "path listing reached --limit {}; use --prefix to narrow the result",
            args.limit
        ));
    }
    if reached.depth {
        warnings.push(format!(
            "path listing stopped at --depth {}; raise it, or use --prefix to start deeper",
            args.depth
        ));
    }
    let cache = cache_info(CacheStatus::Hit, &entry, Some(age));
    if cache_is_stale(Some(&cache)) {
        warnings.push(format!(
            "cached payload age_seconds={age}; re-run the original observation or call to refresh"
        ));
    }
    attach_path_evidence_refs(
        &mut paths,
        value,
        PathEvidenceContext {
            record: record.record(),
            entry: &entry,
            observation: observation.as_ref(),
            cache: &cache,
            omitted: &projected_omitted,
            cursor: &args.cursor,
        },
    )?;

    let action_templates = action_templates(&next_actions);
    let mut response = PathsResponse {
        schema: DISCLOSURE_SCHEMA,
        cursor: args.cursor.clone(),
        source_id: record.source_id.clone(),
        operation: record.operation.clone(),
        root_path: record.root_path.clone(),
        prefix,
        paths,
        omitted,
        next_actions,
        action_templates,
        cache,
        warnings,
    };
    fit_paths(&mut response, ctx)?;
    Ok(response)
}

/// Keep as many entries as the response budget allows, and say how many there
/// are. Measured in the view that is printed: a compact entry is much smaller.
fn fit_paths(response: &mut PathsResponse, ctx: &InvocationContext) -> Result<()> {
    let budget = ctx.max_envelope_bytes();
    let fits = |response: &PathsResponse| -> Result<bool> {
        let mut value = serde_json::to_value(response)?;
        if ctx.view == prog_core::ResponseView::Compact {
            value = prog_core::compact_view(&value);
        }
        Ok(serde_json::to_vec(&value)?.len() <= budget)
    };
    if fits(response)? {
        return Ok(());
    }
    // The entries name every omitted region too, so these lists give way first.
    let regions = response.omitted.len();
    while response.omitted.len() > 1 && serde_json::to_vec(&response.omitted)?.len() > budget / 4 {
        response.omitted.truncate(response.omitted.len() / 2);
    }
    if response.omitted.len() < regions {
        response.warnings.push(format!(
            "listing {} of {regions} omitted regions to fit the response budget; use --omitted-only for the rest",
            response.omitted.len()
        ));
    }
    let all = std::mem::take(&mut response.paths);
    let warnings = response.warnings.len();
    let show = |response: &mut PathsResponse, count: usize| {
        response.paths = all[..count].to_vec();
        response.warnings.truncate(warnings);
        if count < all.len() {
            response.warnings.push(format!(
                "showing {count} of {} listed paths to fit the response budget; narrow with --prefix, --field, or --omitted-only",
                all.len()
            ));
        }
    };
    let (mut fitting, mut too_many) = (0, all.len() + 1);
    while too_many - fitting > 1 {
        let middle = fitting + (too_many - fitting) / 2;
        show(response, middle);
        if fits(response)? {
            fitting = middle;
        } else {
            too_many = middle;
        }
    }
    show(response, fitting);
    Ok(())
}

fn path_filters(args: &PathsArgs) -> Result<PathFilters> {
    let reason = args
        .reason
        .as_deref()
        .map(parse_omission_reason)
        .transpose()?;
    Ok(PathFilters {
        reason,
        fields: args.field.iter().cloned().collect(),
        omitted_only: args.omitted_only || reason.is_some(),
        expandable_only: args.expandable_only,
    })
}

fn parse_omission_reason(raw: &str) -> Result<OmissionReason> {
    let normalized = raw.replace('-', "_").to_ascii_lowercase();
    match normalized.as_str() {
        "large_string" => Ok(OmissionReason::LargeString),
        "long_array" => Ok(OmissionReason::LongArray),
        "many_fields" => Ok(OmissionReason::ManyFields),
        "deep_object" => Ok(OmissionReason::DeepObject),
        "node_budget" => Ok(OmissionReason::NodeBudget),
        "redacted" => Ok(OmissionReason::Redacted),
        _ => Err(CoreError::BadArgs {
            operation: "paths --reason".to_string(),
            reason: format!(
                "unknown omission reason '{raw}'; expected one of large_string, long_array, many_fields, deep_object, node_budget, redacted"
            ),
        }),
    }
}

fn path_matches_filters(path: &PathEntry, filters: &PathFilters) -> bool {
    if filters.expandable_only && !path.expandable {
        return false;
    }
    if filters.omitted_only && path.omitted_reason.is_none() {
        return false;
    }
    if let Some(reason) = filters.reason
        && path.omitted_reason != Some(reason)
    {
        return false;
    }
    filters.fields.is_empty() || path_has_any_field(&path.path, &filters.fields)
}

fn omitted_matches_filters(region: &OmittedRegion, filters: &PathFilters) -> bool {
    if let Some(reason) = filters.reason
        && region.reason != reason
    {
        return false;
    }
    filters.fields.is_empty() || path_has_any_field(&region.path, &filters.fields)
}

fn path_has_any_field(path: &str, fields: &BTreeSet<String>) -> bool {
    prog_core::pointer::parse(path)
        .map(|segments| segments.iter().any(|segment| fields.contains(segment)))
        .unwrap_or(false)
}
