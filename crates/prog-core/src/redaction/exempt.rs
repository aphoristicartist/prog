//! What may follow a sensitive name and stay readable.
//!
//! Each exemption holds for the whole value, up to a real delimiter: a value
//! that only starts like a type, a call, or a message is a secret. All of them
//! ask [`first_odd_word`] whether a word could be a credential, and it says yes
//! when it cannot tell. `tests/redaction_regressions.rs` lists every exemption.

use std::{ops::Range, sync::LazyLock};

use regex::Regex;

/// Longest value an exemption applies to. A longer one is redacted, so a name
/// that is left alone never cost more than this to look at.
pub(super) const MAX_EXEMPT: usize = 256;

/// Longest `Name { … }` or `Name(…)` that is read as one value.
const MAX_GROUP: usize = 1024;

/// At most the first `limit` bytes of `text`.
pub(super) fn prefix(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The first word that ordinary prose or code would not contain: letters mixed
/// with digits, capitals scattered through a word, a long number, or a symbol
/// inside a word. `numbered` accepts names such as `case_1` and `sha256`.
pub(super) fn first_odd_word(text: &str, numbered: bool) -> Option<Range<usize>> {
    let is_break = |ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                ',' | ';' | ':' | '.' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
            )
            || matches!(ch, '|' | '=' | '&' | '*' | '/' | '"' | '\'' | '`')
            || (!ch.is_ascii() && !ch.is_alphanumeric())
    };
    let mut start = 0;
    for word in text.split(is_break) {
        let core = word.trim_matches(['!', '-', '_']);
        if !core.is_empty() && !is_plain_word(core, numbered) {
            return Some(start..start + word.len());
        }
        start += word.len();
        start += text[start..].chars().next().map_or(0, char::len_utf8);
    }
    None
}

fn is_plain_word(word: &str, numbered: bool) -> bool {
    if !word.contains(char::is_alphanumeric) {
        return word.len() <= 3;
    }
    if word.bytes().all(|byte| byte.is_ascii_digit()) {
        return word.len() <= 4;
    }
    word.matches('-').count() < 3
        && word
            .split(['-', '_'])
            .all(|segment| is_plain_segment(segment, numbered))
}

