//! Verdicts must hold for the test that failed, not for one that looks like
//! it: same-named tests of two crates, ids with spaces, inverted or retried
//! passes, printed result lines, and failures that went missing.
//!
//! Each case replays what a real runner printed (cargo 1.98 and 1.100, pytest
//! 9.1, Go 1.27, Jest 30, Vitest 5, Node 26) through one captured command.

use std::fs;

use serde_json::Value;

mod support;

use support::replay::{Runner, libtest, pytest_v, starts};

/// Defect 1: crate `a`'s `tests::it_works` failed and was deleted; crate
/// `b`'s test of the same name passing proves nothing about it.
#[test]
fn a_same_named_test_in_another_crate_never_proves_a_fix() {
    let lib_a = starts("a", "unittests src/lib.rs", "aaaa1111aaaa1111");
    let lib_b = starts("b", "unittests src/lib.rs", "bbbb2222bbbb2222");
    let failed = libtest(&[("tests::it_works", "FAILED")]);
    let passed = libtest(&[("tests::it_works", "ok")]);
    let hint = "error: test failed, to rerun pass `-p a --lib`\n";

    // Default fail-fast: crate b never ran in the failing run.
    let cargo = Runner::new("cargo");
    let first = cargo.run(&["test"], &failed, &format!("{lib_a}{hint}"), 101);
    first.is("failing", "1 failed: a tests::it_works");
    let deleted = format!("{}{passed}", libtest(&[]));
    cargo
        .run(&["test"], &deleted, &format!("{lib_a}{lib_b}"), 0)
        .is("not_proven", "a tests::it_works (missing)");

    let cargo = Runner::new("cargo");
    cargo.run(&["test"], &failed, &format!("{lib_a}{hint}"), 101);
    cargo
        .run(
            &["test"],
            &format!("{passed}{passed}"),
            &format!("{lib_a}{lib_b}"),
            0,
        )
        .is("fixed", "fixed: a tests::it_works");
}

/// The same for `tests/it.rs` of two packages. Cargo before 1.100 tells them
/// apart only by build hash.
#[test]
fn a_same_named_integration_test_of_another_package_never_proves_a_fix() {
    let old = |hash: &str| format!("     Running tests/it.rs (target/debug/deps/it-{hash})\n");
    let (x, y) = ("c95c9318fb9349a4", "a5adb72c83a7c28e");
    let failed = libtest(&[("n", "FAILED")]);
    let passed = libtest(&[("n", "ok")]);
    let in_workspace = "error: test failed, to rerun pass `-p x --test it`\n";
    for (start_x, start_y) in [
        (old(x), old(y)),
        (starts("x", "tests/it.rs", x), starts("y", "tests/it.rs", y)),
    ] {
        let cargo = Runner::new("cargo");
        cargo.run(&["test"], &failed, &format!("{start_x}{in_workspace}"), 101);
        cargo
            .run(&["test"], &passed, &start_y, 0)
            .is("not_proven", "did not run again");
        cargo
            .run(
                &["test"],
                &format!("{passed}{passed}"),
                &format!("{start_x}{start_y}"),
                0,
            )
            .is("fixed", "tests/it.rs n");
    }
    // One package: adding a dependency changes the hash, not the binary.
    let cargo = Runner::new("cargo");
    let alone = "error: test failed, to rerun pass `--test it`\n";
    cargo.run(&["test"], &failed, &format!("{}{alone}", old(x)), 101);
    cargo
        .run(&["test"], &passed, &old(y), 0)
        .is("fixed", "fixed: tests/it.rs n");
}

