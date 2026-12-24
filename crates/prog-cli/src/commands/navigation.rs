//! Cursor navigation commands: inspect, evidence, and search.

use crate::*;

pub(crate) struct CursorContext {
    pub(crate) record: ValidatedCursor,
    entry: CacheEntryMeta,
    observation: Option<prog_core::ObservationRecord>,
    pub(crate) payload: PersistedPayload,
    pub(crate) target_path: String,
    age_seconds: u64,
    pub(crate) cache: CacheInfo,
}

pub(crate) fn cursor_context(
    store: &Store,
    cursor: &str,
    requested_path: &str,
) -> Result<CursorContext> {
    let record = store.get_cursor(cursor)?;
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
        // Cache entries are mutable reuse indexes, while cursors are minted
        // for one immutable observation. A later refresh may replace the
        // entry under the same cache key; navigation must remain bound to the
        // capture named by the cursor or it would return evidence from a
        // different run.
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
    let target_path = if requested_path.is_empty() {
        record.root_path.clone()
    } else {
        requested_path.to_string()
    };
    let scoped = ScopedSlice::new(
        ExpansionScope::from_cursor(&record)?,
        SliceRequest {
            path: Some(target_path.clone()),
            limit: None,
            depth: None,
            fields: Vec::new(),
            omit: Vec::new(),
            extra: Extra::new(),
        },
    )?;
    let target_path = scoped.target_path().as_str().to_string();
    if prog_core::pointer::get(payload.as_value(), &target_path)?.is_none() {
        return Err(CoreError::PathNotFound {
            path: target_path,
            hint: prog_core::pointer::siblings_hint(payload.as_value(), requested_path),
        });
    }
    let age_seconds = age_seconds(&entry.created_at)?;
    let cache = cache_info(CacheStatus::Hit, &entry, Some(age_seconds));
    Ok(CursorContext {
        record,
        entry,
        observation,
        payload,
        target_path,
        age_seconds,
        cache,
    })
}

const MAX_INSPECT_LIMIT: usize = 100;
const MAX_SEARCH_LIMIT: usize = 200;

pub(crate) fn inspect_cursor(
    store: &Store,
    lens_dir: Option<&Path>,
    args: &InspectArgs,
    ctx: &InvocationContext,
) -> Result<InspectResponse> {
    if args.goal.trim().is_empty() {
        return Err(CoreError::BadArgs {
            operation: "inspect".to_string(),
            reason: "--goal must not be empty".to_string(),
        });
    }
    if args.limit > MAX_INSPECT_LIMIT {
        return Err(CoreError::BadArgs {
            operation: "inspect".to_string(),
            reason: format!("--limit must be at most {MAX_INSPECT_LIMIT}"),
        });
    }
    let context = cursor_context(store, &args.cursor, &args.path)?;
    let request = InspectRequest::builder(args.cursor.clone())
        .goal(args.goal.clone())
        .scope_path(context.target_path.clone())
        .limit(args.limit)
        .hints(CommandHintConfig::NAV_ALL)
        .build();
    let mut lens_warnings = Vec::new();
    let lens = cursor_lens(lens_dir, context.record.record(), &mut lens_warnings);
    let options = FindingOptions {
        goal: Some(args.goal.clone()),
        cursor: Some(args.cursor.clone()),
        scope_path: Some(context.target_path.clone()),
        kind: args.kind.clone(),
        limit: args.limit,
        hints: CommandHintConfig::NAV_ALL,
        workspace_root: std::env::current_dir().ok(),
        identity: FindingIdentityContext {
            provider: context
                .observation
                .as_ref()
                .and_then(|observation| observation.provider.clone()),
            parser: context
                .observation
                .as_ref()
                .and_then(|observation| observation.parser.clone()),
            lens: context
                .observation
                .as_ref()
                .and_then(|observation| observation.lens.clone()),
        },
    };
    let scan = scan_findings_with_lens(context.payload.as_value(), &options, lens.as_ref())?;
    let total = scan.total;
    if !scan.gaps.is_empty() {
        lens_warnings.push(
            "inspect findings are partial; narrow --path to traverse a smaller subtree".to_string(),
        );
    }
    let partial = !scan.gaps.is_empty();
    let mut response = inspect_response(&request, scan);
    response.warnings.extend(lens_warnings);
    if partial {
        response.omitted.push(OmittedRegion {
            path: context.target_path.clone(),
            reason: OmissionReason::NodeBudget,
            detail: Some("inspect finding traversal reached its bound".to_string()),
            extra: Extra::new(),
        });
    }
    for finding in &mut response.findings {
        if let Some(value) = prog_core::pointer::get(context.payload.as_value(), &finding.path)? {
            finding.evidence_ref = Some(evidence_ref(EvidenceRefInput {
                source_id: &context.record.source_id,
                operation: &context.record.operation,
                cursor: Some(&args.cursor),
                path: &finding.path,
                value,
                observation: context.observation.as_ref(),
                provenance: context.entry.provenance.as_ref(),
                cache: Some(&context.cache),
                omitted: &[],
                redacted_paths: 0,
            }));
        }
    }
    let cache_stale = cache_is_stale(Some(&context.cache));
    response.cache = Some(context.cache);
    if cache_stale {
        response.warnings.push(format!(
            "cached payload age_seconds={}; inspect did not contact upstream",
            context.age_seconds
        ));
    }
    bound_inspect_response(&mut response, total, args.limit, ctx.max_envelope_bytes())?;
    Ok(response)
}

