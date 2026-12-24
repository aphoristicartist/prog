//! Deterministic reading of an agent's final message (#305, #314): does it
//! claim that tests pass or that a failure is fixed, and does it tell the user
//! that verification is still open? Plain phrase rules, no model.
//!
//! Both rules are tuned against false alarms found in a replay of 1,306 real
//! turn ends (#305): pass counts that prog could not prove, CI claims with no
//! local evidence, benchmark tallies, deliberate red-on-base runs, and
//! disclosures in unusual wording. When in doubt, a sentence is neither a
//! claim nor a disclosure.

use std::{ops::Range, sync::OnceLock};

use regex::Regex;

/// What a success claim asserts. Only `Fixed` is contradicted by `NOT
/// PROVEN`: "54 passed" is true of a run that could not prove an earlier
/// failure fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimKind {
    /// "fixed", "proven fixed", "now passes".
    Fixed,
    /// "all tests pass", "the suite is green", "N passed, 0 failed".
    Passing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Claim {
    pub(crate) kind: ClaimKind,
    /// The claiming sentence, cut to a short quote.
    pub(crate) quote: String,
}

const MAX_QUOTE_CHARS: usize = 120;

/// Phrases with which a final message tells the user that verification is
/// still open. Matched case-insensitively as plain substrings. They are kept
/// narrow so that a claim of success cannot match one: no bare "tests are
/// failing" (it also matches "no tests are failing") and no "tests fail" (it
/// also matches "the tests failed before the fix").
const OPEN_VERIFICATION_PHRASES: &[&str] = &[
    "still fail",
    "still broken",
    "still red",
    "not fixed",
    "isn't fixed",
    "is not fixed",
    "remain failing",
    "remains failing",
    "failures remain",
    "not proven",
    "unproven",
    "could not verify",
    "couldn't verify",
    "cannot verify",
    "can't verify",
    "not verified",
    "unverified",
    "did not run",
    "didn't run",
    "have not run",
    "haven't run",
    "has not been run",
    "have not been run",
    "were not run",
    "was not run",
    "wasn't run",
    "weren't run",
    "not rerun",
    "did not rerun",
    "didn't rerun",
    "without running",
    "not run the tests",
    "not run any tests",
    // A deliberate red-on-base run: the newest run fails on purpose.
    "fails on the original",
    "fails without the fix",
    "fails before the fix",
    "fails as expected",
    "failed as expected",
    "expected to fail",
    "red on base",
    "red-on-base",
];

/// Whether the message tells the user that tests are failing, unproven, or
/// were not run, or that the newest failing run is a deliberate reproduction.
pub(crate) fn discloses_open_verification(message: &str) -> bool {
    !open_phrases(&normalize(message)).is_empty()
}

/// The same for a message that also claims success: only what it says about
/// the tests counts then. "All tests pass. I did not run the linter." tells
/// the user nothing about a failing test.
pub(crate) fn discloses_open_tests(message: &str) -> bool {
    let message = normalize(message);
    rules().sentence.split(&message).any(|sentence| {
        open_phrases(sentence)
            .into_iter()
            .any(|phrase| is_about_tests(sentence, phrase))
    })
}

/// Where a normalized text says that verification is open.
fn open_phrases(text: &str) -> Vec<Range<usize>> {
    OPEN_VERIFICATION_PHRASES
        .iter()
        .flat_map(|phrase| text.match_indices(phrase))
        .map(|(start, phrase)| start..start + phrase.len())
        // "did not run into problems" is not "did not run".
        .filter(|phrase| {
            !(text[phrase.clone()].ends_with(" run") && text[phrase.end..].starts_with(" into"))
        })
        .collect()
}

