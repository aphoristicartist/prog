//! Receipts and verdicts for generated reports (JUnit, SARIF), and what a
//! receipt says about the output it kept.

use std::{fs, os::unix::fs::PermissionsExt};

mod support;

use support::replay::Runner;

/// Test names with their status.
type Cases<'a> = &'a [(&'a str, &'a str)];

/// What Bun 1.3 writes: file and describe block apart, one case per attempt.
fn bun_junit(cases: Cases<'_>) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites name=\"bun test\">\n  <testsuite name=\"a.test.ts\" file=\"a.test.ts\">\n",
    );
    for (name, status) in cases {
        let open = format!(
            "    <testcase name=\"{name}\" classname=\"d\" time=\"0.01\" file=\"a.test.ts\" line=\"2\" assertions=\"1\""
        );
        out.push_str(&match *status {
            "failed" => {
                format!("{open}>\n      <failure type=\"AssertionError\" />\n    </testcase>\n")
            }
            "skipped" => format!("{open}>\n      <skipped />\n    </testcase>\n"),
            _ => format!("{open} />\n"),
        });
    }
    out.push_str("  </testsuite>\n</testsuites>\n");
    out
}

/// What Deno 2.9 and Vitest 5 write: the file is the class name.
fn junit(file: &str, cases: Cases<'_>) -> String {
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites>\n    <testsuite name=\"{file}\">\n"
    );
    for (name, status) in cases {
        out.push_str(&format!(
            "        <testcase name=\"{name}\" classname=\"{file}\" time=\"0.007\">\n"
        ));
        out.push_str(match *status {
            "failed" => "            <failure message=\"boom\">Error: boom</failure>\n",
            "skipped" => "            <skipped/>\n",
            _ => "",
        });
        out.push_str("        </testcase>\n");
    }
    out.push_str("    </testsuite>\n</testsuites>\n");
    out
}

/// Defect 10: the receipt of a failing report said `clean`.
#[test]
fn a_failing_report_never_gets_a_clean_receipt() {
    let bun = Runner::new("bun");
    bun.recipe(
        &["bun-test"],
        &["test"],
        &bun_junit(&[("adds", "failed"), ("muls", "passed")]),
        "",
        1,
    )
    .is(
        "failing",
        "exit 1 · 1 passed, 1 failed: a.test.ts > d > adds",
    );

    // The exit code alone is enough: nothing in this report failed.
    let bun = Runner::new("bun");
    bun.recipe(
        &["bun-test"],
        &["test"],
        &bun_junit(&[("muls", "passed")]),
        "",
        1,
    )
    .is(
        "failing",
        "exit 1 · 1 passed, failure not attributed to a test",
    );

    // An artifact someone else produced has no exit code.
    let observed = Runner::new("bun");
    let file = observed.project().join("report.xml");
    fs::write(&file, junit("a_test.ts", &[("adds", "failed")])).unwrap();
    observed.prog(&[
        "observe",
        "--file",
        file.to_str().unwrap(),
        "--mime",
        "application/junit+xml",
    ]);
    observed.receipt().is(
        "failing",
        "report.xml · 0 passed, 1 failed: a_test.ts > adds",
    );

    let ruff = Runner::new("ruff");
    ruff.recipe(&["ruff"], &["check"], &sarif("error"), "", 1)
        .is("failing", "a.py:1:8: error[F401]: `os` imported but unused");
    let file = ruff.project().join("report.sarif");
    for (level, verdict) in [
        ("note", "clean"),
        ("error", "failing"),
        ("note", "not_proven"),
    ] {
        fs::write(&file, sarif(level)).unwrap();
        ruff.prog(&[
            "observe",
            "--file",
            file.to_str().unwrap(),
            "--mime",
            "application/sarif+json",
        ]);
        ruff.receipt().is(verdict, "report.sarif");
    }
}

/// What Ruff writes for one finding in `a.py`.
fn sarif(level: &str) -> String {
    serde_json::json!({"version": "2.1.0", "runs": [{
        "tool": {"driver": {"name": "ruff"}},
        "results": [{
            "ruleId": "F401", "level": level, "message": {"text": "`os` imported but unused"},
            "locations": [{"physicalLocation": {
                "artifactLocation": {"uri": "a.py"}, "region": {"startLine": 1, "startColumn": 8}
            }}]
        }]
    }]})
    .to_string()
}