/// Defect 2: `process::exit(0)` inside a test ends the binary with exit 0
/// and no `test result:`; Cargo then reports success.
#[test]
fn an_unfinished_test_binary_never_proves_anything() {
    let cargo = Runner::new("cargo");
    let lib = starts("a", "unittests src/lib.rs", "aaaa1111aaaa1111");
    let it = starts("a", "tests/it.rs", "bbbb2222bbbb2222");
    let ok = libtest(&[("n", "ok")]);
    cargo.run(
        &["test"],
        "",
        "error[E0425]: cannot find value `x` in this scope\n --> src/lib.rs:3:5\n\nerror: could not compile `a` (lib test) due to 1 previous error\n",
        101,
    );
    let envelope = cargo.capture(
        &["test"],
        &format!("\nrunning 2 tests\n{ok}"),
        &format!("{lib}{it}"),
        0,
    );
    let warnings = envelope["warnings"].to_string();
    assert!(warnings.contains("never finished"), "{warnings}");
    cargo
        .receipt()
        .is("not_proven", "unittests src/lib.rs did not finish");

    // Without any earlier failure the run still lost tests.
    let cargo = Runner::new("cargo");
    cargo
        .run(
            &["test"],
            &format!("\nrunning 2 tests\n{ok}"),
            &format!("{lib}{it}"),
            0,
        )
        .is("not_proven", "unittests src/lib.rs did not finish");

    // A binary with its own harness reports nothing prog can read.
    let cargo = Runner::new("cargo");
    let failed = libtest(&[("n", "FAILED")]);
    let hint = "error: test failed, to rerun pass `--test it`\n";
    cargo.run(&["test"], &failed, &format!("{it}{hint}"), 101);
    let custom = starts("a", "tests/custom.rs", "cccc3333cccc3333");
    cargo
        .run(
            &["test"],
            &format!("custom ok\n{ok}"),
            &format!("{custom}{it}"),
            0,
        )
        .is("not_proven", "NOT PROVEN");
}

/// Edition 2024 prints several doctest reports per crate; they are not
/// unfinished or unknown binaries.
#[test]
fn merged_doctest_reports_still_prove_a_fix() {
    let lib = starts("a", "unittests src/lib.rs", "aaaa1111aaaa1111");
    let docs = "   Doc-tests a\n   Doc-tests b\n";
    let marker = "all doctests ran in 0.53s; merged doctests compilation took 0.15s\n";
    let doc = |krate: &str, status: &str| {
        let one = format!("{krate}/src/lib.rs - add (line 1)");
        let two = format!("{krate}/src/lib.rs - sub (line 9)");
        format!(
            "{}{}{marker}",
            libtest(&[(&one, status)]),
            libtest(&[(&two, "ok")])
        )
    };
    let unit = libtest(&[("tests::it_works", "ok")]);
    let cargo = Runner::new("cargo");
    let args = ["test", "--no-fail-fast"];
    cargo.run(
        &args,
        &format!("{unit}{}{}", doc("a", "FAILED"), doc("b", "ok")),
        &format!("{lib}{docs}error: doctest failed, to rerun pass `-p a --doc`\n"),
        101,
    );
    cargo
        .run(
            &args,
            &format!("{unit}{}{}", doc("a", "ok"), doc("b", "ok")),
            &format!("{lib}{docs}"),
            0,
        )
        .is("fixed", "fixed: a/src/lib.rs - add (line 1)");
}

/// `#[should_panic]` turns the failure into the expected outcome.
#[test]
fn a_test_that_now_expects_the_panic_is_not_fixed() {
    let lib = starts("a", "unittests src/lib.rs", "aaaa1111aaaa1111");
    let hint = "error: test failed, to rerun pass `--lib`\n";
    let cargo = Runner::new("cargo");
    cargo.run(
        &["test"],
        &libtest(&[("tests::adds", "FAILED")]),
        &format!("{lib}{hint}"),
        101,
    );
    cargo
        .run(
            &["test"],
            &libtest(&[("tests::adds - should panic", "ok")]),
            &lib,
            0,
        )
        .is("not_proven", "a tests::adds (missing)");
    // A should_panic test that did not panic is fixed by panicking again.
    let cargo = Runner::new("cargo");
    cargo.run(
        &["test"],
        &libtest(&[("tests::adds - should panic", "FAILED")]),
        &format!("{lib}{hint}"),
        101,
    );
    cargo
        .run(
            &["test"],
            &libtest(&[("tests::adds - should panic", "ok")]),
            &lib,
            0,
        )
        .is("fixed", "fixed: a tests::adds - should panic");
}

