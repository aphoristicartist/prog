//! Terminal control sequences in captured output.

use std::{borrow::Cow, iter::Peekable, ops::Range, str::CharIndices};

/// Remove terminal escape sequences: colours and other CSI sequences, OSC
/// strings (titles, hyperlinks), and two-character escapes. Test runners
/// colour their results when asked to (`--color=yes`, `FORCE_COLOR`, a
/// terminal), which hides the words parsers look for. Line breaks are never
/// removed, so line numbers stay valid.
pub fn strip_terminal_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return Cow::Borrowed(text);
    }
    let mut output = String::with_capacity(text.len());
    for range in visible_ranges(text) {
        output.push_str(&text[range]);
    }
    Cow::Owned(output)
}

/// The parts of `text` between its terminal escape sequences.
pub(crate) fn visible_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut visible = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if ch != '\u{1b}' {
            continue;
        }
        if at > visible {
            ranges.push(visible..at);
        }
        skip_escape(&mut chars);
        visible = chars.peek().map_or(text.len(), |(next, _)| *next);
    }
    if text.len() > visible {
        ranges.push(visible..text.len());
    }
    ranges
}

/// Skip the rest of a sequence whose escape character was just read.
fn skip_escape(chars: &mut Peekable<CharIndices<'_>>) {
    match chars.peek().map(|(_, ch)| *ch) {
        Some('[') => {
            chars.next();
            // Parameters and intermediates, then one final byte. Anything
            // else is a broken sequence and is kept.
            while let Some((_, next)) = chars.peek().copied() {
                match next {
                    ' '..='?' => {
                        chars.next();
                    }
                    '@'..='~' => {
                        chars.next();
                        break;
                    }
                    _ => break,
                }
            }
        }
        Some(']') => {
            chars.next();
            // Ends at BEL or ESC \. An unterminated string must not
            // swallow the following lines.
            while let Some((_, next)) = chars.peek().copied() {
                if next == '\n' || next == '\u{1b}' {
                    break;
                }
                chars.next();
                if next == '\u{7}' {
                    break;
                }
            }
        }
        // Character set selection: ESC ( B.
        Some('(' | ')' | '*' | '+' | '#' | '%') => {
            chars.next();
            if chars
                .peek()
                .is_some_and(|(_, ch)| ch.is_ascii_alphanumeric())
            {
                chars.next();
            }
        }
        Some('\\' | '7' | '8' | '=' | '>' | '@'..='Z' | 'a'..='z') => {
            chars.next();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_titles_and_links_are_removed_and_lines_kept() {
        for (input, expected) in [
            ("plain [31m text\n", "plain [31m text\n"),
            (
                "\u{1b}[32mPASSED\u{1b}[0m\u{1b}[32m [ 50%]\u{1b}[0m\nx",
                "PASSED [ 50%]\nx",
            ),
            ("\u{1b}[38;5;1mred\u{1b}[m \u{1b}[1;31mbold", "red bold"),
            ("\u{1b}]0;title\u{7}a", "a"),
            (
                "\u{1b}]8;;https://e.x/\u{1b}\\link\u{1b}]8;;\u{1b}\\",
                "link",
            ),
            ("\u{1b}(Bx\u{1b}7y\u{1b}[2K\u{1b}[1Gz", "xyz"),
            ("\u{1b}]never ends\nnext", "\nnext"),
            ("cut\u{1b}", "cut"),
            ("cut\u{1b}[3", "cut"),
            ("\u{1b}[3\n1", "\n1"),
        ] {
            assert_eq!(strip_terminal_escapes(input), expected, "{input:?}");
        }
    }
}