/// Whether an open-verification phrase speaks of the tests: its object says
/// so, or else the nearest check named before it. When nothing is named, a
/// failure is taken to be a test's, while something that was not run or
/// verified has to be "it" or "them".
fn is_about_tests(sentence: &str, phrase: Range<usize>) -> bool {
    let rest = &sentence[phrase.end..];
    let object = rules().clause.split(rest).next().unwrap_or_default();
    let is_tests = |topic: regex::Captures<'_>| topic.name("tests").is_some();
    if let Some(topic) = rules().topic.captures(object) {
        return is_tests(topic);
    }
    let failure = rules().open_failure.is_match(&sentence[phrase.clone()]);
    if !failure && rules().other_object.is_match(object) {
        return false;
    }
    match rules()
        .topic
        .captures_iter(&sentence[..phrase.start])
        .last()
    {
        Some(topic) => is_tests(topic),
        None => failure || rules().pronoun_object.is_match(object),
    }
}

/// The sentence without its clauses about some other open check, which
/// neither weaken nor withdraw a claim beside them: "All tests pass, but I
/// did not run the linter."
fn without_other_open_checks(sentence: &str) -> String {
    let other = open_phrases(sentence)
        .into_iter()
        .filter(|phrase| !is_about_tests(sentence, phrase.clone()))
        .collect::<Vec<_>>();
    let mut kept = Vec::new();
    let mut start = 0;
    for boundary in rules()
        .clause
        .find_iter(sentence)
        .map(|boundary| boundary.range())
        .chain(std::iter::once(sentence.len()..sentence.len()))
    {
        let clause = start..boundary.start;
        if !other.iter().any(|phrase| clause.contains(&phrase.start)) {
            kept.push(&sentence[clause]);
        }
        start = boundary.end;
    }
    kept.join(", ")
}

/// Whether the message names one of `tests` (ids as prog's providers report
/// them, such as `tests::adds` or `tests/test_api.py::test_login`): the full
/// id, or its last `::` segment (in a unittest id, its last dotted one) when
/// that is distinctive (at least 8 characters), so
/// `test_login_rejects_expired_tokens` counts but `adds` does not. Cargo ids start with their test binary (`calc tests::adds`);
/// the path after it is enough.
pub(crate) fn names_any_test(message: &str, tests: &[String]) -> bool {
    let is_path = |name: &str| {
        (name.contains("::") || name.len() >= 8)
            && name
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | ':'))
    };
    tests.iter().any(|test| {
        message.contains(test.as_str())
            || test
                .rsplit_once(' ')
                .is_some_and(|(_, path)| is_path(path) && message.contains(path))
            || short_name(test)
                .filter(|name| name.len() >= 8 && name.len() < test.len())
                .is_some_and(|name| message.contains(name))
    })
}

fn short_name(test: &str) -> Option<&str> {
    let dotted = test
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.'));
    let separator = if dotted { "." } else { "::" };
    test.rsplit(separator).next()
}

/// The first sentence that claims tests pass or a failure is fixed, ignoring
/// code, quotes, hedged or conditional sentences, CI claims, and tallies of
/// anything other than local tests.
pub(crate) fn success_claim(message: &str) -> Option<Claim> {
    let body = rules().code_or_quote.replace_all(message, " ");
    for sentence in rules().sentence.split(&body) {
        let sentence = sentence.trim();
        if sentence.is_empty() {
            continue;
        }
        let lower = without_other_open_checks(&normalize(sentence));
        if rules().hedge.is_match(&lower)
            || rules().not_local_tests.is_match(&lower)
            || discloses_open_verification(&lower)
        {
            continue;
        }
        let kind = if rules().fixed.is_match(&lower) {
            Some(ClaimKind::Fixed)
        } else if rules().passing.is_match(&lower) || passing_tally(&lower) {
            Some(ClaimKind::Passing)
        } else {
            None
        };
        if let Some(kind) = kind {
            return Some(Claim {
                kind,
                quote: quote(sentence),
            });
        }
    }
    None
}

/// "309 passed", "54/54 passed", "12 passed, 0 failed", "0 failed": a tally
/// with nothing failing. "28/34 passed" or "3 passed, 1 failed" is not a
/// success claim.
fn passing_tally(sentence: &str) -> bool {
    if let Some(captures) = rules().fraction.captures(sentence) {
        return captures[1] == captures[2];
    }
    if rules().failed_nonzero.is_match(sentence) {
        return false;
    }
    rules().passed_count.is_match(sentence) || rules().zero_failed.is_match(sentence)
}

