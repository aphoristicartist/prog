//! `cargo test`: which test binary printed which libtest report.
//!
//! Cargo announces each test binary on stderr (`Running tests/a.rs (…)`,
//! `Doc-tests crate`); the binary prints its report on stdout (`running N
//! tests` … `test result:`). Pairing the two in order names the binary behind
//! every result, so `tests::it_works` of one crate cannot stand in for the
//! same path in another, and shows a binary that started but never finished.

use super::SummaryCounts;

/// A test binary Cargo started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Harness {
    /// Cargo's own name for it: `unittests src/lib.rs`, `Doc-tests calc`.
    pub name: String,
    /// What qualifies its test ids: `calc`, `calc tests/it.rs`. `None` for
    /// doctests, whose names carry their source path (`calc/src/lib.rs - add`).
    pub label: Option<String>,
    /// Start of the binary's build hash.
    hash: String,
}

/// Parse a `Running …` or `Doc-tests …` progress line.
///
/// Cargo 1.100 prints the package in the binary's path
/// (`target/debug/build/<package>/<hash>/out/it-<hash>`). Older versions print
/// `target/debug/deps/it-<hash>`: a unit-test binary is still named after its
/// crate, but `tests/it.rs` of two packages differs only by that hash, so the
/// hash stays in the label (`tests/it.rs#1f2e3d4c`).
pub(super) fn harness_start(line: &str) -> Option<Harness> {
    if let Some(krate) = line.strip_prefix("Doc-tests ") {
        let krate = krate.trim();
        return (!krate.is_empty() && !krate.contains(char::is_whitespace)).then(|| Harness {
            name: format!("Doc-tests {krate}"),
            label: None,
            hash: String::new(),
        });
    }
    let rest = line.strip_prefix("Running ")?;
    let (name, binary) = match rest.rsplit_once(" (") {
        Some((name, binary)) => (name.trim(), binary.trim_end().trim_end_matches(')')),
        None => (rest.trim(), rest.trim()),
    };
    if name.is_empty() || name.starts_with('`') {
        return None;
    }
    let parts = binary.split('/').collect::<Vec<_>>();
    let file = parts.last().copied().unwrap_or_default();
    let (stem, hash) = file
        .rsplit_once('-')
        .filter(|(_, hash)| !hash.is_empty() && hash.chars().all(|ch| ch.is_ascii_hexdigit()))
        .unwrap_or((file, ""));
    let package = match parts.as_slice() {
        [.., "build", package, _, "out", _] => Some(*package),
        _ => None,
    };
    let unit = name.strip_prefix("unittests ");
    let target = unit.unwrap_or(name);
    let hash = &hash[..hash.len().min(8)];
    let label = match (package, unit) {
        (Some(owner), Some("src/lib.rs")) => owner.to_string(),
        (Some(package), _) => format!("{package} {target}"),
        (None, Some("src/lib.rs")) if !stem.is_empty() => stem.to_string(),
        (None, Some(_)) => format!("{stem} {target}"),
        (None, None) if hash.is_empty() => target.to_string(),
        (None, None) => format!("{target}#{hash}"),
    };
    Some(Harness {
        name: name.to_string(),
        label: Some(label),
        hash: hash.to_string(),
    })
}

/// One `running N tests` … `test result:` block.
#[derive(Debug, Default)]
struct Report {
    announced: u64,
    passed: u64,
    failed: u64,
    ignored: u64,
    /// Past the result lines, inside captured test output.
    in_output: bool,
    /// Some line in the report contradicts the counts it closed with.
    inconsistent: bool,
    finished: bool,
    doctests: bool,
    other_tests: bool,
}

impl Report {
    fn named(&self) -> u64 {
        self.passed + self.failed + self.ignored
    }
}

/// How a line that looks like a libtest result belongs to its report.
pub(super) enum Owner {
    /// Text with no report header at all: judged without one.
    NoReports,
    Report(usize),
    /// Printed by a test, or after its report closed.
    Printed,
}

#[derive(Debug, Default)]
pub(super) struct Reports {
    pub starts: Vec<Harness>,
    reports: Vec<Report>,
    stray: bool,
    /// Every rerun hint Cargo printed names its package (`-p x`), or none.
    hints: (u64, u64),
}

impl Reports {
    fn open(&mut self) -> Option<&mut Report> {
        self.reports.last_mut().filter(|report| !report.finished)
    }

    /// `running 3 tests` opens a report unless a test printed it.
    pub(super) fn announce(&mut self, announced: u64) {
        if self.open().is_some_and(|report| report.in_output) {
            return;
        }
        self.reports.push(Report {
            announced,
            ..Report::default()
        });
    }

