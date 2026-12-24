//! Leak and over-redaction regressions for the credential scanner.
//!
//! Every fake credential is assembled at runtime so this file never contains a
//! literal token.

use prog_core::{
    RedactionConfig, RedactionPolicy, RedactionRule, redact_sensitive_text,
    redact_sensitive_text_fragments,
};
use proptest::prelude::*;
use serde_json::{Value, json};

const TEXT: &str = "[REDACTED:observed_text_secret]";
const VALUE: &str = "[REDACTED:value_secret]";

fn alnum(len: usize) -> String {
    "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8S9t0U1v2W3x4Y5z6"
        .chars()
        .cycle()
        .take(len)
        .collect()
}

/// `(rule, text, secret)`. The secret must disappear and the rest must stay.
fn leaks() -> Vec<(&'static str, String, String)> {
    let long = alnum(40);
    let slash = format!("ab4/{}+Q", alnum(12));
    let azure = format!("{}==", alnum(86));
    let aws = format!("wJalrXUtnFEMI/K7MDENG/{}", "bPxRfiCYEXAMPLEKEY");
    let hook = format!("T0FAKE000/B0FAKE000/{}", alnum(24));
    let jwt = format!(
        "ey{}.ey{}.{}",
        "JhbGciOiJIUzI1NiJ9",
        "JzdWIiOiJmIn0",
        alnum(43)
    );
    // base64("user:fake-pass-1")
    let basic = "dXNlcjpmYWtlLXBhc3MtMQ==".to_string();
    vec![
        (
            "slack app token",
            format!("using xa{}-1-A0123-{long} now", "pp"),
            format!("1-A0123-{long}"),
        ),
        (
            "slack webhook",
            format!("POST https://hooks.slack.com/services/{hook} 200"),
            hook,
        ),
        (
            "stripe webhook secret",
            format!("signed with wh{}_{long} ok", "sec"),
            long.clone(),
        ),
        (
            "azure connection string",
            format!("AccountName=acct;AccountKey={azure};EndpointSuffix=core.windows.net"),
            azure,
        ),
        (
            "azure sas",
            format!("GET https://x.blob.core.windows.net/c?sv=2024&sig={long}&se=1"),
            long.clone(),
        ),
        (
            "database url",
            "connect postgres://app:Pw9xQz@db:5432/main".into(),
            "Pw9xQz".into(),
        ),
        (
            "database url with slash",
            "connect postgres://app:Pw/9x@Qz@db:5432/main".into(),
            "Pw/9x@Qz".into(),
        ),
        (
            "https url password",
            "clone https://bot:hunter2@git.example.com/r.git".into(),
            "hunter2".into(),
        ),
        (
            "redis url without user",
            "redis://:hunter2@cache:6379/0".into(),
            "hunter2".into(),
        ),
        (
            "token as url user",
            format!("clone https://{long}@git.example.com/r.git"),
            long.clone(),
        ),
        (
            "curl user flag",
            "curl -s -u admin:pw9 https://api.example.com/v1".into(),
            "pw9".into(),
        ),
        (
            "curl long user flag",
            "curl --user 'admin:my pw9' https://api.example.com/v1".into(),
            "my pw9".into(),
        ),
        ("bare user flag", "-u admin:pw9x".into(), "pw9x".into()),
        (
            "basic header",
            format!("curl -H 'Authorization: Basic {basic}' https://api.example.com"),
            basic.clone(),
        ),
        (
            "basic without header",
            format!("sent basic {basic} upstream"),
            basic,
        ),
        (
            "bearer with early slash",
            format!("curl -H 'Authorization: Bearer {slash}' https://api.example.com"),
            slash.clone(),
        ),
        (
            "bearer without header",
            format!("sent bearer {slash} upstream"),
            slash.clone(),
        ),
        (
            "aws secret after equals",
            format!("AWS_SECRET_ACCESS_KEY={aws}"),
            aws.clone(),
        ),
        (
            "aws secret in profile",
            format!("aws_profile=x key={aws}"),
            aws,
        ),
        (
            "short password",
            "login with password=pw1".into(),
            "pw1".into(),
        ),
        (
            "password with slash",
            "DB_PASSWORD=ab/cd9".into(),
            "ab/cd9".into(),
        ),
        (
            "password with several words",
            "DB_PASSWORD=correct horse battery9".into(),
            "correct horse battery9".into(),
        ),
        (
            "password with words after colon",
            "password: correct horse battery9".into(),
            "correct horse battery9".into(),
        ),
        (
            "spaced assignment",
            "password = correct horse9".into(),
            "correct horse9".into(),
        ),
        (
            "ruby hash",
            ":password => \"hunter2 x\",".into(),
            "hunter2 x".into(),
        ),
        (
            "python bytes literal",
            "password=b'my pw9'".into(),
            "my pw9".into(),
        ),
        (
            "triple quotes",
            "password = \"\"\"my pw9\"\"\"".into(),
            "my pw9".into(),
        ),
        (
            "annotated literal",
            "let password: &str = \"my pw9\";".into(),
            "my pw9".into(),
        ),
        (
            "compared literal",
            "assert password == 'my pw9'".into(),
            "my pw9".into(),
        ),
        (
            "nested json",
            r#"{"body":"{\"password\":\"my pw9\"}","ok":true}"#.into(),
            "my pw9".into(),
        ),
        (
            "argv list",
            "Command '['tool', '--password', 'my pw9']' failed".into(),
            "my pw9".into(),
        ),
        (
            "two-word key name",
            format!("API key: {slash}"),
            slash.clone(),
        ),
        ("jwt", format!("claims {jwt} accepted"), jwt),
        (
            "value on next line",
            "password:\n  hunter2\nnext: 1".into(),
            "hunter2".into(),
        ),
        (
            "words on next line",
            "password:\n  correct horse9\nnext: 1".into(),
            "correct horse9".into(),
        ),
        (
            "quoted value on next line",
            "\"password\":\n  \"hunter2\"\n".into(),
            "hunter2".into(),
        ),
        (
            "token on next line",
            format!("token:\n  {long}\n"),
            long.clone(),
        ),
        (
            "flag value on next line",
            "tool\n--password\nhunter2\n--mode\nread".into(),
            "hunter2".into(),
        ),
        (
            "shell continuation",
            "PASSWORD=\\\nhunter2\nls".into(),
            "hunter2".into(),
        ),
        (
            "flag continuation",
            "tool --password \\\n  hunter2 --mode read".into(),
            "hunter2".into(),
        ),
        (
            "yaml block",
            "db:\n  password: |\n    line one9\n    line two9\n  port: 1".into(),
            "two9".into(),
        ),
        (
            "name and value entry in json",
            r#"{"env":[{"name":"DB_PASSWORD","value":"my pw9"},{"name":"PORT"}]}"#.into(),
            "my pw9".into(),
        ),
        (
            "name and value entry in yaml",
            "env:\n  - name: DB_PASSWORD\n    value: my pw9\n  - name: PORT".into(),
            "my pw9".into(),
        ),
        (
            "yaml list",
            "passwords:\n  - hunter2\n".into(),
            "hunter2".into(),
        ),
    ]
}

