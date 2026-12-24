//! Artifact parsing: JUnit reports as real runners write them, artifacts whose
//! format is only visible in their name or bytes, and plain unified diffs.

use std::{fs, time::Instant};

use serde_json::Value;

mod support;

use support::{prog, stdout};

fn observe(name: &str, contents: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(name);
    fs::write(&file, contents).unwrap();
    let store = dir.path().join("store");
    let output = prog(&[
        "--dir",
        store.to_str().unwrap(),
        "--budget-bytes",
        "60000",
        "observe",
        "--file",
        file.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stdout(&output));
    let observed: Value = serde_json::from_slice(&output.stdout).unwrap();
    let cursor = observed["cursor"]
        .as_str()
        .unwrap_or_else(|| panic!("{observed:#}"));
    let expanded = prog(&[
        "--dir",
        store.to_str().unwrap(),
        "--budget-bytes",
        "1000000",
        "expand",
        cursor,
        "--limit",
        "500",
        "--depth",
        "12",
    ]);
    assert!(expanded.status.success(), "{}", stdout(&expanded));
    let expanded: Value = serde_json::from_slice(&expanded.stdout).unwrap();
    serde_json::json!({
        "parser": observed["observation"]["parser"],
        "warnings": observed["warnings"],
        "data": expanded["data_preview"],
    })
}

fn statuses(observed: &Value) -> Vec<(String, String)> {
    observed["data"]["testcases"]
        .as_array()
        .unwrap_or_else(|| panic!("no testcases: {observed:#}"))
        .iter()
        .map(|case| {
            (
                case["name"].as_str().unwrap_or_default().to_string(),
                case["status"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(name, status)| ((*name).to_string(), (*status).to_string()))
        .collect()
}

/// Bun 1.3 writes failures as self-closing elements with no text.
#[test]
fn bun_self_closing_failures_are_failures() {
    let observed = observe(
        "bun.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="bun test" tests="2" assertions="2" failures="1" skipped="0" time="0.01">
  <testsuite name="a.test.ts" file="a.test.ts" tests="2" assertions="2" failures="1" skipped="0" time="0" hostname="h">
    <testcase name="adds" classname="" time="0.0003" file="a.test.ts" line="3" assertions="1">
      <failure type="AssertionError" />
    </testcase>
    <testcase name="muls" classname="" time="0.0001" file="a.test.ts" line="6" assertions="1" />
  </testsuite>
</testsuites>
"#,
    );
    assert_eq!(observed["parser"]["id"], "junit_xml", "{observed:#}");
    assert_eq!(
        statuses(&observed),
        pairs(&[("adds", "failed"), ("muls", "passed")])
    );
    let case = &observed["data"]["testcases"][0];
    assert!(
        case["failure"].as_str().unwrap().contains("AssertionError"),
        "{case:#}"
    );
    assert_eq!(case["file"], "a.test.ts");
    assert_eq!(case["line"], "3");
    assert_eq!(case["line_start"], 4);
    assert_eq!(case["line_end"], 6);
}

/// CTest marks the case in an attribute and closes the failure element.
#[test]
fn ctest_failures_and_disabled_tests_are_not_passes() {
    let observed = observe(
        "ctest.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="(empty)" tests="3" failures="1" disabled="1" skipped="0" hostname="" time="0" timestamp="2026-12-22T00:00:00">
	<testcase name="ok" classname="ok" time="0.003" status="run">
		<system-out>fine</system-out>
	</testcase>
	<testcase name="bad" classname="bad" time="0.003" status="fail">
		<failure message="Failed"/>
		<system-out>boom</system-out>
	</testcase>
	<testcase name="off" classname="off" time="0" status="disabled"/>
</testsuite>
"#,
    );
    assert_eq!(
        statuses(&observed),
        pairs(&[("ok", "passed"), ("bad", "failed"), ("off", "skipped")])
    );
    assert!(
        observed["data"]["testcases"][1]["failure"]
            .as_str()
            .unwrap()
            .contains("Failed")
    );
}

#[test]
fn failure_text_survives_cdata_entities_and_angle_brackets() {
    let observed = observe(
        "mixed.xml",
        r#"<testsuites>
<testsuite name="s">
<testcase name="a &gt; b &amp; c" classname="m"><failure message="expected 1 > 2"><![CDATA[assert <T>(1) > 2
at foo.rs:9]]></failure></testcase>
<testcase name="x > y" classname="m"/>
<testcase name="later" classname="m"><failure message="only &quot;this&quot; one fails"/></testcase>
<testcase name="prints" classname="m"><system-out><![CDATA[<failure>not real</failure> </testcase>]]></system-out></testcase>
<!-- <testcase name="commented"><failure/></testcase> -->
<testcase name="err" classname="m"><error type="RuntimeError">boom</error></testcase>
<testcase name="skip" classname="m"><skipped message="failed on arm"/></testcase>
</testsuite>
</testsuites>
"#,
    );
    assert_eq!(
        statuses(&observed),
        pairs(&[
            ("a > b & c", "failed"),
            ("x > y", "passed"),
            ("later", "failed"),
            ("prints", "passed"),
            ("err", "error"),
            ("skip", "skipped"),
        ])
    );
    let cases = &observed["data"]["testcases"];
    let text = cases[0]["failure"].as_str().unwrap();
    assert!(text.contains("assert <T>(1) > 2"), "{text}");
    assert!(text.contains("at foo.rs:9"), "{text}");
    assert_eq!(cases[1]["failure"], Value::Null);
    assert!(
        cases[2]["failure"]
            .as_str()
            .unwrap()
            .contains("only \"this\" one fails")
    );
    assert_eq!(observed["data"]["counts"]["failed"], 2);
    assert_eq!(observed["data"]["counts"]["errors"], 1);
    assert_eq!(observed["data"]["counts"]["skipped"], 1);
    assert_eq!(observed["data"]["counts"]["passed"], 2);
}

/// A report cut off in the middle of a case proves nothing about that case,
/// and totals that disagree with the parsed cases are reported.
#[test]
fn truncated_or_inconsistent_reports_never_read_as_passing() {
    let cut = observe(
        "cut.xml",
        r#"<testsuite name="s" tests="3" failures="1"><testcase name="a" classname="m"/><testcase name="b" classname="m"><system-out>hal"#,
    );
    assert_eq!(
        statuses(&cut),
        pairs(&[("a", "passed"), ("b", "incomplete")])
    );
    let warnings = cut["warnings"].to_string();
    assert!(warnings.contains("ends before"), "{warnings}");
    assert!(warnings.contains("declares 3"), "{warnings}");
    assert!(cut["data"]["report"]["incomplete"].is_string(), "{cut:#}");

    // Cut off between two suites: every listed case has a result.
    let between = observe(
        "between.xml",
        r#"<testsuites><testsuite name="s"><testcase name="a" classname="m"/></testsuite>"#,
    );
    assert_eq!(statuses(&between), pairs(&[("a", "passed")]));
    assert!(
        between["data"]["report"]["incomplete"].is_string(),
        "{between:#}"
    );

    let missing = observe(
        "missing.xml",
        r#"<testsuite name="s" tests="1" failures="1"><testcase name="a" classname="m"/></testsuite>"#,
    );
    let warnings = missing["warnings"].to_string();
    assert!(warnings.contains("declares 1 failing"), "{warnings}");
}

/// Large reports parse in linear time (was quadratic: 6.4 s for 20,000 cases
/// in a release build). Compares two sizes, because a time limit would only
/// measure the machine.
#[test]
fn large_reports_parse_in_linear_time() {
    let observe_cases = |count: usize| {
        let mut xml = format!("<testsuite name=\"s\" tests=\"{count}\" failures=\"1\">\n");
        for index in 1..count {
            xml.push_str(&format!("<testcase name=\"t{index}\" classname=\"m\"/>\n"));
        }
        xml.push_str("<testcase name=\"t0\" classname=\"m\"><failure/></testcase>\n");
        xml.push_str("</testsuite>\n");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.xml");
        fs::write(&file, xml).unwrap();
        let started = Instant::now();
        let output = prog(&[
            "--dir",
            dir.path().join("store").to_str().unwrap(),
            "observe",
            "--file",
            file.to_str().unwrap(),
        ]);
        let elapsed = started.elapsed();
        assert!(output.status.success(), "{}", stdout(&output));
        elapsed
    };
    // Four times the cases: 4 times the time when linear, and over 10 times
    // for the quadratic parser. Other work on the machine can slow one run.
    let mut measured = Vec::new();
    for _ in 0..3 {
        let (small, large) = (observe_cases(4_000), observe_cases(16_000));
        if large < small * 8 {
            return;
        }
        measured.push((small, large));
    }
    panic!("{measured:?}");
}

#[test]
fn formats_are_recognized_without_a_mime_flag() {
    let ndjson = observe(
        "events.ndjson",
        "{\"level\":\"info\",\"n\":1}\n{\"level\":\"error\",\"n\":2}\n",
    );
    assert_eq!(ndjson["parser"]["id"], "ndjson", "{ndjson:#}");
    assert_eq!(ndjson["data"]["record_count"], 2);
    // Same bytes, uninformative name.
    let sniffed = observe(
        "events.log",
        "{\"level\":\"info\",\"n\":1}\n{\"level\":\"error\",\"n\":2}\n",
    );
    assert_eq!(sniffed["parser"]["id"], "ndjson", "{sniffed:#}");
    // One record is only NDJSON by name; ordinary JSON stays JSON.
    assert_eq!(
        observe("one.jsonl", "{\"a\":1}\n")["parser"]["id"],
        "ndjson"
    );
    assert_eq!(observe("one.json", "{\"a\":1}\n")["parser"]["id"], "json");
    assert_eq!(
        observe("pretty.json", "{\n  \"a\": 1\n}\n")["parser"]["id"],
        "json"
    );
    let junit = observe(
        "report.txt",
        "<?xml version=\"1.0\"?>\n<testsuite name=\"s\"><testcase name=\"a\"/></testsuite>\n",
    );
    assert_eq!(junit["parser"]["id"], "junit_xml", "{junit:#}");
}

#[test]
fn plain_unified_diffs_list_their_files() {
    let observed = observe(
        "change.patch",
        "--- a/src/lib.rs\t2026-12-01\n+++ b/src/lib.rs\t2026-12-02\n@@ -1,3 +1,3 @@\n fn a() {}\n--- old comment\n+++ new comment\n fn b() {}\n--- a/other.rs\n+++ b/other.rs\n@@ -1 +1 @@\n-x\n+y\n",
    );
    assert_eq!(observed["parser"]["id"], "unified_diff", "{observed:#}");
    let files = observed["data"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{files:#?}");
    assert_eq!(files[0]["old_path"], "a/src/lib.rs");
    assert_eq!(files[0]["new_path"], "b/src/lib.rs");
    assert_eq!(files[0]["hunks"].as_array().unwrap().len(), 1);
    // `--- old comment` is a deleted line inside the hunk, not a new file.
    assert_eq!(files[0]["hunks"][0]["lines"].as_array().unwrap().len(), 4);
    assert_eq!(files[1]["old_path"], "a/other.rs");
    assert_eq!(files[1]["hunks"][0]["lines"].as_array().unwrap().len(), 2);
}

/// `go test -v` prints `--- FAIL:` at the start of a line. That is not a diff.
#[test]
fn test_logs_with_dashes_are_not_diffs() {
    let observed = observe(
        "go.log",
        "=== RUN   TestAdd\n    a_test.go:9: got 3\n--- FAIL: TestAdd (0.00s)\nFAIL\n",
    );
    assert_ne!(observed["parser"]["id"], "unified_diff", "{observed:#}");
}