/// `userId`, `HTTPServer`, `Sha256Hasher`: camel-case pieces with at most one
/// very short one. `AbCdEfGh` is not a word anyone writes.
fn is_plain_segment(segment: &str, numbered: bool) -> bool {
    let mut pieces = 0;
    let mut short = 0;
    let mut letters = 0usize;
    let mut digits = 0usize;
    let mut previous = ' ';
    let mut close = |letters: usize, digits: usize| {
        pieces += 1;
        short += usize::from(letters < 3);
        letters <= 20 && digits <= 4
    };
    for ch in segment.chars() {
        if ch.is_ascii_digit() {
            if !numbered && letters > 0 {
                return false;
            }
            digits += 1;
        } else if !ch.is_alphabetic() || digits > 0 && !(numbered && ch.is_uppercase()) {
            return false;
        } else if digits > 0 || ch.is_uppercase() && previous.is_lowercase() {
            if !close(letters, digits) {
                return false;
            }
            (letters, digits) = (1, 0);
        } else if ch.is_lowercase() && previous.is_uppercase() && letters > 1 {
            // `HTTPServer`: the last capital starts the next piece.
            if !close(letters - 1, 0) {
                return false;
            }
            letters = 2;
        } else {
            letters += 1;
        }
        previous = ch;
    }
    close(letters, digits) && (pieces == 1 || short <= 1 || segment.len() <= 4)
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

const BUILTIN_TYPES: &[&str] = &[
    "String", "str", "string", "number", "boolean", "bool", "unknown", "never", "any", "Any",
    "bytes", "byte", "char", "int", "float", "object", "Option", "Vec", "Box", "Arc", "Rc", "Cow",
    "Result", "Optional", "List", "Dict", "Sequence", "Union", "Promise", "Array", "Map",
    "HashMap", "BTreeMap", "Record", "Set", "list", "dict", "tuple", "set",
];

/// Members of a union that are not a type on their own.
const EMPTY_TYPES: &[&str] = &["None", "null", "undefined", "void", "nil"];

/// A type is named after a credential when one of its words is.
const CREDENTIAL_WORDS: &[&str] = &[
    "token",
    "tokens",
    "session",
    "sessions",
    "cookie",
    "cookies",
    "key",
    "keys",
    "credential",
    "credentials",
    "authorization",
];

/// Every other word a type name next to a sensitive name may consist of. A
/// capitalized word outside this list is treated as a value.
const TYPE_WORDS: &[&str] = &[
    "access", "api", "app", "async", "auth", "aws", "base", "bearer", "builder", "cache", "claims",
    "client", "code", "config", "context", "csrf", "data", "device", "entry", "error", "event",
    "factory", "grant", "group", "guard", "handle", "handler", "header", "id", "identity", "info",
    "input", "jar", "json", "jwt", "kind", "list", "manager", "map", "mode", "model", "name",
    "oauth", "object", "options", "output", "pair", "parser", "payload", "pool", "private",
    "progress", "provider", "public", "reader", "record", "ref", "refresh", "request", "response",
    "scope", "secret", "security", "server", "service", "set", "signing", "state", "status",
    "store", "stream", "string", "tree", "type", "url", "user", "value", "web", "writer",
];

/// Words that may stand before a type name.
const TYPE_MODIFIERS: &[&str] = &["mut", "dyn", "impl", "const", "readonly"];

/// End of the type annotation at the start of `text`, or `None` when the text
/// is not one. Every name in it must be a known type, and it must be followed
/// by something that can follow a type. `named` also accepts types named after
/// a credential (`AuthToken`), which is never enough for a password.
pub(super) fn type_annotation(text: &str, named: bool) -> Option<usize> {
    let text = prefix(text, MAX_EXEMPT);
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut expects_name = true;
    let mut is_type = false;
    let mut end = 0;
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let next = bytes.get(index + 1).copied();
        match byte {
            b' ' | b'\t' => index += 1,
            b'&' | b'*' if expects_name => index += 1,
            b'\'' if expects_name => {
                // A lifetime.
                let name = word_len(&text[index + 1..]);
                if name == 0 || bytes.get(index + 1 + name) == Some(&b'\'') {
                    return None;
                }
                index += 1 + name;
                expects_name = depth == 0 || bytes.get(index) == Some(&b' ');
            }
            b'[' if expects_name && next == Some(b']') => index += 2,
            b'<' | b'[' if depth < 8 => {
                depth += 1;
                expects_name = true;
                index += 1;
                if byte == b'[' && next == Some(b']') {
                    expects_name = false;
                }
            }
            b'>' | b']' if depth > 0 => {
                if expects_name {
                    return None;
                }
                depth -= 1;
                index += 1;
                end = index;
            }
            b',' | b';' if depth > 0 => {
                expects_name = true;
                index += 1;
            }
            b'|' | b'+' if !expects_name && next != Some(byte) => {
                expects_name = true;
                index += 1;
            }
            b'?' if !expects_name => {
                index += 1;
                end = index;
            }
            b'0'..=b'9' if depth > 0 && expects_name => {
                let digits = word_len(&text[index..]);
                if digits > 5
                    || !text[index..index + digits]
                        .bytes()
                        .all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                index += digits;
                expects_name = false;
            }
            _ if byte.is_ascii_alphabetic() => {
                if !expects_name {
                    // `AccessToken 9944…`: a scheme and its value.
                    return None;
                }
                let length = path_len(&text[index..]);
                let path = &text[index..index + length];
                index += length;
                if TYPE_MODIFIERS.contains(&path) {
                    continue;
                }
                is_type |= is_known_type(path, named, depth > 0)?;
                expects_name = false;
                end = index;
            }
            _ => break,
        }
    }
    (is_type && depth == 0 && !expects_name && ends_annotation(&text[end..])).then_some(end)
}