fn value_scan(text: &str) -> (String, usize) {
    let (value, paths) = RedactionPolicy::default().apply_persistence(&json!({"log": text}));
    (value["log"].as_str().unwrap().to_string(), paths.len())
}

#[test]
fn credentials_are_redacted_in_text_and_in_json_strings() {
    let mut failures = Vec::new();
    for (rule, text, secret) in leaks() {
        assert!(text.contains(&secret), "{rule}: bad fixture");
        for (layer, (redacted, count)) in [
            ("text", redact_sensitive_text(&text)),
            ("value", value_scan(&text)),
        ] {
            if redacted.contains(&secret) || count == 0 {
                failures.push(format!("{layer} / {rule}: {redacted}"));
            }
        }
    }
    assert!(failures.is_empty(), "leaked:\n{}", failures.join("\n"));
}

#[test]
fn redaction_is_idempotent_within_and_across_layers() {
    for (rule, text, _) in leaks() {
        let (first, _) = redact_sensitive_text(&text);
        let (second, count) = redact_sensitive_text(&first);
        assert_eq!(second, first, "{rule}");
        assert!(count > 0, "{rule}: markers must stay redaction evidence");
        assert_eq!(value_scan(&first), (first.clone(), 0), "{rule}");
        let (value, _) = value_scan(&text);
        assert_eq!(value_scan(&value), (value.clone(), 0), "{rule}");
        assert_eq!(redact_sensitive_text(&value).0, value, "{rule}");
    }
}