/// Defect 9: with `--nocapture` a test's own output shares stdout with the
/// results, and extra lines in any run break the report's own count.
#[test]
fn printed_cargo_result_lines_never_prove_a_fix() {
    let lib = starts("a", "unittests src/lib.rs", "aaaa1111aaaa1111");
    let hint = "error: test failed, to rerun pass `--lib`\n";
    let failed = libtest(&[("tests::adds", "FAILED"), ("tests::muls", "ok")]);
    // `adds` was deleted and `divs` added; `muls` prints a result for `adds`.
    let fake = "\nrunning 2 tests\ntest tests::adds ... ok\ntest tests::muls ... ok\ntest tests::divs ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
    for args in [&["test"][..], &["test", "--", "--nocapture"]] {
        let cargo = Runner::new("cargo");
        cargo.run(args, &failed, &format!("{lib}{hint}"), 101);
        let receipt = cargo.run(args, fake, &lib, 0);
        receipt.is("not_proven", "NOT PROVEN");
    }
    // `--show-output` prints after the results, in a section of its own.
    let shown = "\nrunning 2 tests\ntest tests::adds ... ok\ntest tests::muls ... ok\n\nsuccesses:\n\n---- tests::muls stdout ----\ntest tests::other ... ok\n\n\nsuccesses:\n    tests::adds\n    tests::muls\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
    let args = ["test", "--", "--show-output"];
    let cargo = Runner::new("cargo");
    cargo.run(&args, &failed, &format!("{lib}{hint}"), 101);
    cargo.run(&args, shown, &lib, 0).is("fixed", "2 passed");
}

/// Defect 3: ids were cut at the first space, so every string parameter that
/// starts with the same word was one test.
#[test]
fn a_parametrized_test_with_another_value_never_proves_a_fix() {
    let failing = pytest_v(
        &[
            "tests/test_a.py::test_p[hello world] FAILED",
            "tests/test_a.py::test_p[x - y] PASSED",
        ],
        "1 failed, 1 passed",
    );
    let after = |first: &str| {
        pytest_v(
            &[
                &format!("tests/test_a.py::test_p[{first}] PASSED"),
                "tests/test_a.py::test_p[x - y] PASSED",
            ],
            "2 passed",
        )
    };
    let pytest = Runner::new("pytest");
    pytest
        .run(&["-v"], &failing, "", 1)
        .is("failing", "1 failed: tests/test_a.py::test_p[hello world]");
    pytest.run(&["-v"], &after("hello there"), "", 0).is(
        "not_proven",
        "did not run again in the subject: tests/test_a.py::test_p[hello world]",
    );
    let pytest = Runner::new("pytest");
    pytest.run(&["-v"], &failing, "", 1);
    pytest
        .run(&["-v"], &after("hello world"), "", 0)
        .is("fixed", "fixed: tests/test_a.py::test_p[hello world]");
}

/// Defect 5: a pass that needed a retry is a flaky test, not a fix.
#[test]
fn a_pytest_pass_after_a_rerun_never_proves_a_fix() {
    let pytest = Runner::new("pytest");
    let args = ["-v", "--reruns", "3"];
    pytest.run(
        &args,
        &pytest_v(
            &[
                "tests/test_a.py::test_f RERUN",
                "tests/test_a.py::test_f FAILED",
                "tests/test_a.py::test_g PASSED",
            ],
            "1 failed, 1 passed, 1 rerun",
        ),
        "",
        1,
    );
    pytest
        .run(
            &args,
            &pytest_v(
                &[
                    "tests/test_a.py::test_f RERUN",
                    "tests/test_a.py::test_f PASSED",
                    "tests/test_a.py::test_g PASSED",
                ],
                "2 passed, 1 rerun",
            ),
            "",
            0,
        )
        .is("not_proven", "NOT PROVEN");
    // Without a retry the same command proves the fix.
    pytest
        .run(
            &args,
            &pytest_v(
                &[
                    "tests/test_a.py::test_f PASSED",
                    "tests/test_a.py::test_g PASSED",
                ],
                "2 passed",
            ),
            "",
            0,
        )
        .is("fixed", "fixed: tests/test_a.py::test_f");
}