/// `Some(true)` for a type, `Some(false)` for `null`, `None` for anything else.
fn is_known_type(path: &str, named: bool, nested: bool) -> Option<bool> {
    if BUILTIN_TYPES.contains(&path) || is_numeric_type(path) {
        return Some(true);
    }
    if EMPTY_TYPES.contains(&path) {
        return Some(false);
    }
    let mut segments = path
        .rsplit(['.', ':'])
        .filter(|segment| !segment.is_empty());
    let name = segments.next()?;
    let modules_are_plain = segments.all(|module| {
        module
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            && module.len() <= 20
    });
    if !(named || nested) || !modules_are_plain || !name.starts_with(|ch: char| ch.is_uppercase()) {
        return None;
    }
    let mut is_credential = false;
    let mut start = 0;
    let bytes = name.as_bytes();
    for at in 1..=bytes.len() {
        if at < bytes.len() && !bytes[at].is_ascii_uppercase() {
            continue;
        }
        let word = name[start..at].to_ascii_lowercase();
        if CREDENTIAL_WORDS.contains(&word.as_str()) {
            is_credential = true;
        } else if !TYPE_WORDS.contains(&word.as_str()) {
            return None;
        }
        start = at;
    }
    (is_credential || nested).then_some(true)
}

/// `token: AccessToken 9944…`: the word names a scheme and the value follows.
pub(super) fn is_scheme(word: &str) -> bool {
    ["bearer", "basic", "digest", "token", "key"]
        .iter()
        .any(|scheme| word.eq_ignore_ascii_case(scheme))
        || (word.len() <= 40
            && !BUILTIN_TYPES.contains(&word)
            && is_known_type(word, true, false) == Some(true))
}

/// `u8`, `i64`, `usize`, `f32`.
fn is_numeric_type(name: &str) -> bool {
    match name.split_at_checked(1) {
        Some(("i" | "u", width)) => matches!(width, "8" | "16" | "32" | "64" | "128" | "size"),
        Some(("f", width)) => matches!(width, "32" | "64"),
        _ => false,
    }
}

fn word_len(text: &str) -> usize {
    text.bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .count()
}

/// `aws::Credentials`, `http.Cookie`.
fn path_len(text: &str) -> usize {
    let mut length = word_len(text);
    loop {
        let rest = &text[length..];
        let separator = if rest.starts_with("::") {
            2
        } else if rest.starts_with('.') {
            1
        } else {
            return length;
        };
        let word = word_len(&rest[separator..]);
        if word == 0 {
            return length;
        }
        length += separator + word;
    }
}