    /// `failures:` or `successes:` ends the result lines of a report.
    pub(super) fn section(&mut self) {
        if let Some(report) = self.open() {
            report.in_output = true;
        }
    }

    pub(super) fn result(&mut self, name: &str, status: &str) -> Owner {
        if self.reports.is_empty() {
            return Owner::NoReports;
        }
        let index = self.reports.len() - 1;
        let Some(report) = self.open() else {
            self.stray = true;
            return Owner::Printed;
        };
        if report.in_output {
            return Owner::Printed;
        }
        match status {
            "passed" => report.passed += 1,
            "failed" => report.failed += 1,
            _ => report.ignored += 1,
        }
        if is_doctest(name) {
            report.doctests = true;
        } else {
            report.other_tests = true;
        }
        Owner::Report(index)
    }

    /// The closing list of failing tests repeats names a pretty report
    /// already gave; only a quiet report needs it.
    pub(super) fn listed_failure(&mut self) -> Owner {
        if self.reports.is_empty() {
            return Owner::NoReports;
        }
        let index = self.reports.len() - 1;
        match self.open() {
            Some(report) if report.named() < report.announced => Owner::Report(index),
            _ => Owner::Printed,
        }
    }

    /// `test result:` closes the open report. Inside captured output only a
    /// line that accounts for every announced test does; a test may print a
    /// nested report. `true` when the counts belong to a report.
    pub(super) fn close(&mut self, counts: &SummaryCounts, measured: u64) -> bool {
        if self.reports.is_empty() {
            return true;
        }
        let total = counts.passed + counts.failed + counts.skipped + measured;
        let Some(report) = self.open() else {
            self.stray = true;
            return false;
        };
        if report.in_output && total != report.announced {
            return false;
        }
        report.finished = true;
        report.inconsistent = total != report.announced
            || report.named() > 0
                && (report.passed != counts.passed
                    || report.failed != counts.failed
                    || report.ignored != counts.skipped);
        true
    }

    /// `error: test failed, to rerun pass `-p x --test it``, or an entry of
    /// the `--no-fail-fast` list.
    pub(super) fn rerun_hint(&mut self, line: &str) {
        let target = line
            .strip_prefix("error: test failed, to rerun pass `")
            .or_else(|| line.strip_prefix("error: doctest failed, to rerun pass `"))
            .or_else(|| line.strip_prefix('`'))
            .and_then(|rest| rest.strip_suffix('`'));
        match target {
            Some(target) if target.starts_with("-p ") => self.hints.0 += 1,
            Some(target) if target.starts_with("--") => self.hints.1 += 1,
            _ => {}
        }
    }

    /// Cargo leaves `-p` out of its rerun hints only when the invocation
    /// selected one package, so `tests/it.rs` names one binary.
    pub(super) fn one_package(&self) -> bool {
        self.hints.0 == 0 && self.hints.1 > 0
    }

    pub(super) fn any(&self) -> bool {
        !self.reports.is_empty()
    }

    pub(super) fn finished(&self) -> usize {
        self.reports.iter().filter(|report| report.finished).count()
    }

    pub(super) fn len(&self) -> usize {
        self.reports.len()
    }

    /// Reports whose tests are counted but not named (`cargo test -q`).
    pub(super) fn names_every_test(&self) -> bool {
        self.reports
            .iter()
            .all(|report| report.named() == report.announced)
    }

    /// Binaries whose report opened and never closed, by Cargo's name for
    /// them; only when every start has exactly one report to pair with.
    pub(super) fn unfinished(&self) -> Vec<String> {
        if self.starts.len() != self.reports.len() {
            return Vec::new();
        }
        self.starts
            .iter()
            .zip(&self.reports)
            .filter(|(_, report)| !report.finished)
            .map(|(start, _)| start.name.clone())
            .collect()
    }

    /// The label behind each report. `None` when the starts and the reports do
    /// not pair up. Cargo runs every binary first, one report each, then the
    /// doctests, which print one or more reports per crate (edition 2024).
    pub(super) fn owners(&self) -> Option<Vec<Option<String>>> {
        let is_doc = |start: &Harness| start.label.is_none();
        let binaries = self.starts.iter().filter(|start| !is_doc(start)).count();
        if self.starts.is_empty()
            || self.reports.len() < self.starts.len()
            || self.starts[..binaries].iter().any(is_doc)
        {
            return None;
        }
        let (binary_reports, doc_reports) = self.reports.split_at(binaries);
        if binaries == self.starts.len() && !doc_reports.is_empty()
            || binary_reports.iter().any(|report| report.doctests)
            || doc_reports.iter().any(|report| report.other_tests)
        {
            return None;
        }
        // Before Cargo 1.100, crates of one name in two packages differ only by
        // their hash.
        let shared = |label: &str| {
            let starts = self.starts[..binaries].iter();
            starts
                .filter(|start| start.label.as_deref() == Some(label))
                .count()
                > 1
        };
        let mut labels = self.starts[..binaries]
            .iter()
            .map(|start| match &start.label {
                Some(label) if !label.contains('#') && shared(label) => {
                    Some(format!("{label}#{}", start.hash))
                }
                label => label.clone(),
            })
            .collect::<Vec<_>>();
        labels.resize(self.reports.len(), None);
        Some(labels)
    }

