//! `node --test`: a fix is proven only when the same test ran and passed.
//! What Node printed is from Node 22 (TAP) and Node 26 (spec).

mod support;

use support::replay::Runner;

/// One result: title, and `pass`, `fail`, `skip`, `todo`, or `inverted`.
type Results<'a> = &'a [(&'a str, &'a str)];

fn summary(results: Results<'_>, prefix: &str) -> String {
    let count = |wanted: &[&str]| {
        results
            .iter()
            .filter(|(_, status)| wanted.contains(status))
            .count()
    };
    [
        ("tests", results.len()),
        ("suites", 0),
        ("pass", count(&["pass", "inverted"])),
        ("fail", count(&["fail"])),
        ("cancelled", 0),
        ("skipped", count(&["skip"])),
        ("todo", count(&["todo"])),
        ("duration_ms", 93),
    ]
    .iter()
    .map(|(name, count)| format!("{prefix} {name} {count}\n"))
    .collect()
}

fn spec(results: Results<'_>) -> String {
    let line = |(title, status): &(&str, &str)| {
        let (symbol, directive) = match *status {
            "pass" => ('✔', ""),
            "fail" => ('✖', ""),
            "skip" => ('﹣', " # SKIP"),
            "todo" => ('⚠', " # TODO"),
            _ => ('✔', " # EXPECTED FAILURE"),
        };
        format!("{symbol} {title} (0.25ms){directive}\n")
    };
    let mut out = results.iter().map(line).collect::<String>() + &summary(results, "ℹ");
    let failed = results.iter().filter(|(_, status)| *status == "fail");
    for (index, (title, _)) in failed.enumerate() {
        if index == 0 {
            out.push_str("\n✖ failing tests:\n");
        }
        out.push_str(&format!(
            "\ntest at calc.test.js:4:1\n✖ {title} (0.25ms)\n  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n  \n  1 !== 2\n"
        ));
    }
    out
}

fn tap(results: Results<'_>) -> String {
    let mut out = "TAP version 13\n".to_string();
    for (index, (title, status)) in results.iter().enumerate() {
        let (ok, directive) = match *status {
            "pass" => ("ok", ""),
            "fail" => ("not ok", ""),
            "skip" => ("ok", " # SKIP"),
            "todo" => ("not ok", " # TODO"),
            _ => ("ok", " # EXPECTED FAILURE"),
        };
        out.push_str(&format!(
            "# Subtest: {title}\n{ok} {} - {title}{directive}\n  ---\n  duration_ms: 0.25\n  type: 'test'\n",
            index + 1
        ));
        if *status == "fail" {
            out.push_str("  location: 'calc.test.js:4:1'\n  failureType: 'testCodeFailure'\n  error: |-\n    Expected values to be strictly equal:\n    \n    1 !== 2\n    \n");
        }
        out.push_str("  ...\n");
    }
    out + &format!("1..{}\n", results.len()) + &summary(results, "#")
}

