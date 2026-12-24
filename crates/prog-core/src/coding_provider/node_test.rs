//! Node's own test runner, `node --test`: the spec reporter (the default on
//! any stdout since Node 23) and TAP (the default without a terminal before).
//!
//! Neither names the file of a passing test, so an id is the test's title
//! below its suites (`suite > adds`), and a title several tests share says how
//! many there are. Node prints a test's own output between its results, so a
//! run counts only when the results listed are exactly the ones its summary
//! counts.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::verification::Completion;
use super::{
    CodingProviderResult, FAILED_SOURCES, InputLine, MAX_PROVIDER_TESTS, NormalizedTest, REPEATED,
    UNPROVEN_RUN, UNRELIABLE_RESULTS, bounded_text, provider_result, repeated_title,
};
use crate::SelectionCoverage;

pub(super) const SKIPPED: &str = "node --test skipped some tests or marked them todo, so this run alone does not prove the suite passed; to prove a fix, rerun skipping the same tests";
const MISMATCH: &str = "the results do not match Node's own summary, so a test may have printed lines that read like results; `--test-reporter=tap` keeps them apart";
const PRINTED_FAILURE: &str = "a line reads like a failed test, but Node counts no failure";
const RERUN_FAILURES: &str = "with --test-rerun-failures Node reports earlier passes without running those tests; rerun without it to prove a fix";

const SEVERAL_RUNS: &str = "`node --test` ran more than once here, so capture each run by itself";
const UNREADABLE_SCRIPT: &str =
    "the package script's shell syntax can hide an exit code or a filter, so its runs prove no fix";

/// Titles deeper than this are no test suite.
const MAX_DEPTH: usize = 64;

/// Node options before `--test` that take the next argument as their value.
const VALUE_OPTIONS: &[&str] = &[
    "-r",
    "--require",
    "--import",
    "--loader",
    "--experimental-loader",
    "-C",
    "--conditions",
    "--env-file",
    "--env-file-if-exists",
    "--test-concurrency",
    "--test-global-setup",
    "--test-isolation",
    "--experimental-test-isolation",
    "--test-name-pattern",
    "--test-random-seed",
    "--test-reporter",
    "--test-reporter-destination",
    "--test-rerun-failures",
    "--test-shard",
    "--test-skip-pattern",
    "--test-timeout",
    "--test-tag-filter",
    "--experimental-test-tag-filter",
];

/// Options that run a part of the tests, or stop before the last one.
const FILTERS: &[&str] = &[
    "--test-name-pattern",
    "--test-skip-pattern",
    "--test-only",
    "--test-shard",
    "--test-tag-filter",
    "--experimental-test-tag-filter",
    "--test-force-exit",
    "--watch",
];

/// Whether this is `node [options] --test [options] [files]`. After the first
/// file the arguments belong to a script: `node run.js --test` is not a test
/// run.
pub(crate) fn is_test_run(program: &str, args: &[String]) -> bool {
    if !matches!(program, "node" | "nodejs") {
        return false;
    }
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--test" {
            return true;
        }
        if !arg.starts_with('-') || matches!(arg.as_str(), "-" | "--") {
            return false;
        }
        index += if VALUE_OPTIONS.contains(&arg.as_str()) {
            2
        } else {
            1
        };
    }
    false
}

/// How `node --test` was started.
pub(super) enum Launch<'a> {
    /// The arguments after `node`.
    Direct(&'a [String]),
    /// By a package script, with the arguments when prog could read them all.
    Script(Option<Vec<String>>),
}

/// The `node --test` of a package script (`npm test`), and the line its output
/// starts at. Package managers print the command they run first: npm as
/// `> node --test` on stdout, pnpm and Bun as `$ node --test` on stderr.
/// `None` without such a line: the script may be anything.
pub(super) fn script_run(lines: &[InputLine<'_>]) -> Option<(Launch<'static>, usize)> {
    let is_tap = |line: &InputLine<'_>| line.text.trim_end() == "TAP version 13";
    let stdout = lines
        .iter()
        .position(|line| line.stream != "stdout")
        .unwrap_or(lines.len());
    // What a test prints is not the package manager's.
    let results = lines[..stdout]
        .iter()
        .position(|line| is_tap(line) || spec_result(line.text.trim()).is_some())
        .unwrap_or(stdout);
    let banner = |line: &InputLine<'_>| {
        let text = line.text.trim_end();
        let command = text
            .strip_prefix("> ")
            .or_else(|| text.strip_prefix("$ "))?;
        match script_steps(command) {
            Some(steps) => script_args(&steps),
            // Its failures are still failures.
            None => names_node_test(command).then_some(None),
        }
        .map(Launch::Script)
    };
    let (launch, start) = lines[..results]
        .iter()
        .enumerate()
        .find_map(|(index, line)| Some((banner(line)?, index + 1)))
        .or_else(|| Some((lines[stdout..].iter().find_map(banner)?, 0)))?;
    // An earlier step of the script may print before the TAP header.
    let start = if lines.get(results).is_some_and(is_tap) {
        results
    } else {
        start
    };
    Some((launch, start))
}

/// The words of a command prog cannot read, each program without its path.
pub(super) fn command_words(command: &str) -> impl Iterator<Item = &str> {
    command
        .split(|ch: char| ch.is_whitespace() || "&|;<>()'\"`".contains(ch))
        .filter_map(|word| word.rsplit('/').next())
}

/// Whether a command prog cannot read has `node` and later `--test` in it.
pub(super) fn names_node_test(command: &str) -> bool {
    let mut words = command_words(command);
    words.any(|word| matches!(word, "node" | "nodejs")) && words.any(|word| word == "--test")
}