/// True when `rest` can follow a type: the end of the line, an initializer, or
/// a delimiter that is not itself the middle of a word.
fn ends_annotation(rest: &str) -> bool {
    let spaced = rest.trim_start_matches([' ', '\t']);
    let Some(first) = spaced.chars().next() else {
        return true;
    };
    let after = &spaced[first.len_utf8()..];
    let continues = after.starts_with(|ch: char| ch.is_alphanumeric());
    match first {
        '\n' | '\r' => true,
        '=' => !after.starts_with('=') && (spaced.len() < rest.len() || !continues),
        ',' | ';' => {
            // `{token:string,user:User}`.
            let name = word_len(after);
            !continues || after[name..].trim_start_matches('?').starts_with(':')
        }
        ')' | ']' | '}' | '>' | '`' | '"' | '\'' => !continues,
        '#' => spaced.len() < rest.len(),
        '/' => spaced.len() < rest.len() && after.starts_with(['/', '*']),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Values that wrap something
// ---------------------------------------------------------------------------

/// End of `Name { … }` or `Name(…)` at the start of `text`: a printed value or
/// a constructor call. A `(…)` must close on its line.
pub(super) fn group_end(text: &str) -> Option<usize> {
    if !text.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_') {
        return None;
    }
    let text = prefix(text, MAX_GROUP);
    let name = path_len(text);
    let rest = &text[name..];
    let opening = name + usize::from(rest.starts_with(" {"));
    let is_block = match text.as_bytes().get(opening)? {
        b'{' => true,
        b'(' => false,
        _ => return None,
    };
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (at, ch) in text[opening..].char_indices() {
        if std::mem::take(&mut escaped) {
            continue;
        }
        match (ch, quote) {
            ('\\', _) => escaped = true,
            ('\n', _) if !is_block => return None,
            (_, Some(open)) if ch == open => quote = None,
            (_, Some(_)) => {}
            ('"' | '\'', None) => quote = Some(ch),
            ('(' | '{' | '[', None) => depth += 1,
            (')' | '}' | ']', None) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(opening + at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// `token: Token { kind: Eof }` prints a syntax node, not a credential.
pub(super) fn is_plain_struct(group: &str, named: bool) -> bool {
    let name = path_len(group);
    let contents = &group[name..];
    contents.trim_start().starts_with('{')
        && is_known_type(&group[..name], named, false) == Some(true)
        && !contents.contains(['"', '\'', '`'])
        && first_odd_word(contents, false).is_none()
}

/// `token = lexer.next().unwrap();` is code. A call with a quoted argument, or
/// with an argument that is not an ordinary name, may carry a literal secret.
pub(super) fn is_plain_call(text: &str) -> bool {
    static CALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"\A(?:await |&|\*)?([A-Za-z_]\w*(?:(?:\.|::)[A-Za-z_]\w*)*)\(([^"'`\r\n]*)\)[?;,.)\]} \t]*\z"#,
        )
        .expect("call pattern compiles")
    });
    let Some(line) = bounded_line(text) else {
        return false;
    };
    CALL.captures(line).is_some_and(|call| {
        first_odd_word(&call[1], true).is_none() && first_odd_word(&call[2], false).is_none()
    })
}

/// The rest of the line, unless it is too long for an exemption.
pub(super) fn bounded_line(text: &str) -> Option<&str> {
    let window = prefix(text, MAX_EXEMPT);
    match window.find(['\n', '\r']) {
        Some(end) => Some(&window[..end]),
        None => (window.len() == text.len()).then_some(window),
    }
}

// ---------------------------------------------------------------------------
// Operators, paths, references, and prose
// ---------------------------------------------------------------------------

/// `::refresh_keeps_token`, `::{Store, tests}`: the name is a module.
pub(super) fn is_module_path(text: &str) -> bool {
    let Some(mut rest) = prefix(text, MAX_EXEMPT).strip_prefix("::") else {
        return false;
    };
    if rest.is_empty() || rest.starts_with(|ch: char| ch.is_whitespace() || "{*<".contains(ch)) {
        return true;
    }
    loop {
        let length = word_len(rest);
        if length == 0 || first_odd_word(&rest[..length], true).is_some() {
            return false;
        }
        rest = &rest[length..];
        match rest.strip_prefix("::") {
            Some(more) if more.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_') => {
                rest = more;
            }
            Some(_) => return true,
            None => break,
        }
    }
    if rest.starts_with('(') {
        return bounded_line(rest).is_some_and(|line| {
            !line.contains(['"', '\'']) && first_odd_word(line, false).is_none()
        });
    }
    !rest.starts_with(['@', '#', '$', '%', '^', '~', '\\', '/', '+', '-'])
}

/// `==0.20.1`: a pinned package version.
pub(super) fn is_version_pin(text: &str) -> bool {
    static PIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"\A[0-9]{1,4}(?:\.(?:\*|[0-9]{1,8}(?:(?:a|b|rc)[0-9]{1,3})?|(?:post|dev)[0-9]{1,8})){1,5}(?:[\s;,\\)\]"']|\z)"#,
        )
        .expect("version pattern compiles")
    });
    PIN.is_match(prefix(text, MAX_EXEMPT))
}

/// `--token-file`, `DB_PASSWORD_FILE`: the name says where the secret is.
pub(super) fn names_a_location(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["file", "path", "dir", "env", "stdin"].iter().any(|place| {
        name.strip_suffix(place)
            .is_some_and(|rest| rest.ends_with(['-', '_']))
    })
}

