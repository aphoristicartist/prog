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
//! exemptions live in [`super::exempt`].
//!
//! Work per name is bounded: a value that is left alone was at most
//! [`MAX_EXEMPT`] bytes long, and any other is redacted, so the scan continues
//! after it. Never search from a name to the end of a line or of the input.

use std::sync::LazyLock;

use regex::Regex;

use super::{
    exempt::{
        MAX_EXEMPT, bounded_line, first_odd_word, group_end, is_absent, is_flag_prose,
        is_module_path, is_path_value, is_plain_call, is_plain_path, is_plain_struct,
        is_reference_or_mask, is_scheme, is_version_pin, names_a_location, prefix,
        starts_a_message, type_annotation,
    },
    normalize_field,
};
use crate::terminal::{strip_terminal_escapes, visible_ranges};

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
///
/// Colour codes can stand between a name, its separator, and its value, or
/// inside any of them. Such text is also read the way a terminal shows it, and
/// what is found there is mapped back, so the stored text keeps its colours.
pub(super) fn secret_ranges(
    input: &str,
    names: &SecretNames,
    layer: Layer,
) -> Vec<TextSecretRange> {
    let mut ranges = scan(input, names, layer);
    if input.contains('\u{1b}') {
        let parts = visible_ranges(input);
        let shown: String = parts.iter().map(|part| &input[part.clone()]).collect();
        let mut part = 0;
        // Offset in `shown` of the current part.
        let mut offset = 0;
        for range in merge_text_ranges(scan(&shown, names, layer)) {
            let mut locate = |position: usize, is_end: bool| {
                // An end belongs to the part that holds the last character.
                while position + usize::from(!is_end) > offset + parts[part].len() {
                    offset += parts[part].len();
                    part += 1;
                }
                parts[part].start + position - offset
            };
            ranges.push(TextSecretRange {
                value_start: locate(range.value_start, false),
                value_end: locate(range.value_end, true),
                ..range
            });
        }
    }
    let mut merged = merge_text_ranges(ranges);
    for range in &mut merged {
        range.evidence = is_only_markers(&input[range.value_start..range.value_end]);
    }
    merged
}

fn scan(input: &str, names: &SecretNames, layer: Layer) -> Vec<TextSecretRange> {
    let mut ranges = name_value_ranges(input, names, layer);
    ranges.extend(named_entry_ranges(input, names));
    ranges.extend(shape_ranges(input));
    if layer == Layer::Text {
        ranges.extend(cut_off_vendor_token(input));
    }
    // Counting bare markers keeps a re-captured redacted log from looking
    // like a complete, never-redacted capture.
    ranges.extend(
        MARKER
            .find_iter(input)
            .map(|found| TextSecretRange::new(found.start(), found.end())),
    );
    ranges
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

/// End of the marker at the start of `text`.
fn marker_end(text: &str) -> Option<usize> {
    static AT_START: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A\[REDACTED(?::[A-Za-z0-9_]{1,64})?\]").expect("marker pattern")
    });
    AT_START.find(text).map(|found| found.end())
}

/// `text` without any redaction marker.
pub(super) fn strip_markers(text: &str) -> std::borrow::Cow<'_, str> {
    MARKER.replace_all(text, "")
}

