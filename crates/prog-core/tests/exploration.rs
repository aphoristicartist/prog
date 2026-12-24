//! The exploration engine reports every failure it can see and says what it
//! could not see. Healthy text, metrics, and passing reports stay clean.

use prog_core::{
    FindingOptions, LensManifest, PreviewPolicy, RawPayload, RedactionPolicy, SearchOptions,
    SliceRequest, finding_derivation_is_complete, project_with_lens, ranked_findings,
    scan_findings, scan_findings_with_lens, search_payload,
};
use serde_json::{Value, json};

fn options(kind: Option<&str>, limit: usize) -> FindingOptions {
    FindingOptions {
        kind: kind.map(str::to_string),
        limit,
        ..FindingOptions::default()
    }
}

fn kinds(payload: &Value) -> Vec<String> {
    ranked_findings(payload, &options(None, 100))
        .unwrap()
        .into_iter()
        .map(|finding| finding.kind)
        .collect()
}

fn lens(value: Value) -> LensManifest {
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_late_fatal_line_is_found_in_one_text_and_in_a_line_array() {
    let mut lines = (1..=12_000)
        .map(|line| format!("line {line} ok"))
        .collect::<Vec<_>>();
    lines.push("FATAL database unreachable".to_string());
    let text = json!({"format": "run", "stdout": {"format": "text", "text": lines.join("\n")}});
    let scan = scan_findings(&text, &FindingOptions::default()).unwrap();
    assert_eq!(scan.findings[0].kind, "log_fatal");
    assert_eq!(scan.findings[0].path, "/stdout/text");
    assert_eq!(scan.findings[0].line_range.as_ref().unwrap().start, 12_001);
    assert!(scan.gaps.is_empty(), "{:?}", scan.gaps);

    let array =
        json!({"lines": lines.iter().map(|line| json!({"text": line})).collect::<Vec<_>>()});
    let scan = scan_findings(&array, &FindingOptions::default()).unwrap();
    assert_eq!(scan.findings[0].path, "/lines/12000/text");
}

#[test]
fn a_scan_that_stops_early_names_what_it_did_not_check() {
    let mut items = vec![json!(0); 1_000_001];
    items.push(json!("FATAL never reached"));
    let scan = scan_findings(&Value::Array(items), &FindingOptions::default()).unwrap();
    assert!(scan.findings.is_empty());
    assert_eq!(scan.gaps.len(), 1, "{:?}", scan.gaps);
    assert!(scan.gaps[0].contains("1000000"), "{:?}", scan.gaps);
    assert!(scan.gaps[0].contains("--path"), "{:?}", scan.gaps);

    let mut deep = json!("FATAL too deep");
    for _ in 0..80 {
        deep = json!({"child": deep});
    }
    let scan = scan_findings(&deep, &FindingOptions::default()).unwrap();
    assert!(scan.findings.is_empty());
    assert!(scan.gaps[0].contains("nested"), "{:?}", scan.gaps);

    let window = json!({"format": "text", "line_count": 500, "head": ["a"], "tail": ["b"]});
    let scan = scan_findings(&window, &FindingOptions::default()).unwrap();
    assert!(scan.gaps[0].contains("498"), "{:?}", scan.gaps);
}

#[test]
fn totals_and_kind_filters_are_applied_before_the_limit() {
    let mut lines = (0..2_000)
        .map(|index| format!("ERROR request {index} broke"))
        .collect::<Vec<_>>();
    lines.push("warning: disk is slow".to_string());
    lines.push("FATAL gone".to_string());
    let payload = json!({"text": lines.join("\n")});

    let scan = scan_findings(&payload, &options(None, 3)).unwrap();
    assert_eq!((scan.findings.len(), scan.total), (3, 2_002));

    let warnings = scan_findings(&payload, &options(Some("warning"), 3)).unwrap();
    assert_eq!((warnings.findings.len(), warnings.total), (1, 1));

    let errors = scan_findings(&payload, &options(Some("error"), 5_000)).unwrap();
    assert_eq!(errors.total, 2_001);
    assert!(
        errors
            .findings
            .iter()
            .any(|finding| finding.kind == "log_fatal")
    );
}

#[test]
fn statements_of_absence_are_not_failures() {
    for healthy in [
        "retry succeeded, no exception raised",
        "finished without any unhandled exceptions",
        "0 exceptions",
        "exceptions: 0",
        "last error: none",
        "error: null, code: 200",
        "level=info err_error=none exception=none thread=4",
        "5 passed; 0 failed",
        "Tests: 0 failed, 5 passed",
        "ok=5 changed=0 unreachable=0 failed=0 skipped=0",
        "Failed: 0, Passed: 12",
        "no tests failed",
        "found 0 warnings",
        "no warnings",
        "INFO summary: 0 ERROR, 0 FATAL",
        "test parser::rejects_exception_syntax ... ok",
        "test handles_failed_login ... ok",
        "--- PASS: TestFailedLogin (0.00s)",
    ] {
        let found = kinds(&json!({ "text": healthy }));
        assert!(
            found.iter().all(|kind| kind == "test_reference"),
            "{healthy:?}: {found:?}"
        );
    }
}

#[test]
fn real_failures_next_to_negations_are_still_reported() {
    for failing in [
        "attempt 0 failed",
        "worker 0 failed to start",
        "no exception handler for NullPointerException",
        "no config found; build failed",
        "NullPointerException at Main.java:3",
        "unhandled exception",
        "1 failed, 0 passed",
        "failed: 0x80070005",
        "error: none of the files matched",
        "last error: connection reset",
        "0 failed; 1 exception raised",
        "no exception raised in A; exception raised in B",
        "exit code 0; tests failed",
        "test parser::works ... FAILED",
        "ERROR 0 replicas available",
        "returned 0 ERROR lines were lost",
    ] {
        let findings =
            ranked_findings(&json!({ "text": failing }), &options(Some("error"), 10)).unwrap();
        assert!(!findings.is_empty(), "{failing:?} was not reported");
    }
}

#[test]
fn healthy_fields_and_metrics_are_not_errors() {
    let healthy = json!({
        "error_rate": 0.02, "errorRatio": 0.5, "max_failure_percent": 5,
        "last_error": "none", "error": "N/A", "exception": "null", "failed": "0",
        "errors": 0, "failure_reason": "", "warning": "no warnings", "failed_tests": []
    });
    let findings = ranked_findings(&healthy, &options(None, 100)).unwrap();
    for finding in &findings {
        assert_eq!(
            (finding.kind.as_str(), finding.severity.as_deref()),
            ("error_metric", Some("info")),
            "{finding:?}"
        );
    }
    assert_eq!(findings.len(), 3, "metrics stay visible");

    for failing in [
        json!({"error_count": 5}),
        json!({"last_error": "connection reset"}),
        json!({"generate_errors": 2}),
        json!({"error_rate": "check failed"}),
        json!({"error": "unknown"}),
        json!({"errors": [{"message": "none"}]}),
    ] {
        assert!(
            !ranked_findings(&failing, &options(Some("error"), 10))
                .unwrap()
                .is_empty(),
            "{failing}"
        );
    }
}

fn sarif(results: Value, rules: Value) -> Value {
    json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [
            {"tool": {"driver": {"name": "first", "rules": [
                {"id": "E", "fullDescription": {"text": "an exception was raised and the build failed"}}
            ]}}, "results": []},
            {"tool": {"driver": {"name": "second", "rules": rules}}, "results": results}
        ]
    })
}

