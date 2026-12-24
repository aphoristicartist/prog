//! Regression coverage for the persistence-redaction security boundary
//! (INVARIANTS.md I2). The default policy must catch the common compound,
//! hyphenated, and mixed-case spellings of secret field names — not only the
//! literal underscore forms — and `is_sensitive_name` must do the same for
//! argv/flag tokens.

use prog_core::{
    RawPayload, RedactionConfig, RedactionPolicy, is_sensitive_name, redact_sensitive_text,
};
use proptest::prelude::*;
use serde_json::json;

#[test]
fn compound_secret_field_names_are_redacted_before_persistence() {
    let payload = json!({
        "access_token": "eyJ_ACCESS",
        "refresh_token": "rt_REFRESH",
        "client_secret": "cs_CLIENT",
        "x_api_key": "sk_API",
        "deep": {"authorization_code": "ac_AUTH"},
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);

    let serialized = serde_json::to_string(&redacted).unwrap();
    for secret in ["eyJ_ACCESS", "rt_REFRESH", "cs_CLIENT", "sk_API", "ac_AUTH"] {
        assert!(
            !serialized.contains(secret),
            "secret {secret:?} survived persistence redaction"
        );
    }
    // Each compound name is caught by a default keyword via substring matching.
    assert_eq!(paths.len(), 5);
    assert!(paths.contains(&"/access_token".to_string()));
    assert!(paths.contains(&"/refresh_token".to_string()));
    assert!(paths.contains(&"/client_secret".to_string()));
    assert!(paths.contains(&"/x_api_key".to_string()));
    assert!(paths.contains(&"/deep/authorization_code".to_string()));
}

#[test]
fn hyphenated_and_mixed_case_secret_fields_are_redacted() {
    let payload = json!({
        "api-key": "k1",
        "Api-Key": "k2",
        "API_KEY": "k3",
        "X-API-KEY": "k4"
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    let serialized = serde_json::to_string(&redacted).unwrap();
    for secret in ["k1", "k2", "k3", "k4"] {
        assert!(!serialized.contains(secret));
    }
    assert_eq!(paths.len(), 4);
}

#[test]
fn benign_field_names_are_not_redacted() {
    let payload = json!({
        "account_id": "a",
        "user_email": "u@example.com",
        "item_count": 3,
        "title": "t"
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    assert!(paths.is_empty(), "no field should be redacted: {paths:?}");
    assert_eq!(redacted["account_id"], json!("a"));
    assert_eq!(redacted["user_email"], json!("u@example.com"));
    assert_eq!(redacted["item_count"], json!(3));
}

#[test]
fn is_sensitive_name_catches_compound_and_cased_flag_tokens() {
    for sensitive in [
        "access_token",
        "access-token",
        "ACCESS-TOKEN",
        "refreshToken",
        "passwd",
        "--passwd",
        "x-api-key",
        "X-Api-Key",
        "clientSecret",
        "api_key",
        "apiKey",
        "Authorization",
    ] {
        assert!(
            is_sensitive_name(sensitive),
            "{sensitive:?} should be recognized as sensitive"
        );
    }
    for benign in ["account_id", "user_email", "item_count", "title", "id"] {
        assert!(
            !is_sensitive_name(benign),
            "{benign:?} should NOT be recognized as sensitive"
        );
    }
}

#[test]
fn with_extra_persistence_names_redacts_declared_only_names() {
    // "service_key" contains no default keyword, so the default policy leaves
    // it intact — this is the exact gap that leaked declared-sensitive values
    // to disk from adapter provenance.args.
    let payload = json!({"service_key": "SK-LIVE-1234"});
    let (default_redacted, default_paths) = RedactionPolicy::default().apply_persistence(&payload);
    assert!(default_paths.is_empty());
    assert_eq!(default_redacted["service_key"], json!("SK-LIVE-1234"));

    let extra = vec!["service_key".to_string()];
    let (redacted, paths) =
        RedactionPolicy::with_extra_persistence_names(&extra).apply_persistence(&payload);
    assert_eq!(paths, vec!["/service_key".to_string()]);
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("SK-LIVE-1234"));
    assert!(serialized.contains("[REDACTED:declared_sensitive]"));
}

#[test]
fn allowlist_protects_benign_token_session_fields() {
    // These previously matched a default keyword by substring and were wrongly
    // wiped; the built-in allowlist now exempts them.
    let payload = json!({
        "max_tokens": 1024,
        "total_tokens": 4096,
        "token_count": 12,
        "session_timeout": 30,
        "cookie_consent": true,
        "secretary": "alex",
        "secretary_email": "alex@example.com"
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    assert!(paths.is_empty(), "no field should be redacted: {paths:?}");
    assert_eq!(redacted["max_tokens"], json!(1024));
    assert_eq!(redacted["session_timeout"], json!(30));
    assert_eq!(redacted["secretary_email"], json!("alex@example.com"));
}

#[test]
fn bare_tokens_field_is_redacted() {
    // A field literally named "tokens" commonly carries credentials, so it is
    // NOT on the allowlist (only the compound metric forms are) and must be
    // redacted under the default policy.
    let payload = json!({"tokens": "sk-live-1234567890"});
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    assert_eq!(paths, vec!["/tokens".to_string()]);
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("sk-live-1234567890"));
}

#[test]
fn default_keywords_include_access_signing_pwd() {
    let payload = json!({
        "access_key": "AKIAIOSF",
        "signing_key": "sk-sign",
        "pwd": "hunter2",
        "aws_access_key": "AKIA2"
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    let serialized = serde_json::to_string(&redacted).unwrap();
    for secret in ["AKIAIOSF", "sk-sign", "hunter2", "AKIA2"] {
        assert!(!serialized.contains(secret), "{secret} leaked");
    }
    assert_eq!(paths.len(), 4);
}

#[test]
fn camel_case_secrets_redacted_benign_camelcase_allowlisted() {
    let payload = json!({
        "refreshToken": "rt",
        "clientSecret": "cs",
        "accessToken": "at",
        "apiKey": "ak",
        "maxTokens": 2048,
        "totalTokens": 8192,
        "tokenCount": 5,
        "sessionTimeout": 60,
        "secretaryEmail": "s@example.com"
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    let serialized = serde_json::to_string(&redacted).unwrap();
    for secret in ["rt", "cs", "at", "ak"] {
        assert!(
            !serialized.contains(secret),
            "camelCase secret {secret} leaked"
        );
    }
    assert_eq!(redacted["maxTokens"], json!(2048));
    assert_eq!(redacted["sessionTimeout"], json!(60));
    assert_eq!(redacted["secretaryEmail"], json!("s@example.com"));
    assert_eq!(paths.len(), 4);
}

#[test]
fn is_sensitive_name_reflects_keywords_and_allowlist() {
    for sensitive in [
        "access_key",
        "signing_key",
        "pwd",
        "auth_token",
        "access-key",
        "--access-key",
    ] {
        assert!(
            is_sensitive_name(sensitive),
            "{sensitive:?} should be sensitive"
        );
    }
    for benign in [
        "max_tokens",
        "session_timeout",
        "secretary",
        "token_count",
        "author_name",
    ] {
        assert!(
            !is_sensitive_name(benign),
            "{benign:?} should NOT be sensitive"
        );
    }
}

#[test]
fn sensitive_text_values_are_redacted_across_common_formats() {
    let text =
        "Authorization: Bearer SECRET123\ntoken=abc api-key: def\ncookie: sid=ghi\nprivate_key=pem";
    let (redacted, count) = redact_sensitive_text(text);

    for secret in ["Bearer SECRET123", "abc", "def", "sid=ghi", "pem"] {
        assert!(!redacted.contains(secret), "{secret} leaked in {redacted}");
    }
    assert_eq!(count, 5);
    assert!(redacted.contains("Authorization: [REDACTED:observed_text_secret]"));
    assert!(redacted.contains("token=[REDACTED:observed_text_secret]"));
    assert!(redacted.contains("api-key: [REDACTED:observed_text_secret]"));
}

#[test]
fn sensitive_words_in_ordinary_prose_are_not_redacted() {
    let text = "Evidence navigation: add session trail for observations and conclusions";
    let (redacted, count) = redact_sensitive_text(text);

    assert_eq!(redacted, text);
    assert_eq!(count, 0);
}

#[test]
fn whitespace_separated_sensitive_cli_flags_are_redacted() {
    let text = "tool --token secret-value-123 --mode read";
    let (redacted, count) = redact_sensitive_text(text);

    assert_eq!(count, 1);
    assert!(!redacted.contains("secret-value-123"));
    assert!(redacted.contains("--token [REDACTED:observed_text_secret]"));
}

#[test]
fn from_config_replaces_keywords_when_set() {
    let config = RedactionConfig {
        keywords: Some(vec!["sig".to_string()]),
        ..RedactionConfig::default()
    };
    let policy = RedactionPolicy::from_config(&config);
    let (redacted, paths) = policy.apply_persistence(&json!({
        "access_token": "should-survive",
        "mysig": "should-redact"
    }));
    assert_eq!(redacted["access_token"], json!("should-survive"));
    assert_eq!(paths, vec!["/mysig".to_string()]);
}

#[test]
fn from_config_extra_keywords_and_allowlist_compose() {
    let config = RedactionConfig {
        extra_keywords: vec!["service_key".to_string()],
        allowlist: vec!["access_token".to_string()],
        ..RedactionConfig::default()
    };
    let policy = RedactionPolicy::from_config(&config);
    let (redacted, paths) = policy.apply_persistence(&json!({
        "access_token": "survives",
        "client_secret": "redacted",
        "service_key": "sk"
    }));
    assert_eq!(redacted["access_token"], json!("survives"));
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("redacted"));
    assert!(!serialized.contains("\"sk\""));
    assert_eq!(paths.len(), 2);
}

#[test]
fn redaction_config_round_trips() {
    let config = RedactionConfig {
        extra_keywords: vec!["service_key".to_string()],
        allowlist: vec!["max_tokens".to_string()],
        keywords: Some(vec!["token".to_string()]),
        scan_values: true,
        redact_low_confidence_values: false,
        extra: serde_json::Map::new(),
    };
    let json_str = serde_json::to_string(&config).unwrap();
    let back: RedactionConfig = serde_json::from_str(&json_str).unwrap();
    assert_eq!(config, back);
    // The current empty configuration resolves to the documented defaults.
    let empty: RedactionConfig = serde_json::from_str("{}").unwrap();
    assert!(empty.extra_keywords.is_empty());
    assert!(empty.allowlist.is_empty());
    assert!(empty.keywords.is_none());
}

#[test]
fn default_policy_has_no_compatibility_version() {
    let default = RedactionPolicy::default();
    let configured = RedactionPolicy::from_config(&RedactionConfig::default());
    assert_eq!(default.rules, configured.rules);
    assert_eq!(default.allowlist, configured.allowlist);
}

#[test]
fn value_embedded_bearer_token_is_redacted_under_benign_key() {
    let payload = json!({
        "command": "curl -H 'Authorization: Bearer dGhpcyBpcyBhIHZlcnkgbG9uZyB0b2tlbg' https://svc"
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("dGhpcyBpcyBhIHZlcnkgbG9uZyB0b2tlbg"));
    assert_eq!(paths, vec!["/command".to_string()]);
}

#[test]
fn value_embedded_pem_block_is_redacted() {
    let payload = json!({
        "config": "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAZ9vXYb...long...\n-----END RSA PRIVATE KEY-----"
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("MIIEpAIBAAKCAQEAZ9vXYb"));
    assert_eq!(paths, vec!["/config".to_string()]);
}

#[test]
fn value_embedded_jwt_is_redacted() {
    let jwt =
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    let payload = json!({"metadata": format!("token={jwt}")});
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("SflKxwRJSMeKKF2QT4fwpMeJf36POk6y"));
    assert_eq!(paths, vec!["/metadata".to_string()]);
}

#[test]
fn value_embedded_sensitive_url_param_is_redacted() {
    let payload = json!({
        "url": "https://api.example.com/data?api_key=sk-live-1234567890&state=open"
    });
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("sk-live-1234567890"));
    assert_eq!(paths, vec!["/url".to_string()]);
}

#[test]
fn benign_long_strings_are_not_redacted_by_value_scan() {
    let payload = json!({
        "description": "The bearer of this certificate is authorized to access the system.",
        "logline": "2026-07-06T12:00:00Z INFO request completed in 42ms",
        "paragraph": "This sentence has no secrets despite being reasonably long and wordy."
    });
    let (_redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    assert!(paths.is_empty(), "no value should be redacted: {paths:?}");
}

#[test]
fn bearer_followed_by_a_path_is_not_false_flagged() {
    // A filesystem path after "bearer" must not be treated as a bearer token:
    // the token class excludes path separators. The value is preserved.
    let payload = json!({"command": "bearer /usr/local/bin/verylongtoolname here"});
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
    assert!(
        paths.is_empty(),
        "a bearer-prefixed path must not be redacted: {paths:?}"
    );
    assert_eq!(
        redacted["command"],
        json!("bearer /usr/local/bin/verylongtoolname here")
    );
}

#[test]
fn value_scan_can_be_disabled_via_config() {
    let config = RedactionConfig {
        scan_values: false,
        ..RedactionConfig::default()
    };
    let policy = RedactionPolicy::from_config(&config);
    let payload = json!({
        "url": "https://x.example.com/data?api_key=sk-live-1234567890"
    });
    let (redacted, paths) = policy.apply_persistence(&payload);
    assert!(paths.is_empty());
    assert_eq!(
        redacted["url"],
        json!("https://x.example.com/data?api_key=sk-live-1234567890")
    );
}

// --- #73: value-pattern redaction (secrets embedded in string values) -----

#[test]
fn value_embedded_sensitive_name_value_pair_equals_is_redacted() {
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&json!({
        "config": "accessToken=topsecretvalue1234"
    }));
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("topsecretvalue1234"));
    assert_eq!(
        redacted["config"],
        json!("accessToken=[REDACTED:value_secret]")
    );
    assert_eq!(paths, vec!["/config".to_string()]);
}

#[test]
fn value_embedded_sensitive_name_value_pair_colon_is_redacted() {
    let (redacted, paths) = RedactionPolicy::default().apply_persistence(&json!({
        "log": "password: hunter2xxxxxxx"
    }));
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("hunter2xxxxxxx"));
    assert_eq!(redacted["log"], json!("password: [REDACTED:value_secret]"));
    assert_eq!(paths, vec!["/log".to_string()]);
}

#[test]
fn quoted_sensitive_values_are_redacted_without_changing_benign_json() {
    for text in [
        r#"{"password":"SYNTHETIC secret with spaces","message":"keep me"}"#,
        r#"{"password" : "SYNTHETIC\"escaped\\tail", "message":"keep me"}"#,
        r#"{"pass\u0077ord":"SYNTHETIC\nline\t雪","message":"keep me"}"#,
        r#"{"password":"short","api_key":"second","message":"keep me"}"#,
        r#"{"password":{"nested":["SYNTHETIC",2]},"message":"keep me"}"#,
        r#"{"password":12345678,"message":"keep me"}"#,
        "{\"password\"\n:\t\"SYNTHETIC\",\"message\":\"keep me\"}",
    ] {
        let (redacted, count) = redact_sensitive_text(text);
        assert!(count > 0, "{text}");
        let parsed: serde_json::Value = serde_json::from_str(&redacted).unwrap();
        assert_eq!(parsed["password"], "[REDACTED:observed_text_secret]");
        assert_eq!(parsed["message"], "keep me");
        if parsed.get("api_key").is_some() {
            assert_eq!(count, 2);
            assert_eq!(parsed["api_key"], "[REDACTED:observed_text_secret]");
        }
        assert_eq!(redact_sensitive_text(&redacted).0, redacted);
        assert_eq!(
            RedactionPolicy::default()
                .apply_persistence(&json!({"log": redacted}))
                .0,
            json!({"log": redacted})
        );
    }
    let benign = r#"{"message":"keep me","max_tokens":100,"secretary":"Alex"}"#;
    assert_eq!(redact_sensitive_text(benign), (benign.to_string(), 0));
    let single = "'password': 'SYNTHETIC with spaces', 'message': 'keep me'";
    assert_eq!(
        redact_sensitive_text(single).0,
        "'password': '[REDACTED:observed_text_secret]', 'message': 'keep me'"
    );
    let truncated = r#"{"password":"SYNTHETIC\"unterminated"#;
    assert!(!redact_sensitive_text(truncated).0.contains("SYNTHETIC"));
}

#[test]
fn value_embedded_quoted_json_secret_is_redacted() {
    for log in [
        r#"{"password":"SYNTHETIC_JSON_12345"}"#,
        r#"INFO {"pass\u0077ord" : "SYNTHETIC\" secret\\tail","message":"ok"}"#,
        r#"{"password":"tiny"}"#,
        r#"INFO don't print {"password":"SYNTHETIC_JSON_12345"}"#,
        r#"INFO 'json: {"password":"SYNTHETIC_JSON_12345"}'"#,
        r#"INFO "unfinished {"password":"SYNTHETIC_JSON_12345"}"#,
    ] {
        let payload = json!({"log": log});
        let (redacted, paths) = RedactionPolicy::default().apply_persistence(&payload);
        assert_eq!(paths, ["/log"]);
        let text = redacted["log"].as_str().unwrap();
        assert!(text.contains("[REDACTED:value_secret]"), "{text}");
        for secret in ["SYNTHETIC", "tail", "tiny"] {
            assert!(!text.contains(secret), "{text}");
        }
        assert_eq!(
            RedactionPolicy::default().apply_persistence(&redacted).0,
            redacted
        );
    }
}

#[test]
fn quoted_secret_split_at_any_fragment_boundary_is_redacted() {
    let text = r#"{"password":"SYNTHETIC\" with spaces\\tail","message":"benign"}"#;
    for boundary in 0..=text.len() {
        let fragments = [&text[..boundary], &text[boundary..]];
        let (redacted, count) = prog_core::redact_sensitive_text_fragments(&fragments);
        assert_eq!(count, 1, "boundary {boundary}");
        let joined = redacted.concat();
        let parsed: serde_json::Value = serde_json::from_str(&joined).unwrap();
        let value = parsed["password"].as_str().unwrap();
        assert_eq!(value.replace("[REDACTED:observed_text_secret]", ""), "");
        assert_eq!(parsed["message"], "benign");
    }
}

#[test]
fn existing_sensitive_markers_remain_redaction_evidence() {
    for text in [
        "password=[REDACTED:observed_text_secret]",
        r#"{"password":"[REDACTED:observed_text_secret]"}"#,
    ] {
        assert_eq!(redact_sensitive_text(text), (text.to_string(), 1));
        let value = json!({"log": text});
        // Persistence value scanning must still leave explicit markers alone.
        assert_eq!(
            RedactionPolicy::default().apply_persistence(&value).0,
            value
        );
    }
}

#[test]
fn name_value_pair_with_benign_name_is_preserved() {
    let (redacted, paths) =
        RedactionPolicy::default().apply_persistence(&json!({ "note": "username=johndoe12345" }));
    assert!(paths.is_empty());
    assert_eq!(redacted["note"], json!("username=johndoe12345"));
}

#[test]
fn low_confidence_blob_preserved_by_default_but_flagged_in_report() {
    let blob = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"; // 46 chars
    let detail = RedactionPolicy::default().apply_persistence_detailed(&json!({ "blob": blob }));
    assert_eq!(detail.value_scan.high_confidence_redactions, 0);
    assert_eq!(detail.value_scan.low_confidence_observations, 1);
    assert!(detail.value_scan.lossy());
    // Preserved verbatim by default (never silently mutated without the flag).
    assert_eq!(detail.value["blob"], json!(blob));
    assert!(detail.redacted_paths.is_empty());
    assert_eq!(detail.low_confidence_paths, vec!["/blob".to_string()]);
}

#[test]
fn low_confidence_blob_redacted_when_flag_set() {
    let config = RedactionConfig {
        redact_low_confidence_values: true,
        ..RedactionConfig::default()
    };
    let policy = RedactionPolicy::from_config(&config);
    let blob = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let (redacted, paths) = policy.apply_persistence(&json!({ "blob": blob }));
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains(blob));
    assert_eq!(
        redacted["blob"],
        json!("[REDACTED:value_secret_low_confidence]")
    );
    assert_eq!(paths, vec!["/blob".to_string()]);
}

#[test]
fn value_scan_lossy_signal_reaches_redaction_outcome() {
    let outcome = RawPayload::new(json!({
        "blob": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
    }))
    .redact(&RedactionPolicy::default());
    assert!(outcome.value_scan.lossy());
    assert_eq!(outcome.value_scan.low_confidence_observations, 1);
    assert!(outcome.redacted_paths.is_empty());
    // The low-confidence blob survives the Raw -> Redacted typestate boundary
    // verbatim (it is only flagged, not mutated, under the default policy).
    assert_eq!(
        outcome.payload.as_value()["blob"],
        json!("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn quoted_json_redaction_preserves_structure_and_is_idempotent(secret in ".{1,120}") {
        let input = json!({"password": secret, "message": "benign"}).to_string();
        let (first, _) = redact_sensitive_text(&input);
        let parsed: serde_json::Value = serde_json::from_str(&first).unwrap();
        prop_assert_eq!(&parsed["password"], &json!("[REDACTED:observed_text_secret]"));
        prop_assert_eq!(&parsed["message"], &json!("benign"));
        prop_assert_eq!(redact_sensitive_text(&first).0, first);
    }

    #[test]
    fn value_scan_never_persists_embedded_high_confidence_secret(
        secret in "[a-zA-Z0-9_-]{16,40}"
    ) {
        // A high-confidence `sensitive_name=value` pair embedded in a value
        // under a benign key must never reach the serialized redacted output.
        let value = json!({ "note": format!("accessToken={secret}") });
        let (redacted, paths) = RedactionPolicy::default().apply_persistence(&value);
        let serialized = serde_json::to_string(&redacted).unwrap();
        prop_assert!(!serialized.contains(&secret));
        prop_assert!(paths.contains(&"/note".to_string()));
    }

    #[test]
    fn value_scan_does_not_corrupt_benign_long_strings(text in "[a-zA-Z0-9]{8,60}") {
        // Pure alphanumeric so NO high-confidence secret shape can form (Bearer
        // needs a space, JWT needs dots, PEM needs dashes, URL params need ?/&,
        // name=secret needs =/:) — making the "no corruption" assertion provably
        // sound. A 40+ alphanumeric run, if it forms, is a low-confidence
        // ambiguous blob that is preserved-and-flagged (never mutated) by default.
        let value = json!({ "note": text });
        let (redacted, paths) = RedactionPolicy::default().apply_persistence(&value);
        prop_assert_eq!(&redacted["note"], &json!(text));
        prop_assert!(paths.is_empty());
    }

    #[test]
    fn value_scan_is_idempotent(
        name in prop::sample::select(vec!["token", "secret", "password", "apikey"]),
        tail in "[a-zA-Z0-9_-]{8,40}"
    ) {
        // Always embed a sensitive name=value so redaction fires on the first
        // pass; the second pass must then be a no-op (the redaction marker is
        // never reclassified as a secret — the meaningful idempotency check).
        let payload = format!("{name}={tail}");
        let policy = RedactionPolicy::default();
        let value = json!({ "k": payload });
        let (first, first_paths) = policy.apply_persistence(&value);
        prop_assert!(!first_paths.is_empty(), "redaction should fire for {payload}");
        let (second, second_paths) = policy.apply_persistence(&first);
        prop_assert!(second_paths.is_empty(), "second pass redacted again: {second:?}");
        prop_assert_eq!(first, second);
    }
}

/// Fake credentials in vendor formats, assembled at runtime so this source
/// file never contains a literal token (keeps secret scanners and the clean
/// corpus check meaningful). Each entry is `(rule, token)`.
fn fake_vendor_tokens() -> Vec<(&'static str, String)> {
    let alnum = |len: usize| -> String {
        "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8S9t0U1v2W3x4Y5z6"
            .chars()
            .cycle()
            .take(len)
            .collect()
    };
    vec![
        ("github classic", format!("gh{}_{}", "p", alnum(36))),
        (
            "github fine-grained",
            format!("github_{}_{}", "pat", alnum(40)),
        ),
        ("aws key id", format!("AK{}{}", "IA", "IOSFODNN7EXAMPLE")),
        ("anthropic", format!("sk-{}-api03-{}", "ant", alnum(60))),
        ("openai project", format!("sk-{}-{}", "proj", alnum(48))),
        ("slack", format!("xo{}-123456789012-{}", "xb", alnum(24))),
        ("stripe", format!("sk_{}_{}", "live", alnum(24))),
        ("gitlab", format!("gl{}-{}", "pat", alnum(20))),
        ("npm", format!("np{}_{}", "m", alnum(36))),
        ("google", format!("AI{}{}", "za", alnum(35))),
        ("huggingface", format!("h{}_{}", "f", alnum(34))),
    ]
}

#[test]
fn vendor_tokens_in_free_text_are_redacted_and_context_is_kept() {
    for (rule, token) in fake_vendor_tokens() {
        let line = format!("INFO pushing with {token} to origin");
        let (redacted, count) = redact_sensitive_text(&line);
        assert!(!redacted.contains(&token), "{rule}: {redacted}");
        assert!(count >= 1, "{rule}: {redacted}");
        assert_eq!(
            redacted, "INFO pushing with [REDACTED:observed_text_secret] to origin",
            "{rule}"
        );
        // Idempotent (I4).
        assert_eq!(redact_sensitive_text(&redacted).0, redacted, "{rule}");
    }
    // `key` is not a sensitive name, but the Stripe value format is.
    let stripe = format!(
        "ERROR charge failed key=sk_{}_{}",
        "live", "51Habcdefghijklmnopqrstuv"
    );
    assert!(!redact_sensitive_text(&stripe).0.contains("sk_live_"));
}

#[test]
fn aws_secret_key_needs_aws_context_and_mixed_case() {
    let secret = format!("wJalrXUtnFEMI/K7MDENG/{}", "bPxRfiCYEXAMPLEKEY");
    let key_id = format!("AK{}{}", "IA", "IOSFODNN7EXAMPLE");
    let line = format!("INFO aws configured with {key_id} and {secret}");
    let (redacted, _) = redact_sensitive_text(&line);
    assert!(!redacted.contains(&secret), "{redacted}");
    assert!(!redacted.contains(&key_id), "{redacted}");
    // A lowercase Git object id next to AWS context is not a secret.
    let commit = "3f2a9c1e5b7d4a6f8e0c2b4d6f8a0c2e4b6d8f0a";
    let (kept, count) = redact_sensitive_text(&format!("aws-sdk pinned at commit {commit}"));
    assert!(kept.contains(commit), "{kept}");
    assert_eq!(count, 0);
}

/// A folder named after AWS made a build path of just the right length a key.
#[test]
fn a_build_path_is_not_an_aws_secret_key() {
    for folder in ["tmpXawsYZ", "tmpaWs3RG", "tmpAsia42"] {
        let built = format!("{folder}/target/debug/deps/libinstalled");
        assert_eq!(built.len(), 40);
        let line = format!(
            r#""filenames":["/tmp/.{built}_fixture-1f.rlib","/tmp/.{built}_fixture-1f.rmeta"]"#
        );
        assert_eq!(redact_sensitive_text(&line), (line.clone(), 0));
    }
    // One or two words between slashes can occur in a random key.
    for secret in [
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        "wJalrXUtnFE/deps/K7MDENG/bPxRfiCYEXAMPLE",
        "wJalrXUtn/debug/deps/K7MDENGbPxRfiCYEXAM",
    ] {
        assert_eq!(secret.len(), 40);
        let (redacted, count) = redact_sensitive_text(&format!("aws configured with {secret}"));
        assert!(!redacted.contains(secret), "{redacted}");
        assert_eq!(count, 1);
    }
}

#[test]
fn vendor_tokens_in_json_values_never_reach_the_store() {
    for (rule, token) in fake_vendor_tokens() {
        let payload = json!({"log": [format!("using {token}")], "note": "benign"});
        let redacted = RawPayload::new(payload).redact(&RedactionPolicy::default());
        let serialized = serde_json::to_string(redacted.payload.as_value()).unwrap();
        assert!(!serialized.contains(&token), "{rule}: {serialized}");
        assert!(serialized.contains("benign"), "{rule}");
    }
}
