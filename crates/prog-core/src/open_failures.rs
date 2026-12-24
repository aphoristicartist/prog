//! Failures that no later run of the same command has proven fixed.
//!
//! Comparing a run only with the run before it forgets: after a failing test
//! is deleted, the next run passes, and the run after that has a clean
//! predecessor. So each run carries what was still open when it finished.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{TestPopulation, payload_reports_failure, report::sarif_error_files};

/// Runs that do not show a failing test or file missing, after which a failure
/// is let go: a timeout or crash that names no test, tests that passed by name
/// in runs that prove less for another reason, or a runner that names no
/// passing test and ran as many tests as before.
const MAX_RUNS_WITHOUT_PROOF: u32 = 8;
/// Failing test names kept per run. More are only known from its payload.
const MAX_OPEN_TESTS: usize = 512;
const MAX_OPEN_FAILURES: usize = 32;

/// What is open after one run, oldest failure first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFailures {
    pub failures: Vec<OpenFailure>,
    /// Files whose errors were open before this run, and which no longer
    /// existed when it was recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_sources: Vec<String>,
}

/// One failing run and what is known about its failures since.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFailure {
    pub observation_id: String,
    /// Its failing tests, by the keys of [`TestPopulation::tests`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests: Vec<String>,
    /// Existing files its build or lint errors point at.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// How many tests it ran, by its own count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed: Option<u64>,
    /// Runs recorded since that do not show a test or file missing.
    #[serde(default)]
    pub runs: u32,
}

impl OpenFailure {
    pub fn new(observation_id: &str, payload: &Value, sources: Vec<String>) -> Self {
        let population = TestPopulation::from_payload(payload);
        let mut tests = failing_tests(population.as_ref());
        tests.truncate(MAX_OPEN_TESTS);
        Self {
            observation_id: observation_id.to_string(),
            tests,
            sources,
            executed: population.and_then(|population| population.executed),
            runs: 0,
        }
    }

    /// The population of the failing run as far as this record knows it, for
    /// when its payload is no longer retained.
    pub fn known_tests(&self) -> TestPopulation {
        TestPopulation {
            tests: self
                .tests
                .iter()
                .map(|id| (id.clone(), "failed".to_string()))
                .collect(),
            failing: Some(self.tests.len() as u64),
            executed: self.executed,
            ..TestPopulation::default()
        }
    }

    /// Whether the failing run counts failed tests this record does not name.
    /// A run that names its passing tests but no failing one crashed.
    fn has_unnamed_tests(&self, baseline: &TestPopulation) -> bool {
        let crashed = self.tests.is_empty() && baseline.names_passing_tests();
        !crashed && baseline.failing.unwrap_or(0) > self.tests.len() as u64
    }

    /// Whether `run` ran fewer tests than the failing run, so a failing test
    /// it does not name may be gone.
    fn ran_fewer(&self, baseline: &TestPopulation, run: &FinishedRun<'_>) -> bool {
        let before = self.executed.max(baseline.executed);
        let now = run.tests.and_then(|tests| tests.executed);
        before.zip(now).is_some_and(|(before, now)| now < before)
    }

    /// A merged record also holds tests and files of another run than the one
    /// the proof is about, so each is checked by name.
    fn is_settled(&self, baseline: &TestPopulation, run: &FinishedRun<'_>) -> bool {
        let rerun = run.tests.map(|tests| tests.compared_with(baseline));
        self.tests.iter().all(|test| {
            let status = rerun.as_ref().and_then(|rerun| rerun.status_of(test));
            fails(status) || status == Some("passed")
        }) && !self.lost_a_source(run)
    }

    fn lost_a_source(&self, run: &FinishedRun<'_>) -> bool {
        self.sources
            .iter()
            .any(|source| run.missing_sources.contains(source))
    }

    /// This failure after `run`, which did not prove it fixed. `None` when it
    /// is no longer open. `baseline` is the failing run's own population.
    fn after(mut self, baseline: &TestPopulation, run: &FinishedRun<'_>) -> Option<Self> {
        let rerun = run.tests.map(|tests| tests.compared_with(baseline));
        let after = |test: &String| rerun.as_ref()?.status_of(test);
        // The newest run that still fails these tests keeps them open.
        if run.failed
            && !self.tests.is_empty()
            && self.sources.is_empty()
            && self.tests.iter().any(|test| fails(after(test)))
            && self
                .tests
                .iter()
                .all(|test| fails(after(test)) || after(test) == Some("passed"))
        {
            return None;
        }
        let fewer = self.ran_fewer(baseline, run);
        let missing = self.lost_a_source(run)
            || fewer && self.has_unnamed_tests(baseline)
            || self.tests.iter().any(|test| match after(test) {
                Some(status) => status != "passed",
                None => fewer || run.names_missing_tests(),
            });
        if !missing {
            self.runs = self.runs.saturating_add(1);
        }
        (missing || self.runs <= MAX_RUNS_WITHOUT_PROOF).then_some(self)
    }
}

