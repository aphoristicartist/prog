//! Which tests a JavaScript test file marks as expected to fail.
//!
//! `test.fails` (Vitest) and `test.failing` (Jest) report `passed` while the
//! test still fails. Jest 30 says so in its JSON report. Vitest 5 does not,
//! so the test file itself is searched for the marker. This only ever makes a
//! pass worth less: a marker behind an alias or a helper is not found.

use std::collections::BTreeSet;

/// Reads a test file named by a report; `None` when it cannot be read.
pub type ReadSource<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Inverted {
    /// The tests with these titles, possibly none.
    Titles(BTreeSet<String>),
    /// The file marks tests whose titles are not plain strings.
    Unknown,
}

pub(crate) fn inverted_tests(source: &str) -> Inverted {
    let mut titles = BTreeSet::new();
    for word in ["fails", "failing"] {
        for (at, _) in source.match_indices(word) {
            let is_name = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$');
            let after = &source[at + word.len()..];
            if source[..at].ends_with(is_name) || after.starts_with(is_name) {
                continue;
            }
            let after = after.trim_start();
            // `{ fails: true }` names no title next to it.
            if after.starts_with(':') {
                return Inverted::Unknown;
            }
            if !source[..at].trim_end().ends_with('.') {
                continue;
            }
            match after.strip_prefix('(').and_then(string_literal) {
                Some(title) => titles.insert(title.to_string()),
                None => return Inverted::Unknown,
            };
        }
    }
    Inverted::Titles(titles)
}

/// A leading string literal without escapes or interpolation.
fn string_literal(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let quote = text.chars().next().filter(|ch| "'\"`".contains(*ch))?;
    let (literal, _) = text[1..].split_once(quote)?;
    (!literal.contains(['\\', '\n']) && !literal.contains("${")).then_some(literal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(names: &[&str]) -> Inverted {
        Inverted::Titles(names.iter().map(|name| (*name).to_string()).collect())
    }

    #[test]
    fn markers_name_their_test_or_leave_the_file_unknown() {
        for (source, expected) in [
            ("test('a', () => {})", titles(&[])),
            ("it('fails on bad input', () => {})", titles(&[])),
            ("const failing = 1; failsafe(x.fails2)", titles(&[])),
            (
                "test.fails('a', f); it.failing(\n  \"b c\", f)",
                titles(&["a", "b c"]),
            ),
            ("test.concurrent.fails(`a`, f)", titles(&["a"])),
            ("test.fails(`a ${x}`, f)", Inverted::Unknown),
            ("test.fails('it\\'s', f)", Inverted::Unknown),
            ("test.failing.each([1])('a %i', f)", Inverted::Unknown),
            ("const broken = test.fails;", Inverted::Unknown),
            ("test('a', { fails: true }, f)", Inverted::Unknown),
        ] {
            assert_eq!(inverted_tests(source), expected, "{source}");
        }
    }
}