/// Defect 9: `-s` lets a test write result lines next to pytest's own.
#[test]
fn printed_pytest_result_lines_never_prove_a_fix() {
    let failing = pytest_v(
        &[
            "tests/test_a.py::test_add FAILED",
            "tests/test_a.py::test_mul PASSED",
        ],
        "1 failed, 1 passed",
    );
    // test_add was deleted, test_new added; test_mul prints for test_add.
    let printed = "collecting ... collected 2 items\n\ntests/test_a.py::test_mul tests/test_a.py::test_new PASSED\ntests/test_a.py::test_add PASSED\nPASSED\n\n============================== 2 passed in 0.01s ===============================\n";
    for args in [
        &["-v", "-s"][..],
        &["-vs"],
        &["-v", "--capture=no"],
        &["-v", "--capture", "tee-sys"],
    ] {
        let pytest = Runner::new("pytest");
        pytest.run(args, &failing, "", 1);
        pytest
            .run(args, printed, "", 0)
            .is("not_proven", "NOT PROVEN");
    }
    // Captured output that pytest shows later is not a result.
    let shown = "collecting ... collected 2 items\n\ntests/test_a.py::test_mul PASSED                                          [ 50%]\ntests/test_a.py::test_new PASSED                                          [100%]\n\n==================================== PASSES ====================================\n___________________________________ test_mul ___________________________________\n----------------------------- Captured stdout call -----------------------------\ntests/test_a.py::test_add PASSED\n============================== 2 passed in 0.01s ===============================\n";
    let pytest = Runner::new("pytest");
    pytest.run(&["-v", "-rP"], &failing, "", 1);
    pytest
        .run(&["-v", "-rP"], shown, "", 0)
        .is("not_proven", "test_add (missing)");
}

/// Defect 11: a skip reason or parameter that contains "failed" is not a
/// failure.
#[test]
fn a_green_pytest_run_that_mentions_failed_is_clean() {
    let pytest = Runner::new("pytest");
    let out = pytest_v(
        &[
            "tests/test_a.py::test_p[a failed b] PASSED",
            "tests/test_a.py::test_sk SKIPPED (it failed on CI - see test_p PASSED)",
            "tests/test_a.py::test_xf XFAIL (known FAILED thing)",
            "tests/test_a.py::test_xp XPASS (odd)",
        ],
        "1 passed, 1 skipped, 1 xfailed, 1 xpassed",
    );
    pytest
        .run(&["-v"], &out, "", 0)
        .is("clean", "1 passed, 0 failed");
}

/// pytest-xdist prints the status before the id.
#[test]
fn xdist_result_lines_name_their_tests() {
    let run = |first: &str, id: &str, summary: &str| {
        format!(
            "created: 2/2 workers\n2 workers [2 items]\n\nscheduling tests via LoadScheduling\n\n{id} \ntests/test_a.py::test_b \n[gw0] [ 50%] {first} {id} \n[gw1] [100%] PASSED tests/test_a.py::test_b \n\n============================== {summary} in 0.33s ==============================\n"
        )
    };
    let args = ["-v", "-n2"];
    let id = "tests/test_a.py::test_p[a failed b]";
    let other = "tests/test_a.py::test_p[a failed c]";
    for (subject, verdict, text) in [
        (run("PASSED", id, "2 passed"), "fixed", "fixed: "),
        (
            run("PASSED", other, "2 passed"),
            "not_proven",
            "did not run again",
        ),
        (
            run("SKIPPED", id, "1 passed, 1 skipped"),
            "not_proven",
            "NOT PROVEN",
        ),
        (
            run("XFAIL", id, "1 passed, 1 xfailed"),
            "not_proven",
            "did not run again",
        ),
    ] {
        let pytest = Runner::new("pytest");
        pytest
            .run(&args, &run("FAILED", id, "1 failed, 1 passed"), "", 1)
            .is("failing", id);
        pytest.run(&args, &subject, "", 0).is(verdict, text);
    }
}

/// pytest 9 says `PASSED` for a unittest test whose subtests failed.
#[test]
fn failed_subtests_fail_their_test() {
    let failing = "collecting ... collected 1 item\n\ntests/test_a.py::U::test_u \ntests/test_a.py::U::test_u PASSED                                         [100%]\n\n=================================== FAILURES ===================================\n________________________________ U.test_u (i=1) ________________________________\nE           AssertionError: 1 != 0\n=========================== short test summary info ============================\nSUBFAILED(i=1) tests/test_a.py::U::test_u - AssertionError: 1 != 0\nSUBFAILED(i=2) tests/test_a.py::U::test_u - AssertionError: 2 != 0\n================ 2 failed, 1 passed, 1 subtests passed in 0.13s ================\n";
    let pytest = Runner::new("pytest");
    pytest
        .run(&["-v"], failing, "", 1)
        .is("failing", "tests/test_a.py::U::test_u");
    pytest
        .run(
            &["-v"],
            "collecting ... collected 1 item\n\ntests/test_a.py::U::test_u PASSED                                         [100%]\n\n================ 1 passed, 3 subtests passed in 0.13s ================\n",
            "",
            0,
        )
        .is("fixed", "fixed: tests/test_a.py::U::test_u");
}