/// A recorded run, for [`OpenFailures::after`].
pub struct FinishedRun<'a> {
    pub observation_id: &'a str,
    pub payload: &'a Value,
    pub tests: Option<&'a TestPopulation>,
    pub failed: bool,
    pub provider: Option<&'a str>,
    /// Existing files its own errors point at.
    pub sources: Vec<String>,
    /// Files of earlier errors that no longer exist.
    pub missing_sources: Vec<String>,
}

impl FinishedRun<'_> {
    /// Whether a failing test this run does not name counts as missing. A run
    /// that names its passing tests shows it. pytest, unittest, and `go test`
    /// name them when the same command runs with `-v`, so a quiet run leaves
    /// the question open; other runners cannot answer it at all.
    fn names_missing_tests(&self) -> bool {
        self.tests.is_none_or(TestPopulation::names_passing_tests)
            || matches!(
                self.provider,
                Some("pytest.v1" | "unittest.v1" | "go_test.v1")
            )
    }
}

impl OpenFailures {
    /// What is open after `run`. `before` holds each failure open before it,
    /// the population of the run it came from, and whether `run` proves it
    /// fixed.
    pub fn after(before: Vec<(OpenFailure, TestPopulation, bool)>, run: FinishedRun<'_>) -> Self {
        let mut failures = before
            .into_iter()
            .filter(|(failure, baseline, proven)| !(*proven && failure.is_settled(baseline, &run)))
            .filter_map(|(failure, baseline, _)| failure.after(&baseline, &run))
            .collect::<Vec<_>>();
        if run.failed {
            failures.push(OpenFailure::new(
                run.observation_id,
                run.payload,
                run.sources,
            ));
        }
        // Never dropped for lack of room: the two oldest become one.
        while failures.len() > MAX_OPEN_FAILURES {
            let second = failures.remove(1);
            let first = &mut failures[0];
            for (into, from) in [
                (&mut first.tests, second.tests),
                (&mut first.sources, second.sources),
            ] {
                into.extend(from);
                into.sort();
                into.dedup();
            }
            first.executed = first.executed.max(second.executed);
        }
        Self {
            failures,
            missing_sources: run.missing_sources,
        }
    }
}

fn fails(status: Option<&str>) -> bool {
    matches!(status, Some("failed" | "error"))
}

pub(crate) fn failing_tests(tests: Option<&TestPopulation>) -> Vec<String> {
    tests
        .into_iter()
        .flat_map(|tests| &tests.tests)
        .filter(|(_, status)| fails(Some(status)))
        .map(|(id, _)| id.clone())
        .collect()
}

/// Where a run's build or lint errors are. Such an error disappears when its
/// file does, so its absence only counts while the file exists.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FailedSources {
    /// Paths as the tool printed them, sorted.
    pub paths: Vec<String>,
    /// A SARIF error names no file, so its file cannot be checked.
    pub unlocated: bool,
}