#[test]
fn node_test_proves_a_real_fix_and_refuses_every_false_one() {
    const BEFORE: Results<'_> = &[("adds", "fail"), ("subtracts", "pass")];
    for report in [spec as fn(Results<'_>) -> String, tap] {
        for (after, verdict, text) in [
            (
                &[("adds", "pass"), ("subtracts", "pass")][..],
                "fixed",
                "fixed: adds",
            ),
            // Deleted, renamed, skipped, todo, or expected to fail.
            (&[("subtracts", "pass")], "not_proven", "NOT PROVEN"),
            (
                &[("adds up", "pass"), ("subtracts", "pass")],
                "not_proven",
                "adds (missing)",
            ),
            (
                &[("adds", "skip"), ("subtracts", "pass")],
                "not_proven",
                "NOT PROVEN",
            ),
            (
                &[("adds", "todo"), ("subtracts", "pass")],
                "not_proven",
                "NOT PROVEN",
            ),
            (
                &[("adds", "inverted"), ("subtracts", "pass")],
                "not_proven",
                "adds",
            ),
            (
                &[("adds", "fail"), ("subtracts", "pass")],
                "failing",
                "1 !== 2",
            ),
        ] {
            let node = Runner::new("node");
            node.run(&["--test"], &report(BEFORE), "", 1)
                .is("failing", "1 passed, 1 failed");
            let code = i32::from(verdict == "failing");
            node.run(&["--test"], &report(after), "", code)
                .is(verdict, text);
        }
    }
}

/// Node names no file for a passing test, so a title that two files share
/// must not let one of them stand in for the other.
#[test]
fn a_same_titled_test_in_another_file_never_proves_a_fix() {
    let both = [("adds", "fail"), ("adds", "pass"), ("subtracts", "pass")];
    let fixed = [("adds", "pass"), ("adds", "pass"), ("subtracts", "pass")];
    // The failing one is deleted and an unrelated test is new.
    let other = [("adds", "pass"), ("new", "pass"), ("subtracts", "pass")];
    for (after, verdict) in [(&fixed, "fixed"), (&other, "not_proven")] {
        let node = Runner::new("node");
        node.run(&["--test"], &spec(&both), "", 1)
            .is("failing", "2 passed, 1 failed");
        node.run(&["--test"], &spec(after), "", 0)
            .is(verdict, "adds");
    }

    // A fix that comes with another test of the same title.
    let node = Runner::new("node");
    node.run(&["--test"], &spec(&both[..1]), "", 1)
        .is("failing", "0 passed, 1 failed");
    node.run(&["--test"], &spec(&fixed), "", 0)
        .is("fixed", "fixed: adds");
}

#[test]
fn printed_node_result_lines_never_prove_a_fix() {
    let before = [("adds", "fail"), ("subtracts", "pass")];
    let deleted = spec(&[("subtracts", "pass")]);
    for after in [
        // Beside the real result, and in place of it.
        format!("✔ adds (0.25ms)\n{deleted}"),
        format!("✔ adds (0.25ms)\nno newline{deleted}"),
        // A summary to match.
        format!("✔ adds (0.25ms)\nℹ tests 2\nℹ pass 2\n{deleted}"),
        // Cut before the end.
        "✔ adds (0.25ms)\n✔ subtracts (0.25ms)\n".to_string(),
    ] {
        let node = Runner::new("node");
        node.run(&["--test"], &spec(&before), "", 1)
            .is("failing", "adds");
        node.run(&["--test"], &after, "", 0)
            .is("not_proven", "NOT PROVEN");
    }
}

/// A passing test may print a line that reads like a failed result. When Node
/// counts no failure and exits 0, the run is not failing, but proves nothing.
#[test]
fn a_printed_failure_that_node_does_not_count_is_not_a_failure() {
    let green: Results<'_> = &[("adds", "pass"), ("subtracts", "pass")];
    let printed = format!("✖ inner (1.2ms)\n{}", spec(green));
    let banner = |command: &str| format!("\n> t@1.0.0 test\n> {command}\n\n");
    for (program, args, out) in [
        ("node", &["--test"][..], printed.clone()),
        ("npm", &["test"], banner("node --test") + &printed),
    ] {
        let runner = Runner::new(program);
        runner
            .run(args, &out, "", 0)
            .is("not_proven", "2 passed, 0 failed")
            .is("not_proven", "Node counts no failure");
        // It leaves no failure behind.
        let quiet = out.replace("✖ inner (1.2ms)\n", "");
        runner.run(args, &quiet, "", 0).is("clean", "2 passed");
    }

    // The same line, but something did fail or prog cannot tell.
    let failed = spec(&[("adds", "fail"), ("subtracts", "pass")]);
    let cancelled = printed.replace("cancelled 0", "cancelled 1");
    let cut = "✖ inner (1.2ms)\n✔ adds (0.25ms)\n".to_string();
    for (program, args, out, code) in [
        ("node", &["--test"][..], printed.clone(), 1),
        ("node", &["--test"], format!("✖ inner (1.2ms)\n{failed}"), 0),
        ("node", &["--test"], cancelled, 0),
        ("node", &["--test"], cut, 0),
        ("node", &["--test"], format!("{failed}{printed}"), 0),
        (
            "npm",
            &["test"],
            banner("node --test || true") + &printed,
            0,
        ),
    ] {
        let receipt = Runner::new(program).run(args, &out, "", code);
        assert_eq!(receipt.verdict, "failing", "{out}: {}", receipt.text);
    }

    // The test that failed before is gone, and its name is only printed.
    let node = Runner::new("node");
    node.run(&["--test"], &failed, "", 1)
        .is("failing", "1 passed, 1 failed: adds");
    let deleted = format!(
        "✖ adds (0.25ms)\n{}",
        spec(&[("new", "pass"), ("subtracts", "pass")])
    );
    node.run(&["--test"], &deleted, "", 0)
        .is("not_proven", "NOT PROVEN");
    node.run(&["--test"], &spec(green), "", 0)
        .is("fixed", "fixed: adds");
}

/// A file that cannot be loaded has no tests to name, so no later run can
/// show them passing. When the file is gone the failure also stays open.
#[test]
fn a_node_file_that_failed_to_load_is_not_fixed_by_deleting_it() {
    let broken = "✔ subtracts (0.25ms)\n✖ calc.test.js (59.04ms)\nℹ tests 2\nℹ suites 0\nℹ pass 1\nℹ fail 1\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\nℹ duration_ms 76\n\n✖ failing tests:\n\ntest at calc.test.js:1:1\n✖ calc.test.js (59.04ms)\n  'test failed'\n";
    let passed = spec(&[("new", "pass"), ("subtracts", "pass")]);
    let node = Runner::new("node");
    let file = node.project().join("calc.test.js");
    std::fs::write(&file, "require('./gone');").unwrap();
    node.run(&["--test"], broken, "", 1)
        .is("failing", "1 passed, 1 failed");
    node.run(&["--test"], &passed, "", 0)
        .is("not_proven", "names 0 of its 1 failing tests");
    std::fs::remove_file(file).unwrap();
    for _ in 0..10 {
        node.run(&["--test"], &passed, "", 0)
            .is("not_proven", "vs earlier failing run: NOT PROVEN");
    }
}

/// Package managers print the command of a script: npm 11 on stdout, pnpm 12
/// and Bun 1.3 on stderr. A run is judged only by a command prog can read.
#[test]
fn a_package_script_that_runs_node_test_can_prove_a_fix() {
    let failing: Results<'_> = &[("adds", "fail"), ("ok", "pass")];
    let fixed: Results<'_> = &[("adds", "pass"), ("ok", "pass")];
    let deleted: Results<'_> = &[("ok", "pass")];
    let npm = |command: &str| (format!("\n> t@1.0.0 test\n> {command}\n\n"), String::new());
    let stderr = |command: &str| (String::new(), format!("$ {command}\n"));
    for (manager, args, (out, err), verdict) in [
        ("npm", &["test"][..], npm("node --test"), "fixed"),
        ("npm", &["run", "unit"], npm("node --test test/"), "fixed"),
        ("npm", &["test"], npm("tsc && node --test"), "fixed"),
        ("pnpm", &["test"], stderr("node --test"), "fixed"),
        ("bun", &["run", "test"], stderr("node --test"), "fixed"),
        // `npm test --silent` prints no command.
        ("npm", &["test"], Default::default(), "not_proven"),
    ] {
        for report in [spec, tap] {
            let runner = Runner::new(manager);
            let run =
                |results, code| runner.run(args, &(out.clone() + &report(results)), &err, code);
            let first = run(failing, 1);
            if verdict == "fixed" {
                first.is("failing", "1 passed, 1 failed: adds");
            }
            run(deleted, 0).is("not_proven", "NOT PROVEN");
            let last = run(fixed, 0);
            last.is(
                verdict,
                if verdict == "fixed" {
                    "fixed: adds"
                } else {
                    "NOT PROVEN"
                },
            );
        }
    }
}

/// `|| true` hides the exit code, not the failure in the output.
#[test]
fn a_failure_behind_a_script_that_hides_its_exit_code_is_seen() {
    let banner = "\n> t@1.0.0 test\n> node --test || true\n\n".to_string();
    let runner = Runner::new("npm");
    let failing = [("adds", "fail"), ("ok", "pass")];
    let passing = [("adds", "pass"), ("ok", "pass")];
    runner
        .run(&["test"], &(banner.clone() + &spec(&failing)), "", 0)
        .is("failing", "1 passed, 1 failed: adds");
    runner
        .run(&["test"], &(banner + &spec(&passing)), "", 0)
        .is("not_proven", "can hide an exit code");
}

/// npm workspaces, or `node --test a && node --test b`, print two summaries.
/// prog cannot tell whose results are whose, and says so.
#[test]
fn a_script_that_runs_node_test_twice_proves_nothing_and_says_why() {
    let command = "node --test a.test.js && node --test b.test.js";
    let banner = |command: &str| format!("\n> t@1.0.0 test\n> {command}\n\n");
    let a: Results<'_> = &[("a1", "pass")];
    let failing: Results<'_> = &[("b1", "fail"), ("b2", "pass")];
    let fixed: Results<'_> = &[("b1", "pass"), ("b2", "pass")];
    for report in [spec, tap] {
        for (first, second) in [
            (banner(command), String::new()),
            (banner("node --test"), banner("node --test")),
        ] {
            let out = |b| first.clone() + &report(a) + &second + &report(b);
            let npm = Runner::new("npm");
            let receipt = npm.run(&["test"], &out(failing), "", 1);
            assert_eq!(receipt.verdict, "failing", "{}", receipt.text);
            npm.run(&["test"], &out(fixed), "", 0).is(
                "not_proven",
                "`node --test` ran more than once here, so capture each run by itself",
            );
            // Its exit code says that it passed.
            let npm = Runner::new("npm");
            npm.run(&["test"], &out(fixed), "", 0).is("clean", "exit 0");
        }
    }
}

/// Past prog's limits a failure is not read. Only an exit code that the script
/// cannot hide says that such a run passed.
#[test]
fn an_unread_failure_behind_a_script_that_hides_its_exit_code_is_not_clean() {
    let banner = |command: &str| format!("\n> t@1.0.0 test\n> {command}\n\n");
    let names = (0..11_000).map(|n| format!("t{n}")).collect::<Vec<_>>();
    let results = |last: &'static str| {
        let mut results = names.iter().map(|name| (name.as_str(), "pass"));
        let mut results = results.by_ref().collect::<Vec<_>>();
        results.last_mut().unwrap().1 = last;
        spec(&results)
    };
    let (failed, passed) = (results("fail"), results("pass"));
    let jest = "PASS ./a.test.js\n".repeat(11_000)
        + "FAIL ./z.test.js\n  ● adds\n\n    boom\n\nTests:       1 failed, 11000 passed, 11001 total\n";
    for (manager, args, banner, report, verdict) in [
        (
            "npm",
            &["test"][..],
            banner("node --test || true"),
            &failed,
            "not_proven",
        ),
        (
            "npm",
            &["test"],
            banner("jest || true"),
            &jest,
            "not_proven",
        ),
        (
            "npm",
            &["run", "e2e"],
            banner("node --test; echo"),
            &failed,
            "not_proven",
        ),
        // A script that runs another one.
        (
            "npm",
            &["test"],
            banner("npm run unit") + &banner("node --test | cat"),
            &failed,
            "not_proven",
        ),
        (
            "npm",
            &["test"],
            banner("tsc && node --test"),
            &passed,
            "clean",
        ),
        ("npm", &["test"], banner("jest"), &passed, "clean"),
        (
            "npm",
            &["run", "build"],
            banner("tsc || true"),
            &passed,
            "clean",
        ),
        ("node", &["--test"], String::new(), &passed, "clean"),
    ] {
        let runner = Runner::new(manager);
        let receipt = runner.run(args, &(banner.clone() + report), "", 0);
        assert_eq!(receipt.verdict, verdict, "{banner}: {}", receipt.text);
        if verdict == "not_proven" {
            receipt.is(verdict, "incomplete: prog could not read every result");
        }
    }

    let runner = Runner::new("npm");
    let out = banner("node --test || true") + &spec(&[("adds", "pass"), ("subs", "fail")]);
    runner.run(&["test"], &out, "", 0).is("failing", "subs");
    let runner = Runner::new("npm");
    runner.run(&["test"], &out, "", 0);
    let program = runner.program().to_string();
    runner.prog(&["run", "--max-stdout-bytes", "70", "--", &program, "test"]);
    let cut = runner.receipt();
    cut.is("not_proven", "output cut off");
}

/// A filter inside the script leaves tests out like one on the command line.
#[test]
fn a_filter_inside_a_package_script_is_seen() {
    let runner = Runner::new("npm");
    let banner = "\n> t@1.0.0 test\n> node --test --test-name-pattern=ok\n\n";
    let out = banner.to_string() + &spec(&[("ok", "pass")]);
    let filtered = runner.capture(&["test"], &out, "", 0);
    let text = filtered.to_string();
    assert!(
        text.contains("--test-name-pattern can leave tests out"),
        "{text}"
    );
}