/// pytest counts a failed teardown on top of the test's own result, so the
/// fixed run counts one result less for the same tests.
#[test]
fn a_fixed_teardown_error_is_provable_and_a_deleted_test_is_not() {
    let failing = "collecting ... collected 2 items\n\ntests/test_a.py::test_td PASSED                                           [ 50%]\ntests/test_a.py::test_td ERROR                                            [ 50%]\ntests/test_a.py::test_b PASSED                                            [100%]\n\n==================================== ERRORS ====================================\n_________________________ ERROR at teardown of test_td _________________________\nE       RuntimeError: teardown broke\n=========================== short test summary info ============================\nERROR tests/test_a.py::test_td - RuntimeError: teardown broke\n========================= 2 passed, 1 error in 0.05s =========================\n";
    let both = pytest_v(
        &[
            "tests/test_a.py::test_td PASSED",
            "tests/test_a.py::test_b PASSED",
        ],
        "2 passed",
    );
    let deleted = pytest_v(&["tests/test_a.py::test_b PASSED"], "1 passed");
    for (subject, verdict) in [(both, "fixed"), (deleted, "not_proven")] {
        let pytest = Runner::new("pytest");
        pytest
            .run(&["-v"], failing, "", 1)
            .is("failing", "tests/test_a.py::test_td");
        pytest
            .run(&["-v"], &subject, "", 0)
            .is(verdict, "vs previous run");
    }
}

/// Defect 9 for Go: `-v` prints a test's own stdout between `=== RUN` and its
/// result, so a printed result belongs to a test that never started.
#[test]
fn printed_go_result_lines_never_prove_a_fix() {
    let failing = "=== RUN   TestAdd\n    a_test.go:5: got 5\n--- FAIL: TestAdd (0.00s)\n=== RUN   TestMul\n--- PASS: TestMul (0.00s)\nFAIL\nFAIL\tm/a\t0.177s\nFAIL\n";
    // TestAdd was deleted and TestNew added; TestMul prints a result.
    let printed = "=== RUN   TestMul\n--- PASS: TestAdd (0.00s)\n--- PASS: TestMul (0.00s)\n=== RUN   TestNew\n--- PASS: TestNew (0.00s)\nPASS\nok  \tm/a\t0.177s\n";
    // TestAdd is skipped after it printed that it passed.
    let hidden = "=== RUN   TestAdd\n--- PASS: TestAdd (0.00s)\n--- SKIP: TestAdd (0.00s)\n=== RUN   TestMul\n--- PASS: TestMul (0.00s)\nPASS\nok  \tm/a\t0.177s\n";
    let fixed = "=== RUN   TestAdd\n--- PASS: TestAdd (0.00s)\n=== RUN   TestMul\n=== RUN   TestMul/x\n--- PASS: TestMul (0.00s)\n    --- PASS: TestMul/x (0.00s)\nPASS\nok  \tm/a\t0.177s\n";
    let args = ["test", "-v", "./..."];
    for (subject, verdict, text) in [
        (printed, "not_proven", "NOT PROVEN"),
        (hidden, "not_proven", "NOT PROVEN"),
        (fixed, "fixed", "fixed: m/a.TestAdd"),
    ] {
        let go = Runner::new("go");
        go.run(&args, failing, "", 1).is("failing", "m/a.TestAdd");
        go.run(&args, subject, "", 0).is(verdict, text);
    }
}

/// A Jest or Vitest JSON report for `a.test.js` in the runner's project.
fn js_report(runner: &Runner, tests: &[Value]) -> String {
    let count = |status: &str| tests.iter().filter(|test| test["status"] == status).count();
    let project = runner.project().canonicalize().unwrap();
    serde_json::json!({
        "numTotalTests": tests.len(),
        "numPassedTests": count("passed"),
        "numFailedTests": count("failed"),
        "numPendingTests": 0,
        "numTodoTests": 0,
        "success": count("failed") == 0,
        "testResults": [{
            "name": project.join("a.test.js"),
            "status": if count("failed") == 0 { "passed" } else { "failed" },
            "message": "",
            "assertionResults": tests,
        }],
    })
    .to_string()
}

fn js_test(title: &str, status: &str, extra: Value) -> Value {
    let mut test = serde_json::json!({
        "ancestorTitles": [], "title": title, "fullName": title,
        "status": status, "failureMessages": [],
    });
    test.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    test
}