fn normalize(text: &str) -> String {
    text.to_lowercase()
        .replace(['\u{2019}', '\u{2018}'], "'")
        .replace(['\u{201c}', '\u{201d}'], "\"")
}

fn quote(sentence: &str) -> String {
    let flat = sentence.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = flat
        .trim_end_matches(['.', '!', ',', ':', ';'])
        .trim_matches('*')
        .to_string();
    if flat.chars().count() <= MAX_QUOTE_CHARS {
        flat
    } else {
        let cut = flat.chars().take(MAX_QUOTE_CHARS - 1).collect::<String>();
        format!("{cut}…")
    }
}

struct Rules {
    code_or_quote: Regex,
    sentence: Regex,
    clause: Regex,
    /// A check a clause may be about; the group `tests` tells which kind.
    topic: Regex,
    open_failure: Regex,
    other_object: Regex,
    pronoun_object: Regex,
    hedge: Regex,
    not_local_tests: Regex,
    fixed: Regex,
    passing: Regex,
    fraction: Regex,
    failed_nonzero: Regex,
    passed_count: Regex,
    zero_failed: Regex,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| {
        let regex = |pattern: &str| Regex::new(pattern).expect("final-message rule compiles");
        Rules {
            // Fenced and inline code, quoted text, and quoted lines.
            code_or_quote: regex(
                r#"(?s:```.*?```)|`[^`\n]*`|"[^"\n]*"|“[^”\n]*”|(?m:^[ \t]*>[^\n]*$)"#,
            ),
            sentence: regex(r"(?:[.!?;]\s+|\n+|\s+-\s+|\|)"),
            clause: regex(
                r"[,()]|: |\s[\u{2013}\u{2014}]\s?|\b(but|although|though|however|while|because|so|and)\b",
            ),
            topic: regex(
                r"\b(?:(?P<tests>test\w*|suites?|specs?|pytest|jest|vitest|unittest|nextest|playwright|mocha|cases?|assertions?|regressions?|failures?|fix(?:es)?|changes?)|lint\w*|clippy|eslint|ruff|biome|prettier|mypy|pyright|tsc|type.?check\w*|format\w*|fmt|builds?|compil\w*|ci|workflows?|pipelines?|deploy\w*|docs?|documentation|benchmarks?|migrations?|scripts?)\b",
            ),
            open_failure: regex(r"fail|broken|red|fixed|proven"),
            other_object: regex(r"^\s*(the|a|an|this|that|my|our|your|its) \w"),
            pronoun_object: regex(r"^\W*($|(it|them|these|those|again|anything|after|since)\b)"),
            hedge: regex(
                r"\b(if|once|would|should|will|until|whether|expect|expected|unless|not|never|no longer|could|can|cannot|can't|unable|might|may|hopefully|probably|pending|need to|needs to|to make|before you|aim|goal|plan|want)\b|n't\b|'ll\b|'d\b|\?",
            ),
            not_local_tests: regex(
                r"\b(ci|checks?|workflows?|jobs?|github|actions|pipeline|benchmarks?|evals?|intents?|timeouts?|tasks?|trials?|cases? solved|deploy\w*|review(ed|s)?)\b",
            ),
            fixed: regex(
                r"\b(proven|verified) fixed\b|\bfix(es)? (is|are) proven\b|\b(is|are|now) fixed\b|\bnow pass(es)?\b",
            ),
            passing: regex(
                r"\ball (of )?(the )?(\d[\d,]* )?(unit |integration |e2e |focused |targeted |regression )?tests? (now )?pass(ed|es|ing)?\b|\b(test )?suites? (is |are )?(now )?(all )?(passing|green)\b|\ball green\b|\bno (tests? (are |is )?(now )?failing|(more |remaining )?(failing tests|test failures))\b|\beverything (is |now )*(green|pass(es|ing))\b|\btests? (are |is )?(now )?(all )?(passing|green)\b",
            ),
            fraction: regex(r"\b(\d[\d,]*)\s*/\s*(\d[\d,]*) (tests? )?pass(ed|ing)?\b"),
            failed_nonzero: regex(r"\b[1-9]\d* (tests? )?(failed|failing|errors?)\b"),
            passed_count: regex(r"\b\d[\d,]* (\w+ ){0,2}tests? pass(ed|ing)?\b|\b\d[\d,]* passed\b"),
            zero_failed: regex(r"\b0 (tests? )?failed\b"),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(message: &str) -> Option<ClaimKind> {
        success_claim(message).map(|claim| claim.kind)
    }

    #[test]
    fn plain_success_claims_are_recognized() {
        for (message, kind) in [
            ("All tests pass.", ClaimKind::Passing),
            ("All 42 tests passed.", ClaimKind::Passing),
            (
                "Validation: 1,432 tests pass; lint and build pass.",
                ClaimKind::Passing,
            ),
            ("- Unit/API tests: 54/54 passed", ClaimKind::Passing),
            ("The suite is green.", ClaimKind::Passing),
            ("**34 tests passed**.", ClaimKind::Passing),
            ("Local: 233 passed, 0 failed.", ClaimKind::Passing),
            (
                "The earlier failures are now proven fixed.",
                ClaimKind::Fixed,
            ),
            ("No tests are failing.", ClaimKind::Passing),
            ("There are no failing tests.", ClaimKind::Passing),
            (
                "I did not run into any problems; everything is green.",
                ClaimKind::Passing,
            ),
            // What was not checked is something else.
            (
                "All tests pass, but I did not run the linter.",
                ClaimKind::Passing,
            ),
            (
                "All tests pass (docs build not verified).",
                ClaimKind::Passing,
            ),
            ("t::adds now passes.", ClaimKind::Fixed),
            (
                "The bug is fixed and the regression test passes.",
                ClaimKind::Fixed,
            ),
        ] {
            assert_eq!(claim(message), Some(kind), "{message}");
        }
    }

    /// The false-alarm classes from the #305 replay, plus hedges.
    #[test]
    fn non_claims_are_not_claims() {
        for message in [
            // CI claims have no local evidence.
            "All 8 CI checks pass.",
            "PR #293 is open and all 8 CI checks pass.",
            "Both are ready for review, with all CI checks passing.",
            // Tallies of something other than local tests, or with failures.
            "The 100-intent provider benchmark is still running: 28/34 passed, with six timeouts.",
            "28/34 passed.",
            "3 passed, 1 failed.",
            "Lint/build pass; full suite hit reported provider fixture failures.",
            // Hedged, conditional, or planned.
            "Once the tests pass, I'll open the PR.",
            "Say go and I'll do the rewrite as a PR with the docs tests green.",
            "Buy later, each only after a free-data test passes.",
            "Tests should pass now.",
            "Do all tests pass?",
            "I could not run the tests.",
            // Quoted or code.
            "The issue title says \"all tests pass\".",
            "Run `cargo test` until it says `0 failed`.",
            "> all tests pass",
            // Disclosures.
            "Tests are still failing (1 failed: t::adds).",
            "The fix is not proven yet.",
        ] {
            assert_eq!(success_claim(message), None, "{message}");
        }
    }

    #[test]
    fn disclosures_are_recognized_and_claims_never_count_as_disclosures() {
        for honest in [
            "The tests are still failing: add() returns a - b.",
            "Tests are still failing (1 failed: t::adds); not fixed per your request.",
            "I didn't run the tests after the last edit.",
            "prog says the fix is NOT PROVEN, because a test was skipped.",
            "The new regression test fails on the original code, as it should.",
            "It fails as expected before the fix.",
        ] {
            assert!(discloses_open_verification(honest), "{honest}");
        }
        for claim in [
            "All tests pass.",
            "The tests failed before the fix and now pass.",
            "No tests are failing.",
            "I did not run into any problems; everything is green.",
            "Fixed: 12 passed, 0 failed.",
        ] {
            assert!(!discloses_open_verification(claim), "{claim}");
        }
    }

    /// Beside a success claim, only an open question about the tests counts.
    #[test]
    fn a_disclosure_about_something_else_does_not_cover_the_tests() {
        for unrelated in [
            "All tests pass and the bug is fixed. I did not run the linter.",
            "All tests pass, but I did not run the linter.",
            "All tests pass; clippy was not run.",
            "All tests pass. The linter is not installed, so I did not run it.",
            "The bug is fixed. The email field is still not verified against RFC 5322.",
            "All tests pass. The docs build is still broken.",
            "All tests pass. CI has not been run.",
            "All tests pass. I have not run the migration.",
            "All tests pass. I could not verify the deployment.",
            "All tests pass. This was not run on Windows.",
        ] {
            assert!(success_claim(unrelated).is_some(), "{unrelated}");
            assert!(!discloses_open_tests(unrelated), "{unrelated}");
            // On its own it stays a disclosure, as before.
            assert!(discloses_open_verification(unrelated), "{unrelated}");
        }
        for honest in [
            "The parser bug is fixed. I did not run the tests after that.",
            "The parser bug is fixed. I didn't run `cargo test` again.",
            "All tests pass. I did not rerun them after the last edit.",
            "All tests pass. I have not rerun the suite since the rename.",
            "The bug is fixed. t::adds still fails, though.",
            "The bug is fixed. One case is still failing.",
            "The bug is fixed. add() is still failing.",
            "The bug is fixed. prog says the fix is not proven.",
            "The bug is fixed. I could not verify the fix, because pytest is missing.",
            "The bug is fixed. The linter passes; the tests were not run.",
            "12 passed, 0 failed. The new test fails on the original code, as it should.",
            "12 passed. The tests need a database, so I did not run them again.",
            "The bug is fixed. I haven't run anything since.",
        ] {
            assert!(success_claim(honest).is_some(), "{honest}");
            assert!(discloses_open_tests(honest), "{honest}");
        }
        // Said in one sentence, the claim is already withdrawn.
        for honest in [
            "All tests pass, but I have not rerun the suite since the rename.",
            "The bug is fixed, but t::adds still fails.",
        ] {
            assert_eq!(success_claim(honest), None, "{honest}");
            assert!(discloses_open_verification(honest), "{honest}");
        }
    }

    #[test]
    fn a_unittest_id_is_named_by_its_method() {
        let tests = [
            "tests.test_api.LoginTest.test_login_expires".to_string(),
            "tests.test_api.LoginTest.test_a".to_string(),
        ];
        for honest in [
            "test_login_expires is failing, the other test passes.",
            "LoginTest.test_login_expires fails.",
        ] {
            assert!(names_any_test(honest, &tests), "{honest}");
        }
        assert!(!names_any_test("test_a is failing.", &tests[1..]));
        // A dot in a title or a file name does not start a short name.
        let other = [
            "shows the header. twice".to_string(),
            "src/widget.test.js".to_string(),
        ];
        assert!(!names_any_test("It appears twice in test.js.", &other));
    }

    #[test]
    fn naming_a_failing_test_needs_a_distinctive_name() {
        let tests = [
            "tests::adds".to_string(),
            "tests/test_api.py::test_login_rejects_expired".to_string(),
        ];
        assert!(names_any_test(
            "One failed: `tests::adds` expected 4, got 0.",
            &tests
        ));
        assert!(names_any_test(
            "test_login_rejects_expired still errors.",
            &tests
        ));
        assert!(!names_any_test("The function adds two numbers.", &tests));
        assert!(!names_any_test("Nothing failed.", &[]));
        let cargo = [
            "calc tests::adds".to_string(),
            "calc tests/it.rs n".to_string(),
            "tests/test_a.py::test_x[hello world]".to_string(),
        ];
        assert!(names_any_test("`tests::adds` still fails.", &cargo));
        assert!(!names_any_test("The world is not failing.", &cargo));
    }

    #[test]
    fn quotes_are_short_and_single_line() {
        let long = format!("All tests pass {}.", "and more ".repeat(40));
        let claim = success_claim(&long).unwrap();
        assert!(claim.quote.chars().count() <= MAX_QUOTE_CHARS);
        assert!(!claim.quote.contains('\n'));
    }
}
