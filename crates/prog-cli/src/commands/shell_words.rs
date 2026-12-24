//! Read the simple commands out of a shell command line, enough to tell
//! which programs it runs. Used only to notice test runs prog did not
//! capture; it never builds or rewrites a command.
//!
//! Quotes, escapes, comments, here-documents, redirections, control
//! operators, reserved words, arrays, functions, and command substitutions
//! are understood, so text that merely mentions a program (a commit message,
//! a here-document, an `echo`) is never mistaken for running it.

use std::collections::BTreeMap;

/// Nested shells and substitutions deeper than this are not read.
const MAX_DEPTH: usize = 6;
/// Functions that call functions are not followed beyond this many commands.
const MAX_COMMANDS: usize = 10_000;

/// Every simple command in `script` as its literal words. Variables
/// (`$HOME`) stay unexpanded, and a substitution is left as `$()` in the word
/// that holds it. Commands inside `$(…)`, backticks, `<(…)`, `eval`, and
/// `sh -c '…'` are included, and those of a function where it is called.
pub(crate) fn simple_commands(script: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    read_script(script, 0, &mut commands, &mut Functions::new());
    commands
}

/// The commands of each function defined so far.
type Functions = BTreeMap<String, Vec<Vec<String>>>;

fn read_script(
    script: &str,
    depth: usize,
    commands: &mut Vec<Vec<String>>,
    functions: &mut Functions,
) {
    if depth > MAX_DEPTH {
        return;
    }
    let mut reader = Reader::new(script.chars().collect(), 0, depth);
    let mut words: Vec<String> = Vec::new();
    loop {
        match reader.next() {
            Lexeme::Word(word) => {
                words.push(word);
                if let Some((name, body)) = reader.function(&words) {
                    let mut inside = Vec::new();
                    read_script(&body, depth + 1, &mut inside, functions);
                    functions.insert(name, inside);
                    words.clear();
                }
            }
            end @ (Lexeme::Separator | Lexeme::End) => {
                finish(std::mem::take(&mut words), depth, commands, functions);
                for nested in std::mem::take(&mut reader.nested) {
                    read_script(&nested, depth + 1, commands, functions);
                }
                if matches!(end, Lexeme::End) {
                    return;
                }
            }
        }
    }
}

/// A reserved word that another command follows.
fn introduces_command(word: &str) -> bool {
    matches!(
        word,
        "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" | "{"
    )
}

/// Record one simple command without its leading reserved words, or read the
/// function it calls or the script it hands to another shell.
fn finish(
    words: Vec<String>,
    depth: usize,
    commands: &mut Vec<Vec<String>>,
    functions: &mut Functions,
) {
    let words = words
        .into_iter()
        .skip_while(|word| introduces_command(word))
        .collect::<Vec<_>>();
    let Some(program) = words.first() else {
        return;
    };
    if let Some(body) = functions.get(program) {
        let room = MAX_COMMANDS.saturating_sub(commands.len());
        commands.extend(body.iter().take(room).cloned());
        return;
    }
    let name = program.rsplit('/').next().unwrap_or(program);
    if matches!(name, "sh" | "bash" | "zsh" | "dash") {
        let command_flag = words.iter().skip(1).position(|word| {
            word.starts_with('-') && !word.starts_with("--") && word.ends_with('c')
        });
        if let Some(script) = command_flag.and_then(|flag| words.get(flag + 2)) {
            read_script(script, depth + 1, commands, functions);
            return;
        }
    }
    if name == "eval" {
        read_script(&words[1..].join(" "), depth + 1, commands, functions);
        return;
    }
    commands.push(words);
}

enum Lexeme {
    Word(String),
    Separator,
    End,
}

struct Reader {
    chars: Vec<char>,
    at: usize,
    depth: usize,
    /// Scripts found in substitutions of the current command.
    nested: Vec<String>,
    /// Delimiters of here-documents whose bodies start at the next newline;
    /// the flag strips leading tabs (`<<-`).
    heredocs: Vec<(String, bool)>,
}

