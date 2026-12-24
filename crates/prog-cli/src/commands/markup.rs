//! Small, dependency-free readers for the markup and patch artifacts
//! `prog observe` understands: JUnit XML, HTML tags, and unified diffs.
//!
//! The scanner is non-validating and never resolves external or custom
//! entities. It reads quoted attributes, self-closing tags, CDATA, comments,
//! and processing instructions, so text that merely looks like markup is
//! never mistaken for it.

use std::{collections::BTreeMap, rc::Rc};

use serde_json::{Map, Value, json};

/// Failure text kept per case in the parsed view. The full text always stays
/// in the artifact's own lines.
const MAX_CASE_TEXT_CHARS: usize = 2_000;
/// Project name kept per case. Cases whose names agree up to here count as
/// tests with one name.
const MAX_PROJECT_CHARS: usize = 200;

/// Byte offset to 1-based line number in O(log n).
pub(crate) struct LineIndex(Vec<usize>);

impl LineIndex {
    pub(crate) fn new(text: &str) -> Self {
        Self(
            text.bytes()
                .enumerate()
                .filter_map(|(index, byte)| (byte == b'\n').then_some(index))
                .collect(),
        )
    }

    pub(crate) fn line_at(&self, offset: usize) -> usize {
        self.0.partition_point(|newline| *newline < offset) + 1
    }
}

pub(crate) enum Token<'a> {
    Open {
        name: &'a str,
        attributes: &'a str,
        self_closing: bool,
    },
    Close {
        name: &'a str,
    },
    /// Character data with entities still encoded.
    Text(&'a str),
    /// CDATA content, already literal.
    Literal(&'a str),
    /// Markup that never ends: the document was cut off here.
    Unterminated,
}

pub(crate) struct Span<'a> {
    pub(crate) token: Token<'a>,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// Iterate over the markup of `text` in document order.
pub(crate) struct Scanner<'a> {
    text: &'a str,
    offset: usize,
    /// A declaration read so far defines entities of its own.
    entities: bool,
}

impl<'a> Scanner<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        Self {
            text,
            offset: 0,
            entities: false,
        }
    }

    fn span(&mut self, token: Token<'a>, end: usize) -> Option<Span<'a>> {
        let start = self.offset;
        self.offset = end;
        Some(Span { token, start, end })
    }
}

impl<'a> Iterator for Scanner<'a> {
    type Item = Span<'a>;

    fn next(&mut self) -> Option<Span<'a>> {
        loop {
            let rest = &self.text[self.offset..];
            if rest.is_empty() {
                return None;
            }
            let Some(open) = rest.find('<') else {
                return self.span(Token::Text(rest), self.text.len());
            };
            if open > 0 {
                return self.span(Token::Text(&rest[..open]), self.offset + open);
            }
            if let Some(body) = rest.strip_prefix("<![CDATA[") {
                return match body.find("]]>") {
                    Some(length) => {
                        let end = self.offset + "<![CDATA[".len() + length + "]]>".len();
                        self.span(Token::Literal(&body[..length]), end)
                    }
                    None => self.span(Token::Unterminated, self.text.len()),
                };
            }
            let skipped = if rest.starts_with("<!--") {
                Some(rest.find("-->").map(|end| end + 3))
            } else if rest.starts_with("<?") {
                Some(rest.find("?>").map(|end| end + 2))
            } else if rest.starts_with("<!") {
                let end = declaration_end(rest);
                self.entities |= rest[..end.unwrap_or(rest.len())].contains("<!ENTITY");
                Some(end)
            } else {
                None
            };
            match skipped {
                Some(Some(length)) => {
                    self.offset += length;
                    continue;
                }
                Some(None) => return self.span(Token::Unterminated, self.text.len()),
                None => {}
            }
            // `a < b` in loose HTML text is not a tag.
            let named = rest[1..]
                .trim_start_matches('/')
                .starts_with(|ch: char| ch.is_alphabetic() || ch == '_');
            if !named {
                return self.span(Token::Text(&rest[..1]), self.offset + 1);
            }
            let Some(close) = tag_end(rest) else {
                return self.span(Token::Unterminated, self.text.len());
            };
            let end = self.offset + close + 1;
            let inner = &rest[1..close];
            if let Some(name) = inner.strip_prefix('/') {
                return self.span(Token::Close { name: name.trim() }, end);
            }
            let self_closing = inner.ends_with('/');
            let inner = inner.strip_suffix('/').unwrap_or(inner);
            let split = inner
                .find(|ch: char| ch.is_whitespace())
                .unwrap_or(inner.len());
            let (name, attributes) = inner.split_at(split);
            return self.span(
                Token::Open {
                    name,
                    attributes,
                    self_closing,
                },
                end,
            );
        }
    }
}

