//! Every bundled lens is run through the real commands on a failing and on a
//! passing artifact of the format it is made for. Unrelated payloads cannot
//! show that a lens calls healthy reports failures; these can.

use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt};

use serde_json::{Value, json};

mod support;

use support::project::{Project, cursor, list, warnings};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Health {
    Failing,
    /// Failing, but outside what the lens rules cover. The envelope must say
    /// that they were not applied.
    NotCovered,
    /// The artifact ends before it states a result.
    CutOff,
    Passing,
}
use Health::{CutOff, Failing, NotCovered, Passing};

struct Case {
    lens: &'static str,
    health: Health,
    name: String,
    mime: &'static str,
    content: String,
}

fn case(lens: &'static str, health: Health, mime: &'static str, content: impl ToString) -> Case {
    Case {
        lens,
        health,
        name: format!("{lens} {health:?}"),
        mime,
        content: content.to_string(),
    }
}

fn severities(envelope: &Value) -> Vec<&str> {
    list(envelope, "findings")
        .iter()
        .filter_map(|finding| finding["severity"].as_str())
        .collect()
}

fn judge(lens: &str, health: Health, name: &str, envelope: &Value) {
    let severities = severities(envelope);
    let reports = |levels: &[&str]| severities.iter().any(|level| levels.contains(level));
    let details = || format!("{name}: {:#}", envelope["findings"]);
    match health {
        // A risky diff hunk asks for review; it is not an error.
        Failing if lens == "unified-diff" => assert!(reports(&["warning"]), "{}", details()),
        Failing => assert!(reports(&["error", "fatal", "critical"]), "{}", details()),
        CutOff => assert!(reports(&["warning"]), "{}", details()),
        NotCovered => assert!(
            warnings(envelope).contains("only general failure patterns were checked"),
            "{name}: {}",
            envelope["warnings"]
        ),
        Passing => assert!(
            !reports(&["error", "fatal", "critical", "warning"]),
            "{}",
            details()
        ),
    }
}

/// The formats `observe` recognises by itself reach the same lens and verdict.
#[test]
fn artifacts_without_a_declared_type_are_judged_the_same() {
    let project = Project::new();
    for (lens, name, content, fails) in [
        (
            "junit",
            "a.xml",
            "<?xml version=\"1.0\"?><testsuite tests=\"1\" failures=\"1\"><testcase name=\"t\"><failure/></testcase></testsuite>",
            true,
        ),
        (
            "junit",
            "b.xml",
            "<?xml version=\"1.0\"?><testsuite tests=\"1\" failures=\"0\"><testcase name=\"error\"/></testsuite>",
            false,
        ),
        (
            "sarif",
            "a.sarif",
            r#"{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"x"}},"results":[{"level":"error","message":{"text":"m"}}]}]}"#,
            true,
        ),
        (
            "sarif",
            "b.sarif",
            r#"{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"x"}},"results":[]}]}"#,
            false,
        ),
        (
            "observe.ndjson.records",
            "a.ndjson",
            "{\"level\":\"info\"}\n{\"level\":\"error\",\"message\":\"declined\"}\n",
            true,
        ),
        (
            "observe.ndjson.records",
            "b.jsonl",
            "{\"level\":\"info\",\"error\":null}\n{\"level\":\"info\"}\n",
            false,
        ),
        (
            "unified-diff",
            "a.patch",
            "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1,2 +1,1 @@\n-    verify_permission(user)?;\n     ok()\n",
            true,
        ),
        (
            "unified-diff",
            "b.diff",
            "--- a/README.md\n+++ b/README.md\n@@ -1,1 +1,1 @@\n-Author: someone\n+Authors: two people\n",
            false,
        ),
        (
            "logs",
            "go.log",
            "=== RUN   TestReturnsErrorOnFailure\n--- PASS: TestReturnsErrorOnFailure (0.00s)\nPASS\n",
            false,
        ),
    ] {
        let envelope = project.observe(name, content, &["--lens", lens]);
        judge(lens, if fails { Failing } else { Passing }, name, &envelope);
        follow_suggestions(&project, &envelope);
    }
}

