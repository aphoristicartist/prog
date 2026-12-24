//! Credential scanning for free text and for strings inside JSON payloads.
//!
//! Every rule reports byte ranges, so one secret costs only itself: the text
//! around it stays readable evidence. Two families of rules exist:
//!
//! - *Shapes* are recognizable on their own (vendor token prefixes, JWTs, PEM
//!   blocks, URL userinfo, `Bearer`/`Basic` credentials, `curl -u`).
//! - *Pairs* need a sensitive name next to the value (`password: …`,
//!   `API_KEY=…`, `--token …`, `"secret": …`).
//!
//! When a rule cannot tell a secret from ordinary text it redacts. The
//! exemptions below cover text that cannot be a credential: module paths,
//! comparisons, type annotations, `None`, `<PLACEHOLDER>`, and `$ENV_NAMES`.

use std::sync::LazyLock;

use regex::Regex;

use super::normalize_field;

/// Marker written into free text by the text layer.
pub(super) const TEXT_MARKER: &str = "[REDACTED:observed_text_secret]";
/// Marker written into JSON strings by the persistence value scan.
pub(super) const VALUE_MARKER: &str = "[REDACTED:value_secret]";

/// How far back a line is scanned to learn whether a name sits inside quotes.
const QUOTE_LOOKBACK: usize = 1024;

/// Which boundary is scanning. Both share all rules. The JSON value layer is
/// also applied to arbitrary API data, so a *weak* name (`token`, `session`,
/// `cookie`) needs a credential-sized value there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layer {
    Text,
    Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TextSecretRange {
    pub(super) value_start: usize,
    pub(super) value_end: usize,
    /// The replaced value was an unquoted JSON value; quote the marker.
    pub(super) wrap_marker: bool,
    /// Already-redacted text. It is counted as redaction evidence, so a
    /// capture of a redacted log cannot regain absence-proof rights, and it is
    /// left byte-for-byte unchanged.
    pub(super) evidence: bool,
}

impl TextSecretRange {
    fn new(value_start: usize, value_end: usize) -> Self {
        Self {
            value_start,
            value_end,
            wrap_marker: false,
            evidence: false,
        }
    }
}

/// How a sensitive name constrains its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameClass {
    /// Passwords and secrets: any length, may contain spaces.
    Phrase,
    /// Keys and authorization data: any length, one word.
    Key,
    /// Also ordinary programming vocabulary: `token`, `session`, `cookie`.
    Weak,
}

const PHRASE_KEYWORDS: &[&str] = &["password", "passwd", "passphrase", "secret", "pwd"];
const WEAK_KEYWORDS: &[&str] = &["token", "session", "cookie"];

/// Sensitive names in normalized form.
#[derive(Debug, Clone, Default)]
pub(super) struct SecretNames {
    /// Built-in names.
    pub(super) defaults: Vec<String>,
    /// Names configured by the user or a source profile.
    pub(super) extra: Vec<String>,
    /// Names that are never sensitive, compared exactly.
    pub(super) allowlist: Vec<String>,
}

impl SecretNames {
    fn classify(&self, name: &str) -> Option<NameClass> {
        let normalized = normalize_field(name);
        if normalized.is_empty() || self.allowlist.contains(&normalized) {
            return None;
        }
        let contains = |keyword: &str| normalized.contains(keyword);
        if self.extra.iter().any(|keyword| contains(keyword)) {
            return Some(NameClass::Phrase);
        }
        let mut found = None;
        for keyword in self.defaults.iter().filter(|keyword| contains(keyword)) {
            let class = if PHRASE_KEYWORDS.contains(&keyword.as_str()) {
                NameClass::Phrase
            } else if WEAK_KEYWORDS.contains(&keyword.as_str()) {
                NameClass::Weak
            } else {
                NameClass::Key
            };
            match (class, found) {
                (NameClass::Phrase, _) => return Some(NameClass::Phrase),
                (NameClass::Weak, Some(_)) => {}
                _ => found = Some(class),
            }
        }
        found
    }

    /// Classify the name at `start..end`, joining the two-word spellings of a
    /// key (`API key: …`, `private key: …`).
    fn classify_at(&self, input: &str, start: usize, end: usize) -> Option<NameClass> {
        let name = &input[start..end];
        if let Some(class) = self.classify(name) {
            return Some(class);
        }
        if !name.eq_ignore_ascii_case("key") {
            return None;
        }
        let before = input[..start].strip_suffix(' ')?;
        let word_start = before
            .bytes()
            .rposition(|byte| !byte.is_ascii_alphabetic())
            .map_or(0, |index| index + 1);
        let word = &before[word_start..];
        ["api", "access", "private", "signing"]
            .iter()
            .any(|prefix| word.eq_ignore_ascii_case(prefix))
            .then(|| self.classify(&format!("{word}_key")))
            .flatten()
    }

    pub(super) fn is_sensitive(&self, name: &str) -> bool {
        self.classify(name).is_some()
    }
}

/// Every credential range in `input`, sorted and non-overlapping.
pub(super) fn secret_ranges(
    input: &str,
    names: &SecretNames,
    layer: Layer,
) -> Vec<TextSecretRange> {
    let mut ranges = name_value_ranges(input, names, layer);
    ranges.extend(named_entry_ranges(input, names));
    ranges.extend(shape_ranges(input));
    // Counting bare markers keeps a re-captured redacted log from looking
    // like a complete, never-redacted capture.
    ranges.extend(
        MARKER
            .find_iter(input)
            .map(|found| TextSecretRange::new(found.start(), found.end())),
    );
    let mut merged = merge_text_ranges(ranges);
    for range in &mut merged {
        range.evidence = is_only_markers(&input[range.value_start..range.value_end]);
    }
    merged
}

/// Sort and coalesce overlapping ranges so callers can walk them once.
fn merge_text_ranges(mut ranges: Vec<TextSecretRange>) -> Vec<TextSecretRange> {
    ranges.sort_by_key(|range| (range.value_start, range.value_end));
    let mut merged: Vec<TextSecretRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.value_start < last.value_end => {
                last.value_end = last.value_end.max(range.value_end);
            }
            _ => merged.push(range),
        }
    }
    merged
}

static MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[REDACTED(?::[A-Za-z0-9_]+)?\]").expect("marker pattern"));

/// `text` without any redaction marker.
pub(super) fn strip_markers(text: &str) -> std::borrow::Cow<'_, str> {
    MARKER.replace_all(text, "")
}

fn is_only_markers(text: &str) -> bool {
    text.contains("[REDACTED")
        && strip_markers(text)
            .chars()
            .all(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | ',' | ';' | '\\'))
}

// ---------------------------------------------------------------------------
// Shapes: credentials recognizable without a name next to them.
// ---------------------------------------------------------------------------

fn shape_ranges(input: &str) -> Vec<TextSecretRange> {
    let mut ranges = vendor_token_ranges(input);
    ranges.extend(pem_ranges(input));
    ranges.extend(userinfo_ranges(input));
    ranges.extend(user_flag_ranges(input));
    ranges.extend(
        JWT.find_iter(input)
            .map(|found| TextSecretRange::new(found.start(), found.end())),
    );
    ranges.extend(
        BEARER
            .captures_iter(input)
            .filter_map(|captures| captures.get(1))
            .map(|found| TextSecretRange::new(found.start(), found.end())),
    );
    ranges.extend(
        BASIC
            .captures_iter(input)
            .filter_map(|captures| captures.get(1))
            .filter(|found| decodes_to_user_and_password(found.as_str()))
            .map(|found| TextSecretRange::new(found.start(), found.end())),
    );
    ranges
}

/// Prefix-anchored credential formats issued by common vendors. They are
/// recognized on their own, without a `name=value` context, because tools
/// print them in free text (`git push using ghp_…`, `key=sk_live_…`). When a
/// pattern has a capture group, only the group is the secret.
static VENDOR_TOKEN_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // GitHub personal, OAuth, user-to-server, server-to-server, refresh.
        r"\b(?:gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{22,255})\b",
        // AWS access key ids.
        r"\b(?:AKIA|ASIA|ABIA|ACCA)[A-Z0-9]{16}\b",
        // Anthropic API and admin keys.
        r"\bsk-ant-(?:api|admin)[0-9]{2}-[A-Za-z0-9_-]{20,}",
        // OpenAI project/service/admin keys and the legacy marker form.
        r"\bsk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}",
        r"\bsk-[A-Za-z0-9]{20}T3BlbkFJ[A-Za-z0-9]{20}\b",
        // Slack bot, user, app, refresh, configuration, and app-level tokens.
        r"\bxox[a-z]-[A-Za-z0-9-]{10,}",
        r"\bxoxe\.xox[a-z]-[A-Za-z0-9-]{10,}",
        r"\bxapp-[0-9]+-[A-Za-z0-9-]{10,}",
        // Slack webhook URLs: the path is the credential.
        r"\bhooks\.slack\.com\\?/(?:services|workflows|triggers)\\?/([A-Za-z0-9_\\/-]{16,})",
        // Stripe secret and restricted keys, and webhook signing secrets.
        r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{20,}",
        r"\bwhsec_[A-Za-z0-9+/]{16,}={0,2}",
        // GitLab personal access tokens.
        r"\bglpat-[A-Za-z0-9_-]{20,}",
        // npm access tokens.
        r"\bnpm_[A-Za-z0-9]{36}\b",
        // Google API keys.
        r"\bAIza[0-9A-Za-z_-]{35}",
        // Hugging Face access tokens.
        r"\bhf_[A-Za-z0-9]{34,}",
        // SendGrid API keys.
        r"\bSG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}",
        // Azure storage and service bus keys, and shared access signatures.
        r#"(?i)\b(?:Account|SharedAccess)_?Key\\?["']?\s*[=:]\s*\\?["']?([A-Za-z0-9+/]{32,}={0,2})"#,
        r"(?i)[?&]sig=([A-Za-z0-9%+/]{20,}={0,2})",
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("vendor token pattern compiles"))
    .collect()
});

/// AWS secret access keys have no prefix. Only a 40-character base64 run that
/// follows AWS context on the same line qualifies, and it must mix upper- and
/// lowercase letters so lowercase hex digests (for example Git object ids)
/// are not mistaken for secrets.
static AWS_SECRET_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i:aws|akia|asia)[^\n]{0,100}?(?:^|[^A-Za-z0-9/+])([A-Za-z0-9/+]{40})(?:[^A-Za-z0-9/+=]|$)",
    )
    .expect("AWS secret context pattern compiles")
});

/// A JSON object, base64url-encoded, followed by at least two more segments.
static JWT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"eyJ[A-Za-z0-9_=-]*\.eyJ[A-Za-z0-9_=-]*\.[A-Za-z0-9_=-]{8,}|eyJ[A-Za-z0-9_=-]{16,}(?:\.[A-Za-z0-9_=-]*){3}\.[A-Za-z0-9_=-]{8,}",
    )
    .expect("JWT pattern compiles")
});

/// A path after the word `bearer` is not a token, so the first byte may not be
/// a separator; later ones may, because base64 contains `/`.
static BEARER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bbearer[ \t]+([A-Za-z0-9_~+-][A-Za-z0-9._~+/=-]{15,})")
        .expect("bearer pattern compiles")
});

static BASIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bbasic[ \t]+([A-Za-z0-9+/_-]{4,}={0,2})").expect("basic pattern compiles")
});

/// "Basic authentication" is prose. A Basic credential is base64 of
/// `user:password`, which can be checked instead of guessed.
fn decodes_to_user_and_password(candidate: &str) -> bool {
    let mut bits = 0u32;
    let mut width = 0u32;
    let mut decoded = Vec::with_capacity(candidate.len());
    for byte in candidate.bytes().take_while(|byte| *byte != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            _ => 63,
        };
        bits = bits << 6 | u32::from(value);
        width += 6;
        if width >= 8 {
            width -= 8;
            decoded.push((bits >> width) as u8);
            bits &= (1 << width) - 1;
        }
    }
    decoded.contains(&b':') && !decoded.iter().any(u8::is_ascii_control)
}