/// Index of the `>` that ends the tag starting at `text[0]`, ignoring any
/// inside quoted attribute values.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    // A quote only opens a value right after `=`; an apostrophe elsewhere in
    // sloppy HTML must not swallow the rest of the document.
    let mut after_equals = false;
    for (index, byte) in text.bytes().enumerate() {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') if after_equals => quote = Some(byte),
            (None, b'>') => return Some(index),
            _ => {}
        }
        if !byte.is_ascii_whitespace() {
            after_equals = byte == b'=' && quote.is_none();
        }
    }
    None
}

/// End of a `<!DOCTYPE …>` declaration, including an internal subset.
fn declaration_end(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b'>' if depth == 0 => return Some(index + 1),
            _ => {}
        }
    }
    None
}

/// The value of `name` in a tag's attribute text, entities decoded.
pub(crate) fn attribute(attributes: &str, name: &str) -> Option<String> {
    let mut rest = attributes.trim_start();
    while !rest.is_empty() {
        let key_end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '=')
            .unwrap_or(rest.len());
        let key = &rest[..key_end];
        rest = rest[key_end..].trim_start();
        let value = match rest.strip_prefix('=') {
            None => "",
            Some(after) => {
                let after = after.trim_start();
                let quoted = after
                    .chars()
                    .next()
                    .filter(|quote| matches!(quote, '"' | '\''));
                let (value, remaining) = match quoted {
                    Some(quote) => {
                        let body = &after[1..];
                        match body.find(quote) {
                            Some(end) => (&body[..end], &body[end + 1..]),
                            None => (body, ""),
                        }
                    }
                    None => {
                        let end = after
                            .find(|ch: char| ch.is_whitespace())
                            .unwrap_or(after.len());
                        after.split_at(end)
                    }
                };
                rest = remaining;
                value
            }
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(decode_entities(value));
        }
        if key.is_empty() && value.is_empty() {
            // A stray character such as a lone quote: step over it.
            let mut chars = rest.chars();
            chars.next();
            rest = chars.as_str();
        }
        rest = rest.trim_start();
    }
    None
}

