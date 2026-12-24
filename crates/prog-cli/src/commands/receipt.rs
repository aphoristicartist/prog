//! Compact verdict receipts over recorded observations (#288).

use std::fs;

use super::open_failures::{compare_with_open_failure, failure_payload, open_failures_after};
use crate::*;
use prog_core::{
    ObservationDelta, ObservationRecord, RECEIPT_SCHEMA, Receipt, ReceiptBaseline, ReceiptList,
    ReceiptSubject, ReceiptVerdict, build_receipt,
};

/// Newest observations a single `--since`/`--pending` receipt request covers.
const MAX_RECEIPTS: usize = 5;
const RECEIPT_CURSOR_TTL_SECONDS: i64 = 86_400;

pub(crate) fn receipt_report(store: &Store, args: &ReceiptArgs) -> Result<ReceiptList> {
    let targets = if args.pending {
        pending_targets(store)?
    } else {
        receipt_targets(store, args)?
    };
    let receipts = targets
        .iter()
        .map(|observation| receipt_for(store, observation))
        .collect::<Result<Vec<_>>>()?;
    let text = receipts
        .iter()
        .map(|receipt| receipt.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Ok(ReceiptList {
        schema: RECEIPT_SCHEMA.to_string(),
        receipts,
        text,
        extra: Extra::new(),
    })
}

fn receipt_targets(store: &Store, args: &ReceiptArgs) -> Result<Vec<ObservationRecord>> {
    if let Some(id) = &args.observation {
        let observation = store
            .get_observation(id)?
            .ok_or_else(|| CoreError::BadArgs {
                operation: "receipt".to_string(),
                reason: format!("unknown observation '{id}'"),
            })?;
        return Ok(vec![observation]);
    }
    if let Some(since) = &args.since {
        let since =
            chrono::DateTime::parse_from_rfc3339(since).map_err(|error| CoreError::BadArgs {
                operation: "receipt".to_string(),
                reason: format!("--since must be an RFC 3339 timestamp: {error}"),
            })?;
        let mut targets = store
            .list_observations(100)?
            .observations
            .into_iter()
            .filter(|observation| {
                chrono::DateTime::parse_from_rfc3339(&observation.captured_at)
                    .is_ok_and(|captured| captured >= since)
            })
            .take(MAX_RECEIPTS)
            .collect::<Vec<_>>();
        targets.reverse();
        return Ok(targets);
    }
    Ok(store.latest_observation()?.into_iter().collect())
}

/// Shim captures whose receipt has not been read. Each marker is consumed as
/// it is read, so concurrent hooks do not repeat a receipt indefinitely.
/// Markers older than the newest `MAX_RECEIPTS` are consumed without a
/// receipt, so they never surface later as if they were new.
fn pending_targets(store: &Store) -> Result<Vec<ObservationRecord>> {
    let pending = store
        .dir()
        .join(crate::commands::shim::PENDING_RECEIPTS_DIR);
    let mut markers = match prog_core::own_files(&pending) {
        Ok(entries) => entries
            .into_iter()
            // Reading a marker deletes it, so only prog's own names count.
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("obs_"))
            })
            .filter_map(|entry| {
                let modified = entry.metadata().and_then(|meta| meta.modified()).ok()?;
                Some((modified, entry.path()))
            })
            .collect::<Vec<_>>(),
        Err(_) => return Ok(Vec::new()),
    };
    markers.sort();
    let first_reported = markers.len().saturating_sub(MAX_RECEIPTS);
    let mut targets = Vec::new();
    for (index, (_, marker)) in markers.into_iter().enumerate() {
        let id = marker
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string);
        if fs::remove_file(&marker).is_err() || index < first_reported {
            continue;
        }
        if let Some(observation) = id
            .as_deref()
            .map(|id| store.get_observation(id))
            .transpose()?
            .flatten()
        {
            targets.push(observation);
        }
    }
    Ok(targets)
}

fn receipt_for(store: &Store, observation: &ObservationRecord) -> Result<Receipt> {
    let Some(payload) = store.get_payload(&observation.payload_hash)? else {
        return Ok(Receipt {
            observation_id: observation.observation_id.clone(),
            cursor: None,
            compared_with: None,
            verdict: ReceiptVerdict::NotProven,
            text: format!(
                "prog: evidence for {} is no longer retained; rerun to observe again",
                observation.observation_id
            ),
            extra: Extra::new(),
        });
    };
    let cursor = receipt_cursor(store, observation)?;
    let baseline = comparison_baseline(store, observation)?;
    Ok(build_receipt(
        ReceiptSubject {
            observation,
            payload: payload.as_value(),
            cursor: cursor.as_deref(),
        },
        baseline.as_ref().map(Baseline::as_receipt_baseline),
    ))
}