/// A suggested follow-up either works as given or is visibly a template.
fn follow_suggestions(project: &Project, envelope: &Value) {
    for action in list(envelope, "next_actions") {
        let (Some(kind @ ("expand" | "evidence")), Some(path)) =
            (action["kind"].as_str(), action["path"].as_str())
        else {
            continue;
        };
        if !path.contains('{') {
            project.output(&[kind, cursor(envelope), "--path", path]);
        }
    }
}

fn pod(status: Value) -> Value {
    json!({"metadata": {"name": "x", "namespace": "prod"}, "status": status})
}

fn waiting(list_name: &str, reason: &str) -> Value {
    pod(
        json!({"phase": "Pending", list_name: [{"name": "x", "state": {"waiting": {"reason": reason}}}]}),
    )
}

fn healthy_pod() -> Value {
    pod(json!({
        "phase": "Running",
        "conditions": [{"type": "Ready", "status": "True"}],
        "containerStatuses": [{
            "name": "api", "ready": true, "restartCount": 1,
            "state": {"running": {"startedAt": "2026-01-01T00:00:00Z"}},
            // It crashed once, long ago. That is history, not its state.
            "lastState": {"terminated": {"exitCode": 1, "reason": "Error"}}
        }]
    }))
}

fn report_cases() -> Vec<Case> {
    const JSON: &str = "application/json";
    const NDJSON: &str = "application/x-ndjson";
    const SARIF: &str = "application/sarif+json";
    const XML: &str = "application/xml";
    const DIFF: &str = "text/x-diff";
    const TEXT: &str = "text/plain";

    let sarif = |results: Value| {
        json!({"version": "2.1.0", "runs": [
            {"tool": {"driver": {"name": "first", "rules": [{
                "id": "R1",
                "fullDescription": {"text": "an error occurs when the build failed"},
                "defaultConfiguration": {"level": "error"}
            }]}}, "results": []},
            {"tool": {"driver": {"name": "second", "rules": [
                {"id": "D", "defaultConfiguration": {"level": "error"}}
            ]}}, "results": results}
        ]})
    };
    let trivy =
        |results: Value| json!({"SchemaVersion": 2, "ArtifactName": "img", "Results": results});
    let pods = |items: Vec<Value>| json!({"kind": "List", "items": items});
    let plan = |changes: Value| json!({"format_version": "1.2", "errored": false, "resource_changes": changes});
    let records = |records: &[Value]| {
        records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>()
    };

    let mut cases = vec![
        case(
            "junit",
            Failing,
            XML,
            r#"<testsuite tests="2" failures="1"><testcase name="total" classname="t"><failure message="expected 19">boom</failure></testcase><testcase name="ok" classname="t"/></testsuite>"#,
        ),
        case(
            "junit",
            Failing,
            XML,
            r#"<testsuite tests="1" errors="1"><testcase name="total" classname="t"><error message="NameError">boom</error></testcase></testsuite>"#,
        ),
        case(
            "junit",
            Failing,
            XML,
            r#"<testsuite tests="1" failures="1"><testcase name="total" classname="t"><failure/></testcase></testsuite>"#,
        ),
        case(
            "junit",
            CutOff,
            XML,
            "<testsuite tests=\"2\" failures=\"0\">\n<testcase name=\"a\" classname=\"t\"/>\n<testcase name=\"b\" classname=\"t\">\n<system-out>working",
        ),
        case(
            "junit",
            Passing,
            XML,
            "<?xml version=\"1.0\"?>\n<testsuites tests=\"3\" failures=\"0\" errors=\"0\">\n<testsuite name=\"s\" tests=\"3\" failures=\"0\" errors=\"0\" skipped=\"1\">\n<testcase name=\"error\" classname=\"t\"><system-out>error: handled\nFATAL simulated</system-out></testcase>\n<testcase name=\"later\" classname=\"t\"><skipped message=\"failed on CI\"/></testcase>\n<testcase name=\"retried\" classname=\"t\"><flakyFailure message=\"timeout\">first try failed</flakyFailure></testcase>\n</testsuite></testsuites>\n",
        ),
        case(
            "junit",
            Passing,
            XML,
            "<testsuite name=\"s\" tests=\"3\" failures=\"0\" errors=\"0\">\n<testcase name=\"reports_error_when_login_failed\" classname=\"tests.failure\"/>\n<testcase name=\"error\" classname=\"t\"/>\n<testcase name=\"later\" classname=\"t\"><skipped/></testcase>\n</testsuite>\n",
        ),
        case(
            "sarif",
            Failing,
            SARIF,
            sarif(json!([{"ruleId": "X", "level": "error", "message": {"text": "unused import"}}])),
        ),
        case(
            "sarif",
            Failing,
            SARIF,
            sarif(json!([{"ruleId": "D", "message": {"text": "tainted"}}])),
        ),
        case("sarif", Passing, SARIF, sarif(json!([]))),
        case(
            "sarif",
            Passing,
            SARIF,
            sarif(json!([
                {"ruleId": "X", "level": "error", "message": {"text": "error"}, "suppressions": [{"kind": "inSource"}]},
                {"ruleId": "Y", "level": "error", "baselineState": "absent", "message": {"text": "old error"}},
                {"ruleId": "Z", "level": "note", "message": {"text": "error-prone"}}
            ])),
        ),
        case(
            "trivy",
            Failing,
            JSON,
            trivy(json!([{"Target": "img (alpine)", "Vulnerabilities": [
                {"VulnerabilityID": "CVE-1", "PkgName": "a", "Severity": "LOW"},
                {"VulnerabilityID": "CVE-2", "PkgName": "b", "Severity": "HIGH"}
            ]}])),
        ),
        case(
            "trivy",
            Failing,
            JSON,
            trivy(
                json!([{"Target": "Dockerfile", "MisconfSummary": {"Successes": 20, "Failures": 1}, "Misconfigurations": [
                    {"ID": "DS002", "Title": "root user", "Severity": "HIGH", "Status": "FAIL"}
                ]}]),
            ),
        ),
        case(
            "trivy",
            Failing,
            JSON,
            trivy(json!([{"Target": "deploy.sh", "Secrets": [
                {"RuleID": "aws-access-key-id", "Severity": "CRITICAL", "Title": "AWS Access Key ID", "StartLine": 3}
            ]}])),
        ),
        case(
            "trivy",
            Passing,
            JSON,
            trivy(json!([{"Target": "img (alpine)", "Class": "os-pkgs"}])),
        ),
        case(
            "trivy",
            Passing,
            JSON,
            json!({"SchemaVersion": 2, "ArtifactName": "img"}),
        ),
        case(
            "trivy",
            Passing,
            JSON,
            trivy(
                json!([{"Target": "Dockerfile", "MisconfSummary": {"Successes": 21, "Failures": 0}, "Misconfigurations": [
                    {"ID": "DS002", "Title": "root user", "Severity": "HIGH", "Status": "PASS", "Message": "No issues found"}
                ]}]),
            ),
        ),
        case(
            "kubectl-json",
            Failing,
            JSON,
            pods(vec![pod(json!({"phase": "Failed", "reason": "Evicted"}))]),
        ),
        case(
            "kubectl-json",
            Failing,
            JSON,
            pods(vec![pod(
                json!({"phase": "Running", "containerStatuses": [{"name": "o", "state": {"terminated": {"exitCode": 137, "reason": "OOMKilled"}}}]}),
            )]),
        ),
        case(
            "kubectl-json",
            Failing,
            JSON,
            pods(vec![pod(
                json!({"replicas": 3, "conditions": [{"type": "Available", "status": "False", "reason": "MinimumReplicasUnavailable"}]}),
            )]),
        ),
        case(
            "kubectl-json",
            Failing,
            JSON,
            pods(vec![pod(
                json!({"conditions": [{"type": "Ready", "status": "False", "reason": "KubeletNotReady"}]}),
            )]),
        ),
        case(
            "kubectl-json",
            Failing,
            JSON,
            pods(vec![pod(
                json!({"failed": 4, "conditions": [{"type": "Failed", "status": "True", "reason": "BackoffLimitExceeded"}]}),
            )]),
        ),
        case(
            "kubectl-json",
            Failing,
            JSON,
            pods(vec![waiting("initContainerStatuses", "CrashLoopBackOff")]),
        ),
        case(
            "kubectl-json",
            NotCovered,
            JSON,
            waiting("containerStatuses", "CrashLoopBackOff"),
        ),
        case("kubectl-json", Passing, JSON, healthy_pod()),
        case(
            "kubectl-json",
            Passing,
            JSON,
            pods(vec![
                healthy_pod(),
                pod(
                    json!({"phase": "Succeeded", "conditions": [{"type": "Ready", "status": "False", "reason": "PodCompleted"}], "containerStatuses": [{"name": "m", "ready": false, "state": {"terminated": {"exitCode": 0, "reason": "Completed"}}}]}),
                ),
                pod(
                    json!({"replicas": 2, "conditions": [{"type": "Available", "status": "True", "reason": "MinimumReplicasAvailable"}, {"type": "Progressing", "status": "True", "reason": "NewReplicaSetAvailable"}]}),
                ),
                pod(
                    json!({"conditions": [{"type": "MemoryPressure", "status": "False", "reason": "KubeletHasSufficientMemory"}, {"type": "DiskPressure", "status": "False", "reason": "KubeletHasNoDiskPressure"}, {"type": "Ready", "status": "True", "reason": "KubeletReady"}]}),
                ),
                pod(
                    json!({"succeeded": 1, "failed": 0, "conditions": [{"type": "Complete", "status": "True"}]}),
                ),
            ]),
        ),
        case(
            "llm-api-error",
            Failing,
            JSON,
            json!({"error": {"message": "Rate limit reached", "type": "rate_limit_error", "code": "rate_limit_exceeded"}}),
        ),
        case(
            "llm-api-error",
            Passing,
            JSON,
            json!({"id": "resp_1", "status": "completed", "error": null, "output": [{"type": "message", "content": [{"type": "output_text", "text": "The type error was caused by a missing code path."}]}]}),
        ),
        case(
            "mcp-jsonrpc-error",
            Failing,
            JSON,
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32000, "message": "Server is overloaded"}}),
        ),
        case(
            "mcp-jsonrpc-error",
            Failing,
            JSON,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true, "content": [{"type": "text", "text": "could not reach the API"}]}}),
        ),
        case(
            "mcp-jsonrpc-error",
            Passing,
            JSON,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": false, "content": [{"type": "text", "text": "0 errors found; error handling is covered"}]}}),
        ),
        case(
            "gh-actions-log",
            Failing,
            TEXT,
            "2026-08-18T14:02:11.1Z ##[group]Run make test\n2026-08-18T14:02:12.1Z ##[error]Process completed with exit code 2.\n",
        ),
        case(
            "gh-actions-log",
            Failing,
            TEXT,
            "2026-08-18T14:02:11.1Z ##[group]Run make test\n2026-08-18T14:02:12.1Z Process completed with exit code 127.\n",
        ),
        case(
            "gh-actions-log",
            Passing,
            TEXT,
            "2026-08-18T14:02:11.1Z ##[group]Run cargo test\n2026-08-18T14:02:12.1Z test reports_error_when_login_failed ... ok\n2026-08-18T14:02:12.2Z test result: ok. 12 passed; 0 failed; 0 ignored\n2026-08-18T14:02:12.3Z Process completed with exit code 0\n2026-08-18T14:02:12.4Z Post job cleanup.\n",
        ),
        case(
            "otel-ndjson",
            Failing,
            NDJSON,
            records(&[
                json!({"severityText": "INFO", "body": "ok"}),
                json!({"severityText": "ERROR", "body": "payment declined"}),
            ]),
        ),
        case(
            "otel-ndjson",
            Passing,
            NDJSON,
            records(&[
                json!({"severityText": "INFO", "body": "no errors found"}),
                json!({"severityText": "DEBUG", "body": "error handler registered"}),
            ]),
        ),
        case(
            "observe.ndjson.records",
            Failing,
            NDJSON,
            records(&[
                json!({"level": "info", "message": "ok"}),
                json!({"level": "error", "message": "payment declined"}),
            ]),
        ),
        case(
            "observe.ndjson.records",
            Passing,
            NDJSON,
            records(&[
                json!({"level": "info", "message": "done", "error": null, "status": 200}),
                json!({"level": "info", "message": "0 errors", "error": "", "status": 200}),
            ]),
        ),
        case(
            "terraform-plan",
            Failing,
            JSON,
            plan(
                json!([{"address": "a.b", "change": {"actions": ["delete", "create"], "before": {}, "after": {}}}]),
            ),
        ),
        case(
            "terraform-plan",
            Passing,
            JSON,
            plan(json!([
                {"address": "aws_s3_bucket.delete_me_not", "name": "replace", "change": {"actions": ["create"], "before": null, "after": {"on_failure": "continue"}}},
                {"address": "a.c", "change": {"actions": ["no-op"], "before": {}, "after": {}}}
            ])),
        ),
        case(
            "terraform-plan",
            Passing,
            JSON,
            json!({"format_version": "1.2", "terraform_version": "1.10.4", "planned_values": {"root_module": {}}}),
        ),
        case(
            "unified-diff",
            Failing,
            DIFF,
            "diff --git a/src/auth.rs b/src/auth.rs\n--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1,2 +1,1 @@\n-    verify_permission(user)?;\n     ok()\n",
        ),
        case(
            "unified-diff",
            Passing,
            DIFF,
            "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1,2 +1,2 @@\n-Author: someone\n+Authors: two people\n Welcome\n",
        ),
        case(
            "json.items.triage",
            Failing,
            JSON,
            json!({"items": [{"id": 1, "status": "ok"}, {"id": 2, "status": "failed", "error": "card declined"}]}),
        ),
        case(
            "json.items.triage",
            Passing,
            JSON,
            json!({"items": [{"id": 1, "status": "ok", "error": null}, {"id": 2, "status": "done", "error": "none", "error_rate": 0.02}]}),
        ),
        case("json.items.triage", Passing, JSON, json!({"total": 0})),
    ];
    for reason in [
        "CrashLoopBackOff",
        "ErrImagePull",
        "ImagePullBackOff",
        "CreateContainerConfigError",
        "InvalidImageName",
        "ErrImageNeverPull",
    ] {
        cases.push(case(
            "kubectl-json",
            Failing,
            JSON,
            pods(vec![healthy_pod(), waiting("containerStatuses", reason)]),
        ));
    }

    let failures = [
        "2026-01-01 ERROR checkout is down",
        "ERROR: checkout is down",
        "[ERROR] checkout is down",
        "ERROR:root:checkout is down",
        "2026-01-01T00:00:00Z\tERROR\tcheckout is down",
        "2026-01-01 12:00:00,1 ERROR [main] c.e.App - down",
        "time=1 level=error msg=\"checkout is down\"",
        "{\"level\":\"error\",\"msg\":\"checkout is down\"}",
        "2026-01-01 CRITICAL checkout is down",
        "FATAL checkout is down",
        "panic: runtime error: index out of range",
        "Kernel panic - not syncing",
        "Segmentation fault (core dumped)",
        "process exited: signal: 11, SIGSEGV: invalid memory reference",
        "Aborted (core dumped)",
        "java.lang.IllegalStateException: closed",
        "E0101 12:00:00.000000       1 reflector.go:1] Failed to watch",
    ];
    let healthy = "2026-01-01 INFO service started\n2026-01-01 INFO run finished: 0 errors, 0 failed\n2026-01-01 DEBUG entering critical section\n2026-01-01 INFO retry aborted=false\n2026-01-01 INFO no exception raised\n2026-01-01 INFO non-fatal notice handled\n2026-01-01 INFO ignored exceptions: 0\n2026-01-01 INFO warnings=0\nlevel=info msg=\"error handler ready\"\n2026-01-01 INFO panic mode disabled\n";
    for lens in ["logs", "observe.text.logs"] {
        cases.push(case(lens, Passing, TEXT, healthy));
        for failure in failures {
            let mut case = case(
                lens,
                Failing,
                TEXT,
                format!("2026-01-01 INFO start\n{failure}\n2026-01-01 INFO end\n"),
            );
            case.name = format!("{lens}: {failure}");
            cases.push(case);
        }
    }
    cases
}

