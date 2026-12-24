//! Source call execution command.

use crate::*;

pub(crate) async fn call_source(
    store: &Store,
    lens_dir: Option<&Path>,
    args: &CallArgs,
    ctx: &mut InvocationContext,
) -> Result<CallSourceResult> {
    until_interrupted(call_source_inner(store, lens_dir, args, ctx)).await
}

/// Run work that contacts a source, and drop it on SIGINT or SIGTERM. Dropping
/// it releases the adapters' owned process groups and readers; an outer host
/// signalling only prog's group cannot reach those separate groups.
pub(crate) async fn until_interrupted<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    // Install handlers before polling the adapter.
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            biased;
            Some(_) = interrupt.recv() => Err(CoreError::CallCancelled { signal: libc::SIGINT }),
            Some(_) = terminate.recv() => Err(CoreError::CallCancelled { signal: libc::SIGTERM }),
            result = work => result,
        }
    }
    #[cfg(not(unix))]
    work.await
}

async fn call_source_inner(
    store: &Store,
    lens_dir: Option<&Path>,
    args: &CallArgs,
    ctx: &mut InvocationContext,
) -> Result<CallSourceResult> {
    let profile = store
        .read_profile(&args.source_id)?
        .ok_or_else(|| CoreError::UnknownSource(args.source_id.clone()))?;
    ctx.apply_profile_disclosure(&profile)?;
    let operation = profile_operation(&profile, &args.operation)?.clone();
    if is_schema_only(&operation) {
        return Err(CoreError::BadArgs {
            operation: operation.id,
            reason: "the operation is schema-only: it describes a value but not how to get one. Import the schema again with `prog discover --import json-schema` and --base-url <URL>, or with --kind cli --command-base <command>".to_string(),
        });
    }
    let source = callable_source_from_profile(&profile)?;
    let operation = harden_operation_for_callable(&operation, &source)?;
    let call_args = parse_json_argument(&args.args, "call --args")?;
    validate_call_args(&operation, &call_args)?;
    if args.page_url.is_some() && !prog_core::pagination_allowed(&operation.effects) {
        return Err(CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: "--page-url follows a pagination link, which is only allowed for read-only, non-sensitive operations".to_string(),
        });
    }
    let page_url = args.page_url.as_deref();
    let request_args = page_identity(&call_args, page_url);
    // check_call runs trust auto-upgrade internally and returns the EFFECTIVE
    // (possibly relaxed) effect set plus the audit note; both flow into the
    // envelope so the recorded observation reflects the policy actually applied
    // and the upgrade is inspectable.
    let (effective_effects, auto_upgrade_audit) =
        check_call(&operation, CallFlags { yes: args.yes }, &profile.trust)?;
    let state_policy_scope = source_state_policy_scope(&profile, &operation, &effective_effects)?;
    let requested_view = parse_view(args.view.as_deref())?;
    let lens = match &args.lens {
        Some(id) => {
            let lens = load_lens(lens_dir, id, "call --lens")?;
            validate_lens_matches_call(&lens, &profile, &operation)?;
            Some(lens)
        }
        None => None,
    };
    let view = match &lens {
        Some(lens) => lens_slice_request(lens, &requested_view)?,
        None => requested_view,
    };
    let root_path = view.path.clone().unwrap_or_default();
    let effective_cache = effective_cache_policy(&profile, &operation);
    let may_cache = !args.no_cache && cache_allowed(&operation, &effective_cache);
    let redaction = resolve_redaction(Some(&profile));
    // Freeze ambient process inputs before lookup, and reuse this exact
    // snapshot for the initial execution and any explicit pagination calls.
    let process_context = source_execution_context(&source, &operation)?;
    // Include the already-validated effective adapter in cache identity. A
    // stale entry must never make changed execution semantics appear reusable.
    let cache_key = source_call_cache_key(
        &profile,
        &operation,
        &source,
        &request_args,
        &redaction,
        &effective_cache,
        process_context.as_ref(),
    )?;

    let cached_entry = if may_cache {
        store
            .get_entry(&cache_key)?
            .filter(|entry| !is_error_entry(entry))
    } else {
        None
    };
    if !args.refresh
        && let Some(entry) = cached_entry.as_ref()
    {
        let cached_pagination = entry.extra.get("pagination").cloned();
        let cache_satisfies_request = args.pages <= 1
            || cached_pagination
                .as_ref()
                .is_some_and(|value| cached_pagination_satisfies(value, args.pages));
        if cache_satisfies_request {
            if let Some(observation_id) = &entry.observation_id
                && let Some(observation) = store.get_observation(observation_id)?
            {
                ctx.set_capture(observation.capture.budget);
            }
            let payload = store
                .get_payload(&entry.payload_hash)?
                .ok_or_else(|| CoreError::CacheMiss(cache_key.clone()))?
                .into_redacted();
            let cache_info = cache_info(
                CacheStatus::Hit,
                entry,
                Some(age_seconds(&entry.created_at)?),
            );
            let cursor = cursor_for_projection(
                store,
                CursorInput {
                    cache_key: &cache_key,
                    source_id: &args.source_id,
                    operation: &args.operation,
                    root_path: &root_path,
                    payload: &payload,
                    slice: &view,
                    cache: &effective_cache,
                    may_cache,
                    lens: lens.as_ref(),
                },
            )?;
            let mut envelope = envelope_for_payload(
                store,
                EnvelopeInput {
                    source_baseline: cached_source_baseline(entry),
                    value_scan: None,
                    source_id: args.source_id.clone(),
                    operation: args.operation.clone(),
                    source_kind: Some(profile_source_kind_name(profile.kind).to_string()),
                    payload,
                    root_path: root_path.clone(),
                    slice: view,
                    payload_bytes: entry.payload_bytes,
                    observation_id: entry.observation_id.clone(),
                    provenance: entry.provenance.clone(),
                    cache: Some(cache_info),
                    effects: Some(effective_effects.clone()),
                    auto_upgrade_audit: auto_upgrade_audit.clone(),
                    redacted_paths: 0,
                    cache_disabled_reason: None,
                    warnings: stored_capture_warnings(entry),
                    schema_hints: operation
                        .output_shape
                        .as_ref()
                        .map(|shape| render_hints(shape, ""))
                        .unwrap_or_default(),
                    next_action_operation: Some(args.operation.clone()),
                    additional_next_actions: Vec::new(),
                    observation_parser: None,
                    lens,
                },
                cursor,
                ctx.max_envelope_bytes(),
            )?;
            attach_stored_pagination(&mut envelope, entry, ctx)?;
            return Ok(CallSourceResult {
                envelope,
                received_error: false,
            });
        }
    }

    // A validator covers one response. Asked for several pages, only reading
    // them again shows that the later ones are current.
    let revalidation = if args.refresh && page_url.is_none() && args.pages <= 1 {
        match cached_entry
            .as_ref()
            .and_then(|entry| entry.observation_id.as_deref())
        {
            Some(observation_id) => store
                .get_observation(observation_id)?
                .and_then(|observation| observation.source_state)
                .filter(|state| source_state_is_revalidatable(state, &state_policy_scope)),
            None => None,
        }
    } else {
        None
    };
    store.release()?;
    let adapter_call = match page_url {
        Some(url) => execute_callable_url(&source, &operation, url, &call_args)
            .await?
            .ok_or_else(|| CoreError::BadArgs {
                operation: operation.id.clone(),
                reason: "--page-url needs an HTTP source".to_string(),
            })?,
        None => {
            execute_callable_conditional(
                &source,
                &operation,
                &call_args,
                revalidation.as_ref(),
                process_context.as_ref(),
            )
            .await?
        }
    };
    if adapter_call.not_modified {
        let prior = cached_entry.as_ref().ok_or_else(|| CoreError::BadArgs {
            operation: "call --refresh".to_string(),
            reason: "received HTTP 304 without a reusable cached observation".to_string(),
        })?;
        let prior_id = prior
            .observation_id
            .as_ref()
            .ok_or_else(|| CoreError::BadArgs {
                operation: "call --refresh".to_string(),
                reason: "received HTTP 304 but cached evidence has no observation identity"
                    .to_string(),
            })?;
        let prior_observation =
            store
                .get_observation(prior_id)?
                .ok_or_else(|| CoreError::BadArgs {
                    operation: "call --refresh".to_string(),
                    reason: "received HTTP 304 but cached observation metadata is unavailable"
                        .to_string(),
                })?;
        ctx.set_capture(prior_observation.capture.budget.clone());
        let payload = store
            .get_payload(&prior.payload_hash)?
            .ok_or_else(|| CoreError::CacheMiss(cache_key.clone()))?
            .into_redacted();
        let source_baseline = adapter_source_baseline(profile.kind, &adapter_call.provenance);
        let provenance_capture = call_provenance(
            &cache_key,
            adapter_call.status.clone(),
            adapter_call.duration_ms,
            adapter_call.provenance,
            &redaction,
        );
        let mut provenance = provenance_capture.provenance;
        // The 304 has no body; the payload is the stored one, cut or not.
        if let Some(Value::Object(adapter)) = provenance.extra.get_mut("adapter")
            && let Some(truncated) = prior
                .provenance
                .as_ref()
                .and_then(|prior| prior.extra.get("adapter"))
                .and_then(|prior| prior.get("truncated"))
        {
            adapter.insert("truncated".to_string(), truncated.clone());
        }
        let redacted_paths = provenance_capture
            .redacted_paths
            .saturating_add(usize::from(prior_observation.redacted));
        let mut availability = prior_observation.availability;
        let mut capture = prior_observation.capture.clone();
        if provenance_capture.redacted_paths > 0 {
            if availability == EvidenceAvailability::Recoverable {
                availability = EvidenceAvailability::Redacted;
            }
            if capture.can_prove_absence {
                capture.stop_reason = CaptureStopReason::Redacted;
            }
            capture.can_prove_absence = false;
        }
        let observation_id = store
            .record_observation(NewObservation {
                payload_hash: prior.payload_hash.clone(),
                availability,
                invocation_fingerprint: cache_key.clone(),
                source_id: args.source_id.clone(),
                operation: args.operation.clone(),
                comparison_family: args.comparison_family.clone(),
                selection: selection_coverage(&args.selection_scopes, args.selection_exhaustive),
                captured_at: Some(provenance.captured_at.clone()),
                duration_ms: provenance.duration_ms,
                status: provenance.status.clone(),
                capture,
                redacted: redacted_paths > 0,
                source_state: prior_observation.source_state.clone(),
                // The adapter returned HTTP 304 Not Modified against a known
                // validator: this is the one case where "unchanged" is
                // actually proven, matching the "confirmed_unchanged" value
                // recorded in the envelope's `source_validity` extra below.
                source_validity: prog_core::SourceValidity::ConfirmedUnchanged,
                lineage: prog_core::ObservationLineage {
                    revalidates_id: Some(prior_id.clone()),
                    ..prog_core::ObservationLineage::default()
                },
                provenance: Some(provenance.clone()),
                cache_key: Some(cache_key.clone()),
                ..NewObservation::default()
            })?
            .observation_id;
        let mut entry = prior.clone();
        entry.observation_id = Some(observation_id.clone());
        entry.provenance = Some(provenance.clone());
        let cache_retained = store.put_entry(&cache_key, &entry)?;
        let cursor = cursor_for_projection(
            store,
            CursorInput {
                cache_key: &cache_key,
                source_id: &args.source_id,
                operation: &args.operation,
                root_path: &root_path,
                payload: &payload,
                slice: &view,
                cache: &effective_cache,
                may_cache: cache_retained,
                lens: lens.as_ref(),
            },
        )?;
        let retention_warning =
            "cache retention policy evicted this payload before it could be reused".to_string();
        let stored_pages = prior
            .extra
            .get("pagination")
            .and_then(|pagination| pagination.get("pages_fetched"))
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let mut envelope = envelope_for_payload(
            store,
            EnvelopeInput {
                source_baseline,
                value_scan: None,
                source_id: args.source_id.clone(),
                operation: args.operation.clone(),
                source_kind: Some(profile_source_kind_name(profile.kind).to_string()),
                payload,
                root_path,
                slice: view,
                payload_bytes: entry.payload_bytes,
                observation_id: Some(observation_id),
                provenance: Some(provenance),
                cache: Some(if cache_retained {
                    cache_info(
                        CacheStatus::Hit,
                        &entry,
                        Some(age_seconds(&entry.created_at)?),
                    )
                } else {
                    CacheInfo {
                        status: CacheStatus::Skipped,
                        ttl_seconds: None,
                        expires_at: None,
                        age_seconds: None,
                        refresh_after_seconds: None,
                    }
                }),
                effects: Some(effective_effects),
                auto_upgrade_audit,
                redacted_paths,
                cache_disabled_reason: (!cache_retained).then_some(retention_warning.clone()),
                warnings: {
                    let mut warnings = vec![
                        "HTTP validator confirmed the source is unchanged (304 Not Modified)"
                            .to_string(),
                    ];
                    warnings.extend(stored_capture_warnings(prior));
                    if stored_pages > 1 {
                        warnings.push(format!(
                            "only the first page was checked; the other {} stored page(s) were not, use --refresh --pages {stored_pages} to read them again",
                            stored_pages - 1
                        ));
                    }
                    if !cache_retained {
                        warnings.push(retention_warning);
                    }
                    warnings
                },
                schema_hints: operation
                    .output_shape
                    .as_ref()
                    .map(|shape| render_hints(shape, ""))
                    .unwrap_or_default(),
                next_action_operation: Some(args.operation.clone()),
                additional_next_actions: Vec::new(),
                observation_parser: None,
                lens,
            },
            cursor,
            ctx.max_envelope_bytes(),
        )?;
        envelope
            .extra
            .insert("source_validity".to_string(), json!("confirmed_unchanged"));
        attach_stored_pagination(&mut envelope, prior, ctx)?;
        compact_envelope_to_budget(&mut envelope, ctx.max_envelope_bytes())?;
        return Ok(CallSourceResult {
            envelope,
            received_error: false,
        });
    }
    let mut source_baseline = adapter_source_baseline(profile.kind, &adapter_call.provenance);
    let received_error = adapter_call.received_error;
    let first_pagination = adapter_call.pagination.clone();
    let first_truncated = adapter_call_truncated(&adapter_call);
    let provenance_capture = call_provenance(
        &cache_key,
        adapter_call.status,
        adapter_call.duration_ms,
        adapter_call.provenance,
        &redaction,
    );
    let provenance_redacted_paths = provenance_capture.redacted_paths;
    let mut provenance = provenance_capture.provenance;
    let mut source_state_capture = source_state_from_response(
        profile.kind,
        &operation,
        &args.source_id,
        &args.operation,
        &request_args,
        &adapter_call.data,
        &provenance,
    )?;
    stamp_source_state_policy(&mut source_state_capture, &state_policy_scope);
    let redacted = RawPayload::new(adapter_call.data).redact(&redaction);
    let redacted_path_count = redacted
        .redacted_paths
        .len()
        // Adapters may redact text before line projection. Idempotent core
        // redaction must not make those existing markers regain proof rights.
        .max(redaction_marker_count(redacted.payload.as_value()))
        .saturating_add(provenance_redacted_paths);
    let had_redactions = redacted_path_count > 0;
    let value_scan = redacted.value_scan;
    let payload = redacted.payload;
    let payload_bytes = json_len_u64(payload.as_value())?;
    let first_is_text = is_plain_text(payload.as_value());
    let first_records = prog_core::page_record_count(payload.as_value());
    let observed = infer(payload.as_value());

    provenance
        .extra
        .insert("received_error".to_string(), Value::Bool(received_error));
    let mut warnings = adapter_call.warnings;
    // Caveats about the capture itself stay with the stored payload, so a later
    // cache hit repeats them.
    let mut capture_warnings = warnings.clone();
    warnings.extend(source_state_capture.warnings);
    warnings.extend(call_effect_warnings(&operation));
    if args.no_cache {
        warnings.push("profile learning skipped because --no-cache was requested".to_string());
    } else if operation.effects.sensitive {
        warnings.push(
            "profile learning skipped because the operation may handle sensitive data".to_string(),
        );
    } else if received_error {
        warnings.push("profile learning skipped because the source returned an error".to_string());
    } else {
        update_profile_from_call(
            store,
            &profile,
            &operation.id,
            &call_args,
            payload.as_value(),
            &observed,
        )?;
    }
    if had_redactions {
        warnings.push(format!(
            "redacted {} sensitive path(s) before persistence",
            redacted_path_count
        ));
    }
    if let Some(pagination) = adapter_call.pagination {
        warnings.push(format!(
            "pagination hints available: {}",
            prog_core::redact_sensitive_text(&compact_json(&pagination)?).0
        ));
    }

    // A failed result is evidence, not an answer. It is stored under an
    // identity no lookup uses, so its cursor works but the next call runs the
    // source again, and a prior good entry survives.
    let persistence_cache_key = if received_error {
        if may_cache {
            warnings.push(if args.refresh && cached_entry.is_some() {
                "refresh failed; retained the prior cache entry and stored this error as a separate observation"
                    .to_string()
            } else {
                "failed result stored as evidence only; the next call runs the source again"
                    .to_string()
            });
        }
        error_cache_key(
            &profile,
            &operation,
            &source,
            &request_args,
            &provenance,
            &redaction,
            &effective_cache,
            process_context.as_ref(),
        )?
    } else {
        cache_key.clone()
    };
    let payload_hash = if may_cache {
        store.put_payload(&payload)?
    } else {
        Store::payload_hash(&payload)?
    };
    if may_cache {
        provenance.cache_key = Some(persistence_cache_key.clone());
    } else {
        provenance.cache_key = None;
    }
    let (availability, mut capture) = adapter_capture(
        Some(&provenance),
        payload.as_value(),
        payload_bytes,
        may_cache,
        had_redactions,
    );
    capture.budget = capture_budget_for_call(&profile, &operation);
    ctx.set_capture(capture.budget.clone());
    // This branch is reached whenever the adapter did NOT return a 304 (the
    // confirmed-unchanged case is handled and persisted separately above).
    // Only a `--refresh` attempt establishes any genuine validity signal
    // here; a plain (non-refresh) call proves nothing about whether the
    // source could have drifted, so it stays Unknown.
    let source_validity = if args.refresh {
        if received_error {
            prog_core::SourceValidity::RefreshFailed
        } else if revalidation.is_some() {
            prog_core::SourceValidity::SourceChanged
        } else {
            prog_core::SourceValidity::ValidatorUnavailable
        }
    } else {
        source_state_capture.validity
    };
    let observation_id = record_capture(
        store,
        payload_hash.clone(),
        availability,
        capture,
        cache_key.clone(),
        args.source_id.clone(),
        args.operation.clone(),
        args.comparison_family.clone(),
        selection_coverage(&args.selection_scopes, args.selection_exhaustive),
        Some(provenance.clone()),
        may_cache.then(|| persistence_cache_key.clone()),
        had_redactions,
        Some(source_kind_provider(profile.kind)),
        None,
        lens.as_ref(),
        source_state_capture.token,
        source_validity,
    )?;

    let mut cache_disabled_reason = None;
    let cache_retained = if may_cache {
        let ttl = ttl_seconds(&effective_cache);
        let mut entry = new_cache_entry(
            persistence_cache_key.clone(),
            payload_hash,
            args.source_id.clone(),
            args.operation.clone(),
            payload_bytes,
            ttl,
        );
        entry.observation_id = Some(observation_id.clone());
        entry.provenance = Some(provenance.clone());
        entry.extra.insert(
            "source_byte_baseline".to_string(),
            serde_json::to_value(source_baseline)?,
        );
        if let Some(after) = effective_cache.refresh_after_seconds {
            entry
                .extra
                .insert("refresh_after_seconds".to_string(), json!(after));
        }
        store_capture_warnings(&mut entry, &capture_warnings);
        let retained = store.put_entry(&persistence_cache_key, &entry)?;
        if !retained {
            let reason =
                "cache retention policy evicted this payload before it could be reused".to_string();
            warnings.push(reason.clone());
            cache_disabled_reason = Some(reason);
        }
        retained
    } else {
        false
    };
    let cache_status = if cache_retained {
        let entry = store
            .get_entry(&persistence_cache_key)?
            .ok_or_else(|| CoreError::CacheMiss(persistence_cache_key.clone()))?;
        Some(cache_info(CacheStatus::Stored, &entry, Some(0)))
    } else if !may_cache {
        let reason = cache_skip_warning(args.no_cache, &operation);
        warnings.push(reason.clone());
        cache_disabled_reason = Some(reason);
        Some(CacheInfo {
            status: CacheStatus::Skipped,
            ttl_seconds: None,
            expires_at: None,
            age_seconds: None,
            refresh_after_seconds: None,
        })
    } else {
        Some(CacheInfo {
            status: CacheStatus::Skipped,
            ttl_seconds: None,
            expires_at: None,
            age_seconds: None,
            refresh_after_seconds: None,
        })
    };

    let cursor = cursor_for_projection(
        store,
        CursorInput {
            cache_key: &persistence_cache_key,
            source_id: &args.source_id,
            operation: &args.operation,
            root_path: &root_path,
            payload: &payload,
            slice: &view,
            cache: &effective_cache,
            may_cache: cache_retained,
            lens: lens.as_ref(),
        },
    )?;
    let mut envelope = envelope_for_payload(
        store,
        EnvelopeInput {
            source_baseline,
            value_scan: Some(value_scan),
            source_id: args.source_id.clone(),
            operation: args.operation.clone(),
            source_kind: Some(profile_source_kind_name(profile.kind).to_string()),
            payload,
            root_path: root_path.clone(),
            slice: view,
            payload_bytes,
            observation_id: Some(observation_id),
            provenance: Some(provenance),
            cache: cache_status,
            effects: Some(effective_effects),
            auto_upgrade_audit,
            redacted_paths: redacted_path_count,
            cache_disabled_reason,
            warnings,
            schema_hints: render_hints(&observed, ""),
            next_action_operation: Some(args.operation.clone()),
            additional_next_actions: Vec::new(),
            observation_parser: None,
            lens: lens.clone(),
        },
        cursor,
        ctx.max_envelope_bytes(),
    )?;
    if args.refresh {
        envelope.extra.insert(
            "source_validity".to_string(),
            serde_json::to_value(source_validity)?,
        );
    }

    // Auto-pagination: when --pages > 1 on a read-only operation, prefetch up
    // to N pages into the cache under hard page/byte/time caps (I10). The
    // envelope stays the bounded view of page 1; additional pages are each
    // redacted -> inferred -> stored -> projected (I2/I8), their shapes merged
    // monotonically (I5), and each is reachable via its own pc1_ page cursor
    // (I9) or the surfaced continuation NextAction.
    if args.pages > 1 && !received_error {
        if prog_core::pagination_allowed(&operation.effects) {
            let caps = prog_core::PageCaps {
                max_pages: args.pages.min(50),
                ..prog_core::PageCaps::default()
            };
            let mut current_args = call_args.clone();
            let mut current_url = page_url.map(str::to_string);
            // Live hints win. A stored hint only describes how the operation
            // pages; its token or link belongs to an earlier response.
            let mut hints = first_pagination.or_else(|| {
                operation
                    .pagination
                    .as_ref()
                    .and_then(|stored| stored.get("page_strategy"))
                    .map(|strategy| json!({"page_strategy": strategy}))
            });
            let mut truncated = first_truncated;
            let declared_args = declared_argument_names(&operation);
            // The end of a chain is proven by an end marker, or by a page that
            // names no next page after one that did.
            let mut next_was_named = false;
            let mut records = first_records;
            let mut page_is_text = first_is_text;
            let mut records_may_be_skipped = false;
            let mut pages_fetched = 1usize;
            let mut total_bytes = payload_bytes;
            let started = std::time::Instant::now();
            let mut prefetch_warnings: Vec<String> = Vec::new();
            let mut failed_page = None;
            // Per-page shape accumulation (I5) seeded with page 1.
            let mut merged_shape = observed.clone();
            // Page summaries (page 1 first). `envelope.omitted` stays page-1
            // scoped so an expand against the page-1 cursor can never reach a
            // page-2 path (I3 containment / I9 fail-closed).
            let mut page_summaries = vec![json!({
                "page": 1,
                "cache_key": cache_key.clone(),
                "cursor": envelope.cursor.clone(),
                "bytes": payload_bytes,
                "omitted_count": envelope.omitted.len(),
                "omitted_paths": envelope.omitted.iter().take(8)
                    .map(|region| region.path.clone()).collect::<Vec<_>>(),
            })];
            let page_context = PageContext {
                store,
                profile: &profile,
                operation: &operation,
                source: &source,
                args,
                redaction: &redaction,
                effective_cache: &effective_cache,
                process_context: process_context.as_ref(),
                root_path: &root_path,
                lens: lens.as_ref(),
                may_cache,
                state_policy_scope: &state_policy_scope,
                source_validity,
            };
            // Every exit names why it stopped. `NoMore` is reachable only when
            // the chain's own signals show that it ended.
            let (stop, resume_target) = loop {
                let target = hints.as_ref().and_then(|value| {
                    prog_core::next_target_for_operation(
                        value,
                        &current_args,
                        &declared_args,
                        match current_url {
                            None => prog_core::PagePosition::Arguments(records),
                            Some(_) => prog_core::PagePosition::Link,
                        },
                    )
                });
                let Some(target) = target else {
                    let ended = hints
                        .as_ref()
                        .is_some_and(|hints| hints.get("has_more") == Some(&Value::Bool(false)));
                    let doubt = if truncated
                        || hints.as_ref().is_some_and(prog_core::chain_may_continue)
                    {
                        Some(format!(
                            "more pages may exist after page {pages_fetched}, but the next request could not be derived from the response"
                        ))
                    } else if !ended && !next_was_named {
                        Some(format!(
                            "page {pages_fetched} carries no paging signal that prog knows, so more pages may exist"
                        ))
                    } else if !ended && page_is_text && !first_is_text {
                        Some(format!(
                            "page {pages_fetched} is text, unlike the first page, so it does not show that the chain ended"
                        ))
                    } else if records_may_be_skipped {
                        Some(
                            "the source did not say how many records a page holds, so records between two offsets may have been skipped"
                                .to_string(),
                        )
                    } else {
                        None
                    };
                    let Some(doubt) = doubt else {
                        break (prog_core::StopReason::NoMore, None);
                    };
                    prefetch_warnings.push(doubt);
                    break (prog_core::StopReason::Unresolved, None);
                };
                let (next_args, next_url) = match &target {
                    prog_core::PageTarget::Args(page_args) => (page_args.clone(), None),
                    prog_core::PageTarget::Url(url) => (current_args.clone(), Some(url.clone())),
                };
                if next_args == current_args && next_url == current_url {
                    prefetch_warnings.push(format!(
                        "page {pages_fetched} names itself as the next page; more pages may exist"
                    ));
                    break (prog_core::StopReason::Unresolved, None);
                }
                if pages_fetched >= caps.max_pages {
                    break (prog_core::StopReason::PageCap, Some(target));
                }
                let elapsed = started.elapsed();
                let Some(remaining) = std::time::Duration::from_millis(caps.max_wall_ms)
                    .checked_sub(elapsed)
                    .filter(|remaining| !remaining.is_zero())
                else {
                    break (prog_core::StopReason::TimeCap, Some(target));
                };
                // Resolve the target into a fetched page. URL continuation
                // (Link rel="next") follows the same-host guard inside
                // HttpSource::execute_url.
                store.release()?;
                let page_number = pages_fetched + 1;
                let fetch = async {
                    match &next_url {
                        Some(url) => {
                            execute_callable_url(&source, &operation, url, &next_args).await
                        }
                        None => execute_callable(
                            &source,
                            &operation,
                            &next_args,
                            process_context.as_ref(),
                        )
                        .await
                        .map(Some),
                    }
                };
                let page_call = match tokio::time::timeout(remaining, fetch).await {
                    Err(_) => break (prog_core::StopReason::TimeCap, Some(target)),
                    Ok(Ok(Some(call))) => call,
                    Ok(Ok(None)) => {
                        prefetch_warnings.push(
                            "pagination prefetch stopped: the next page is a URL continuation \
                             (Link rel=\"next\") but this source kind has no URL model"
                                .to_string(),
                        );
                        break (prog_core::StopReason::Unresolved, None);
                    }
                    Ok(Err(error)) => {
                        source_baseline = None;
                        prefetch_warnings.push(format!(
                            "pagination prefetch stopped at page {page_number}: {error}"
                        ));
                        // A request refused by our own checks, such as a link to
                        // another origin, would be refused again.
                        let refused = matches!(error, CoreError::BadArgs { .. });
                        break (
                            prog_core::StopReason::FetchFailed,
                            (!refused).then_some(target),
                        );
                    }
                };
                source_baseline = add_source_baselines(
                    source_baseline,
                    adapter_source_baseline(profile.kind, &page_call.provenance),
                );
                let page_hints = page_call.pagination.clone();
                let page_truncated = adapter_call_truncated(&page_call);
                let next_is_text = is_plain_text(&page_call.data);
                let next_records = prog_core::page_record_count(&page_call.data);
                let page_failed = page_call.received_error;
                let request_args = page_identity(&next_args, next_url.as_deref());
                let Some(page) = page_context.capture(
                    ctx,
                    page_number,
                    &request_args,
                    page_call,
                    caps.max_total_bytes.saturating_sub(total_bytes),
                )?
                else {
                    break (prog_core::StopReason::ByteCap, Some(target));
                };
                prefetch_warnings.extend(page.warnings);
                if page_failed {
                    prefetch_warnings.push(format!(
                        "pagination stopped at page {page_number}: the source returned an error for it"
                    ));
                    failed_page = Some(page.summary);
                    break (prog_core::StopReason::PageError, Some(target));
                }
                total_bytes += page.bytes;
                merged_shape = prog_core::merge_page_shapes(Some(&merged_shape), &page.shape);
                page_summaries.push(page.summary);
                pages_fetched = page_number;
                if let Some(hints) = &hints {
                    next_was_named |= prog_core::names_next_page(hints);
                    // The offset changed, so it was computed from `limit`.
                    records_may_be_skipped |= next_url.is_none()
                        && next_args.get("offset") != current_args.get("offset")
                        && !prog_core::offset_step_is_known(hints, records);
                }
                current_args = next_args;
                current_url = next_url;
                hints = page_hints;
                truncated = page_truncated;
                page_is_text = next_is_text;
                records = next_records;
            };

            // Continuation: every unfinished chain with a known next request
            // offers it as an exact command.
            let resume = resume_target.map(|target| {
                resume_action(
                    args,
                    &current_args,
                    target,
                    format!(
                        "pagination stopped with {}; {pages_fetched} page(s) fetched; resume with the next page",
                        stop.as_str()
                    ),
                )
            });
            envelope.next_actions.extend(resume.clone());
            capture_warnings.extend(prefetch_warnings.iter().cloned());

            envelope.warnings.extend(prefetch_warnings);
            envelope.extra.insert(
                "pagination".to_string(),
                json!({
                    "pages_fetched": pages_fetched,
                    "total_bytes": total_bytes,
                    "stop_reason": stop.as_str(),
                    "max_pages": caps.max_pages,
                    "merged_shape": serde_json::to_value(&merged_shape)?,
                    "pages": page_summaries,
                }),
            );
            if let Some(failed_page) = failed_page {
                envelope.extra["pagination"]["failed_page"] = failed_page;
            }
            // The pagination extra (uncapped `merged_shape` + per-page `pages[]`)
            // is appended AFTER `envelope_for_payload`'s budget loop, so re-enforce
            // `max_envelope_bytes` here: compact the pagination metadata if the
            // final envelope would otherwise exceed the budget (invariant I11).
            envelope.disclosure_verdict.baseline = source_baseline;
            compact_pagination_extra_to_budget(&mut envelope, ctx.max_envelope_bytes())?;
            if may_cache
                && let Some(pagination) = envelope.extra.get("pagination").cloned()
                && let Some(mut entry) = store.get_entry(&cache_key)?
            {
                entry.extra.insert(
                    "source_byte_baseline".to_string(),
                    serde_json::to_value(source_baseline)?,
                );
                entry.extra.insert("pagination".to_string(), pagination);
                let stored_actions = resume
                    .map(|action| storable_resume_action(&operation, &call_args, action))
                    .into_iter()
                    .collect::<Vec<_>>();
                entry.extra.insert(
                    "pagination_next_actions".to_string(),
                    serde_json::to_value(stored_actions)?,
                );
                store_capture_warnings(&mut entry, &capture_warnings);
                store.put_entry(&cache_key, &entry)?;
            }
        } else {
            envelope.warnings.push(
                "--pages requested but the operation is not auto-pagination-safe \
                 (it is not read-only); fetched a single page"
                    .to_string(),
            );
        }
    }

    if received_error {
        envelope
            .extra
            .insert("received_error".to_string(), Value::Bool(true));
    }
    Ok(CallSourceResult {
        envelope,
        received_error,
    })
}