pub(super) fn vendor_token_ranges(input: &str) -> Vec<TextSecretRange> {
    let mut ranges = Vec::new();
    for pattern in VENDOR_TOKEN_PATTERNS.iter() {
        if pattern.captures_len() == 1 {
            ranges.extend(
                pattern
                    .find_iter(input)
                    .map(|found| TextSecretRange::new(found.start(), found.end())),
            );
        } else {
            ranges.extend(
                pattern
                    .captures_iter(input)
                    .filter_map(|captures| captures.get(1))
                    .map(|found| TextSecretRange::new(found.start(), found.end())),
            );
        }
    }
    let mut search = 0;
    while let Some(captures) = AWS_SECRET_CONTEXT.captures_at(input, search) {
        let (Some(whole), Some(secret)) = (captures.get(0), captures.get(1)) else {
            break;
        };
        let candidate = secret.as_str();
        if candidate.bytes().any(|byte| byte.is_ascii_uppercase())
            && candidate.bytes().any(|byte| byte.is_ascii_lowercase())
        {
            ranges.push(TextSecretRange::new(secret.start(), secret.end()));
        }
        search = secret.end().max(whole.start() + 1);
    }
    ranges
}

static PEM_EDGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"-{4,5} ?(BEGIN|END) [A-Z0-9 ]*(?:KEY|CERTIFICATE|PARAMETERS|PARAMS|KEY BLOCK|REQUEST) ?-{4,5}",
    )
    .expect("PEM pattern compiles")
});

/// PEM blocks, from the BEGIN line through the END line. A capture can hold
/// only one of the two lines; the key material next to it is still secret.
fn pem_ranges(input: &str) -> Vec<TextSecretRange> {
    let edges: Vec<(usize, usize, bool)> = PEM_EDGE
        .captures_iter(input)
        .filter_map(|captures| {
            let whole = captures.get(0)?;
            Some((
                whole.start(),
                whole.end(),
                captures.get(1)?.as_str() == "BEGIN",
            ))
        })
        .collect();
    let mut ranges = Vec::new();
    let mut index = 0;
    while let Some(&(start, end, begins)) = edges.get(index) {
        index += 1;
        if !begins {
            let body_start = pem_body_start(input, start);
            if body_start < start {
                ranges.push(TextSecretRange::new(body_start, end));
            }
            continue;
        }
        match edges.get(index) {
            Some(&(_, block_end, false)) => {
                ranges.push(TextSecretRange::new(start, block_end));
                index += 1;
            }
            _ => {
                let body_end = pem_body_end(input, end);
                if body_end > end {
                    ranges.push(TextSecretRange::new(start, body_end));
                }
            }
        }
    }
    ranges
}

/// The key material on one line of a PEM body. Log prefixes may precede it.
fn pem_line_width(line: &str) -> Option<usize> {
    let last = line.split_whitespace().next_back()?;
    last.bytes()
        .all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'\\' | b'"')
        })
        .then_some(last.len())
}

/// End of the body that follows an unterminated BEGIN line. Body lines share
/// one width; a shorter line is the last one.
fn pem_body_end(input: &str, begin_end: usize) -> usize {
    let mut end = begin_end;
    let mut width = None;
    let mut offset = begin_end;
    for line in input[begin_end..].split_inclusive('\n') {
        let line_end = offset + line.trim_end().len();
        offset += line.len();
        let text = line.trim();
        let is_header = ["Proc-Type:", "DEK-Info:", "Version:", "Comment:", "Hash:"]
            .iter()
            .any(|name| text.contains(name));
        if text.is_empty() || is_header {
            continue;
        }
        match (pem_line_width(text), width) {
            (Some(found), None) if found >= 16 => {
                width = Some(found);
                end = line_end;
            }
            (Some(found), Some(expected)) if found >= expected => end = line_end,
            (Some(_), Some(_)) => return line_end,
            _ => break,
        }
    }
    end
}

/// Start of the body that precedes an END line whose BEGIN was not captured.
fn pem_body_start(input: &str, end_start: usize) -> usize {
    let mut start = end_start;
    let mut offset = end_start;
    let mut closest = true;
    for line in input[..end_start].split_inclusive('\n').rev() {
        offset -= line.len();
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        match pem_line_width(text) {
            Some(width) if width >= 16 || closest => {
                start = offset + (line.len() - line.trim_start().len());
            }
            _ => break,
        }
        closest = false;
    }
    start
}

static URL_REST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([A-Za-z][A-Za-z0-9+.-]*):(?://|\\/\\/)([^\s"'<>`]+)"#)
        .expect("URL pattern compiles")
});

/// Passwords in URL userinfo, for any scheme (`postgres://user:pw@host`).
/// The user name and host stay visible.
fn userinfo_ranges(input: &str) -> Vec<TextSecretRange> {
    let mut ranges = Vec::new();
    for captures in URL_REST.captures_iter(input) {
        let (Some(scheme), Some(rest)) = (captures.get(1), captures.get(2)) else {
            continue;
        };
        let text = rest.as_str();
        if text.starts_with('[') && !text.contains("@[") && !text.starts_with("[REDACTED") {
            // IPv6 literal: its colons are not a userinfo separator.
            continue;
        }
        let Some(first_at) = text.find('@') else {
            continue;
        };
        let authority_end = text.find(['/', '?', '#']).unwrap_or(text.len());
        let is_web = matches!(
            scheme.as_str().to_ascii_lowercase().as_str(),
            "http" | "https" | "ws" | "wss" | "ftp" | "git" | "ssh"
        );
        let at = if first_at < authority_end {
            // A database URL has no `@` in its path, so a later one belongs to
            // an unescaped password.
            let limit = if is_web {
                authority_end
            } else {
                text.find('?').unwrap_or(text.len())
            };
            text[..limit].rfind('@').unwrap_or(first_at)
        } else {
            // `user:pa/ss@host`: the text after the colon is not a port.
            let port = text[..authority_end]
                .split_once(':')
                .map_or("", |(_, port)| port);
            if port.is_empty()
                || port.bytes().all(|byte| byte.is_ascii_digit())
                || port.starts_with(['{', '$', '<', '%', ':'])
            {
                continue;
            }
            text[..text.find('?').unwrap_or(text.len())]
                .rfind('@')
                .unwrap_or(first_at)
        };
        let secret = match text.find(':') {
            Some(colon) if colon < first_at => colon + 1..at,
            // A long user name with digits is a token used as the user name.
            _ if first_at >= 20 && text[..first_at].bytes().any(|b| b.is_ascii_digit()) => {
                0..first_at
            }
            _ => continue,
        };
        if secret.is_empty() || is_reference_or_mask(&text[secret.clone()]) {
            continue;
        }
        ranges.push(TextSecretRange::new(
            rest.start() + secret.start,
            rest.start() + secret.end,
        ));
    }
    ranges
}

