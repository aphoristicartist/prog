//! A failure stays open until a run proves it fixed: not until enough reruns
//! have passed, not because something else was fixed, and not because the
//! file it came from is gone.

use std::fs;

mod support;

use support::replay::{Receipt, Runner, libtest, pytest_v, starts};

/// More identical reruns than any run remembers one by one.
const MANY: usize = 12;

struct Cargo(Runner);

impl Cargo {
    fn new() -> Self {
        Self(Runner::new("cargo"))
    }

    fn test(&self, tests: &[(&str, &str)]) -> Receipt {
        let failed = tests.iter().any(|(_, status)| *status == "FAILED");
        let mut stderr = starts("calc", "unittests src/lib.rs", "aaaa1111aaaa1111");
        if failed {
            stderr.push_str("error: test failed, to rerun pass `--lib`\n");
        }
        self.0.run(
            &["test", "--no-fail-fast"],
            &libtest(tests),
            &stderr,
            if failed { 101 } else { 0 },
        )
    }

    /// `tests/bad.rs` does not compile, so nothing ran.
    fn does_not_compile(&self) -> Receipt {
        self.0.run(
            &["test", "--no-fail-fast"],
            "",
            "   Compiling calc v0.1.0 (/p)\nerror[E0425]: cannot find function `undefined` in this scope\n --> tests/bad.rs:1:16\n  |\n1 | #[test] fn t(){ undefined(); }\n  |                 ^^^^^^^^^ not found in this scope\n\nFor more information about this error, try `rustc --explain E0425`.\nerror: could not compile `calc` (test \"bad\") due to 1 previous error\nwarning: build failed, waiting for other jobs to finish...\n",
            101,
        )
    }
}

/// Defect 7: the tenth identical rerun after deleting the failing test was
/// `clean`.
#[test]
fn a_missing_failure_stays_open_however_often_the_command_is_rerun() {
    let cargo = Cargo::new();
    cargo
        .test(&[("adds", "FAILED"), ("muls", "ok")])
        .is("failing", "calc adds");
    for _ in 0..MANY {
        cargo
            .test(&[("muls", "ok"), ("subs", "ok")])
            .is("not_proven", "adds (missing)");
    }
    // Ignored, or failing again, it is still open.
    cargo
        .test(&[("adds", "ignored"), ("muls", "ok"), ("subs", "ok")])
        .is("not_proven", "NOT PROVEN");
    cargo
        .test(&[("adds", "FAILED"), ("muls", "ok"), ("subs", "ok")])
        .is("failing", "calc adds");
    let fixed = [("adds", "ok"), ("muls", "ok"), ("subs", "ok")];
    cargo.test(&fixed).is("fixed", "fixed: calc adds");
    cargo.test(&fixed).is("clean", "3 passed");
}

/// The same when the output names no passing test: `pytest` alone never shows
/// that the failing test is gone. `pytest -v` settles it.
#[test]
fn a_quiet_rerun_never_ages_a_failure_away() {
    let failing = "F..                                                                      [100%]\n=========================== short test summary info ============================\nFAILED t.py::test_adds - assert 1 == 2\n========================= 1 failed, 2 passed in 0.02s ==========================\n";
    let passing = "...                                                                      [100%]\n============================== 3 passed in 0.01s ===============================\n";
    let pytest = Runner::new("pytest");
    pytest.run(&[], failing, "", 1);
    for _ in 0..MANY {
        pytest
            .run(&[], passing, "", 0)
            .is("not_proven", "rerun verbosely");
    }
    let named = |first: &str| {
        pytest_v(
            &[first, "t.py::test_muls PASSED", "t.py::test_subs PASSED"],
            "3 passed",
        )
    };
    pytest
        .run(&["-v"], &named("t.py::test_other PASSED"), "", 0)
        .is("not_proven", "test_adds (missing)");
    pytest
        .run(&["-v"], &named("t.py::test_adds PASSED"), "", 0)
        .is("fixed", "fixed: t.py::test_adds");
    pytest.run(&[], passing, "", 0).is("clean", "3 passed");
}

