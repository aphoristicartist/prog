//! Immutable-observation delta command.

use super::open_failures::open_failures_after;
use crate::*;

pub(crate) fn delta_observations(
    store: &Store,
    args: &DeltaArgs,
) -> Result<prog_core::ObservationDelta> {
    let mut delta = compare_observation_ids(store, &args.baseline, &args.subject)?;
    let options = prog_core::RecordDeltaOptions {
        path: args.records_path.as_deref(),
        key: args.key.as_deref(),
        ..prog_core::RecordDeltaOptions::default()
    };
    delta.records = record_delta_between(store, &args.baseline, &args.subject, &options)?;
    Ok(delta)
}

/// Keyed record comparison between two stored observations. Each side looks
/// for records where its payload keeps them: parsed stdout for a run, the
/// payload root otherwise. A run without parsed JSON offers no collection.
pub(crate) fn record_delta_between(
    store: &Store,
    baseline_id: &str,
    subject_id: &str,
    options: &prog_core::RecordDeltaOptions<'_>,
) -> Result<Option<prog_core::RecordDelta>> {
    let (Some(baseline), Some(subject)) = (
        store.get_observation(baseline_id)?,
        store.get_observation(subject_id)?,
    ) else {
        return Ok(None);
    };
    let (Some(baseline_payload), Some(subject_payload)) = (
        store.get_payload(&baseline.payload_hash)?,
        store.get_payload(&subject.payload_hash)?,
    ) else {
        return Ok(None);
    };
    // A pointer that cannot exist in a run payload: searching from it finds
    // nothing, so bookkeeping arrays are never mistaken for records.
    const NO_COLLECTION: &str = "/stdout/json";
    let baseline_root = collection_search_root(baseline_payload.as_value(), "");
    let subject_root = collection_search_root(subject_payload.as_value(), "");
    Ok(prog_core::compare_records(
        prog_core::RecordSide {
            value: baseline_payload.as_value(),
            search_root: baseline_root.as_deref().unwrap_or(NO_COLLECTION),
            capture: &baseline.capture,
            selection_exhaustive: baseline.selection.exhaustive,
        },
        prog_core::RecordSide {
            value: subject_payload.as_value(),
            search_root: subject_root.as_deref().unwrap_or(NO_COLLECTION),
            capture: &subject.capture,
            selection_exhaustive: subject.selection.exhaustive,
        },
        options,
    ))
}

/// Keep comparison output inside the caller-visible disclosure budget while
/// preserving the complete aggregate counts and comparability assessment.
/// Findings are already sorted by deterministic delta priority, so removing
/// from the tail retains the most actionable evidence first.
pub(crate) fn bound_delta_response(
    delta: &mut prog_core::ObservationDelta,
    max_envelope_bytes: usize,
) -> Result<()> {
    // `write_success` adds the disclosure/capture/storage budget block after
    // this command returns. Reserve enough for that fixed metadata and its
    // self-referential `actual_bytes` field.
    let content_budget = max_envelope_bytes.saturating_sub(1_024);
    let original_len = delta.findings.len();
    while serde_json::to_vec(delta)?.len() > content_budget && !delta.findings.is_empty() {
        delta.findings.pop();
    }
    if delta.findings.len() < original_len {
        delta.truncated = true;
        delta.extra.insert(
            "compaction".to_string(),
            json!({
                "reason": "disclosure_budget",
                "retained_findings": delta.findings.len(),
                "total_findings": delta.counts.values().sum::<u64>(),
                "counts_are_complete": true
            }),
        );
    }
    while serde_json::to_vec(delta)?.len() > content_budget && !delta.findings.is_empty() {
        delta.findings.pop();
        if let Some(compaction) = delta.extra.get_mut("compaction") {
            compaction["retained_findings"] = json!(delta.findings.len());
        }
    }
    // Record lists shrink last, from the least specific list; their counts
    // stay complete.
    if let Some(records) = delta.records.as_mut() {
        while serde_json::to_vec(&*records)?.len() > content_budget / 2
            && !(records.changed.is_empty()
                && records.removed.is_empty()
                && records.added.is_empty())
        {
            if !records.changed.is_empty() {
                records.changed.pop();
            } else if !records.added.is_empty() {
                records.added.pop();
            } else {
                records.removed.pop();
            }
            records.truncated = true;
        }
    }
    Ok(())
}

pub(crate) fn compare_observation_ids(
    store: &Store,
    baseline_id: &str,
    subject_id: &str,
) -> Result<prog_core::ObservationDelta> {
    let baseline = store
        .get_observation(baseline_id)?
        .ok_or_else(|| CoreError::BadArgs {
            operation: "delta".to_string(),
            reason: format!("unknown baseline observation '{baseline_id}'"),
        })?;
    let subject = store
        .get_observation(subject_id)?
        .ok_or_else(|| CoreError::BadArgs {
            operation: "delta".to_string(),
            reason: format!("unknown subject observation '{subject_id}'"),
        })?;
    let sources = open_failures_after(store, &baseline)?
        .failures
        .into_iter()
        .find(|failure| failure.observation_id == baseline.observation_id)
        .map(|failure| failure.sources)
        .unwrap_or_default();
    let missing_sources = open_failures_after(store, &subject)?.missing_sources;
    compare_records(store, &baseline, &subject, &sources, &missing_sources)
}