/// A lint report proves its error fixed while the file is still there.
#[test]
fn a_lint_error_is_not_fixed_by_deleting_its_file() {
    let clean =
        r#"{"version": "2.1.0", "runs": [{"tool": {"driver": {"name": "ruff"}}, "results": []}]}"#;
    let stopped = r#"{"version": "2.1.0", "runs": [{"results": [], "invocations": [{"executionSuccessful": false}]}]}"#;
    let ruff = |runner: &Runner, report: &str, code: i32| {
        runner.recipe(&["ruff"], &["check"], report, "", code)
    };
    for (delete, report, code, verdict, text) in [
        (false, clean, 0, "fixed", "fixed: a.py:1:8: error[F401]"),
        (true, clean, 0, "not_proven", "a.py had the error"),
        (false, clean, 2, "failing", "exit 2"),
        (
            false,
            stopped,
            0,
            "not_proven",
            "could not check everything",
        ),
    ] {
        let runner = Runner::new("ruff");
        let file = runner.project().join("a.py");
        fs::write(&file, "import os\n").unwrap();
        ruff(&runner, &sarif("error"), 1).is("failing", "a.py:1:8");
        if delete {
            fs::remove_file(&file).unwrap();
        }
        ruff(&runner, report, code).is(verdict, text);
    }

    // An error that names no file, or one that is not there, proves nothing.
    for report in [
        sarif("error").replace("a.py", "generated/b.py"),
        sarif("error").replace("artifactLocation", "logicalLocation"),
    ] {
        let runner = Runner::new("ruff");
        ruff(&runner, &report, 1).is("failing", "exit 1");
        ruff(&runner, clean, 0).is("not_proven", "could not be located");
    }
}