/// The files the errors of a failing build, test build, or lint run are in.
pub fn failed_sources(payload: &Value) -> FailedSources {
    if !payload_reports_failure(payload) {
        return FailedSources::default();
    }
    if payload.get("runs").is_some() {
        return sarif_error_files(payload);
    }
    let normalized = payload.pointer("/provider/normalized");
    let list = |key: &str| {
        normalized
            .and_then(|normalized| normalized.get(key))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let mut paths = list("diagnostics")
        .filter(|diagnostic| diagnostic["severity"] == "error")
        .filter_map(|diagnostic| diagnostic["spans"].as_array())
        .flatten()
        .filter(|span| span["primary"] != false)
        .filter_map(|span| span["path"].as_str())
        .chain(list(crate::coding_provider::FAILED_SOURCES).filter_map(Value::as_str))
        // `<anon>`, `<::std::macros::panic macros>`
        .filter(|path| !path.starts_with('<'))
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    FailedSources {
        paths,
        unlocated: false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn population(tests: &[(&str, &str)]) -> TestPopulation {
        TestPopulation {
            tests: tests
                .iter()
                .map(|(id, status)| ((*id).to_string(), (*status).to_string()))
                .collect(),
            ..TestPopulation::default()
        }
    }

    fn open(tests: &[&str], runs: u32) -> OpenFailure {
        OpenFailure {
            observation_id: "obs_1".to_string(),
            tests: tests.iter().map(|test| (*test).to_string()).collect(),
            sources: Vec::new(),
            executed: None,
            runs,
        }
    }

    fn still_open(failure: &OpenFailure, tests: Option<&TestPopulation>, failed: bool) -> bool {
        let run = FinishedRun {
            observation_id: "obs_2",
            payload: &Value::Null,
            tests,
            failed,
            provider: Some("jest"),
            sources: Vec::new(),
            missing_sources: vec!["/p/gone.rs".to_string()],
        };
        failure
            .clone()
            .after(&failure.known_tests(), &run)
            .is_some()
    }

    #[test]
    fn only_a_failure_that_went_missing_stays_open_forever() {
        let passed = population(&[("a", "passed"), ("b", "passed")]);
        let without_a = population(&[("b", "passed")]);
        let skipped = population(&[("a", "skipped"), ("b", "passed")]);
        let quiet = population(&[]);
        let ran = |executed: u64| TestPopulation {
            executed: Some(executed),
            ..TestPopulation::default()
        };
        let passed_of_two = TestPopulation {
            executed: Some(2),
            ..passed.clone()
        };
        let counted = |tests: &[&str], executed: u64| OpenFailure {
            executed: Some(executed),
            ..open(tests, 99)
        };
        for (failure, tests, expected) in [
            (open(&["a"], 7), Some(&passed), true),
            (open(&["a"], 8), Some(&passed), false),
            (open(&["a"], 99), Some(&without_a), true),
            (open(&["a"], 99), Some(&skipped), true),
            (open(&["a"], 99), None, true),
            // Jest's text output cannot name it, whatever happened to it.
            (open(&["a"], 99), Some(&quiet), false),
            // Unless it ran fewer tests than the failing run.
            (counted(&["a"], 3), Some(&ran(2)), true),
            (counted(&["a"], 3), Some(&ran(3)), false),
            (counted(&["a"], 3), Some(&ran(4)), false),
            (counted(&["a"], 3), Some(&passed_of_two), false),
            // A crash that names no test.
            (counted(&[], 3), Some(&ran(2)), false),
            (open(&[], 7), Some(&passed), true),
            (open(&[], 99), Some(&passed), false),
            (
                OpenFailure {
                    sources: vec!["/p/gone.rs".to_string()],
                    ..open(&[], 99)
                },
                Some(&passed),
                true,
            ),
            (
                OpenFailure {
                    sources: vec!["/p/here.rs".to_string()],
                    ..open(&[], 99)
                },
                Some(&passed),
                false,
            ),
        ] {
            assert_eq!(still_open(&failure, tests, false), expected, "{failure:?}");
        }
    }

    #[test]
    fn a_failure_that_is_only_counted_stays_open_while_fewer_tests_run() {
        let fewer = TestPopulation {
            executed: Some(2),
            ..TestPopulation::default()
        };
        let run = || FinishedRun {
            observation_id: "obs_2",
            payload: &Value::Null,
            tests: Some(&fewer),
            failed: false,
            provider: Some("pytest.v1"),
            sources: Vec::new(),
            missing_sources: Vec::new(),
        };
        let failing = |names: &[(&str, &str)], failing: u64| TestPopulation {
            executed: Some(3),
            failing: Some(failing),
            ..population(names)
        };
        for (baseline, expected) in [
            (failing(&[], 1), true),
            // A crash: no test failed, or every test it names passed.
            (failing(&[], 0), false),
            (failing(&[("a", "passed"), ("b", "passed")], 1), false),
        ] {
            let after = open(&[], 99).after(&baseline, &run());
            assert_eq!(after.is_some(), expected, "{baseline:?}");
        }
    }

    #[test]
    fn a_run_that_fails_the_same_tests_takes_over() {
        let failure = open(&["a", "b"], 0);
        let again = population(&[("a", "failed"), ("b", "passed")]);
        assert!(!still_open(&failure, Some(&again), true));
        let without_b = population(&[("a", "failed")]);
        assert!(still_open(&failure, Some(&without_b), true));
        assert!(still_open(&failure, None, true));
    }

    #[test]
    fn too_many_open_failures_are_merged_not_dropped() {
        let before = (0..40)
            .map(|index| {
                let failure = open(&[&format!("t{index:02}")], 20);
                let tests = failure.known_tests();
                (failure, tests, false)
            })
            .collect();
        let after = OpenFailures::after(
            before,
            FinishedRun {
                observation_id: "obs_2",
                payload: &json!({"command": {"success": true}}),
                tests: Some(&population(&[("other", "passed")])),
                failed: false,
                provider: None,
                sources: Vec::new(),
                missing_sources: Vec::new(),
            },
        );
        assert_eq!(after.failures.len(), MAX_OPEN_FAILURES);
        assert_eq!(
            after
                .failures
                .iter()
                .map(|open| open.tests.len())
                .sum::<usize>(),
            40
        );
    }

    #[test]
    fn failed_sources_are_primary_error_files_of_a_failing_run() {
        let payload = |success: bool| {
            json!({
                "command": {"success": success},
                "provider": {"normalized": {
                    "diagnostics": [
                        {"severity": "warning", "spans": [{"path": "w.rs"}]},
                        {"severity": "error", "spans": [
                            {"path": "b.rs", "primary": true},
                            {"path": "related.rs", "primary": false},
                            {"path": "<anon>", "primary": true}
                        ]},
                        {"severity": "error", "spans": []}
                    ],
                    "failed_sources": ["a.go", "b.rs"]
                }}
            })
        };
        assert_eq!(failed_sources(&payload(false)).paths, ["a.go", "b.rs"]);
        assert_eq!(failed_sources(&payload(true)), FailedSources::default());
    }
}