fn is_only_markers(text: &str) -> bool {
    text.contains("[REDACTED")
        && strip_markers(&strip_terminal_escapes(text))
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
        r"(?-u:\b)(?:gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{22,255})(?-u:\b)",
        // AWS access key ids.
        r"(?-u:\b)(?:AKIA|ASIA|ABIA|ACCA)[A-Z0-9]{16}(?-u:\b)",
        // Anthropic API and admin keys.
        r"(?-u:\b)sk-ant-(?:api|admin)[0-9]{2}-[A-Za-z0-9_-]{20,}",
        // OpenAI project/service/admin keys and the legacy marker form.
        r"(?-u:\b)sk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}",
        r"(?-u:\b)sk-[A-Za-z0-9]{20}T3BlbkFJ[A-Za-z0-9]{20}(?-u:\b)",
        // Slack bot, user, app, refresh, configuration, and app-level tokens.
        r"(?-u:\b)xox[a-z]-[A-Za-z0-9-]{10,}",
        r"(?-u:\b)xoxe\.xox[a-z]-[A-Za-z0-9-]{10,}",
        r"(?-u:\b)xapp-[0-9]+-[A-Za-z0-9-]{10,}",
        // Slack webhook URLs: the path is the credential.
        r"(?-u:\b)hooks\.slack\.com\\?/(?:services|workflows|triggers)\\?/([A-Za-z0-9_\\/-]{16,})",
        // Stripe secret and restricted keys, and webhook signing secrets.
        r"(?-u:\b)(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{20,}",
        r"(?-u:\b)whsec_[A-Za-z0-9+/]{16,}={0,2}",
        // GitLab personal access tokens.
        r"(?-u:\b)glpat-[A-Za-z0-9_-]{20,}",
        // npm access tokens.
        r"(?-u:\b)npm_[A-Za-z0-9]{36}(?-u:\b)",
        // Google API keys.
        r"(?-u:\b)AIza[0-9A-Za-z_-]{35}",
        // Hugging Face access tokens.
        r"(?-u:\b)hf_[A-Za-z0-9]{34,}",
        // SendGrid API keys.
        r"(?-u:\b)SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}",
        // Azure storage and service bus keys, and shared access signatures.
        r#"(?i)(?-u:\b)(?:Account|SharedAccess)_?Key\\?["']?\s*[=:]\s*\\?["']?([A-Za-z0-9+/]{32,}={0,2})"#,
        r"(?i)[?&]sig=([A-Za-z0-9%+/]{20,}={0,2})",
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("vendor token pattern compiles"))
    .collect()
});

/// A vendor token at the very end of a captured text, shorter than a whole
/// one: the capture stopped inside it, and most of it is still a secret. A
/// JSON string is complete, so there the full length is required.
static CUT_OFF_VENDOR_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?-u:\b)(?:gh[pousr]_|github_pat_|sk-ant-|sk-(?:proj|svcacct|admin)-|xox[a-z]-|[sr]k_(?:live|test)_|whsec_|glpat-|npm_|AIza|hf_)([A-Za-z0-9_-]{8,254})\z",
    )
    .expect("cut-off vendor token pattern compiles")
});

fn cut_off_vendor_token(input: &str) -> Option<TextSecretRange> {
    let captures = CUT_OFF_VENDOR_TOKEN.captures(suffix(input, MAX_EXEMPT + 16))?;
    // `npm_config_cache` and `hf_transformers` are ordinary names.
    first_odd_word(captures.get(1)?.as_str(), false)?;
    let start = input.len() - captures.get(0)?.as_str().len();
    Some(TextSecretRange::new(start, input.len()))
}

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
    Regex::new(r"(?i)(?-u:\b)bearer[ \t]+([A-Za-z0-9_~+-][A-Za-z0-9._~+/=-]{15,})")
        .expect("bearer pattern compiles")
});

static BASIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)basic[ \t]+([A-Za-z0-9+/_-]{4,}={0,2})")
        .expect("basic pattern compiles")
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
            && !is_path_of_words(candidate)
        {
            ranges.push(TextSecretRange::new(secret.start(), secret.end()));
        }
        search = secret.end().max(whole.start() + 1);
    }
    ranges
}

/// `tmpX/target/debug/deps/libinstalled`. A key is random: none of three
/// million generated ones had three whole lowercase words between slashes.
fn is_path_of_words(candidate: &str) -> bool {
    candidate
        .split('/')
        .filter(|part| part.len() >= 4 && part.bytes().all(|byte| byte.is_ascii_lowercase()))
        .count()
        >= 3
}

