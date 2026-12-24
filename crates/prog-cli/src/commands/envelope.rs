//! Shared evidence capture, envelope construction, and disclosure compaction.

use crate::*;

pub(crate) fn evidence_ref(input: EvidenceRefInput<'_>) -> EvidenceRef {
    let omitted_in_scope = input
        .omitted
        .iter()
        .filter(|region| omission_intersects_path(input.path, &region.path))
        .collect::<Vec<_>>();
    let availability = input
        .observation
        .map(|observation| observation.availability)
        .unwrap_or(EvidenceAvailability::Unavailable);
    let capture = input
        .observation
        .map(|observation| observation.capture.clone())
        .unwrap_or_else(|| CaptureCompleteness::unavailable(0));
    let redacted = input.redacted_paths > 0
        || value_contains_redaction(input.value)
        || omitted_in_scope
            .iter()
            .any(|region| region.reason == OmissionReason::Redacted);
    let lossy = omitted_in_scope
        .iter()
        .any(|region| region.reason != OmissionReason::Redacted);
    let redacted_slice_sha256 = canonical_json(input.value)
        .ok()
        .map(|bytes| hex_sha256(bytes.as_slice()));
    let cache_status = input.cache.map(|cache| cache.status);
    let age_seconds = input.cache.and_then(|cache| cache.age_seconds);
    let stale = cache_is_stale(input.cache);
    EvidenceRef {
        schema: "prog.evidence_ref".to_string(),
        source_id: input.source_id.to_string(),
        operation: input.operation.to_string(),
        cursor: input.cursor.map(str::to_string),
        path: input.path.to_string(),
        uri: input
            .cursor
            .map(|cursor| format!("prog://{cursor}#{}", input.path)),
        captured_at: input
            .provenance
            .map(|provenance| provenance.captured_at.clone()),
        cache_status,
        age_seconds,
        expires_at: input.cache.and_then(|cache| cache.expires_at.clone()),
        stale,
        source_validity: input
            .observation
            .map(|observation| observation.source_validity)
            .unwrap_or_default(),
        source_state_kind: input
            .observation
            .and_then(|observation| observation.source_state.as_ref().map(|state| state.kind)),
        availability,
        capture,
        redacted,
        lossy,
        redacted_slice_sha256,
        extra: Extra::new(),
    }
}

fn omission_intersects_path(path: &str, omitted_path: &str) -> bool {
    prog_core::pointer::is_within(path, omitted_path).unwrap_or(false)
        || prog_core::pointer::is_within(omitted_path, path).unwrap_or(false)
}

fn value_contains_redaction(value: &Value) -> bool {
    match value {
        Value::String(value) => value.contains("[REDACTED:"),
        Value::Array(values) => values.iter().any(value_contains_redaction),
        Value::Object(map) => map.values().any(value_contains_redaction),
        _ => false,
    }
}

/// Set by the Claude Code hook for the commands of one session.
pub(crate) const HARNESS_SESSION_ENV: &str = "PROG_HARNESS_SESSION";
/// Names, as a hash, the agent session a capture belongs to. Redaction takes
/// the value of any name with the word "session" for a secret.
pub(crate) const CAPTURED_FOR: &str = "captured_for";