/// An absolute, home or dot-relative path in ordinary file-name characters. A
/// single component must also be a word: `/x9Qw7Lm` is a password with a slash.
pub(super) fn is_plain_path(value: &str) -> bool {
    let is_rooted = ["/", "~/", "./", "../"]
        .iter()
        .any(|root| value.starts_with(root));
    let mut components = value
        .split('/')
        .filter(|part| !matches!(*part, "" | "~" | "." | ".."));
    is_rooted
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | '~'))
        && match (components.next(), components.next()) {
            (Some(only), None) => first_odd_word(only, true).is_none(),
            _ => true,
        }
}

/// A reference to a secret, a documentation placeholder, or a mask.
pub(super) fn is_reference_or_mask(value: &str) -> bool {
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"^(?:\$([A-Z_][A-Z0-9_]*)|\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$\{\{[^}\n]*\}\}|%([A-Z_][A-Z0-9_]*)%|<([A-Za-z][A-Za-z _-]*)>|[*•]{3,})[\s,;.)\]}'"]*$"#,
        )
        .expect("reference pattern compiles")
    });
    if value.len() > MAX_EXEMPT {
        return false;
    }
    let Some(found) = REFERENCE.captures(value) else {
        return false;
    };
    if let Some(placeholder) = found.get(4) {
        return placeholder
            .as_str()
            .split([' ', '_', '-'])
            .all(is_uniform_word);
    }
    (1..=3)
        .find_map(|group| found.get(group))
        .is_none_or(|name| first_odd_word(name.as_str(), true).is_none())
}

/// `TOKEN`, `token`, or `Token`, unlike `LiveKey`.
fn is_uniform_word(word: &str) -> bool {
    let tail = word.get(1..).unwrap_or_default();
    word.len() <= 20
        && (word.bytes().all(|byte| byte.is_ascii_uppercase())
            || tail.bytes().all(|byte| byte.is_ascii_lowercase()))
}

/// Values that say "no value here". `****` is another tool's mask.
pub(super) fn is_absent(value: &str) -> bool {
    static NOT_A_VALUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?:None|null|nil|undefined|true|false|\(none\)|\(null\)|\(unset\))[\s,;.)\]}]*$",
        )
        .expect("absent value pattern compiles")
    });
    value.len() <= MAX_EXEMPT && NOT_A_VALUE.is_match(value)
}

/// Validation messages about a field (`password: must be at least 8 …`).
pub(super) fn starts_a_message(text: &str) -> bool {
    static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?i:(?:must|should|cannot|can't|may) (?:be|not|contain|have|match|include)\b|(?:is|was|has) (?:required|invalid|missing|too|not|incorrect|empty|expired|been)\b|too (?:short|long|weak)\b|not (?:found|set|provided|valid)\b|(?:required|missing|invalid|incorrect|expected|expired|unexpected|unknown)[,;.!)]?(?:\s|$))",
        )
        .expect("diagnostic pattern compiles")
    });
    DIAGNOSTIC.is_match(prefix(text, MAX_EXEMPT))
}

/// Help text after a flag (`--token is required`).
pub(super) fn is_flag_prose(text: &str) -> bool {
    static FLAG_PROSE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?i:flags?|options?|arguments?|parameters?|is|was|and|or|must|cannot|requires?|with|to|for|not|instead|found)[,;.)]?(?:\s|$)",
        )
        .expect("flag prose pattern compiles")
    });
    FLAG_PROSE.is_match(prefix(text, MAX_EXEMPT))
}

/// An API path in a JSON string.
pub(super) fn is_path_value(value: &str) -> bool {
    static PATH_VALUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:~|\.{1,2})?(?:/[\w.-]+){2,}/?[,;)]*$|^(?:~|\.{1,2})/[\w.-]+[,;)]*$")
            .expect("path pattern compiles")
    });
    value.len() <= MAX_EXEMPT && PATH_VALUE.is_match(value)
}