/// Everything about one call that is the same for each prefetched page.
struct PageContext<'a> {
    store: &'a Store,
    profile: &'a SourceProfile,
    operation: &'a OperationProfile,
    source: &'a CallableSource,
    args: &'a CallArgs,
    redaction: &'a RedactionPolicy,
    effective_cache: &'a CachePolicy,
    process_context: Option<&'a prog_adapters::execution_context::ExecutionContext>,
    root_path: &'a str,
    lens: Option<&'a LensManifest>,
    may_cache: bool,
    state_policy_scope: &'a str,
    source_validity: prog_core::SourceValidity,
}

struct PageCapture {
    summary: Value,
    shape: prog_core::Shape,
    bytes: u64,
    warnings: Vec<String>,
}

impl PageContext<'_> {
    /// Redact, infer, store, and project one prefetched page (I2/I8). Returns
    /// `None`, storing nothing, when the page does not fit `max_bytes`. An
    /// error page is kept as evidence only: it teaches the profile nothing and
    /// cannot answer a later call.
    fn capture(
        &self,
        ctx: &mut InvocationContext,
        page_number: usize,
        request_args: &Value,
        page_call: AdapterCall,
        max_bytes: u64,
    ) -> Result<Option<PageCapture>> {
        let (store, args, operation) = (self.store, self.args, self.operation);
        let received_error = page_call.received_error;
        let baseline = adapter_source_baseline(self.profile.kind, &page_call.provenance);
        let request_key = source_call_cache_key(
            self.profile,
            operation,
            self.source,
            request_args,
            self.redaction,
            self.effective_cache,
            self.process_context,
        )?;
        let provenance_capture = call_provenance(
            &request_key,
            page_call.status.clone(),
            page_call.duration_ms,
            page_call.provenance,
            self.redaction,
        );
        let mut provenance = provenance_capture.provenance;
        provenance
            .extra
            .insert("received_error".to_string(), Value::Bool(received_error));
        let mut source_state = source_state_from_response(
            self.profile.kind,
            operation,
            &args.source_id,
            &args.operation,
            request_args,
            &page_call.data,
            &provenance,
        )?;
        stamp_source_state_policy(&mut source_state, self.state_policy_scope);
        let redacted = RawPayload::new(page_call.data).redact(self.redaction);
        let redacted_paths = redacted
            .redacted_paths
            .len()
            .max(redaction_marker_count(redacted.payload.as_value()))
            .saturating_add(provenance_capture.redacted_paths);
        let payload = redacted.payload;
        let bytes = json_len_u64(payload.as_value())?;
        if bytes > max_bytes {
            return Ok(None);
        }
        let mut warnings = source_state.warnings;
        warnings.extend(page_call.warnings.iter().cloned());

        let shape = infer(payload.as_value());
        // Project with a coarsened policy to obtain THIS page's omitted
        // regions; previews for N>=2 never enter envelope.data_preview (page 1
        // stays the bounded view), only counts + top-K paths.
        let projection = project(
            payload.as_value(),
            &shrink_policy(&PreviewPolicy::default()),
            "",
        );
        let omitted_paths: Vec<String> = projection
            .omitted
            .iter()
            .take(8)
            .map(|region| region.path.clone())
            .collect();

        let entry_key = if received_error {
            error_cache_key(
                self.profile,
                operation,
                self.source,
                request_args,
                &provenance,
                self.redaction,
                self.effective_cache,
                self.process_context,
            )?
        } else {
            request_key.clone()
        };
        let payload_hash = if self.may_cache {
            store.put_payload(&payload)?
        } else {
            Store::payload_hash(&payload)?
        };
        let (availability, mut capture) = adapter_capture(
            Some(&provenance),
            payload.as_value(),
            bytes,
            self.may_cache,
            redacted_paths > 0,
        );
        capture.budget = capture_budget_for_call(self.profile, operation);
        ctx.set_capture(capture.budget.clone());
        let observation_id = record_capture(
            store,
            payload_hash.clone(),
            availability,
            capture,
            request_key,
            args.source_id.clone(),
            args.operation.clone(),
            args.comparison_family.clone(),
            selection_coverage(&args.selection_scopes, args.selection_exhaustive),
            Some(provenance.clone()),
            self.may_cache.then(|| entry_key.clone()),
            redacted_paths > 0,
            Some(source_kind_provider(self.profile.kind)),
            None,
            self.lens,
            source_state.token,
            // Prefetched pages belong to the same top-level call as page 1;
            // the source-validity determination made for page 1 (refresh
            // outcome, or Unknown for a plain call) applies uniformly across
            // the whole operation.
            if self.source_validity == prog_core::SourceValidity::Unknown {
                source_state.validity
            } else {
                self.source_validity
            },
        )?;

        let mut cursor = None;
        if self.may_cache {
            let ttl = ttl_seconds(self.effective_cache);
            let mut entry = new_cache_entry(
                entry_key.clone(),
                payload_hash,
                args.source_id.clone(),
                args.operation.clone(),
                bytes,
                ttl,
            );
            entry.observation_id = Some(observation_id);
            entry.provenance = Some(provenance.clone());
            entry.extra.insert(
                "source_byte_baseline".to_string(),
                serde_json::to_value(baseline)?,
            );
            store_capture_warnings(&mut entry, &page_call.warnings);
            if store.put_entry(&entry_key, &entry)? {
                // Mint a pc1_ cursor carrying page metadata (I9 fail-closed
                // reuse; extra is observability only).
                let mut extra = Map::new();
                extra.insert("kind".to_string(), json!("page"));
                extra.insert("page".to_string(), json!(page_number));
                extra.insert(
                    "args".to_string(),
                    redacted_profile_args(operation, request_args),
                );
                cursor = Some(store.create_cursor_with_extra(
                    &entry_key,
                    &args.source_id,
                    &args.operation,
                    self.root_path,
                    ttl,
                    extra,
                )?);
            } else {
                warnings.push(format!(
                    "page {page_number} was not retained because the cache retention policy evicted it"
                ));
            }
        }

        // Profile learning: each page's shape joins the operation's
        // output_shape (monotonic via the store, same as across calls).
        if !args.no_cache && !operation.effects.sensitive && !received_error {
            update_profile_from_call(
                store,
                self.profile,
                &args.operation,
                request_args,
                payload.as_value(),
                &shape,
            )?;
        }

        let mut summary = json!({
            "page": page_number,
            "cache_key": entry_key,
            "cursor": cursor,
            "bytes": bytes,
            "omitted_count": projection.omitted.len(),
            "omitted_paths": omitted_paths,
        });
        if received_error {
            summary["status"] = json!(provenance.status);
        }
        Ok(Some(PageCapture {
            summary,
            shape,
            bytes,
            warnings,
        }))
    }
}