/// The rest of the line is evidence and must survive its secret.
#[test]
fn one_secret_costs_only_itself() {
    for (text, expected) in [
        (
            "connect postgres://app:Pw9xQz@db:5432/main".to_string(),
            format!("connect postgres://app:{TEXT}@db:5432/main"),
        ),
        (
            "curl -s -u admin:pw9 https://api.example.com/v1".to_string(),
            format!("curl -s -u admin:{TEXT} https://api.example.com/v1"),
        ),
        (
            "curl -H 'Authorization: Bearer abc/def' https://api.example.com".to_string(),
            format!("curl -H 'Authorization: {TEXT}' https://api.example.com"),
        ),
        (
            "GET /v1?api_key=abcdef&state=open HTTP/1.1".to_string(),
            format!("GET /v1?api_key={TEXT}&state=open HTTP/1.1"),
        ),
        (
            "level=info password=pw1 user=bob".to_string(),
            format!("level=info password={TEXT} user=bob"),
        ),
        (
            "Server=db;Password=a b;Database=main".to_string(),
            format!("Server=db;Password={TEXT};Database=main"),
        ),
        (
            "Config(password='a b', port=1)".to_string(),
            format!("Config(password='{TEXT}', port=1)"),
        ),
    ] {
        assert_eq!(redact_sensitive_text(&text).0, expected);
        assert_eq!(value_scan(&text).0, expected.replace(TEXT, VALUE));
    }
}

#[test]
fn one_token_in_a_long_log_leaves_the_log_readable() {
    let jwt = format!(
        "ey{}.ey{}.{}",
        "JhbGciOiJIUzI1NiJ9",
        "JzdWIiOiJmIn0",
        alnum(43)
    );
    let mut lines: Vec<String> = (0..200).map(|n| format!("test case_{n} ... ok")).collect();
    lines[100] = format!("issued {jwt} for bob");
    let log = lines.join("\n");
    let (redacted, paths) = value_scan(&log);
    assert_eq!(paths, 1);
    lines[100] = format!("issued {VALUE} for bob");
    assert_eq!(redacted, lines.join("\n"));
}

