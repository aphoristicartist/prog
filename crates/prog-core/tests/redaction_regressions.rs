//! Every form in which v0.2.1 redacted a value and a later scanner did not,
//! kept as a table so that a new exemption cannot quietly bring one back.
//!
//! The rule: a value next to a sensitive name is redacted unless it is one of
//! the exemptions named in `the_only_exemptions`. Fake values are assembled at
//! run time, so this file never contains a literal token.

use std::time::{Duration, Instant};

use prog_core::{RedactionPolicy, redact_sensitive_text};
use serde_json::{Value, json};

/// Values without anything recognizable about them except their shape.
fn shapes() -> Vec<(&'static str, String)> {
    vec![
        ("hex", format!("9944b09199c6{}", "2bcf9418ad84")),
        // Letters only, and it contains the word a type name would contain.
        ("mixed-case word", format!("Live{}AbCdEfGh", "Key")),
        ("letters and digits", format!("hunter2{}", "zz9Qx")),
        ("symbols", format!("x9/Qw+7L{}", "m.Zk3=")),
        (
            "uuid",
            format!("3f1c9a52-7d0e-{}", "4b6a-9e21-0c5d8f7a1b34"),
        ),
    ]
}

/// `{}` is the secret.
const FORMS: &[&str] = &[
    // Header schemes that look like type names.
    "Authorization: Token {}",
    "Authorization: ApiKey {}",
    "Authorization: Key {}",
    "Authorization: GenieKey {}",
    "Authorization: SharedKey acct:{}",
    "Authorization: Session {}",
    "Authorization: AccessToken {}",
    "Authorization: Credential {}",
    "Proxy-Authorization: Token {}",
    "> Authorization: Token {}\n> Accept: */*",
    "curl -H 'Authorization: Token {}' https://api.example.com",
    "curl \"--header=Authorization: ApiKey {}\" https://api.example.com",
    "{\"headers\":\"Authorization: Token {}\"}",
    "\"Authorization\": \"Token {}\"",
    "\"Authorization: Digest username=\"b\", response=\"{}\"\"",
    "Cookie: JSESSIONID=ABC123DEF456; sso={}",
    "Cookie: SessionToken=abc123; auth={}",
    "Set-Cookie: SessionToken={}; Path=/",
    // Unquoted cookies outside a header.
    "COOKIE=sid=abc123;auth={}",
    "COOKIE=sid=abc123; auth={}",
    "curl --cookie sid=abc123;auth={} https://api.example.com",
    // Values that start with the name of a built-in type.
    "api_key: int-{}",
    "password: any-{}",
    "password: string.{}",
    "client_secret: object-{}",
    "password: number#{}",
    "password: float+{}",
    "password: bool!{}",
    "token: str|{}",
    "api_key: bytes,{}",
    "token: String){}",
    "password: string;{}",
    "token: string = {}",
    "token: &str = {}",
    "token: Option<{}>",
    // Values that are, or follow, something like a type name.
    "api_key: {}",
    "api_key: {} and more text",
    "token: AccessToken {}",
    "token: AccessToken = {}",
    "token: AccessToken(\"{}\")",
    "session: SessionToken({})",
    "credential: ApiKey { inner: \"{}\" }",
    "credential: AccessKey {id: x, value: {}}",
    "token: AuthToken { raw: {} }",
    "token: AuthToken {\n    raw: \"{}\",\n}",
    // A message about a field that quotes the value.
    "password: expected {}",
    "password: incorrect, use {}",
    "password: is not {}",
    "password: must not be {} again",
    "token: invalid {}",
    "token: expired ({})",
    // Calls that wrap the value.
    "token = decode({})",
    "password = Secret({})",
    "api_key = SecretStr({})\n",
    "password = b64({}).strip()",
    "token = Token({}, 5);",
    // Operators that are part of the value or have no spaces around them.
    "token=={}",
    "DB_PASSWORD=={}",
    "DB_PASSWORD==={}",
    "password=~{}",
    "password::{}",
    "password::from(\"{}\")",
    "\"password\" == \"{}\"",
    "'password'=='{}'",
    // Paths, references, placeholders, and block markers.
    "DB_PASSWORD_FILE=/{}",
    "PWD=/{}",
    "PWD=/{}+x",
    "Server=x;PWD=/{};x=y",
    "password=${}",
    "password=%{}%",
    "password=<{}>",
    "password: |{}",
    "password: >9{}",
    // Values cut short by a character they contain.
    "https://api.example.com/?token=ab'{}",
    "https://api.example.com/?token=ab#{}",
    "https://api.example.com/?token=ab&{}",
    "https://api.example.com/?token=ab>{}",
    "password=ab9;c={}",
    "password=ab9&c={}",
    "password=b'ab'{}",
    "password=\"ab\"{}",
    "password=ab'{}",
];

