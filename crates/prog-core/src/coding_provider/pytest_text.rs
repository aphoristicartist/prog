//! pytest's terminal report: whole node ids with their own status.
//!
//! A parameter puts any text into an id (`test_p[a failed b]`), a skip prints
//! its reason after the status, and captured output can look like a result.
//! So a line counts only where pytest prints results, and only when a status
//! word stands where pytest puts it: after the id (`-v`), before it (`-v`
//! under pytest-xdist), or first on a line of the short summary.

use std::collections::BTreeSet;

use super::{InputLine, MAX_PROVIDER_TESTS, NormalizedTest, bounded_text};

/// Titles that end the result lines. What follows is tracebacks, captured
/// output, and plugin reports, up to the last short summary.
const SECTIONS: &[&str] = &[
    "ERRORS",
    "FAILURES",
    "PASSES",
    "XFAILURES",
    "XPASSES",
    "warnings summary",
    SHORT_SUMMARY,
];
const SHORT_SUMMARY: &str = "short test summary info";

/// `(word, status)`; only these three print a reason after the word.
const REASONED: &[(&str, &str)] = &[
    ("SKIPPED", "skipped"),
    ("XFAIL", "xfailed"),
    ("XPASS", "xpassed"),
];
const PLAIN: &[(&str, &str)] = &[
    ("PASSED", "passed"),
    ("FAILED", "failed"),
    ("ERROR", "error"),
    ("RERUN", RERUN),
    ("RETRY", RERUN),
];
/// An attempt that pytest-rerunfailures or pytest-retry repeated.
const RERUN: &str = "rerun";

#[derive(Default)]
pub(super) struct PytestText {
    pub tests: Vec<NormalizedTest>,
    /// Failures the summary counts beyond one per test: failed subtests of
    /// one test, or a test that failed and then failed its teardown.
    pub repeated_failures: u64,
    /// Results the summary counts beyond one per test: each failed subtest and
    /// each failed teardown comes on top of the test's own result.
    pub repeated_results: u64,
    /// Some test needed more than one attempt.
    pub retried: bool,
    pub bound_hit: bool,
}

pub(super) fn parse(lines: &[InputLine<'_>]) -> PytestText {
    let title = |line: &InputLine<'_>| section(line.text);
    let results_end = |stream: &str| {
        lines
            .iter()
            .position(|line| line.stream == stream && title(line).is_some())
            .unwrap_or(lines.len())
    };
    let ends = [
        ("stdout", results_end("stdout")),
        ("stderr", results_end("stderr")),
    ];
    let summary = lines
        .iter()
        .rposition(|line| title(line) == Some(SHORT_SUMMARY));
    let uncollected = lines
        .iter()
        .filter_map(|line| collection_error(line.text))
        .collect::<BTreeSet<_>>();
    let mut parsed = PytestText::default();
    let mut named = Names::default();
    let mut retried = BTreeSet::new();
    let mut failures = 0u64;
    let mut failed = BTreeSet::new();
    let (mut teardowns, mut errors) = (0u64, 0u64);
    for (index, line) in lines.iter().enumerate() {
        let text = line.text.trim();
        parsed.retried |= text.contains(" runs remaining out of ");
        if text.starts_with('_') && text.contains("_ ERROR at teardown of ") {
            teardowns += 1;
        }
        let in_results = ends
            .iter()
            .any(|(stream, end)| *stream == line.stream && index < *end);
        let in_summary = match summary {
            Some(summary) => index > summary,
            None => in_results,
        };
        let result = in_results
            .then(|| verbose_result(text).or_else(|| xdist_result(text)))
            .flatten();
        let (id, status, message) = if let Some((id, status)) = result {
            named.insert(id);
            (id, status, None)
        } else if in_summary
            && let Some((id, status, message)) =
                summary_result(text, &named).or_else(|| uncollected_file(text, &uncollected))
        {
            if matches!(status, "failed" | "error") {
                failures += 1;
                failed.insert(id);
                errors += u64::from(status == "error");
                parsed.repeated_results += u64::from(text.starts_with("SUBFAILED"));
            }
            (id, status, message)
        } else {
            continue;
        };
        if status == RERUN {
            parsed.retried = true;
            retried.insert(id);
            continue;
        }
        if parsed.tests.len() >= MAX_PROVIDER_TESTS {
            parsed.bound_hit = true;
            continue;
        }
        parsed.tests.push(NormalizedTest {
            node_id: bounded_text(id),
            harness: None,
            status: status.to_string(),
            message: message.map(bounded_text),
            evidence_stream: line.stream,
            evidence_line: Some(line.number.try_into().unwrap_or(u64::MAX)),
            report_pointer: None,
        });
    }
    for test in &mut parsed.tests {
        if test.status == "passed" && retried.contains(test.node_id.as_str()) {
            test.status = "flaky".to_string();
            test.message = Some("flaky: passed only on a rerun".to_string());
        }
    }
    parsed.repeated_failures = failures - failed.len() as u64;
    parsed.repeated_results += teardowns.min(errors);
    parsed
}

/// `=== FAILURES ===` and the other titles in [`SECTIONS`].
fn section(line: &str) -> Option<&'static str> {
    let title = line.trim().strip_prefix("==")?.trim_matches('=').trim();
    SECTIONS
        .iter()
        .copied()
        .find(|section| title == *section || title.strip_suffix(" (final)") == Some(*section))
}