/// Compare two records. `sources` are the files the baseline's errors point
/// at, and `missing_sources` the files that were gone when the subject ran.
pub(crate) fn compare_records(
    store: &Store,
    baseline: &prog_core::ObservationRecord,
    subject: &prog_core::ObservationRecord,
    sources: &[String],
    missing_sources: &[String],
) -> Result<prog_core::ObservationDelta> {
    let baseline_payload = store.get_payload(&baseline.payload_hash)?;
    let subject_payload = store.get_payload(&subject.payload_hash)?;
    let baseline_findings = delta_findings_for_observation(baseline, baseline_payload.as_ref())?;
    let subject_findings = delta_findings_for_observation(subject, subject_payload.as_ref())?;
    let baseline_tests = baseline_payload
        .as_ref()
        .and_then(|payload| prog_core::TestPopulation::from_payload(payload.as_value()));
    let subject_tests = subject_payload
        .as_ref()
        .and_then(|payload| prog_core::TestPopulation::from_payload(payload.as_value()));
    Ok(prog_core::compare_observations_with_evidence(
        baseline,
        subject,
        &baseline_findings,
        &subject_findings,
        baseline_tests.as_ref(),
        subject_tests.as_ref(),
        &unchecked_sources(
            baseline_payload.as_ref(),
            subject_payload.as_ref(),
            sources,
            missing_sources,
        ),
    ))
}

/// An error is not fixed because the file it was in is gone. A lint report
/// has nothing but files to go by, so there every one must be known.
fn unchecked_sources(
    baseline: Option<&prog_core::PersistedPayload>,
    subject: Option<&prog_core::PersistedPayload>,
    sources: &[String],
    missing_sources: &[String],
) -> Vec<String> {
    let cwd = std::env::current_dir().ok();
    let mut reasons = sources
        .iter()
        .filter(|source| missing_sources.contains(source))
        .map(|source| {
            let shown = cwd
                .as_deref()
                .and_then(|cwd| Path::new(source).strip_prefix(cwd).ok())
                .unwrap_or(Path::new(source));
            format!("{} had the error and no longer exists", shown.display())
        })
        .collect::<Vec<_>>();
    if let Some(baseline) = baseline.map(prog_core::PersistedPayload::as_value)
        && baseline.get("runs").is_some()
    {
        let failed = prog_core::failed_sources(baseline);
        if failed.unlocated || sources.len() < failed.paths.len() {
            reasons.push(
                "the baseline report has errors in files that could not be located".to_string(),
            );
        }
        // A JUnit report's own reason is a warning of its test population.
        if let Some(unproven) = subject
            .and_then(|subject| subject.as_value().pointer("/report/unproven"))
            .and_then(Value::as_str)
        {
            reasons.push(format!("subject provider: {unproven}"));
        }
    }
    reasons
}

fn delta_findings_for_observation(
    observation: &prog_core::ObservationRecord,
    payload: Option<&prog_core::PersistedPayload>,
) -> Result<Vec<prog_core::Finding>> {
    let Some(payload) = payload else {
        return Ok(Vec::new());
    };
    let mut findings = prog_core::ranked_findings(
        payload.as_value(),
        &FindingOptions {
            // Absence must be evaluated against every candidate the bounded
            // derivation visited. The observation's CaptureCompleteness is
            // already forced false when traversal itself hit a bound.
            limit: usize::MAX,
            identity: FindingIdentityContext {
                provider: observation.provider.clone(),
                parser: observation.parser.clone(),
                lens: observation.lens.clone(),
            },
            ..FindingOptions::default()
        },
    )?;
    // Every failing line of one text has the same path, and a reference hashes
    // the whole value there. Hashing it once per line would be quadratic.
    let mut references = std::collections::HashMap::new();
    for finding in &mut findings {
        if let Some(reference) = references.get(&finding.path) {
            finding.evidence_ref = Some(prog_core::EvidenceRef::clone(reference));
            continue;
        }
        let Some(value) = prog_core::pointer::get(payload.as_value(), &finding.path)? else {
            continue;
        };
        let reference = evidence_ref(EvidenceRefInput {
            source_id: &observation.source_id,
            operation: &observation.operation,
            cursor: None,
            path: &finding.path,
            value,
            observation: Some(observation),
            provenance: observation.provenance.as_ref(),
            cache: None,
            omitted: &[],
            redacted_paths: 0,
        });
        references.insert(finding.path.clone(), reference.clone());
        finding.evidence_ref = Some(reference);
    }
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_derives_every_finding_within_the_bounded_payload_traversal() {
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let raw = RawPayload::new(Value::Array(
            (0..150)
                .map(|index| json!({"error": format!("failure {index}")}))
                .collect(),
        ));
        let payload = raw.redact(&RedactionPolicy::default()).payload;
        let payload_hash = store.put_payload(&payload).unwrap();
        let observation = store
            .record_observation(NewObservation {
                payload_hash,
                availability: EvidenceAvailability::Recoverable,
                invocation_fingerprint: "same".to_string(),
                source_id: "fixture".to_string(),
                operation: "read".to_string(),
                selection: SelectionCoverage {
                    scopes: vec!["/".to_string()],
                    exhaustive: true,
                    extra: Extra::new(),
                },
                capture: CaptureCompleteness::complete(1),
                source_validity: prog_core::SourceValidity::ConfirmedUnchanged,
                ..NewObservation::default()
            })
            .unwrap();

        let payload = store.get_payload(&observation.payload_hash).unwrap();
        let findings = delta_findings_for_observation(&observation, payload.as_ref()).unwrap();
        assert_eq!(
            findings
                .iter()
                .filter(|finding| finding.kind == "generic_error_field")
                .count(),
            150
        );
    }
}