/// What a run is compared with in its receipt and in the stop gate.
pub(crate) struct Baseline {
    observation: ObservationRecord,
    payload: Value,
    delta: ObservationDelta,
    earlier_failure: bool,
}

impl Baseline {
    pub(crate) fn as_receipt_baseline(&self) -> ReceiptBaseline<'_> {
        ReceiptBaseline {
            observation: &self.observation,
            payload: &self.payload,
            delta: &self.delta,
            earlier_failure: self.earlier_failure,
        }
    }
}

/// The store links each capture to the previous capture of the same canonical
/// invocation; that is the only automatic comparison partner. When that
/// previous run, or the one compared, left an earlier failure unproven, the
/// partner is that failure instead, so neither an identical rerun nor a fix
/// for something else can turn it into a clean result.
pub(crate) fn comparison_baseline(
    store: &Store,
    observation: &ObservationRecord,
) -> Result<Option<Baseline>> {
    let Some(previous) = observation
        .lineage
        .supersedes_id
        .as_deref()
        .map(|id| store.get_observation(id))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    let open = open_failures_after(store, &previous)?.failures;
    let missing_sources = open_failures_after(store, observation)?.missing_sources;
    let failing = store
        .get_payload(&observation.payload_hash)?
        .is_some_and(|payload| prog_core::payload_reports_failure(payload.as_value()));
    // Newest first: a failing run is compared with the newest open failure, a
    // passing one with the newest it does not prove fixed.
    let mut partner = None;
    for failure in open.iter().rev() {
        let Some(delta) = compare_with_open_failure(store, failure, observation, &missing_sources)?
        else {
            continue;
        };
        let proven = delta.assessment.can_prove_absence;
        if partner.is_none() || !proven {
            partner = Some((failure, delta));
        }
        if failing || !proven {
            break;
        }
    }
    let Some((failure, delta)) = partner else {
        let Some(payload) = store.get_payload(&previous.payload_hash)? else {
            return Ok(None);
        };
        let delta =
            compare_observation_ids(store, &previous.observation_id, &observation.observation_id)?;
        return Ok(Some(Baseline {
            observation: previous,
            payload: payload.as_value().clone(),
            delta,
            earlier_failure: false,
        }));
    };
    let earlier_failure = failure.observation_id != previous.observation_id;
    let payload = match failure_payload(store, failure)? {
        Some(payload) => payload.as_value().clone(),
        // Evicted by the storage budget. What it failed is still known.
        None => json!({
            "command": {"success": false},
            "provider": {"normalized": {
                "tests": failure.tests.iter()
                    .map(|id| json!({"node_id": id, "status": "failed"}))
                    .collect::<Vec<_>>()
            }}
        }),
    };
    let Some(baseline) = store.get_observation(&failure.observation_id)? else {
        return Ok(None);
    };
    Ok(Some(Baseline {
        observation: baseline,
        payload,
        delta,
        earlier_failure,
    }))
}

/// Mint a cursor only when the observation still owns its cache entry, so the
/// cursor can never resolve to a newer payload than the one summarized.
fn receipt_cursor(store: &Store, observation: &ObservationRecord) -> Result<Option<String>> {
    let Some(cache_key) = &observation.cache_key else {
        return Ok(None);
    };
    let owns_entry = store
        .get_entry(cache_key)?
        .is_some_and(|entry| entry.observation_id.as_deref() == Some(&observation.observation_id));
    if !owns_entry {
        return Ok(None);
    }
    store
        .create_cursor(
            cache_key,
            &observation.source_id,
            &observation.operation,
            "",
            RECEIPT_CURSOR_TTL_SECONDS,
        )
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn reading_pending_receipts_deletes_only_markers_inside_the_store() {
        let outside = tempfile::tempdir().unwrap();
        for name in ["notes.txt", "obs_1"] {
            fs::write(outside.path().join(name), "keep me").unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pending = dir.path().join(crate::commands::shim::PENDING_RECEIPTS_DIR);
        std::os::unix::fs::symlink(outside.path(), &pending).unwrap();
        assert!(pending_targets(&store).unwrap().is_empty());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 2);

        fs::remove_file(&pending).unwrap();
        fs::create_dir(&pending).unwrap();
        for name in ["notes.txt", "obs_1"] {
            fs::write(pending.join(name), "").unwrap();
        }
        assert!(pending_targets(&store).unwrap().is_empty());
        assert!(pending.join("notes.txt").exists());
        assert!(!pending.join("obs_1").exists());
    }
}