/// At most the last `limit` bytes of `text`.
fn suffix(text: &str, limit: usize) -> &str {
    let mut start = text.len().saturating_sub(limit);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Indices of the array items that hold part of a PEM block whose lines are
/// separate strings.
pub(super) fn pem_items(items: &[serde_json::Value]) -> Vec<usize> {
    let is_edge =
        |item: &serde_json::Value| item.as_str().is_some_and(|text| PEM_EDGE.is_match(text));
    if !items.iter().any(is_edge) {
        return Vec::new();
    }
    let mut text = String::new();
    let mut starts = Vec::with_capacity(items.len());
    for item in items {
        starts.push(text.len());
        // Anything but a string ends a block.
        text.push_str(item.as_str().unwrap_or("-"));
        text.push('\n');
    }
    let mut found = Vec::new();
    for range in pem_ranges(&text) {
        let first = starts.partition_point(|start| *start <= range.value_start) - 1;
        let last = starts.partition_point(|start| *start < range.value_end) - 1;
        // A block inside one string is redacted with that string.
        if first < last {
            found.extend((first..=last).filter(|index| items[*index].is_string()));
        }
    }
    found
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
            let floor = index.checked_sub(2).map_or(0, |previous| edges[previous].1);
            let body_start = pem_body_start(input, floor, start);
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
            following => {
                let limit = following.map_or(input.len(), |next| next.0);
                let body_end = pem_body_end(&input[..limit], end);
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

/// Start of the body that precedes an END line whose BEGIN was not captured,
/// looking back no further than `floor`.
fn pem_body_start(input: &str, floor: usize, end_start: usize) -> usize {
    let mut start = end_start;
    let mut offset = end_start;
    let mut closest = true;
    for line in input[floor..end_start].split_inclusive('\n').rev() {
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
    Regex::new(r"(?i)(?-u:\b)(?:curl|wget|https?|httpie|xh|lftp)(?-u:\b)").expect("client pattern")
});
static OWNER_FLAG_TOOL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(?:docker|podman|nerdctl|kubectl|rsync|git|chroot|sudo|sort)(?-u:\b)")
        .expect("owner tool pattern")
});

/// `curl -u user:password` inside a command line.
fn user_flag_ranges(input: &str) -> Vec<TextSecretRange> {
    USER_FLAG
        .captures_iter(input)
        .filter_map(|captures| {
            let whole = captures.get(0)?;
            let secret = (1..=3).find_map(|group| captures.get(group))?;
            // The byte before the password is always the `:`.
            let user = input[whole.start()..secret.start() - 1]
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
            r#""(?:name|key)"\s*:\s*"([\w.-]+)"\s*,\s*"value"\s*:\s*"((?:[^"\\]|\\.)+)|(?-u:\b)(?:name|key):[ \t]*["']?([\w.-]+)["']?[ \t]*\r?\n[ \t]*value:[ \t]*["']?([^\s"'][^\r\n"']*)"#,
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
            && let Some(length) = marker_end(&input[key_start..])
        {
            index = key_start + length;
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

    /// `Authorization: …` and `Cookie: …`: the value is the rest of the line,
    /// and its first word is often a scheme that looks like a type name.
    fn is_header(&self, separator: Separator) -> bool {
        let normalized = normalize_field(self.text());
        separator == Separator::Colon
            && (normalized.contains("authorization")
                || normalized.contains("cookie")
                || normalized == "bearer")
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
        if separator == Separator::Colon
            && let Some(header) = block_scalar_header(&input[start..])
        {
            let block = self.block_scalar(start + header);
            // `password: |` alone holds nothing; `password: |9` is a value.
            if block.is_some() || !input[start..start + header].contains(char::is_numeric) {
                return block;
            }
        }
        self.unquoted_value(separator, start)
    }

    fn unquoted_value(&self, separator: Separator, start: usize) -> Option<TextSecretRange> {
        let rest = &self.input[start..];
        if separator == Separator::Colon {
            if let Some(length) = self.annotation(rest, separator) {
                return self.initializer(start + length);
            }
            if starts_a_message(rest) {
                return self.message(start);
            }
        }
        if separator == Separator::Flag && is_flag_prose(rest) {
            return None;
        }
        let mut end = self.value_end(separator, start);
        if matches!(separator, Separator::Assign | Separator::Colon)
            && let Some(length) = group_end(rest)
        {
            if separator == Separator::Colon
                && is_plain_struct(&rest[..length], self.class != NameClass::Phrase)
            {
                return None;
            }
            end = end.max(start + length);
        }
        self.accept(separator, start, end)
    }

    /// Length of a type annotation (`token: &str`, `session: Session`), which
    /// is not a value. A password is never exempt because its value is spelled
    /// like a type name, and a header only when nothing else is on the line.
    fn annotation(&self, rest: &str, separator: Separator) -> Option<usize> {
        let length = type_annotation(rest, self.class != NameClass::Phrase)?;
        (!self.is_header(separator)
            || bounded_line(&rest[length..]).is_some_and(|tail| {
                tail.chars()
                    .all(|ch| ch.is_whitespace() || ",;)}]>\"'`".contains(ch))
            }))
        .then_some(length)
    }

    /// The value assigned after a type annotation that ends at `end`.
    fn initializer(&self, end: usize) -> Option<TextSecretRange> {
        let equals = skip_horizontal_whitespace(self.input, end);
        if self.input.as_bytes().get(equals) != Some(&b'=') {
            return None;
        }
        let value = skip_horizontal_whitespace(self.input, equals + 1);
        if matches!(self.input.as_bytes().get(value)?, b'\n' | b'\r') {
            return None;
        }
        quoted_literal(self.input, value).or_else(|| self.unquoted_value(Separator::Assign, value))
    }

    /// `password: must be at least 8 characters` says something about the
    /// field. A word in it that is not ordinary prose may be the value.
    fn message(&self, start: usize) -> Option<TextSecretRange> {
        let input = self.input;
        let is_header = self.is_header(Separator::Colon);
        let is_phrase = self.class == NameClass::Phrase || is_header;
        let end = self.words_end(
            start,
            if is_header {
                Extent::Header
            } else {
                Extent::Line
            },
        );
        if end - start > MAX_EXEMPT {
            // Too long to read as a message.
            let end = if is_phrase {
                end
            } else {
                token_end(input, start)
            };
            return Some(TextSecretRange::new(start, end));
        }
        let text = &input[start..end];
        let mut offset = 0;
        while let Some(odd) = first_odd_word(&text[offset..], false) {
            let odd = offset + odd.start..offset + odd.end;
            // The rest of a value may stand before its first odd part.
            let first = text[..odd.start]
                .rfind(|ch: char| ch.is_whitespace() || "\"'`(<[{=".contains(ch))
                .map_or(0, |at| at + 1);
            let word = text[first..]
                .split(char::is_whitespace)
                .next()
                .unwrap_or_default()
                .trim_end_matches([')', '>', ']', '}', '"', '\'', '`', ',', ';', '.']);
            if is_phrase {
                let first = if is_header { 0 } else { first };
                return Some(TextSecretRange::new(start + first, end));
            }
            if word.len() >= 8 && !is_date(word) {
                return Some(TextSecretRange::new(
                    start + first,
                    start + first + word.len(),
                ));
            }
            offset = odd.end;
        }
        None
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
        if rest.starts_with("::") {
            return (!is_module_path(rest))
                .then(|| found(Separator::Assign, 2))
                .flatten();
        }
        if let Some(target) = rest.strip_prefix("://") {
            // `session://name` is an address.
            return first_odd_word(&target[..prefix_token_len(target)], true)
                .and_then(|_| found(Separator::Colon, 1));
        }
        if rest.starts_with("==") {
            let operator = if rest.starts_with("===") { 3 } else { 2 };
            // `a == b` compares. Without spaces the second `=` may belong to
            // the value, unless a version is pinned.
            let is_comparison = after_spaces > self.end
                || rest[operator..].starts_with([' ', '\t', '\n', '\r', '"', '\'', '`'])
                || is_version_pin(&rest[operator..]);
            return found(
                if is_comparison {
                    Separator::Compare
                } else {
                    Separator::Assign
                },
                operator,
            );
        }
        if rest.starts_with("=~") && after_spaces > self.end && rest[2..].starts_with([' ', '\t']) {
            return None;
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

    fn accept(&self, separator: Separator, start: usize, end: usize) -> Option<TextSecretRange> {
        let value = &self.input[start..end];
        let is_exempt = !is_only_markers(value)
            && value.len() <= MAX_EXEMPT
            && self.is_exempt(separator, start, value);
        (!is_exempt && end > start).then(|| TextSecretRange::new(start, end))
    }

    fn is_exempt(&self, separator: Separator, start: usize, value: &str) -> bool {
        if is_reference_or_mask(value) || is_absent(value) {
            return true;
        }
        if separator == Separator::Assign
            && previous_char(self.input, start) == Some(' ')
            && is_plain_call(&self.input[start..])
        {
            return true;
        }
        if is_plain_path(value)
            && (names_a_location(self.text())
                || matches!(self.text(), "PWD" | "OLDPWD")
                    && value.starts_with('/')
                    && !matches!(previous_char(self.input, self.start), Some(';' | '&' | '?')))
        {
            // The shell's working directory, not a password.
            return true;
        }
        if self.class == NameClass::Weak && !value.bytes().any(|byte| byte.is_ascii_alphanumeric())
        {
            return true;
        }
        // Markers do not count: a value that was too short before a rule
        // redacted part of it is still too short afterwards.
        self.layer == Layer::Value
            && (self.class == NameClass::Weak && strip_markers(value).len() < 8
                || self.class != NameClass::Phrase && is_path_value(value))
    }

    fn value_end(&self, separator: Separator, start: usize) -> usize {
        let input = self.input;
        if matches!(previous_char(input, self.start), Some('?' | '&'))
            && separator == Separator::Assign
        {
            return query_value_end(input, start);
        }
        if self.is_header(separator) {
            return self.words_end(start, Extent::Header);
        }
        if normalize_field(self.text()).contains("cookie") {
            return self.cookies_end(start);
        }
        if self.class == NameClass::Phrase
            && matches!(separator, Separator::Assign | Separator::Colon)
        {
            return self.words_end(start, Extent::Line);
        }
        let end = self.words_end(start, Extent::Word);
        let next = skip_horizontal_whitespace(input, end);
        if next > end && is_scheme(&input[start..end]) {
            let word = prefix(&input[next..], MAX_EXEMPT);
            let word = word.split(char::is_whitespace).next().unwrap_or_default();
            if first_odd_word(word, true).is_some() {
                return self.words_end(next, Extent::Word);
            }
        }
        end
    }

    /// Where an unquoted value ends: at the end of its extent, before a
    /// following pair, or at the quote that encloses the name.
    ///
    /// The input is searched in windows that double, so the cost follows the
    /// length of the value and not the length of a minified line.
    fn words_end(&self, start: usize, extent: Extent) -> usize {
        let input = self.input;
        let quote = enclosing_quote(input, self.start);
        let mut window = MAX_EXEMPT;
        loop {
            let visible = prefix(&input[start..], window);
            let boundary = visible.find(|ch: char| match extent {
                Extent::Word => ch.is_whitespace(),
                Extent::Line | Extent::Header => matches!(ch, '\n' | '\r'),
            });
            let mut end = start + boundary.unwrap_or(visible.len());
            let closing = quote.and_then(|quote| closing_quote(input, quote, start, end, extent));
            end = closing.unwrap_or(end);
            let pair = (extent != Extent::Header)
                .then(|| NEXT_PAIR.find(&input[start..end]))
                .flatten()
                .map(|next| start + next.start());
            if boundary.is_some()
                || closing.is_some()
                || pair.is_some()
                || start + visible.len() == input.len()
            {
                let end = pair.unwrap_or(end);
                return start + input[start..end].trim_end().len();
            }
            window *= 2;
        }
    }

    /// `COOKIE=a=1;b=2` and `cookie=a=1; b=2`: every pair belongs to the value.
    fn cookies_end(&self, start: usize) -> usize {
        static NEXT_COOKIE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"\A[ \t]{1,8}[\w.-]{1,128}=[^\s"']"#).expect("cookie pattern compiles")
        });
        let input = self.input;
        let mut end = token_end(input, start);
        while input[start..end].ends_with(';')
            && let Some(next) = NEXT_COOKIE.find(prefix(&input[end..], MAX_EXEMPT))
        {
            end = token_end(input, end + next.end());
        }
        enclosing_quote(input, self.start)
            .and_then(|quote| closing_quote(input, quote, start, end, Extent::Word))
            .unwrap_or(end)
    }

    /// The value starts on the next line (`password:\n  value`). A name can
    /// also end a message, and the next line is then evidence: it is the value
    /// only when it is indented like one, or is a single word that nothing but
    /// a secret looks like. A line of test output never is.
    fn following_line_value(
        &self,
        separator: Separator,
        newline: usize,
    ) -> Option<TextSecretRange> {
        let input = self.input;
        if separator == Separator::Compare {
            return None;
        }
        let key_line_start = line_start(input, self.start);
        let key_line = &input[key_line_start..newline];
        let next_line = newline
            + if input[newline..].starts_with("\r\n") {
                2
            } else {
                1
            };
        if next_line > input.len() {
            return None;
        }
        let mut start = skip_horizontal_whitespace(input, next_line);
        let end = line_end(input, start);
        let text = input[start..end].trim_end();
        if text.is_empty() {
            return None;
        }
        let indent = leading_spaces(&input[next_line..end]);
        let mut is_indented = indent > leading_spaces(key_line);
        if let Some(item) = text.strip_prefix("- ") {
            start += text.len() - item.trim_start().len();
            is_indented = true;
        }
        let text = input[start..end].trim_end();
        if let Some(range) = quoted_literal(input, start) {
            return Some(range);
        }
        let one_word = !text.contains(char::is_whitespace);
        if NOT_A_CONTINUATION.is_match(text)
            || separator != Separator::Flag
                && !is_indented
                && !(one_word && first_odd_word(text, false).is_some())
        {
            return None;
        }
        let end = start + text.len();
        match (separator, self.class) {
            (Separator::Flag, _) => {
                // One argument per line. Help text indents the description.
                let same_indent = leading_spaces(key_line) == indent;
                (key_line.trim() == self.text() && (one_word || same_indent))
                    .then(|| self.accept(separator, start, end))
                    .flatten()
            }
            _ if self.class == NameClass::Phrase || self.is_header(separator) => {
                self.accept(separator, start, end)
            }
            (_, NameClass::Weak) => (one_word
                && text.len() >= 8
                && !text
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || matches!(byte, b'-' | b'_')))
            .then(|| self.accept(separator, start, end))
            .flatten(),
            _ => self.accept(separator, start, token_end(input, start)),
        }
    }

    /// A YAML block scalar: every following line indented past the key.
    fn block_scalar(&self, newline: usize) -> Option<TextSecretRange> {
        let input = self.input;
        let key_line_start = line_start(input, self.start);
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

/// How far an unquoted value may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extent {
    /// One word.
    Word,
    /// Several words, up to the next pair.
    Line,
    /// The rest of the line, whatever it contains.
    Header,
}

/// What ends an unquoted value: a line end, or a following `name=`, `name: `,
/// or `--flag`. Directly after `;` or `&` only a name of three or more letters
/// counts, because a password may contain those characters.
static NEXT_PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"[\r\n]|(?:\s+|\s*[;&]\s+|,\s+)(?:--?[A-Za-z][\w-]*|["']?[A-Za-z_][\w.-]*["']?\s?(?:=[^=]|:\s))|\s*[;&](?:--?[A-Za-z][\w-]*|["']?[A-Za-z][A-Za-z_.-]{2,}["']?\s?(?:=[^=]|:\s))"#,
    )
    .expect("next pair pattern compiles")
});

/// The end of a query parameter: before the next `&name=`, or at a character
/// that ends a URL and is not followed by more of the value.
fn query_value_end(input: &str, start: usize) -> usize {
    static NEXT_PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A&[\w.\[\]%-]{1,128}=").expect("query parameter pattern compiles")
    });
    let mut index = start;
    while let Some((at, ch)) = next_char(input, index) {
        let after = at + ch.len_utf8();
        let ends = match ch {
            '&' => NEXT_PARAMETER.is_match(prefix(&input[at..], MAX_EXEMPT)),
            '"' | '\'' | '<' | '>' | '`' => {
                !next_char(input, after).is_some_and(|(_, next)| next.is_alphanumeric())
            }
            _ => ch.is_whitespace(),
        };
        if ends {
            return at;
        }
        index = after;
    }
    index
}

