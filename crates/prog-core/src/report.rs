//! Test and lint results inside generated reports (`prog observe`,
//! `prog recipe`): JUnit cases as a [`TestPopulation`], SARIF errors as lines.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::{
    FailedSources, ReadSource, TestPopulation,
    coding_provider::{
        js_source::{Inverted, inverted_tests},
        js_test::strip_ansi,
        repeated_title,
    },
};

/// Why a generated report cannot prove a fix although its cases pass.
const UNPROVEN: &str = "/report/unproven";
/// Why a report cannot list everything that ran: it is cut off, or its own
/// totals disagree with its cases. Written by the parser.
const INCOMPLETE: &str = "/report/incomplete";

/// The tool a report recipe ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportTool {
    Vitest,
    Playwright,
    Bun,
    Deno,
    /// Ruff, Biome, and Semgrep write SARIF.
    Linter,
}

/// What `prog recipe` knows about the command that wrote a report.
pub struct GeneratedReport<'a> {
    pub tool: ReportTool,
    /// The `/command` fields of the command's own capture.
    pub command: Value,
    pub stdout: &'a str,
    /// The report as written.
    pub text: &'a str,
    pub read_source: ReadSource<'a>,
}

/// Attach the command's outcome to the payload of a report it generated, and
/// decide whether the report can prove a fix. Returns whether it can.
///
/// JUnit has no field for a retry or for a test that is expected to fail, so
/// a pass in it is only worth what the tool shows elsewhere: Bun writes one
/// case per attempt, Deno and Playwright print a summary with a `flaky`
/// count, Playwright writes a `fail` property. Vitest shows neither.
pub fn attach_report_command(payload: &mut Value, report: GeneratedReport<'_>) -> bool {
    let unproven = unproven(payload, &report);
    let proven = unproven.is_none();
    let mut facts = json!({ "unproven": unproven });
    if let Some(reason) = incomplete_report(payload) {
        facts["incomplete"] = json!(reason);
    }
    if let Some(payload) = payload.as_object_mut() {
        payload.insert("command".to_string(), report.command);
        payload.insert("report".to_string(), facts);
    }
    proven
}

fn unproven(payload: &mut Value, report: &GeneratedReport<'_>) -> Option<String> {
    let failures = match report.tool {
        // A linter also exits 1 for warnings, and may exit 0 with errors.
        ReportTool::Linter => sarif_results(payload).count() as u64,
        _ => {
            let end = report.text.trim_end();
            if !end.ends_with("</testsuites>") && !end.ends_with("</testsuite>") {
                return Some("the report is cut off".to_string());
            }
            if let Some(reason) = incomplete_report(payload) {
                return Some(reason.to_string());
            }
            // The command is attached later, so this counts the cases alone.
            junit_population(payload)?.failing.unwrap_or(0)
        }
    };
    let succeeded = report.command["success"] == json!(true);
    if succeeded && failures > 0 && report.tool != ReportTool::Linter {
        return Some("the command succeeded but its report lists failures".to_string());
    }
    if !succeeded && failures == 0 {
        return Some("the command failed but its report lists no failure".to_string());
    }
    if !succeeded && report.command["exit_code"] != json!(1) {
        return Some("the command ended abnormally, so its report may be incomplete".to_string());
    }
    let summary = strip_ansi(report.stdout);
    let mut summary = summary.lines().map(str::trim);
    match report.tool {
        ReportTool::Vitest => Some(
            "Vitest's JUnit report does not show retried tests; compare runs of `vitest run --reporter=json` instead"
                .to_string(),
        ),
        ReportTool::Playwright if report.text.contains("<property name=\"fail\"") => Some(
            "a test marked `test.fail()` counts as passed while it still fails".to_string(),
        ),
        ReportTool::Playwright => {
            retries(summary.find_map(|line| {
                let is = |what: &str| {
                    line.split_once(' ').is_some_and(|(count, rest)| {
                        count.parse::<u64>().is_ok()
                            && rest.strip_prefix(what).is_some_and(|rest| {
                                rest.is_empty() || rest.starts_with(" (")
                            })
                    })
                };
                // Playwright prints `1 flaky` before `3 passed (1.2s)`.
                if is("flaky") {
                    Some(true)
                } else {
                    is("passed").then_some(false)
                }
            }))
        }
        ReportTool::Deno => retries(summary.rev().find_map(|line| {
            let (outcome, counts) = line.split_once(" | ")?;
            (matches!(outcome, "ok" | "FAILED") && counts.contains(" passed | "))
                .then(|| counts.contains(" flaky"))
        })),
        ReportTool::Bun => mark_inverted_cases(payload, report.read_source),
        // An error is also gone when its file is: see `failed_sources`.
        ReportTool::Linter => incomplete_sarif(payload)
            .then(|| "the linter reports that it could not check everything".to_string()),
    }
}