/// `___ ERROR collecting tests/test_b.py ___`: the file could not be imported.
fn collection_error(line: &str) -> Option<&str> {
    let title = line.trim().strip_prefix("__")?.trim_matches('_').trim();
    title
        .strip_prefix("ERROR collecting ")
        .filter(|file| file.ends_with(".py"))
}

/// `ERROR tests/test_b.py - ImportError…` for one of those files.
fn uncollected_file<'a>(
    line: &'a str,
    uncollected: &BTreeSet<&str>,
) -> Option<(&'a str, &'static str, Option<&'a str>)> {
    let rest = line.strip_prefix("ERROR ")?;
    uncollected.iter().find_map(|file| {
        let after = rest.strip_prefix(file)?;
        let message = after.strip_prefix(" - ");
        (after.is_empty() || message.is_some()).then_some((&rest[..file.len()], "error", message))
    })
}

/// `path/test_a.py::test_p[any text]`: only a parameter may hold spaces after
/// the file.
fn is_node_id(id: &str) -> bool {
    NodeIds::new(id).is_some_and(|ids| ids.end_at(id.len()))
}

/// Which beginnings of a line are node ids, without reading it again for each.
struct NodeIds<'a> {
    line: &'a str,
    /// Where the test's name starts, and its first `[` and whitespace.
    name: usize,
    bracket: usize,
    space: usize,
}

impl<'a> NodeIds<'a> {
    fn new(line: &'a str) -> Option<Self> {
        let name = line.find(".py::")? + ".py::".len();
        let find = |at: Option<usize>| at.map_or(line.len(), |at| name + at);
        Some(Self {
            line,
            name,
            bracket: find(line[name..].find('[')),
            space: find(line[name..].find(char::is_whitespace)),
        })
    }

    fn end_at(&self, end: usize) -> bool {
        end > self.name
            && if self.bracket < end {
                self.bracket <= self.space && self.line[..end].ends_with(']')
            } else {
                self.space >= end
            }
    }
}

/// `id STATUS [ 50%]` or `id SKIPPED (reason) [ 50%]`.
fn verbose_result(line: &str) -> Option<(&str, &'static str)> {
    let line = without_progress(line);
    for (word, status) in PLAIN.iter().chain(REASONED) {
        if let Some(id) = line.strip_suffix(word).and_then(|id| id.strip_suffix(' '))
            && is_node_id(id.trim_end())
        {
            return Some((id.trim_end(), status));
        }
    }
    let ids = NodeIds::new(line);
    if line.ends_with(')') {
        for (word, status) in REASONED {
            let marker = format!(" {word} (");
            if let Some(ids) = &ids
                && let Some(id) = line
                    .match_indices(&marker)
                    .map(|(at, _)| line[..at].trim_end())
                    .find(|id| ids.end_at(id.len()))
            {
                return Some((id, status));
            }
        }
    }
    // `id SUBFAILED[message] (i=1)`: a failed subtest fails its test.
    line.match_indices(" SUBFAILED")
        .map(|(at, word)| (line[..at].trim_end(), &line[at + word.len()..]))
        .find(|(id, rest)| {
            ids.as_ref().is_some_and(|ids| ids.end_at(id.len()))
                && (rest.is_empty() || rest.starts_with(['[', '(', ' ']))
        })
        .map(|(id, _)| (id, "failed"))
}

/// pytest-xdist: `[gw0] [ 50%] PASSED id`.
fn xdist_result(line: &str) -> Option<(&str, &'static str)> {
    let (_, rest) = line.strip_prefix("[gw")?.split_once("] ")?;
    let rest = match rest.strip_prefix('[') {
        Some(progress) => progress.split_once("] ")?.1,
        None => rest,
    };
    let (word, id) = rest.split_once(' ')?;
    let id = id.trim();
    PLAIN
        .iter()
        .chain(REASONED)
        .find(|(known, _)| *known == word)
        .filter(|_| is_node_id(id))
        .map(|(_, status)| (id, *status))
}