pub(crate) fn evidence_cursor(
    store: &Store,
    lens_dir: Option<&Path>,
    args: &EvidenceArgs,
    ctx: &InvocationContext,
) -> Result<EvidenceBlock> {
    let context = cursor_context(store, &args.cursor, &args.path)?;
    let value = prog_core::pointer::get(context.payload.as_value(), &context.target_path)?
        .expect("cursor_context validated the target path");
    let mut block = evidence_block(
        context.payload.as_value(),
        args.cursor.clone(),
        &context.target_path,
    )?;
    let mut lens_warnings = Vec::new();
    let lens = cursor_lens(lens_dir, context.record.record(), &mut lens_warnings);
    if let Some(finding) = scan_findings_with_lens(
        context.payload.as_value(),
        &FindingOptions {
            cursor: Some(args.cursor.clone()),
            scope_path: Some(context.target_path.clone()),
            // Any number of findings below this path may outrank the one on it.
            limit: usize::MAX,
            hints: CommandHintConfig::NAV_ALL,
            ..FindingOptions::default()
        },
        lens.as_ref(),
    )?
    .findings
    .into_iter()
    .find(|finding| finding.path == context.target_path)
    {
        block.kind = finding.kind;
        if let Some(lens_id) = finding.lens_id {
            block.extra.insert("lens_id".to_string(), json!(lens_id));
        }
    }
    block.warnings.extend(lens_warnings);
    block.evidence_ref = Some(evidence_ref(EvidenceRefInput {
        source_id: &context.record.source_id,
        operation: &context.record.operation,
        cursor: Some(&args.cursor),
        path: &context.target_path,
        value,
        observation: context.observation.as_ref(),
        provenance: context.entry.provenance.as_ref(),
        cache: Some(&context.cache),
        omitted: &[],
        redacted_paths: 0,
    }));
    block.source_command = source_command_from_provenance(context.entry.provenance.as_ref());
    block.provenance = context.entry.provenance;
    let cache_stale = cache_is_stale(Some(&context.cache));
    block.cache = Some(context.cache);
    if cache_stale {
        block.warnings.push(format!(
            "cached payload age_seconds={}; evidence did not contact upstream",
            context.age_seconds
        ));
    }
    bound_evidence_block(&mut block, ctx.max_envelope_bytes())?;
    Ok(block)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_cursor(
    store: &Store,
    lens_dir: Option<&Path>,
    cursor: &str,
    query: Option<String>,
    kind: Option<String>,
    path: &str,
    limit: usize,
    case_sensitive: bool,
    regex: bool,
    ctx: &InvocationContext,
) -> Result<SearchResponse> {
    if limit > MAX_SEARCH_LIMIT {
        return Err(CoreError::BadArgs {
            operation: "search".to_string(),
            reason: format!("--limit must be at most {MAX_SEARCH_LIMIT}"),
        });
    }
    let context = cursor_context(store, cursor, path)?;
    let mut lens_warnings = Vec::new();
    let lens = cursor_lens(lens_dir, context.record.record(), &mut lens_warnings);
    let mut response = search_payload_with_lens(
        context.payload.as_value(),
        cursor.to_string(),
        &SearchOptions {
            query,
            kind,
            scope_path: Some(context.target_path),
            limit,
            case_sensitive,
            regex,
            workspace_root: std::env::current_dir().ok(),
            ..SearchOptions::default()
        },
        lens.as_ref(),
    )?;
    response.warnings.extend(lens_warnings);
    let cache_stale = cache_is_stale(Some(&context.cache));
    response.cache = Some(context.cache);
    if cache_stale {
        response.warnings.push(format!(
            "cached payload age_seconds={}; search did not contact upstream",
            context.age_seconds
        ));
    }
    bound_search_response(&mut response, limit, ctx.max_envelope_bytes())?;
    Ok(response)
}

fn cursor_lens(
    lens_dir: Option<&Path>,
    record: &prog_core::CursorRecord,
    warnings: &mut Vec<String>,
) -> Option<LensManifest> {
    let id = record.extra.get("lens_id").and_then(Value::as_str)?;
    match load_lens(lens_dir, id, "inspect") {
        Ok(lens) => Some(lens),
        Err(error) => {
            warnings.push(format!(
                "lens '{id}' recorded on the cursor could not be loaded; used generic findings: {error}"
            ));
            None
        }
    }
}

fn source_command_from_provenance(provenance: Option<&CallProvenance>) -> Option<String> {
    let argv = provenance?
        .extra
        .get("run")?
        .get("argv")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    Some(
        argv.into_iter()
            .map(shell_quote)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Say how many results are not shown and what actually shows more of them:
/// a higher limit only helps while the limit is what cut the list.
fn left_out_warning(
    noun: &str,
    shown: usize,
    total: usize,
    limit: usize,
    max_limit: usize,
    narrow: &str,
) -> String {
    let advice = if shown < limit {
        format!("the rest did not fit the output budget; {narrow}, or raise --budget-bytes")
    } else if limit < max_limit {
        format!("raise --limit (at most {max_limit}), or {narrow}")
    } else {
        format!("--limit is at its maximum; {narrow}")
    };
    format!("showing {shown} of {total} {noun}; {advice}")
}

fn bound_inspect_response(
    response: &mut InspectResponse,
    total: usize,
    limit: usize,
    budget: usize,
) -> Result<()> {
    let core_warning = prog_core::findings_left_out(response.findings.len(), total);
    response.warnings.retain(|warning| *warning != core_warning);
    let requested = response.findings.len();
    while total > response.findings.len() || serde_json::to_vec(response)?.len() > budget {
        // Measure with the final warning in place, so that it always fits too.
        response.warnings.push(left_out_warning(
            "findings",
            response.findings.len(),
            total,
            limit,
            MAX_INSPECT_LIMIT,
            "narrow with --kind or --path",
        ));
        if serde_json::to_vec(response)?.len() <= budget || response.findings.is_empty() {
            break;
        }
        response.warnings.pop();
        response.findings.pop();
    }
    if response.findings.len() < requested
        && response
            .omitted
            .iter()
            .all(|region| region.reason != OmissionReason::NodeBudget)
    {
        response.omitted.push(OmittedRegion {
            path: response.scope_path.clone().unwrap_or_default(),
            reason: OmissionReason::NodeBudget,
            detail: Some("inspect findings were compacted to the disclosure budget".to_string()),
            extra: Extra::new(),
        });
        while serde_json::to_vec(response)?.len() > budget && !response.findings.is_empty() {
            response.findings.pop();
        }
    }
    if serde_json::to_vec(response)?.len() > budget {
        response.warnings.truncate(1);
        response.omitted.truncate(1);
    }
    Ok(())
}

fn bound_search_response(response: &mut SearchResponse, limit: usize, budget: usize) -> Result<()> {
    let matched = response
        .extra
        .get("matched")
        .and_then(Value::as_u64)
        .and_then(|matched| usize::try_from(matched).ok())
        .unwrap_or(response.hits.len());
    let core_warning = prog_core::matches_left_out(response.hits.len(), matched);
    response.warnings.retain(|warning| *warning != core_warning);
    while matched > response.hits.len() || serde_json::to_vec(response)?.len() > budget {
        response.warnings.push(left_out_warning(
            "matches",
            response.hits.len(),
            matched,
            limit,
            MAX_SEARCH_LIMIT,
            "narrow with --path or a more specific query",
        ));
        if serde_json::to_vec(response)?.len() <= budget || response.hits.is_empty() {
            break;
        }
        response.warnings.pop();
        response.hits.pop();
        if response.omitted.is_empty() {
            response.omitted.push(OmittedRegion {
                path: response.scope_path.clone().unwrap_or_default(),
                reason: OmissionReason::NodeBudget,
                detail: Some("search hits were compacted to the disclosure budget".to_string()),
                extra: Extra::new(),
            });
        }
    }
    Ok(())
}

fn bound_evidence_block(block: &mut EvidenceBlock, max_envelope_bytes: usize) -> Result<()> {
    let budget = max_envelope_bytes;
    if serde_json::to_vec(block)?.len() > budget {
        block.citations.truncate(1);
        if let Some(citation) = block.citations.first_mut() {
            citation.excerpt = json!("excerpt compacted; use commands.expand");
        }
        block.excerpt = json!("excerpt compacted; use commands.expand");
        block.warnings.truncate(2);
        block
            .warnings
            .push("evidence excerpt compacted to the disclosure budget".to_string());
    }
    if serde_json::to_vec(block)?.len() > budget {
        block.provenance = None;
        block.citations.clear();
        block.extra.clear();
        block.warnings.truncate(1);
        block.summary = block.summary.chars().take(180).collect();
        block
            .commands
            .available
            .retain(|command| matches!(command, prog_core::NavigationCommand::Expand));
    }
    Ok(())
}