/// Decode the predefined XML entities and character references. Anything
/// else is kept as written.
pub(crate) fn decode_entities(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        output.push_str(&rest[..start]);
        rest = &rest[start..];
        let decoded = rest
            .bytes()
            .take(12)
            .position(|byte| byte == b';')
            .and_then(|end| entity(&rest[1..end]).map(|ch| (ch, end + 1)));
        match decoded {
            Some((ch, length)) => {
                output.push(ch);
                rest = &rest[length..];
            }
            None => {
                output.push('&');
                rest = &rest[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

fn entity(name: &str) -> Option<char> {
    match name {
        "lt" => Some('<'),
        "gt" => Some('>'),
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

/// The element name without a namespace prefix.
fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// What a JUnit report says, case by case.
pub(crate) struct JunitReport {
    pub(crate) cases: Vec<Value>,

    pub(crate) counts: Value,
    pub(crate) warnings: Vec<String>,
}

#[derive(Default)]
struct Outcome {
    present: bool,
    text: String,
}

impl Outcome {
    fn open(&mut self, attributes: &str) {
        self.present = true;
        for name in ["type", "message"] {
            if let Some(value) = attribute(attributes, name).filter(|value| !value.is_empty()) {
                if !self.text.is_empty() {
                    self.text.push_str(": ");
                }
                self.text.push_str(&value);
            }
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
    }

    fn value(&self) -> Value {
        if self.present {
            json!(
                self.text
                    .trim()
                    .chars()
                    .take(MAX_CASE_TEXT_CHARS)
                    .collect::<String>()
            )
        } else {
            Value::Null
        }
    }

    fn cut(&self) -> bool {
        self.text.trim().chars().nth(MAX_CASE_TEXT_CHARS).is_some()
    }
}

/// What tools write in `status`, `result`, or `success` for a test that did
/// not run or was expected to fail, in lower case without separators.
const NOT_RUN: &[&str] = &[
    "skipped",
    "skip",
    "disabled",
    "notrun",
    "suppressed",
    "ignored",
    "pending",
    "todo",
    "xfail",
    "xfailed",
];
/// The same for a test that passed. Any other word may mean a failure.
const PASSED: &[&str] = &[
    "",
    "run",
    "completed",
    "passed",
    "pass",
    "success",
    "successful",
    "succeeded",
    "ok",
    "true",
];

struct Case<'a> {
    attributes: &'a str,
    start: usize,
    failure: Outcome,
    error: Outcome,
    skipped: bool,
    flaky: bool,
    /// A failure or a test is nested below one of its children.
    nested: bool,
    /// Open elements below the case; only its direct children decide.
    path: Vec<&'a str>,
    /// How many of them have each name.
    open: BTreeMap<&'a str, usize>,
}

impl<'a> Case<'a> {
    fn new(attributes: &'a str, start: usize) -> Self {
        Self {
            attributes,
            start,
            failure: Outcome::default(),
            error: Outcome::default(),
            skipped: false,
            flaky: false,
            nested: false,
            path: Vec::new(),
            open: BTreeMap::new(),
        }
    }

    fn open(&mut self, name: &'a str) {
        self.path.push(name);
        *self.open.entry(name).or_default() += 1;
    }

    /// Close the innermost element of this name, and what is open inside it.
    fn close(&mut self, name: &str) -> bool {
        if self.open.get(name).is_none_or(|count| *count == 0) {
            return false;
        }
        while let Some(inner) = self.path.pop() {
            if let Some(count) = self.open.get_mut(inner) {
                *count -= 1;
            }
            if inner == name {
                break;
            }
        }
        true
    }

    fn child(&mut self, name: &str, attributes: &str) {
        match local(name) {
            "failure" | "rerunFailure" => self.failure.open(attributes),
            "error" | "rerunError" => self.error.open(attributes),
            "skipped" => self.skipped = true,
            // Surefire: failed at least once, then passed on a retry.
            "flakyFailure" | "flakyError" => self.flaky = true,
            "testcase" => self.nested = true,
            _ => {}
        }
    }

    fn descendant(&mut self, name: &str) {
        self.nested |= matches!(
            local(name),
            "failure" | "rerunFailure" | "error" | "rerunError" | "testcase"
        );
    }

    fn text(&mut self, text: &str) {
        match self.path.first().copied().map(local) {
            Some("failure" | "rerunFailure") => self.failure.text.push_str(text),
            Some("error" | "rerunError") => self.error.text.push_str(text),
            _ => {}
        }
    }

    fn status(&self, complete: bool) -> &'static str {
        // GoogleTest states both: `status="run" result="skipped"`.
        let declared = ["status", "result", "success"].map(|name| {
            let mut value = attribute(self.attributes, name).unwrap_or_default();
            value.retain(|ch| ch.is_ascii_alphanumeric());
            value.to_ascii_lowercase()
        });
        let declares = |values: &[&str]| {
            declared
                .iter()
                .any(|declared| values.contains(&declared.as_str()))
        };
        if self.error.present || declares(&["error"]) {
            "error"
        } else if self.failure.present || declares(&["fail", "failed", "failure"]) {
            "failed"
        } else if !complete || self.nested {
            "incomplete"
        } else if self.skipped || declares(NOT_RUN) {
            "skipped"
        } else if declared
            .iter()
            .all(|declared| PASSED.contains(&declared.as_str()))
        {
            "passed"
        } else {
            "incomplete"
        }
    }

    fn finish(self, end: usize, complete: bool, lines: &LineIndex) -> Value {
        let status = self.status(complete);
        let mut case = json!({
            "name": attribute(self.attributes, "name"),
            "classname": attribute(self.attributes, "classname"),
            "time": attribute(self.attributes, "time"),
            "status": status,
            "failure": self.failure.value(),
            "error": self.error.value(),
            "line_start": lines.line_at(self.start),
            "line_end": lines.line_at(end.saturating_sub(1).max(self.start)),
        });
        for name in ["file", "line"] {
            if let Some(value) = attribute(self.attributes, name) {
                case[name] = json!(value);
            }
        }
        if self.flaky {
            case["flaky"] = json!(true);
        }
        if self.failure.cut() || self.error.cut() {
            case["text_truncated"] = json!(true);
        }
        case
    }
}

/// An open suite, or the document around the outermost ones.
#[derive(Default)]
struct Suite {
    /// The tests it states, and its failures plus errors.
    declared: (Option<u64>, Option<u64>),
    /// Every case below it, and how many of them failed.
    cases: (u64, u64),
    /// Its direct children, cases and suites, and how many of them failed.
    children: (u64, u64),
    /// A direct child states no total, so nothing says it is complete.
    unstated: bool,
}

impl Suite {
    fn new(attributes: &str) -> Self {
        let number = |name| attribute(attributes, name)?.trim().parse::<u64>().ok();
        let (tests, failures, errors) = (number("tests"), number("failures"), number("errors"));
        let failing = tests.or(failures).or(errors).is_some();
        Self {
            declared: (
                tests,
                failing.then(|| failures.unwrap_or(0).saturating_add(errors.unwrap_or(0))),
            ),
            ..Self::default()
        }
    }

    fn add(&mut self, failed: bool) {
        for (count, failures) in [&mut self.cases, &mut self.children] {
            *count += 1;
            *failures += u64::from(failed);
        }
    }

    /// Count a finished suite and what is below it.
    fn add_suite(&mut self, inner: &Self) {
        self.cases.0 += inner.cases.0;
        self.cases.1 += inner.cases.1;
        self.children.0 += 1;
        self.children.1 += u64::from(inner.cases.1 > 0 || inner.declared.1 > Some(0));
        self.unstated |= inner.declared.0.is_none();
    }

    /// Why its totals do not fit what it holds. Most tools count every case
    /// below a suite. Node counts its direct children.
    fn mismatches(&self) -> Vec<String> {
        let (tests, failing) = self.declared;
        let same_tests = |listed: &(u64, u64)| tests.is_none_or(|tests| tests == listed.0);
        let same = |listed: &(u64, u64)| {
            same_tests(listed) && failing.is_none_or(|failing| failing == listed.1)
        };
        let direct = (!self.unstated).then_some(self.children);
        let readings = std::iter::once(self.cases).chain(direct);
        if readings.clone().any(|listed| same(&listed)) {
            return Vec::new();
        }
        let fitting = { readings }.find(same_tests);
        let listed = fitting.unwrap_or(self.cases);
        let mut mismatches = Vec::new();
        if let Some(tests) = tests.filter(|tests| *tests != listed.0) {
            mismatches.push(format!(
                "the JUnit report declares {tests} tests but lists {}",
                listed.0
            ));
        }
        if let Some(failing) = failing.filter(|failing| *failing != listed.1) {
            mismatches.push(format!(
                "the JUnit report declares {failing} failing tests but lists {}",
                listed.1
            ));
        }
        mismatches
    }
}

/// Node writes its own totals as comments at the end. A parent test that
/// fails by itself is counted there and nowhere else.
fn node_failures(text: &str) -> Option<u64> {
    let (_, rest) = text.rsplit_once("<!-- fail ")?;
    rest.split_once(" -->")?.0.parse().ok()
}

/// Whether the first element is a JUnit suite, with or without a namespace.
pub(crate) fn has_junit_root(text: &str) -> bool {
    let root = Scanner::new(text).find_map(|span| match span.token {
        Token::Open { name, .. } => Some(local(name)),
        _ => None,
    });
    matches!(root, Some("testsuites" | "testsuite"))
}

/// Parse the test cases of a JUnit report. A case the document ends inside, or
/// whose result is not understood, is `incomplete`, never `passed`.
pub(crate) fn parse_junit(text: &str) -> JunitReport {
    let lines = LineIndex::new(text);
    let mut cases = Vec::new();
    let mut open: Option<Case<'_>> = None;
    let mut document = Suite::default();
    let mut suites = Vec::<Suite>::new();
    let mut mismatches = Vec::new();
    let mut failure_outside = false;
    let mut cut_off = false;
    let mut finish = |case: Case<'_>, end: usize, complete: bool, suite: &mut Suite| {
        let case = case.finish(end, complete, &lines);
        suite.add(matches!(case["status"].as_str(), Some("failed" | "error")));
        cases.push(case);
    };
    let mut close = |suites: &mut Vec<Suite>, document: &mut Suite| {
        if let Some(suite) = suites.pop() {
            suites.last_mut().unwrap_or(document).add_suite(&suite);
            // The outermost suite closes last and says it best.
            let found = suite.mismatches();
            if !found.is_empty() {
                mismatches = found;
            }
        }
    };
    let mut scanner = Scanner::new(text);
    for Span { token, start, end } in scanner.by_ref() {
        match token {
            Token::Open {
                name,
                attributes,
                self_closing,
            } => {
                if let Some(case) = open.as_mut() {
                    if case.path.is_empty() {
                        case.child(name, attributes);
                    } else {
                        case.descendant(name);
                    }
                    if !self_closing {
                        case.open(name);
                    }
                    continue;
                }
                match local(name) {
                    "testcase" => {
                        let case = Case::new(attributes, start);
                        if self_closing {
                            let suite = suites.last_mut().unwrap_or(&mut document);
                            finish(case, end, true, suite);
                        } else {
                            open = Some(case);
                        }
                    }
                    "testsuites" | "testsuite" => {
                        suites.push(Suite::new(attributes));
                        if self_closing {
                            close(&mut suites, &mut document);
                        }
                    }
                    "error" | "failure" => failure_outside = true,
                    _ => {}
                }
            }
            Token::Close { name } => {
                if let Some(case) = open.as_mut() {
                    if !case.close(name)
                        && local(name) == "testcase"
                        && let Some(case) = open.take()
                    {
                        finish(case, end, true, suites.last_mut().unwrap_or(&mut document));
                    }
                } else if matches!(local(name), "testsuites" | "testsuite") {
                    close(&mut suites, &mut document);
                }
            }
            Token::Text(raw) => {
                if let Some(case) = open.as_mut() {
                    case.text(&decode_entities(raw));
                }
            }
            Token::Literal(raw) => {
                if let Some(case) = open.as_mut() {
                    case.text(raw);
                }
            }
            Token::Unterminated => cut_off = true,
        }
    }
    if let Some(case) = open.take() {
        cut_off = true;
        let suite = suites.last_mut().unwrap_or(&mut document);
        finish(case, text.len(), false, suite);
    }
    cut_off |= !suites.is_empty();
    while !suites.is_empty() {
        close(&mut suites, &mut document);
    }

    let count = |status: &str| cases.iter().filter(|case| case["status"] == status).count() as u64;
    let (failed, errors) = (count("failed"), count("error"));
    let mut warnings = Vec::new();
    if cut_off {
        warnings.push(
            "the JUnit report ends before its last element is closed; later results are missing"
                .to_string(),
        );
    }
    if failure_outside {
        warnings.push("the JUnit report has a failure outside its test cases".to_string());
    }
    if scanner.entities {
        warnings
            .push("the JUnit report defines XML entities, which prog does not expand".to_string());
    }
    if !cut_off && count("incomplete") > 0 {
        warnings
            .push("a test in the JUnit report has a result prog does not understand".to_string());
    }
    warnings.extend(mismatches);
    if let Some(failures) = node_failures(text)
        && failures > 0
        && failed + errors == 0
    {
        warnings.push(format!(
            "the JUnit report counts {failures} failed tests that it does not list"
        ));
    }
    let counts = json!({
        "passed": count("passed"),
        "failed": failed,
        "errors": errors,
        "skipped": count("skipped"),
        "incomplete": count("incomplete"),
    });
    JunitReport {
        cases,
        counts,
        warnings,
    }
}

/// Playwright writes the project of a test only as the `hostname` of its
/// suite. Other tools write the machine's name there.
pub(crate) fn name_playwright_projects(payload: &mut Value, text: &str) {
    let mut suites = Vec::<Option<Rc<str>>>::new();
    let mut projects = Vec::new();
    for Span { token, .. } in Scanner::new(text) {
        match token {
            Token::Open {
                name,
                attributes,
                self_closing,
            } => match local(name) {
                "testsuites" | "testsuite" if !self_closing => {
                    let own = attribute(attributes, "hostname").filter(|name| !name.is_empty());
                    let own = own.map(|name| {
                        let name = name.chars().take(MAX_PROJECT_CHARS);
                        Rc::from(name.collect::<String>())
                    });
                    suites.push(own.or_else(|| suites.last().cloned().flatten()));
                }
                "testcase" => projects.push(suites.last().cloned().flatten()),
                _ => {}
            },
            Token::Close { name } if matches!(local(name), "testsuites" | "testsuite") => {
                suites.pop();
            }
            _ => {}
        }
    }
    let cases = payload.get_mut("testcases").and_then(Value::as_array_mut);
    let cases = cases.filter(|cases| cases.len() == projects.len());
    for (case, project) in cases.into_iter().flatten().zip(projects) {
        if let Some(project) = project {
            case["project"] = json!(&*project);
        }
    }
}

/// Text content of every `tag` element, nested markup removed.
pub(crate) fn element_texts(text: &str, tag: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut open: Option<String> = None;
    for span in Scanner::new(text) {
        match span.token {
            Token::Open {
                name,
                self_closing: false,
                ..
            } if open.is_none() && name.eq_ignore_ascii_case(tag) => open = Some(String::new()),
            Token::Close { name } if name.eq_ignore_ascii_case(tag) => {
                if let Some(value) = open.take() {
                    values.push(value.trim().to_string());
                }
            }
            Token::Text(raw) => {
                if let Some(value) = open.as_mut() {
                    value.push_str(&decode_entities(raw));
                }
            }
            Token::Literal(raw) => {
                if let Some(value) = open.as_mut() {
                    value.push_str(raw);
                }
            }
            _ => {}
        }
    }
    values
}

/// Every `<a>` element's target and line.
pub(crate) fn links(text: &str) -> Vec<Value> {
    let lines = LineIndex::new(text);
    Scanner::new(text)
        .filter_map(|span| match span.token {
            Token::Open {
                name, attributes, ..
            } if name.eq_ignore_ascii_case("a") => Some(json!({
                "href": attribute(attributes, "href"),
                "line_start": lines.line_at(span.start),
            })),
            _ => None,
        })
        .collect()
}

/// Whether two adjacent lines are a `---`/`+++` file header. A lone `--- `
/// line is a test log (`--- FAIL: TestX`) or a Markdown rule, not a diff.
pub(crate) fn has_diff_header(text: &str) -> bool {
    let mut previous = "";
    text.lines().any(|line| {
        let header = line.starts_with("diff --git ")
            || (previous.starts_with("--- ") && line.starts_with("+++ "));
        previous = line;
        header
    })
}

#[derive(Default)]
struct DiffFile {
    fields: Map<String, Value>,
    hunks: Vec<Value>,
}

impl DiffFile {
    fn new(header: &str, line: usize) -> Self {
        let mut fields = Map::new();
        fields.insert("header".to_string(), json!(header));
        fields.insert("line_start".to_string(), json!(line));
        Self {
            fields,
            hunks: Vec::new(),
        }
    }

    fn finish(mut self) -> Value {
        self.fields.insert("hunks".to_string(), json!(self.hunks));
        Value::Object(self.fields)
    }
}

struct Hunk {
    header: String,
    line_start: usize,
    lines: Vec<String>,
    /// Old and new lines still owed by the hunk header; `None` when the
    /// header states no counts (combined diffs).
    remaining: Option<(usize, usize)>,
    /// Whether changed lines follow the ones the header announces.
    is_longer: bool,
}

impl Hunk {
    fn contradicts_its_header(&self) -> bool {
        self.is_longer || self.remaining.is_some_and(|counts| counts != (0, 0))
    }
}

pub(crate) struct ParsedDiff {
    pub(crate) files: Vec<Value>,
    /// First lines of the hunks that have fewer or more lines than their header
    /// states: the diff was cut off or edited.
    pub(crate) miscounted_hunks: Vec<usize>,
}

/// Files and hunks of a unified diff, with or without `diff --git` lines.
/// Hunk line counts decide where a hunk ends, so a deleted line that starts
/// with `-- ` is never taken for a file header.
pub(crate) fn parse_diff_files(text: &str) -> ParsedDiff {
    let mut files = Vec::new();
    let mut file: Option<DiffFile> = None;
    let mut hunk: Option<Hunk> = None;
    let mut miscounted_hunks = Vec::new();
    let all = text.lines().collect::<Vec<_>>();
    let mut close = |file: &mut Option<DiffFile>, hunk: &mut Option<Hunk>, end: usize| {
        if let (Some(file), Some(hunk)) = (file.as_mut(), hunk.take()) {
            if hunk.contradicts_its_header() {
                miscounted_hunks.push(hunk.line_start);
            }
            file.fields.insert("line_end".to_string(), json!(end));
            file.hunks.push(json!({
                "header": hunk.header,
                "line_start": hunk.line_start,
                "line_end": end,
                "lines": hunk.lines,
            }));
        }
    };
    for (index, line) in all.iter().copied().enumerate() {
        let number = index + 1;
        if let Some(open) = hunk.as_mut() {
            let content = match open.remaining {
                Some((0, 0)) => {
                    let is_extra = is_extra_hunk_line(&all[index..]);
                    open.is_longer |= is_extra;
                    is_extra || line.starts_with('\\')
                }
                Some(remaining) => !starts_next_diff_part(&all[index..], remaining),
                None => !line.starts_with("diff --") && !line.starts_with("@@"),
            };
            if content {
                if let Some((old, new)) = open.remaining.as_mut() {
                    match line.as_bytes().first() {
                        Some(b'-') => *old = old.saturating_sub(1),
                        Some(b'+') => *new = new.saturating_sub(1),
                        Some(b'\\') => {}
                        _ => {
                            *old = old.saturating_sub(1);
                            *new = new.saturating_sub(1);
                        }
                    }
                }
                open.lines.push(line.to_string());
                continue;
            }
            close(&mut file, &mut hunk, index.max(1));
        }
        if let Some(header) = line.strip_prefix("diff --git ") {
            files.extend(file.take().map(DiffFile::finish));
            file = Some(DiffFile::new(header, number));
        } else if let Some(old) = line.strip_prefix("--- ")
            && let Some(new) = all
                .get(index + 1)
                .and_then(|next| next.strip_prefix("+++ "))
        {
            // Belongs to the open `diff --git` file unless that already has
            // hunks or paths of its own.
            let continues = file
                .as_ref()
                .is_some_and(|file| file.hunks.is_empty() && !file.fields.contains_key("old_path"));
            if !continues {
                files.extend(file.take().map(DiffFile::finish));
                file = Some(DiffFile::new(
                    &format!("{} {}", diff_path(old), diff_path(new)),
                    number,
                ));
            }
            if let Some(file) = file.as_mut() {
                file.fields
                    .insert("old_path".to_string(), json!(diff_path(old)));
                file.fields
                    .insert("new_path".to_string(), json!(diff_path(new)));
            }
        } else if line.starts_with("@@") {
            hunk = Some(Hunk {
                header: line.to_string(),
                line_start: number,
                lines: Vec::new(),
                remaining: hunk_counts(line),
                is_longer: false,
            });
        }
    }
    close(&mut file, &mut hunk, all.len().max(1));
    files.extend(file.map(DiffFile::finish));
    ParsedDiff {
        files,
        miscounted_hunks,
    }
}

/// Whether the first of `lines` still reads as a hunk line although the hunk has
/// all the lines its header states. `-- ` starts the signature of a mailed patch.
fn is_extra_hunk_line(lines: &[&str]) -> bool {
    let line = lines[0];
    let starts_file =
        line.starts_with("--- ") && lines.get(1).is_some_and(|next| next.starts_with("+++ "));
    line.starts_with(['+', '-', ' ']) && !starts_file && line.trim_end() != "--"
}

/// Whether the first of `lines` cannot belong to a hunk that still expects
/// `remaining` old and new lines. Hunk lines start with a space, `+`, `-`, or
/// `\`, so `diff --git` and `@@` never do. A `---`/`+++` pair can be changed
/// lines, except when a hunk header follows and this hunk needs more than them.
fn starts_next_diff_part(lines: &[&str], remaining: (usize, usize)) -> bool {
    let starts = |index: usize, prefix: &str| {
        lines
            .get(index)
            .is_some_and(|line: &&str| line.starts_with(prefix))
    };
    starts(0, "diff --")
        || starts(0, "@@ ")
        || (starts(0, "--- ") && starts(1, "+++ ") && starts(2, "@@ ") && remaining != (1, 1))
}

/// The path of a `---`/`+++` line, without the timestamp `diff -u` appends.
fn diff_path(value: &str) -> &str {
    value.split('\t').next().unwrap_or(value).trim_end()
}

/// `@@ -12,3 +12,4 @@` → (3, 4). An omitted count is 1.
fn hunk_counts(header: &str) -> Option<(usize, usize)> {
    let mut parts = header.strip_prefix("@@ ")?.split_whitespace();
    let count = |part: Option<&str>, sign: char| {
        let range = part?.strip_prefix(sign)?;
        match range.split_once(',') {
            Some((_, count)) => count.parse().ok(),
            None => range.parse::<usize>().ok().map(|_| 1),
        }
    };
    Some((count(parts.next(), '-')?, count(parts.next(), '+')?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmatched_elements_in_a_case_are_read_in_one_pass() {
        let started = std::time::Instant::now();
        let text = format!(
            "<testsuite><testcase name=\"a\">{}{}<failure/></a></testcase></testsuite>",
            "<a>".repeat(400_000),
            "</b>".repeat(400_000),
        );
        // The unclosed elements hide the end of the case.
        let report = parse_junit(&text);
        assert_eq!(report.cases.len(), 1);
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }

    #[test]
    fn deeply_nested_suites_are_read_in_one_pass() {
        let started = std::time::Instant::now();
        let deep = 200_000;
        let text = format!(
            "<testsuite hostname=\"chromium\">{}{}{}</testsuite>",
            "<testsuite>".repeat(deep),
            "<testcase name=\"a\"/>".repeat(deep),
            "</testsuite>".repeat(deep),
        );
        let report = parse_junit(&text);
        assert_eq!(report.warnings, Vec::<String>::new());
        let mut payload = json!({ "testcases": report.cases });
        name_playwright_projects(&mut payload, &text);
        assert_eq!(payload["testcases"][deep - 1]["project"], "chromium");
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }

    #[test]
    fn line_numbers_are_exact_at_line_starts() {
        let index = LineIndex::new("a\nbc\n\nd");
        for (offset, line) in [(0, 1), (1, 1), (2, 2), (4, 2), (5, 3), (6, 4)] {
            assert_eq!(index.line_at(offset), line, "offset {offset}");
        }
    }

    #[test]
    fn attributes_accept_every_quoting_style() {
        let text = " a=\"1 > 0\" b='it&apos;s' c = \"x\" d=bare disabled e=\"\"";
        for (name, value) in [
            ("a", Some("1 > 0")),
            ("b", Some("it's")),
            ("c", Some("x")),
            ("d", Some("bare")),
            ("disabled", Some("")),
            ("e", Some("")),
            ("missing", None),
        ] {
            assert_eq!(attribute(text, name).as_deref(), value, "{name}");
        }
        assert_eq!(attribute(" classname=\"c\"", "name"), None);
        assert_eq!(attribute("\" name=\"n\"", "name").as_deref(), Some("n"));
    }

    #[test]
    fn unknown_or_broken_entities_stay_as_written() {
        assert_eq!(
            decode_entities("&lt;a&#62;&#x41; &nbsp; & &#xD800; &amp;lt; é&"),
            "<a>A &nbsp; & &#xD800; &lt; é&"
        );
    }

    #[test]
    fn nested_suites_do_not_double_their_totals() {
        let report = parse_junit(
            r#"<testsuites><testsuite name="root" tests="2" failures="1"><testsuite name="a" tests="2" failures="1"><testcase name="x"/><testcase name="y"><failure/></testcase></testsuite></testsuite></testsuites>"#,
        );
        assert_eq!(report.warnings, Vec::<String>::new());
        let report = parse_junit(
            r#"<testsuites tests="2" failures="0"><testsuite tests="1"><testcase name="x"/></testsuite><testsuite tests="1"><testcase name="y"/></testsuite></testsuites>"#,
        );
        assert_eq!(report.warnings, Vec::<String>::new());
        let report = parse_junit(
            r#"<testsuites><testsuite tests="1"><testcase name="x"/></testsuite><testsuite tests="1"><testcase name="y"/></testsuite></testsuites>"#,
        );
        assert_eq!(report.warnings, Vec::<String>::new());
    }

    #[test]
    fn retried_passes_are_marked_flaky() {
        let report = parse_junit(
            r#"<testsuite><testcase name="x"><flakyFailure message="m">t</flakyFailure></testcase></testsuite>"#,
        );
        assert_eq!(report.cases[0]["status"], "passed");
        assert_eq!(report.cases[0]["flaky"], true);
    }

    #[test]
    fn googletest_skips_are_read_from_either_attribute() {
        let report = parse_junit(
            r#"<testsuite><testcase name="a" status="run" result="completed"/><testcase name="b" status="run" result="skipped"/><testcase name="c" status="notrun" result="suppressed"/></testsuite>"#,
        );
        let statuses = report
            .cases
            .iter()
            .map(|case| &case["status"])
            .collect::<Vec<_>>();
        assert_eq!(statuses, ["passed", "skipped", "skipped"]);
    }

    #[test]
    fn markup_scanner_never_panics_on_broken_input() {
        for text in [
            "<",
            "</",
            "<a",
            "<a b=\"",
            "<![CDATA[",
            "<!--",
            "<!DOCTYPE x [<!ENTITY a \"b\">]><testcase",
            "<testcase name='é",
            "< é",
            "<testcase></testcase></testcase>",
            "<é/>",
        ] {
            parse_junit(text);
            links(text);
            element_texts(text, "a");
            parse_diff_files(text);
        }
    }

    #[test]
    fn html_helpers_read_titles_and_links() {
        let html = "<html><title>A &amp; B</title>\n<a class=x\n href='/one'>1</a><h1>Hi <b>you</b></h1>\n<A HREF=\"/two\">2</A></html>";
        assert_eq!(element_texts(html, "title"), ["A & B"]);
        assert_eq!(element_texts(html, "h1"), ["Hi you"]);
        let links = links(html);
        assert_eq!(links[0], json!({"href": "/one", "line_start": 2}));
        assert_eq!(links[1], json!({"href": "/two", "line_start": 4}));
    }

    #[test]
    fn git_diffs_keep_one_entry_per_file() {
        let files = parse_diff_files(
            "diff --git a/x b/x\nindex 1..2\n--- a/x\n+++ b/x\n@@ -1,2 +1,1 @@ fn\n a\n-b\n\\ No newline at end of file\ndiff --git a/bin b/bin\nBinary files a/bin and b/bin differ\n",
        )
        .files;
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["header"], "a/x b/x");
        assert_eq!(files[0]["new_path"], "b/x");
        assert_eq!(files[0]["hunks"][0]["lines"].as_array().unwrap().len(), 3);
        assert_eq!(files[0]["hunks"][0]["line_end"], 8);
        assert_eq!(files[1]["hunks"], json!([]));
    }
}