/// Arguments that identify one page request in cache keys and source state.
/// Holds the followed link in the identity of a page.
pub(crate) const PAGE_URL_KEY: &str = "__url__";

fn page_identity(call_args: &Value, page_url: Option<&str>) -> Value {
    match page_url {
        Some(url) => json!({PAGE_URL_KEY: url, "args": call_args}),
        None => call_args.clone(),
    }
}

/// Identity for a failed result: unique per attempt, so no lookup finds it.
#[allow(clippy::too_many_arguments)]
fn error_cache_key(
    profile: &SourceProfile,
    operation: &OperationProfile,
    source: &CallableSource,
    request_args: &Value,
    provenance: &CallProvenance,
    redaction: &RedactionPolicy,
    cache: &CachePolicy,
    process_context: Option<&prog_adapters::execution_context::ExecutionContext>,
) -> Result<String> {
    source_call_cache_key(
        profile,
        operation,
        source,
        &json!({
            "call_args": request_args,
            "failed_attempt": provenance.source_call_id
        }),
        redaction,
        cache,
        process_context,
    )
}

fn is_error_entry(entry: &prog_core::CacheEntryMeta) -> bool {
    entry.provenance.as_ref().is_some_and(|provenance| {
        provenance.extra.get("received_error") == Some(&Value::Bool(true))
    })
}