struct Tool {
    lens: &'static str,
    health: Health,
    program: &'static str,
    stdout: &'static str,
    stderr: &'static str,
    exit: i32,
}

const TOOLS: &[Tool] = &[
    Tool {
        lens: "cargo-test",
        health: Failing,
        program: "cargo",
        exit: 101,
        stderr: "error: test failed, to rerun pass `--lib`\n",
        stdout: "running 1 test\ntest a ... FAILED\n\nfailures:\n\n---- a stdout ----\nthread 'a' panicked at src/lib.rs:3:5:\nassertion failed\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n",
    },
    Tool {
        lens: "cargo-test",
        health: Passing,
        program: "cargo",
        exit: 0,
        stderr: "   Compiling error-chain v0.1.0\n    Finished `test` profile\n",
        stdout: "running 2 tests\ntest reports_error_when_login_failed ... ok\ntest panics_on_failure - should panic ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored\n",
    },
    Tool {
        lens: "go-test",
        health: Failing,
        program: "go",
        exit: 1,
        stderr: "",
        stdout: "--- FAIL: TestX (0.00s)\n    x_test.go:9: want 1 got 2\nFAIL\nFAIL\texample.com/x\t0.01s\n",
    },
    Tool {
        lens: "go-test",
        health: Passing,
        program: "go",
        exit: 0,
        stderr: "",
        stdout: "=== RUN   TestReturnsErrorOnFailure\n--- PASS: TestReturnsErrorOnFailure (0.00s)\nPASS\nok  \texample.com/errors\t0.01s\n",
    },
    Tool {
        lens: "npm-test",
        health: Failing,
        program: "npm",
        exit: 1,
        stderr: "npm ERR! Test failed.  See above for more details.\n",
        stdout: "FAIL src/a.test.js\n  x adds (3 ms)\n    Expected: 3\nTests: 1 failed, 1 total\n",
    },
    Tool {
        lens: "npm-test",
        health: Passing,
        program: "npm",
        exit: 0,
        stderr: "",
        stdout: "PASS src/errors.test.js\n  \u{2713} throws an error when the request failed (3 ms)\nTests:       1 passed, 1 total\n",
    },
    Tool {
        lens: "pytest",
        health: Failing,
        program: "pytest",
        exit: 1,
        stderr: "",
        stdout: "F\n=== FAILURES ===\n___ test_a ___\n>   assert 1 == 2\nE   assert 1 == 2\ntest_a.py:3: AssertionError\n=== short test summary info ===\nFAILED test_a.py::test_a - assert 1 == 2\n1 failed in 0.01s\n",
    },
    Tool {
        lens: "pytest",
        health: Passing,
        program: "pytest",
        exit: 0,
        stderr: "",
        stdout: "test_a.py::test_error_when_login_failed PASSED\ntest_a.py::test_raises_exception PASSED\n=== 2 passed in 0.01s ===\n",
    },
    Tool {
        lens: "github-issues",
        health: Failing,
        program: "gh",
        exit: 1,
        stdout: "",
        stderr: "error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com\n",
    },
    Tool {
        lens: "github-issues",
        health: Passing,
        program: "gh",
        exit: 0,
        stderr: "",
        stdout: "[{\"number\":1,\"title\":\"Improve error messages\",\"state\":\"OPEN\"}]\n",
    },
    Tool {
        lens: "run.failures",
        health: Failing,
        program: "make",
        exit: 2,
        stdout: "building\n",
        stderr: "make: *** [all] Error 2\n",
    },
    Tool {
        lens: "run.failures",
        health: Passing,
        program: "make",
        exit: 0,
        stdout: "building\n0 errors, 0 warnings\n",
        stderr: "",
    },
    Tool {
        lens: "run.streams",
        health: Failing,
        program: "make",
        exit: 2,
        stdout: "building\n",
        stderr: "",
    },
    Tool {
        lens: "run.streams",
        health: Passing,
        program: "make",
        exit: 0,
        stdout: "building\n0 errors, 0 warnings\n",
        stderr: "",
    },
];