/// When the name sits inside a string quoted with `quote`, its value cannot
/// extend past the string (`-H 'X-Api-Key: …' https://host`). A JSON-escaped
/// newline ends the value too.
fn closing_quote(
    input: &str,
    quote: u8,
    start: usize,
    end: usize,
    extent: Extent,
) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut index = start;
    while index < end {
        match bytes[index] {
            b'\\' if quote == b'"' && matches!(bytes.get(index + 1), Some(b'n' | b'r')) => {
                return Some(index);
            }
            b'\\' => index += 2,
            byte if byte == quote => {
                if bytes.get(index + 1).is_none_or(|next| {
                    next.is_ascii_whitespace()
                        || matches!(
                            next,
                            b',' | b';' | b':' | b')' | b']' | b'}' | b'>' | b'.' | b'\\'
                        )
                }) {
                    return Some(index);
                }
                // `Digest username="b", response="…"`: a quoted parameter.
                let is_parameter =
                    extent == Extent::Header && index > start && bytes[index - 1] == b'=';
                index = is_parameter
                    .then(|| quoted_token_end(&input[..end], index))
                    .flatten()
                    .unwrap_or(index + 1);
            }
            _ => index += 1,
        }
    }
    None
}

/// Length of a YAML block scalar header (`|`, `>-`, `|2`) that ends its line.
fn block_scalar_header(text: &str) -> Option<usize> {
    static HEADER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A([|>][+0-9-]{0,2})[ \t]{0,16}(?:[\r\n]|\z)")
            .expect("block scalar pattern compiles")
    });
    let header = HEADER.captures(prefix(text, 32))?.get(1)?;
    Some(header.end())
}