static USER_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?m)(?:^|[\s"'\[,(])(?:-u|-U|--user|--proxy-user)(?:[ \t]+|=|["'],\s*|)(?:"[^":\n]*:([^"\n]+)"|'[^':\n]*:([^'\n]+)'|[^\s:"'/=]+:([^\s"']+))"#,
    )
    .expect("user flag pattern compiles")
});
static HTTP_CLIENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:curl|wget|https?|httpie|xh|lftp)\b").expect("client pattern")
});
static OWNER_FLAG_TOOL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:docker|podman|nerdctl|kubectl|rsync|git|chroot|sudo|sort)\b")
        .expect("owner tool pattern")
});

/// `curl -u user:password` inside a command line.
fn user_flag_ranges(input: &str) -> Vec<TextSecretRange> {
    USER_FLAG
        .captures_iter(input)
        .filter_map(|captures| {
            let whole = captures.get(0)?;
            let secret = (1..=3).find_map(|group| captures.get(group))?;
            let pair = whole.as_str().trim_end_matches(['"', '\'']);
            let user = pair[..pair.len() - secret.len() - 1]
                .rsplit([' ', '\t', '=', '"', '\''])
                .next()
                .unwrap_or_default();
            is_user_password(line_before(input, whole.start()), user, secret.as_str())
                .then(|| TextSecretRange::new(secret.start(), secret.end()))
        })
        .collect()
}

/// True when `user:password` after a `-u`/`--user` flag is a login. The same
/// flag names a uid and gid for container tools, so those spellings are left
/// alone unless `command` is an HTTP client.
pub(super) fn is_user_password(command: &str, user: &str, password: &str) -> bool {
    if password.is_empty() || is_reference_or_mask(password) || is_only_markers(password) {
        return false;
    }
    HTTP_CLIENT.is_match(command)
        || !(OWNER_FLAG_TOOL.is_match(command)
            || user == password
            || password.bytes().all(|byte| byte.is_ascii_digit())
            || password.starts_with(['/', '\\', ':']))
}

/// True when a list item after a sensitive flag is the next option, not the
/// flag's value: `--long-option` or `-x`.
pub(super) fn is_next_option(text: &str) -> bool {
    static OPTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:--[a-z][a-z0-9-]*(?:=.*)?|-[A-Za-z])$").expect("option pattern compiles")
    });
    OPTION.is_match(text)
}

// ---------------------------------------------------------------------------
// Pairs: a sensitive name followed by a value.
// ---------------------------------------------------------------------------

/// `{"name": "DB_PASSWORD", "value": "…"}` and its YAML form, as printed for
/// container environments: the name is itself a value.
fn named_entry_ranges(input: &str, names: &SecretNames) -> Vec<TextSecretRange> {
    static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#""(?:name|key)"\s*:\s*"([\w.-]+)"\s*,\s*"value"\s*:\s*"((?:[^"\\]|\\.)+)|\b(?:name|key):[ \t]*["']?([\w.-]+)["']?[ \t]*\r?\n[ \t]*value:[ \t]*["']?([^\s"'][^\r\n"']*)"#,
        )
        .expect("named entry pattern compiles")
    });
    ENTRY
        .captures_iter(input)
        .filter_map(|captures| {
            let name = captures.get(1).or_else(|| captures.get(3))?;
            let value = captures.get(2).or_else(|| captures.get(4))?;
            (names.is_sensitive(name.as_str()) && !is_reference_or_mask(value.as_str()))
                .then(|| TextSecretRange::new(value.start(), value.end()))
        })
        .collect()
}

/// What stands between a name and its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Separator {
    /// `name=value`, `name = value`, `name := value`, `:name => value`.
    Assign,
    /// `name: value`.
    Colon,
    /// `--name value`.
    Flag,
    /// `name == value`: only a quoted literal can be a secret.
    Compare,
}

fn name_value_ranges(input: &str, names: &SecretNames, layer: Layer) -> Vec<TextSecretRange> {
    let mut search = 0usize;
    let mut ranges = Vec::new();
    let mut quoted = next_quoted_sensitive_value(input, search, names);
    while let Some(range) = next_sensitive_text_value(input, search, quoted, names, layer) {
        ranges.push(range);
        search = range.value_end;
        if input
            .as_bytes()
            .get(search)
            .is_some_and(|ch| matches!(ch, b'"' | b'\''))
        {
            search += 1;
        }
        if quoted.is_some_and(|quoted| quoted.value_start < search) {
            quoted = next_quoted_sensitive_value(input, search, names);
        }
    }
    ranges
}

fn next_sensitive_text_value(
    input: &str,
    search: usize,
    quoted: Option<TextSecretRange>,
    names: &SecretNames,
    layer: Layer,
) -> Option<TextSecretRange> {
    let mut index = search.min(input.len());
    while index < input.len() {
        if quoted.is_some_and(|range| index >= range.value_start) {
            return quoted;
        }
        let (key_start, ch) = next_char(input, index)?;
        index = key_start + ch.len_utf8();
        if ch == '['
            && input[key_start..].starts_with("[REDACTED")
            && let Some(marker) = MARKER.find_at(input, key_start)
            && marker.start() == key_start
        {
            index = marker.end();
            continue;
        }
        if !is_text_key_char(ch) || previous_char(input, key_start).is_some_and(is_text_key_char) {
            continue;
        }

        let key_end = consume_while(input, index, is_text_key_char);
        index = key_end;
        let Some(class) = names.classify_at(input, key_start, key_end) else {
            continue;
        };
        let name = Name {
            input,
            start: key_start,
            end: key_end,
            class,
            layer,
        };
        if let Some(range) = name.value_range()
            && range.value_end > range.value_start
        {
            return Some(range);
        }
    }
    quoted
}