#[test]
fn sarif_severity_comes_from_the_level_in_every_run() {
    let payload = sarif(
        json!([
            {"ruleId": "W", "level": "warning", "message": {"text": "error: this exception failed"}},
            {"ruleId": "E1", "level": "error", "message": {"text": "unused import"}},
            {"ruleId": "D", "message": {"text": "tainted"}},
            {"ruleId": "N", "level": "note", "message": {"text": "error-prone"}},
            {"ruleId": "P", "kind": "pass", "message": {"text": "checked"}},
            {"ruleId": "S", "level": "error", "message": {"text": "x"}, "suppressions": [{"kind": "inSource"}]},
            {"ruleId": "U", "message": {"text": "no level anywhere"}}
        ]),
        json!([{"id": "D", "defaultConfiguration": {"level": "error"}}]),
    );
    let found = ranked_findings(&payload, &options(None, 100))
        .unwrap()
        .into_iter()
        .filter(|finding| finding.severity.as_deref() != Some("info"))
        .map(|finding| (finding.path, finding.severity.unwrap()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        found,
        [
            ("/runs/1/results/0", "warning"),
            ("/runs/1/results/1", "error"),
            ("/runs/1/results/2", "error"),
            ("/runs/1/results/6", "warning"),
        ]
        .map(|(path, severity)| (path.to_string(), severity.to_string()))
        .into()
    );

    let clean = sarif(json!([]), json!([]));
    assert_eq!(kinds(&clean), Vec::<String>::new());

    let mut crashed = sarif(json!([]), json!([]));
    crashed["runs"][1]["invocations"] = json!([{"executionSuccessful": false}]);
    let findings = ranked_findings(&crashed, &options(Some("error"), 10)).unwrap();
    assert_eq!(findings[0].path, "/runs/1/invocations/0");
}

#[test]
fn lens_terms_match_values_and_only_where_the_rule_points() {
    let rule = |extra: Value| {
        let mut rule = json!({
            "kind": "failed_case", "path": "/cases/*", "confidence": 0.9, "reason": "case failed",
            "severity": "error", "contains_any": ["failed"]
        });
        rule.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        lens(json!({"schema": "prog.lens_manifest", "id": "t", "findings": [rule]}))
    };
    let from_lens = |payload: &Value, lens: &LensManifest| {
        scan_findings_with_lens(payload, &options(None, 100), Some(lens))
            .unwrap()
            .findings
            .into_iter()
            .filter(|finding| finding.lens_id.is_some())
            .map(|finding| finding.path)
            .collect::<Vec<_>>()
    };
    let payload = json!({"cases": [
        {"failed_before": "no", "status": "passed", "title": "login"},
        {"status": "passed", "title": "handles failed login"},
        {"status": "failed", "title": "logout"}
    ]});
    assert_eq!(
        from_lens(&payload, &rule(json!({}))),
        ["/cases/1", "/cases/2"]
    );
    assert_eq!(
        from_lens(&payload, &rule(json!({"contains_in": ["/status"]}))),
        ["/cases/2"]
    );
    let wildcard = json!({"cases": [{"steps": [{"r": "ok"}, {"r": "failed"}], "note": "x"}]});
    assert_eq!(
        from_lens(&wildcard, &rule(json!({"contains_in": ["/steps/*/r"]}))),
        ["/cases/0"]
    );
    // A rule about a present field does not fire on a field that is empty.
    let present = lens(
        json!({"schema": "prog.lens_manifest", "id": "t", "findings": [
            {"kind": "rpc_error", "path": "/error", "confidence": 0.9, "reason": "rpc error"}
        ]}),
    );
    for empty in [json!(null), json!(""), json!([]), json!({})] {
        assert!(from_lens(&json!({"error": empty}), &present).is_empty());
    }
    let bad = rule(json!({"contains_in": ["status"]}));
    assert!(prog_core::validate_lens_manifest(&bad).is_err());
}

#[test]
fn lens_limits_are_reported_and_generic_findings_survive_the_merge() {
    let rule = lens(
        json!({"schema": "prog.lens_manifest", "id": "t", "findings": [
            {"kind": "bad_line", "path": "/lines/*", "confidence": 0.9, "reason": "bad", "severity": "error", "contains_any": ["bad"]}
        ]}),
    );
    let payload = json!({
        "lines": (0..30_000).map(|line| format!("bad {line}")).collect::<Vec<_>>(),
        "status_message": "FATAL disk gone"
    });
    let scan = scan_findings_with_lens(&payload, &options(None, 5), Some(&rule)).unwrap();
    assert!(
        scan.gaps.iter().any(|gap| gap.contains("lens rule")),
        "{:?}",
        scan.gaps
    );
    let fatal =
        scan_findings_with_lens(&payload, &options(Some("log_fatal"), 5), Some(&rule)).unwrap();
    assert_eq!((fatal.findings.len(), fatal.total), (1, 1));
    // Without a lens finding on the path, every distinct generic one is kept.
    let text = json!({"text": "ERROR one\nERROR two\nFATAL three"});
    let merged = scan_findings_with_lens(&text, &options(None, 10), Some(&rule)).unwrap();
    assert_eq!(merged.total, 3);
}

#[test]
fn a_line_inside_a_lens_finding_is_not_a_second_finding() {
    let sections = lens(
        json!({"schema": "prog.lens_manifest", "id": "t", "findings": [
            {"kind": "test_failure", "path": "/failure_sections/*", "confidence": 0.98, "reason": "r", "severity": "error"}
        ]}),
    );
    let run = json!({
        "format": "run",
        "failure_sections": [
            {"kind": "rust", "stream": "stdout", "line_start": 2, "line_end": 3, "lines": ["ERROR in section", "FATAL in section"]}
        ],
        "stdout": {"text": "ERROR before\nERROR in section\nFATAL in section\nERROR after"},
        "stderr": {"text": "ok\nERROR in the other stream"}
    });
    let found = |payload: &Value, lens: &LensManifest| {
        scan_findings_with_lens(payload, &options(None, 20), Some(lens))
            .unwrap()
            .findings
            .into_iter()
            .map(|finding| {
                let line = finding.line_range.map_or(0, |range| range.start);
                (finding.path, finding.kind, line)
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    let expected = [
        ("/failure_sections/0", "test_failure", 2),
        ("/stderr/text", "log_error", 2),
        ("/stdout/text", "log_error", 1),
        // More severe than the lens finding that contains it, so it stays.
        ("/stdout/text", "log_fatal", 3),
        ("/stdout/text", "log_error", 4),
    ];
    let expected = expected
        .map(|(path, kind, line)| (path.to_string(), kind.to_string(), line))
        .into_iter()
        .collect();
    assert_eq!(found(&run, &sections), expected);

    let lines = lens(
        json!({"schema": "prog.lens_manifest", "id": "t", "findings": [
            {"kind": "ci_error", "path": "/lines/*", "confidence": 0.97, "reason": "r", "severity": "error", "contains_any": ["error"]}
        ]}),
    );
    let log =
        json!({"format": "text", "line_count": 1, "lines": [{"number": 1, "text": "ERROR one"}]});
    assert_eq!(
        found(&log, &lines),
        [("/lines/0".to_string(), "ci_error".to_string(), 0)].into()
    );
}

#[test]
fn the_last_word_of_a_value_counts_for_the_goal() {
    let logs = lens(
        json!({"schema": "prog.lens_manifest", "id": "t", "findings": [
            {"kind": "log_error", "path": "/lines/*", "confidence": 0.9, "reason": "error line", "severity": "error", "contains_any": ["error"]}
        ]}),
    );
    let payload = json!({"lines": ["error a: refused", "error b: timeout"]});
    let scan = scan_findings_with_lens(
        &payload,
        &FindingOptions {
            goal: Some("timeout".to_string()),
            ..FindingOptions::default()
        },
        Some(&logs),
    )
    .unwrap();
    assert_eq!(scan.findings[0].path, "/lines/1");
}

fn project_lens(payload: Value, lens: &LensManifest) -> prog_core::Projection {
    let payload = RawPayload::new(payload)
        .redact(&RedactionPolicy::default())
        .payload;
    let root = lens.view.root.clone().unwrap_or_default();
    project_with_lens(
        &payload,
        &root,
        &SliceRequest {
            path: None,
            limit: None,
            depth: None,
            fields: Vec::new(),
            omit: Vec::new(),
            extra: Default::default(),
        },
        &PreviewPolicy::default(),
        Some(lens),
    )
    .unwrap()
    .projection
}

#[test]
fn wildcard_columns_stay_aligned_with_explicit_nulls() {
    let trivy = lens(json!({"schema": "prog.lens_manifest", "id": "t", "view": {
        "root": "/Results",
        "fields": {"ids": "/Vulnerabilities/*/ID", "fixed": "/Vulnerabilities/*/Fixed", "nested": "/Vulnerabilities/*/Refs/*/Url"}
    }}));
    let projection = project_lens(
        json!({"Results": [{"Vulnerabilities": [
            {"ID": "CVE-1", "Refs": [{"Url": "a"}, {}]},
            {"ID": "CVE-2", "Fixed": "1.2.3"}
        ]}]}),
        &trivy,
    );
    assert_eq!(
        projection.preview,
        json!([{"ids": ["CVE-1", "CVE-2"], "fixed": [null, "1.2.3"], "nested": [["a", null], null]}])
    );
}

#[test]
fn omissions_under_renamed_fields_name_stored_paths() {
    let kubectl = lens(json!({"schema": "prog.lens_manifest", "id": "t", "view": {
        "root": "/items",
        "fields": {"name": "/meta/name", "notes": "/status/notes", "messages": "/status/conditions/*/message"}
    }}));
    let payload = json!({"items": [{
        "meta": {"name": "a"},
        "status": {
            "notes": (0..20).map(|n| json!({"n": n})).collect::<Vec<_>>(),
            "conditions": [{"message": "short"}, {"message": "m".repeat(4_000)}]
        }
    }]});
    let projection = project_lens(payload.clone(), &kubectl);
    let paths = projection
        .omitted
        .iter()
        .map(|region| region.path.as_str())
        .collect::<Vec<_>>();
    assert!(paths.contains(&"/items/0/status/notes"), "{paths:?}");
    assert!(
        paths.contains(&"/items/0/status/conditions/1/message"),
        "{paths:?}"
    );
    for path in paths {
        assert!(
            prog_core::pointer::get(&payload, path).unwrap().is_some(),
            "{path} is not stored"
        );
    }
}

#[test]
fn a_lens_view_that_drops_fields_says_so() {
    let narrow = lens(json!({"schema": "prog.lens_manifest", "id": "t", "view": {
        "root": "/items", "fields": {"id": "/id"}
    }}));
    let dropped = project_lens(json!({"items": [{"id": 1, "body": "text"}]}), &narrow);
    assert!(!dropped.omitted.is_empty());
    let whole = project_lens(json!({"items": [{"id": 1}]}), &narrow);
    assert!(whole.omitted.is_empty(), "{:?}", whole.omitted);
}

fn search(payload: &Value, query: &str, limit: usize) -> prog_core::SearchResponse {
    let options = SearchOptions {
        query: Some(query.to_string()),
        limit,
        ..SearchOptions::default()
    };
    search_payload(payload, "pc1_demo", &options).unwrap()
}

#[test]
fn search_counts_every_match_and_pages_through_lines() {
    let text = (1..=30_000)
        .map(|line| format!("row {line} ok"))
        .collect::<Vec<_>>()
        .join("\n");
    let payload = json!({"text": text, "items": (0..15_000).map(|n| json!({"v": format!("item {n} ok")})).collect::<Vec<_>>()});
    let search = |query: &str, limit: usize| search(&payload, query, limit);
    let few = search("ok", 5);
    assert_eq!((few.hits.len(), &few.extra["matched"]), (5, &json!(45_000)));
    assert!(few.warnings[0].contains("--limit"), "{:?}", few.warnings);
    let late = search("row 29999 ok", 5);
    assert_eq!(late.hits.len(), 1);
    assert_eq!(late.hits[0].line_range.as_ref().unwrap().start, 29_999);
    assert_eq!(late.hits[0].preview, "row 29999 ok");
    assert!(late.warnings.is_empty());
    assert!(late.omitted.is_empty());
    assert_eq!(search("item 14999 ok", 5).hits[0].path, "/items/14999/v");
}

#[test]
fn pointers_accept_only_canonical_array_indexes() {
    let payload = json!([10, 11]);
    assert_eq!(
        prog_core::pointer::get(&payload, "/1").unwrap(),
        Some(&json!(11))
    );
    for index in ["/+1", "/01", "/1 ", "/-0"] {
        assert_eq!(
            prog_core::pointer::get(&payload, index).unwrap(),
            None,
            "{index}"
        );
    }
}

#[test]
fn overview_keeps_large_integers_exact() {
    let payload = json!([{"id": 9_007_199_254_740_992_u64}, {"id": 9_007_199_254_740_993_u64}]);
    let overview = prog_core::overview::overview(&payload, "", 5).unwrap();
    let encoded = serde_json::to_string(&overview).unwrap();
    assert!(encoded.contains("9007199254740992"), "{encoded}");
    assert!(encoded.contains("9007199254740993"), "{encoded}");
}

#[test]
fn one_log_line_is_one_finding_and_one_search_hit() {
    // Text payloads repeat their first and last lines in `head` and `tail`.
    let lines = ["FATAL disk gone", "ok", "warning: tail is slow"];
    let numbered = lines
        .iter()
        .enumerate()
        .map(|(index, text)| json!({"number": index + 1, "text": text}))
        .collect::<Vec<_>>();
    let whole = json!({
        "format": "text", "line_count": 3, "lines": numbered,
        "head": lines[..2], "tail": lines[2..],
    });
    let scan = scan_findings(&whole, &options(None, 10)).unwrap();
    let paths = scan
        .findings
        .iter()
        .map(|finding| finding.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["/lines/0/text", "/lines/2/text"]);
    assert_eq!(scan.total, 2);

    let response = search(&whole, "FATAL disk", 10);
    assert_eq!(response.hits.len(), 1, "{:?}", response.hits);
    assert_eq!(response.hits[0].path, "/lines/0/text");

    // Without the full text, the windows are the only copy there is.
    let windowed = json!({
        "format": "text", "line_count": 3, "head": lines[..2], "tail": lines[2..],
    });
    assert_eq!(kinds(&windowed), ["log_fatal", "warning"]);
    assert_eq!(search(&windowed, "FATAL disk", 10).hits.len(), 1);
}

#[test]
fn structured_levels_and_crashes_are_failures() {
    for (text, kind) in [
        ("time=1 level=error msg=\"checkout is down\"", "log_error"),
        (
            r#"{"severity": "ERROR", "message": "checkout is down"}"#,
            "log_error",
        ),
        ("time=1 level=fatal msg=\"checkout is down\"", "log_fatal"),
        ("2026-01-01 CRITICAL checkout is down", "log_fatal"),
        ("Segmentation fault (core dumped)", "log_fatal"),
        ("Kernel panic - not syncing", "log_fatal"),
        ("the worker died from SIGSEGV", "log_fatal"),
        ("<system-err>FATAL: worker died</system-err>", "log_fatal"),
        ("<system-err><![CDATA[ERROR checkout is down", "log_error"),
    ] {
        assert_eq!(kinds(&json!({"text": text})), [kind], "{text}");
        assert_eq!(kinds(&json!([text])), [kind], "{text}");
    }
    for text in [
        "log_level=error",
        "level: error",
        "level=info msg=\"error handler ready\"",
        "entering critical section",
        "error handler registered",
        "no segmentation fault",
        "level->ERROR",
        "code => map[level=>FATAL]",
    ] {
        assert_eq!(
            kinds(&json!({"text": text})),
            Vec::<String>::new(),
            "{text}"
        );
    }
}

#[test]
fn test_names_are_not_failures_but_their_results_are() {
    for healthy in [
        json!({"text": "test handles_login_failed ... ok\ntest result: ok. 1 passed; 0 failed"}),
        json!({"text": "  \u{2713} reports an error when the request failed (3 ms)"}),
        json!({"text": "ok 12 - reports that the request failed"}),
        json!({"tests": [{"name": "when_login_failed", "status": "passed"}]}),
        json!({"text": "<testcase name=\"error_when_login_failed\"/>"}),
    ] {
        assert_eq!(kinds(&healthy), Vec::<String>::new(), "{healthy}");
    }
    let info_only = ranked_findings(
        &json!({"text": "a.py::test_login_failed PASSED"}),
        &options(None, 10),
    )
    .unwrap();
    assert!(
        info_only
            .iter()
            .all(|finding| finding.severity.as_deref() == Some("info")),
        "{info_only:?}"
    );

    for failing in [
        json!({"text": "test handles_login_failed ... FAILED"}),
        json!({"text": "a.py::test_login_failed FAILED"}),
        json!({"text": "FAILED a.py::test_login_failed - assert 1 == 2"}),
        json!({"text": "not ok 12 - the request failed"}),
        json!({"text": "ok but the upload failed"}),
        json!({"text": "test one ... ok\nthe build failed"}),
        json!({"code": "payment_failed"}),
        json!({"reason": "build-failed"}),
    ] {
        let severe = ranked_findings(&failing, &options(Some("error"), 10)).unwrap();
        assert!(!severe.is_empty(), "{failing}");
    }
}

#[test]
fn failure_settings_are_not_failures() {
    let settings = json!({
        "on_failure": "continue", "continue-on-error": true, "failurePolicy": "Ignore",
        "allow_failure": true, "ignore_errors": true, "error_handler": "default"
    });
    assert_eq!(kinds(&settings), Vec::<String>::new());
    for real in [
        json!({"failed_on": "step 3"}),
        json!({"ignored_errors": 4}),
        json!({"error_reason": "policy denied"}),
    ] {
        assert!(!kinds(&real).is_empty(), "{real}");
    }
}

#[test]
fn a_sarif_scope_keeps_the_stated_severity() {
    let payload = sarif(
        json!([
            {"ruleId": "N", "level": "note", "message": {"text": "error: this failed"}},
            {"ruleId": "E", "level": "error", "message": {"text": "unused"}}
        ]),
        json!([]),
    );
    for (scope, expected) in [
        ("/runs", 1),
        ("/runs/1", 1),
        ("/runs/1/results", 1),
        ("/runs/1/results/1", 1),
        ("/runs/1/results/0", 0),
        ("/runs/1/results/0/message", 0),
        ("/runs/0", 0),
    ] {
        let options = FindingOptions {
            scope_path: Some(scope.to_string()),
            ..options(None, 10)
        };
        let found = scan_findings(&payload, &options).unwrap();
        assert_eq!(found.total, expected, "{scope}: {:?}", found.findings);
    }
    // A lens rule that matches words does not bring back dismissed results.
    let words = lens(
        json!({"schema": "prog.lens_manifest", "id": "t", "findings": [
            {"kind": "bad", "path": "/runs/*/results/*", "confidence": 0.99, "reason": "r", "severity": "error", "contains_any": ["error"]}
        ]}),
    );
    let dismissed = sarif(
        json!([
            {"level": "error", "message": {"text": "error"}, "suppressions": [{"kind": "inSource"}]},
            {"level": "error", "message": {"text": "error"}, "baselineState": "absent"},
            {"level": "error", "message": {"text": "error"}, "suppressions": [{"kind": "external", "status": "rejected"}]}
        ]),
        json!([]),
    );
    let severe =
        scan_findings_with_lens(&dismissed, &options(Some("error"), 10), Some(&words)).unwrap();
    let paths = severe
        .findings
        .iter()
        .map(|finding| finding.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["/runs/1/results/2"]);
}

#[test]
fn a_lens_declares_only_what_the_payload_has() {
    let lens = lens(json!({
        "schema": "prog.lens_manifest", "id": "t",
        "view": {"root": "/items", "fields": {"id": "/id"}},
        "omit": [
            {"path": "/items/*/body", "reason": "large_string", "expandable": true},
            {"path": "/items/*/diff", "reason": "large_string", "expandable": true}
        ],
        "next_actions": [
            {"kind": "expand", "path": "/items/{index}/body"},
            {"kind": "evidence", "path": "/error"}
        ]
    }));
    let policy = RedactionPolicy::default();
    let project = |payload: Value, root: &str| {
        let payload = RawPayload::new(payload).redact(&policy).payload;
        let slice = prog_core::SliceRequest {
            path: Some(root.to_string()),
            limit: None,
            depth: None,
            fields: Vec::new(),
            omit: Vec::new(),
            extra: Default::default(),
        };
        prog_core::project_with_lens(
            &payload,
            root,
            &slice,
            &PreviewPolicy::default(),
            Some(&lens),
        )
        .unwrap()
    };
    let found = project(
        json!({"items": [{"id": 1}, {"id": 2, "body": "b"}]}),
        "/items",
    );
    assert_eq!(found.projection.omitted.len(), 1);
    assert_eq!(found.projection.omitted[0].path, "/items/*/body");
    assert_eq!(
        found.projection.omitted[0].extra["example"],
        "/items/1/body"
    );
    assert_eq!(found.next_actions.len(), 1);

    // Without the view root, the document itself is shown.
    let whole = project(json!({"total": 0}), "");
    assert_eq!(whole.projection.preview, json!({"total": 0}));
    assert!(whole.projection.omitted.is_empty());
    assert!(whole.next_actions.is_empty());
}

#[test]
fn failures_that_look_like_statements_of_absence_are_reported() {
    for failing in [
        // Java prints this for every exception without a message.
        "java.lang.RuntimeException: null",
        "NullPointerException: none",
        "ValueError: empty",
        "said \u{201c}ValueError: empty\u{201d}",
        "java.lang.OutOfMemoryError: Java heap space",
        "errors: 12",
        "failures: 3",
        "Finished with 2 errors, 0 warnings",
        "found 1,234 errors",
        "[ERROR] Tests run: 5, Failures: 1, Errors: 0, Skipped: 0",
        "1 error generated.",
        "make: *** [all] Error 2",
        "make[1]: *** [Makefile:4: test] Error 1",
        "npm ERR! code ELIFECYCLE",
        "npm error code E404",
        "Request failed with no response",
        "upload failed without error code",
        "error: none of the selected packages contain this feature",
        "tests passed but teardown failed",
        "no error in step 1, error in step 2: disk failed",
    ] {
        let severe = ranked_findings(&json!([failing]), &options(Some("error"), 10)).unwrap();
        assert_eq!(severe.len(), 1, "{failing}: {severe:?}");
    }
    for healthy in [
        "NullPointerException: 0",
        "errors: 0",
        "Finished with 0 errors, 0 warnings",
        // The comma ends another count.
        "[INFO] Tests run: 5, Failures: 0, Errors: 0, Skipped: 0",
        "Passed: 12, errors: 0",
        "phase 1 errors are listed in the manual",
        "stop after 5 errors",
        "2 errors fixed",
        "\"errors\": 12",
        "make: Nothing to be done for 'all'.",
        "npm warn deprecated left-pad@1.0.0",
    ] {
        let severe = ranked_findings(&json!([healthy]), &options(Some("error"), 10)).unwrap();
        assert!(severe.is_empty(), "{healthy}: {severe:?}");
    }
}

/// A tool that colours its output on a terminal says the same thing.
#[test]
fn coloured_lines_are_judged_like_plain_ones() {
    let plain = "starting\nFATAL: disk full\n[ERROR] retry 3 failed\nall good\n";
    let coloured = "starting\n\u{1b}[1m\u{1b}[31mFATAL\u{1b}[0m: disk full\n[\u{1b}[31mERROR\u{1b}[0m] retry 3 failed\n\u{1b}[32mall good\u{1b}[0m\n";
    let expected = kinds(&json!({"stdout": {"text": plain}}));
    assert_eq!(expected.len(), 2, "{expected:?}");
    assert_eq!(kinds(&json!({"stdout": {"text": coloured}})), expected);
}

#[test]
fn a_junit_report_is_judged_by_its_cases() {
    let report = |cases: Value, xml: &[&str]| {
        let lines = xml
            .iter()
            .enumerate()
            .map(|(index, text)| json!({"number": index + 1, "text": text}))
            .collect::<Vec<_>>();
        json!({
            "format": "junit_xml", "testcases": cases, "lines": lines,
            "line_count": lines.len(), "head": xml, "tail": []
        })
    };
    let case = |status: &str, start: u64, end: u64| {
        json!({"name": "t", "status": status, "failure": null, "error": null,
               "line_start": start, "line_end": end})
    };
    let severe = |payload: &Value, scope: &str| {
        let options = FindingOptions {
            scope_path: Some(scope.to_string()),
            ..options(Some("error"), 10)
        };
        ranked_findings(payload, &options)
            .unwrap()
            .into_iter()
            .map(|finding| finding.path)
            .collect::<Vec<_>>()
    };

    let mut healthy = report(
        json!([case("passed", 2, 4), case("skipped", 5, 5)]),
        &[
            "<testsuite tests=\"2\" failures=\"0\" errors=\"0\">",
            "<testcase name=\"error\"><system-out>",
            "error: handled",
            "upload failed as expected</system-out></testcase>",
            "<testcase name=\"x\"><skipped message=\"failed on CI\"/></testcase>",
            "</testsuite>",
        ],
    );
    healthy["counts"] =
        json!({"passed": 1, "failed": 0, "errors": 0, "skipped": 1, "incomplete": 0});
    for scope in ["", "/lines", "/lines/2/text", "/counts"] {
        assert!(
            severe(&healthy, scope).is_empty(),
            "{scope}: {:?}",
            severe(&healthy, scope)
        );
    }

    // The tally repeats what the cases say.
    let mut failing = report(
        json!([case("failed", 1, 1)]),
        &["<testcase name=\"t\"><failure/></testcase>"],
    );
    failing["counts"] =
        json!({"passed": 0, "failed": 1, "errors": 0, "skipped": 0, "incomplete": 0});
    let paths = severe(&failing, "");
    assert!(paths.iter().any(|path| path == "/testcases/0"), "{paths:?}");
    assert!(
        !paths.iter().any(|path| path.starts_with("/counts")),
        "{paths:?}"
    );

    // What no case accounts for is still evidence, also on a shared line.
    for (cases, xml) in [
        (
            json!([case("passed", 1, 1)]),
            vec![
                "<testcase name=\"t\"/>",
                "<system-err>FATAL: worker died</system-err>",
            ],
        ),
        (
            json!([case("passed", 1, 1), case("passed", 1, 1)]),
            vec![
                "<s><testcase name=\"a>b\"/><system-err>FATAL: worker died</system-err><testcase name=\"c\"><system-out>x</system-out></testcase></s>",
            ],
        ),
        (
            json!([case("passed", 1, 2)]),
            vec![
                "<testcase name=\"t\"><system-out>",
                "x</system-out></testcase><system-err>FATAL: worker died</system-err>",
            ],
        ),
        // The crash that cut the report off is in the case without a result.
        (
            json!([case("incomplete", 1, 2)]),
            vec!["<testcase name=\"t\"><system-out>", "FATAL: worker died"],
        ),
        // One of the cases on this line failed.
        (
            json!([case("passed", 1, 1), case("failed", 1, 1)]),
            vec![
                "<testcase name=\"a\"/><testcase name=\"b\"><failure>FATAL: worker died</failure></testcase>",
            ],
        ),
    ] {
        let payload = report(cases, &xml);
        let paths = severe(&payload, "");
        assert!(
            paths.iter().any(|path| path.starts_with("/lines/")),
            "{xml:?}: {paths:?}"
        );
    }
}

#[test]
fn a_report_that_ends_inside_a_test_proves_no_absence() {
    let report = |status: &str| {
        json!({
            "format": "junit_xml", "line_count": 1, "head": [], "tail": [],
            "lines": [{"number": 1, "text": "<testcase name=\"t\">"}],
            "testcases": [{"name": "t", "status": status, "line_start": 1, "line_end": 1}]
        })
    };
    assert!(finding_derivation_is_complete(&report("passed")));
    assert!(!finding_derivation_is_complete(&report("incomplete")));

    // Cut off between two cases, every listed case has a result.
    let mut between = report("passed");
    between["report"] = json!({"incomplete": "ends before its last element is closed"});
    assert!(!finding_derivation_is_complete(&between));
}

/// Minified output is one line without a space. Judging each word there must
/// not read the whole line again.
#[test]
fn long_lines_without_spaces_are_judged_in_linear_time() {
    let scan = |unit: &str, bytes: usize| {
        let payload = json!([unit.repeat(bytes / unit.len())]);
        (0..3)
            .map(|_| {
                let started = std::time::Instant::now();
                scan_findings(&payload, &options(None, 5)).unwrap();
                started.elapsed()
            })
            .min()
            .unwrap()
    };
    for unit in [
        "{\"level\":\"INFO\",\"code\":\"ERROR_CODE\"},",
        "{\"code\":\"NON_FATAL\"},",
        "{\"code\":\"CRITICALITY\"},",
        ".exceptional",
        "{\"code\":\"exceptions:0\"},",
        "{\"error\":null,\"failure\":0},",
        "errors:0;",
        "failing",
        "{\"failed\":0},",
        "xwarning:0,",
        "lastError:0,",
        "aError:0,",
        "sigsegv=0,no-sigsegv",
        "level=level",
        "\u{e9}error:",
    ] {
        let small = scan(unit, 16 * 1024);
        let large = scan(unit, 16 * 16 * 1024);
        // Linear work takes 16 times as long and quadratic work 256 times.
        assert!(
            large < std::time::Duration::from_millis(250) || large < small * 80,
            "{unit}: 16 KiB took {small:?}, 256 KiB took {large:?}"
        );
    }
}

#[test]
fn structured_failures_are_found_and_their_healthy_counterparts_are_not() {
    let severe = |payload: &Value| {
        ranked_findings(payload, &options(None, 20))
            .unwrap()
            .into_iter()
            .filter(|finding| matches!(finding.severity.as_deref(), Some("error" | "fatal")))
            .map(|finding| (finding.kind, finding.path))
            .collect::<Vec<_>>()
    };
    for (failing, kind) in [
        (
            json!({"level": 50, "time": 1, "pid": 1, "msg": "db is down"}),
            "log_error",
        ),
        (json!({"level": 50, "time": 1, "pid": 1}), "log_error"),
        (
            json!({"level": 60, "time": 1, "msg": "exiting"}),
            "log_fatal",
        ),
        (json!({"level": "err", "msg": "db is down"}), "diagnostic"),
        (
            json!({"Action": "fail", "Package": "p", "Test": "TestA", "Elapsed": 0}),
            "test_failure",
        ),
        (
            json!({"Action": "output", "Package": "p", "Output": "--- FAIL: TestA (0.00s)\n"}),
            "test_failure",
        ),
        (json!({"success": false, "message": "denied"}), "diagnostic"),
        (json!({"ok": false, "code": 500}), "diagnostic"),
        (
            json!({"id": 1, "status": "completed", "conclusion": "failure"}),
            "diagnostic",
        ),
        (
            json!({"severityNumber": 17, "body": {"stringValue": "db is down"}}),
            "log_error",
        ),
        (
            json!({"severityNumber": 21, "body": {"stringValue": "db is down"}}),
            "log_fatal",
        ),
    ] {
        let found = severe(&json!([failing]));
        assert_eq!(found.len(), 1, "{failing}: {found:?}");
        assert_eq!(found[0].0, kind, "{failing}");
    }
    for (failing, kind) in [
        ("--- FAIL: TestA (0.00s)", "test_failure"),
        ("    --- FAIL: TestA/sub (0.00s)", "test_failure"),
        ("not ok 2 - adds numbers", "test_failure"),
        ("not ok 2", "test_failure"),
        ("not ok - adds numbers", "test_failure"),
        ("    not ok 1 - a subtest", "test_failure"),
        ("not ok 3 - prints \\# TODO in the title", "test_failure"),
        ("not ok 3 - closes #12 todo list", "test_failure"),
        ("{\"level\":\"err\",\"msg\":\"db is down\"}", "log_error"),
    ] {
        for payload in [json!([failing]), json!({"text": failing})] {
            let found = severe(&payload);
            assert_eq!(found.len(), 1, "{failing}: {found:?}");
            assert_eq!(found[0].0, kind, "{failing}");
        }
    }

    for healthy in [
        json!({"level": 30, "time": 1, "pid": 1, "msg": "listening"}),
        json!({"level": 40, "time": 1, "pid": 1, "msg": "slow"}),
        json!({"name": "hero", "level": 50}),
        json!({"level": 60, "xp": 12, "time": 3}),
        json!({"level": "info", "msg": "ready"}),
        json!({"Action": "pass", "Package": "p", "Test": "TestA"}),
        json!({"Action": "skip", "Package": "p", "Test": "TestA"}),
        json!({"Action": "output", "Package": "p", "Output": "--- PASS: TestA (0.00s)\n"}),
        json!({"Action": "fail", "Description": "what a rule does"}),
        json!({"success": true, "ok": true}),
        json!({"success": null}),
        json!({"conclusion": "success"}),
        json!({"conclusion": "skipped"}),
        json!({"conclusion": null, "status": "in_progress"}),
        json!({"severityNumber": 9, "body": {"stringValue": "ready"}}),
        json!({"severityNumber": 16}),
        json!({"text": "--- PASS: TestA (0.00s)"}),
        json!({"text": "--- SKIP: TestA (0.00s)"}),
        json!({"text": "ok 1 - adds numbers"}),
        json!({"text": "not ok 2 - the upload failed # TODO not written yet"}),
        json!({"text": "not ok 2 - the upload failed # skip no network"}),
        json!({"text": "ok 3 - the upload failed # SKIP no network"}),
        json!({"text": "it is not ok to do this"}),
        json!({"text": "not okay 2"}),
        json!({"text": "not ok to merge"}),
    ] {
        assert_eq!(severe(&json!([healthy])), [], "{healthy}");
    }
}

/// `prog run` reports its own command's exit in one finding, and a response
/// that names its error needs no second one for `ok: false`.
#[test]
fn an_unsuccessful_result_is_not_reported_twice() {
    let run = json!({
        "format": "run", "command": {"argv": ["x"], "success": false, "exit_code": 1},
        "stdout": {"format": "text", "text": ""}
    });
    assert_eq!(kinds(&run), ["nonzero_exit"]);
    assert_eq!(
        kinds(&json!({"ok": false, "error": "channel_not_found"})),
        ["generic_error_field"]
    );
    assert_eq!(
        kinds(&json!({"severityText": "ERROR", "severityNumber": 17})),
        ["log_error"]
    );
}

#[test]
fn the_names_of_tests_say_nothing_about_their_result() {
    let name = "shows an error: when the request failed";
    let report = |status: &str| {
        json!({
            "format": "junit_xml", "line_count": 1, "head": [], "tail": [],
            "lines": [{"number": 1, "text": "<testcase/>"}],
            "testcases": [{
                "name": name, "classname": "Error: page", "file": "a failed upload.js",
                "status": status, "failure": null, "error": null,
                "line_start": 1, "line_end": 1
            }]
        })
    };
    let paths = |payload: &Value| {
        ranked_findings(payload, &options(Some("error"), 20))
            .unwrap()
            .into_iter()
            .map(|finding| finding.path)
            .collect::<Vec<_>>()
    };
    assert_eq!(paths(&report("passed")), Vec::<String>::new());
    let failed = paths(&report("failed"));
    assert!(
        failed.contains(&"/testcases/0".to_string())
            && !failed.iter().any(|path| path.ends_with("name")),
        "{failed:?}"
    );

    let jest = |status: &str, messages: Value| {
        json!({"testResults": [{"assertionResults": [{
            "ancestorTitles": ["Error: page"], "title": name, "fullName": format!("Error: page {name}"),
            "status": status, "failureMessages": messages
        }]}]})
    };
    assert_eq!(paths(&jest("passed", json!([]))), Vec::<String>::new());
    assert!(!paths(&jest("failed", json!(["expected 1 to be 2"]))).is_empty());
    // Outside a report, a title is what the document says.
    assert_eq!(
        paths(&json!({"status": "passed", "title": "ERROR disk is full"})),
        ["/title"]
    );
}

#[test]
fn a_search_without_hits_names_numbers_and_booleans_that_equal_the_term() {
    let records = json!({"rows": [{"id": 7}, {"id": 404, "ok": true}, {"id": 404}]});
    let warnings = |payload: &Value, query: &str| search(payload, query, 5).warnings;
    let number = warnings(&records, "404").join(" ");
    assert!(
        number.contains("2 number") && number.contains("/rows/1/id"),
        "{number}"
    );
    let boolean = warnings(&records, "TRUE").join(" ");
    assert!(boolean.contains("/rows/1/ok"), "{boolean}");
    assert_eq!(warnings(&records, "405"), Vec::<String>::new());
    // A hit is an answer.
    let mixed = json!({"text": "status 404", "code": 404});
    assert_eq!(warnings(&mixed, "404"), Vec::<String>::new());
    // Line numbers and counts of a captured text are prog's own.
    let text = json!({
        "format": "text", "line_count": 404, "byte_count": 404, "head": [], "tail": [],
        "lines": [{"number": 404, "text": "ready"}]
    });
    assert_eq!(warnings(&text, "404"), Vec::<String>::new());
    let ndjson = json!({
        "format": "ndjson", "records": [{"status": 404}], "record_count": 1,
        "line_count": 404, "byte_count": 404
    });
    let found = warnings(&ndjson, "404").join(" ");
    assert!(
        found.contains("1 number") && found.contains("/records/0/status"),
        "{found}"
    );
}