/// Defect 6: `adds` was deleted while `subs` started to fail; fixing `subs`
/// then said `fixed`, and `adds` was forgotten.
#[test]
fn fixing_another_failure_does_not_close_a_missing_one() {
    for gone in [None, Some(("adds", "ignored"))] {
        let cargo = Cargo::new();
        let with = |rest: &[(&'static str, &'static str)]| {
            gone.into_iter()
                .chain(rest.iter().copied())
                .collect::<Vec<_>>()
        };
        cargo.test(&[("adds", "FAILED"), ("subs", "ok"), ("muls", "ok")]);
        cargo
            .test(&with(&[("subs", "FAILED"), ("muls", "ok"), ("divs", "ok")]))
            .is("failing", "calc subs");
        for _ in 0..3 {
            cargo
                .test(&with(&[("subs", "ok"), ("muls", "ok"), ("divs", "ok")]))
                .is("not_proven", "vs earlier failing run: NOT PROVEN");
        }
        let all = [
            ("adds", "ok"),
            ("subs", "ok"),
            ("muls", "ok"),
            ("divs", "ok"),
        ];
        cargo.test(&all).is("fixed", "calc adds");
        cargo.test(&all).is("clean", "4 passed");
    }

    // Fixed one after the other, both are fixed.
    let cargo = Cargo::new();
    cargo.test(&[("adds", "FAILED"), ("subs", "FAILED"), ("muls", "ok")]);
    cargo
        .test(&[("adds", "ok"), ("subs", "FAILED"), ("muls", "ok")])
        .is("failing", "fixed: calc adds");
    let all = [("adds", "ok"), ("subs", "ok"), ("muls", "ok")];
    cargo.test(&all).is("fixed", "fixed: calc subs");
    cargo.test(&all).is("clean", "3 passed");
}

/// A failure that passed by name, in a run that proves less than the failing
/// one for another reason, does not stay open forever.
#[test]
fn a_failure_that_passed_by_name_is_not_open_forever() {
    let cargo = Cargo::new();
    cargo.test(&[("adds", "FAILED"), ("muls", "ok"), ("subs", "ok")]);
    let fewer = [("adds", "ok"), ("muls", "ok")];
    cargo.test(&fewer).is("not_proven", "shrank");
    for _ in 0..MANY {
        cargo.test(&fewer);
    }
    cargo.test(&fewer).is("clean", "2 passed");
}