    /// Why this run's results cannot be trusted to name what ran, if so.
    pub(super) fn gap(&self) -> Option<&'static str> {
        if self.reports.iter().any(|report| !report.finished)
            || self.starts.len() > self.reports.len()
        {
            return Some(
                "a Cargo test binary started but never finished a libtest report (it exited, crashed, or uses its own harness), so its tests are unproven",
            );
        }
        if !self.starts.is_empty() && self.owners().is_none() {
            return Some(
                "Cargo's test binaries and their reports do not pair up, so results cannot be tied to a binary",
            );
        }
        if self.stray || self.reports.iter().any(|report| report.inconsistent) {
            return Some(
                "Cargo test output names other results than its summaries count; a test may have printed lines that look like results",
            );
        }
        None
    }
}

/// `src/lib.rs - add (line 3)`: rustdoc names tests after their source.
fn is_doctest(name: &str) -> bool {
    name.split_once(" (line ").is_some_and(|(path, _)| {
        path.contains(" - ") || path.contains(".rs") || path.contains(".md")
    })
}

/// Options after `--` that let tests write to libtest's own stdout, where a
/// printed `test x ... ok` reads like a result.
pub(super) fn uncaptured(args: &[String]) -> bool {
    args.iter()
        .skip_while(|arg| *arg != "--")
        .any(|arg| arg == "--nocapture" || arg == "--no-capture")
}

/// Options that hide Cargo's `Running …` lines or choose another format, so
/// named tests without any start cannot be tied to a binary.
pub(super) fn hides_binaries(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(arg.as_str(), "-q" | "--quiet" | "--format") || arg.starts_with("--format=")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(line: &str) -> Option<String> {
        harness_start(line).and_then(|harness| harness.label)
    }

    #[test]
    fn starts_name_their_package_or_keep_the_build_hash() {
        for (line, expected) in [
            // Cargo 1.100: the package is part of the binary's path.
            (
                "Running unittests src/lib.rs (target/debug/build/x/008ecedd796cc80d/out/x-008ecedd796cc80d)",
                "x",
            ),
            (
                "Running unittests src/main.rs (target/debug/build/x/008ecedd796cc80d/out/tool-008ecedd796cc80d)",
                "x src/main.rs",
            ),
            (
                "Running tests/it.rs (target/debug/build/x/68164772c20e650b/out/it-68164772c20e650b)",
                "x tests/it.rs",
            ),
            // Earlier versions name only the binary.
            (
                "Running unittests src/lib.rs (/repo/target/debug/deps/calc-c95c9318fb9349a4)",
                "calc",
            ),
            (
                "Running tests/it.rs (/repo/target/debug/deps/it-c95c9318fb9349a4)",
                "tests/it.rs#c95c9318",
            ),
        ] {
            assert_eq!(label(line).as_deref(), Some(expected), "{line}");
        }
        assert!(harness_start("Doc-tests calc").unwrap().label.is_none());
        assert!(harness_start("Running `target/debug/calc`").is_none());
        assert!(harness_start("Doc-tests").is_none());
        assert!(harness_start("Compiling calc v0.1.0").is_none());
    }

    #[test]
    fn a_report_printed_by_a_test_does_not_pass_for_a_binary() {
        let counts = |passed| SummaryCounts {
            passed,
            ..SummaryCounts::default()
        };
        let mut reports = Reports::default();
        reports.starts.extend(harness_start(
            "Running tests/it.rs (target/debug/deps/it-c95c9318fb9349a4)",
        ));
        reports.announce(1);
        assert!(matches!(reports.result("a", "passed"), Owner::Report(0)));
        reports.section();
        // A nested report inside the captured output of `a`.
        reports.announce(3);
        assert!(matches!(reports.result("b", "passed"), Owner::Printed));
        assert!(!reports.close(&counts(3), 0));
        assert!(reports.close(&counts(1), 0));
        assert_eq!(reports.gap(), None);
        // Anything after the report closed was not the runner's.
        assert!(matches!(reports.result("c", "passed"), Owner::Printed));
        assert!(reports.gap().is_some());
    }
}