fn retries(flaky: Option<bool>) -> Option<String> {
    match flaky {
        Some(false) => None,
        Some(true) => Some("tests passed only when they were retried".to_string()),
        None => Some("the output has no summary, so retries cannot be ruled out".to_string()),
    }
}

/// Bun writes a `test.failing` test that still fails as a plain pass. Mark
/// those cases, or say why the test files leave it open.
fn mark_inverted_cases(payload: &mut Value, read_source: ReadSource<'_>) -> Option<String> {
    let mut files = BTreeMap::<String, Inverted>::new();
    for case in payload.get_mut("testcases")?.as_array_mut()? {
        if case["status"] != "passed" {
            continue;
        }
        let Some(file) = case["file"].as_str().map(ToOwned::to_owned) else {
            return Some("a test case does not name its file".to_string());
        };
        let inverted = files.entry(file).or_insert_with_key(|file| {
            read_source(file).map_or(Inverted::Unknown, |source| inverted_tests(&source))
        });
        match inverted {
            Inverted::Unknown => {
                return Some(
                    "a test file marks tests as expected to fail, or cannot be read".to_string(),
                );
            }
            Inverted::Titles(titles) => {
                if case["name"]
                    .as_str()
                    .is_some_and(|name| titles.contains(name))
                {
                    case["inverted"] = json!(true);
                }
            }
        }
    }
    None
}

/// The results in a JUnit payload.
#[derive(Default)]
struct CaseResults {
    /// The status of each test, named `file > suite > test` like the ids the
    /// Jest, Vitest, and Bun providers use.
    tests: BTreeMap<String, String>,
    skipped_tests: Vec<String>,
    passed: u64,
    failed: u64,
    executed: u64,
    unnamed_failures: u64,
}

fn case_results(payload: &Value) -> Option<CaseResults> {
    let command_succeeded = payload.pointer("/command/success") == Some(&Value::Bool(true));
    let mut results = CaseResults::default();
    let mut cases = BTreeMap::<String, Vec<&str>>::new();
    for case in payload.get("testcases")?.as_array()? {
        let status = case.get("status").and_then(Value::as_str)?;
        let status = match status {
            "passed" if case.get("flaky") == Some(&Value::Bool(true)) => "flaky",
            "passed" if case.get("inverted") == Some(&Value::Bool(true)) => "xfailed",
            _ => status,
        };
        match case_id(case) {
            Some(id) => cases.entry(id).or_default().push(status),
            None if matches!(status, "failed" | "error") => results.unnamed_failures += 1,
            None => {}
        }
    }
    for (id, statuses) in cases {
        if command_succeeded && is_retried_pass(&statuses) {
            results.passed += 1;
            results.executed += 1;
            results.tests.insert(id, "flaky".to_string());
            continue;
        }
        let id = match statuses.len() {
            1 => id,
            count => repeated_title(&id, count),
        };
        for status in &statuses {
            match *status {
                "skipped" => results.skipped_tests.push(id.clone()),
                "incomplete" => {}
                status => {
                    results.executed += 1;
                    results.passed += u64::from(matches!(status, "passed" | "flaky"));
                    results.failed += u64::from(matches!(status, "failed" | "error"));
                }
            }
        }
        results.tests.insert(id, worst(&statuses).to_string());
    }
    Some(results)
}

/// How many cases of a JUnit payload passed and failed.
pub(crate) fn case_counts(payload: &Value) -> Option<(u64, u64)> {
    let results = case_results(payload)?;
    Some((results.passed, results.failed + results.unnamed_failures))
}