fn pem(label: &str, lines: usize) -> String {
    let body = (0..lines)
        .map(|n| {
            if n + 1 == lines {
                "Zz9+/A==".to_string()
            } else {
                format!("{n:02}{}", alnum(62))
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----")
}

/// Any 12-character window of the body would be a leak.
fn assert_no_pem_body(rule: &str, redacted: &str) {
    for n in 0..24 {
        let line = format!("{n:02}{}", alnum(62));
        assert!(!redacted.contains(&line[..14]), "{rule}: {redacted}");
        assert!(!redacted.contains(&line[50..]), "{rule}: {redacted}");
    }
    assert!(!redacted.contains("Zz9+/A=="), "{rule}: {redacted}");
}

#[test]
fn pem_bodies_are_redacted_whole_or_truncated() {
    let label = format!("RSA {} KEY", "PRIVATE");
    let whole = pem(&label, 24);
    let body_only_tail = whole.split_once('\n').unwrap().1;
    let cut = &whole[..whole.len() / 2];
    let prefixed = whole
        .lines()
        .map(|line| format!("2026-01-01T00:00:00Z app | {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let escaped = format!("{{\"key_file\":\"{}\"}}", whole.replace('\n', "\\n"));
    for (rule, text) in [
        ("whole", format!("before\n{whole}\nafter")),
        ("no end line", format!("before\n{cut}")),
        ("no begin line", format!("{body_only_tail}\nafter")),
        ("log prefix", format!("before\n{prefixed}\nafter")),
        ("json escapes", escaped),
        ("pgp", pem(&format!("PGP {} KEY BLOCK", "PRIVATE"), 24)),
    ] {
        let (redacted, count) = redact_sensitive_text(&text);
        assert_no_pem_body(rule, &redacted);
        assert!(count > 0, "{rule}");
        assert_eq!(redact_sensitive_text(&redacted).0, redacted, "{rule}");
        assert_no_pem_body(rule, &value_scan(&text).0);
        for context in ["before", "after"] {
            assert_eq!(redacted.contains(context), text.contains(context), "{rule}");
        }
    }
    // Naming the format is not a key.
    let prose = format!("error: expected a -----BEGIN {label}----- line");
    assert_eq!(redact_sensitive_text(&prose), (prose.clone(), 0));
}

#[test]
fn object_keys_never_carry_a_credential() {
    let token = format!("gh{}_{}", "p", alnum(36));
    let other = format!("gh{}_{}", "p", alnum(37));
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&json!({
        "quota": {token.clone(): 1, other.clone(): 2, "plain": 3}
    }));
    let text = redacted.to_string();
    assert!(!text.contains(&token) && !text.contains(&other), "{text}");
    assert!(paths.iter().all(|path| !path.contains("ghp_")), "{paths:?}");
    // Both entries survive under distinct keys.
    assert_eq!(redacted["quota"].as_object().unwrap().len(), 3);
    assert_eq!(redacted["quota"]["plain"], 3);
    let again = RedactionPolicy::default().apply_persistence(&redacted);
    assert_eq!(again, (redacted, Vec::new()));
}

#[test]
fn argument_vectors_and_storage_keys_in_json_are_redacted() {
    let key = format!("{}==", alnum(86));
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&json!({
        "argv": ["tool", "--password", "my pw9", "--mode", "read"],
        "accountKey": key,
        "account_key": "ACME-1",
        "env": [{"name": "API_TOKEN", "value": "x9"}, {"name": "PORT", "value": "80"}],
        "tests": [{"name": "auth::session::x", "value": "ok"}]
    }));
    assert_eq!(
        redacted,
        json!({
            "argv": ["tool", "--password", VALUE, "--mode", "read"],
            "accountKey": VALUE,
            "account_key": "ACME-1",
            "env": [{"name": "API_TOKEN", "value": VALUE}, {"name": "PORT", "value": "80"}],
            "tests": [{"name": "auth::session::x", "value": "ok"}]
        })
    );
    assert_eq!(paths.len(), 3);
}

/// Real-shaped output of test runners, compilers, and package managers that
/// mentions tokens, sessions, cookies, and passwords without containing any.
const BENIGN: &[&str] = &[
    // Rust test names and diagnostics.
    "test auth::session::refresh_keeps_token ... ok",
    "test session::tests::expired ... FAILED",
    "---- auth::token::parse_rejects_empty stdout ----",
    "thread 'auth::session::x' panicked at src/session.rs:42:9:",
    "failures:\n    auth::session::x\n    token::y\n\ntest result: FAILED. 1 passed; 2 failed",
    "error[E0433]: failed to resolve: use of undeclared crate or module `session`",
    "error[E0308]: mismatched types\n  --> src/token.rs:7:18\n   |\n7  |     let token: Token = parse(input);\n   |                -----   ^^^^^^^^^^^^ expected `Token`, found `Option<Token>`",
    "12 | fn login(password: &str, token: String, session: &mut Session) -> Result<()> {",
    "9  |     let token = lexer.next().unwrap();",
    "   Compiling cookie v0.18.1",
    // Python.
    "E       assert token == expected",
    "E       AssertionError: assert session.token == other.token",
    "tests/test_session.py::test_token_refresh PASSED                 [ 50%]",
    "tests/test_auth.py:12: in test_password\n    assert token != previous_token",
    "error: Argument \"token\" to \"login\" has incompatible type \"int\"; expected \"str\"",
    "TypeError: login() missing 1 required positional argument: 'password'",
    "tokenizers==0.20.1\naiohttp-session==2.12.0\ncookiecutter==2.6.0",
    "Settings(token=None, password=None, debug=True)",
    // JavaScript and TypeScript.
    "  ✓ session › rejects an expired token (4 ms)",
    "src/session.ts(4,7): error TS2322: Type 'number' is not assignable to type 'string'.",
    "  token: string;\n  password?: string;",
    "added 212 packages, and audited 213 packages in 4s",
    // Go, Java, shell.
    "--- FAIL: TestSessionToken (0.00s)\n    session_test.go:12: unexpected status 401",
    "ok  \tgithub.com/acme/app/session\t0.012s",
    "[INFO] Tests run: 12, Failures: 0 -- in com.acme.SessionTokenTest",
    "PWD=/home/ci/app",
    "docker run --rm -u 1000:1000 -v /src:/src node:22 npm test",
    "docker run --user node:node app",
    // Validation, help, references, masks.
    "password: must be at least 8 characters",
    "token: expired",
    "error: the following required arguments were not provided:\n  --token <TOKEN>",
    "      --token <TOKEN>\n          API token used for uploads [env: APP_TOKEN=]",
    "the --token flag is required",
    "docker login --password $REGISTRY_PASSWORD registry.example.com",
    "password: ${{ secrets.DB_PASSWORD }}",
    "  token: ***",
    // URLs that contain `:` and `@` without credentials.
    "Local: http://localhost:5173/@fs/app/main.ts",
    "GET http://[::1]:8080/@vite/client 200",
    "npm http fetch GET 200 https://registry.npmjs.org/@acme/session 31ms",
    "remote: https://github.com/acme/app.git",
    "cloning ssh://git@github.com:22/acme/app.git",
    "Basic authentication required for bearer tokens",
];

#[test]
fn ordinary_build_and_test_output_is_never_redacted() {
    let mut failures = Vec::new();
    for text in BENIGN {
        let (redacted, count) = redact_sensitive_text(text);
        if count != 0 || redacted != *text {
            failures.push(format!("text: {redacted}"));
        }
        let (redacted, count) = value_scan(text);
        if count != 0 || redacted != *text {
            failures.push(format!("value: {redacted}"));
        }
    }
    // Together as one log: no rule may join unrelated lines.
    let log = BENIGN.join("\n");
    let (redacted, count) = redact_sensitive_text(&log);
    if count != 0 {
        failures.push(format!("joined ({count}): {redacted}"));
    }
    assert!(
        failures.is_empty(),
        "over-redacted:\n{}",
        failures.join("\n")
    );
}

/// Each exemption above, one step away from its benign form.
#[test]
fn exemptions_do_not_extend_to_neighboring_secrets() {
    for (text, secret) in [
        ("auth::session: hunter2zz9", "hunter2zz9"),
        ("assert token == \"hunter2zz9\"", "hunter2zz9"),
        ("token: String = \"hunter2zz9\"", "hunter2zz9"),
        ("password = open(\"hunter2zz9\")", "hunter2zz9"),
        ("password: None9xx", "None9xx"),
        ("password: must9xx", "must9xx"),
        ("password=must be hunter2", "hunter2"),
        ("password=<hunter2>", "<hunter2>"),
        ("password=$ecret9", "$ecret9"),
        ("pwd=/hunter2/x9", "/hunter2/x9"),
        ("password: Password9", "Password9"),
        ("curl -u 1000:1000 https://x", ":1000"),
        ("http://user:5173x@localhost/", "5173x"),
    ] {
        for (layer, redacted) in [
            ("text", redact_sensitive_text(text).0),
            ("value", value_scan(text).0),
        ] {
            assert!(!redacted.contains(secret), "{layer}: {redacted}");
        }
    }
}

#[test]
fn configured_names_apply_inside_strings() {
    let policy = RedactionPolicy::from_config(&RedactionConfig {
        extra_keywords: vec!["social".to_string()],
        allowlist: vec!["session_id".to_string()],
        ..RedactionConfig::default()
    });
    let (value, _) = policy.apply_persistence(&json!({
        "a": "{\"social\":\"kw 1234\"}", "b": "social: kw 1234", "c": "session_id=abcdef123456"
    }));
    assert!(!value.to_string().contains("kw 1234"), "{value}");
    assert_eq!(value["c"], "session_id=abcdef123456");
    // Replacing the field keywords does not switch off in-string names.
    let replaced = RedactionPolicy::from_config(&RedactionConfig {
        keywords: Some(vec!["social".to_string()]),
        ..RedactionConfig::default()
    });
    let (value, _) = replaced.apply_persistence(&json!({"a": "password=hunter2"}));
    assert!(!value.to_string().contains("hunter2"));
}

#[test]
fn secret_split_across_fragments_is_redacted_for_every_rule() {
    for (rule, text, secret) in leaks() {
        let middle = text.find(&secret).unwrap() + secret.len() / 2;
        let boundary = (middle..text.len())
            .find(|at| text.is_char_boundary(*at))
            .unwrap();
        let (parts, count) =
            redact_sensitive_text_fragments(&[&text[..boundary], &text[boundary..]]);
        assert!(count > 0, "{rule}");
        assert!(!parts.concat().contains(&secret), "{rule}: {parts:?}");
        for half in [&secret[..secret.len() / 2], &secret[secret.len() / 2..]] {
            if half.len() >= 6 {
                assert!(!parts.concat().contains(half), "{rule}: {parts:?}");
            }
        }
    }
}

/// Minified captures put everything on one line; no rule may rescan it for
/// every name.
#[test]
fn long_single_line_captures_scan_in_linear_time() {
    let record = r#"{\"token\":\"abc\",\"n\":1} token=abc session: x9 -u a:b "session": "y","#;
    let time = |bytes: usize| {
        let text = record.repeat(bytes / record.len());
        (0..2)
            .map(|_| {
                let started = std::time::Instant::now();
                let (_, count) = redact_sensitive_text(&text);
                assert!(count > 1000);
                started.elapsed()
            })
            .min()
            .unwrap()
    };
    // Four times the text takes 4 times as long, or 16 times when a rule reads
    // the line again for every name. How fast the machine is does not matter.
    let (small, large) = (time(250_000), time(1_000_000));
    assert!(large < small * 9, "not linear: {small:?} -> {large:?}");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn redaction_is_idempotent_on_arbitrary_text(
        parts in prop::collection::vec(prop::sample::select(vec![
            "password", "token", "session", "API key", "--secret", "-u", "Authorization", "bearer ",
            "basic ", ":", "=", "==", "::", "=>", " ", "\n", "  ", "\\\n", "\"", "'", "\\\"", "`", ",", ";",
            "&", "?", "- ", "|", "abc", "hunter2", "a/b9", "x:y", "https://", "u:p@h", "None", "<T>", "$A",
            "[REDACTED:value_secret]", "[REDACTED:observed_text_secret]", "{", "}", "String", "(x)", "雪",
        ]), 1..24)
    ) {
        let text = parts.concat();
        let (first, _) = redact_sensitive_text(&text);
        prop_assert_eq!(&redact_sensitive_text(&first).0, &first, "from {:?}", text);
        let policy = RedactionPolicy::default();
        let (value, _) = policy.apply_persistence(&json!({"log": text}));
        let (again, paths) = policy.apply_persistence(&value);
        prop_assert_eq!(&again, &value);
        prop_assert!(paths.is_empty());
    }

    #[test]
    fn passwords_never_survive_common_contexts(
        secret in "[A-Za-z0-9/+!@#%^*_.-]{4,24}[0-9]",
        context in prop::sample::select(vec![
            "password={}", "DB_PASSWORD={}", "password: {}", "\"password\": \"{}\"", "--password {}",
            "export PASSWORD='{}'", "password:\n  {}", "[\"--password\", \"{}\"]",
        ])
    ) {
        let text = context.replace("{}", &secret);
        prop_assert!(!redact_sensitive_text(&text).0.contains(&secret), "{}", text);
        let value: Value = json!({"log": text});
        let (redacted, _) = RedactionPolicy::default().apply_persistence(&value);
        prop_assert!(!redacted["log"].as_str().unwrap().contains(&secret), "{}", text);
    }
}

#[test]
fn redacting_lines_keeps_one_entry_per_line() {
    let label = format!("RSA {} KEY", "PRIVATE");
    let block = pem(&label, 24);
    let text = format!("one\r\n{block}\npassword:\n  hunter2\n\nlast");
    let (lines, count) = RedactionPolicy::default().redact_text_lines(&text);
    assert_eq!(lines.len(), text.lines().count());
    assert_eq!(count, 2);
    assert_no_pem_body("lines", &lines.join("\n"));
    assert!(!lines.join("\n").contains("hunter2"));
    assert_eq!(lines[0], "one");
    assert!(lines[1..27].iter().all(|line| line.contains(TEXT)));
    assert_eq!(lines[lines.len() - 2], "");
    assert_eq!(lines[lines.len() - 1], "last");
    for benign in ["", "a", "a\n", "a\r\nb\n\nc", "雪\nx"] {
        let (lines, count) = RedactionPolicy::default().redact_text_lines(benign);
        assert_eq!(lines, benign.lines().collect::<Vec<_>>());
        assert_eq!(count, 0);
    }
}

#[test]
fn policy_text_redaction_uses_configured_names() {
    let mut policy = RedactionPolicy::default();
    policy.allowlist.push("session_id".to_string());
    policy.rules.push(RedactionRule {
        name: "env_extra".to_string(),
        class: prog_core::RedactionClass::Persistence,
        field_names: vec!["social".to_string()],
    });
    let (text, count) = policy.redact_text("social: kw 1234\nsession_id=abcdef123456");
    assert_eq!(text, format!("social: {TEXT}\nsession_id=abcdef123456"));
    assert_eq!(count, 1);
}

/// `--token-file PATH` and `--password-stdin` say where the secret is. Only
/// the location is visible, and a literal secret next to them is still caught.
#[test]
fn flags_that_name_a_location_keep_their_value() {
    let policy = RedactionPolicy::default();
    let redact = |args: &[&str]| {
        policy.redact_argv(&args.iter().map(ToString::to_string).collect::<Vec<_>>())
    };
    for args in [
        &["tool", "--token-file", "/etc/tool/credentials"][..],
        &["tool", "--token-file=/etc/tool/credentials"],
        &["tool", "--client-secret-path", "conf/app.json", "run"],
        &["tool", "--api-key-env", "SERVICE_VARIABLE"],
        &[
            "docker",
            "login",
            "--password-stdin",
            "registry.example.test",
        ],
    ] {
        assert_eq!(redact(args), args, "{args:?}");
    }
    let secret = format!("Fake{}", "Zx81Qw93LmPo");
    for args in [
        &["tool", "--token", &secret][..],
        &["tool", "--file-token", &secret],
        &["tool", "--password-stdin", "--token", &secret],
        &["tool", "--token-file", "/x", "--password", &secret],
        &["tool", "--token-file", &format!("--password={secret}")],
        &["tool", "--profile-secret", &secret],
    ] {
        assert!(!redact(args).join(" ").contains(&secret), "{args:?}");
    }
}

#[test]
fn location_names_in_text_keep_paths_but_not_literals() {
    let policy = RedactionPolicy::default();
    for text in [
        "DB_PASSWORD_FILE=/run/secrets/db_password",
        "export TOKEN_PATH=~/.config/tool/token",
        "secret_file: ./conf/app.json",
    ] {
        assert_eq!(policy.redact_text(text), (text.to_string(), 0));
    }
    let secret = format!("Fake{}", "Zx81Qw93LmPo");
    for text in [
        format!("DB_PASSWORD_FILE={secret}"),
        format!("DB_PASSWORD=/{secret}/x"),
        format!("TOKEN_PATH=/x password={secret}"),
    ] {
        assert!(!policy.redact_text(&text).0.contains(&secret), "{text}");
    }
}