/// A sensitive name found in `input`.
struct Name<'a> {
    input: &'a str,
    start: usize,
    end: usize,
    class: NameClass,
    layer: Layer,
}

impl Name<'_> {
    fn text(&self) -> &str {
        &self.input[self.start..self.end]
    }

    fn value_range(&self) -> Option<TextSecretRange> {
        let input = self.input;
        if let Some(range) = self.quoted_list_value() {
            return Some(range);
        }
        let (separator, after) = self.separator()?;
        let start = skip_spaces_and_continuations(input, after);
        let first = *input.as_bytes().get(start)?;
        if matches!(first, b'\n' | b'\r') {
            return self.following_line_value(separator, start);
        }
        if let Some(range) = quoted_literal(input, start) {
            return Some(range);
        }
        if separator == Separator::Compare {
            return None;
        }
        if matches!(first, b'|' | b'>')
            && input[start..line_end(input, start)]
                .trim_end()
                .bytes()
                .skip(1)
                .all(|byte| matches!(byte, b'+' | b'-' | b'0'..=b'9'))
        {
            return self.block_scalar(line_end(input, start));
        }
        if let Some(range) = self.annotated_literal(separator, start) {
            return range;
        }
        let end = self.value_end(separator, start);
        self.accept(separator, start, end)
    }

    /// `"--token", "value"`: an argument vector printed as a list.
    fn quoted_list_value(&self) -> Option<TextSecretRange> {
        if !self.text().starts_with('-') {
            return None;
        }
        let bytes = self.input.as_bytes();
        let quote = *bytes.get(self.end)?;
        if !matches!(quote, b'"' | b'\'')
            || !previous_char(self.input, self.start).is_some_and(|ch| ch == char::from(quote))
        {
            return None;
        }
        let comma = consume_while(self.input, self.end + 1, |ch| ch.is_ascii_whitespace());
        if bytes.get(comma) != Some(&b',') {
            return None;
        }
        let value = consume_while(self.input, comma + 1, |ch| ch.is_ascii_whitespace());
        let range =
            (bytes.get(value) == Some(&quote)).then(|| quoted_value_range(self.input, value))?;
        (!is_next_option(&self.input[range.value_start..range.value_end])).then_some(range)
    }

    fn separator(&self) -> Option<(Separator, usize)> {
        let input = self.input;
        let after_spaces = skip_horizontal_whitespace(input, self.end);
        let rest = &input[after_spaces..];
        let found = |separator, len| Some((separator, after_spaces + len));
        if rest.starts_with("::") || rest.starts_with("://") || rest.starts_with("=~") {
            return None;
        }
        if rest.starts_with("===") {
            return found(Separator::Compare, 3);
        }
        if rest.starts_with("==") {
            return found(Separator::Compare, 2);
        }
        if rest.starts_with("=>") || rest.starts_with(":=") {
            return found(Separator::Assign, 2);
        }
        if rest.starts_with('=') {
            return found(Separator::Assign, 1);
        }
        if rest.starts_with(':') {
            return found(Separator::Colon, 1);
        }
        // `{\"password\": \"…\"}`: a JSON document inside a JSON string.
        let escapes = rest.bytes().take_while(|byte| *byte == b'\\').count();
        if escapes > 0 && rest[escapes..].starts_with(['"', '\'']) {
            let colon = consume_while(input, after_spaces + escapes + 1, |ch| {
                ch.is_ascii_whitespace()
            });
            return match input.as_bytes().get(colon) {
                Some(b':') => Some((Separator::Colon, colon + 1)),
                Some(b'=') => Some((Separator::Assign, colon + 1)),
                _ => None,
            };
        }
        if self.text().starts_with('-')
            && !rest.is_empty()
            && (after_spaces > self.end || rest.starts_with(['\n', '\r']) || escapes > 0)
        {
            return found(Separator::Flag, 0);
        }
        None
    }

    /// A type annotation (`token: &str`, `session: Session`) is not a value,
    /// but a literal assigned after it is. Returns `None` when `start` is not
    /// an annotation.
    fn annotated_literal(
        &self,
        separator: Separator,
        start: usize,
    ) -> Option<Option<TextSecretRange>> {
        if separator != Separator::Colon {
            return None;
        }
        let rest = &self.input[start..];
        let annotation = BUILTIN_TYPE.find(rest).or_else(|| {
            // `token: AuthToken` names a type. A password is never exempt on
            // its spelling alone.
            let found = NAMED_TYPE.captures(rest)?.get(1)?;
            let name = normalize_field(found.as_str());
            (self.class != NameClass::Phrase
                && WEAK_KEYWORDS
                    .iter()
                    .chain(["key", "credential", "authorization"].iter())
                    .any(|keyword| name.contains(keyword)))
            .then_some(found)
        })?;
        let mut after = start + annotation.end();
        // Skip generic arguments and lifetimes up to an initializer.
        while let Some((at, ch)) = next_char(self.input, after) {
            match ch {
                '=' => {
                    let value = skip_horizontal_whitespace(self.input, at + 1);
                    return Some(quoted_literal(self.input, value));
                }
                ',' | ';' | ')' | '{' | '\n' | '\r' => break,
                _ => after = at + ch.len_utf8(),
            }
        }
        Some(None)
    }

    fn accept(&self, separator: Separator, start: usize, end: usize) -> Option<TextSecretRange> {
        let input = self.input;
        let value = &input[start..end];
        if is_only_markers(value) {
            return Some(TextSecretRange::new(start, end));
        }
        if is_reference_or_mask(value) || NOT_A_VALUE.is_match(value) {
            return None;
        }
        // These patterns are anchored at the value, so the long tail of a
        // minified capture is never rescanned per name.
        let rest = &input[start..];
        if separator == Separator::Colon && DIAGNOSTIC.is_match(rest)
            || separator == Separator::Flag && FLAG_PROSE.is_match(rest)
        {
            return None;
        }
        if separator == Separator::Assign
            && previous_char(input, start) == Some(' ')
            && CALL_EXPRESSION.is_match(rest)
        {
            return None;
        }
        if (matches!(self.text(), "PWD" | "OLDPWD") && value.starts_with('/'))
            || (names_a_location(self.text()) && is_plain_path(value))
        {
            // The shell's working directory, not a password.
            return None;
        }
        if self.class == NameClass::Weak && !value.bytes().any(|byte| byte.is_ascii_alphanumeric())
        {
            return None;
        }
        if self.layer == Layer::Value {
            // Markers do not count: a value that was too short before a rule
            // redacted part of it is still too short afterwards.
            if self.class == NameClass::Weak && strip_markers(value).len() < 8 {
                return None;
            }
            if self.class != NameClass::Phrase && PATH_VALUE.is_match(value) {
                return None;
            }
        }
        Some(TextSecretRange::new(start, end))
    }

    fn value_end(&self, separator: Separator, start: usize) -> usize {
        let input = self.input;
        if matches!(previous_char(input, self.start), Some('?' | '&'))
            && separator == Separator::Assign
        {
            return consume_while(input, start, |ch| {
                !ch.is_whitespace() && !matches!(ch, '&' | '#' | '"' | '\'' | '<' | '>' | '`')
            });
        }
        let normalized = normalize_field(self.text());
        let is_header = separator == Separator::Colon
            && (normalized.contains("authorization")
                || normalized.contains("cookie")
                || normalized == "bearer");
        let spans_words = self.class == NameClass::Phrase
            && matches!(separator, Separator::Assign | Separator::Colon);
        let end = if is_header {
            line_end(input, start)
        } else {
            let limit = if spans_words {
                input.len()
            } else {
                token_end(input, start)
            };
            NEXT_PAIR
                .find(&input[start..limit])
                .map_or(limit, |next| start + next.start())
        };
        let end = self.closing_quote(start, end).unwrap_or(end);
        start + input[start..end].trim_end().len()
    }

    /// When the name sits inside a quoted string, its value cannot extend past
    /// the string (`-H 'X-Api-Key: …' https://host`). A JSON-escaped newline
    /// ends the value too.
    fn closing_quote(&self, start: usize, end: usize) -> Option<usize> {
        let input = self.input;
        let bytes = input.as_bytes();
        let quote = enclosing_quote(input, self.start)?;
        let mut index = start;
        while index < end {
            match bytes[index] {
                b'\\' if quote == b'"' && matches!(bytes.get(index + 1), Some(b'n' | b'r')) => {
                    return Some(index);
                }
                b'\\' => index += 2,
                byte if byte == quote
                    && bytes.get(index + 1).is_none_or(|next| {
                        next.is_ascii_whitespace()
                            || matches!(
                                next,
                                b',' | b';' | b':' | b')' | b']' | b'}' | b'>' | b'.' | b'\\'
                            )
                    }) =>
                {
                    return Some(index);
                }
                _ => index += 1,
            }
        }
        None
    }

    /// The value starts on the next line (`password:\n  value`).
    fn following_line_value(
        &self,
        separator: Separator,
        newline: usize,
    ) -> Option<TextSecretRange> {
        let input = self.input;
        if separator == Separator::Compare {
            return None;
        }
        let key_line_start = input[..self.start].rfind('\n').map_or(0, |at| at + 1);
        let key_line = &input[key_line_start..newline];
        let line_start = newline
            + if input[newline..].starts_with("\r\n") {
                2
            } else {
                1
            };
        if line_start > input.len() {
            return None;
        }
        let mut start = skip_horizontal_whitespace(input, line_start);
        let end = line_end(input, start);
        let text = input[start..end].trim_end();
        if text.is_empty() {
            return None;
        }
        if let Some(item) = text.strip_prefix("- ") {
            start += text.len() - item.trim_start().len();
        }
        let text = input[start..end].trim_end();
        if let Some(range) = quoted_literal(input, start) {
            return Some(range);
        }
        if NOT_A_CONTINUATION.is_match(text) {
            return None;
        }
        let one_word = !text.contains(char::is_whitespace);
        let end = start + text.len();
        match (separator, self.class) {
            (Separator::Flag, _) => {
                // One argument per line. Help text indents the description.
                let same_indent =
                    leading_spaces(key_line) == leading_spaces(&input[line_start..end]);
                (key_line.trim() == self.text() && (one_word || same_indent))
                    .then(|| self.accept(separator, start, end))
                    .flatten()
            }
            (_, NameClass::Phrase) => self.accept(separator, start, end),
            (_, NameClass::Key) => self.accept(separator, start, token_end(input, start)),
            (_, NameClass::Weak) => (one_word
                && text.len() >= 8
                && !text
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || matches!(byte, b'-' | b'_')))
            .then(|| self.accept(separator, start, end))
            .flatten(),
        }
    }

    /// A YAML block scalar: every following line indented past the key.
    fn block_scalar(&self, newline: usize) -> Option<TextSecretRange> {
        let input = self.input;
        let key_line_start = input[..self.start].rfind('\n').map_or(0, |at| at + 1);
        let indent = leading_spaces(&input[key_line_start..self.start]);
        let mut offset = newline;
        let mut start = None;
        let mut end = newline;
        for line in input[newline..].split_inclusive('\n') {
            let line_start = offset;
            offset += line.len();
            if line.trim().is_empty() {
                continue;
            }
            let spaces = leading_spaces(line);
            if spaces <= indent {
                break;
            }
            start.get_or_insert(line_start + spaces);
            end = line_start + line.trim_end().len();
        }
        Some(TextSecretRange::new(start?, end))
    }
}