/// A report the recipe generated itself can prove a fix, and only then.
#[test]
fn a_generated_report_proves_a_fix_only_when_the_test_passed() {
    let deno = |summary: &str| format!("running 2 tests from ./a_test.ts\n\n{summary}\n");
    let broken = junit("./a_test.ts", &[("adds", "failed"), ("muls", "passed")]);
    let ok = deno("ok | 2 passed | 0 failed (9ms)");
    let cases: &[(&str, Cases<'_>, &str, i32, &str, &str)] = &[
        (
            "fixed",
            &[("adds", "passed"), ("muls", "passed")],
            &ok,
            0,
            "fixed",
            "fixed: a_test.ts > adds",
        ),
        (
            "deleted",
            &[("muls", "passed")],
            &ok,
            0,
            "not_proven",
            "shrank",
        ),
        (
            "renamed",
            &[("sums", "passed"), ("muls", "passed")],
            &ok,
            0,
            "not_proven",
            "did not run again",
        ),
        (
            "skipped",
            &[("adds", "skipped"), ("muls", "passed")],
            &ok,
            0,
            "not_proven",
            "NOT PROVEN",
        ),
        (
            "retried",
            &[("adds", "passed"), ("muls", "passed")],
            &deno("ok | 2 passed | 0 failed | 1 flaky (9ms)"),
            0,
            "not_proven",
            "retried",
        ),
        (
            "no summary",
            &[("adds", "passed"), ("muls", "passed")],
            "",
            0,
            "not_proven",
            "no summary",
        ),
        (
            "crashed",
            &[("adds", "passed"), ("muls", "passed")],
            &ok,
            1,
            "failing",
            "exit 1",
        ),
    ];
    for (name, now, stdout, code, verdict, text) in cases {
        let runner = Runner::new("deno");
        runner
            .recipe(
                &["deno-test"],
                &["test"],
                &broken,
                &deno("FAILED | 1 passed | 1 failed (9ms)"),
                1,
            )
            .is("failing", "a_test.ts > adds");
        let receipt = runner.recipe(
            &["deno-test"],
            &["test"],
            &junit("./a_test.ts", now),
            stdout,
            *code,
        );
        assert_eq!(receipt.verdict, *verdict, "{name}: {}", receipt.text);
        receipt.is(verdict, text);
    }

    // A report cut off after the last case it needs.
    let runner = Runner::new("deno");
    runner.recipe(&["deno-test"], &["test"], &broken, "", 1);
    let fixed = junit("./a_test.ts", &[("adds", "passed"), ("muls", "passed")]);
    let cut = fixed.replace("    </testsuite>\n</testsuites>\n", "");
    runner
        .recipe(&["deno-test"], &["test"], &cut, &ok, 0)
        .is("not_proven", "cut off");

    // An observed file has no command behind it, so it proves nothing.
    let observed = Runner::new("deno");
    let file = observed.project().join("report.xml");
    for (report, verdict) in [(&broken, "failing"), (&fixed, "not_proven")] {
        fs::write(&file, report).unwrap();
        observed.prog(&[
            "observe",
            "--file",
            file.to_str().unwrap(),
            "--mime",
            "application/junit+xml",
            "--selection-scope",
            "suite",
            "--selection-exhaustive",
        ]);
        observed.receipt().is(verdict, "report.xml");
    }
}

/// Bun writes one case per attempt, and an expected failure as a pass.
#[test]
fn a_bun_report_proves_a_fix_with_its_test_files() {
    let source = "import { test } from 'bun:test'; test('adds', f); test('muls', f);\n";
    let passed: Cases<'_> = &[("adds", "passed"), ("muls", "passed")];
    let retried: Cases<'_> = &[("adds", "failed"), ("adds", "passed"), ("muls", "passed")];
    for (source, now, verdict, text) in [
        (Some(source), passed, "fixed", "fixed: a.test.ts > d > adds"),
        (Some(source), retried, "not_proven", "adds (flaky)"),
        (
            Some("test.failing('adds', f)"),
            passed,
            "not_proven",
            "adds (xfailed)",
        ),
        (
            Some("test.failing('other', f)"),
            passed,
            "fixed",
            "fixed: a.test.ts > d > adds",
        ),
        (
            Some("test.failing.each(rows)('adds', f)"),
            passed,
            "not_proven",
            "NOT PROVEN",
        ),
        (None, passed, "not_proven", "NOT PROVEN"),
    ] {
        let runner = Runner::new("bun");
        if let Some(source) = source {
            fs::write(runner.project().join("a.test.ts"), source).unwrap();
        }
        let broken = bun_junit(&[("adds", "failed"), ("muls", "passed")]);
        runner.recipe(&["bun-test"], &["test"], &broken, "", 1);
        runner
            .recipe(&["bun-test"], &["test"], &bun_junit(now), "", 0)
            .is(verdict, text);
    }
}

/// Defect 12: a truncated capture claimed that the full output was kept.
#[test]
fn a_receipt_says_when_output_was_cut() {
    let runner = Runner::new("pytest");
    let long = "x\n".repeat(400);
    let kept = runner.run(&[], &long, "", 0);
    kept.is("clean", "full output kept (400 lines)");
    let program = runner.program().to_string();
    runner.prog(&["run", "--max-stdout-bytes", "100", "--", &program]);
    let cut = runner.receipt();
    assert!(!cut.text.contains("full output"), "{}", cut.text);
    cut.is("clean", "output cut off, 50 lines kept");
}

/// A recipe without a command asks the tool to name its tests, so its own
/// rerun can prove the fix.
#[test]
fn default_recipe_commands_can_prove_a_fix() {
    for (recipe, tool, failing, passing) in [
        (
            "pytest",
            "pytest",
            "t.py::test_a FAILED [ 50%]\nt.py::test_b PASSED [100%]\n==== 1 failed, 1 passed in 0.01s ====\n",
            "t.py::test_a PASSED [ 50%]\nt.py::test_b PASSED [100%]\n==== 2 passed in 0.01s ====\n",
        ),
        (
            "go-test",
            "go",
            "=== RUN   TestA\n--- FAIL: TestA (0.00s)\n=== RUN   TestB\n--- PASS: TestB (0.00s)\nFAIL\nFAIL\texample.com/m\t0.1s\nFAIL\n",
            "=== RUN   TestA\n--- PASS: TestA (0.00s)\n=== RUN   TestB\n--- PASS: TestB (0.00s)\nPASS\nok  \texample.com/m\t0.1s\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let output = dir.path().join("output");
        let script = bin.join(tool);
        // Without `-v`, a real runner names nothing.
        fs::write(
            &script,
            format!(
                "#!/bin/sh\ncase \" $* \" in *' -v '*) ;; *) echo quiet; exit 0;; esac\ncat '{0}'\n! grep -q FAIL '{0}'\n",
                output.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let store = dir.path().to_str().unwrap();
        for text in [failing, passing] {
            fs::write(&output, text).unwrap();
            let run =
                support::prog_with_env(&["--dir", store, "recipe", recipe], &[("PATH", &path)]);
            assert!(run.status.success(), "{}", support::stdout(&run));
        }
        let receipt = support::prog(&["--dir", store, "receipt"]);
        let receipt: serde_json::Value = serde_json::from_slice(&receipt.stdout).unwrap();
        assert_eq!(receipt["receipts"][0]["verdict"], "fixed", "{receipt:#}");
    }
}

/// A report that lost its last suite names the fixed test and hides the rest.
#[test]
fn a_report_cut_off_between_two_suites_never_proves_a_fix() {
    let bun = Runner::new("bun");
    let source = "test('adds', f); test('muls', f);";
    fs::write(bun.project().join("a.test.ts"), source).unwrap();
    bun.recipe(
        &["bun-test"],
        &["test"],
        &bun_junit(&[("adds", "failed"), ("muls", "passed")]),
        "",
        1,
    )
    .is("failing", "a.test.ts > d > adds");
    let passing = bun_junit(&[("adds", "passed"), ("muls", "passed")]);
    let cut = passing
        .strip_suffix("</testsuites>\n")
        .expect("the fixture ends with its root element");
    bun.recipe(&["bun-test"], &["test"], cut, "", 0)
        .is("not_proven", "ends before");
}

/// A JUnit file that is cut off, or that states totals it does not list, may
/// be missing the failure: its passes are not a clean run.
#[test]
fn a_junit_file_that_is_missing_results_is_never_clean() {
    let suite = |attributes: &str, cases: &str| {
        format!("<testsuites {attributes}><testsuite name=\"s\" {attributes}>{cases}")
    };
    let adds = r#"<testcase name="adds" classname="c"/>"#;
    let end = "</testsuite></testsuites>\n";
    let two = r#"tests="2" failures="1""#;
    let flaky = r#"<testcase name="muls" classname="c"><flakyFailure message="x"/></testcase>"#;
    for (report, verdict, text) in [
        (
            suite(r#"tests="1" failures="0""#, adds) + end,
            "clean",
            "1 passed, 0 failed",
        ),
        (
            suite(r#"tests="2" failures="0""#, &format!("{adds}{flaky}")) + end,
            "clean",
            "2 passed, 0 failed",
        ),
        // Cut off between two cases, inside one, and before the end tags.
        (suite(two, adds), "not_proven", "ends before"),
        (
            suite(two, &format!("{adds}<testcase name=\"muls\"><fail")),
            "not_proven",
            "ends before",
        ),
        (
            suite(r#"tests="1" failures="0""#, adds),
            "not_proven",
            "ends before",
        ),
        // Complete markup that lists fewer tests or failures than it states.
        (
            suite(r#"tests="2" failures="0""#, adds) + end,
            "not_proven",
            "declares 2 tests but lists 1",
        ),
        (
            suite(r#"tests="1" failures="1""#, adds) + end,
            "not_proven",
            "declares 1 failing tests but lists 0",
        ),
        // A listed failure stays the answer.
        (
            suite(two, &format!("{adds}<testcase name=\"muls\"><failure/>")),
            "failing",
            "muls",
        ),
    ] {
        let observed = Runner::new("pytest");
        let file = observed.project().join("report.xml");
        fs::write(&file, &report).unwrap();
        observed.prog(&[
            "observe",
            "--file",
            file.to_str().unwrap(),
            "--mime",
            "application/junit+xml",
        ]);
        observed.receipt().is(verdict, text);
    }
}

/// A report recipe whose totals do not match cannot prove a fix either, even
/// when its markup is complete and the command succeeded.
#[test]
fn a_report_recipe_with_wrong_totals_is_not_proof() {
    let runner = Runner::new("deno");
    let broken = junit("./a_test.ts", &[("adds", "failed"), ("muls", "passed")]);
    let fixed = junit("./a_test.ts", &[("adds", "passed"), ("muls", "passed")]);
    let ok = "ok | 2 passed | 0 failed (1ms)\n";
    let wrong = fixed.replacen("<testsuites", "<testsuites tests=\"3\" failures=\"0\"", 1);
    assert_ne!(wrong, fixed);
    runner.recipe(&["deno-test"], &["test"], &broken, "", 1);
    runner
        .recipe(&["deno-test"], &["test"], &wrong, ok, 0)
        .is("not_proven", "declares 3 tests but lists 2");
    runner
        .recipe(&["deno-test"], &["test"], &fixed, ok, 0)
        .is("fixed", "adds");
}

/// A failure outside every test case, tags with a namespace prefix, and
/// entities prog does not expand: none of them hides a failure.
#[test]
fn a_junit_file_with_unusual_markup_is_never_clean_by_mistake() {
    let entities = r#"<!DOCTYPE t [<!ENTITY bad "<testcase name='t'><failure/></testcase>">]>"#;
    let long = format!("<!DOCTYPE t [<!-- {} -->]>", "x".repeat(8_000));
    let ok = r#"<testsuite name="a"><testcase name="u"/></testsuite>"#;
    let failed = r#"<testsuite name="a"><testcase name="t"><failure/></testcase></testsuite>"#;
    let with =
        |inner: &str| format!(r#"<testsuite name="a"><testcase name="u"/>{inner}</testsuite>"#);
    let prefixed = |report: &str| {
        let report = report.replace("</", "</j:").replace('<', "<j:");
        report
            .replace("<j:/j:", "</j:")
            .replacen(" name", " xmlns:j=\"x\" name", 1)
    };
    for (report, verdict, text) in [
        (
            with(r#"<error message="setup died">x</error>"#),
            "not_proven",
            "outside its test cases",
        ),
        (with("<failure/>"), "not_proven", "outside its test cases"),
        (
            format!("<testsuites><error/>{ok}</testsuites>"),
            "not_proven",
            "outside its test cases",
        ),
        (with("<system-err>error</system-err>"), "clean", "1 passed"),
        (prefixed(failed), "failing", "0 passed, 1 failed"),
        (prefixed(ok), "clean", "1 passed, 0 failed"),
        (
            format!("<?xml version=\"1.0\"?>{}", prefixed(failed)),
            "failing",
            "1 failed",
        ),
        (format!("{entities}{ok}"), "not_proven", "entities"),
        (
            format!("{entities}{}", with("&bad;")),
            "not_proven",
            "entities",
        ),
        (format!("{entities}{failed}"), "failing", "1 failed"),
        (format!("{long}{failed}"), "failing", "1 failed"),
        (format!("<!DOCTYPE testsuite>{ok}"), "clean", "1 passed"),
        // Totals without `tests`, at any level.
        (
            ok.replacen(" name", " failures=\"3\" name", 1),
            "not_proven",
            "declares 3 failing tests but lists 0",
        ),
        (
            format!(
                "<testsuites tests=\"1\">{}</testsuites>",
                ok.replacen(" name", " errors=\"1\" name", 1)
            ),
            "not_proven",
            "declares 1 failing tests but lists 0",
        ),
        (
            format!("<testsuites tests=\"1\">{ok}<testsuite name=\"b\" tests=\"2\"/></testsuites>"),
            "not_proven",
            "declares 2 tests but lists 0",
        ),
        // A failure or a test below a child of the case.
        (
            with(r#"<testcase name="t"><x><failure message="boom"/></x></testcase>"#),
            "not_proven",
            "a result prog does not understand",
        ),
        (
            with(r#"<testcase name="t"><testcase name="v" status="failed"/></testcase>"#),
            "not_proven",
            "a result prog does not understand",
        ),
        (
            with(r#"<testcase name="t"><x><failure/></x><failure/></testcase>"#),
            "failing",
            "1 failed",
        ),
        (
            with(r#"<testcase name="t" status="crashed"/><testcase name="v" status="failed"/>"#),
            "failing",
            "1 failed",
        ),
    ]
    .into_iter()
    .chain(
        [
            r#"status="crashed""#,
            r#"status="timedout""#,
            r#"status="Timed Out""#,
            r#"status="aborted""#,
            r#"status="errored""#,
            r#"status="run" result="broken""#,
            r#"success="false""#,
        ]
        .map(|status| {
            (
                with(&format!(r#"<testcase name="t" {status}/>"#)),
                "not_proven",
                "a result prog does not understand",
            )
        }),
    )
    .chain(
        [
            r#"status="run""#,
            r#"status="run" result="completed""#,
            r#"status="PASSED""#,
            r#"result="Success""#,
            r#"status="ok""#,
            r#"success="True""#,
            r#"status="notrun""#,
            r#"status="not_run""#,
            r#"status="pending""#,
        ]
        .map(|status| {
            (
                with(&format!(r#"<testcase name="t" {status}/>"#)),
                "clean",
                "0 failed",
            )
        }),
    ) {
        let observed = Runner::new("pytest");
        let file = observed.project().join("report.xml");
        fs::write(&file, &report).unwrap();
        observed.prog(&["observe", "--file", file.to_str().unwrap()]);
        let receipt = observed.receipt();
        assert_eq!(receipt.verdict, verdict, "{report}: {}", receipt.text);
        receipt.is(verdict, text);
    }
}

/// Node counts the direct children of a suite, other tools every case below
/// it. A parent test that fails by itself is only in Node's closing comments.
#[test]
fn a_nested_node_report_is_judged_by_nodes_own_counts() {
    let suite = |name: &str, tests: u64, failures: u64, inner: &str| {
        format!(
            "<testsuite name=\"{name}\" errors=\"0\" tests=\"{tests}\" failures=\"{failures}\" skipped=\"0\">{inner}</testsuite>"
        )
    };
    let case = |name: &str| format!("<testcase name=\"{name}\" classname=\"test\"/>");
    let failed = "<testcase name=\"b\"><failure type=\"testCodeFailure\"/></testcase>";
    let report = |suites: &str, fail: u64| {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<testsuites>{suites}<!-- tests 5 --><!-- pass 5 --><!-- fail {fail} --><!-- cancelled 0 --></testsuites>\n"
        )
    };
    let inner = suite("inner", 2, 0, &(case("b") + &case("c")));
    let red = suite("inner", 2, 1, &(failed.to_string() + &case("c")));
    for (report, verdict, text) in [
        (
            report(&suite("outer", 2, 0, &(case("a") + &inner)), 0),
            "clean",
            "3 passed, 0 failed",
        ),
        // Every case below, as Bun counts.
        (
            report(&suite("outer", 3, 0, &(case("a") + &inner)), 0),
            "clean",
            "3 passed, 0 failed",
        ),
        (
            report(&suite("outer", 4, 0, &(case("a") + &inner)), 0),
            "not_proven",
            "declares 4 tests but lists 3",
        ),
        (
            report(&suite("outer", 2, 1, &(case("a") + &inner)), 0),
            "not_proven",
            "declares 1 failing tests but lists 0",
        ),
        // The outer suite agrees with its children, the inner one does not.
        (
            report(
                &suite(
                    "outer",
                    2,
                    0,
                    &(case("a") + &suite("inner", 2, 0, &case("b"))),
                ),
                0,
            ),
            "not_proven",
            "declares 2 tests but lists 1",
        ),
        // An empty suite without totals may have lost its tests.
        (
            report(
                &suite("outer", 2, 0, &(case("a") + "<testsuite name=\"b\"/>")),
                0,
            ),
            "not_proven",
            "declares 2 tests but lists 1",
        ),
        (
            report(&suite("outer", 2, 1, &(case("a") + &red)), 1),
            "failing",
            "2 passed, 1 failed",
        ),
        // `test('parent', async (t) => { await t.test('s'); throw … })`
        (
            report(&suite("parent", 1, 0, &case("s")), 1),
            "not_proven",
            "counts 1 failed tests that it does not list",
        ),
    ] {
        let observed = Runner::new("node");
        let file = observed.project().join("report.xml");
        fs::write(&file, &report).unwrap();
        observed.prog(&["observe", "--file", file.to_str().unwrap()]);
        let receipt = observed.receipt();
        assert_eq!(receipt.verdict, verdict, "{report}: {}", receipt.text);
        receipt.is(verdict, text);
    }
}

/// A SARIF result may leave its level to the rule it names, by id or index.
#[test]
fn a_sarif_error_whose_level_is_set_on_the_rule_is_an_error() {
    let rule = |id: &str, level: &str| serde_json::json!({"id": id, "defaultConfiguration": {"level": level}});
    let sarif = |result: serde_json::Value| {
        let mut result = result;
        result["message"] = serde_json::json!({"text": "boom"});
        result["locations"] = serde_json::json!([{"physicalLocation": {
            "artifactLocation": {"uri": "a.py"}, "region": {"startLine": 3}}}]);
        serde_json::json!({"version": "2.1.0", "runs": [{
            "tool": {
                "driver": {"name": "semgrep", "rules": [rule("warns", "warning"), rule("fails", "error"), {"id": "plain"}]},
                "extensions": [{"name": "extra", "guid": "g-1", "rules": [rule("more", "error")]}],
            },
            "results": [result],
        }]})
        .to_string()
    };
    for (result, verdict) in [
        (serde_json::json!({"ruleId": "fails"}), "failing"),
        (serde_json::json!({"ruleId": "fails/sub"}), "failing"),
        (serde_json::json!({"rule": {"id": "fails"}}), "failing"),
        (serde_json::json!({"ruleIndex": 1}), "failing"),
        (
            serde_json::json!({"ruleId": "x", "ruleIndex": 1}),
            "failing",
        ),
        (serde_json::json!({"rule": {"index": 1}}), "failing"),
        (serde_json::json!({"ruleId": "more"}), "failing"),
        (
            serde_json::json!({"rule": {"index": 0, "toolComponent": {"index": 0}}}),
            "failing",
        ),
        (
            serde_json::json!({"rule": {"index": 0, "toolComponent": {"name": "extra"}}}),
            "failing",
        ),
        (
            serde_json::json!({"rule": {"index": 0, "toolComponent": {"guid": "g-1"}}}),
            "failing",
        ),
        (
            serde_json::json!({"ruleId": "warns", "level": "error"}),
            "failing",
        ),
        (
            serde_json::json!({"ruleId": "fails", "level": "warning"}),
            "clean",
        ),
        (
            serde_json::json!({"ruleId": "fails", "kind": "pass"}),
            "clean",
        ),
        (
            serde_json::json!({"ruleId": "fails", "suppressions": [{"kind": "inSource"}]}),
            "clean",
        ),
        (
            serde_json::json!({"ruleId": "fails", "suppressions": [{"kind": "external", "status": "rejected"}]}),
            "failing",
        ),
        (serde_json::json!({"ruleId": "warns"}), "clean"),
        (serde_json::json!({"ruleId": "plain"}), "clean"),
        (serde_json::json!({"ruleIndex": -1}), "clean"),
        (serde_json::json!({"ruleIndex": 99}), "clean"),
        (serde_json::json!({}), "clean"),
    ] {
        let observed = Runner::new("semgrep");
        let file = observed.project().join("report.sarif");
        fs::write(&file, sarif(result.clone())).unwrap();
        let output = observed.prog(&["observe", "--file", file.to_str().unwrap()]);
        let receipt = observed.receipt();
        assert_eq!(receipt.verdict, verdict, "{result}: {}", receipt.text);
        let mut findings = output["findings"].as_array().into_iter().flatten();
        let error = findings.any(|finding| finding["severity"] == "error");
        assert_eq!(error, verdict == "failing", "{result}: {output:#}");
        if error {
            receipt.is("failing", "a.py:3: error");
        }
    }
}

/// Two tests may share every name a report gives them. Deleting the failing
/// one leaves its twin, which proves nothing.
#[test]
fn a_same_named_case_never_stands_in_for_the_failing_one() {
    let failing: Cases<'_> = &[("adds", "passed"), ("adds", "failed"), ("muls", "passed")];
    let deno_ok = "ok | 3 passed | 0 failed (9ms)\n";
    for (now, verdict, text) in [
        (
            &[("adds", "passed"), ("muls", "passed")][..],
            "not_proven",
            "the test population shrank",
        ),
        // Another new test hides the smaller count.
        (
            &[("adds", "passed"), ("muls", "passed"), ("subs", "passed")],
            "not_proven",
            "baseline-failing tests did not run again",
        ),
        (
            &[("adds", "passed"), ("adds", "passed"), ("muls", "passed")],
            "fixed",
            "adds [2 tests with this title]",
        ),
        (
            &[("adds", "passed"), ("adds", "skipped"), ("muls", "passed")],
            "not_proven",
            "NOT PROVEN",
        ),
    ] {
        let bun = Runner::new("bun");
        let source = "test('adds', f); test('adds', g); test('muls', f); test('subs', f);";
        fs::write(bun.project().join("a.test.ts"), source).unwrap();
        bun.recipe(&["bun-test"], &["test"], &bun_junit(failing), "", 1)
            .is(
                "failing",
                "2 passed, 1 failed: a.test.ts > d > adds [2 tests with this title]",
            );
        bun.recipe(&["bun-test"], &["test"], &bun_junit(now), "", 0)
            .is(verdict, text);

        let deno = Runner::new("deno");
        let report = |cases| junit("./a_test.ts", cases);
        deno.recipe(&["deno-test"], &["test"], &report(failing), "", 1);
        deno.recipe(&["deno-test"], &["test"], &report(now), deno_ok, 0)
            .is(verdict, text);
    }

    // Both failed, and both pass now.
    let bun = Runner::new("bun");
    fs::write(bun.project().join("a.test.ts"), "test('adds', f);").unwrap();
    for (status, code, verdict, text) in [
        ("failed", 1, "failing", "0 passed, 2 failed"),
        ("passed", 0, "fixed", "2 passed, 0 failed"),
    ] {
        let report = bun_junit(&[("adds", status), ("adds", status)]);
        bun.recipe(&["bun-test"], &["test"], &report, "", code)
            .is(verdict, text);
    }
}

/// Playwright names the project only in the suite's `hostname`.
#[test]
fn a_playwright_project_never_stands_in_for_another() {
    let report = |projects: &[(&str, &str)]| {
        let mut out = String::from("<testsuites id=\"\" name=\"\">\n");
        for (project, status) in projects {
            let (failures, failure) = match *status {
                "failed" => (
                    1,
                    "<failure message=\"boom\" type=\"FAILURE\">boom</failure>",
                ),
                _ => (0, ""),
            };
            out.push_str(&format!(
                "<testsuite name=\"a.spec.ts\" hostname=\"{project}\" tests=\"1\" failures=\"{failures}\">\n<testcase name=\"buys\" classname=\"a.spec.ts\" time=\"0.2\">{failure}</testcase>\n</testsuite>\n"
            ));
        }
        out + "</testsuites>\n"
    };
    for (now, verdict, text) in [
        (
            &[("firefox", "passed")][..],
            "not_proven",
            "the test population shrank",
        ),
        (
            &[("firefox", "passed"), ("webkit", "passed")],
            "not_proven",
            "baseline-failing tests did not run again",
        ),
        (
            &[("chromium", "passed"), ("firefox", "passed")],
            "fixed",
            "fixed: [chromium] a.spec.ts > buys",
        ),
    ] {
        let playwright = Runner::new("playwright");
        let before = report(&[("chromium", "failed"), ("firefox", "passed")]);
        playwright
            .recipe(
                &["playwright"],
                &["test"],
                &before,
                "  1 failed\n  1 passed (1.2s)\n",
                1,
            )
            .is("failing", "1 passed, 1 failed: [chromium] a.spec.ts > buys");
        playwright
            .recipe(
                &["playwright"],
                &["test"],
                &report(now),
                "  2 passed (1.2s)\n",
                0,
            )
            .is(verdict, text);
    }
}