#[test]
fn every_bundled_lens_finds_failures_and_stays_quiet_on_healthy_reports() {
    let project = Project::new();
    let mut audited = BTreeMap::<&str, (bool, bool)>::new();
    let mut record = |lens: &'static str, health: Health| {
        let entry = audited.entry(lens).or_default();
        *(if health == Passing {
            &mut entry.1
        } else {
            &mut entry.0
        }) = true;
    };

    let cases = report_cases();
    std::thread::scope(|scope| {
        for chunk in cases.chunks(cases.len().div_ceil(8)) {
            scope.spawn(move || {
                let project = Project::new();
                for (index, case) in chunk.iter().enumerate() {
                    let envelope = project.observe(
                        &format!("report-{index}"),
                        &case.content,
                        &["--mime", case.mime, "--lens", case.lens],
                    );
                    judge(case.lens, case.health, &case.name, &envelope);
                    follow_suggestions(&project, &envelope);
                }
            });
        }
    });
    for case in &cases {
        record(case.lens, case.health);
    }

    for (index, tool) in TOOLS.iter().enumerate() {
        let directory = project.path().join(format!("tool-{index}"));
        fs::create_dir(&directory).unwrap();
        let program = directory.join(tool.program);
        fs::write(
            &program,
            format!(
                "#!/usr/bin/env python3\nimport json, sys\nsys.stdout.write(json.loads({:?}))\nsys.stderr.write(json.loads({:?}))\nsys.exit({})\n",
                json!(tool.stdout).to_string(),
                json!(tool.stderr).to_string(),
                tool.exit
            ),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let envelope = project.output(&[
            "run",
            "--lens",
            tool.lens,
            "--",
            program.to_str().unwrap(),
            "test",
        ]);
        let name = format!("{} {:?}", tool.lens, tool.health);
        judge(tool.lens, tool.health, &name, &envelope);
        follow_suggestions(&project, &envelope);
        record(tool.lens, tool.health);
    }

    // The one lens for a profiled source instead of a file or a command.
    let lens = "github.issues.triage";
    for (health, body) in [
        (
            Failing,
            json!({"errors": [{"message": "Something went wrong"}]}),
        ),
        (
            Passing,
            json!({"items": [{"number": 1, "title": "Improve error messages", "state": "open", "body": "Errors are vague."}]}),
        ),
    ] {
        let source = format!("issues-{health:?}").to_lowercase();
        let body = project.write(&format!("{source}.json"), &body.to_string());
        let add = [
            "source",
            "add-cli",
            &source,
            "--operation",
            "list_issues",
            "--read-only",
            "--",
        ];
        project.output(&[&add[..], &["cat", &body]].concat());
        let envelope = project.output(&[
            "call",
            &source,
            "list_issues",
            "--args",
            "{}",
            "--yes",
            "--lens",
            lens,
        ]);
        judge(lens, health, lens, &envelope);
        follow_suggestions(&project, &envelope);
        record(lens, health);
    }

    let bundled = fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/lenses"))
        .unwrap()
        .map(|entry| {
            let manifest = fs::read(entry.unwrap().path()).unwrap();
            let manifest: Value = serde_json::from_slice(&manifest).unwrap();
            manifest["id"].as_str().unwrap().to_string()
        })
        .collect::<Vec<_>>();
    for id in bundled {
        assert_eq!(
            audited.get(id.as_str()),
            Some(&(true, true)),
            "lens '{id}' needs a failing and a passing artifact in this test"
        );
    }
}
