//! Recognize text that states the *absence* of a failure.
//!
//! `no exception raised`, `0 failed`, and `last_error: "none"` contain failure
//! words but report health. Every rule here is an exact shape. Anything it does
//! not recognize stays failure evidence, so an unusual phrasing is reported
//! once too often rather than hidden.

use serde_json::Value;

/// Words that turn the failure term after them into its absence.
const NEGATORS: &[&str] = &["no", "without", "zero"];

/// Words that may stand between a negator and the failure term
/// (`no unhandled exceptions`, `no tests failed`, `no errors or exceptions`).
const FILLERS: &[&str] = &[
    "any",
    "new",
    "other",
    "further",
    "unhandled",
    "uncaught",
    "unexpected",
    "test",
    "tests",
    "check",
    "checks",
    "error",
    "errors",
    "failure",
    "failures",
    "warning",
    "warnings",
    "exception",
    "exceptions",
    "and",
    "or",
];

/// Words that may precede a zero count in a summary. After any other word the
/// zero is an index (`attempt 0 failed`), not a count.
const SUMMARY_WORDS: &[&str] = &[
    "passed",
    "passing",
    "ok",
    "succeeded",
    "successful",
    "skipped",
    "ignored",
    "found",
    "reported",
    "with",
    "and",
    "had",
    "has",
    "total",
    "measured",
    "tests",
    "checks",
    "errors",
    "failures",
    "warnings",
];

/// What follows a count of errors that are no longer a problem.
const HANDLED: &[&str] = &["fixed", "resolved", "ignored", "suppressed", "corrected"];

/// What follows `no exception …` when the missing thing is the handler, not
/// the exception.
const HANDLERS: &[&str] = &["handler", "handlers", "handling", "mapper"];

/// Nouns that make a leading `error` part of a name: `error handler registered`.
const FACILITIES: &[&str] = &[
    "handler",
    "handlers",
    "handling",
    "mapper",
    "reporter",
    "reporting",
    "tracking",
    "recovery",
    "boundary",
    "boundaries",
    "budget",
    "codes",
    "pages",
];

/// How much text around a failure term these rules read. Minified output is one
/// line without a space, and reading all of it for each term would make large
/// captures quadratic.
const WINDOW: usize = 256;