/// The words of each step of `tsc && node --test "test/*.js"`. `None` for any
/// other shell syntax: it could hide an exit code or a filter.
pub(super) fn script_steps(command: &str) -> Option<Vec<Vec<String>>> {
    let mut steps = vec![Vec::<String>::new()];
    let mut word = None::<String>;
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(open), _) if ch == open => quote = None,
            (Some('"') | None, '$' | '`' | '\\') => return None,
            (Some(_), _) => word.get_or_insert_default().push(ch),
            (None, '\'' | '"') => {
                quote = Some(ch);
                word.get_or_insert_default();
            }
            (None, '&') if chars.next_if_eq(&'&').is_some() => {
                steps.last_mut()?.extend(word.take());
                steps.push(Vec::new());
            }
            (None, '&' | '|' | ';' | '<' | '>' | '(' | ')' | '#') => return None,
            (None, _) if ch.is_whitespace() => steps.last_mut()?.extend(word.take()),
            (None, _) => word.get_or_insert_default().push(ch),
        }
    }
    if quote.is_some() {
        return None;
    }
    steps.last_mut()?.extend(word);
    Some(steps)
}

/// The arguments of the `node --test` among a script's steps; `Some(None)`
/// when they do not tell which tests ran.
fn script_args(steps: &[Vec<String>]) -> Option<Option<Vec<String>>> {
    let mut runs = steps.iter().filter_map(|step| {
        let assignments = step
            .iter()
            .take_while(|word| {
                *word == "cross-env"
                    || word.split_once('=').is_some_and(|(name, _)| {
                        !name.is_empty()
                            && name
                                .chars()
                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    })
            })
            .count();
        let (before, run) = step.split_at(assignments);
        let program = run.first()?.rsplit('/').next()?;
        is_test_run(program, &run[1..]).then_some((before, &run[1..]))
    });
    let (before, args) = runs.next()?;
    // `NODE_OPTIONS=--test-only` selects tests too.
    let hidden = before.iter().any(|word| word.contains("--test"));
    Some((runs.next().is_none() && !hidden).then(|| args.to_vec()))
}

struct Invocation {
    filters: Vec<String>,
    reruns_failures: bool,
    targets: Vec<String>,
}

fn invocation(args: &[String]) -> Invocation {
    let mut parsed = Invocation {
        filters: Vec::new(),
        reruns_failures: false,
        targets: Vec::new(),
    };
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        index += 1;
        if !arg.starts_with('-') {
            parsed.targets.push(bounded_text(arg));
            continue;
        }
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        if FILTERS.contains(&name) {
            parsed.filters.push(name.to_string());
        }
        parsed.reruns_failures |= name == "--test-rerun-failures";
        if VALUE_OPTIONS.contains(&arg.as_str()) {
            index += 1;
        }
    }
    parsed.targets.sort();
    parsed.targets.dedup();
    parsed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Passed,
    Failed,
    Skipped,
    Todo,
    /// `expectFailure`: it passed because it failed.
    Inverted,
}

/// One result line. Children are listed before their parent.
struct Entry {
    /// Its own title, and below its suites and parents.
    name: String,
    title: String,
    outcome: Outcome,
    directive: Option<String>,
    duration: String,
    /// TAP says which results are suites; Node counts them apart from tests.
    suite: Option<bool>,
    /// Failed only because a test inside it did.
    by_child: bool,
    /// Entries below it: the ones since this index.
    first: usize,
    message: Option<String>,
    location: Option<String>,
    stream: &'static str,
    line: usize,
}

#[derive(Default)]
struct Parsed {
    entries: Vec<Entry>,
    /// Entries of each depth that wait for their parent.
    open: Vec<Vec<usize>>,
    totals: BTreeMap<&'static str, Vec<u64>>,
    malformed: bool,
    bound_hit: bool,
}

const TOTALS: &[&str] = &[
    "tests",
    "suites",
    "pass",
    "fail",
    "cancelled",
    "skipped",
    "todo",
];

impl Parsed {
    fn push(&mut self, depth: usize, mut entry: Entry) {
        if depth > MAX_DEPTH {
            self.malformed = true;
            return;
        }
        if self.entries.len() >= MAX_PROVIDER_TESTS {
            self.bound_hit = true;
            return;
        }
        if self.open.len() < depth + 2 {
            self.open.resize_with(depth + 2, Vec::new);
        }
        // A result two levels down has no parent of its own.
        self.malformed |= self.open[depth + 2..].iter().any(|open| !open.is_empty());
        let index = self.entries.len();
        let children = std::mem::take(&mut self.open[depth + 1]);
        entry.first = children
            .first()
            .map_or(index, |child| self.entries[*child].first);
        // A cut title stays cut, and the run then proves nothing.
        let title = bounded_text(&entry.title);
        for below in &mut self.entries[entry.first..] {
            below.title = bounded_text(&format!("{title} > {}", below.title));
        }
        self.entries.push(entry);
        self.open[depth].push(index);
    }

    fn total(&mut self, line: &str) -> bool {
        let Some((name, count)) = line.split_once(' ') else {
            return false;
        };
        let (Some(name), Ok(count)) = (
            TOTALS.iter().find(|total| **total == name),
            count.trim_end().parse(),
        ) else {
            return false;
        };
        self.totals.entry(name).or_default().push(count);
        true
    }