/// Where an unquoted value ends: at the line end, or before a following
/// `name=`, `name: `, or `--flag`.
static NEXT_PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"[\r\n]|(?:\s+|\s*[;&]\s*|,\s+)(?:--?[A-Za-z][\w-]*|["']?[A-Za-z_][\w.-]*["']?\s?(?:=[^=]|:\s))"#,
    )
    .expect("next pair pattern compiles")
});

/// Values that say "no value here". `****` is another tool's mask.
static NOT_A_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:None|null|nil|undefined|true|false|\(none\)|\(null\)|\(unset\))[\s,;.)\]}]*$")
        .expect("absent value pattern compiles")
});

/// A reference to a secret, a documentation placeholder, or a mask.
/// `--token-file`, `DB_PASSWORD_FILE`: the name says where the secret is.
pub(super) fn names_a_location(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["file", "path", "dir", "env", "stdin"].iter().any(|place| {
        name.strip_suffix(place)
            .is_some_and(|rest| rest.ends_with(['-', '_']))
    })
}

/// An absolute, home or dot-relative path in ordinary file-name characters.
fn is_plain_path(value: &str) -> bool {
    ["/", "~/", "./", "../"]
        .iter()
        .any(|root| value.starts_with(root))
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | '~'))
}

fn is_reference_or_mask(value: &str) -> bool {
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"^(?:\$[A-Z_][A-Z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$\{\{[^}\n]*\}\}|%[A-Z_][A-Z0-9_]*%|<[A-Za-z][A-Za-z _-]*>|[*•]{3,})[\s,;.)\]}'"]*$"#,
        )
        .expect("reference pattern compiles")
    });
    REFERENCE.is_match(value)
}