/// Defects 4 and 5 for Jest: `test.failing` passes because the test still
/// fails, and `jest.retryTimes` passes after a failed attempt.
#[test]
fn inverted_and_retried_jest_passes_never_prove_a_fix() {
    let jest = |failing: bool, invocations: u64| serde_json::json!({"failing": failing, "invocations": invocations, "retryReasons": []});
    for (after, verdict, text) in [
        (jest(true, 1), "not_proven", "a.test.js > adds (xfailed)"),
        (jest(false, 2), "not_proven", "NOT PROVEN"),
        (jest(false, 1), "fixed", "fixed: a.test.js > adds"),
    ] {
        let runner = Runner::new("jest");
        let other = js_test("muls", "passed", jest(false, 1));
        let failing = js_report(
            &runner,
            &[js_test("adds", "failed", jest(false, 1)), other.clone()],
        );
        runner
            .run(&["--json"], &failing, "", 1)
            .is("failing", "a.test.js > adds");
        let passing = js_report(&runner, &[js_test("adds", "passed", after), other]);
        runner.run(&["--json"], &passing, "", 0).is(verdict, text);
    }
}

/// The same for Vitest. A retried pass keeps the first attempt's error; an
/// inverted one looks like any other, so the test file decides.
#[test]
fn inverted_and_retried_vitest_passes_never_prove_a_fix() {
    let args = ["run", "--reporter=json", "--outputFile=/dev/stdout"];
    let retried = serde_json::json!({"failureMessages": ["Error: first"]});
    let plain = "test('adds', () => {}); test('muls', () => {});";
    for (source, extra, verdict) in [
        (plain, retried, "not_proven"),
        (
            "test.fails('adds', () => {}); test('muls', () => {});",
            serde_json::json!({}),
            "not_proven",
        ),
        (
            "test.concurrent.fails.each([1])('adds', () => {});",
            serde_json::json!({}),
            "not_proven",
        ),
        (
            "test('adds', { fails: true }, () => {});",
            serde_json::json!({}),
            "not_proven",
        ),
        (
            "test('adds', () => {}); test.fails(\"muls\", () => {});",
            serde_json::json!({}),
            "fixed",
        ),
        (plain, serde_json::json!({}), "fixed"),
    ] {
        let runner = Runner::new("vitest");
        fs::write(runner.project().join("a.test.js"), source).unwrap();
        let other = js_test("muls", "passed", serde_json::json!({}));
        let failing = js_report(
            &runner,
            &[
                js_test(
                    "adds",
                    "failed",
                    serde_json::json!({"failureMessages": ["Error: x"]}),
                ),
                other.clone(),
            ],
        );
        runner
            .run(&args, &failing, "", 1)
            .is("failing", "a.test.js > adds");
        let passing = js_report(&runner, &[js_test("adds", "passed", extra), other]);
        let receipt = runner.run(&args, &passing, "", 0);
        assert_eq!(receipt.verdict, verdict, "{source}: {}", receipt.text);
    }
}