fn store_capture_warnings(entry: &mut prog_core::CacheEntryMeta, warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    let warnings = warnings
        .iter()
        .map(|warning| prog_core::redact_sensitive_text(warning).0)
        .collect::<Vec<_>>();
    entry
        .extra
        .insert("capture_warnings".to_string(), json!(warnings));
}

fn stored_capture_warnings(entry: &prog_core::CacheEntryMeta) -> Vec<String> {
    entry
        .extra
        .get("capture_warnings")
        .and_then(|warnings| serde_json::from_value(warnings.clone()).ok())
        .unwrap_or_default()
}

/// Show what an earlier `--pages` stored with this entry.
fn attach_stored_pagination(
    envelope: &mut DisclosureEnvelope,
    entry: &prog_core::CacheEntryMeta,
    ctx: &InvocationContext,
) -> Result<()> {
    let Some(pagination) = entry.extra.get("pagination").cloned() else {
        return Ok(());
    };
    envelope.extra.insert("pagination".to_string(), pagination);
    if let Some(actions) = entry.extra.get("pagination_next_actions") {
        let actions: Vec<NextAction> = serde_json::from_value(actions.clone())?;
        envelope.next_actions.extend(actions);
    }
    compact_pagination_extra_to_budget(envelope, ctx.max_envelope_bytes())
}