/// The end of `text`, up to [`WINDOW`] bytes.
pub(crate) fn window_before(text: &str) -> &str {
    let mut start = text.len().saturating_sub(WINDOW);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// The beginning of `text`, up to [`WINDOW`] bytes.
pub(crate) fn window_after(text: &str) -> &str {
    let mut end = text.len().min(WINDOW);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Whether the text after `error` names a part of the program. `error: handler
/// crashed` has a separator and is a message.
pub(crate) fn names_a_facility(after: &str) -> bool {
    after.starts_with(' ')
        && after
            .split_whitespace()
            .next()
            .is_some_and(|word| FACILITIES.contains(&word))
}

/// String values that report "nothing here" in a field about failures.
const ABSENT_WORDS: &[&str] = &[
    "none", "null", "nil", "n/a", "na", "false", "no", "ok", "success", "0",
];

/// Whether `text` contains a word with `term` in it that is not negated.
/// `text` is already lower-cased.
pub(crate) fn affirms(text: &str, term: &str) -> bool {
    text.match_indices(term).any(|(position, _)| {
        let is_word = |character: char| character.is_alphanumeric() || character == '.';
        let before = window_before(&text[..position]);
        let start = position - before.len()
            + before
                .char_indices()
                .rev()
                .find(|(_, character)| !is_word(*character))
                .map_or(0, |(index, character)| index + character.len_utf8());
        let after_term = window_after(&text[position + term.len()..]);
        let end = position
            + term.len()
            + after_term
                .find(|character: char| !character.is_alphanumeric())
                .unwrap_or(after_term.len());
        let after = &text[end..];
        // `NullPointerException: null` is an exception without a message. Only
        // a count can say that a named type did not occur.
        let is_absent = if start < position {
            states_zero_after(after)
        } else {
            states_absence_after(after)
        };
        // `exceptional` and `exceptionally` are not exceptions.
        !text[position..end].starts_with("exceptional")
            && !is_absent
            && !(is_negated(&text[..start])
                && !window_after(after)
                    .split_whitespace()
                    .next()
                    .is_some_and(|word| HANDLERS.contains(&word)))
    })
}

/// Whether lower-cased `text` contains a lens `term` in a way that reports it.
/// Terms are arbitrary substrings, so only plain statements of absence and
/// passing test lines are excluded.
pub(crate) fn reports_term(text: &str, term: &str) -> bool {
    // The separator decides how the value after it is read.
    let word = term.trim_end_matches([':', '=']);
    text.match_indices(term).any(|(position, _)| {
        let after = &text[position + word.len()..];
        !is_negated(&text[..position])
            && !states_absence_after(after.strip_prefix('s').unwrap_or(after))
    })
}

/// Whether the words before a failure term negate it.
pub(crate) fn is_negated(before: &str) -> bool {
    let mut words = window_before(before).split_whitespace().rev();
    // The failure term belongs to the same clause, so only adjacent words count.
    for _ in 0..4 {
        let Some(word) = words.next() else {
            return false;
        };
        let bare = word
            .trim_start_matches(|character: char| !character.is_alphanumeric())
            .trim_end_matches(',');
        if NEGATORS.contains(&bare) {
            return true;
        }
        if bare == "0" {
            return zero_is_a_count(words.next());
        }
        if !FILLERS.contains(&bare) {
            return false;
        }
    }
    false
}

/// Whether a zero preceded by `word` counts something instead of naming the
/// zeroth attempt, worker, or shard.
fn zero_is_a_count(word: Option<&str>) -> bool {
    word.is_none_or(|word| {
        word.ends_with(|character: char| !character.is_alphanumeric())
            || SUMMARY_WORDS.contains(&word)
    })
}

/// Whether the text right after a failure term gives it an absent value:
/// `failed=0`, `exceptions: 0`, `error: none`.
pub(crate) fn states_absence_after(after: &str) -> bool {
    let window = window_after(after);
    let rest = window.trim_start_matches([' ', '\t']);
    let (separator, rest) = match rest.chars().next() {
        Some(separator @ ('=' | ':')) => (Some(separator), &rest[1..]),
        _ => (None, rest),
    };
    let rest = rest.trim_start_matches([' ', '\t', '"', '\'']);
    let value = rest
        .split(|character: char| {
            character.is_whitespace() || matches!(character, ',' | ';' | '|' | ')' | '"' | '\'')
        })
        .next()
        .unwrap_or_default();
    let value = value.strip_suffix('.').unwrap_or(value);
    // Logfmt goes on after the value (`error=none thread=4`), and so do label
    // lists (`failed: 0 passed: 5`). Prose that goes on is a message about a
    // failure: `error: none of the files matched`, `error: 0 replicas ready`.
    let rest = rest[value.len()..].trim_start_matches(['.', '"', '\'', ' ', '\t']);
    if rest.is_empty() && window.len() < after.len() {
        // The value goes on where the window ends, so it is not known.
        return false;
    }
    let ends_here = rest
        .chars()
        .next()
        .is_none_or(|character| matches!(character, ',' | ';' | '|' | ')' | '\n' | '\r'))
        || rest
            .split_whitespace()
            .next()
            .is_some_and(|word| word.contains([':', '=']));
    match separator {
        Some('=') => ABSENT_WORDS.contains(&value),
        Some(_) => ends_here && ABSENT_WORDS.contains(&value),
        None => value == "0" && ends_here,
    }
}

/// Whether the text right after a failure term counts it as zero.
pub(crate) fn states_zero_after(after: &str) -> bool {
    let value = after.trim_start_matches([' ', '\t', '=', ':', '"', '\'']);
    states_absence_after(after) && value.starts_with('0')
}

/// Whether lower-cased `text` counts at least one error or failure:
/// `finished with 2 errors`, `1 error generated`, `failures: 3`.
pub(crate) fn counts_failures(text: &str) -> bool {
    let is_count = |word: &str| {
        word.starts_with(|character: char| matches!(character, '1'..='9'))
            && !word.ends_with(',')
            && word
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b',')
    };
    ["error", "failure"].iter().any(|term| {
        text.match_indices(term).any(|(position, _)| {
            let before = window_before(&text[..position]);
            let after = window_after(&text[position + term.len()..]);
            let (is_plural, after) = match after.strip_prefix('s') {
                Some(after) => (true, after),
                None => (false, after),
            };
            if after.starts_with(char::is_alphanumeric) {
                return false;
            }
            // `errors: 12`, at the start of a line or of a list entry.
            if let Some(value) = after.strip_prefix(':') {
                let value = value.split([',', ';', '|', ')', '\n']).next();
                let starts_entry = before
                    .trim_end_matches([' ', '\t'])
                    .chars()
                    .next_back()
                    .is_none_or(|character| matches!(character, ',' | ';' | '|' | '(' | '\n'));
                if is_plural && starts_entry && value.is_some_and(|value| is_count(value.trim())) {
                    return true;
                }
            }
            // `2 errors`, but not `after 2 errors` or `2 errors fixed`.
            let mut words = before.split(' ').rev();
            words.next() == Some("")
                && words.next().is_some_and(|word| {
                    is_count(word.trim_start_matches(['(', '[']))
                        && zero_is_a_count(words.next().filter(|word| !word.is_empty()))
                })
                && !after
                    .split_whitespace()
                    .next()
                    .is_some_and(|word| HANDLED.contains(&word.trim_end_matches(['.', ','])))
        })
    })
}

/// Values that say "none": a field named `error` or `failed` holding one of
/// these reports the absence of that evidence, not its presence. That includes
/// zero counters such as `{"failed": 0}` and phrases such as `"no errors"`.
pub(crate) fn is_absent_value(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Bool(true) => false,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => is_absent_text(text),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
    }
}