static BUILTIN_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:&(?:'[a-z_]+ )?(?:mut )?)?(?:(?:String|str|string|number|boolean|unknown|never|any|bytes|int|float|bool|object|[iu](?:8|16|32|64|128|size)|f(?:32|64)|\[\]byte)\b|(?:Option|Vec|Box|Arc|Rc|Cow|Result)<|(?:Optional|List|Dict|Sequence|Union|Literal)\[)",
    )
    .expect("builtin type pattern compiles")
});
static NAMED_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^&?(?:mut )?((?:[a-z_]+(?:::|\.))*[A-Z][A-Za-z]*)(?:$|[\s,;)=<{])")
        .expect("named type pattern compiles")
});

/// Validation messages about a field (`password: must be at least 8 …`).
static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?i:(?:must|should|cannot|can't|may) (?:be|not|contain|have|match|include)\b|(?:is|was|has) (?:required|invalid|missing|too|not|incorrect|empty|expired|been)\b|too (?:short|long|weak)\b|not (?:found|set|provided|valid)\b|(?:required|missing|invalid|incorrect|expected|expired|unexpected|unknown)[,;.!)]?(?:\s|$))",
    )
    .expect("diagnostic pattern compiles")
});
static FLAG_PROSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?i:flags?|options?|arguments?|parameters?|is|was|and|or|must|cannot|requires?|with|to|for|not|instead|found)[,;.)]?(?:\s|$)",
    )
    .expect("flag prose pattern compiles")
});

/// `token = lexer.next().unwrap();` is code. A call with a quoted argument may
/// carry a literal secret, so it is not exempt.
static CALL_EXPRESSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\A(?:await |&|\*)?[A-Za-z_]\w*(?:(?:\.|::)[A-Za-z_]\w*)*\([^"'`\r\n]*\)[?;,.)\]} \t]*(?:[\r\n]|\z)"#)
        .expect("call pattern compiles")
});

static PATH_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:~|\.{1,2})?(?:/[\w.-]+){2,}/?[,;)]*$|^(?:~|\.{1,2})/[\w.-]+[,;)]*$")
        .expect("path pattern compiles")
});

/// Text on the line after `name:` that starts something else.
static NOT_A_CONTINUATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:--[a-z>-]|(?:[|^✓✔✗✘×●○#]+|//)(?:\s|$)|[}\])]+[,;]?$|at |[A-Za-z_][\w .-]*:(?:\s|$)|[A-Z][A-Z0-9_]*=[^=]|test |ok |not ok |PASS |FAIL )",
    )
    .expect("continuation pattern compiles")
});

/// Scan quoted name/value pairs without reparsing or reserializing the log.
/// Quote scanning is linear; JSON key escapes are decoded only for matching.
/// Value ranges retain their original quotes and surrounding bytes.
/// An incomplete quoted value is redacted through the end of the capture.
fn next_quoted_sensitive_value(
    input: &str,
    search: usize,
    names: &SecretNames,
) -> Option<TextSecretRange> {
    let mut index = search;
    while let Some((start, ch)) = next_char(input, index) {
        index = start + ch.len_utf8();
        if !matches!(ch, '"' | '\'') {
            continue;
        }
        if input[..start]
            .bytes()
            .rev()
            .take_while(|&byte| byte == b'\\')
            .count()
            % 2
            == 1
        {
            continue;
        }
        let Some(end) = quoted_token_end(input, start) else {
            continue;
        };
        index = end;
        let separator = consume_while(input, end, |ch| ch.is_ascii_whitespace());
        let bytes = input.as_bytes();
        let is_comparison = bytes[separator..].starts_with(b"==");
        if is_comparison
            || !bytes
                .get(separator)
                .is_some_and(|ch| matches!(ch, b':' | b'='))
        {
            // Quotes in a log prefix are not necessarily string boundaries.
            // Reconsider the closing quote as a possible key opener; escaped
            // quotes are skipped above, so each interval is scanned at most
            // twice for each quote kind.
            index = start + 1;
            continue;
        }
        let key = if ch == '"' {
            match serde_json::from_str::<String>(&input[start..end]) {
                Ok(key) => key,
                Err(_) => continue,
            }
        } else {
            input[start + 1..end - 1].to_string()
        };
        if !names.is_sensitive(&key) {
            continue;
        }
        let after_separator = if bytes[separator..].starts_with(b"=>") {
            separator + 2
        } else {
            separator + 1
        };
        let value_start = consume_while(input, after_separator, |ch| ch.is_ascii_whitespace());
        let Some(first) = bytes.get(value_start) else {
            break;
        };
        let range = if matches!(first, b'"' | b'\'') {
            quoted_literal(input, value_start).unwrap_or(quoted_value_range(input, value_start))
        } else {
            // Consume a complete JSON value, including nested containers. On
            // malformed/truncated input the boundary is unknown, so redact
            // the remaining capture rather than leave a possible secret tail.
            let mut values = serde_json::Deserializer::from_str(&input[value_start..])
                .into_iter::<serde::de::IgnoredAny>();
            let value_end = if values.next().is_some_and(|value| value.is_ok()) {
                value_start + values.byte_offset()
            } else {
                input.len()
            };
            TextSecretRange {
                wrap_marker: true,
                ..TextSecretRange::new(value_start, value_end)
            }
        };
        if range.value_end > range.value_start {
            return Some(range);
        }
        index = range.value_end;
        // A closing value quote must not be mistaken for the next key's opener.
        if matches!(first, b'"' | b'\'') && index < input.len() {
            index += 1;
        }
    }
    None
}