pub(crate) fn junit_population(payload: &Value) -> Option<TestPopulation> {
    if !is_junit(payload) {
        return None;
    }
    let results = case_results(payload)?;
    let count = |wanted: &[&str]| {
        let statuses = results.tests.values();
        statuses
            .filter(|status| wanted.contains(&status.as_str()))
            .count() as u64
    };
    let mut failing = count(&["failed", "error"]) + results.unnamed_failures;
    if failing == 0 && payload.pointer("/command/success") == Some(&Value::Bool(false)) {
        // Something failed that the report does not name.
        failing = 1;
    }
    let names_every_test_that_ran =
        count(&["incomplete"]) == 0 && incomplete_report(payload).is_none();
    Some(TestPopulation {
        executed: Some(results.executed),
        failing: Some(failing),
        skipped: Some(results.skipped_tests.len() as u64),
        skipped_tests: results.skipped_tests,
        warnings: payload
            .pointer(UNPROVEN)
            .and_then(Value::as_str)
            .or_else(|| incomplete_report(payload))
            .map(ToOwned::to_owned)
            .into_iter()
            .collect(),
        // Every case is listed, unless the report was cut off.
        names_every_test_that_ran,
        one_package: false,
        tests: results.tests,
    })
}

/// The parser's reason why a JUnit report does not list everything that ran.
/// Any other payload may be a user's own document with a `report` key.
pub(crate) fn incomplete_report(payload: &Value) -> Option<&str> {
    if !is_junit(payload) {
        return None;
    }
    payload.pointer(INCOMPLETE).and_then(Value::as_str)
}

fn is_junit(payload: &Value) -> bool {
    payload.get("format").and_then(Value::as_str) == Some("junit_xml")
}

/// Bun writes one case per attempt. When the command succeeded, a pass after a
/// failure is a retry. Any other cases with one name are taken as different
/// tests, because nothing in the report says that they are attempts.
fn is_retried_pass(statuses: &[&str]) -> bool {
    matches!(worst(statuses), "failed" | "error") && statuses.last() == Some(&"passed")
}

fn worst<'a>(statuses: &[&'a str]) -> &'a str {
    let severity = |status: &str| match status {
        "error" => 5,
        "failed" => 4,
        "incomplete" => 3,
        "skipped" => 2,
        "passed" => 0,
        _ => 1,
    };
    statuses
        .iter()
        .copied()
        .max_by_key(|status| severity(status))
        .unwrap_or("incomplete")
}

fn case_id(case: &Value) -> Option<String> {
    let text = |key: &str| {
        case.get(key)
            .and_then(Value::as_str)
            .map(|value| value.trim_start_matches("./"))
            .filter(|value| !value.is_empty())
    };
    let name = text("name")?;
    let mut parts = Vec::new();
    for part in [text("file"), text("classname")].into_iter().flatten() {
        if parts.last() != Some(&part) {
            parts.push(part);
        }
    }
    parts.push(name);
    let id = parts.join(" > ");
    Some(match text("project") {
        Some(project) => format!("[{project}] {id}"),
        None => id,
    })
}

/// The path of the first failed case or SARIF error of a report.
pub(crate) fn failing_report_item(payload: &Value) -> Option<String> {
    if let Some(cases) = payload.get("testcases").and_then(Value::as_array) {
        return cases
            .iter()
            .position(|case| matches!(case["status"].as_str(), Some("failed" | "error")))
            .map(|index| format!("/testcases/{index}"));
    }
    let runs = payload.get("runs")?.as_array()?;
    runs.iter().enumerate().find_map(|(run, value)| {
        let rules = SarifRules::new(value);
        value["results"]
            .as_array()?
            .iter()
            .position(|result| rules.level(result) == "error" && !is_suppressed(result))
            .map(|result| format!("/runs/{run}/results/{result}"))
    })
}

/// Unsuppressed SARIF results at level `error`: how many, and the first as
/// `a.py:1:8: error[F401]: message`.
pub(crate) fn sarif_errors(payload: &Value) -> (usize, Option<String>) {
    let mut count = 0;
    let mut first = None;
    for (result, _) in sarif_results(payload).filter(|(_, level)| *level == "error") {
        count += 1;
        first.get_or_insert_with(|| sarif_line(result));
    }
    (count, first)
}