fn in_text(text: &str) -> String {
    redact_sensitive_text(text).0
}

fn in_value(text: &str) -> String {
    let (value, _) = RedactionPolicy::default().apply_persistence(&json!(text));
    value.as_str().unwrap().to_string()
}

/// What `run` stores: the text layer, then the value layer.
fn stored(text: &str) -> String {
    in_value(&in_text(text))
}

#[test]
fn no_form_that_was_redacted_before_stays_in_clear() {
    let mut leaked = Vec::new();
    for form in FORMS {
        for (shape, secret) in shapes() {
            let text = form.replace("{}", &secret);
            for (layer, result) in [
                ("text", in_text(&text)),
                ("value", in_value(&text)),
                ("stored", stored(&text)),
            ] {
                if result.contains(&secret) {
                    leaked.push(format!("{layer} / {shape}: {text:?} -> {result:?}"));
                }
                let again = if layer == "text" {
                    in_text(&result)
                } else {
                    in_value(&result)
                };
                assert_eq!(again, result, "not idempotent: {layer}, {text:?}");
            }
        }
    }
    assert!(leaked.is_empty(), "leaked:\n{}", leaked.join("\n"));
}

/// The complete list of what may follow a sensitive name and stay readable.
/// Extend it only for text that cannot carry a credential.
#[test]
fn the_only_exemptions() {
    let exempt: &[(&str, &[&str])] = &[
        (
            "a type annotation, up to a real delimiter",
            &[
                "fn login(password: &str, token: String, session: &mut Session) {",
                "token: Option<String>, session: Option<&'a mut Session>)",
                "  token: string;\n  password?: string;\n  session: Session | null;",
                "def login(token: str | None = None, password: str = \"\") -> None:",
                "struct Login { token: [u8; 32], cookie: Cookie }",
                "session: Session",
                "let token: Token = parse(input);",
                "credential: aws::Credentials,",
            ],
        ),
        (
            "a call whose arguments are ordinary names",
            &[
                "let token = lexer.next().unwrap();",
                "session = Session(engine)",
                "const session = await db.session.create({ userId })",
                "token = secrets.token_hex(32)",
            ],
        ),
        (
            "a message about the field, in ordinary words",
            &[
                "password: must be at least 8 characters",
                "password: is required",
                "token: expired",
                "api_key: missing",
                "secret: not found",
            ],
        ),
        (
            "help text after a flag",
            &[
                "the --token flag is required",
                "--password or --token must be set",
            ],
        ),
        (
            "a module path or a test name",
            &[
                "test auth::session::refresh_keeps_token ... ok",
                "test token::tests::case_1 ... ok",
                "use session::{Store, tests};",
                "tests/test_auth.py::TestToken::test_ok PASSED",
            ],
        ),
        (
            "a comparison with an unquoted operand",
            &[
                "assert token == expected",
                "if (session !== null && token === other) {",
            ],
        ),
        (
            "a version pin",
            &["tokenizers==0.20.1", "aiohttp-session==2.12.0"],
        ),
        (
            "a reference to an environment variable or a template field",
            &[
                "password=$DB_PASSWORD",
                "password: ${DB_PASSWORD}",
                "password: ${{ secrets.DB_PASSWORD }}",
                "password=%DB_PASSWORD%",
            ],
        ),
        (
            "a placeholder in words",
            &[
                "--token <TOKEN>",
                "password=<your password>",
                "api_key: <api-key>",
            ],
        ),
        (
            "another tool's mask, or no value at all",
            &[
                "token: ***",
                "password=None",
                "session: null,",
                "secret: undefined",
            ],
        ),
        (
            "the shell's working directory",
            &["PWD=/home/ci/app", "OLDPWD=/tmp"],
        ),
        (
            "a file path under a name that says so",
            &[
                "DB_PASSWORD_FILE=/run/secrets/db_password",
                "TOKEN_PATH=~/.config/tool/token",
            ],
        ),
    ];
    let mut changed = Vec::new();
    for (reason, texts) in exempt {
        for text in *texts {
            let result = stored(text);
            if result != *text {
                changed.push(format!("{reason}: {text:?} -> {result:?}"));
            }
        }
    }
    assert!(changed.is_empty(), "over-redacted:\n{}", changed.join("\n"));
}