    /// The summary, when each of its lines is there exactly once.
    fn summary(&self) -> Option<Summary> {
        let get = |name: &str| match self.totals.get(name).map(Vec::as_slice) {
            Some([count]) => Some(*count),
            _ => None,
        };
        Some(Summary {
            tests: get("tests")?,
            suites: get("suites")?,
            passed: get("pass")?,
            failed: get("fail")?.saturating_add(get("cancelled")?),
            skipped: get("skipped")?,
            todo: get("todo")?,
        })
    }

    /// Whether the output holds the summary of more than one run.
    fn has_several_summaries(&self) -> bool {
        ["tests", "pass", "fail"]
            .iter()
            .all(|name| self.totals.get(name).is_some_and(|counts| counts.len() > 1))
    }

    fn fails_inside(&self, index: usize) -> bool {
        self.entries[self.entries[index].first..index]
            .iter()
            .any(|entry| entry.outcome == Outcome::Failed)
    }

    /// Whether the entries are exactly the results the summary counts. Node
    /// counts suites, passed or not, only as suites.
    fn accounts_for(&self, summary: &Summary) -> bool {
        let mut suites = 0u64;
        for (outcomes, total) in [
            (&[Outcome::Passed, Outcome::Inverted][..], summary.passed),
            (&[Outcome::Failed][..], summary.failed),
            (&[Outcome::Skipped][..], summary.skipped),
            (&[Outcome::Todo][..], summary.todo),
        ] {
            let of_kind = || {
                self.entries
                    .iter()
                    .filter(|entry| outcomes.contains(&entry.outcome))
            };
            let known_suites = of_kind().filter(|entry| entry.suite == Some(true)).count() as u64;
            let Some(uncounted) = (of_kind().count() as u64).checked_sub(total) else {
                return false;
            };
            if of_kind().any(|entry| entry.suite.is_some()) && uncounted != known_suites {
                return false;
            }
            suites += uncounted;
        }
        suites == summary.suites
            && self.entries.len() as u64 == summary.tests.saturating_add(summary.suites)
    }
}

struct Summary {
    tests: u64,
    suites: u64,
    passed: u64,
    failed: u64,
    skipped: u64,
    todo: u64,
}

/// `✔ adds (0.5ms)`, `﹣ adds (0.5ms) # no database`: symbol, title, duration,
/// directive.
fn spec_result(text: &str) -> Option<(char, &str, &str, Option<&str>)> {
    let mut chars = text.chars();
    let symbol = chars.next().filter(|ch| "✔✖﹣⚠".contains(*ch))?;
    let rest = chars.as_str().strip_prefix(' ')?;
    // A title can hold ` (5ms) # x` too; reading it as a directive only gives
    // the result less credit.
    let (title, duration, directive) = durations(rest).next()?;
    Some((symbol, title, duration, directive))
}

/// Every place a line can end as a result: the text before ` (0.5ms)`, the
/// duration, and the directive after it.
fn durations(text: &str) -> impl Iterator<Item = (&str, &str, Option<&str>)> {
    text.match_indices(" (").filter_map(|(at, open)| {
        let rest = &text[at + open.len()..];
        let digits = rest
            .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
            .filter(|digits| *digits > 0)?;
        let after = rest[digits..].strip_prefix("ms)")?;
        let directive = after.strip_prefix(" # ");
        (after.is_empty() || directive.is_some()).then_some((
            &text[..at],
            &rest[..digits],
            directive,
        ))
    })
}

/// Whether a result starts inside the line, after output without a line break.
fn holds_a_result(line: &str) -> bool {
    durations(line).last().is_some_and(|(before, ..)| {
        ["✔ ", "✖ ", "﹣ ", "⚠ "]
            .iter()
            .any(|symbol| before.contains(symbol))
    })
}