/// The progress column of each `console_output_style`: `[ 50%]`, `[1/2]`,
/// or a duration such as `91.87us`.
fn without_progress(line: &str) -> &str {
    let line = line.trim_end();
    if let Some((rest, progress)) = line.rsplit_once(" [")
        && let Some(progress) = progress.strip_suffix(']')
        && !progress.is_empty()
        && progress
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, ' ' | '%' | '/'))
    {
        return rest.trim_end();
    }
    if let Some((rest, time)) = line.rsplit_once(' ')
        && time.starts_with(|ch: char| ch.is_ascii_digit())
        && time.ends_with(['s', 'm', 'h'])
    {
        return rest.trim_end();
    }
    line
}

/// The ids of the result lines.
#[derive(Default)]
struct Names<'a> {
    ids: BTreeSet<&'a str>,
    /// Comparing names is not for free when one line has many readings.
    lengths: BTreeSet<usize>,
}

impl<'a> Names<'a> {
    fn insert(&mut self, id: &'a str) {
        self.ids.insert(id);
        self.lengths.insert(id.len());
    }

    fn contain(&self, id: &str) -> bool {
        self.lengths.contains(&id.len()) && self.ids.contains(id)
    }
}

/// A line of the short summary: `FAILED id - message`. When the message or a
/// parameter holds ` - `, a name from the result lines decides; otherwise the
/// longest reading does, which then matches no other test.
fn summary_result<'a>(
    line: &'a str,
    named: &Names<'a>,
) -> Option<(&'a str, &'static str, Option<&'a str>)> {
    let (rest, status) = PLAIN
        .iter()
        .chain(REASONED)
        .find_map(|(word, status)| {
            let rest = line.strip_prefix(word)?.strip_prefix(' ')?;
            Some((rest, *status))
        })
        .or_else(|| {
            let rest = line.strip_prefix("SUBFAILED")?;
            let file = rest.find(".py::")?;
            let start = rest[..file].rfind(' ')? + 1;
            Some((&rest[start..], "failed"))
        })?;
    let ids = NodeIds::new(rest)?;
    let readings = rest
        .match_indices(" - ")
        .map(|(at, _)| at)
        .chain([rest.len()])
        .filter(|at| ids.end_at(*at))
        .collect::<Vec<_>>();
    let end = readings
        .iter()
        .rev()
        .find(|at| named.contain(&rest[..**at]))
        .or_else(|| readings.last())
        .copied()?;
    let message = rest[end..].strip_prefix(" - ");
    Some((&rest[..end], status, message))
}

/// Options that let tests write to pytest's own stdout.
pub(super) fn uncaptured(args: &[String]) -> bool {
    args.iter().enumerate().any(|(index, arg)| {
        if let Some(mode) = arg.strip_prefix("--capture=") {
            return matches!(mode, "no" | "tee-sys");
        }
        if arg == "--capture" {
            return args
                .get(index + 1)
                .is_some_and(|mode| matches!(mode.as_str(), "no" | "tee-sys"));
        }
        // `-vs`: a cluster of flags, up to the first one that takes a value.
        arg.strip_prefix('-')
            .filter(|flags| !flags.starts_with('-'))
            .is_some_and(|flags| {
                flags
                    .chars()
                    .take_while(|flag| matches!(flag, 'v' | 'q' | 'x' | 'l' | 's' | 'h' | 'V'))
                    .any(|flag| flag == 's')
            })
    })
}