impl Reader {
    fn new(chars: Vec<char>, at: usize, depth: usize) -> Self {
        Self {
            chars,
            at,
            depth,
            nested: Vec::new(),
            heredocs: Vec::new(),
        }
    }

    fn look(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn next(&mut self) -> Lexeme {
        loop {
            match self.look(0) {
                None => return Lexeme::End,
                Some('\n') => {
                    self.at += 1;
                    self.skip_heredoc_bodies();
                    return Lexeme::Separator;
                }
                Some(' ' | '\t' | '\r') => self.at += 1,
                Some('\\') if self.look(1) == Some('\n') => self.at += 2,
                Some('#') => {
                    while self.look(0).is_some_and(|ch| ch != '\n') {
                        self.at += 1;
                    }
                }
                Some('&') if self.look(1) == Some('>') => {
                    self.at += 1;
                    self.redirection();
                }
                Some(';' | '|' | '&' | '(' | ')') => {
                    self.at += 1;
                    return Lexeme::Separator;
                }
                Some('<' | '>') => self.redirection(),
                Some(ch) if ch.is_ascii_digit() && self.skip_descriptor() => {}
                Some(_) => return Lexeme::Word(self.word()),
            }
        }
    }

    /// Step over the `2` of `2>file`. False when the digits start a word.
    fn skip_descriptor(&mut self) -> bool {
        let digits = self.chars[self.at..]
            .iter()
            .take_while(|ch| ch.is_ascii_digit())
            .count();
        let redirects = matches!(self.look(digits), Some('<' | '>'));
        if redirects {
            self.at += digits;
        }
        redirects
    }

    /// Consume a redirection and its target. A here-document's body is
    /// skipped at the end of the line; `<(cmd)` and `>(cmd)` run a command.
    fn redirection(&mut self) {
        let input = self.look(0) == Some('<');
        if self.look(1) == Some('(') {
            self.at += 2;
            let script = self.until_parenthesis();
            self.nested.push(script);
            return;
        }
        self.at += 1;
        if input && self.look(0) == Some('<') {
            self.at += 1;
            if self.look(0) == Some('<') {
                self.at += 1;
                self.target();
                return;
            }
            let strip = self.look(0) == Some('-');
            if strip {
                self.at += 1;
            }
            if let Some(delimiter) = self.target() {
                self.heredocs.push((delimiter, strip));
            }
            return;
        }
        while matches!(self.look(0), Some('>' | '&' | '|')) {
            self.at += 1;
        }
        self.target();
    }

    /// The word a redirection operator applies to.
    fn target(&mut self) -> Option<String> {
        while matches!(self.look(0), Some(' ' | '\t')) {
            self.at += 1;
        }
        match self.look(0) {
            None | Some('\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>') => None,
            Some(_) => Some(self.word()),
        }
    }

    fn skip_heredoc_bodies(&mut self) {
        for (delimiter, strip) in std::mem::take(&mut self.heredocs) {
            while self.at < self.chars.len() {
                let start = self.at;
                while self.look(0).is_some_and(|ch| ch != '\n') {
                    self.at += 1;
                }
                let line = self.chars[start..self.at].iter().collect::<String>();
                self.at = (self.at + 1).min(self.chars.len());
                let line = if strip {
                    line.trim_start_matches('\t')
                } else {
                    line.as_str()
                };
                if line == delimiter {
                    break;
                }
            }
        }
    }

    fn skip_blanks(&mut self, blanks: &[char]) {
        while self.look(0).is_some_and(|ch| blanks.contains(&ch)) {
            self.at += 1;
        }
    }

    /// The function that `words` begin to define, `name() …` or
    /// `function name …`: its name and the source of its body, which is
    /// consumed.
    fn function(&mut self, words: &[String]) -> Option<(String, String)> {
        let start = self.at;
        let (name, keyword) = match words {
            [keyword, name] if keyword == "function" => (name, true),
            [name] if name != "function" => (name, false),
            _ => return None,
        };
        let blanks = [' ', '\t', '\r'];
        self.skip_blanks(&blanks);
        let mut parentheses = false;
        if self.look(0) == Some('(') {
            self.at += 1;
            self.skip_blanks(&blanks);
            parentheses = self.look(0) == Some(')');
            self.at += 1;
        }
        let body = (parentheses || keyword)
            .then(|| self.function_body())
            .flatten();
        if body.is_none() {
            self.at = start;
        }
        body.map(|body| (name.clone(), body))
    }

    /// `{ …; }` or `(…)`.
    fn function_body(&mut self) -> Option<String> {
        self.skip_blanks(&[' ', '\t', '\r', '\n']);
        match self.look(0)? {
            '(' => {
                self.at += 1;
                Some(self.until_parenthesis())
            }
            '{' if self.look(1).is_none_or(char::is_whitespace) => {
                self.at += 1;
                let start = self.at;
                // The body is read on its own, and only if it is called.
                let outside = self.nested.len();
                let mut open = 1;
                let mut command_starts = true;
                let mut end;
                loop {
                    end = self.at;
                    match self.next() {
                        Lexeme::End => break,
                        Lexeme::Separator => command_starts = true,
                        Lexeme::Word(word) if command_starts => {
                            match word.as_str() {
                                "{" => open += 1,
                                "}" => open -= 1,
                                word => command_starts = introduces_command(word),
                            }
                            if open == 0 {
                                break;
                            }
                        }
                        Lexeme::Word(_) => {}
                    }
                }
                self.nested.truncate(outside);
                // A trailing backslash ends past the last character.
                let end = end.min(self.chars.len());
                Some(self.chars[start..end].iter().collect())
            }
            _ => None,
        }
    }

    fn word(&mut self) -> String {
        let mut word = String::new();
        while let Some(ch) = self.look(0) {
            match ch {
                '(' if assigns(&word) => {
                    self.at += 1;
                    let (_, substitutions) = self.enclosed();
                    self.nested.extend(substitutions);
                    word.push_str("()");
                }
                ' ' | '\t' | '\r' | '\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>' => break,
                '\\' => {
                    match self.look(1) {
                        Some('\n') | None => {}
                        Some(escaped) => word.push(escaped),
                    }
                    self.at += 2;
                }
                '\'' => {
                    self.at += 1;
                    while let Some(ch) = self.look(0) {
                        self.at += 1;
                        if ch == '\'' {
                            break;
                        }
                        word.push(ch);
                    }
                }
                '"' => self.double_quoted(&mut word),
                '`' => self.backticks(&mut word),
                '$' if self.look(1) == Some('(') => self.substitution(&mut word),
                '$' if self.look(1) == Some('\'') => self.ansi_quoted(&mut word),
                '$' if self.look(1) == Some('"') => self.at += 1,
                _ => {
                    word.push(ch);
                    self.at += 1;
                }
            }
        }
        word
    }

    /// `$'…'`, where a backslash escapes the closing quote. Other escapes
    /// stand for characters that never matter here.
    fn ansi_quoted(&mut self, word: &mut String) {
        self.at += 2;
        while let Some(ch) = self.look(0) {
            self.at += 1;
            match ch {
                '\'' => break,
                '\\' => {
                    word.extend(self.look(0));
                    self.at += 1;
                }
                _ => word.push(ch),
            }
        }
    }

    fn double_quoted(&mut self, word: &mut String) {
        self.at += 1;
        while let Some(ch) = self.look(0) {
            match ch {
                '"' => {
                    self.at += 1;
                    break;
                }
                '\\' => {
                    match self.look(1) {
                        Some('\n') | None => {}
                        Some(escaped @ ('"' | '\\' | '$' | '`')) => word.push(escaped),
                        Some(other) => {
                            word.push('\\');
                            word.push(other);
                        }
                    }
                    self.at += 2;
                }
                '`' => self.backticks(word),
                '$' if self.look(1) == Some('(') => self.substitution(word),
                _ => {
                    word.push(ch);
                    self.at += 1;
                }
            }
        }
    }

    fn backticks(&mut self, word: &mut String) {
        self.at += 1;
        let mut script = String::new();
        while let Some(ch) = self.look(0) {
            self.at += 1;
            match ch {
                '`' => break,
                '\\' if matches!(self.look(0), Some('`' | '\\' | '$')) => {
                    script.extend(self.look(0));
                    self.at += 1;
                }
                _ => script.push(ch),
            }
        }
        self.nested.push(script);
        word.push_str("$()");
    }

    /// `$(…)`. `$((…))` is arithmetic and runs nothing.
    fn substitution(&mut self, word: &mut String) {
        self.at += 2;
        let arithmetic = self.look(0) == Some('(');
        let script = self.until_parenthesis();
        if !arithmetic {
            self.nested.push(script);
        }
        word.push_str("$()");
    }

    fn until_parenthesis(&mut self) -> String {
        self.enclosed().0
    }

    /// The source up to the parenthesis that closes the current one, which
    /// is consumed, and the scripts of the substitutions in it. A nested
    /// reader steps over quotes, comments, and here-documents, so a `)`
    /// inside those does not count.
    fn enclosed(&mut self) -> (String, Vec<String>) {
        let start = self.at.min(self.chars.len());
        let mut inner = Reader::new(std::mem::take(&mut self.chars), start, self.depth + 1);
        let mut end = inner.chars.len();
        let mut open = 0usize;
        while inner.depth <= MAX_DEPTH {
            while matches!(inner.look(0), Some(' ' | '\t' | '\r')) {
                inner.at += 1;
            }
            match inner.look(0) {
                Some('(') => open += 1,
                Some(')') if open == 0 => {
                    end = inner.at;
                    break;
                }
                Some(')') => open -= 1,
                _ => {}
            }
            if matches!(inner.next(), Lexeme::End) {
                break;
            }
        }
        self.chars = inner.chars;
        self.at = (end + 1).min(self.chars.len());
        (self.chars[start..end].iter().collect(), inner.nested)
    }
}

/// Whether a word read so far is `name=` or `name+=`, so that a parenthesis
/// opens an array.
fn assigns(word: &str) -> bool {
    word.strip_suffix('=')
        .map(|name| name.strip_suffix('+').unwrap_or(name))
        .is_some_and(|name| {
            name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(script: &str) -> Vec<String> {
        simple_commands(script)
            .into_iter()
            .map(|words| words.join("␣"))
            .collect()
    }

    #[test]
    fn operators_split_and_quotes_do_not() {
        assert_eq!(
            read("a 'b; c' \"d | e\" && f\\ g || h & i"),
            ["a␣b; c␣d | e", "f g", "h", "i"]
        );
        assert_eq!(read("a # b; c\nd"), ["a", "d"]);
        assert_eq!(read("a#b"), ["a#b"]);
        assert_eq!(read("a \\\n b"), ["a␣b"]);
        assert_eq!(read("a '' b"), ["a␣␣b"]);
    }

    #[test]
    fn redirections_are_not_arguments() {
        assert_eq!(read("a > out 2>&1 < in b 2>/dev/null &>all 3"), ["a␣b␣3"]);
        assert_eq!(read("a <<< 'x; y' b"), ["a␣b"]);
        assert_eq!(read("diff <(a 1) <(b 2)"), ["diff", "a␣1", "b␣2"]);
    }

    #[test]
    fn heredoc_bodies_are_data() {
        assert_eq!(read("cat <<EOF > f\na; b\nEOF\nc"), ["cat", "c"]);
        assert_eq!(read("cat <<-'E' | d\n\tx\n\tE\nc"), ["cat", "d", "c"]);
        // An unterminated here-document swallows the rest, as in a shell.
        assert_eq!(read("cat <<EOF\na\nb"), ["cat"]);
    }

    #[test]
    fn substitutions_and_nested_shells_are_read() {
        assert_eq!(
            read("x=$(a \")\" | b) c \"$(d 'e)')\" `f g`"),
            ["x=$()␣c␣$()␣$()", "a␣)", "b", "d␣e)", "f␣g"]
        );
        assert_eq!(read("echo $((1 + 2)) b"), ["echo␣$()␣b"]);
        assert_eq!(read("bash -lc 'a && b' x"), ["a", "b"]);
        assert_eq!(read("bash script.sh"), ["bash␣script.sh"]);
        assert_eq!(read("eval 'a; b'"), ["a", "b"]);
        assert_eq!(
            read("git commit -m \"$(cat <<'EOF'\nit's (a) test\npytest\nEOF\n)\" && z"),
            ["git␣commit␣-m␣$()", "cat", "z"]
        );
    }

    #[test]
    fn reserved_words_are_dropped() {
        assert_eq!(
            read("if ! a; then b; else c; fi; while d; do e; done; (f; g)"),
            ["a", "b", "c", "fi", "d", "e", "done", "f", "g"]
        );
    }

    #[test]
    fn ansi_quotes_keep_escaped_quotes_inside_the_word() {
        assert_eq!(
            read("git commit -m $'it\\'s; pytest' && a"),
            ["git␣commit␣-m␣it's; pytest", "a"]
        );
        assert_eq!(read("a $'b\\\\' c; d"), ["a␣b\\␣c", "d"]);
        assert_eq!(read("a $\"b; c\" d"), ["a␣b; c␣d"]);
        // Inside double quotes the apostrophe is a plain character.
        assert_eq!(read("a \"$'\" ; b"), ["a␣$'", "b"]);
    }

    #[test]
    fn array_elements_are_data() {
        assert_eq!(
            read("tests=(pytest -q); more+=(\n  a # x)\n  'b)' ) c d"),
            ["tests=()", "more+=()␣c␣d"]
        );
        assert_eq!(read("x=($(a b) c); d"), ["x=()", "a␣b", "d"]);
        // Not an assignment: a subshell.
        assert_eq!(read("(a); if (b) then c; fi"), ["a", "b", "c", "fi"]);
    }

    #[test]
    fn a_function_runs_its_body_when_it_is_called() {
        for definition in [
            "t() { a; b 1; }",
            "t () {\n  a\n  b 1\n}",
            "function t { a; b 1; }",
            "function t() { a; b 1; }",
            "t() ( a; b 1 )",
        ] {
            assert_eq!(read(&format!("{definition}; c")), ["c"], "{definition}");
            assert_eq!(
                read(&format!("{definition}\nc && t x")),
                ["c", "a", "b␣1"],
                "{definition}"
            );
        }
        assert_eq!(
            read("t() { if a; then { b; }; fi; echo '}'; c \"${x}\"; }; d"),
            ["d"]
        );
        assert_eq!(read("t() { u() { a; }; u; }; t"), ["a"]);
        assert_eq!(read("t() { t; }; t"), ["t"]);
        assert_eq!(read("t() { a"), [""; 0]);
        // `{` starts no body here.
        assert_eq!(read("t {a,b}; { c; }"), ["t␣{a,b}", "c", "}"]);
        // Definitions that double each other's length stay bounded.
        let mut script = "f0() { a; a; }".to_string();
        for index in 1..60 {
            let previous = index - 1;
            script.push_str(&format!("\nf{index}() {{ f{previous}; f{previous}; }}"));
        }
        script.push_str("\nf59; end");
        assert_eq!(read(&script).last().map(String::as_str), Some("end"));
    }

    #[test]
    fn broken_input_never_panics_or_loops() {
        for script in [
            "'",
            "\"",
            "`",
            "$(",
            "\\",
            "<<",
            "<",
            ">",
            "&",
            "&>",
            "((",
            "$((",
            "<(",
            "a\\",
            "\"\\",
            "$($($($($($($($(a))))))))",
            "<<EOF",
            "é'é",
            ")",
            "$(<<",
            "2>",
            "12",
            "$'",
            "$'\\",
            "a=(",
            "a=($(",
            "t(",
            "t()",
            "t() {",
            "t() { {",
            "t() (",
            "function",
            "function t",
            "function t {",
            "t() { \\",
            "t() { $'\\",
            "a=(\\",
        ] {
            read(script);
        }
        read(&"a=(".repeat(5_000));
        read(&"t() { ".repeat(2_000));
        read(&"$(".repeat(5_000));
        read(&"(".repeat(5_000));
    }
}