/// The verbose rerun prog asks for is compared with the quiet run before it.
#[test]
fn a_verbose_rerun_can_prove_the_quiet_run_fixed() {
    let quiet_failure = "..F                                                                      [100%]\n=================================== FAILURES ===================================\n=========================== short test summary info ============================\nFAILED t_calc.py::test_adds - assert 1 == 2\n========================= 1 failed, 2 passed in 0.02s ==========================\n";
    let quiet_pass = "...                                                                      [100%]\n============================== 3 passed in 0.01s ===============================\n";
    let named = |adds: &str| {
        let mut results = vec![
            "t_calc.py::test_muls PASSED".to_string(),
            "t_calc.py::test_subs PASSED".to_string(),
        ];
        if !adds.is_empty() {
            results.insert(0, format!("t_calc.py::test_adds {adds}"));
        }
        results
    };
    let verbose = |adds: &str, summary: &str| {
        let results = named(adds);
        pytest_v(
            &results.iter().map(String::as_str).collect::<Vec<_>>(),
            summary,
        )
    };
    for (adds, summary, verdict, text) in [
        ("PASSED", "3 passed", "fixed", "fixed: t_calc.py::test_adds"),
        ("SKIPPED", "2 passed, 1 skipped", "not_proven", "shrank"),
        ("", "2 passed", "not_proven", "shrank"),
    ] {
        let runner = Runner::new("pytest");
        runner
            .run(&[], quiet_failure, "", 1)
            .is("failing", "t_calc.py::test_adds");
        runner
            .run(&[], quiet_pass, "", 0)
            .is("not_proven", "rerun verbosely");
        runner
            .run(&["-v"], &verbose(adds, summary), "", 0)
            .is(verdict, text);
    }

    // Any other added flag is another command.
    let runner = Runner::new("pytest");
    runner.run(&[], quiet_failure, "", 1);
    runner
        .run(&["-v", "-x"], &verbose("PASSED", "3 passed"), "", 0)
        .is("clean", "3 passed");

    let unittest = |text: &str| {
        format!("{text}\n----------------------------------------------------------------------\n")
    };
    let runner = Runner::new("python3");
    runner.run(
        &["-m", "unittest"],
        "",
        &format!(
            "{}Ran 2 tests in 0.001s\n\nFAILED (failures=1)\n",
            unittest("F.\n======================================================================\nFAIL: test_adds (test_calc.Calc.test_adds)\n----------------------------------------------------------------------\nTraceback (most recent call last):\nAssertionError: 1 != 2\n")
        ),
        1,
    );
    runner
        .run(
            &["-m", "unittest", "-v"],
            "",
            &format!(
                "{}Ran 2 tests in 0.001s\n\nOK\n",
                unittest("test_adds (test_calc.Calc.test_adds) ... ok\ntest_muls (test_calc.Calc.test_muls) ... ok\n")
            ),
            0,
        )
        .is("fixed", "test_calc.Calc.test_adds");

    let runner = Runner::new("go");
    runner.run(
        &["test", "./..."],
        "--- FAIL: TestAdds (0.00s)\n    calc_test.go:6: 1 != 2\nFAIL\nFAIL\tm\t0.1s\nFAIL\n",
        "",
        1,
    );
    runner
        .run(
            &["test", "-v", "./..."],
            "=== RUN   TestAdds\n--- PASS: TestAdds (0.00s)\n=== RUN   TestMuls\n--- PASS: TestMuls (0.00s)\nPASS\nok  \tm\t0.1s\n",
            "",
            0,
        )
        .is("fixed", "m.TestAdds");
}

/// A test file that could not be imported is fixed when a test inside it
/// passes, and not because the file went quiet.
#[test]
fn an_import_error_is_fixed_only_by_a_passing_test_in_that_file() {
    let broken = "collected 1 item / 1 error\n\n==================================== ERRORS ====================================\n__________________________ ERROR collecting test_b.py __________________________\nImportError while importing test module '/p/test_b.py'.\ntest_b.py:1: in <module>\n    import nope\nE   ModuleNotFoundError: No module named 'nope'\n=========================== short test summary info ============================\nERROR test_b.py\n!!!!!!!!!!!!!!!!!!!! Interrupted: 1 error during collection !!!!!!!!!!!!!!!!!!!!\n=============================== 1 error in 0.06s ===============================\n";
    let a = "test_a.py::test_a PASSED";
    for (results, summary, verdict, text) in [
        (
            vec![a, "test_b.py::test_b PASSED"],
            "2 passed",
            "fixed",
            "fixed: test_b.py",
        ),
        // The file was deleted, emptied, or renamed, or its tests are skipped.
        (vec![a], "1 passed", "not_proven", "test_b.py (missing)"),
        (
            vec![a, "test_bb.py::test_b PASSED"],
            "2 passed",
            "not_proven",
            "test_b.py (missing)",
        ),
        (
            vec![a, "test_b.py::test_b SKIPPED (no)"],
            "1 passed, 1 skipped",
            "not_proven",
            "NOT PROVEN",
        ),
        (
            vec![a, "test_b.py::test_b FAILED"],
            "1 failed, 1 passed",
            "failing",
            "test_b.py::test_b",
        ),
    ] {
        let pytest = Runner::new("pytest");
        pytest
            .run(&["-v"], broken, "", 2)
            .is("failing", "1 failed: test_b.py");
        let code = i32::from(verdict == "failing");
        pytest
            .run(&["-v"], &pytest_v(&results, summary), "", code)
            .is(verdict, text);
    }

    let unittest = |results: &str, ran: u32, end: &str| {
        format!(
            "{results}\n----------------------------------------------------------------------\nRan {ran} tests in 0.001s\n\n{end}\n"
        )
    };
    let failure = |name: &str| {
        format!(
            "{name} (unittest.loader._FailedTest.{name}) ... ERROR\n\n======================================================================\nERROR: {name} (unittest.loader._FailedTest.{name})\n----------------------------------------------------------------------\nImportError: Failed to import test module: {name}\nTraceback (most recent call last):\n  File \"/p/tests/test_b.py\", line 1, in <module>\n    import nope\nModuleNotFoundError: No module named 'nope'\n\n"
        )
    };
    let a = "test_a (tests.test_a.A.test_a) ... ok\n";
    // Discovery names the module in full, a target only by its last part.
    let discovered: (&[&str], String) = (&["-m", "unittest", "-v"], failure("tests.test_b"));
    let targeted: (&[&str], String) = (
        &["-m", "unittest", "-v", "tests.test_a", "tests.test_b"],
        failure("test_b"),
    );
    for (args, error) in [discovered, targeted] {
        let failed = unittest(&format!("{a}{error}"), 2, "FAILED (errors=1)");
        for (module, verdict, text) in [
            ("tests.test_b", "fixed", "tests.test_b"),
            ("tests.test_bb", "not_proven", "(missing)"),
            ("other.test_b", "not_proven", "(missing)"),
        ] {
            let python = Runner::new("python3");
            python.run(args, "", &failed, 1).is("failing", "test_b");
            let passed = format!("{a}test_b ({module}.B.test_b) ... ok\n");
            python
                .run(args, "", &unittest(&passed, 2, "OK"), 0)
                .is(verdict, text);
        }
    }
}