/// `--reruns 3` (pytest-rerunfailures) or `--retries 3` (pytest-retry). A
/// JSON report keeps only the last attempt, so only the argv shows it.
pub(super) fn retries_requested(args: &[String]) -> bool {
    args.iter().enumerate().any(|(index, arg)| {
        ["--reruns", "--retries"].iter().any(|option| {
            let count = if arg == option {
                args.get(index + 1).map(String::as_str)
            } else {
                arg.strip_prefix(option)
                    .and_then(|rest| rest.strip_prefix('='))
            };
            count.is_some_and(|count| count != "0")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<InputLine<'_>> {
        text.lines()
            .enumerate()
            .map(|(index, text)| InputLine {
                stream: "stdout",
                number: index + 1,
                text,
            })
            .collect()
    }

    fn results(text: &str) -> Vec<(String, String)> {
        parse(&lines(text))
            .tests
            .into_iter()
            .map(|test| (test.node_id, test.status))
            .collect()
    }

    #[test]
    fn a_file_that_cannot_be_imported_is_an_error_of_its_own() {
        let header = "_______ ERROR collecting tests/test_b.py _______\nE   ImportError\n=== short test summary info ===\n";
        for (summary, expected) in [
            ("ERROR tests/test_b.py", true),
            ("ERROR tests/test_b.py - ImportError while importing", true),
            ("ERROR tests/test_c.py", false),
            ("ERROR tests/test_b.py is broken", false),
        ] {
            let found = results(&format!("{header}{summary}\n"));
            let wanted = [("tests/test_b.py".to_string(), "error".to_string())];
            assert_eq!(found == wanted, expected, "{summary}: {found:?}");
        }
        // Without the traceback's title it is just a printed line.
        assert!(results("=== short test summary info ===\nERROR tests/test_b.py\n").is_empty());
    }

    #[test]
    fn result_lines_are_read_whole() {
        for (line, expected) in [
            (
                "t/a.py::p[hello world] PASSED      [  9%]",
                ("t/a.py::p[hello world]", "passed"),
            ),
            (
                "t/a.py::p[a failed b] FAILED       [1/12]",
                ("t/a.py::p[a failed b]", "failed"),
            ),
            (
                "my tests/a.py::p PASSED         91.87us",
                ("my tests/a.py::p", "passed"),
            ),
            (
                "t/a.py::p[x PASSED] FAILED",
                ("t/a.py::p[x PASSED]", "failed"),
            ),
            (
                "t/a.py::p[[ 50%]] ERROR [ 50%]",
                ("t/a.py::p[[ 50%]]", "error"),
            ),
            (
                "t/a.py::s SKIPPED (see t/a.py::p PASSED (b))   [ 54%]",
                ("t/a.py::s", "skipped"),
            ),
            (
                "t/a.py::x XFAIL (known FAILED thing)",
                ("t/a.py::x", "xfailed"),
            ),
            (
                "t/a.py::s SUBFAILED[custom] (i=1)   [ 33%]",
                ("t/a.py::s", "failed"),
            ),
            (
                "[gw0] [  9%] PASSED t/a.py::p[x - y] ",
                ("t/a.py::p[x - y]", "passed"),
            ),
            ("[gw11] [100%] ERROR t/a.py::p", ("t/a.py::p", "error")),
        ] {
            assert_eq!(
                results(line),
                vec![(expected.0.to_string(), expected.1.to_string())],
                "{line}"
            );
        }
        for line in [
            "t/a.py::p[x PASSED] ",
            "t/a.py::s SUBPASSED[custom] (i=0)   [ 33%]",
            "t/a.py::a t/a.py::b PASSED",
            "PASSED",
            "[gw0] node down: Not properly terminated",
        ] {
            assert!(results(line).is_empty(), "{line}");
        }
    }

    #[test]
    fn short_summary_ids_keep_dashes_and_captured_output_is_ignored() {
        let text = "t/a.py::p[x] - y] FAILED [ 50%]\n==== FAILURES ====\nt/a.py::fake PASSED\nFAILED t/a.py::fake2 - no\n==== short test summary info ====\nFAILED t/a.py::p[x] - y] - assert [1] - 2\nFAILED t/a.py::q[x - y] - boom\n==== 2 failed in 0.1s ====";
        assert_eq!(
            results(text),
            [
                ("t/a.py::p[x] - y]", "failed"),
                ("t/a.py::p[x] - y]", "failed"),
                ("t/a.py::q[x - y]", "failed"),
            ]
            .map(|(id, status)| (id.to_string(), status.to_string()))
        );
    }

    #[test]
    fn a_failure_reported_twice_is_one_failing_test() {
        let parsed = parse(&lines(
            "==== short test summary info ====\nSUBFAILED(i=1) t/a.py::u - 1 != 0\nSUBFAILED[m] (i=2) t/a.py::u - 2 != 0\nFAILED t/a.py::v - x\nERROR t/a.py::v - y",
        ));
        assert_eq!((parsed.repeated_failures, parsed.repeated_results), (2, 2));
        // `v` passed, then its teardown failed: two results, one test.
        let parsed = parse(&lines(
            "t/a.py::v PASSED [100%]\nt/a.py::v ERROR [100%]\n==== ERRORS ====\n____ ERROR at teardown of v ____\n==== short test summary info ====\nERROR t/a.py::v - y",
        ));
        assert_eq!((parsed.repeated_failures, parsed.repeated_results), (0, 1));
    }

    #[test]
    fn capture_and_retry_options_are_recognized() {
        let args = |line: &str| line.split(' ').map(str::to_string).collect::<Vec<_>>();
        for line in ["-s", "-vs", "-xvs", "--capture=no", "--capture tee-sys"] {
            assert!(uncaptured(&args(line)), "{line}");
        }
        for line in [
            "-v",
            "-rs",
            "-k tests",
            "-psomething",
            "--capture=fd",
            "--strict",
        ] {
            assert!(!uncaptured(&args(line)), "{line}");
        }
        assert!(retries_requested(&args("-v --reruns 2")));
        assert!(retries_requested(&args("--retries=1")));
        assert!(!retries_requested(&args("--reruns 0 --reruns-delay 5")));
    }
}