fn adapter_call_truncated(call: &AdapterCall) -> bool {
    ["truncated", "stdout_truncated"]
        .iter()
        .any(|field| call.provenance.get(*field) == Some(&Value::Bool(true)))
}

/// True for the form adapters give to a body that is not JSON.
fn is_plain_text(data: &Value) -> bool {
    data.get("format").and_then(Value::as_str) == Some("text")
        && data.get("lines").is_some_and(Value::is_array)
}

fn declared_argument_names(operation: &OperationProfile) -> Vec<String> {
    operation
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default()
}

fn resume_action(
    args: &CallArgs,
    current_args: &Value,
    target: prog_core::PageTarget,
    reason: String,
) -> NextAction {
    let (resume_args, page_url) = match target {
        prog_core::PageTarget::Args(resume_args) => (resume_args, None),
        prog_core::PageTarget::Url(url) => (current_args.clone(), Some(url)),
    };
    let mut argv = [
        "prog",
        "call",
        &args.source_id,
        &args.operation,
        "--args",
        &resume_args.to_string(),
    ]
    .map(str::to_string)
    .to_vec();
    let mut extra = Map::new();
    extra.insert("args".to_string(), resume_args);
    extra.insert("source_id".to_string(), json!(args.source_id));
    if let Some(url) = page_url {
        argv.extend(["--page-url".to_string(), url.clone()]);
        extra.insert("page_url".to_string(), Value::String(url));
    }
    NextAction {
        kind: "call".to_string(),
        operation: Some(args.operation.clone()),
        reason: Some(reason),
        argv: Some(argv),
        exactness: Some(prog_core::ActionExactness::Exact),
        extra,
        ..NextAction::default()
    }
}