fn parse_spec(lines: &[InputLine<'_>]) -> Parsed {
    let mut parsed = Parsed::default();
    // The closing list repeats each failure with its location and error, but
    // not a parent that failed only through its children.
    let mut details = BTreeMap::<(String, String), (String, Option<String>)>::new();
    let mut listed = false;
    let mut location = None;
    let mut current: Option<(String, String)> = None;
    for line in lines.iter().filter(|line| line.stream == "stdout") {
        let text = line.text.trim_end();
        if listed {
            if let Some(at) = text.strip_prefix("test at ") {
                location = Some(at.to_string());
                current = None;
            } else if let (Some(at), Some((_, title, duration, _))) = (&location, spec_result(text))
            {
                let key = (title.to_string(), duration.to_string());
                details.insert(key.clone(), (at.clone(), None));
                location = None;
                current = Some(key);
            } else if let Some(key) = &current
                && let Some((_, message)) = details.get_mut(key)
            {
                extend_message(message, text);
            }
            continue;
        }
        if text == "✖ failing tests:" {
            listed = true;
            continue;
        }
        if text
            .strip_prefix("ℹ ")
            .is_some_and(|text| parsed.total(text))
        {
            continue;
        }
        let trimmed = text.trim_start_matches(' ');
        let indent = text.len() - trimmed.len();
        let Some((symbol, title, duration, directive)) = spec_result(trimmed) else {
            // Output without a line break moves the next result into its line.
            parsed.malformed |=
                !trimmed.starts_with(['✔', '✖', '﹣', '⚠', '▶', 'ℹ']) && holds_a_result(trimmed);
            continue;
        };
        if !parsed.totals.is_empty() || !indent.is_multiple_of(2) {
            parsed.malformed = true;
            continue;
        }
        let outcome = match (symbol, directive) {
            ('﹣', _) => Outcome::Skipped,
            ('✔', None) => Outcome::Passed,
            ('✔', Some("EXPECTED FAILURE")) => Outcome::Inverted,
            ('✖', None | Some("EXPECTED FAILURE")) => Outcome::Failed,
            _ => Outcome::Todo,
        };
        parsed.push(
            indent / 2,
            Entry {
                name: title.to_string(),
                title: title.to_string(),
                outcome,
                directive: directive.map(ToOwned::to_owned),
                duration: duration.to_string(),
                suite: None,
                by_child: false,
                first: 0,
                message: None,
                location: None,
                stream: line.stream,
                line: line.number,
            },
        );
    }
    for index in 0..parsed.entries.len() {
        if parsed.entries[index].outcome != Outcome::Failed {
            continue;
        }
        let fails_inside = parsed.fails_inside(index);
        let entry = &mut parsed.entries[index];
        match details.remove(&(entry.name.clone(), entry.duration.clone())) {
            Some((location, message)) => {
                entry.location = Some(location);
                entry.message = message;
            }
            None => entry.by_child = fails_inside,
        }
    }
    parsed
}

/// The first line of an error, with the second when the first introduces it:
/// `Expected values to be strictly equal: 1 !== 2`.
fn extend_message(message: &mut Option<String>, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    match message {
        None => *message = Some(bounded_text(text.trim_matches('\''))),
        Some(known) if known.ends_with(':') => {
            *known = bounded_text(&format!("{known} {text}"));
        }
        Some(_) => {}
    }
}

/// `ok 1 - adds # SKIP why`, with `#` and `\` in the title escaped.
fn tap_result(text: &str) -> Option<(bool, String, Option<&str>)> {
    let (ok, rest) = match text.strip_prefix("not ok ") {
        Some(rest) => (false, rest),
        None => (true, text.strip_prefix("ok ")?),
    };
    let (number, rest) = rest.split_once(" - ")?;
    number.parse::<u64>().ok()?;
    let directive = rest
        .match_indices(" # ")
        .map(|(at, _)| at)
        .find(|at| !rest[..*at].ends_with('\\'));
    let (title, directive) = match directive {
        Some(at) => (&rest[..at], Some(&rest[at + 3..])),
        None => (rest, None),
    };
    let mut plain = String::with_capacity(title.len());
    let mut chars = title.chars().peekable();
    while let Some(ch) = chars.next() {
        match (ch, chars.peek()) {
            ('\\', Some(next @ ('\\' | '#'))) => {
                plain.push(*next);
                chars.next();
            }
            _ => plain.push(ch),
        }
    }
    Some((ok, plain, directive))
}

fn parse_tap(lines: &[InputLine<'_>]) -> Parsed {
    let mut parsed = Parsed::default();
    // The indent of the details block being read, and whether its lines
    // continue an `error: |-` text.
    let mut block: Option<(usize, bool)> = None;
    for line in lines.iter().filter(|line| line.stream == "stdout") {
        let text = line.text.trim_end();
        let trimmed = text.trim_start_matches(' ');
        let indent = text.len() - trimmed.len();
        if let Some((base, in_error)) = &mut block {
            if indent == *base && trimmed == "..." {
                block = None;
                continue;
            }
            let Some(entry) = parsed.entries.last_mut() else {
                continue;
            };
            if indent > *base || trimmed.is_empty() {
                if *in_error {
                    extend_message(&mut entry.message, trimmed);
                }
                continue;
            }
            *in_error = false;
            let Some((key, value)) = trimmed.split_once(": ") else {
                continue;
            };
            let value = value.trim_matches('\'');
            match key {
                "type" => entry.suite = Some(value == "suite"),
                "location" => entry.location = Some(value.to_string()),
                "failureType" => entry.by_child = value == "subtestsFailed",
                "error" if value.starts_with('|') => *in_error = true,
                "error" => extend_message(&mut entry.message, value),
                _ => {}
            }
            continue;
        }
        if trimmed == "---" && indent % 4 == 2 && !parsed.entries.is_empty() {
            block = Some((indent, false));
            continue;
        }
        if text
            .strip_prefix("# ")
            .is_some_and(|text| parsed.total(text))
        {
            continue;
        }
        let Some((ok, title, directive)) = tap_result(trimmed) else {
            continue;
        };
        if !parsed.totals.is_empty() || !indent.is_multiple_of(4) {
            parsed.malformed = true;
            continue;
        }
        let marked = |word: &str| directive.is_some_and(|directive| directive.starts_with(word));
        let outcome = match ok {
            _ if marked("SKIP") => Outcome::Skipped,
            _ if marked("TODO") => Outcome::Todo,
            true if directive.is_some() => Outcome::Inverted,
            true => Outcome::Passed,
            false => Outcome::Failed,
        };
        parsed.push(
            indent / 4,
            Entry {
                name: title.clone(),
                title,
                outcome,
                directive: directive.map(ToOwned::to_owned),
                duration: String::new(),
                // Only suites have a type before Node 22.
                suite: Some(false),
                by_child: false,
                first: 0,
                message: None,
                location: None,
                stream: line.stream,
                line: line.number,
            },
        );
    }
    for index in 0..parsed.entries.len() {
        if parsed.entries[index].by_child && !parsed.fails_inside(index) {
            parsed.malformed = true;
        }
    }
    parsed
}

/// A file Node could not run to its end is listed like a test, by its path.
/// `Some(path)` for such an entry.
fn failed_file(entry: &Entry) -> Option<&str> {
    let file = entry.location.as_deref()?.strip_suffix(":1:1")?;
    let ends_with = |long: &str, short: &str| {
        long.strip_suffix(short)
            .is_some_and(|before| before.is_empty() || before.ends_with('/'))
    };
    (entry.outcome == Outcome::Failed
        && (ends_with(file, &entry.name) || ends_with(&entry.name, file)))
    .then_some(file)
}

pub(super) fn normalize(
    launch: &Launch<'_>,
    lines: &[InputLine<'_>],
    input_bytes: usize,
    bound_hit: bool,
    capture_complete: bool,
    exit_code: Option<i32>,
) -> (CodingProviderResult, Completion) {
    let (args, readable) = match launch {
        Launch::Direct(args) => (*args, true),
        Launch::Script(Some(args)) => (args.as_slice(), true),
        Launch::Script(None) => (&[][..], false),
    };
    let invocation = invocation(args);
    let tap = lines
        .iter()
        .find(|line| line.stream == "stdout" && !line.text.trim().is_empty())
        .is_some_and(|line| line.text.trim_end() == "TAP version 13");
    let mut parsed = if tap {
        parse_tap(lines)
    } else {
        parse_spec(lines)
    };
    parsed.malformed |= parsed.open.iter().skip(1).any(|open| !open.is_empty());
    let summary = parsed.summary();

    // Node knows its own failures, and its exit code agrees.
    let failures_are_printed = readable
        && exit_code == Some(0)
        && summary.as_ref().is_some_and(|summary| summary.failed == 0)
        && parsed
            .entries
            .iter()
            .any(|entry| entry.outcome == Outcome::Failed);

    let mut titles = BTreeMap::<String, usize>::new();
    for entry in &parsed.entries {
        *titles.entry(entry.title.clone()).or_default() += 1;
    }
    let mut tests = Vec::new();
    let mut sources = Vec::new();
    let mut failed_files = 0u64;
    let mut inverted = 0u64;
    for entry in &parsed.entries {
        if failures_are_printed && entry.outcome == Outcome::Failed {
            continue;
        }
        if entry.outcome == Outcome::Failed
            && let Some(location) = &entry.location
        {
            let file = location.rsplitn(3, ':').last().unwrap_or(location);
            sources.push(file.strip_prefix("file://").unwrap_or(file).to_string());
        }
        if failed_file(entry).is_some() {
            failed_files += 1;
            continue;
        }
        if entry.outcome == Outcome::Failed && entry.by_child {
            continue;
        }
        inverted += u64::from(entry.outcome == Outcome::Inverted);
        let status = match entry.outcome {
            Outcome::Passed => "passed",
            Outcome::Failed => "failed",
            Outcome::Skipped | Outcome::Todo => "skipped",
            Outcome::Inverted => "xfailed",
        };
        tests.push(NormalizedTest {
            node_id: bounded_text(&match titles[&entry.title] {
                1 => entry.title.clone(),
                count => repeated_title(&entry.title, count),
            }),
            harness: None,
            status: status.to_string(),
            message: entry.message.clone().or_else(|| {
                (entry.outcome != Outcome::Passed)
                    .then(|| entry.directive.as_deref().map(bounded_text))
                    .flatten()
            }),
            evidence_stream: entry.stream,
            evidence_line: Some(entry.line.try_into().unwrap_or(u64::MAX)),
            report_pointer: None,
        });
    }
    tests.sort();
    sources.sort();
    sources.dedup();
    let named_failures = tests.iter().filter(|test| test.status == "failed").count() as u64;

    let bound_hit = bound_hit || parsed.bound_hit;
    let complete = capture_complete && !bound_hit && !parsed.malformed;
    let selection = SelectionCoverage {
        scopes: if invocation.targets.is_empty() {
            vec!["node_test:all".to_string()]
        } else {
            invocation
                .targets
                .iter()
                .map(|target| format!("node_test:{target}"))
                .collect()
        },
        exhaustive: complete && readable && summary.is_some() && invocation.filters.is_empty(),
        ..SelectionCoverage::default()
    };
    let mut warnings = Vec::new();
    let several_runs = parsed.has_several_summaries();
    if several_runs {
        warnings.push(SEVERAL_RUNS.to_string());
    } else if parsed.malformed {
        warnings.push(MISMATCH.to_string());
    }
    if summary.is_none() && !several_runs {
        warnings.push(
            "node --test printed no single summary; the spec and tap reporters print one"
                .to_string(),
        );
    }
    if !invocation.filters.is_empty() {
        warnings.push(format!(
            "{} can leave tests out; broader absence is unprovable",
            invocation.filters.join(" ")
        ));
    }
    let completion = completion(&parsed, summary.as_ref(), failed_files, exit_code);
    // Node also counts a parent as failed when only a test inside it failed.
    let counts = summary.as_ref().map(|summary| {
        let failed = summary
            .failed
            .saturating_sub(failed_files)
            .max(named_failures);
        let counts = json!({
            "passed": summary.passed.saturating_sub(inverted),
            "failed": failed,
            "error": failed_files,
            "skipped": summary.skipped.saturating_add(summary.todo),
            "xfailed": inverted,
            "xpassed": 0,
            "executed": summary.passed.saturating_add(summary.failed)
        });
        (counts, failed - named_failures)
    });
    let item_count = tests.len();
    let mut normalized = json!({
        "tests": tests,
        "summary_seen": summary.is_some(),
        "counts": counts.as_ref().map(|(counts, _)| counts),
        "filters": invocation.filters,
        "targets": invocation.targets,
    });
    if let Some((_, parents @ 1..)) = counts {
        normalized[REPEATED] = json!({"failures": parents, "results": 0});
    }
    if !sources.is_empty() {
        normalized[FAILED_SOURCES] = json!(sources);
    }
    if invocation.reruns_failures {
        normalized[UNRELIABLE_RESULTS] = Value::from(RERUN_FAILURES);
    }
    if !readable {
        normalized[UNRELIABLE_RESULTS] = Value::from(UNREADABLE_SCRIPT);
    }
    if failures_are_printed {
        normalized[UNPROVEN_RUN] = Value::from(PRINTED_FAILURE);
    }
    if several_runs {
        normalized[UNRELIABLE_RESULTS] = Value::from(SEVERAL_RUNS);
    }
    let result = provider_result(
        "node_test.v1",
        if tap {
            "node_test_tap"
        } else {
            "node_test_spec"
        },
        if summary.is_some() { 0.96 } else { 0.72 },
        complete,
        selection,
        input_bytes,
        lines.len(),
        item_count,
        bound_hit,
        normalized,
        warnings,
    );
    (result, completion)
}

fn completion(
    parsed: &Parsed,
    summary: Option<&Summary>,
    failed_files: u64,
    exit_code: Option<i32>,
) -> Completion {
    let Some(summary) = summary else {
        if parsed.has_several_summaries() {
            return Completion::Unproven(SEVERAL_RUNS);
        }
        return Completion::Unproven("node --test requires one unambiguous completion summary");
    };
    let Some(exit_code) = exit_code else {
        return Completion::Unproven(
            "node --test completion requires an observed process exit code",
        );
    };
    let failed = summary.failed > 0
        || parsed
            .entries
            .iter()
            .any(|entry| entry.outcome == Outcome::Failed);
    if failed && exit_code == 0 && summary.failed > 0 {
        return Completion::Conflicting(
            "node --test lists failures but the process exited successfully",
        );
    }
    if !parsed.accounts_for(summary) || failed && exit_code == 0 {
        return Completion::Conflicting(MISMATCH);
    }
    if !failed && exit_code != 0 {
        return Completion::Unproven("node --test failed although no test did");
    }
    if failed_files > 0 {
        return Completion::Unproven(
            "a test file failed to run to its end, so some of its tests are not listed",
        );
    }
    if summary.passed.saturating_add(summary.failed) == 0 {
        return Completion::Unproven("node --test ran no tests");
    }
    if summary.skipped.saturating_add(summary.todo) > 0
        || parsed
            .entries
            .iter()
            .any(|entry| matches!(entry.outcome, Outcome::Skipped | Outcome::Todo))
    {
        return Completion::Skipped(SKIPPED);
    }
    Completion::Consistent
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding_provider::normalize_coding_output;

    /// `node --test` on two test files and one that cannot be loaded, without
    /// the stack lines: Node 26.12 (spec) and Node 22.24 (TAP).
    const SPEC: &str = r#"running
✔ adds (0.35525ms)
▶ calc
  ✖ subtracts (0.462542ms)
  ✔ prints (0.266709ms)
✖ calc (0.867292ms)
▶ parent
  ✖ child (0.084958ms)
✖ parent (0.610084ms)
﹣ skipped (0.040334ms) # no db
⚠ later (0.039167ms) # TODO
✔ a # b \ c > d (0.043833ms)
✔ adds (0.300167ms)
node:internal/modules/cjs/loader:1607
  throw err;
  ^

Error: Cannot find module './gone'
Require stack:
- /p/test/c.test.js
  code: 'MODULE_NOT_FOUND',
  requireStack: [
    '/p/test/c.test.js'
  ]
}

Node.js v26.12.1
✖ test/c.test.js (59.049333ms)
ℹ tests 10
ℹ suites 1
ℹ pass 4
ℹ fail 4
ℹ cancelled 0
ℹ skipped 1
ℹ todo 1
ℹ duration_ms 76.566

✖ failing tests:

test at test/a.test.js:5:3
✖ subtracts (0.462542ms)
  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:

  2 !== 1

    generatedMessage: true,
    code: 'ERR_ASSERTION',
    actual: 2,
    expected: 1,
    operator: 'strictEqual',
    diff: 'simple'
  }

test at test/a.test.js:9:11
✖ child (0.084958ms)
  Error: boom

test at test/a.test.js:12:1
⚠ later (0.039167ms) # TODO
  Error: later

test at test/c.test.js:1:1
✖ test/c.test.js (59.049333ms)
  'test failed'
"#;
    const TAP: &str = r#"TAP version 13
# running
# Subtest: adds
ok 1 - adds
  ---
  duration_ms: 0.371916
  type: 'test'
  ...
# Subtest: calc
    # Subtest: subtracts
    not ok 1 - subtracts
      ---
      duration_ms: 0.402958
      type: 'test'
      location: '/p/test/a.test.js:5:3'
      failureType: 'testCodeFailure'
      error: |-
        Expected values to be strictly equal:

        2 !== 1

      code: 'ERR_ASSERTION'
      name: 'AssertionError'
      expected: 1
      actual: 2
      operator: 'strictEqual'
      stack: |-
      ...
    # Subtest: prints
    ok 2 - prints
      ---
      duration_ms: 0.312791
      type: 'test'
      ...
    1..2
not ok 2 - calc
  ---
  duration_ms: 0.91075
  type: 'suite'
  location: '/p/test/a.test.js:4:1'
  failureType: 'subtestsFailed'
  error: '1 subtest failed'
  code: 'ERR_TEST_FAILURE'
  ...
# Subtest: parent
    # Subtest: child
    not ok 1 - child
      ---
      duration_ms: 0.050209
      type: 'test'
      location: '/p/test/a.test.js:9:11'
      failureType: 'testCodeFailure'
      error: 'boom'
      code: 'ERR_TEST_FAILURE'
      stack: |-
      ...
    1..1
not ok 3 - parent
  ---
  duration_ms: 0.202083
  type: 'test'
  location: '/p/test/a.test.js:8:1'
  failureType: 'subtestsFailed'
  error: '1 subtest failed'
  code: 'ERR_TEST_FAILURE'
  ...
# Subtest: skipped
ok 4 - skipped # SKIP no db
  ---
  duration_ms: 0.3465
  type: 'test'
  ...
# Subtest: later
not ok 5 - later # TODO
  ---
  duration_ms: 0.118292
  type: 'test'
  location: '/p/test/a.test.js:12:1'
  failureType: 'testCodeFailure'
  error: 'later'
  code: 'ERR_TEST_FAILURE'
  stack: |-
  ...
# Subtest: a \# b \\ c > d
ok 6 - a \# b \\ c > d
  ---
  duration_ms: 0.250291
  type: 'test'
  ...
# Subtest: adds
ok 7 - adds
  ---
  duration_ms: 0.335833
  type: 'test'
  ...
# node:internal/modules/cjs/loader:1433
# Error: Cannot find module './gone'
# Require stack:
# - /p/test/c.test.js
# }
# Node.js v22.24.0
# Subtest: test/c.test.js
not ok 3 - test/c.test.js
  ---
  duration_ms: 26.238458
  type: 'test'
  location: '/p/test/c.test.js:1:1'
  failureType: 'testCodeFailure'
  exitCode: 1
  signal: ~
  error: 'test failed'
  code: 'ERR_TEST_FAILURE'
  ...
1..8
# tests 10
# suites 1
# pass 4
# fail 4
# cancelled 0
# skipped 1
# todo 1
# duration_ms 47.065334
"#;

    fn run_as(argv: &[&str], out: &str, exit_code: i32) -> CodingProviderResult {
        let argv = argv.iter().map(ToString::to_string).collect::<Vec<_>>();
        normalize_coding_output(&argv, out, "", true, Some(exit_code)).unwrap()
    }

    fn run(out: &str, exit_code: i32) -> CodingProviderResult {
        run_as(&["node", "--test"], out, exit_code)
    }

    fn named(result: &CodingProviderResult) -> Vec<(&str, &str)> {
        result.normalized["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|test| {
                (
                    test["node_id"].as_str().unwrap(),
                    test["status"].as_str().unwrap(),
                )
            })
            .collect()
    }

    /// A green spec report of top-level tests.
    fn green(lines: &[&str], counts: [u64; 7]) -> String {
        let mut out = lines.join("\n");
        for (name, count) in TOTALS.iter().zip(counts) {
            out.push_str(&format!("\nℹ {name} {count}"));
        }
        out.push_str("\nℹ duration_ms 12.5\n");
        out
    }

    #[test]
    fn both_reporters_give_the_same_tests() {
        for (out, format) in [(SPEC, "node_test_spec"), (TAP, "node_test_tap")] {
            let result = run(out, 1);
            assert_eq!(result.provider, "node_test.v1");
            assert_eq!(result.input_format, format);
            assert!(result.complete, "{:?}", result.warnings);
            assert!(!result.selection.exhaustive);
            assert_eq!(
                named(&result),
                [
                    ("a # b \\ c > d", "passed"),
                    ("adds [2 tests with this title]", "passed"),
                    ("adds [2 tests with this title]", "passed"),
                    ("calc > prints", "passed"),
                    ("calc > subtracts", "failed"),
                    ("later", "skipped"),
                    ("parent > child", "failed"),
                    ("skipped", "skipped"),
                ],
                "{format}"
            );
            let counts = &result.normalized["counts"];
            assert_eq!(counts["passed"], 4);
            assert_eq!(counts["failed"], 3, "with the parent of a failing test");
            assert_eq!(counts["error"], 1, "the file that cannot be loaded");
            assert_eq!(counts["skipped"], 2);
            assert_eq!(result.normalized[REPEATED]["failures"], 1);
            let messages = result.normalized["tests"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|test| test["status"] == "failed")
                .map(|test| test["message"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert!(messages[0].ends_with("Expected values to be strictly equal: 2 !== 1"));
            assert!(messages[1].ends_with("boom"));
            let sources = result.normalized[FAILED_SOURCES].as_array().unwrap();
            assert!(
                sources
                    .iter()
                    .any(|file| { file.as_str().unwrap().ends_with("test/c.test.js") })
            );
        }
    }

    #[test]
    fn only_a_report_that_matches_its_summary_is_complete() {
        let two = ["✔ adds (0.5ms)", "✔ subtracts (0.5ms)"];
        let consistent = [2, 0, 2, 0, 0, 0, 0];
        let result = run(&green(&two, consistent), 0);
        assert!(result.complete && result.selection.exhaustive);

        for (lines, counts, exit_code) in [
            // A test printed a result line, alone or in place of a real one.
            (vec![two[0], two[1], "✔ printed (1.0ms)"], consistent, 0),
            (
                vec!["✔ printed (1.0ms)", "no newline✔ adds (0.5ms)", two[1]],
                consistent,
                0,
            ),
            // A result is missing, hidden, or counted in another way.
            (vec![two[0]], consistent, 0),
            (vec!["✔ adds (0.5ms) # TODO", two[1]], consistent, 0),
            (vec!["✖ adds (0.5ms)", two[1]], consistent, 0),
            (vec![two[0], two[1]], [2, 1, 2, 0, 0, 0, 0], 0),
            // A child without its parent.
            (vec![two[0], "  ✔ subtracts (0.5ms)"], consistent, 0),
            // The exit code contradicts the list.
            (vec!["✖ adds (0.5ms)", two[1]], [2, 0, 1, 1, 0, 0, 0], 0),
        ] {
            let result = run(&green(&lines, counts), exit_code);
            assert!(!result.complete, "{lines:?} {counts:?}");
            assert!(!result.selection.exhaustive);
        }

        // Readable, but no proof that everything passed.
        for (lines, counts, exit_code) in [
            (vec![two[0], two[1]], consistent, 1),
            (vec![], [0; 7], 0),
            (
                vec![two[0], "﹣ subtracts (0.5ms) # SKIP"],
                [2, 0, 1, 0, 0, 1, 0],
                0,
            ),
            (vec![two[0], "ℹ tests 2", two[1]], consistent, 0),
        ] {
            let result = run(&green(&lines, counts), exit_code);
            assert!(!result.selection.exhaustive, "{lines:?} {counts:?}");
        }
        let cut = green(&two, consistent).replace("ℹ todo 0", "");
        assert!(!run(&cut, 0).selection.exhaustive);
    }

    #[test]
    fn a_pass_that_node_was_told_to_expect_is_no_pass() {
        for (line, counts, status) in [
            (
                "✔ adds (0.5ms) # EXPECTED FAILURE",
                [1, 0, 1, 0, 0, 0, 0],
                "xfailed",
            ),
            ("✔ adds (0.5ms) # TODO", [1, 0, 0, 0, 0, 0, 1], "skipped"),
            ("⚠ adds (0.5ms) # TODO", [1, 0, 0, 0, 0, 0, 1], "skipped"),
            // The reason ends like a duration.
            (
                "✔ adds (0.5ms) # see (5ms)",
                [1, 0, 0, 0, 0, 0, 1],
                "skipped",
            ),
        ] {
            assert_eq!(named(&run(&green(&[line], counts), 0)), [("adds", status)]);
        }
        let failed = run(
            &green(
                &["✖ adds (0.5ms) # EXPECTED FAILURE"],
                [1, 0, 0, 1, 0, 0, 0],
            ),
            1,
        );
        assert_eq!(named(&failed), [("adds", "failed")]);
    }

    #[test]
    fn a_suite_whose_hook_failed_is_a_failure_of_its_own() {
        let out = green(
            &["▶ calc", "  ✔ adds (0.5ms)", "✖ calc (0.9ms)"],
            [1, 1, 1, 0, 0, 0, 0],
        ) + "\n✖ failing tests:\n\ntest at a.test.js:2:1\n✖ calc (0.9ms)\n  Error: after hook\n";
        let result = run(&out, 1);
        assert!(result.complete, "{:?}", result.warnings);
        assert_eq!(
            named(&result),
            [("calc", "failed"), ("calc > adds", "passed")]
        );
        assert_eq!(result.normalized["counts"]["failed"], 1);
        assert_eq!(result.normalized[FAILED_SOURCES], json!(["a.test.js"]));
    }

    #[test]
    fn a_package_script_is_read_only_when_its_command_is_plain() {
        const UNREAD: Option<Option<&str>> = Some(None);
        for (command, args) in [
            ("node --test", Some(Some("--test"))),
            (
                "tsc -p . && node --test \"test/**/*.test.js\"",
                Some(Some("--test test/**/*.test.js")),
            ),
            (
                "NODE_ENV=test cross-env A=1 node --import tsx --test '--test-name-pattern=a b'",
                Some(Some("--import tsx --test --test-name-pattern=a b")),
            ),
            ("node build.js && npm run lint", None),
            ("node run.js --test", None),
            ("npm run unit", None),
            ("npm run unit || true", None),
            // Its exit code, its output, or its filters can be hidden.
            ("node --test || true", UNREAD),
            ("node --test; echo done", UNREAD),
            ("node --test | tee log", UNREAD),
            ("node --test $FILTER", UNREAD),
            ("node --test \"$(cat filter)\"", UNREAD),
            ("sh -c 'node --test' & node server.js", UNREAD),
            ("NODE_OPTIONS=--test-only node --test", UNREAD),
            ("node --test a.js && node --test b.js", UNREAD),
            ("node --test 'a", UNREAD),
        ] {
            let line = format!("> {command}");
            let lines = [InputLine {
                stream: "stdout",
                number: 1,
                text: &line,
            }];
            let found = script_run(&lines).map(|(launch, _)| match launch {
                Launch::Script(args) => args.map(|args| args.join(" ")),
                Launch::Direct(_) => unreachable!("{command}"),
            });
            let found = found.as_ref().map(Option::as_deref);
            assert_eq!(found, args, "{command}");
        }
    }

    #[test]
    fn options_that_leave_tests_out_prove_nothing_about_the_rest() {
        let out = green(&["✔ adds (0.5ms)"], [1, 0, 1, 0, 0, 0, 0]);
        for option in [
            "--test-name-pattern=adds",
            "--test-only",
            "--test-shard=1/2",
            "--test-force-exit",
            "--test-rerun-failures=state.json",
        ] {
            let result = run_as(&["node", "--test", option], &out, 0);
            assert!(!result.selection.exhaustive, "{option}");
        }
        let result = run_as(
            &[
                "node",
                "--import",
                "tsx",
                "--test",
                "b.test.ts",
                "a.test.ts",
            ],
            &out,
            0,
        );
        assert!(result.selection.exhaustive);
        assert_eq!(
            result.selection.scopes,
            ["node_test:a.test.ts", "node_test:b.test.ts"]
        );
        let script = ["node", "run.js", "--test"].map(ToString::to_string);
        assert!(normalize_coding_output(&script, &out, "", true, Some(0)).is_none());
    }
}