/// In JSON strings the short values of weak names stay, as in v0.2.1.
#[test]
fn a_following_pair_still_ends_the_value() {
    for (text, kept) in [
        ("Server=db;Password=a b;Database=main", ";Database=main"),
        (
            "GET /v1?api_key=abcdef&state=open HTTP/1.1",
            "&state=open HTTP/1.1",
        ),
        ("level=info password=pw1 user=bob", " user=bob"),
        ("Cookie: a=1; b=2\nHost: example.com", "\nHost: example.com"),
    ] {
        let result = in_text(text);
        assert_ne!(result, text);
        assert!(result.ends_with(kept), "{result}");
    }
}

/// Quotes and multi-byte characters around `user:password`.
#[test]
fn quotes_around_a_login_never_panic() {
    for text in [
        "curl --user \"jos\u{e9}:pw'\" https://x",
        "-u \":''''''''\"",
        "-u ':\"\"\"\"'",
        "--user=\u{e9}\u{e9}:a'",
        "curl -u \"\u{96ea}:\u{96ea}''\"",
        "--proxy-user 'a:b\"\"'",
    ] {
        let once = in_text(text);
        assert_eq!(in_text(&once), once, "{text}");
        let once = in_value(text);
        assert_eq!(in_value(&once), once, "{text}");
        RedactionPolicy::default().redact_text_lines(text);
    }
    assert!(!in_text("curl --user \"jos\u{e9}:pw9'\" https://x").contains("pw9"));
}

/// Repeating one of these must cost time in proportion to its length. Each was
/// quadratic: some rule looked far ahead for every name it met.
const REPEATED: &[&str] = &[
    "token: str ",
    "token: &str",
    "--token:String\\n",
    "token: AuthToken<",
    "token = f(x) ",
    "token = f((((",
    "\"DB_PASSWORD=abc\",",
    "\"Cookie: a=b\",",
    "password:must be;",
    "password: must be ",
    ";Token--user=Cookie",
    "0--user=token;eyJCookie",
    "[REDACTED",
    "[REDACTED:a",
    "session=a;",
    "token: AuthToken { a ",
    "password=|",
    "password: |\n",
    "password:\n",
    "password:\r",
    "password: |\r",
    "a','password=\u{e9}",
    "'password=|',",
    "-----BEGIN RSA PRIVATE KEY----- ",
    "-----END RSA PRIVATE KEY----- ",
    "\u{1b}[1mtoken\u{1b}[0m: a ",
    "-u a:b ",
    "https://a:1/b@",
    "eyJ",
];

#[test]
fn scanning_time_grows_with_the_length_of_the_text() {
    fn fastest(text: &str, runs: usize) -> Duration {
        (0..runs)
            .map(|_| {
                let started = Instant::now();
                std::hint::black_box(redact_sensitive_text(text));
                std::hint::black_box(RedactionPolicy::default().apply_persistence(&json!(text)));
                started.elapsed()
            })
            .min()
            .unwrap()
    }
    let mut slow = Vec::new();
    for pattern in REPEATED {
        let small = pattern.repeat(2_000 / pattern.len());
        let large = pattern.repeat(16 * 2_000 / pattern.len());
        // Sixteen times the text takes 16 times as long, or 256 times when a
        // rule is quadratic. The bound sits between the two, and the floor
        // keeps timer noise on a small sample from deciding.
        let base = fastest(&small, 3).max(Duration::from_millis(2));
        let took = fastest(&large, 1);
        if took > base * 80 && fastest(&large, 2) > base * 80 {
            slow.push(format!("{pattern:?}: {base:?} -> {took:?}"));
        }
    }
    assert!(slow.is_empty(), "not linear:\n{}", slow.join("\n"));
}

