//! Cursor-expansion command.

use crate::commands::envelope::finalize_envelope_bytes;
use crate::*;

pub(crate) fn expand_cursor(
    store: &Store,
    args: &ExpandArgs,
    ctx: &InvocationContext,
) -> Result<DisclosureEnvelope> {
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
        // Cache age/TTL must use one clock pair. Mixing the observation's
        // capture second with the cursor's expiry second can fabricate a
        // one-second TTL increase when minting crosses a second boundary.
        entry.created_at.clone_from(&record.created_at);
        entry.expires_at.clone_from(&record.expires_at);
    }
    let payload = store
        .get_payload(&entry.payload_hash)?
        .ok_or_else(|| CoreError::CacheMiss(record.cache_key.clone()))?;
    let slice = SliceRequest {
        path: if args.path.is_empty() {
            None
        } else {
            Some(args.path.clone())
        },
        limit: args.limit,
        depth: args.depth,
        fields: args.fields.clone(),
        omit: Vec::new(),
        extra: Extra::new(),
    };
    let scoped = ScopedSlice::new(ExpansionScope::from_cursor(&record)?, slice.clone())?;
    let age = age_seconds(&entry.created_at)?;
    let cache = cache_info(CacheStatus::Hit, &entry, Some(age));
    let mut warnings = Vec::new();
    if cache_is_stale(Some(&cache)) {
        warnings.push(format!(
            "cached payload age_seconds={age}; re-run `prog call {} {} --refresh` to refresh",
            record.source_id, record.operation
        ));
    }

    let (target_path, selected) = slice_value(&payload, &scoped)?;
    let unknown_fields = prog_core::unknown_fields(&selected, &args.fields);
    for field in &unknown_fields {
        warnings.push(format!(
            "no object at {} has the field '{field}', so it is not in the result; --fields takes top-level field names",
            if target_path.is_empty() { "the cursor root" } else { &target_path }
        ));
    }
    let page = requested_page(args, &selected)?;

    if let Some(path) = &args.out {
        if page.is_some() {
            warnings.push(
                "--out writes the whole selection; --limit and --offset do not apply to it"
                    .to_string(),
            );
        }
        let bytes = serde_json::to_vec_pretty(&selected)?;
        write_private_file(path, &bytes)?;
        let evidence_ref = evidence_ref(EvidenceRefInput {
            source_id: &record.source_id,
            operation: &record.operation,
            cursor: Some(&args.cursor),
            path: &target_path,
            value: &selected,
            observation: observation.as_ref(),
            provenance: entry.provenance.as_ref(),
            cache: Some(&cache),
            omitted: &[],
            redacted_paths: 0,
        });
        let receipt = json!({
            "path": path,
            "json_pointer": target_path,
            "bytes": bytes.len(),
            "sha256": hex_sha256(&bytes),
            "evidence_ref": evidence_ref
        });
        let receipt = RawPayload::new(receipt)
            .redact(&RedactionPolicy::default())
            .payload;
        let mut envelope = envelope_for_payload(
            store,
            EnvelopeInput {
                source_baseline: None,
                value_scan: None,
                source_id: record.source_id.clone(),
                operation: record.operation.clone(),
                source_kind: source_kind_for_source_id(&record.source_id),
                payload: receipt,
                root_path: "".to_string(),
                slice: SliceRequest {
                    path: None,
                    limit: Some(5),
                    // The receipt contains a nested EvidenceRef. Keep the
                    // small receipt intact so its completeness describes the
                    // exported selection rather than a formatter omission.
                    depth: Some(8),
                    fields: Vec::new(),
                    omit: Vec::new(),
                    extra: Extra::new(),
                },
                payload_bytes: bytes.len().try_into().unwrap_or(u64::MAX),
                observation_id: entry.observation_id.clone(),
                provenance: entry.provenance.clone(),
                cache: Some(cache),
                effects: None,
                auto_upgrade_audit: None,
                redacted_paths: 0,
                cache_disabled_reason: None,
                warnings,
                schema_hints: BTreeMap::new(),
                next_action_operation: None,
                additional_next_actions: Vec::new(),
                observation_parser: None,
                lens: None,
            },
            None,
            ctx.max_envelope_bytes(),
        )?;
        if let Some(observation) = envelope.observation.as_mut() {
            observation.completeness.root_path = target_path;
            observation.completeness.path_scoped = !observation.completeness.root_path.is_empty();
        }
        return Ok(envelope);
    }

    let input = EnvelopeInput {
        source_baseline: None,
        value_scan: None,
        source_id: record.source_id.clone(),
        operation: record.operation.clone(),
        source_kind: source_kind_for_source_id(&record.source_id),
        payload: payload.into_redacted(),
        root_path: record.root_path.clone(),
        slice,
        payload_bytes: entry.payload_bytes,
        observation_id: entry.observation_id.clone(),
        provenance: entry.provenance.clone(),
        cache: Some(cache),
        effects: None,
        auto_upgrade_audit: None,
        redacted_paths: 0,
        cache_disabled_reason: None,
        warnings,
        schema_hints: BTreeMap::new(),
        next_action_operation: None,
        additional_next_actions: Vec::new(),
        observation_parser: None,
        lens: None,
    };
    let cursor = Some(args.cursor.clone());
    let budget = ctx.max_envelope_bytes();
    let mut envelope = match page {
        Some(page) => envelope_for_page(store, input, cursor, &selected, page, budget)
            .map_err(|error| ctx.with_response_overhead(error))?,
        None => envelope_for_payload(store, input, cursor, budget)?,
    };
    if !unknown_fields.is_empty()
        && let Some(observation) = envelope.observation.as_mut()
        && observation.completeness.status == "complete"
    {
        // The request named something that is not there, so the answer is not
        // the complete one the caller expects.
        observation.completeness.status = "partial".to_string();
        observation.completeness.preview_complete = false;
        finalize_envelope_bytes(&mut envelope)?;
    }
    Ok(envelope)
}

/// The page an explicit `--limit` or `--offset` asks for. `None` leaves the
/// default preview in place, which also applies to values without parts.
fn requested_page(args: &ExpandArgs, selected: &Value) -> Result<Option<prog_core::Page>> {
    if args.limit.is_none() && args.offset.is_none() {
        return Ok(None);
    }
    let offset = args.offset.unwrap_or(0);
    let Some(total) = prog_core::page_units(selected) else {
        return if offset == 0 {
            Ok(None)
        } else {
            Err(CoreError::BadArgs {
                operation: "expand --offset".to_string(),
                reason: format!(
                    "'{}' is a {}; only arrays, objects, and strings have more to show",
                    args.path,
                    value_kind(selected)
                ),
            })
        };
    };
    if offset > 0 && offset >= total {
        return Err(CoreError::BadArgs {
            operation: "expand --offset".to_string(),
            reason: format!(
                "{offset} is past the end; '{}' has {total} part(s)",
                args.path
            ),
        });
    }
    let policy = PreviewPolicy::default();
    let count = match selected {
        Value::Array(_) => args.limit.unwrap_or(policy.array_items),
        // The limit also applies to the arrays inside an object, so a small
        // one must not hide fields.
        Value::Object(_) => args.limit.unwrap_or(0).max(policy.object_fields),
        _ => args.limit.unwrap_or(policy.string_chars),
    };
    Ok(Some(prog_core::Page { offset, count }))
}