/// The form of a resume action that may be written to disk (I2). A
/// continuation token must be kept to be useful, but an argument the caller
/// supplied under a secret-bearing name, or a secret inside a link, is not
/// stored; the action then says how to get the exact command again.
fn storable_resume_action(
    operation: &OperationProfile,
    call_args: &Value,
    mut action: NextAction,
) -> NextAction {
    let carries_secret = redacted_profile_args(operation, call_args) != *call_args
        || action
            .extra
            .get("page_url")
            .and_then(Value::as_str)
            .is_some_and(|url| prog_core::redact_sensitive_text(url).1 > 0);
    if carries_secret {
        action.argv = None;
        action.exactness = None;
        action.extra.remove("args");
        action.extra.remove("page_url");
        action.reason = Some(format!(
            "{}; its arguments hold a secret and were not stored, so repeat the original call with --refresh to get them",
            action.reason.unwrap_or_default()
        ));
    }
    action
}

fn source_state_policy_scope(
    profile: &SourceProfile,
    operation: &OperationProfile,
    effective_effects: &EffectSet,
) -> Result<String> {
    prog_core::invocation_scope(&json!({
        "source_id": profile.id,
        "source_kind": profile.kind,
        "operation": operation.id,
        // Credential values are present only in this transient hash input.
        // Neither the value nor a separately reusable digest is persisted.
        "auth": resolved_auth_scope(profile),
        "effects": effective_effects
    }))
}