/// `2026-01-31T12:00:00Z` in a message about an expired token.
fn is_date(word: &str) -> bool {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A[0-9]{4}-[0-9]{2}-[0-9]{2}(?:\z|T[0-9:.]*)").expect("date")
    });
    DATE.is_match(word)
}

/// Length of the first word of `text`, no further than an exemption reaches.
fn prefix_token_len(text: &str) -> usize {
    let text = prefix(text, MAX_EXEMPT);
    text.find(char::is_whitespace).unwrap_or(text.len())
}

/// Text on the line after `name:` that is something else: another pair, a
/// comment, or a line that a compiler or a test runner prints.
static NOT_A_CONTINUATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:--[a-z>-]|(?:[|^>$#✓✔✗✘✕✖⨯×●○•]+|//)(?:\s|$)|[}\])]+[,;]?$",
        r"|[A-Za-z_][\w .-]*:(?:\s|$)|[A-Z][A-Z0-9_]*=[^=]",
        r"|(?:at|test|ok|not ok|running|assert|thread|Finished|Compiling|Traceback|Caused by|E|F)\s",
        r"|(?:PASS|FAIL|ERROR|SKIP|OK|PASSED|FAILED|ERRORS|SKIPPED|XFAIL|XPASS|WARN|WARNING)(?:[\s:]|$)",
        r"|[=_-]{3,}(?:\s|$)|\((?:pass|fail|skip|todo)\)\s|(?:error|warning)\[",
        r#"|File "[^"]*", line [0-9]|= (?:note|help): "#,
        r"|[0-9]+ (?:tests?|passed|passing|failed|failing|pending|skipped|errors?|warnings?)\b",
        r"|[\w.]*(?:Error|Exception)(?:[\s:]|$))",
        // A result, a duration, or a progress figure at the end; a file with a
        // line number, or a test id.
        r"|\s(?:PASSED|FAILED|ERROR|SKIPPED|XFAIL|XPASS)(?:\s|$)|\([0-9.]+ ?m?s\)$|\[ *[0-9]+%\]$",
        r"|\w\.\w{1,4}(?:::|:[0-9]|\([0-9]+,[0-9]+\))",
    ))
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
        if !bytes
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
        let equals = bytes[separator..]
            .iter()
            .take_while(|byte| **byte == b'=')
            .count();
        let after_separator = if bytes[separator..].starts_with(b"=>") {
            separator + 2
        } else {
            separator + equals.clamp(1, 3)
        };
        let value_start = consume_while(input, after_separator, |ch| ch.is_ascii_whitespace());
        let Some(first) = bytes.get(value_start) else {
            break;
        };
        let range = if matches!(first, b'"' | b'\'') {
            quoted_literal(input, value_start).unwrap_or(quoted_value_range(input, value_start))
        } else if equals > 1 {
            // `"token" == other` compares with something that is not a literal.
            index = separator + equals;
            continue;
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
    let letters = bytes[start..]
        .iter()
        .take(2)
        .take_while(|byte| matches!(byte.to_ascii_lowercase(), b'b' | b'f' | b'r' | b'u'))
        .count();
    let quote_at = start + letters;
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
    let range = quoted_value_range(input, quote_at);
    // `b'ab'rest`: a password that starts like a literal, or two shell words
    // joined, goes on after the quote. The opening quote goes with it, because
    // it would otherwise pair with a later one.
    let after = (range.value_end + 1).min(input.len());
    let continues = next_char(input, after).is_some_and(|(_, ch)| {
        ch.is_alphanumeric() || letters > 0 && !ch.is_whitespace() && !",;:.)]}\"'`".contains(ch)
    });
    if !continues {
        return Some(range);
    }
    let end = consume_while(input, after, |ch| {
        !ch.is_whitespace() && (letters > 0 || !",;)]}\"'`".contains(ch))
    });
    Some(TextSecretRange::new(start, end))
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

/// Start of the line that holds `position`. A bare carriage return starts a
/// line too, or a progress bar would be one endless line.
fn line_start(input: &str, position: usize) -> usize {
    input[..position].rfind(['\n', '\r']).map_or(0, |at| at + 1)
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