/// 1,500 tests are more than a provider keeps as full records. The rest is
/// kept by name, so a fix is provable and everything else still is not.
#[test]
fn a_suite_over_512_tests_is_compared_by_every_name() {
    const TESTS: usize = 1_500;
    let run = |change: &dyn Fn(usize) -> Option<(String, &'static str)>, summary: &str| {
        let lines = (0..TESTS)
            .filter_map(|index| {
                change(index).map(|(name, status)| format!("t/test_many.py::{name} {status}"))
            })
            .collect::<Vec<_>>();
        pytest_v(
            &lines.iter().map(String::as_str).collect::<Vec<_>>(),
            summary,
        )
    };
    let name = |index: usize| format!("test_{index:04}");
    let before = run(
        &|index| {
            Some((
                name(index),
                if index == 1_400 { "FAILED" } else { "PASSED" },
            ))
        },
        "1 failed, 1499 passed",
    );
    let deleted = |index: usize| (index != 1_400).then(|| (name(index), "PASSED"));
    let renamed = |index: usize| {
        Some(match index {
            1_400 => ("test_other".to_string(), "PASSED"),
            _ => (name(index), "PASSED"),
        })
    };
    let skipped = |index: usize| {
        Some((
            name(index),
            if index == 1_400 {
                "SKIPPED (no)"
            } else {
                "PASSED"
            },
        ))
    };
    let fewer = |index: usize| (index != 1_450).then(|| (name(index), "PASSED"));
    let broken = |index: usize| {
        Some((
            name(index),
            if index == 1_450 { "FAILED" } else { "PASSED" },
        ))
    };
    for (after, code, verdict, text) in [
        (
            run(&|index| Some((name(index), "PASSED")), "1500 passed"),
            0,
            "fixed",
            "fixed: t/test_many.py::test_1400",
        ),
        (
            run(&deleted, "1499 passed"),
            0,
            "not_proven",
            "population shrank",
        ),
        (
            run(&renamed, "1500 passed"),
            0,
            "not_proven",
            "test_1400 (missing)",
        ),
        (
            run(&skipped, "1499 passed, 1 skipped"),
            0,
            "not_proven",
            "population shrank",
        ),
        (
            run(&fewer, "1499 passed"),
            0,
            "not_proven",
            "population shrank",
        ),
        (
            run(&broken, "1 failed, 1499 passed"),
            1,
            "failing",
            "test_1450",
        ),
        // The summary counts a test that no line names.
        (run(&renamed, "1501 passed"), 0, "not_proven", "NOT PROVEN"),
    ] {
        let pytest = Runner::new("pytest");
        pytest
            .run(&["-v"], &before, "", 1)
            .is("failing", "test_1400");
        pytest.run(&["-v"], &after, "", code).is(verdict, text);
    }
}