fn stamp_source_state_policy(capture: &mut prog_core::SourceStateCapture, policy_scope: &str) {
    if let Some(token) = &mut capture.token {
        token.extra.insert(
            "policy_scope".to_string(),
            Value::String(policy_scope.to_string()),
        );
    }
}

fn source_state_is_revalidatable(state: &SourceStateToken, policy_scope: &str) -> bool {
    if !matches!(
        state.kind,
        prog_core::SourceStateKind::HttpEtag | prog_core::SourceStateKind::HttpLastModified
    ) || state.extra.get("policy_scope").and_then(Value::as_str) != Some(policy_scope)
        || !matches!(
            state.validity,
            prog_core::SourceValidity::Unknown | prog_core::SourceValidity::ConfirmedUnchanged
        )
    {
        return false;
    }
    state.expires_at.as_deref().is_none_or(|expires_at| {
        chrono::DateTime::parse_from_rfc3339(expires_at)
            .map(|expiry| expiry > chrono::Utc::now())
            .unwrap_or(false)
    })
}

// Adapter provenance is captured before normalization or redaction. MCP's byte
// count describes SDK-normalized content, so it cannot stand in for source cost.
fn adapter_source_baseline(
    kind: prog_core::SourceKind,
    provenance: &Value,
) -> Option<prog_core::SourceByteBaseline> {
    let (bytes, basis) = match kind {
        prog_core::SourceKind::Cli => (
            provenance
                .get("stdout_bytes")?
                .as_u64()?
                .checked_add(provenance.get("stderr_bytes")?.as_u64()?)?,
            prog_core::SourceByteBasis::CommandStreams,
        ),
        prog_core::SourceKind::Http if !provenance.get("truncated")?.as_bool()? => (
            provenance.get("response_bytes")?.as_u64()?,
            prog_core::SourceByteBasis::HttpBody,
        ),
        _ => return None,
    };
    Some(prog_core::SourceByteBaseline { bytes, basis })
}