/// The agent session this process runs in, if a hook named one.
fn harness_session() -> Extra {
    std::env::var(HARNESS_SESSION_ENV)
        .ok()
        .filter(|session| !session.is_empty())
        .map(|session| {
            (
                CAPTURED_FOR.to_string(),
                json!(crate::commands::harness_log::short_hash(&session)),
            )
        })
        .into_iter()
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_capture(
    store: &Store,
    payload_hash: String,
    mut availability: EvidenceAvailability,
    mut capture: CaptureCompleteness,
    invocation_fingerprint: String,
    source_id: String,
    operation: String,
    comparison_family: Option<String>,
    selection: SelectionCoverage,
    provenance: Option<CallProvenance>,
    cache_key: Option<String>,
    redacted: bool,
    provider: Option<String>,
    parser: Option<String>,
    lens: Option<&LensManifest>,
    source_state: Option<SourceStateToken>,
    source_validity: prog_core::SourceValidity,
) -> Result<String> {
    if availability != EvidenceAvailability::MetadataOnly {
        match store.get_payload(&payload_hash)? {
            Some(payload) if !finding_derivation_is_complete(payload.as_value()) => {
                capture.can_prove_absence = false;
                if capture.stop_reason == CaptureStopReason::Complete {
                    capture.stop_reason = CaptureStopReason::DerivationWindowed;
                }
                if !capture.affected.iter().any(|scope| {
                    scope.scope == "payload"
                        && scope.stop_reason == CaptureStopReason::DerivationWindowed
                }) {
                    capture.affected.push(CaptureScope {
                        scope: "payload".to_string(),
                        total_bytes: capture.total_bytes,
                        captured_bytes: capture.captured_bytes,
                        stop_reason: CaptureStopReason::DerivationWindowed,
                        extra: Extra::new(),
                    });
                }
            }
            Some(_) => {}
            None => {
                availability = EvidenceAvailability::Unavailable;
                capture.can_prove_absence = false;
                capture.stop_reason = CaptureStopReason::Unavailable;
                capture.affected.push(CaptureScope {
                    scope: "payload".to_string(),
                    total_bytes: capture.total_bytes,
                    captured_bytes: capture.captured_bytes,
                    stop_reason: CaptureStopReason::Unavailable,
                    extra: Extra::new(),
                });
            }
        }
    }
    let duration_ms = provenance.as_ref().and_then(|item| item.duration_ms);
    let status = provenance.as_ref().and_then(|item| item.status.clone());
    let captured_at = provenance.as_ref().map(|item| item.captured_at.clone());
    Ok(store
        .record_observation(NewObservation {
            payload_hash,
            availability,
            invocation_fingerprint,
            source_id,
            operation,
            comparison_family,
            selection,
            captured_at,
            duration_ms,
            status,
            capture,
            redacted,
            provider,
            parser,
            lens: lens.map(|item| item.id.clone()),
            source_state,
            source_validity,
            provenance,
            cache_key,
            extra: harness_session(),
            ..NewObservation::default()
        })?
        .observation_id)
}

/// Transport/adapter identity for the [`SourceKind`] that produced a capture.
/// Distinct from `parser` (which format interpreted the bytes) and `lens`
/// (which view was applied): this is which adapter fetched them, and it is
/// the coarsest normalization-compatibility signal available before a
/// registered-provider system (#135) exists.
pub(crate) fn source_kind_provider(kind: prog_core::SourceKind) -> String {
    match kind {
        prog_core::SourceKind::Http => "http",
        prog_core::SourceKind::Cli => "cli",
        prog_core::SourceKind::Mcp => "mcp",
    }
    .to_string()
}

/// The selection a caller declares. Scopes that differ only in a secret look
/// the same once it is redacted, so such a selection proves no absence.
pub(crate) fn selection_coverage(scopes: &[String], exhaustive: bool) -> SelectionCoverage {
    let redaction = RedactionPolicy::default();
    let mut hidden = 0;
    let scopes = scopes
        .iter()
        .map(|scope| scope.trim())
        .filter(|scope| !scope.is_empty())
        .map(|scope| {
            let (scope, count) = redaction.redact_text(scope);
            hidden += count;
            scope
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    SelectionCoverage {
        scopes,
        exhaustive: exhaustive && hidden == 0,
        extra: Extra::new(),
    }
}

pub(crate) fn complete_capture(
    stored_bytes: u64,
    persisted: bool,
    redacted: bool,
) -> (EvidenceAvailability, CaptureCompleteness) {
    let availability = if !persisted {
        EvidenceAvailability::MetadataOnly
    } else if redacted {
        EvidenceAvailability::Redacted
    } else {
        EvidenceAvailability::Recoverable
    };
    let mut capture = CaptureCompleteness::complete(stored_bytes);
    if availability != EvidenceAvailability::Recoverable {
        capture.can_prove_absence = false;
        capture.stop_reason = if redacted {
            CaptureStopReason::Redacted
        } else {
            CaptureStopReason::StorageLimit
        };
    }
    (availability, capture)
}

pub(crate) fn adapter_capture(
    provenance: Option<&CallProvenance>,
    payload: &Value,
    stored_bytes: u64,
    persisted: bool,
    redacted: bool,
) -> (EvidenceAvailability, CaptureCompleteness) {
    let adapter = provenance
        .and_then(|item| item.extra.get("adapter"))
        .and_then(Value::as_object);
    let generic_truncated = adapter
        .and_then(|item| item.get("truncated"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cli_truncated = adapter.is_some_and(|item| {
        ["stdout_truncated", "stderr_truncated"]
            .into_iter()
            .any(|field| item.get(field).and_then(Value::as_bool).unwrap_or(false))
    });
    if cli_truncated {
        return cli_adapter_capture(
            adapter.expect("CLI truncation requires adapter provenance"),
            payload,
            stored_bytes,
        );
    }
    if generic_truncated {
        let response_bytes = adapter
            .and_then(|item| item.get("response_bytes"))
            .and_then(Value::as_u64);
        let mcp_response = adapter.is_some_and(|item| item.contains_key("server_command"));
        let (total_bytes, captured_bytes, stop_reason) = if mcp_response {
            // MCP reports the complete response size before it projects the
            // bounded preview, so this is retention loss rather than a
            // transport capture limit.
            (
                response_bytes,
                response_bytes.unwrap_or(stored_bytes),
                CaptureStopReason::StorageLimit,
            )
        } else {
            // HTTP reports bytes read from the bounded body, but has no
            // trustworthy total once the body limit interrupts the stream.
            (
                None,
                response_bytes.unwrap_or(stored_bytes),
                CaptureStopReason::ByteLimit,
            )
        };
        return (
            EvidenceAvailability::CaptureTruncated,
            CaptureCompleteness {
                total_bytes,
                captured_bytes,
                stored_bytes,
                stop_reason,
                budget: CaptureBudget::default(),
                affected: vec![CaptureScope {
                    scope: "body".to_string(),
                    total_bytes,
                    captured_bytes,
                    stop_reason,
                    extra: Extra::new(),
                }],
                can_prove_absence: false,
                extra: Extra::new(),
            },
        );
    }
    complete_capture(stored_bytes, persisted, redacted)
}

pub(crate) fn cli_adapter_capture(
    adapter: &Map<String, Value>,
    payload: &Value,
    stored_bytes: u64,
) -> (EvidenceAvailability, CaptureCompleteness) {
    let mut total_bytes = 0u64;
    let mut captured_bytes = 0u64;
    let mut affected = Vec::new();
    for stream in ["stdout", "stderr"] {
        let total = adapter
            .get(&format!("{stream}_bytes"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let truncated = adapter
            .get(&format!("{stream}_truncated"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let captured = if truncated {
            cli_stream_captured_bytes(adapter, payload, stream).unwrap_or(0)
        } else {
            total
        };
        total_bytes = total_bytes.saturating_add(total);
        captured_bytes = captured_bytes.saturating_add(captured);
        if truncated {
            affected.push(CaptureScope {
                scope: stream.to_string(),
                total_bytes: Some(total),
                captured_bytes: captured,
                stop_reason: CaptureStopReason::ByteLimit,
                extra: Extra::new(),
            });
        }
    }
    (
        EvidenceAvailability::CaptureTruncated,
        CaptureCompleteness {
            total_bytes: Some(total_bytes),
            captured_bytes,
            stored_bytes,
            stop_reason: CaptureStopReason::ByteLimit,
            budget: CaptureBudget::default(),
            affected,
            can_prove_absence: false,
            extra: Extra::new(),
        },
    )
}

pub(crate) fn cli_stream_captured_bytes(
    adapter: &Map<String, Value>,
    payload: &Value,
    stream: &str,
) -> Option<u64> {
    let output = payload
        .get(stream)
        .or_else(|| (stream == "stdout").then_some(payload));
    output
        .and_then(|value| value.get("byte_count"))
        .and_then(Value::as_u64)
        .or_else(|| {
            adapter
                .get("diagnostics")
                .and_then(|value| value.get(stream))
                .and_then(|value| value.get("byte_count"))
                .and_then(Value::as_u64)
        })
}

/// Run payloads persist full captured stream text. Their head/tail fields are
/// disclosure conveniences, not finding-derivation windows. The later
/// `record_capture` guard still rejects proof when any persisted normalizer is
/// genuinely incomplete.
/// Why one stream's capture ended. Bytes lost for another reason than the
/// limit are unavailable, not limited: raising the limit would not help.
fn stream_stop_reason(capture: &RunCapture) -> CaptureStopReason {
    match (capture.truncated, capture.gap) {
        (false, _) => CaptureStopReason::Complete,
        (true, None) => CaptureStopReason::ByteLimit,
        (true, Some(_)) => CaptureStopReason::Unavailable,
    }
}

pub(crate) fn run_capture_completeness(
    stdout: &RunCapture,
    stderr: &RunCapture,
    stored_bytes: u64,
    redacted: bool,
    status: &RunProcessStatus,
) -> (EvidenceAvailability, CaptureCompleteness) {
    let truncated = stdout.truncated || stderr.truncated;
    let captured_bytes = stdout.bytes.len().saturating_add(stderr.bytes.len()) as u64;
    let total_bytes = stdout.total_bytes.saturating_add(stderr.total_bytes) as u64;
    let reason = if matches!(status, RunProcessStatus::TimedOut) {
        CaptureStopReason::Timeout
    } else if matches!(status, RunProcessStatus::Cancelled { .. }) {
        CaptureStopReason::Cancelled
    } else if truncated {
        if stdout.truncated {
            stream_stop_reason(stdout)
        } else {
            stream_stop_reason(stderr)
        }
    } else if redacted {
        CaptureStopReason::Redacted
    } else {
        CaptureStopReason::Complete
    };
    let availability = if matches!(
        status,
        RunProcessStatus::TimedOut | RunProcessStatus::Cancelled { .. }
    ) || truncated
    {
        EvidenceAvailability::CaptureTruncated
    } else if redacted {
        EvidenceAvailability::Redacted
    } else {
        EvidenceAvailability::Recoverable
    };
    (
        availability,
        CaptureCompleteness {
            total_bytes: Some(total_bytes),
            captured_bytes,
            stored_bytes,
            stop_reason: reason,
            budget: CaptureBudget::default(),
            affected: vec![
                CaptureScope {
                    scope: "stdout".to_string(),
                    total_bytes: Some(stdout.total_bytes as u64),
                    captured_bytes: stdout.bytes.len() as u64,
                    stop_reason: stream_stop_reason(stdout),
                    extra: Extra::new(),
                },
                CaptureScope {
                    scope: "stderr".to_string(),
                    total_bytes: Some(stderr.total_bytes as u64),
                    captured_bytes: stderr.bytes.len() as u64,
                    stop_reason: stream_stop_reason(stderr),
                    extra: Extra::new(),
                },
            ],
            can_prove_absence: !matches!(
                status,
                RunProcessStatus::TimedOut | RunProcessStatus::Cancelled { .. }
            ) && !truncated
                && !redacted,
            extra: Extra::new(),
        },
    )
}

pub(crate) fn source_state_from_response(
    kind: prog_core::SourceKind,
    operation_profile: &OperationProfile,
    source_id: &str,
    operation: &str,
    invocation: &Value,
    payload: &Value,
    provenance: &CallProvenance,
) -> Result<prog_core::SourceStateCapture> {
    let mut warnings = Vec::new();
    let mut unavailable = false;

    if kind == prog_core::SourceKind::Http {
        let headers = provenance
            .extra
            .get("adapter")
            .and_then(|adapter| adapter.get("selected_headers"))
            .and_then(Value::as_object)
            .map(|headers| {
                headers
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .as_str()
                            .map(|value| (name.to_ascii_lowercase(), value.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut capture = prog_core::capture_http_source_state(
            source_id,
            operation,
            invocation,
            &headers,
            &provenance.captured_at,
        );
        warnings.append(&mut capture.warnings);
        unavailable |= capture.validity == prog_core::SourceValidity::ValidatorUnavailable;
        if capture.token.is_some() {
            capture.warnings = warnings;
            return Ok(capture);
        }
    }

    if let Some(selector) = &operation_profile.source_state {
        let mut capture = prog_core::capture_profile_source_state(
            selector,
            payload,
            source_id,
            operation,
            invocation,
            &provenance.captured_at,
        )?;
        warnings.append(&mut capture.warnings);
        unavailable |= capture.validity == prog_core::SourceValidity::ValidatorUnavailable;
        if capture.token.is_some() {
            capture.warnings = warnings;
            return Ok(capture);
        }
    }

    if kind == prog_core::SourceKind::Mcp {
        let mut capture = prog_core::capture_mcp_source_state(
            payload,
            source_id,
            operation,
            invocation,
            &provenance.captured_at,
        )?;
        warnings.append(&mut capture.warnings);
        unavailable |= capture.validity == prog_core::SourceValidity::ValidatorUnavailable;
        if capture.token.is_some() {
            capture.warnings = warnings;
            return Ok(capture);
        }
    }

    Ok(prog_core::SourceStateCapture {
        token: None,
        validity: if unavailable {
            prog_core::SourceValidity::ValidatorUnavailable
        } else {
            prog_core::SourceValidity::Unknown
        },
        warnings,
    })
}

pub(crate) fn cursor_lens_extra(lens: Option<&LensManifest>) -> Extra {
    let mut extra = Extra::new();
    if let Some(lens) = lens {
        extra.insert("lens_id".to_string(), json!(lens.id));
    }
    extra
}

pub(crate) fn cursor_for_projection(
    store: &Store,
    input: CursorInput<'_>,
) -> Result<Option<String>> {
    if !input.may_cache {
        return Ok(None);
    }
    let root_path = existing_view_root(input.lens, input.payload.as_value(), input.root_path)?;
    let mut slice = input.slice.clone();
    if root_path != input.root_path {
        slice.path = None;
    }
    // Validate the projected root before minting the cursor. Cacheable calls
    // always get a cursor so inspect/search/evidence work even when the first
    // preview happens to contain the entire small payload.
    project_with_lens(
        input.payload,
        root_path,
        &slice,
        &PreviewPolicy::default(),
        input.lens,
    )?;
    Ok(Some(store.create_cursor_with_extra(
        input.cache_key,
        input.source_id,
        input.operation,
        root_path,
        ttl_seconds(input.cache),
        cursor_lens_extra(input.lens),
    )?))
}

/// Where a view starts: the lens root, or the whole document when the payload
/// has nothing there. A clean report often omits the list a lens starts from.
pub(crate) fn existing_view_root<'a>(
    lens: Option<&LensManifest>,
    payload: &Value,
    root_path: &'a str,
) -> Result<&'a str> {
    let missing = prog_core::missing_view_root(lens, payload)?;
    Ok(if missing == Some(root_path) {
        ""
    } else {
        root_path
    })
}

pub(crate) fn envelope_for_payload(
    store: &Store,
    input: EnvelopeInput,
    cursor: Option<String>,
    max_envelope_bytes: usize,
) -> Result<DisclosureEnvelope> {
    EnvelopeBuilder::new(store, input, cursor)?.fit_preview(max_envelope_bytes)
}

/// Everything about an envelope that does not depend on how much of the
/// payload is shown. It is derived once; fitting then only varies the preview.
struct EnvelopeBuilder {
    input: EnvelopeInput,
    cursor: Option<String>,
    observation_record: Option<prog_core::ObservationRecord>,
    changes_since: Option<Value>,
    findings: Vec<prog_core::Finding>,
    findings_total: usize,
    preview_root: String,
    overview: Option<prog_core::CollectionOverview>,
}

/// Envelope fitting is the only place that enforces the caller's budget. A
/// projection with its own byte ceiling would run a second, budget-dependent
/// coarsening loop, and two invocations would walk different policy ladders.
fn unbounded_policy() -> PreviewPolicy {
    PreviewPolicy {
        max_envelope_bytes: usize::MAX,
        ..PreviewPolicy::default()
    }
}

impl EnvelopeBuilder {
    fn new(store: &Store, mut input: EnvelopeInput, cursor: Option<String>) -> Result<Self> {
        let observation_record = input
            .observation_id
            .as_deref()
            .map(|id| store.get_observation(id))
            .transpose()?
            .flatten();
        if existing_view_root(
            input.lens.as_ref(),
            input.payload.as_value(),
            &input.root_path,
        )? != input.root_path
        {
            input.warnings.push(format!(
                "this payload has nothing at '{}', where the lens view and its finding rules start; the whole document is shown and only general failure patterns were checked",
                input.root_path
            ));
            input.root_path.clear();
            input.slice.path = None;
        }
        let changes_since = automatic_changes_since(store, &input);
        let scan = scan_findings_with_lens(
            input.payload.as_value(),
            &FindingOptions {
                goal: None,
                cursor: cursor.clone(),
                scope_path: Some(input.root_path.clone()),
                kind: None,
                limit: 3,
                hints: CommandHintConfig::NAV_ALL,
                workspace_root: std::env::current_dir().ok(),
                identity: FindingIdentityContext {
                    provider: observation_record
                        .as_ref()
                        .and_then(|observation| observation.provider.clone()),
                    parser: observation_record
                        .as_ref()
                        .and_then(|observation| observation.parser.clone()),
                    lens: observation_record
                        .as_ref()
                        .and_then(|observation| observation.lens.clone()),
                },
            },
            input.lens.as_ref(),
        )
        .unwrap_or_else(|error| prog_core::FindingScan {
            gaps: vec![format!("the payload was not checked for failures: {error}")],
            ..prog_core::FindingScan::default()
        });
        // An empty `findings` list must never pass for "no failures" when part
        // of the payload was not checked.
        input.warnings.extend(scan.gaps);
        let preview_root = input
            .slice
            .path
            .clone()
            .unwrap_or_else(|| input.root_path.clone());
        let overview = collection_overview(input.payload.as_value(), &preview_root);
        Ok(Self {
            input,
            cursor,
            observation_record,
            changes_since,
            findings: scan.findings,
            findings_total: scan.total,
            preview_root,
            overview,
        })
    }

    fn envelope(&self, projection: prog_core::LensProjection) -> DisclosureEnvelope {
        let mut envelope = make_envelope(
            &self.input,
            projection,
            self.cursor.clone(),
            self.findings.clone(),
            self.observation_record.as_ref(),
        );
        if self.findings_total > self.findings.len() {
            envelope
                .extra
                .insert("findings_total".to_string(), json!(self.findings_total));
        }
        envelope
    }

    /// Finish an envelope if it fits. Optional delta context is added at the
    /// same disclosure level, but primary evidence is never coarsened merely
    /// to make that metadata fit. Detail first, then counts only: the summary
    /// that says what changed is worth more than the preview's last few bytes,
    /// and `prog delta` still returns every finding and record.
    fn fitted(
        &self,
        envelope: &mut DisclosureEnvelope,
        max_envelope_bytes: usize,
    ) -> Result<Option<DisclosureEnvelope>> {
        if let Some(changes_since) = &self.changes_since {
            for summary in [changes_since.clone(), changes_since_counts(changes_since)] {
                let mut with_delta = envelope.clone();
                with_delta
                    .extra
                    .insert("changes_since".to_string(), summary);
                if finalize_envelope_bytes(&mut with_delta)? <= max_envelope_bytes {
                    return Ok(Some(with_delta));
                }
            }
        }
        let fits = finalize_envelope_bytes(envelope)? <= max_envelope_bytes;
        Ok(fits.then(|| envelope.clone()))
    }

    fn fit_preview(&self, max_envelope_bytes: usize) -> Result<DisclosureEnvelope> {
        let mut policy = unbounded_policy();
        let mut last = None;
        for _ in 0..16 {
            let projection = project_with_lens(
                &self.input.payload,
                &self.input.root_path,
                &self.input.slice,
                &policy,
                self.input.lens.as_ref(),
            )?;
            let mut envelope = self.envelope(projection);
            attach_overview(&mut envelope, self.overview.as_ref(), &self.preview_root);
            if let Some(fitted) = self.fitted(&mut envelope, max_envelope_bytes)? {
                return Ok(fitted);
            }
            last = Some(envelope);
            let next = shrink_policy(&policy);
            if next == policy {
                break;
            }
            policy = next;
        }
        let mut envelope = last.expect("envelope loop always builds at least once");
        // One ladder, not three. The previous three-stage sequence dropped
        // findings before `next_actions` and `data_preview`, and each stage
        // truncated `warnings` — so the highest-value field was surrendered
        // first and the note explaining it could be evicted by the next stage.
        compact_envelope_to_budget(&mut envelope, max_envelope_bytes)?;
        Ok(envelope)
    }

    /// One page of `selected`, the value at the preview root. The page holds as
    /// many units as fit, up to `requested`, and names where the next starts.
    fn fit_page(
        &mut self,
        selected: &Value,
        requested: prog_core::Page,
        max_envelope_bytes: usize,
    ) -> Result<DisclosureEnvelope> {
        let total = prog_core::page_units(selected).unwrap_or(0);
        // Every unit takes at least one byte, so more can never fit.
        let most = requested
            .count
            .min(total - requested.offset)
            .min(max_envelope_bytes);
        let nested = self.input.slice.limit;
        let mut policy = unbounded_policy().with_limit_and_depth(nested, self.input.slice.depth);
        policy.node_budget = max_envelope_bytes;

        // The limit also bounds the arrays inside an object. Shorten those
        // first: dropping whole fields would hide that they exist.
        if selected.is_object() {
            while policy.array_items > 1 {
                if let Some(page) = self.page(
                    selected,
                    &policy,
                    requested,
                    most,
                    total,
                    max_envelope_bytes,
                )? {
                    return Ok(page);
                }
                policy.array_items /= 2;
            }
        }
        if let Some(page) = self.page(
            selected,
            &policy,
            requested,
            most,
            total,
            max_envelope_bytes,
        )? {
            return Ok(page);
        }
        let (mut fits, mut too_many) = (None, most);
        let mut count = 0;
        while too_many - count > 1 {
            let middle = count + (too_many - count) / 2;
            match self.page(
                selected,
                &policy,
                requested,
                middle,
                total,
                max_envelope_bytes,
            )? {
                Some(page) => {
                    fits = Some(page);
                    count = middle;
                }
                None => too_many = middle,
            }
        }
        if let Some(page) = fits {
            return Ok(page);
        }
        // Not even one unit fits in full. Show it coarsened, and say so. A page
        // that shows nothing of it would lead through every offset for nothing.
        let mut envelope = self.page_envelope(selected, &policy, requested, most.min(1), total);
        let mut minimum_bytes = finalize_envelope_bytes(&mut envelope)?;
        for _ in 0..16 {
            let next = shrink_policy(&policy);
            if next == policy {
                break;
            }
            policy = next;
            let mut envelope = self.page_envelope(selected, &policy, requested, most.min(1), total);
            if !shows_part_of_a_unit(&envelope.data_preview, selected, requested.offset) {
                break;
            }
            if let Some(fitted) = self.fitted(&mut envelope, max_envelope_bytes)? {
                return Ok(fitted);
            }
            minimum_bytes = minimum_bytes.min(finalize_envelope_bytes(&mut envelope)?);
        }
        Err(CoreError::BudgetTooSmall {
            requested_bytes: max_envelope_bytes,
            minimum_bytes,
        })
    }

    fn page(
        &self,
        selected: &Value,
        policy: &PreviewPolicy,
        requested: prog_core::Page,
        count: usize,
        total: usize,
        max_envelope_bytes: usize,
    ) -> Result<Option<DisclosureEnvelope>> {
        let mut envelope = self.page_envelope(selected, policy, requested, count, total);
        self.fitted(&mut envelope, max_envelope_bytes)
    }

    fn page_envelope(
        &self,
        selected: &Value,
        policy: &PreviewPolicy,
        requested: prog_core::Page,
        count: usize,
        total: usize,
    ) -> DisclosureEnvelope {
        let page = prog_core::Page {
            offset: requested.offset,
            count,
        };
        let projection = prog_core::project_page(selected, policy, &self.preview_root, page);
        let mut envelope = self.envelope(prog_core::LensProjection {
            projection,
            next_actions: Vec::new(),
        });
        let unit = match selected {
            Value::Array(_) => "item(s)",
            Value::Object(_) => "field(s)",
            _ => "character(s)",
        };
        let next = requested.offset + count;
        let cut = count < requested.count && next < total;
        envelope
            .extra
            .insert("offset".to_string(), json!(requested.offset));
        envelope.extra.insert("total".to_string(), json!(total));
        if next < total && count > 0 {
            envelope
                .extra
                .insert("next_offset".to_string(), json!(next));
        }
        if cut {
            envelope.warnings.push(format!(
                "returned {count} of the {} requested {unit} to fit the response budget; continue with --offset {next}",
                requested.count
            ));
        }
        if let Some(limit) = self.input.slice.limit
            && policy.array_items < limit
            && envelope
                .omitted
                .iter()
                .any(|region| region.reason == OmissionReason::LongArray)
        {
            envelope.warnings.push(format!(
                "--limit {limit} did not fit, so arrays inside this object show at most {} item(s); expand one with --path and --offset to continue",
                policy.array_items
            ));
        }
        envelope
    }
}

/// Whether a coarsened one-unit page still shows some of that unit, and not
/// only a placeholder such as `«object: 5 fields»`.
fn shows_part_of_a_unit(preview: &Value, selected: &Value, offset: usize) -> bool {
    let is_shown = |preview: &Value, unit: Option<&Value>| {
        !(preview.is_string() && unit.is_some_and(|unit| unit.is_array() || unit.is_object()))
    };
    match (preview, selected) {
        (Value::Array(shown), Value::Array(units)) => shown
            .first()
            .is_some_and(|first| is_shown(first, units.get(offset))),
        (Value::Object(shown), Value::Object(units)) => shown
            .iter()
            .next()
            .is_some_and(|(key, first)| is_shown(first, units.get(key))),
        _ => false,
    }
}

/// One explicitly requested page of an array, object, or string. The caller
/// asked for these units, so none of them is replaced by an overview.
pub(crate) fn envelope_for_page(
    store: &Store,
    input: EnvelopeInput,
    cursor: Option<String>,
    selected: &Value,
    page: prog_core::Page,
    max_envelope_bytes: usize,
) -> Result<DisclosureEnvelope> {
    EnvelopeBuilder::new(store, input, cursor)?.fit_page(selected, page, max_envelope_bytes)
}

/// Counted overview of the largest record collection under the preview root,
/// when the payload holds one.
fn collection_overview(
    payload: &Value,
    preview_root: &str,
) -> Option<prog_core::CollectionOverview> {
    let search_root = collection_search_root(payload, preview_root)?;
    let path = prog_core::find_collection(payload, &search_root)?;
    prog_core::overview(payload, &path, prog_core::overview::OVERVIEW_MAX_FIELDS)
}

/// Attach the overview only when the preview hides some of the collection's
/// items; a fully shown collection needs no map.
fn attach_overview(
    envelope: &mut DisclosureEnvelope,
    overview: Option<&prog_core::CollectionOverview>,
    preview_root: &str,
) {
    let Some(overview) = overview else {
        return;
    };
    let Some(visible) = visible_items(&envelope.data_preview, preview_root, &overview.path) else {
        return;
    };
    if (visible as u64) < overview.items
        && let Ok(value) = serde_json::to_value(overview)
    {
        envelope.extra.insert("overview".to_string(), value);
    }
}

pub(crate) fn make_envelope(
    input: &EnvelopeInput,
    lens_projection: prog_core::LensProjection,
    cursor: Option<String>,
    findings: Vec<prog_core::Finding>,
    observation_record: Option<&prog_core::ObservationRecord>,
) -> DisclosureEnvelope {
    let projection = lens_projection.projection;
    let preview = projection.preview;
    let omitted = projection.omitted;
    let observation = observation_metadata(input, &omitted, cursor.as_deref(), observation_record);
    let mut next_actions = lens_projection
        .next_actions
        .into_iter()
        .filter(|action| cursor.is_some() || action.kind != "expand")
        .collect::<Vec<_>>();
    let generated_next_actions = cursor
        .as_ref()
        .map(|cursor| {
            expansion_next_actions(
                Some(cursor.as_str()),
                input.next_action_operation.as_deref(),
                &omitted,
                10,
            )
        })
        .unwrap_or_default();
    for action in generated_next_actions {
        let duplicate = next_actions
            .iter()
            .any(|existing| existing.kind == action.kind && existing.path == action.path);
        if !duplicate {
            next_actions.push(action);
        }
    }
    for action in input.additional_next_actions.clone() {
        let duplicate = next_actions
            .iter()
            .any(|existing| existing.kind == action.kind && existing.path == action.path);
        if !duplicate {
            next_actions.push(action);
        }
    }
    next_actions.truncate(10);
    let action_templates = action_templates(&next_actions);
    let mut extra = Extra::new();
    if let Some(lens) = &input.lens {
        extra.insert(
            "lens".to_string(),
            json!({
                "id": lens.id
            }),
        );
    }
    if let Some(cursor) = cursor.as_deref() {
        let evidence_path = input.slice.path.as_deref().unwrap_or(&input.root_path);
        extra.insert(
            "evidence_ref".to_string(),
            serde_json::to_value(evidence_ref(EvidenceRefInput {
                source_id: &input.source_id,
                operation: &input.operation,
                cursor: Some(cursor),
                path: evidence_path,
                value: &preview,
                observation: observation_record,
                provenance: input.provenance.as_ref(),
                cache: input.cache.as_ref(),
                omitted: &omitted,
                redacted_paths: input.redacted_paths,
            }))
            .unwrap_or(Value::Null),
        );
    }
    DisclosureEnvelope {
        schema: DISCLOSURE_SCHEMA.to_string(),
        source_id: Some(input.source_id.clone()),
        operation: Some(input.operation.clone()),
        summary: Summary {
            kind: value_kind(input.payload.as_value()).to_string(),
            item_count: item_count(input.payload.as_value()),
            preview_count: item_count(&preview),
            payload_bytes: input.payload_bytes,
            estimated_envelope_tokens: 0,
            envelope_bytes: None,
            extra: Extra::new(),
        },
        disclosure_verdict: prog_core::DisclosureVerdict::for_baseline(input.source_baseline, 0),
        data_preview: preview,
        schema_hints: input.schema_hints.clone(),
        omitted,
        findings,
        cursor,
        next_actions,
        action_templates,
        provenance: input.provenance.clone(),
        cache: input.cache.clone(),
        observation: Some(observation),
        warnings: input.warnings.clone(),
        extra,
    }
}

/// Counts-only form of an automatic delta, used when the detailed summary does
/// not fit beside the preview. Proof status and every count survive.
fn changes_since_counts(changes_since: &Value) -> Value {
    let mut summary = Map::new();
    for key in [
        "schema",
        "baseline_observation_id",
        "subject_observation_id",
        "counts",
    ] {
        if let Some(value) = changes_since.get(key) {
            summary.insert(key.to_string(), value.clone());
        }
    }
    if let Some(proof) = changes_since.pointer("/assessment/can_prove_absence") {
        summary.insert(
            "assessment".to_string(),
            json!({"can_prove_absence": proof}),
        );
    }
    if let Some(records) = changes_since.get("records") {
        let mut counts_only = Map::new();
        for key in ["status", "path", "key", "counts"] {
            if let Some(value) = records.get(key) {
                counts_only.insert(key.to_string(), value.clone());
            }
        }
        counts_only.insert("truncated".to_string(), json!(true));
        summary.insert("records".to_string(), Value::Object(counts_only));
    }
    summary.insert("truncated".to_string(), json!(true));
    summary.insert(
        "detail".to_string(),
        json!("counts only; run `prog delta <baseline> <subject>` for findings and records"),
    );
    Value::Object(summary)
}

fn automatic_changes_since(store: &Store, input: &EnvelopeInput) -> Option<Value> {
    let observation_id = input.observation_id.as_deref()?;
    let subject = store.get_observation(observation_id).ok()??;
    let baseline = store
        .latest_session_predecessor(
            &subject.invocation_fingerprint,
            subject.comparison_family.as_deref(),
            observation_id,
        )
        .ok()??;
    let mut delta =
        compare_observation_ids(store, &baseline.observation_id, observation_id).ok()?;
    // The summary names what changed: persisting findings are counted but not
    // listed, at most five changes are listed, and evidence refs are left to
    // `prog delta`. That keeps it small enough to ride along with the preview.
    let listed = delta.findings.len();
    delta
        .findings
        .retain(|finding| finding.status != prog_core::DeltaFindingStatus::Persisting);
    delta.findings.truncate(5);
    if delta.findings.len() < listed {
        delta.truncated = true;
    }
    for finding in &mut delta.findings {
        finding.evidence_ref = None;
    }
    delta.records = record_delta_between(
        store,
        &baseline.observation_id,
        observation_id,
        &prog_core::RecordDeltaOptions {
            list_limit: 5,
            field_limit: 4,
            ..prog_core::RecordDeltaOptions::default()
        },
    )
    .ok()
    .flatten();
    serde_json::to_value(delta).ok()
}

pub(crate) fn observation_metadata(
    input: &EnvelopeInput,
    omitted: &[OmittedRegion],
    cursor: Option<&str>,
    observation_record: Option<&prog_core::ObservationRecord>,
) -> ObservationMetadata {
    let redacted_omissions = omitted
        .iter()
        .filter(|region| region.reason == OmissionReason::Redacted)
        .count();
    let redacted_count = input.redacted_paths.max(redacted_omissions);
    let truncated = omitted
        .iter()
        .any(|region| region.reason != OmissionReason::Redacted);
    let effective_root_path = input
        .slice
        .path
        .as_deref()
        .unwrap_or(&input.root_path)
        .to_string();
    let path_scoped = !effective_root_path.is_empty()
        || input.slice.path.is_some()
        || !input.slice.fields.is_empty()
        || !input.slice.omit.is_empty();
    let preview_complete = omitted.is_empty();
    let completeness_status = if truncated {
        "truncated"
    } else if redacted_count > 0 {
        "redacted"
    } else if !omitted.is_empty() {
        "partial"
    } else {
        "complete"
    };
    let cache_status = input.cache.as_ref().map(|cache| cache.status);
    let cached = matches!(cache_status, Some(CacheStatus::Stored | CacheStatus::Hit));
    let age_seconds = input.cache.as_ref().and_then(|cache| cache.age_seconds);
    let stale = cache_is_stale(input.cache.as_ref());
    let sensitive_cache_disabled = matches!(cache_status, Some(CacheStatus::Skipped))
        && input
            .effects
            .as_ref()
            .is_some_and(|effects| effects.sensitive);
    let mut metadata_extra = Extra::new();
    // Surface value-scan lossiness: when low-confidence secret-like shapes were
    // observed (and, by default, preserved verbatim), OR-fold that uncertainty
    // into the parser's `lossy`/`confidence` AND emit a disambiguating
    // `value_scan` extra entry so the cause is inspectable. When nothing was
    // observed, behavior is byte-identical to today.
    let parser_value = match (&input.observation_parser, &input.value_scan) {
        (Some(parser), Some(scan)) if scan.lossy() => {
            let mut folded = parser.clone();
            if let Some(obj) = folded.as_object_mut() {
                obj.insert("lossy".to_string(), Value::Bool(true));
                if let Some(confidence) = obj.get("confidence").and_then(Value::as_f64) {
                    obj.insert("confidence".to_string(), Value::from(confidence.min(0.6)));
                }
            }
            Some(folded)
        }
        (Some(parser), _) => Some(parser.clone()),
        _ => None,
    };
    if let Some(parser) = parser_value {
        metadata_extra.insert("parser".to_string(), parser);
    }
    if let Some(scan) = input.value_scan.as_ref().filter(|scan| scan.lossy()) {
        metadata_extra.insert(
            "value_scan".to_string(),
            json!({
                "lossy": true,
                "high_confidence_count": scan.high_confidence_redactions,
                "low_confidence_count": scan.low_confidence_observations,
            }),
        );
    }
    ObservationMetadata {
        observation_id: input.observation_id.clone(),
        completeness: ObservationCompleteness {
            status: completeness_status.to_string(),
            preview_complete,
            path_scoped,
            truncated,
            redacted: redacted_count > 0,
            omitted_count: omitted.len().try_into().unwrap_or(u64::MAX),
            redacted_count: redacted_count.try_into().unwrap_or(u64::MAX),
            root_path: effective_root_path,
            extra: Extra::new(),
        },
        freshness: ObservationFreshness {
            captured_at: input
                .provenance
                .as_ref()
                .map(|provenance| provenance.captured_at.clone()),
            age_seconds,
            expires_at: input
                .cache
                .as_ref()
                .and_then(|cache| cache.expires_at.clone()),
            stale_after_seconds: input.cache.as_ref().and_then(|cache| cache.ttl_seconds),
            stale,
            refresh_recommended: stale
                || input.cache.as_ref().is_some_and(|cache| {
                    let captured_at = input.provenance.as_ref().map(|p| p.captured_at.as_str());
                    cache_refresh_due(cache, captured_at)
                }),
            extra: input
                .cache
                .as_ref()
                .and_then(|cache| cache.refresh_after_seconds)
                .map(|after| ("refresh_after_seconds".to_string(), json!(after)))
                .into_iter()
                .collect(),
        },
        trust: ObservationTrust {
            profile_backed: !matches!(input.source_id.as_str(), "observe" | "prog"),
            source_kind: input.source_kind.clone(),
            adapter_provenance: input
                .provenance
                .as_ref()
                .is_some_and(|provenance| provenance.extra.contains_key("adapter")),
            provenance_status: input
                .provenance
                .as_ref()
                .and_then(|provenance| provenance.status.clone()),
            extra: {
                let mut trust_extra = Extra::new();
                // Surface the graded-evidence auto-upgrade provenance: when a
                // *proven* read-only op had its confirmation relaxed for this
                // call, record the evidence chain (grade + reason) so the
                // decision is inspectable. The relaxed EffectSet (carrying its
                // own extra["auto_upgrade"] stamp) flows to safety.effects.
                if let Some(reason) = &input.auto_upgrade_audit {
                    let grade = input
                        .effects
                        .as_ref()
                        .map(|effects| EvidenceGrade::from_extra(&effects.extra).as_str())
                        .unwrap_or("proven");
                    trust_extra.insert(
                        "auto_upgrade".to_string(),
                        json!({
                            "grade": grade,
                            "relaxed_requires_confirmation": true,
                            "reason": reason,
                        }),
                    );
                }
                trust_extra
            },
        },
        safety: ObservationSafety {
            redacted_before_persistence: redacted_count > 0,
            redacted_paths: redacted_count.try_into().unwrap_or(u64::MAX),
            sensitive_cache_disabled,
            cache_disabled_reason: input.cache_disabled_reason.clone(),
            effects: input.effects.clone(),
            extra: Extra::new(),
        },
        payload: ObservationPayloadStatus {
            cache_status,
            cached,
            expandable: cursor.is_some(),
            payload_bytes: input.payload_bytes,
            extra: Extra::new(),
        },
        availability: observation_record
            .map(|record| record.availability)
            .unwrap_or(EvidenceAvailability::Unavailable),
        capture: Some(observation_record.map_or_else(
            || CaptureCompleteness {
                total_bytes: None,
                captured_bytes: 0,
                stored_bytes: input.payload_bytes,
                stop_reason: CaptureStopReason::Unavailable,
                budget: CaptureBudget::unavailable(),
                affected: Vec::new(),
                can_prove_absence: false,
                extra: Extra::new(),
            },
            |record| record.capture.clone(),
        )),
        extra: metadata_extra,
    }
}

pub(crate) fn finalize_envelope_bytes(envelope: &mut DisclosureEnvelope) -> Result<usize> {
    // Preliminary body accounting for projection/compaction, including these
    // fields themselves. Final rendering overwrites these counts after adding
    // transport metadata, requested formatting, and the stdout newline.
    let mut conservative_ratio = f64::INFINITY;
    for _ in 0..16 {
        let bytes = serde_json::to_vec(envelope)?.len();
        let envelope_bytes = bytes.try_into().unwrap_or(u64::MAX);
        let estimated_envelope_tokens = envelope_bytes.saturating_add(3) / 4;
        let disclosure_verdict = prog_core::DisclosureVerdict::for_baseline(
            envelope.disclosure_verdict.baseline,
            envelope_bytes,
        );
        if let Some(ratio) = disclosure_verdict.ratio {
            conservative_ratio = conservative_ratio.min(ratio);
        }
        if envelope.summary.envelope_bytes == Some(envelope_bytes)
            && envelope.summary.estimated_envelope_tokens == estimated_envelope_tokens
            && envelope.disclosure_verdict == disclosure_verdict
        {
            return Ok(bytes);
        }
        envelope.summary.envelope_bytes = Some(envelope_bytes);
        envelope.summary.estimated_envelope_tokens = estimated_envelope_tokens;
        envelope.disclosure_verdict = disclosure_verdict;
    }
    // A rounded numeric ratio can straddle a JSON-width boundary: for example,
    // one denominator serializes as `7.9`, making the envelope one byte
    // smaller, while that smaller denominator rounds to `7.91` and adds the
    // byte back. Keep the lower (conservative) display value in that rare
    // two-cycle, then converge the authoritative byte counts and exact result.
    for _ in 0..8 {
        let bytes = serde_json::to_vec(envelope)?.len();
        let envelope_bytes = bytes.try_into().unwrap_or(u64::MAX);
        let estimated_envelope_tokens = envelope_bytes.saturating_add(3) / 4;
        let mut disclosure_verdict = prog_core::DisclosureVerdict::for_baseline(
            envelope.disclosure_verdict.baseline,
            envelope_bytes,
        );
        if disclosure_verdict.ratio.is_some() {
            disclosure_verdict.ratio = Some(conservative_ratio);
        }
        if envelope.summary.envelope_bytes == Some(envelope_bytes)
            && envelope.summary.estimated_envelope_tokens == estimated_envelope_tokens
            && envelope.disclosure_verdict == disclosure_verdict
        {
            return Ok(bytes);
        }
        envelope.summary.envelope_bytes = Some(envelope_bytes);
        envelope.summary.estimated_envelope_tokens = estimated_envelope_tokens;
        envelope.disclosure_verdict = disclosure_verdict;
    }
    Err(CoreError::Storage(
        "envelope size accounting did not converge".to_string(),
    ))
}

/// Bytes held back from the working budget so the degradation note always
/// fits. Without a reserve, recording *that* the envelope was degraded could
/// itself push the envelope back over the ceiling.
const DEGRADATION_NOTE_RESERVE: usize = 220;

/// Longest note body, leaving room inside the reserve for the JSON quoting and
/// array punctuation that wraps it.
const DEGRADATION_NOTE_BODY_MAX: usize = DEGRADATION_NOTE_RESERVE - 20;

fn over_budget(envelope: &DisclosureEnvelope, budget: usize) -> Result<bool> {
    Ok(serde_json::to_vec(envelope)?.len() > budget)
}

/// Shrink an envelope to `max_envelope_bytes`, surrendering the least valuable
/// content first and recording everything it dropped.
///
/// Ordering matters more than it looks. The previous ladder popped `findings`
/// **first** — before `next_actions` and `data_preview`, which are typically
/// several times larger — and emitted no warning while doing so. At the default
/// 16 KiB budget a multi-error compile failure could therefore return
/// `findings: []` with no indication anything had been withheld, which reads to
/// a caller as "no failures detected". That is the one defect class this
/// project treats as unacceptable: quietly claiming less went wrong than did.
///
/// Findings are now surrendered last, never below one while any other droppable
/// field remains, and never silently.
pub(crate) fn compact_envelope_to_budget(
    envelope: &mut DisclosureEnvelope,
    max_envelope_bytes: usize,
) -> Result<()> {
    if !over_budget(envelope, max_envelope_bytes)? {
        finalize_envelope_bytes(envelope)?;
        return Ok(());
    }
    // Work against a reduced budget so the note describing the degradation is
    // guaranteed to fit inside the real ceiling.
    let budget = max_envelope_bytes.saturating_sub(DEGRADATION_NOTE_RESERVE);
    let mut dropped: Vec<String> = Vec::new();

    // 1. next_actions — fully derivable from `findings` plus the cursor, and
    //    usually the largest single field.
    if over_budget(envelope, budget)? && !envelope.next_actions.is_empty() {
        let before = envelope.next_actions.len();
        envelope.next_actions.truncate(2);
        if over_budget(envelope, budget)? {
            envelope.next_actions.clear();
        }
        dropped.push(format!(
            "next_actions:{}",
            before - envelope.next_actions.len()
        ));
        envelope.action_templates = action_templates(&envelope.next_actions);
    }

    // 2. recipe expansion detail — reproducible from the recorded command.
    if over_budget(envelope, budget)?
        && let Some(recipe) = envelope
            .extra
            .get_mut("recipe")
            .and_then(Value::as_object_mut)
        && recipe.remove("expanded_commands").is_some()
    {
        dropped.push("recipe.expanded_commands".to_string());
    }

    // 3. schema_hints — a description of the payload, not evidence from it.
    if over_budget(envelope, budget)? && !envelope.schema_hints.is_empty() {
        envelope.schema_hints.clear();
        dropped.push("schema_hints".to_string());
    }

    // 3b. overview — counts that `prog select` recomputes from the cursor.
    if over_budget(envelope, budget)? && envelope.extra.remove("overview").is_some() {
        dropped.push("overview".to_string());
    }

    // 4. omitted — the cursor still addresses everything it described.
    if over_budget(envelope, budget)? && !envelope.omitted.is_empty() {
        let before = envelope.omitted.len();
        envelope.omitted.truncate(2);
        if over_budget(envelope, budget)? {
            envelope.omitted.clear();
        }
        dropped.push(format!("omitted:{}", before - envelope.omitted.len()));
    }

    // 5. provenance / cache / parser extras — presentation detail, not the
    //    observation identity or recovery path. Core lifecycle metadata stays.
    if over_budget(envelope, budget)? {
        if envelope.provenance.take().is_some() {
            dropped.push("provenance".to_string());
        }
        if envelope.cache.take().is_some() {
            dropped.push("cache".to_string());
        }
        if let Some(observation) = envelope.observation.as_mut()
            && !observation.extra.is_empty()
        {
            observation.extra.clear();
            dropped.push("observation.extra".to_string());
        }
        // How many findings there are explains the ones that are listed, and
        // the page position is the only way to reach the rest.
        let kept = ["findings_total", "offset", "total", "next_offset"]
            .into_iter()
            .filter_map(|key| envelope.extra.remove_entry(key))
            .collect::<Extra>();
        if !envelope.extra.is_empty() {
            envelope.extra.clear();
            dropped.push("extra".to_string());
        }
        envelope.extra.extend(kept);
    }

    // 6. data_preview — recoverable through the cursor.
    if over_budget(envelope, budget)? {
        envelope.data_preview = json!("preview omitted to enforce envelope budget");
        dropped.push("data_preview".to_string());
    }

    // 7. findings — last, and only down to one while anything else remains.
    if over_budget(envelope, budget)? && envelope.findings.len() > 1 {
        let before = envelope.findings.len();
        while over_budget(envelope, budget)? && envelope.findings.len() > 1 {
            envelope.findings.pop();
        }
        dropped.push(format!("findings:{}", before - envelope.findings.len()));
    }

    // 8. Last resort: a single finding still does not fit. Drop it, but the
    //    caller is told — the ceiling is hard, the silence is not.
    if over_budget(envelope, budget)? && !envelope.findings.is_empty() {
        let before = envelope.findings.len();
        envelope.findings.clear();
        dropped.push(format!("findings:{before}(all)"));
    }

    // `warnings` is never truncated to save bytes. It is the only channel that
    // explains a degraded view, and the reserve above exists to keep it whole.
    if !dropped.is_empty() {
        let mut note = format!(
            "envelope compacted to enforce max_envelope_bytes; dropped {}",
            dropped.join(", ")
        );
        // Only shorten a note that genuinely exceeds the reserve, and cut on a
        // char boundary at or below the limit. Truncating unconditionally to
        // the last char index silently ate the final character of every note
        // that already fit — which for the common case meant the count in the
        // trailing `findings:N` entry.
        if note.len() > DEGRADATION_NOTE_BODY_MAX {
            let cut = note
                .char_indices()
                .map(|(index, _)| index)
                .take_while(|index| *index <= DEGRADATION_NOTE_BODY_MAX)
                .last()
                .unwrap_or(0);
            note.truncate(cut);
        }
        envelope.warnings.push(note);
    }
    finalize_envelope_bytes(envelope)?;
    Ok(())
}

/// Re-enforce `max_envelope_bytes` after the pagination `extra` block is
/// appended. The per-page `pages[]` index and the `merged_shape` grow with page
/// count and schema width, so a many-page or wide-shape call could push the
/// final envelope past the 16 KiB ceiling even though page 1 was bounded.
/// Progressively drop `pages[]` then `merged_shape` (keeping the tiny scalar
/// counters) until the serialized envelope fits, recording a warning each time
/// (invariant I11: pagination never escapes the envelope budget).
pub(crate) fn compact_pagination_extra_to_budget(
    envelope: &mut DisclosureEnvelope,
    max_envelope_bytes: usize,
) -> Result<()> {
    let budget = max_envelope_bytes;
    if serde_json::to_vec(envelope)?.len() <= budget {
        return Ok(());
    }
    let dropped_pages = envelope
        .extra
        .get_mut("pagination")
        .and_then(Value::as_object_mut)
        .is_some_and(|pagination| pagination.remove("pages").is_some());
    if dropped_pages {
        envelope
            .warnings
            .push("pagination page index compacted to enforce max_envelope_bytes".to_string());
    }
    if serde_json::to_vec(envelope)?.len() <= budget {
        finalize_envelope_bytes(envelope)?;
        return Ok(());
    }
    let dropped_shape = envelope
        .extra
        .get_mut("pagination")
        .and_then(Value::as_object_mut)
        .is_some_and(|pagination| pagination.remove("merged_shape").is_some());
    if dropped_shape {
        envelope
            .warnings
            .push("pagination merged shape compacted to enforce max_envelope_bytes".to_string());
    }
    finalize_envelope_bytes(envelope)?;
    Ok(())
}

pub(crate) fn shrink_policy(policy: &PreviewPolicy) -> PreviewPolicy {
    PreviewPolicy {
        array_items: halve_to_zero(policy.array_items),
        object_fields: halve_to_zero(policy.object_fields),
        string_chars: halve_to_zero(policy.string_chars).max(16),
        depth: policy.depth.saturating_sub(1),
        node_budget: halve_to_zero(policy.node_budget).max(1),
        max_envelope_bytes: policy.max_envelope_bytes,
    }
}