/// A name at the end of a line is often a message, and the next line is then
/// the evidence that matters.
#[test]
fn a_test_result_after_a_name_is_never_swallowed() {
    for name in [
        "reset password:",
        "Password:",
        "Enter new secret:",
        "API key:",
        "invalid token:",
        "  password:",
    ] {
        for line in [
            "FAILED test_a.py::test_other - assert 1 == 2",
            "test_a.py::test_other FAILED",
            "test_a.py::test_x PASSED                       [ 50%]",
            "ERROR tests/test_a.py - ImportError",
            "=== RUN   TestLogin",
            "--- FAIL: TestLogin (0.00s)",
            "===== 1 failed, 1 passed in 0.01s =====",
            "\u{2715} logs in (3 ms)",
            "\u{2716} logs in",
            "\u{2713} logs in",
            "(fail) login > works",
            "Traceback (most recent call last):",
            "error[E0425]: cannot find value `x` in this scope",
            "1 failed, 2 passed in 0.1s",
            "AssertionError",
            "E       AssertionError: boom",
            "thread 'main' panicked at src/a.rs:3:5:",
            "src/a.ts(3,5): error TS2304: Cannot find name 'x'",
            "tests/test_a.py::test_x",
            "PASSED",
            "Finished in 0.2 seconds",
            "running 3 tests",
            "> tsc --noEmit",
            "..F.                               [100%]",
            "File \"a.py\", line 3, in <module>",
            "= note: expected type `u8`",
            "= help: use `parse`",
        ] {
            for text in [
                format!("{name}\n{line}\nlast"),
                format!("{name}\n    {line}\nlast"),
            ] {
                assert_eq!(in_text(&text), text);
                assert_eq!(in_value(&text), text);
            }
        }
    }
}

#[test]
fn a_value_on_the_next_line_is_redacted() {
    let secret = format!("hunter2{}", "zz9Qx");
    for text in [
        format!("Password:\n{secret}\nlogged in"),
        format!("password:\n  {secret}\nnext: 1"),
        format!("password:\n  correct horse {secret}\nnext: 1"),
        format!("api_key:\n  {secret}\n"),
        format!("secret:\r\n  {secret}\r\n"),
        format!("passwords:\n- {secret}\n"),
        format!("token:\n{secret}\n"),
    ] {
        assert!(!in_text(&text).contains(&secret), "{text:?}");
        assert!(!in_value(&text).contains(&secret), "{text:?}");
    }
}