fn cached_source_baseline(
    entry: &prog_core::CacheEntryMeta,
) -> Option<prog_core::SourceByteBaseline> {
    // Legacy entries without the original acquisition count remain unavailable.
    serde_json::from_value(entry.extra.get("source_byte_baseline")?.clone()).ok()
}

fn add_source_baselines(
    first: Option<prog_core::SourceByteBaseline>,
    second: Option<prog_core::SourceByteBaseline>,
) -> Option<prog_core::SourceByteBaseline> {
    let (first, second) = (first?, second?);
    if first.basis != second.basis {
        return None;
    }
    Some(prog_core::SourceByteBaseline {
        bytes: first.bytes.checked_add(second.bytes)?,
        basis: first.basis,
    })
}

#[cfg(test)]
mod source_baseline_tests {
    use super::*;
    use prog_core::{SourceByteBasis, SourceKind};

    #[test]
    fn legacy_and_invalid_cache_baselines_remain_unavailable() {
        let mut entry = new_cache_entry(
            "key".to_string(),
            "hash".to_string(),
            "source".to_string(),
            "operation".to_string(),
            1_000_000,
            3600,
        );
        assert!(cached_source_baseline(&entry).is_none());
        for invalid in [
            json!(null),
            json!({"bytes": 1}),
            json!({"bytes": 1, "basis": "normalized"}),
        ] {
            entry
                .extra
                .insert("source_byte_baseline".to_string(), invalid);
            assert!(cached_source_baseline(&entry).is_none());
        }
        entry.extra.insert(
            "source_byte_baseline".to_string(),
            json!({"bytes": 17, "basis": "http_body"}),
        );
        assert_eq!(cached_source_baseline(&entry).unwrap().bytes, 17);
    }

    #[test]
    fn adapter_baselines_count_original_bytes_or_decline_the_comparison() {
        let streams = adapter_source_baseline(
            SourceKind::Cli,
            &json!({
                "stdout_bytes": 3072, "stderr_bytes": 7,
                "stdout_truncated": true, "stderr_truncated": false,
                "diagnostics": {"stderr": {"head": "copied", "tail": "copied"}}
            }),
        )
        .unwrap();
        assert_eq!(streams.bytes, 3079);
        assert_eq!(streams.basis, SourceByteBasis::CommandStreams);
        let body = adapter_source_baseline(
            SourceKind::Http,
            &json!({
                "response_bytes": 17, "truncated": false
            }),
        )
        .unwrap();
        assert_eq!(body.bytes, 17);
        assert_eq!(body.basis, SourceByteBasis::HttpBody);
        assert!(
            adapter_source_baseline(
                SourceKind::Http,
                &json!({
                    "response_bytes": 17, "truncated": true
                })
            )
            .is_none()
        );
        assert!(
            adapter_source_baseline(
                SourceKind::Mcp,
                &json!({
                    "response_bytes": 1_000_000, "truncated": false
                })
            )
            .is_none()
        );
        assert!(
            adapter_source_baseline(
                SourceKind::Cli,
                &json!({
                    "stdout_bytes": u64::MAX, "stderr_bytes": 1
                })
            )
            .is_none()
        );
        assert_eq!(
            add_source_baselines(Some(body), Some(body)).unwrap().bytes,
            34
        );
        assert!(add_source_baselines(Some(body), None).is_none());
        assert!(add_source_baselines(None, Some(body)).is_none());
        assert!(add_source_baselines(Some(body), Some(streams)).is_none());
    }
}
