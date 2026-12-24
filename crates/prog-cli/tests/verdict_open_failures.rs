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