/// Bun, Jest, and Vitest text names no passing test, but it counts them. While
/// fewer tests run than in the failing run, the failing one may be deleted.
#[test]
fn a_failure_stays_open_while_a_runner_without_names_runs_fewer_tests() {
    let bun = |failed: u64, passed: u64| {
        let failures = if failed > 0 {
            "(fail) adds [0.11ms]\n"
        } else {
            ""
        };
        let ran = failed + passed;
        (
            "bun test v1.3.14 (0d9b296a)\n".to_string(),
            format!(
                "\nt.test.ts:\n{failures}\n {passed} pass\n {failed} fail\nRan {ran} tests across 1 file. [5.00ms]\n"
            ),
        )
    };
    let jest = |failed: u64, passed: u64| {
        let (file, tests) = if failed > 0 {
            (
                "FAIL ./t.test.js\n  \u{25cf} adds\n\n    expect(received).toBe(expected)\n\n",
                format!("{failed} failed, {passed} passed"),
            )
        } else {
            ("PASS ./t.test.js\n", format!("{passed} passed"))
        };
        let suites = if failed > 0 {
            "1 failed, 1 total"
        } else {
            "1 passed, 1 total"
        };
        let ran = failed + passed;
        (
            String::new(),
            format!(
                "{file}\nTest Suites: {suites}\nTests:       {tests}, {ran} total\nSnapshots:   0 total\nTime:        0.2 s\n"
            ),
        )
    };
    let vitest = |failed: u64, passed: u64| {
        let ran = failed + passed;
        let out = if failed > 0 {
            format!(
                " \u{276f} t.test.js ({ran} tests | {failed} failed) 5ms\n   \u{d7} adds 3ms\n\n FAIL  t.test.js > adds\nAssertionError: expected 1 to be 2\n\n Test Files  1 failed (1)\n      Tests  {failed} failed | {passed} passed ({ran})\n"
            )
        } else {
            format!(
                " \u{2713} t.test.js ({ran} tests) 2ms\n\n Test Files  1 passed (1)\n      Tests  {passed} passed ({ran})\n"
            )
        };
        (out, String::new())
    };
    // `-rN` leaves out the names of failed tests as well.
    let pytest = |failed: u64, passed: u64| {
        let out = if failed > 0 {
            format!("F..                    [100%]\n{failed} failed, {passed} passed in 0.02s\n")
        } else {
            format!("...                    [100%]\n{passed} passed in 0.02s\n")
        };
        (out, String::new())
    };
    type Output<'a> = &'a dyn Fn(u64, u64) -> (String, String);
    let runners: [(&str, &[&str], Output<'_>); 4] = [
        ("bun", &["test"], &bun),
        ("jest", &[], &jest),
        ("vitest", &["run"], &vitest),
        ("pytest", &["-q", "-rN", "--tb=no"], &pytest),
    ];
    for (program, args, output) in runners {
        let runner = Runner::new(program);
        let run = |failed: u64, passed: u64| {
            let (out, err) = output(failed, passed);
            runner.run(args, &out, &err, i32::from(failed > 0))
        };
        run(1, 2).is("failing", "1 failed");
        for _ in 0..MANY {
            run(0, 2).is("not_proven", "NOT PROVEN");
        }
        // As many tests as before: nothing says that one is missing. The runs
        // that did say so do not count towards letting it go.
        for _ in 0..9 {
            run(0, 3).is("not_proven", "NOT PROVEN");
        }
        run(0, 3).is("clean", "3 passed");
    }
}

/// Nothing says that a test went missing after a crash that names none.
#[test]
fn a_crash_without_a_named_test_is_let_go() {
    let bun = Runner::new("bun");
    let passed = "\nt.test.ts:\n\n 2 pass\n 0 fail\nRan 2 tests across 1 file. [5.00ms]\n";
    let crashed = "\nt.test.ts:\npanic(main thread): Segmentation fault at address 0x0\noh no: Bun has crashed.\n";
    let receipt = bun.run(&["test"], "", crashed, 132);
    assert_eq!(receipt.verdict, "failing", "{}", receipt.text);
    for _ in 0..9 {
        bun.run(&["test"], "", passed, 0)
            .is("not_proven", "NOT PROVEN");
    }
    bun.run(&["test"], "", passed, 0).is("clean", "2 passed");
}

/// Defect 8: a compile error is gone when its file is, and that said `fixed`.
#[test]
fn a_compile_error_is_not_fixed_by_deleting_its_file() {
    let cargo = Cargo::new();
    let bad = cargo.0.project().join("tests/bad.rs");
    fs::create_dir(cargo.0.project().join("tests")).unwrap();
    fs::write(&bad, "#[test] fn t(){ undefined(); }\n").unwrap();
    cargo.does_not_compile().is("failing", "tests/bad.rs:1:16");
    fs::remove_file(&bad).unwrap();
    for _ in 0..MANY {
        cargo
            .test(&[("muls", "ok")])
            .is("not_proven", "tests/bad.rs");
    }
    fs::write(&bad, "#[test] fn t(){}\n").unwrap();
    cargo
        .test(&[("muls", "ok"), ("t", "ok")])
        .is("fixed", "resolved");
    cargo
        .test(&[("muls", "ok"), ("t", "ok")])
        .is("clean", "2 passed");

    // The file is still there: compiling again is the fix.
    cargo.does_not_compile();
    cargo
        .test(&[("muls", "ok"), ("t", "ok")])
        .is("fixed", "resolved");
}

/// `prog delta` between the same two runs agrees with the receipt.
#[test]
fn a_delta_refuses_a_compile_error_whose_file_was_deleted() {
    let cargo = Cargo::new();
    let bad = cargo.0.project().join("tests/bad.rs");
    fs::create_dir(cargo.0.project().join("tests")).unwrap();
    fs::write(&bad, "").unwrap();
    let id = || {
        cargo.0.prog(&["receipt"])["receipts"][0]["observation_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    cargo.does_not_compile();
    let before = id();
    fs::remove_file(&bad).unwrap();
    cargo.test(&[("muls", "ok")]);
    let after = id();
    let delta = cargo.0.prog(&["delta", &before, &after]);
    assert_eq!(delta["assessment"]["can_prove_absence"], false, "{delta:#}");
    assert!(
        delta["assessment"]["reasons"]
            .to_string()
            .contains("tests/bad.rs"),
        "{delta:#}"
    );
    assert!(delta["counts"].get("resolved").is_none(), "{delta:#}");
}

#[test]
fn a_go_build_error_is_not_fixed_by_deleting_its_file() {
    let go = Runner::new("go");
    let bad = go.project().join("b/b_test.go");
    fs::create_dir(go.project().join("b")).unwrap();
    fs::write(&bad, "package b\n").unwrap();
    let args = ["test", "-v", "./..."];
    let a = "=== RUN   TestA\n--- PASS: TestA (0.00s)\nPASS\nok  \tm/a\t0.1s\n";
    let broken = |out: &str| {
        go.run(
            &args,
            &format!("{out}FAIL\tm/b [build failed]\nFAIL\n"),
            "# m/b [m/b.test]\nb/b_test.go:3:27: undefined: undefinedF\n",
            1,
        )
    };
    broken(a);
    fs::remove_file(&bad).unwrap();
    let without = format!("{a}?   \tm/b\t[no test files]\n");
    go.run(&args, &without, "", 0)
        .is("not_proven", "b/b_test.go");
    fs::write(&bad, "package b\n").unwrap();
    let with = format!("{a}=== RUN   TestB\n--- PASS: TestB (0.00s)\nPASS\nok  \tm/b\t0.1s\n");
    go.run(&args, &with, "", 0).is("fixed", "2 passed");
}