fn is_absent_text(text: &str) -> bool {
    let text = text.trim();
    // Longer text is a message, never a bare "none".
    if text.len() > 32 {
        return false;
    }
    let text = text.trim_end_matches('.').to_ascii_lowercase();
    text.is_empty()
        || ABSENT_WORDS.contains(&text.as_str())
        || text.split_once(' ').is_some_and(|(first, rest)| {
            matches!(first, "no" | "0")
                && matches!(
                    rest.trim_end_matches('s'),
                    "error" | "failure" | "exception" | "warning" | "diagnostic"
                )
        })
}

/// Whether one line reports a test that passed or whose failure is expected.
/// Test names often contain failure words (`handles_failed_login ... ok`).
pub(crate) fn is_passing_test_line(text: &str) -> bool {
    let line = text.trim();
    !line.contains('\n')
        && ((line.starts_with("test ") && line.ends_with("... ok"))
            || line.starts_with("--- PASS:")
            || line.starts_with("=== RUN")
            || line.starts_with("\u{2713} ")
            || line.starts_with("\u{221a} ")
            || line.starts_with("\u{2714} ")
            || is_passing_tap_line(line)
            || (is_failing_tap_line(line) && has_tap_directive(line))
            || (line.contains("::")
                && line
                    .split_whitespace()
                    .nth(1)
                    .is_some_and(|word| word == "PASSED")))
}

/// `ok 12 - handles a failed login`, as the Test Anything Protocol prints it.
fn is_passing_tap_line(line: &str) -> bool {
    line.strip_prefix("ok ")
        .map(|rest| rest.trim_start_matches(|character: char| character.is_ascii_digit()))
        .is_some_and(|rest| rest.starts_with(" - ") && !line.starts_with("ok  "))
}

/// Whether one line is how a test runner reports a failed test: Go's
/// `--- FAIL: TestX`, or `not ok 2 - adds` in the Test Anything Protocol.
pub(crate) fn is_failed_test_line(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("--- FAIL: ") || (is_failing_tap_line(line) && !has_tap_directive(line))
}

/// `not ok`, `not ok 2`, `not ok 2 - adds`, `not ok - adds`; not `not ok to merge`.
fn is_failing_tap_line(line: &str) -> bool {
    line.strip_prefix("not ok").is_some_and(|rest| {
        let unnumbered = rest
            .trim_start()
            .trim_start_matches(|character: char| character.is_ascii_digit());
        let has_number = unnumbered.len() < rest.trim_start().len();
        rest.is_empty()
            || (rest.starts_with(' ')
                && (unnumbered.trim().is_empty()
                    || unnumbered.starts_with("- ")
                    || (has_number && unnumbered.starts_with(' '))))
    })
}

/// `# TODO …` and `# SKIP …` mark a test whose failure does not count. `\#` is
/// part of the description.
fn has_tap_directive(line: &str) -> bool {
    line.match_indices('#').any(|(position, _)| {
        let word = window_after(&line[position + 1..]).trim_start();
        !line[..position].ends_with('\\')
            && word
                .get(..4)
                .is_some_and(|word| matches!(word.to_ascii_lowercase().as_str(), "todo" | "skip"))
    })
}

/// Whether a numeric field measures or limits failures (`error_rate`,
/// `max_failure_percent`) instead of counting them.
pub(crate) fn is_metric_key(key: &str) -> bool {
    key_words(key).iter().any(|word| {
        matches!(
            word.as_str(),
            "rate" | "ratio" | "percent" | "percentage" | "pct" | "threshold" | "budget"
        )
    })
}

/// Whether a field configures what happens on a failure (`on_failure`,
/// `continue-on-error`, `failurePolicy`) instead of reporting one.
pub(crate) fn is_failure_setting_key(key: &str) -> bool {
    let words = key_words(key);
    let names_failure = |word: &String| {
        ["error", "fail", "exception", "warning"]
            .iter()
            .any(|term| word.starts_with(term))
    };
    words
        .windows(2)
        .any(|pair| pair[0] == "on" && names_failure(&pair[1]))
        || words
            .first()
            .is_some_and(|word| matches!(word.as_str(), "allow" | "ignore"))
        || words
            .last()
            .is_some_and(|word| matches!(word.as_str(), "policy" | "handler" | "strategy"))
}

/// Split a field name at separators and lower-to-upper case changes.
fn key_words(key: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut previous_lower = false;
    for character in key.chars() {
        let boundary = !character.is_alphanumeric() || (character.is_uppercase() && previous_lower);
        if boundary && words.last().is_some_and(|word| !word.is_empty()) {
            words.push(String::new());
        }
        if character.is_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.extend(character.to_lowercase());
        }
        previous_lower = character.is_lowercase() || character.is_numeric();
    }
    words
}