/// SARIF's own account of a run that stopped or skipped files.
fn incomplete_sarif(payload: &Value) -> bool {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    list(&payload["runs"])
        .iter()
        .flat_map(|run| list(&run["invocations"]))
        .any(|invocation| {
            invocation["executionSuccessful"] == false
                || list(&invocation["toolExecutionNotifications"])
                    .iter()
                    .any(|notice| matches!(notice["level"].as_str(), Some("error" | "warning")))
        })
}

/// The files of the results that failed the run: the errors, or everything
/// when a linter failed for its warnings.
pub(crate) fn sarif_error_files(payload: &Value) -> FailedSources {
    let mut files = FailedSources::default();
    let errors_only = sarif_errors(payload).0 > 0;
    for (result, _) in sarif_results(payload).filter(|(_, level)| !errors_only || *level == "error")
    {
        match result
            .pointer("/locations/0/physicalLocation/artifactLocation/uri")
            .and_then(Value::as_str)
        {
            Some(uri) => files.paths.push(uri.to_string()),
            None => files.unlocated = true,
        }
    }
    files.paths.sort();
    files.paths.dedup();
    files
}

/// A suppression that is under review or rejected does not count.
fn is_suppressed(result: &Value) -> bool {
    result["suppressions"]
        .as_array()
        .is_some_and(|suppressions| {
            !suppressions.is_empty()
                && suppressions.iter().all(|one| {
                    one["status"]
                        .as_str()
                        .is_none_or(|status| status == "accepted")
                })
        })
}

/// Results of any level that the source does not suppress, with their level.
fn sarif_results(payload: &Value) -> impl Iterator<Item = (&Value, &str)> {
    let runs = payload["runs"].as_array().into_iter().flatten();
    runs.flat_map(|run| {
        let rules = SarifRules::new(run);
        let results = run["results"].as_array().into_iter().flatten();
        results.map(move |result| (result, rules.level(result)))
    })
    .filter(|(result, _)| !is_suppressed(result))
}

/// The rules of a SARIF run. A result may leave its level to its rule.
pub(crate) struct SarifRules<'a> {
    driver: Option<&'a Value>,
    extensions: &'a [Value],
    /// Default levels by rule id. `error` wins between rules of one id.
    levels: BTreeMap<&'a str, Option<&'a str>>,
}

impl<'a> SarifRules<'a> {
    pub(crate) fn new(run: &'a Value) -> Self {
        let driver = run.pointer("/tool/driver");
        let extensions = run
            .pointer("/tool/extensions")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let mut levels = BTreeMap::new();
        for rule in driver
            .into_iter()
            .chain(extensions)
            .filter_map(|component| component.get("rules")?.as_array())
            .flatten()
        {
            if let Some(id) = rule.get("id").and_then(Value::as_str)
                && levels.get(id) != Some(&Some("error"))
            {
                levels.insert(id, default_level(rule));
            }
        }
        Self {
            driver,
            extensions,
            levels,
        }
    }

    /// The level of `result`: its own, its rule's default, or `warning`. A
    /// result that is not a failure (`kind: pass`) has the level `none`.
    pub(crate) fn level(&self, result: &'a Value) -> &'a str {
        let text = |pointer: &str| result.pointer(pointer).and_then(Value::as_str);
        if let Some(level) = text("/level") {
            return level;
        }
        if text("/kind").is_some_and(|kind| kind != "fail") {
            return "none";
        }
        let level = match self.indexed(result) {
            Some(rule) => default_level(rule),
            None => text("/ruleId").or_else(|| text("/rule/id")).and_then(|id| {
                // `CA1000/1` is a part of rule `CA1000`.
                let parent = || self.levels.get(id.rsplit_once('/')?.0);
                self.levels.get(id).or_else(parent).copied().flatten()
            }),
        };
        level.unwrap_or("warning")
    }

    /// The rule a result names by its position.
    fn indexed(&self, result: &Value) -> Option<&'a Value> {
        let index = |value: &Value| value.as_u64().and_then(|index| usize::try_from(index).ok());
        let rule = result
            .get("ruleIndex")
            .and_then(index)
            .or_else(|| index(result.pointer("/rule/index")?))?;
        let component = match result.pointer("/rule/toolComponent") {
            None => self.driver?,
            Some(named) => match named.get("index").and_then(index) {
                Some(position) => self.extensions.get(position)?,
                None => self
                    .driver
                    .into_iter()
                    .chain(self.extensions)
                    .find(|component| {
                        ["guid", "name"]
                            .iter()
                            .any(|key| named[key].is_string() && named[key] == component[key])
                    })?,
            },
        };
        component.get("rules")?.get(rule)
    }
}