/// The inside of a quoted literal at `start`: `"…"`, `'…'`, `` `…` ``,
/// `"""…"""`, a prefixed literal such as `b'…'`, or a literal whose quotes are
/// escaped because it is nested in another string.
fn quoted_literal(input: &str, start: usize) -> Option<TextSecretRange> {
    let bytes = input.as_bytes();
    let escapes = bytes[start..]
        .iter()
        .take_while(|byte| **byte == b'\\')
        .count();
    if escapes > 0 {
        let quote = *bytes.get(start + escapes)?;
        if !matches!(quote, b'"' | b'\'') {
            return None;
        }
        let opening = &input[start..=start + escapes];
        let value = start + opening.len();
        let end = input[value..]
            .find(opening)
            .map_or_else(|| line_end(input, value), |at| value + at);
        return Some(TextSecretRange::new(value, end));
    }
    let prefix = bytes[start..]
        .iter()
        .take(2)
        .take_while(|byte| matches!(byte.to_ascii_lowercase(), b'b' | b'f' | b'r' | b'u'))
        .count();
    let quote_at = start + prefix;
    let quote = *bytes.get(quote_at)?;
    if !matches!(quote, b'"' | b'\'' | b'`') {
        return None;
    }
    let tripled = [quote; 3];
    if bytes[quote_at..].starts_with(&tripled) {
        let value = quote_at + 3;
        let end = bytes[value..]
            .windows(3)
            .position(|window| window == tripled)
            .map_or(input.len(), |at| value + at);
        return Some(TextSecretRange::new(value, end));
    }
    Some(quoted_value_range(input, quote_at))
}

fn quoted_value_range(input: &str, start: usize) -> TextSecretRange {
    TextSecretRange::new(
        start + 1,
        quoted_token_end(input, start).map_or(input.len(), |end| end - 1),
    )
}

/// End byte offset including the closing quote, with backslash escapes honored.
fn quoted_token_end(input: &str, start: usize) -> Option<usize> {
    let quote = input.as_bytes()[start];
    let mut index = start + 1;
    while index < input.len() {
        match input.as_bytes()[index] {
            b'\\' => index += 2,
            ch if ch == quote => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

/// The quote that is open at `position` on its line, if any. An apostrophe
/// inside a word does not open a quote.
fn enclosing_quote(input: &str, position: usize) -> Option<u8> {
    let bytes = input.as_bytes();
    let floor = position.saturating_sub(QUOTE_LOOKBACK);
    let Some(line_start) = bytes[floor..position]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|at| floor + at + 1)
        .or((floor == 0).then_some(0))
    else {
        return bytes[..position]
            .last()
            .copied()
            .filter(|byte| matches!(byte, b'"' | b'\''));
    };
    let mut open = None;
    let mut index = line_start;
    while index < position {
        let byte = bytes[index];
        match (byte, open) {
            (b'\\', _) => index += 1,
            (_, Some(quote)) if byte == quote => open = None,
            (b'"', None) => open = Some(byte),
            (b'\'', None) if index == line_start || !bytes[index - 1].is_ascii_alphanumeric() => {
                open = Some(byte);
            }
            _ => {}
        }
        index += 1;
    }
    open
}

/// The text before `position` on its line, bounded for minified input.
fn line_before(input: &str, position: usize) -> &str {
    let mut floor = position.saturating_sub(QUOTE_LOOKBACK);
    while !input.is_char_boundary(floor) {
        floor += 1;
    }
    let window = &input[floor..position];
    window
        .rfind('\n')
        .map_or(window, |newline| &window[newline + 1..])
}

fn leading_spaces(line: &str) -> usize {
    line.bytes()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count()
}

fn skip_horizontal_whitespace(input: &str, index: usize) -> usize {
    consume_while(input, index, |ch| matches!(ch, ' ' | '\t'))
}

/// Skip spaces and shell line continuations (`\` at the end of a line).
fn skip_spaces_and_continuations(input: &str, mut index: usize) -> usize {
    loop {
        index = skip_horizontal_whitespace(input, index);
        let rest = &input[index..];
        if rest.starts_with("\\\n") {
            index += 2;
        } else if rest.starts_with("\\\r\n") {
            index += 3;
        } else {
            return index;
        }
    }
}

fn consume_while(input: &str, mut index: usize, predicate: impl Fn(char) -> bool) -> usize {
    while let Some((next, ch)) = next_char(input, index) {
        if !predicate(ch) {
            break;
        }
        index = next + ch.len_utf8();
    }
    index
}

fn token_end(input: &str, start: usize) -> usize {
    consume_while(input, start, |ch| !ch.is_whitespace())
}

fn line_end(input: &str, start: usize) -> usize {
    consume_while(input, start, |ch| !matches!(ch, '\n' | '\r'))
}

fn is_text_key_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')
}

fn next_char(input: &str, index: usize) -> Option<(usize, char)> {
    input[index..].chars().next().map(|ch| (index, ch))
}

fn previous_char(input: &str, index: usize) -> Option<char> {
    input[..index].chars().next_back()
}
