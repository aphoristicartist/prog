//! Carries failures no run has proven fixed from run to run
//! ([`prog_core::OpenFailures`]).

use std::path::{Component, Path, PathBuf};

use crate::*;
use prog_core::{
    FinishedRun, ObservationRecord, OpenFailure, OpenFailures, PersistedPayload, TestPopulation,
};

/// Runs rebuilt when a store has none of these records yet.
const MAX_REBUILT_RUNS: usize = 10;

/// Record what is open after a run that was just captured, while the files
/// its predecessors failed on can still be looked for. A failure to do so is
/// not the run's: the record is rebuilt when a receipt needs it.
pub(crate) fn note_open_failures(store: &Store, observation_id: &str) {
    if let Ok(Some(run)) = store.get_observation(observation_id) {
        let _ = open_failures_after(store, &run);
    }
}

/// What is still open after `run`.
pub(crate) fn open_failures_after(store: &Store, run: &ObservationRecord) -> Result<OpenFailures> {
    if let Some(known) = store.get_open_failures(&run.observation_id)? {
        return Ok(known);
    }
    let mut unknown = vec![run.clone()];
    let mut open = OpenFailures::default();
    while let Some(id) = unknown
        .last()
        .and_then(|run| run.lineage.supersedes_id.clone())
    {
        if let Some(known) = store.get_open_failures(&id)? {
            open = known;
            break;
        }
        if unknown.len() >= MAX_REBUILT_RUNS {
            break;
        }
        match store.get_observation(&id)? {
            Some(run) => unknown.push(run),
            None => break,
        }
    }
    for run in unknown.iter().rev() {
        open = advance(store, open, run)?;
        store.put_open_failures(&run.observation_id, &open)?;
    }
    Ok(open)
}

fn advance(store: &Store, before: OpenFailures, run: &ObservationRecord) -> Result<OpenFailures> {
    let Some(payload) = store.get_payload(&run.payload_hash)? else {
        // Nothing is known about this run, so it changes nothing.
        return Ok(OpenFailures {
            missing_sources: Vec::new(),
            ..before
        });
    };
    let mut missing_sources = before
        .failures
        .iter()
        .flat_map(|failure| &failure.sources)
        .filter(|source| !Path::new(source).exists())
        .cloned()
        .collect::<Vec<_>>();
    missing_sources.sort();
    missing_sources.dedup();

    let mut judged = Vec::new();
    for failure in before.failures {
        let proven = compare_with_open_failure(store, &failure, run, &missing_sources)?
            .is_some_and(|delta| delta.assessment.can_prove_absence);
        let tests = failure_payload(store, &failure)?
            .and_then(|payload| TestPopulation::from_payload(payload.as_value()))
            .unwrap_or_else(|| failure.known_tests());
        judged.push((failure, tests, proven));
    }
    let tests = TestPopulation::from_payload(payload.as_value());
    Ok(OpenFailures::after(
        judged,
        FinishedRun {
            observation_id: &run.observation_id,
            payload: payload.as_value(),
            tests: tests.as_ref(),
            failed: prog_core::payload_reports_failure(payload.as_value()),
            provider: run.provider.as_deref(),
            sources: existing_sources(payload.as_value()),
            missing_sources,
        },
    ))
}

/// The delta from an open failure to `run`. `None` when the failing run's
/// record is gone.
pub(crate) fn compare_with_open_failure(
    store: &Store,
    failure: &OpenFailure,
    run: &ObservationRecord,
    missing_sources: &[String],
) -> Result<Option<prog_core::ObservationDelta>> {
    let Some(baseline) = store.get_observation(&failure.observation_id)? else {
        return Ok(None);
    };
    super::delta::compare_records(store, &baseline, run, &failure.sources, missing_sources)
        .map(Some)
}

pub(crate) fn failure_payload(
    store: &Store,
    failure: &OpenFailure,
) -> Result<Option<PersistedPayload>> {
    match store.get_observation(&failure.observation_id)? {
        Some(run) => store.get_payload(&run.payload_hash),
        None => Ok(None),
    }
}

/// The files a failing build or lint run names in its errors, where they
/// exist. Cargo prints paths relative to the workspace, which may be above
/// the directory it ran in.
fn existing_sources(payload: &Value) -> Vec<String> {
    let Some(cwd) = payload
        .pointer("/command/cwd")
        .and_then(Value::as_str)
        .map(Path::new)
        .filter(|cwd| cwd.is_absolute())
    else {
        return Vec::new();
    };
    let mut sources = prog_core::failed_sources(payload)
        .paths
        .iter()
        .filter_map(|path| {
            let path = Path::new(path.strip_prefix("file://").unwrap_or(path));
            cwd.ancestors()
                .map(|directory| normalized(&directory.join(path)))
                .find(|candidate| candidate.is_file())
        })
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    sources.sort();
    sources.dedup();
    sources
}

/// `/p/./src/../a.rs` as `/p/a.rs`, so one file has one name.
fn normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            component => out.push(component),
        }
    }
    out
}