fn default_level(rule: &Value) -> Option<&str> {
    rule.pointer("/defaultConfiguration/level")?.as_str()
}

fn sarif_line(result: &Value) -> String {
    let location = result.pointer("/locations/0/physicalLocation");
    let field = |pointer: &str| location.and_then(|location| location.pointer(pointer));
    let mut line = String::new();
    if let Some(uri) = field("/artifactLocation/uri").and_then(Value::as_str) {
        line.push_str(uri.trim_start_matches("file://"));
        for pointer in ["/region/startLine", "/region/startColumn"] {
            if let Some(number) = field(pointer).and_then(Value::as_u64) {
                line.push_str(&format!(":{number}"));
            }
        }
        line.push_str(": ");
    }
    line.push_str("error");
    if let Some(rule) = result.get("ruleId").and_then(Value::as_str) {
        line.push_str(&format!("[{rule}]"));
    }
    if let Some(message) = result.pointer("/message/text").and_then(Value::as_str) {
        line.push_str(&format!(": {message}"));
    }
    line
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn population(success: bool, cases: Value) -> TestPopulation {
        TestPopulation::from_payload(&json!({
            "format": "junit_xml",
            "command": {"success": success},
            "testcases": cases,
        }))
        .unwrap()
    }

    #[test]
    fn junit_cases_become_one_test_per_name_with_attempts_merged() {
        let cases = json!([
            {"name": "a", "classname": "d", "file": "x.test.ts", "status": "failed"},
            {"name": "a", "classname": "d", "file": "x.test.ts", "status": "passed"},
            {"name": "b", "classname": "x.test.ts", "file": "x.test.ts", "status": "skipped"},
            {"name": "c", "classname": "./y_test.ts", "status": "passed", "flaky": true},
            {"name": null, "status": "error"},
        ]);
        let passed = population(true, cases.clone());
        let names = passed
            .tests
            .iter()
            .map(|(id, status)| format!("{id}={status}"));
        assert_eq!(
            names.collect::<Vec<_>>(),
            [
                "x.test.ts > b=skipped",
                "x.test.ts > d > a=flaky",
                "y_test.ts > c=flaky"
            ]
        );
        assert_eq!((passed.executed, passed.failing), (Some(2), Some(1)));
        assert_eq!(passed.skipped_tests, ["x.test.ts > b"]);
        // Without a successful command nothing says that the cases are attempts
        // of one test, and the pass does not hide the failure.
        let failed = population(false, cases);
        let shared = "x.test.ts > d > a [2 tests with this title]";
        assert_eq!(failed.tests[shared], "failed");
        assert_eq!(failed.executed, Some(3));
    }

    #[test]
    fn a_generated_report_proves_only_what_its_tool_shows() {
        struct Case {
            tool: ReportTool,
            exit_code: i64,
            stdout: &'static str,
            text: &'static str,
            statuses: &'static [&'static str],
            source: Option<&'static str>,
            unproven: Option<&'static str>,
        }
        const DONE: &str = "<testsuites></testsuites>\n";
        let bun = Case {
            tool: ReportTool::Bun,
            exit_code: 0,
            stdout: "",
            text: DONE,
            statuses: &["passed"],
            source: Some("test('a', f)"),
            unproven: None,
        };
        let cases = [
            Case {
                source: None,
                unproven: Some("cannot be read"),
                ..bun
            },
            Case {
                source: Some("test.failing(name, f)"),
                unproven: Some("expected to fail"),
                ..bun
            },
            Case {
                text: "<testsuites><testsuite>",
                unproven: Some("cut off"),
                ..bun
            },
            Case {
                statuses: &["failed"],
                unproven: Some("succeeded but"),
                ..bun
            },
            Case {
                exit_code: 1,
                unproven: Some("lists no failure"),
                ..bun
            },
            Case {
                exit_code: 1,
                statuses: &["failed", "passed"],
                ..bun
            },
            Case {
                exit_code: 137,
                statuses: &["failed"],
                unproven: Some("abnormally"),
                ..bun
            },
            Case {
                tool: ReportTool::Vitest,
                unproven: Some("retried"),
                ..bun
            },
            Case {
                tool: ReportTool::Deno,
                unproven: Some("no summary"),
                ..bun
            },
            Case {
                tool: ReportTool::Deno,
                stdout: "\u{1b}[32mok\u{1b}[0m | 2 passed | 0 failed (9ms)\n",
                ..bun
            },
            Case {
                tool: ReportTool::Deno,
                stdout: "ok | 9 passed | 0 failed (1ms)\nok | 2 passed | 0 failed | 1 flaky (9ms)\n",
                unproven: Some("retried"),
                ..bun
            },
            Case {
                tool: ReportTool::Playwright,
                stdout: "  2 passed (1.2s)\n",
                ..bun
            },
            Case {
                tool: ReportTool::Playwright,
                stdout: "  1 flaky\n    a.spec.js:2:1 › a ───\n  2 passed (1.2s)\n",
                unproven: Some("retried"),
                ..bun
            },
            Case {
                tool: ReportTool::Playwright,
                stdout: "  2 passed (1.2s)\n",
                text: "<testsuites><property name=\"fail\" value=\"\"></testsuites>",
                unproven: Some("test.fail()"),
                ..bun
            },
            Case {
                tool: ReportTool::Linter,
                text: "{}",
                ..bun
            },
            Case {
                tool: ReportTool::Linter,
                text: "{}",
                exit_code: 1,
                unproven: Some("lists no failure"),
                ..bun
            },
            bun,
        ];
        for case in cases {
            let records = case
                .statuses
                .iter()
                .enumerate()
                .map(|(index, status)| {
                    json!({"name": format!("t{index}"), "file": "a.test.ts", "status": status})
                })
                .collect::<Vec<_>>();
            let mut payload = json!({"format": "junit_xml", "testcases": records});
            let proven = attach_report_command(
                &mut payload,
                GeneratedReport {
                    tool: case.tool,
                    command: json!({"success": case.exit_code == 0, "exit_code": case.exit_code}),
                    stdout: case.stdout,
                    text: case.text,
                    read_source: &|_| case.source.map(ToOwned::to_owned),
                },
            );
            let reason = payload["report"]["unproven"].as_str();
            assert_eq!(
                proven,
                case.unproven.is_none(),
                "{:?} {reason:?}",
                case.tool
            );
            assert!(
                reason.unwrap_or("").contains(case.unproven.unwrap_or("")),
                "{reason:?}"
            );
        }
    }

    #[test]
    fn a_report_cut_inside_a_case_does_not_name_every_test() {
        let mut short = json!({
            "format": "junit_xml",
            "testcases": [{"name": "a", "status": "passed"}],
            "report": {"incomplete": "declares 2 tests but lists 1"},
        });
        let tests = TestPopulation::from_payload(&short).unwrap();
        assert!(!tests.names_every_test_that_ran);
        assert_eq!(tests.warnings, ["declares 2 tests but lists 1"]);
        // Only the parser writes that field; a document may own the key.
        short["format"] = json!("json");
        assert_eq!(incomplete_report(&short), None);
        let cut = population(true, json!([{"name": "a", "status": "incomplete"}]));
        assert!(!cut.names_every_test_that_ran);
        assert_eq!(cut.executed, Some(0));
    }

    #[test]
    fn only_unsuppressed_sarif_errors_count() {
        let result = |level: &str, extra: Value| {
            let mut result = json!({"ruleId": "R", "level": level, "message": {"text": "m"}});
            result
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            result
        };
        let payload = json!({"version": "2.1.0", "runs": [{"results": [
            result("warning", json!({})),
            result("error", json!({"suppressions": [{"kind": "inSource"}]})),
            result("error", json!({})),
        ]}]});
        assert_eq!(sarif_errors(&payload), (1, Some("error[R]: m".to_string())));
        assert_eq!(
            failing_report_item(&payload).as_deref(),
            Some("/runs/0/results/2")
        );
        assert_eq!(sarif_errors(&json!({"runs": 1})), (0, None));
        assert!(!incomplete_sarif(&payload));
        for invocation in [
            json!({"executionSuccessful": false}),
            json!({"executionSuccessful": true, "toolExecutionNotifications": [{"level": "warning"}]}),
        ] {
            assert!(incomplete_sarif(
                &json!({"runs": [{"invocations": [invocation]}]})
            ));
        }
    }
}