/// Colours may sit between a name, its separator, and its value. The stored
/// text keeps them.
#[test]
fn colour_codes_do_not_hide_a_secret() {
    let secret = format!("ttyval7f{}", "3Kq9Zx");
    let redacted = "[REDACTED:observed_text_secret]";
    for (text, expected) in [
        (
            format!("\u{1b}[33mpassword\u{1b}[39;49;00m = \"{secret}\""),
            format!("\u{1b}[33mpassword\u{1b}[39;49;00m = \"{redacted}\""),
        ),
        (
            format!(
                "\u{1b}[34;1m\"token\"\u{1b}[0m\u{1b}[39m:\u{1b}[0m \u{1b}[32m\"{secret}\"\u{1b}[0m,"
            ),
            format!(
                "\u{1b}[34;1m\"token\"\u{1b}[0m\u{1b}[39m:\u{1b}[0m \u{1b}[32m\"{redacted}\"\u{1b}[0m,"
            ),
        ),
        (
            format!("Authorization\u{1b}[0m: \u{1b}[36mToken {secret}\u{1b}[0m\nnext"),
            format!("Authorization\u{1b}[0m: \u{1b}[36m{redacted}\u{1b}[0m\nnext"),
        ),
        (
            format!(
                "pass\u{1b}[1mword\u{1b}[0m=\u{1b}[31m{}\u{1b}[1m{}\u{1b}[0m\nend",
                &secret[..5],
                &secret[5..]
            ),
            format!("pass\u{1b}[1mword\u{1b}[0m=\u{1b}[31m{redacted}\u{1b}[0m\nend"),
        ),
    ] {
        assert_eq!(in_text(&text), expected);
        assert_eq!(in_text(&expected), expected);
        assert_eq!(in_value(&expected), expected);
        let value = in_value(&text);
        assert!(
            !prog_core::strip_terminal_escapes(&value).contains(&secret),
            "{value:?}"
        );
    }
    // A link target is removed with its escape sequence, not displayed.
    let link = format!("\u{1b}]8;;https://x.example/?token={secret}\u{7}report\u{1b}]8;;\u{7}");
    assert!(!in_text(&link).contains(&secret));
    // Colours alone are not a reason to change anything.
    let plain = "\u{1b}[32mPASSED\u{1b}[0m test token::parse ... \u{1b}[1mok\u{1b}[0m";
    assert_eq!(in_text(plain), plain);
}

/// A capture that stopped inside a vendor token still holds most of it.
#[test]
fn a_vendor_token_cut_off_by_the_capture_limit_is_redacted() {
    let body = "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8";
    for prefix in [
        format!("gh{}_", "p"),
        format!("github_{}_", "pat"),
        format!("gl{}-", "pat"),
        format!("np{}_", "m"),
        format!("xo{}-", "xb"),
        format!("sk_{}_", "live"),
        format!("sk-{}-api03-", "ant"),
        format!("AI{}", "za"),
        format!("h{}_", "f"),
    ] {
        for kept in [8, 12, 20, 30] {
            let text = format!("pushing with {prefix}{}", &body[..kept]);
            assert!(!in_text(&text).contains(&body[..kept]), "{text}");
        }
    }
    for text in [
        "see hf_transformers",
        "npm_lifecycle_event",
        "npm_config",
        "sk-learn",
        "AIzawa",
    ] {
        assert_eq!(in_text(text), text);
    }
}

#[test]
fn a_key_stored_as_an_array_of_lines_is_redacted() {
    let begin = format!("-----BEGIN RSA {} KEY-----", "PRIVATE");
    let end = format!("-----END RSA {} KEY-----", "PRIVATE");
    let body = |n: usize| {
        format!(
            "{n:02}{}",
            "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8S9t0U1v2W3x4Y5z6A1b2C3d4"
        )
    };
    let policy = RedactionPolicy::default();
    for newline in ["", "\n"] {
        let mut lines = vec![
            json!(format!("before{newline}")),
            json!(format!("{begin}{newline}")),
        ];
        lines.extend((0..5).map(|n| json!(format!("{}{newline}", body(n)))));
        lines.push(json!(format!("{end}{newline}")));
        lines.push(json!(format!("after{newline}")));
        let count = lines.len();
        let (value, paths) = policy.apply_persistence(&json!({"pem": lines}));
        let text = value.to_string();
        for n in 0..5 {
            assert!(!text.contains(&body(n)[..12]), "{text}");
        }
        let items = value["pem"].as_array().unwrap();
        assert_eq!(items.len(), count);
        assert_eq!(items[0], json!(format!("before{newline}")));
        assert_eq!(items[count - 1], json!(format!("after{newline}")));
        assert_eq!(paths.len(), 7, "{paths:?}");
        assert_eq!(
            policy.apply_persistence(&value),
            (value.clone(), Vec::new())
        );
    }
    let inside = json!([format!("before\n{begin}\n{}\n{end}\nafter", body(0)), "x"]);
    let (value, _) = policy.apply_persistence(&inside);
    assert_eq!(value[0], "before\n[REDACTED:value_secret]\nafter");
    let plain: Value = json!([begin, "is the first line of a key file"]);
    assert_eq!(policy.apply_persistence(&plain).0, plain);
}
