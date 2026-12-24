//! Bounded, pure normalization for the first coding-loop providers.
//!
//! Providers add deterministic structure to an already captured command. They
//! never execute a tool and their failure never replaces the original bytes.

use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use invocation::comparison_argv;
pub use js_source::ReadSource;

use crate::SelectionCoverage;

mod bun_test;
mod go_test;
mod invocation;
pub(crate) mod js_source;
pub(crate) mod js_test;
mod libtest;
pub(crate) mod node_test;
mod playwright;
mod pytest_text;
pub(crate) mod unittest;
mod verification;

const MAX_PROVIDER_BYTES: usize = 1024 * 1024;
const MAX_PROVIDER_LINES: usize = 10_000;
/// Full records in `tests` and `diagnostics`. Tests beyond it are kept by name
/// in [`MORE_TESTS`].
const MAX_PROVIDER_ITEMS: usize = 512;
/// Tests one run may name; no run can print more lines than are read.
const MAX_PROVIDER_TESTS: usize = MAX_PROVIDER_LINES;
const MAX_PROVIDER_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_MESSAGE_CHARS: usize = 2_048;

/// `/provider/normalized` marker (#308): the run named every test it ran and
/// every harness, package, or file that started also finished. Only then is a
/// test absent from its names provably never reached.
pub const NAMES_EVERY_TEST_THAT_RAN: &str = "names_every_test_that_ran";

/// `/provider/normalized` marker: Cargo's rerun hints name no package, so the
/// invocation selected one package and `tests/it.rs` names one test binary.
pub(crate) const ONE_PACKAGE: &str = "one_package";

/// `/provider/normalized` reason why the results a run names may not be the
/// runner's own (uncaptured output, a binary that never reported). Such a run
/// proves nothing about a test it names as passing.
pub const UNRELIABLE_RESULTS: &str = "unreliable_results";

/// `/provider/normalized` key: why a run that shows no failure is still not
/// `clean`.
pub(crate) const UNPROVEN_RUN: &str = "unproven_run";

/// `/provider/normalized` counts of `failures` and `results` in the runner's
/// summary beyond one per test (failed subtests, failed teardowns).
pub(crate) const REPEATED: &str = "repeated";

/// `/provider/normalized` tests beyond the full records: their identities by
/// status, one per line. Failing tests get the full records first.
pub(crate) const MORE_TESTS: &str = "more_tests";

/// Files a failed build names in its errors, when the provider keeps no
/// diagnostics with spans. An error in a file that is deleted is not fixed.
pub(crate) const FAILED_SOURCES: &str = "failed_sources";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CodingProviderLimits {
    pub max_input_bytes: u64,
    pub max_lines: u64,
    pub max_items: u64,
    pub max_output_bytes: u64,
    pub input_bytes: u64,
    pub lines_examined: u64,
    pub items_emitted: u64,
    pub output_bytes: u64,
    pub bound_hit: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CodingProviderResult {
    pub schema: String,
    pub provider: String,
    pub input_format: String,
    pub match_confidence: f64,
    /// Whether the provider normalized all captured input within its bounds.
    /// This says nothing about whether the command selected every relevant
    /// test; that proof belongs exclusively to `selection.exhaustive`.
    pub complete: bool,
    pub selection: SelectionCoverage,
    pub limits: CodingProviderLimits,
    pub normalized: Value,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy)]
struct InputLine<'a> {
    stream: &'static str,
    number: usize,
    text: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct NormalizedTest {
    node_id: String,
    status: String,
    /// The Cargo test binary that ran it (`calc tests/it.rs`): libtest ids
    /// repeat across binaries, so the id alone does not name a test.
    #[serde(skip_serializing_if = "Option::is_none")]
    harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    evidence_stream: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence_line: Option<u64>,
    /// Pointer within the parsed report in `evidence_stream`, not a text line.
    #[serde(skip_serializing_if = "Option::is_none")]
    report_pointer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct NormalizedSpan {
    path: String,
    line: u64,
    column: u64,
    primary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct NormalizedDiagnostic {
    severity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic_code: Option<String>,
    message: String,
    spans: Vec<NormalizedSpan>,
    evidence_stream: &'static str,
    evidence_line: u64,
}

/// Normalize captured output for the two deliberately supported provider
/// families. The interface is pure over argv, captured text, and the observed
/// process exit code. An absent exit code cannot establish completion.
pub fn normalize_coding_output(
    argv: &[String],
    stdout: &str,
    stderr: &str,
    capture_complete: bool,
    exit_code: Option<i32>,
) -> Option<CodingProviderResult> {
    normalize_coding_output_in(
        None,
        argv,
        stdout,
        stderr,
        capture_complete,
        exit_code,
        &|_| None,
    )
}

/// [`normalize_coding_output`] for a command that ran in `cwd`. Runners that
/// report absolute test file paths (Jest, Vitest) get ids relative to it, so
/// receipts name tests instead of directories. `read_source` returns a test
/// file named by a report, for facts the report leaves out (`test.fails` in
/// Vitest).
pub fn normalize_coding_output_in(
    cwd: Option<&str>,
    argv: &[String],
    stdout: &str,
    stderr: &str,
    capture_complete: bool,
    exit_code: Option<i32>,
    read_source: ReadSource<'_>,
) -> Option<CodingProviderResult> {
    let (lines, input_bytes, bound_hit) = bounded_lines(stdout, stderr);
    let mut result = match provider_kind(argv)? {
        ProviderKind::Unittest { args } => {
            let (mut result, completion) = unittest::normalize(
                args,
                &lines,
                input_bytes,
                bound_hit,
                capture_complete,
                exit_code,
            );
            verification::apply_completion(&mut result, completion);
            return Some(result);
        }
        ProviderKind::JsTest { launch } => {
            let normalized = js_test::normalize(
                &launch,
                cwd,
                read_source,
                stdout,
                &lines,
                input_bytes,
                bound_hit,
                capture_complete,
                exit_code,
            );
            // A `test` script that is not Jest or Vitest may be Playwright,
            // Bun, or Node; each claims the run only when it recognizes it.
            let (mut result, completion) = match (normalized, &launch) {
                (Some(normalized), _) => normalized,
                (None, js_test::Launch::Script(program, args)) => script_runner(
                    program,
                    args,
                    stdout,
                    &lines,
                    input_bytes,
                    bound_hit,
                    capture_complete,
                    exit_code,
                )?,
                (None, js_test::Launch::Direct(..)) => return None,
            };
            verification::apply_completion(&mut result, completion);
            return Some(result);
        }
        ProviderKind::PackageScript { program, args } => {
            let (mut result, completion) = script_runner(
                program,
                args,
                stdout,
                &lines,
                input_bytes,
                bound_hit,
                capture_complete,
                exit_code,
            )?;
            verification::apply_completion(&mut result, completion);
            return Some(result);
        }
        ProviderKind::Playwright { args } => {
            let (mut result, completion) = playwright::normalize(
                &playwright::Launch::Direct(args),
                stdout,
                &lines,
                input_bytes,
                bound_hit,
                capture_complete,
                exit_code,
            )?;
            verification::apply_completion(&mut result, completion);
            return Some(result);
        }
        ProviderKind::BunTest { args } => {
            let (mut result, completion) = bun_test::normalize(
                &bun_test::Launch::Direct(args),
                &lines,
                input_bytes,
                bound_hit,
                capture_complete,
                exit_code,
            )?;
            verification::apply_completion(&mut result, completion);
            return Some(result);
        }
        ProviderKind::NodeTest { args } => {
            let (mut result, completion) = node_test::normalize(
                &node_test::Launch::Direct(args),
                &lines,
                input_bytes,
                bound_hit,
                capture_complete,
                exit_code,
            );
            verification::apply_completion(&mut result, completion);
            return Some(result);
        }
        ProviderKind::GoTest { args } => {
            let (mut result, completion) = go_test::normalize(
                args,
                &lines,
                input_bytes,
                bound_hit,
                capture_complete,
                exit_code,
            );
            verification::apply_completion(&mut result, completion);
            return Some(result);
        }
        ProviderKind::Pytest { args } => normalize_pytest(
            args,
            stdout,
            stderr,
            &lines,
            input_bytes,
            bound_hit,
            capture_complete,
        ),
        ProviderKind::CargoRust { program, args } => normalize_cargo_rust(
            program,
            args,
            &lines,
            input_bytes,
            bound_hit,
            capture_complete,
        ),
    };
    verification::constrain_completion(&mut result, argv, stdout, stderr, exit_code);
    Some(result)
}

/// A package script (`npm test`, `npm run e2e`) whose runner only its output
/// reveals: Playwright first, then Bun, then Node. `None` when none of them
/// recognizes it.
#[allow(clippy::too_many_arguments)]
fn script_runner(
    program: &str,
    args: &[String],
    stdout: &str,
    lines: &[InputLine<'_>],
    input_bytes: usize,
    bound_hit: bool,
    capture_complete: bool,
    exit_code: Option<i32>,
) -> Option<(CodingProviderResult, verification::Completion)> {
    playwright::normalize(
        &playwright::Launch::Script(program, args),
        stdout,
        lines,
        input_bytes,
        bound_hit,
        capture_complete,
        exit_code,
    )
    .or_else(|| {
        bun_test::normalize(
            &bun_test::Launch::Script(program, args),
            lines,
            input_bytes,
            bound_hit,
            capture_complete,
            exit_code,
        )
    })
    .or_else(|| {
        let (launch, start) = node_test::script_run(lines)?;
        Some(node_test::normalize(
            &launch,
            &lines[start..],
            input_bytes,
            bound_hit,
            capture_complete,
            exit_code,
        ))
    })
}

/// Whether a package script that exited 0 may still hold a failure prog did
/// not read: its output was cut off or passed prog's limits, and its command is
/// not one whose exit code prog can trust (`jest || true`, or a command the
/// package manager did not print). `provider_complete` is the recognized
/// provider's own answer.
pub(crate) fn script_may_hide_a_failure(
    argv: &[String],
    stdout: &str,
    stderr: &str,
    truncated: bool,
    provider_complete: Option<bool>,
) -> bool {
    let is_script = matches!(
        provider_kind(argv),
        Some(
            ProviderKind::PackageScript { .. }
                | ProviderKind::JsTest {
                    launch: js_test::Launch::Script(..)
                }
        )
    );
    if !is_script || provider_complete.unwrap_or(!truncated && !bounded_lines(stdout, stderr).2) {
        return false;
    }
    let commands = printed_commands(stdout)
        .chain(printed_commands(stderr))
        .collect::<Vec<_>>();
    let unreadable = |command: &&str| node_test::script_steps(command).is_none();
    match provider_complete {
        Some(_) => commands.is_empty() || commands.iter().any(unreadable),
        // The summary that shows which runner it was may be what is missing.
        None => commands
            .iter()
            .filter(|command| unreadable(command))
            .any(|command| names_test_runner(command)),
    }
}

/// The commands package managers print before they run them: `$ jest`, or
/// `> jest` below a line that names the script.
fn printed_commands(text: &str) -> impl Iterator<Item = &str> {
    let mut script_named = false;
    text.lines().filter_map(move |line| {
        let below_name = std::mem::replace(&mut script_named, line.starts_with("> "));
        line.strip_prefix("$ ")
            .or_else(|| line.strip_prefix("> ").filter(|_| below_name))
            .map(str::trim_end)
    })
}

fn names_test_runner(command: &str) -> bool {
    node_test::names_node_test(command)
        || node_test::command_words(command)
            .any(|word| matches!(word, "jest" | "vitest" | "playwright" | "bun"))
}

enum ProviderKind<'a> {
    Playwright {
        args: &'a [String],
    },
    BunTest {
        args: &'a [String],
    },
    /// `npm|pnpm|yarn|bun run <script>` for a script other than `test`.
    PackageScript {
        program: &'a str,
        args: &'a [String],
    },
    Pytest {
        args: &'a [String],
    },
    Unittest {
        args: &'a [String],
    },
    GoTest {
        args: &'a [String],
    },
    NodeTest {
        args: &'a [String],
    },
    JsTest {
        launch: js_test::Launch<'a>,
    },
    CargoRust {
        program: &'a str,
        args: &'a [String],
    },
}

fn provider_kind(argv: &[String]) -> Option<ProviderKind<'_>> {
    let program = argv
        .first()
        .and_then(|value| Path::new(value).file_name())?
        .to_str()?;
    // `uv run [options] <command>` runs the command in the project's
    // environment; its output is the command's own, so judge that command.
    if program == "uv" && argv.get(1).map(String::as_str) == Some("run") {
        return match uv_run_command(argv)? {
            UvRun::Command(start) => provider_kind(&argv[start..]),
            // `uv run -m pytest` is `python -m pytest`.
            UvRun::Module(start) => match argv.get(start).map(String::as_str) {
                Some("pytest") => Some(ProviderKind::Pytest {
                    args: &argv[start + 1..],
                }),
                Some("unittest") => Some(ProviderKind::Unittest {
                    args: &argv[start + 1..],
                }),
                _ => None,
            },
        };
    }
    if matches!(program, "pytest" | "py.test") {
        return Some(ProviderKind::Pytest { args: &argv[1..] });
    }
    if is_python(program) && argv.get(1).map(String::as_str) == Some("-m") {
        match argv.get(2).map(String::as_str) {
            Some("pytest") => return Some(ProviderKind::Pytest { args: &argv[3..] }),
            Some("unittest") => return Some(ProviderKind::Unittest { args: &argv[3..] }),
            _ => {}
        }
    }
    if program == "go" && argv.get(1).map(String::as_str) == Some("test") {
        return Some(ProviderKind::GoTest { args: &argv[2..] });
    }
    if node_test::is_test_run(program, &argv[1..]) {
        return Some(ProviderKind::NodeTest { args: &argv[1..] });
    }
    if let Some(args) = playwright::launch(program, argv) {
        return Some(ProviderKind::Playwright { args });
    }
    if program == "bun" && argv.get(1).map(String::as_str) == Some("test") {
        return Some(ProviderKind::BunTest { args: &argv[2..] });
    }
    if let Some(launch) = js_test::launch(program, argv) {
        return Some(ProviderKind::JsTest { launch });
    }
    if matches!(program, "npm" | "pnpm" | "yarn" | "bun")
        && matches!(argv.get(1).map(String::as_str), Some("run" | "run-script"))
        && argv.get(2).is_some_and(|script| !script.starts_with('-'))
    {
        return Some(ProviderKind::PackageScript {
            program,
            args: &argv[3..],
        });
    }
    if program == "rustc"
        || program == "cargo"
            && cargo_subcommand(&argv[1..]).is_some_and(|(_, subcommand)| {
                matches!(
                    subcommand,
                    "bench" | "build" | "check" | "clippy" | "rustc" | "test"
                )
            })
    {
        Some(ProviderKind::CargoRust {
            program,
            args: &argv[1..],
        })
    } else {
        None
    }
}

enum UvRun {
    /// Index in argv of the command `uv run` starts.
    Command(usize),
    /// Index in argv of the module name after `-m`/`--module`.
    Module(usize),
}

/// `uv run` options that take a value (uv 0.11). Any other option that does
/// not use `--name=value` makes the command's position a guess, so the run is
/// left unjudged rather than parsed from the wrong argument.
const UV_RUN_VALUE_OPTIONS: &[&str] = &[
    "--extra",
    "--no-extra",
    "--group",
    "--no-group",
    "--only-group",
    "--no-editable-package",
    "--env-file",
    "--with",
    "-w",
    "--with-editable",
    "--with-requirements",
    "--package",
    "--python-platform",
    "--index",
    "--default-index",
    "--index-url",
    "-i",
    "--extra-index-url",
    "--find-links",
    "-f",
    "--index-strategy",
    "--keyring-provider",
    "--upgrade-package",
    "-P",
    "--upgrade-group",
    "--resolution",
    "--prerelease",
    "--fork-strategy",
    "--exclude-newer",
    "--exclude-newer-package",
    "--no-sources-package",
    "--reinstall-package",
    "--link-mode",
    "--config-setting",
    "-C",
    "--config-settings-package",
    "--no-build-isolation-package",
    "--no-build-package",
    "--no-binary-package",
    "--cache-dir",
    "--refresh-package",
    "--python",
    "-p",
    "--color",
    "--allow-insecure-host",
    "--directory",
    "--project",
    "--config-file",
];

const UV_RUN_FLAGS: &[&str] = &[
    "--all-extras",
    "--no-dev",
    "--no-default-groups",
    "--all-groups",
    "--only-dev",
    "--no-editable",
    "--exact",
    "--no-env-file",
    "--isolated",
    "--active",
    "--no-sync",
    "--locked",
    "--frozen",
    "--all-packages",
    "--no-project",
    "--no-index",
    "--upgrade",
    "-U",
    "--no-sources",
    "--reinstall",
    "--compile-bytecode",
    "--no-build-isolation",
    "--no-build",
    "--no-binary",
    "--no-cache",
    "-n",
    "--refresh",
    "--managed-python",
    "--no-managed-python",
    "--no-python-downloads",
    "--quiet",
    "--verbose",
    "--system-certs",
    "--offline",
    "--no-progress",
    "--no-config",
];

/// Where the command of `uv run [options] <command>` starts. `None` for a
/// script (`--script`, `--gui-script`), a missing command, or an option this
/// table does not know.
fn uv_run_command(argv: &[String]) -> Option<UvRun> {
    let mut index = 2;
    let mut module = false;
    while let Some(arg) = argv.get(index).map(String::as_str) {
        if arg == "--" {
            index += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        if matches!(arg, "-m" | "--module") {
            module = true;
        } else if matches!(arg, "-s" | "--script" | "--gui-script") {
            return None;
        } else if UV_RUN_VALUE_OPTIONS.contains(&arg) {
            index += 1;
        } else if arg.starts_with("--") && arg.contains('=') {
            let name = arg.split_once('=').map_or(arg, |(name, _)| name);
            if !UV_RUN_VALUE_OPTIONS.contains(&name) {
                return None;
            }
        } else if !UV_RUN_FLAGS.contains(&arg)
            && !(arg.len() > 1 && arg[1..].chars().all(|ch| matches!(ch, 'q' | 'v')))
        {
            return None;
        }
        index += 1;
    }
    argv.get(index)?;
    Some(if module {
        UvRun::Module(index)
    } else {
        UvRun::Command(index)
    })
}

/// `python`, `python3`, or a versioned `python3.12`.
fn is_python(program: &str) -> bool {
    program == "python"
        || program == "python3"
        || program
            .strip_prefix("python3.")
            .is_some_and(|minor| !minor.is_empty() && minor.chars().all(|ch| ch.is_ascii_digit()))
}

fn cargo_subcommand(args: &[String]) -> Option<(usize, &str)> {
    let index = usize::from(args.first()?.starts_with('+'));
    args.get(index).map(|value| (index, value.as_str()))
}

fn bounded_lines<'a>(stdout: &'a str, stderr: &'a str) -> (Vec<InputLine<'a>>, usize, bool) {
    let mut lines = Vec::new();
    let mut examined_bytes = 0usize;
    let mut bound_hit = stdout.len().saturating_add(stderr.len()) > MAX_PROVIDER_BYTES;
    'streams: for (stream, text) in [("stdout", stdout), ("stderr", stderr)] {
        let remaining = MAX_PROVIDER_BYTES.saturating_sub(examined_bytes);
        if remaining == 0 {
            bound_hit |= !text.is_empty();
            break;
        }
        let mut end = text.len().min(remaining);
        while !text.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        let mut bounded = &text[..end];
        if end < text.len() && !bounded.ends_with('\n') {
            bounded = bounded
                .rfind('\n')
                .map_or("", |newline| &bounded[..=newline]);
        }
        examined_bytes = examined_bytes.saturating_add(bounded.len());
        for (index, line) in bounded.lines().enumerate() {
            if lines.len() >= MAX_PROVIDER_LINES {
                bound_hit = true;
                break 'streams;
            }
            lines.push(InputLine {
                stream,
                number: index + 1,
                text: line,
            });
        }
    }
    (lines, stdout.len().saturating_add(stderr.len()), bound_hit)
}

fn normalize_pytest(
    args: &[String],
    stdout: &str,
    stderr: &str,
    lines: &[InputLine<'_>],
    input_bytes: usize,
    mut bound_hit: bool,
    capture_complete: bool,
) -> CodingProviderResult {
    if !bound_hit && let Some((stream, report)) = pytest_json_report(stdout, stderr) {
        return normalize_pytest_json(args, stream, &report, input_bytes, capture_complete);
    }
    let pytest_text::PytestText {
        mut tests,
        repeated_failures,
        repeated_results,
        mut retried,
        bound_hit: parse_bound_hit,
    } = pytest_text::parse(lines);
    bound_hit |= parse_bound_hit;
    let mut summary_seen = false;
    // pytest prints its final outcome summary last; keep the last one seen.
    let mut summary_counts = None;
    let mut early_terminated = pytest_stateful_selection_args(args);
    for line in lines {
        let lower = line.text.trim().to_ascii_lowercase();
        if pytest_summary_line(&lower) {
            summary_seen = true;
            summary_counts = Some(pytest_summary_counts(&lower));
            retried |= pytest_summary_retries(&lower);
        }
        early_terminated |= lower.contains("stopping after")
            || lower.contains("interrupted:")
            || lower.contains("keyboardinterrupt");
    }
    tests.sort();
    tests.dedup_by(|left, right| left.node_id == right.node_id && left.status == right.status);
    // `-x` and `--maxfail` stop only at a failure; a green run ran everything.
    let failed = summary_counts
        .as_ref()
        .is_some_and(|counts| counts.failed > 0 || counts.error > 0)
        || tests
            .iter()
            .any(|test| matches!(test.status.as_str(), "failed" | "error"));
    early_terminated |= pytest_exitfirst_args(args) && failed;
    let targets = pytest_targets(args);
    let complete = capture_complete && !bound_hit;
    let selection = SelectionCoverage {
        scopes: if targets.is_empty() {
            vec!["pytest:all".to_string()]
        } else {
            targets
                .iter()
                .map(|target| format!("pytest:{target}"))
                .collect()
        },
        exhaustive: complete && summary_seen && !early_terminated,
        ..SelectionCoverage::default()
    };
    let mut warnings = Vec::new();
    if !summary_seen {
        warnings.push(
            "pytest completion summary was not observed; selection exhaustiveness is unproven"
                .to_string(),
        );
    }
    if early_terminated {
        warnings.push("pytest selection stopped early; broader absence is unprovable".to_string());
    }
    let mut result = provider_result(
        "pytest.v1",
        "pytest_text",
        if tests.is_empty() { 0.72 } else { 0.96 },
        complete,
        selection,
        input_bytes,
        lines.len(),
        tests.len(),
        bound_hit,
        json!({
            "tests": tests,
            "summary_seen": summary_seen,
            "counts": summary_counts.as_ref().map(SummaryCounts::to_value),
            "early_terminated": early_terminated,
            "targets": targets
        }),
        warnings,
    );
    if let Some(normalized) = result.normalized.as_object_mut() {
        if repeated_failures > 0 || repeated_results > 0 {
            normalized.insert(
                REPEATED.to_string(),
                json!({"failures": repeated_failures, "results": repeated_results}),
            );
        }
        if let Some(reason) = pytest_gap(args, retried) {
            normalized.insert(UNRELIABLE_RESULTS.to_string(), Value::from(reason));
        }
    }
    result
}

/// Why the passes this pytest run names cannot prove a fix, if so.
fn pytest_gap(args: &[String], retried: bool) -> Option<&'static str> {
    if pytest_text::uncaptured(args) {
        return Some(
            "with -s a test can print lines that read like test results; rerun without it to prove a fix",
        );
    }
    retried.then_some(
        "a test passed only after a rerun, which does not prove it fixed; rerun without retries to prove a fix",
    )
}

/// `2 passed, 1 rerun in 0.05s` (pytest-rerunfailures), `1 retried`
/// (pytest-retry).
fn pytest_summary_retries(lower: &str) -> bool {
    lower.split(',').any(|part| {
        let mut words = part
            .trim_matches(|ch: char| ch == '=' || ch.is_whitespace())
            .split_whitespace();
        let count = words.next().and_then(|count| count.parse::<u64>().ok());
        count.is_some_and(|count| count > 0)
            && matches!(words.next(), Some("rerun" | "reruns" | "retried"))
    })
}

fn pytest_json_report(stdout: &str, stderr: &str) -> Option<(&'static str, Value)> {
    for (stream, text) in [("stdout", stdout), ("stderr", stderr)] {
        let trimmed = text.trim();
        if let Ok(value) = serde_json::from_str::<Value>(trimmed)
            && is_pytest_json_report(&value)
        {
            return Some((stream, value));
        }
        for line in text.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line.trim())
                && is_pytest_json_report(&value)
            {
                return Some((stream, value));
            }
        }
    }
    None
}

fn is_pytest_json_report(value: &Value) -> bool {
    value.get("tests").is_some_and(Value::is_array)
        && value.get("summary").is_some_and(Value::is_object)
}

fn normalize_pytest_json(
    args: &[String],
    stream: &'static str,
    report: &Value,
    input_bytes: usize,
    capture_complete: bool,
) -> CodingProviderResult {
    let report_tests = report["tests"].as_array().expect("validated pytest tests");
    let mut bound_hit = report_tests.len() > MAX_PROVIDER_TESTS;
    bound_hit |= report["collectors"]
        .as_array()
        .is_some_and(|items| items.len() > MAX_PROVIDER_TESTS);
    let mut tests = Vec::new();
    for (index, test) in report_tests.iter().take(MAX_PROVIDER_TESTS).enumerate() {
        let Some(node_id) = test.get("nodeid").and_then(Value::as_str) else {
            bound_hit = true;
            continue;
        };
        let Some(status) = test.get("outcome").and_then(Value::as_str) else {
            bound_hit = true;
            continue;
        };
        if !matches!(
            status,
            "passed" | "failed" | "error" | "skipped" | "xfailed" | "xpassed"
        ) {
            bound_hit = true;
            continue;
        }
        tests.push(NormalizedTest {
            node_id: bounded_text(node_id),
            harness: None,
            status: status.to_string(),
            message: pytest_json_message(test).map(bounded_text),
            evidence_stream: stream,
            evidence_line: None,
            report_pointer: Some(format!("/tests/{index}")),
        });
    }
    tests.sort();
    tests.dedup_by(|left, right| left.node_id == right.node_id && left.status == right.status);

    let exitcode = report.get("exitcode").and_then(Value::as_i64);
    let deselected = report
        .get("summary")
        .and_then(|summary| summary.get("deselected"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let normal_exit = matches!(exitcode, Some(0 | 1));
    let targets = pytest_targets(args);
    let failed = tests
        .iter()
        .any(|test| matches!(test.status.as_str(), "failed" | "error"));
    let early_terminated = pytest_stateful_selection_args(args)
        || pytest_exitfirst_args(args) && failed
        || deselected > 0;
    let complete = capture_complete && !bound_hit;
    let selection = SelectionCoverage {
        scopes: if targets.is_empty() {
            vec!["pytest:all".to_string()]
        } else {
            targets
                .iter()
                .map(|target| format!("pytest:{target}"))
                .collect()
        },
        exhaustive: complete && normal_exit && !early_terminated,
        ..SelectionCoverage::default()
    };
    let mut warnings = Vec::new();
    if exitcode.is_none() {
        warnings.push("pytest JSON report omitted exitcode; completion is unproven".to_string());
    } else if !normal_exit {
        warnings.push("pytest JSON report did not record a normal completed test exit".to_string());
    }
    if deselected > 0 {
        warnings.push(
            "pytest JSON report contains deselected tests; broader absence is unproven".to_string(),
        );
    }
    if bound_hit {
        warnings.push("pytest JSON report was malformed or exceeded provider bounds".to_string());
    }
    let diagnostics = pytest_json_diagnostics(stream, report);
    let item_count = tests.len().saturating_add(diagnostics.len());
    let mut normalized = json!({
        "tests": tests,
        "summary_seen": true,
        "counts": pytest_json_counts(&report["summary"]).to_value(),
        "early_terminated": early_terminated,
        "targets": targets,
        "exitcode": exitcode,
        "deselected": deselected
    });
    if !diagnostics.is_empty() {
        normalized["diagnostics"] = Value::Array(diagnostics);
    }
    // The report keeps only a test's last attempt, so a possible retry is
    // visible only in the argv or as a `flaky` marker.
    let retried = pytest_text::retries_requested(args)
        || report_tests.iter().any(|test| {
            test["outcome"] == "passed"
                && test["keywords"]
                    .as_array()
                    .is_some_and(|keywords| keywords.iter().any(|keyword| keyword == "flaky"))
        });
    if let Some(reason) = pytest_gap(&[], retried) {
        normalized[UNRELIABLE_RESULTS] = Value::from(reason);
    }
    provider_result(
        "pytest.v1",
        "pytest_json_report",
        0.99,
        complete,
        selection,
        input_bytes,
        report_tests.len().min(MAX_PROVIDER_LINES),
        item_count,
        bound_hit,
        normalized,
        warnings,
    )
}

fn pytest_json_diagnostics(stream: &str, report: &Value) -> Vec<Value> {
    let mut diagnostics = Vec::new();
    for (index, collector) in report["collectors"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_PROVIDER_TESTS)
        .enumerate()
    {
        if collector["outcome"] == "failed" {
            diagnostics.push(json!({
                "severity": "error",
                "message": bounded_text(collector["longrepr"].as_str().unwrap_or("pytest collection failed")),
                "node_id": collector["nodeid"].as_str().map(bounded_text),
                "stage": "collection",
                "evidence_stream": stream,
                "report_pointer": format!("/collectors/{index}")
            }));
        }
    }
    for (index, test) in report["tests"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_PROVIDER_TESTS)
        .enumerate()
    {
        if test["outcome"] != "passed" {
            continue;
        }
        for stage in ["setup", "call", "teardown"] {
            if test[stage]["outcome"] == "failed" {
                diagnostics.push(json!({
                    "severity": "error",
                    "message": bounded_text(test[stage]["longrepr"].as_str().unwrap_or("pytest stage failed despite a passing test outcome")),
                    "node_id": test["nodeid"].as_str().map(bounded_text),
                    "stage": stage,
                    "evidence_stream": stream,
                    "report_pointer": format!("/tests/{index}/{stage}")
                }));
            }
        }
    }
    diagnostics
}

fn pytest_json_counts(summary: &Value) -> SummaryCounts {
    let mut counts = SummaryCounts::default();
    if let Some(summary) = summary.as_object() {
        for (outcome, count) in summary {
            if let Some(count) = count.as_u64() {
                counts.add(outcome, count);
            }
        }
    }
    counts
}

fn pytest_json_message(test: &Value) -> Option<&str> {
    for stage_name in ["call", "setup", "teardown"] {
        let Some(stage) = test.get(stage_name) else {
            continue;
        };
        if let Some(message) = stage
            .get("crash")
            .and_then(|crash| crash.get("message"))
            .and_then(Value::as_str)
        {
            return Some(message);
        }
        if let Some(message) = stage.get("longrepr").and_then(Value::as_str) {
            return Some(message.lines().next().unwrap_or(message));
        }
    }
    None
}

/// Outcome counts reported by a runner's own completion summary. Keys use the
/// normalized test statuses; `executed` excludes skipped and deselected tests,
/// so a narrower or partly skipped rerun is visible even when quiet output
/// lists no passing test names.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SummaryCounts {
    passed: u64,
    failed: u64,
    error: u64,
    skipped: u64,
    xfailed: u64,
    xpassed: u64,
}

impl SummaryCounts {
    fn add(&mut self, outcome: &str, count: u64) {
        let slot = match outcome {
            "passed" => &mut self.passed,
            "failed" => &mut self.failed,
            "error" | "errors" => &mut self.error,
            "skipped" | "ignored" => &mut self.skipped,
            "xfailed" | "xfail" => &mut self.xfailed,
            "xpassed" | "xpass" => &mut self.xpassed,
            _ => return,
        };
        *slot = slot.saturating_add(count);
    }

    fn to_value(&self) -> Value {
        let executed = self
            .passed
            .saturating_add(self.failed)
            .saturating_add(self.error)
            .saturating_add(self.xfailed)
            .saturating_add(self.xpassed);
        json!({
            "passed": self.passed,
            "failed": self.failed,
            "error": self.error,
            "skipped": self.skipped,
            "xfailed": self.xfailed,
            "xpassed": self.xpassed,
            "executed": executed
        })
    }
}

/// Parse `N outcome` pairs such as `1 failed, 2 passed in 0.03s` (pytest) or
/// `1 passed; 1 failed; 0 ignored; ...` (libtest). Unknown outcomes are ignored.
fn add_summary_pairs(counts: &mut SummaryCounts, summary: &str, separator: char) {
    for part in summary.split(separator) {
        let mut words = part.split_whitespace();
        let (Some(number), Some(outcome)) = (words.next(), words.next()) else {
            continue;
        };
        if let Ok(count) = number.parse::<u64>() {
            counts.add(outcome.trim_end_matches(['.', ',']), count);
        }
    }
}

fn pytest_summary_counts(lower: &str) -> SummaryCounts {
    let body = lower.trim_matches(|ch: char| ch == '=' || ch.is_whitespace());
    let body = body.rsplit_once(" in ").map_or(body, |(counts, _)| counts);
    let mut counts = SummaryCounts::default();
    add_summary_pairs(&mut counts, body, ',');
    counts
}

fn pytest_summary_line(lower: &str) -> bool {
    (lower.contains(" passed")
        || lower.contains(" failed")
        || lower.contains(" error")
        || lower.contains(" deselected")
        || lower.contains("no tests ran"))
        && lower.contains(" in ")
}

/// `-x` and `--maxfail`: the run stops at a failure, so only a failing run
/// may have skipped later tests.
fn pytest_exitfirst_args(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "-x" || arg == "--exitfirst" || arg.starts_with("--maxfail"))
}

/// Selections that depend on the cache from an earlier run never cover the
/// suite, even when they pass.
fn pytest_stateful_selection_args(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "--lf"
            || arg == "--last-failed"
            || arg == "--ff"
            || arg == "--failed-first"
            || arg == "--sw"
            || arg == "--stepwise"
            || arg == "--stepwise-skip"
    })
}

fn pytest_targets(args: &[String]) -> Vec<String> {
    let mut targets = args
        .iter()
        .filter(|arg| !arg.starts_with('-') && (arg.contains(".py") || arg.contains("::")))
        .map(|arg| bounded_text(arg))
        .collect::<Vec<_>>();
    targets.sort();
    targets.dedup();
    targets
}

/// Whether the argv asks for JSON: `--message-format=json`, rustc's
/// `--error-format json`, or `--format json` after `--`.
fn requests_json(args: &[String]) -> bool {
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        let Some((option, value)) = arg.split_once('=').or_else(|| {
            let value = args.peek()?;
            Some((arg.as_str(), value.as_str()))
        }) else {
            continue;
        };
        if matches!(option, "--message-format" | "--error-format" | "--format")
            && value.contains("json")
        {
            return true;
        }
    }
    false
}

fn normalize_cargo_rust(
    program: &str,
    args: &[String],
    lines: &[InputLine<'_>],
    input_bytes: usize,
    mut bound_hit: bool,
    capture_complete: bool,
) -> CodingProviderResult {
    let mut diagnostics = Vec::new();
    let mut tests = Vec::new();
    let mut malformed_structured = false;
    let mut structured_seen = false;
    let mut unknown_json = false;
    let mut test_summary_seen = false;
    let mut test_failure_seen = false;
    let mut test_counts = SummaryCounts::default();
    let test_invocation = program == "cargo"
        && cargo_subcommand(args).is_some_and(|(_, subcommand)| subcommand == "test");
    // Harness accounting (#313): see [`libtest`].
    let mut harnesses = libtest::Reports::default();
    // #308: whether a test binary died from a signal.
    let mut binary_crashed = false;
    // The report each entry of `tests` came from, to label it afterwards.
    let mut owners: Vec<Option<usize>> = Vec::new();
    // libtest lists failing tests under a closing `failures:` header even in
    // quiet mode, where no `test <name> ... FAILED` line is printed.
    let mut in_failure_list = false;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.text.trim();
        if test_invocation {
            if line.stream == "stderr" {
                harnesses.rerun_hint(trimmed);
                if let Some(harness) = libtest::harness_start(trimmed) {
                    if harnesses.starts.len() < MAX_PROVIDER_TESTS {
                        harnesses.starts.push(harness);
                    } else {
                        bound_hit = true;
                    }
                }
            } else if let Some(announced) = libtest_report_size(trimmed) {
                harnesses.announce(announced);
            }
            binary_crashed |=
                trimmed.contains("didn't exit successfully") && trimmed.contains("(signal: ");
            if trimmed == "successes:" {
                harnesses.section();
            }
        }
        if trimmed == "failures:" {
            in_failure_list = true;
            harnesses.section();
            continue;
        }
        if in_failure_list {
            match libtest_failure_list_entry(line.text) {
                Some(name) => {
                    let owner = match harnesses.listed_failure() {
                        libtest::Owner::NoReports => None,
                        libtest::Owner::Report(report) => Some(report),
                        libtest::Owner::Printed => continue,
                    };
                    test_failure_seen = true;
                    if tests.len() < MAX_PROVIDER_TESTS {
                        owners.push(owner);
                        tests.push(NormalizedTest {
                            node_id: bounded_text(name),
                            harness: None,
                            status: "failed".to_string(),
                            message: None,
                            evidence_stream: line.stream,
                            evidence_line: Some(line.number.try_into().unwrap_or(u64::MAX)),
                            report_pointer: None,
                        });
                    } else {
                        bound_hit = true;
                    }
                    continue;
                }
                None => in_failure_list = false,
            }
        }
        if trimmed.starts_with('{') {
            match serde_json::from_str::<Value>(trimmed) {
                Ok(value) => {
                    let known_reason =
                        value
                            .get("reason")
                            .and_then(Value::as_str)
                            .is_some_and(|reason| {
                                matches!(
                                    reason,
                                    "build-finished"
                                        | "build-script-executed"
                                        | "compiler-artifact"
                                        | "compiler-message"
                                )
                            });
                    structured_seen |= known_reason;
                    let diagnostic = rust_json_diagnostic(&value, line);
                    unknown_json |= !known_reason && diagnostic.is_none();
                    malformed_structured |= value["reason"] == "compiler-message"
                        && diagnostic.is_none()
                        || value["reason"] == "build-finished" && !value["success"].is_boolean();
                    if let Some(diagnostic) = diagnostic {
                        if diagnostics.len() < MAX_PROVIDER_ITEMS {
                            diagnostics.push(diagnostic);
                        } else {
                            bound_hit = true;
                        }
                    }
                }
                Err(_) => unknown_json = true,
            }
        }
        if let Some(test) = libtest_line(trimmed, line)
            && let Some(owner) = match harnesses.result(&test.node_id, &test.status) {
                libtest::Owner::NoReports => Some(None),
                libtest::Owner::Report(report) => Some(Some(report)),
                libtest::Owner::Printed => None,
            }
        {
            test_failure_seen |= test.status == "failed";
            if tests.len() < MAX_PROVIDER_TESTS {
                owners.push(owner);
                tests.push(test);
            } else {
                bound_hit = true;
            }
        }
        if let Some(summary) = trimmed.strip_prefix("test result:") {
            // `FAILED. 1 passed; 1 failed; 0 ignored; ...` once per harness.
            let pairs = summary.split_once('.').map_or(summary, |(_, rest)| rest);
            let mut counts = SummaryCounts::default();
            add_summary_pairs(&mut counts, pairs, ';');
            if harnesses.close(&counts, measured_count(pairs)) {
                test_summary_seen = true;
                test_failure_seen |= summary.trim_start().starts_with("FAILED");
                add_summary_pairs(&mut test_counts, pairs, ';');
            }
        }
        if let Some(diagnostic) = rust_text_diagnostic(lines, index) {
            if diagnostics.len() < MAX_PROVIDER_ITEMS {
                diagnostics.push(diagnostic);
            } else {
                bound_hit = true;
            }
        }
    }
    diagnostics.sort();
    diagnostics.dedup();
    if let Some(labels) = harnesses.owners() {
        for (test, owner) in tests.iter_mut().zip(&owners) {
            test.harness = owner.and_then(|report| labels.get(report).cloned().flatten());
        }
    }
    tests.sort();
    tests.dedup_by(|left, right| {
        left.node_id == right.node_id
            && left.status == right.status
            && left.harness == right.harness
    });

    // In a run without Cargo messages, a test printed that JSON.
    malformed_structured |= unknown_json && (structured_seen || requests_json(args));
    let exact_harness = test_invocation && cargo_exact_test_harness(args);
    let no_fail_fast = test_invocation && cargo_no_fail_fast(args);
    let parser_recognized = program == "rustc"
        || structured_seen
        || !diagnostics.is_empty()
        || !tests.is_empty()
        || test_summary_seen;
    let complete = capture_complete && !bound_hit && !malformed_structured && parser_recognized;
    let input_format = if structured_seen {
        "cargo_rustc_json"
    } else if !tests.is_empty() {
        "cargo_libtest_text"
    } else {
        "cargo_rustc_text"
    };
    let selection = SelectionCoverage {
        scopes: cargo_rust_scopes(program, args),
        exhaustive: complete
            && (!test_invocation
                || test_summary_seen && (!test_failure_seen || exact_harness || no_fail_fast)),
        ..SelectionCoverage::default()
    };
    let mut warnings = Vec::new();
    if malformed_structured {
        warnings.push(
            "malformed JSON-looking Cargo/rustc output fell back to retained text evidence"
                .to_string(),
        );
    }
    if test_invocation && !test_summary_seen {
        warnings.push(
            "Cargo test completion summary was not observed; selection exhaustiveness is unproven"
                .to_string(),
        );
    }
    if test_failure_seen && !exact_harness && !no_fail_fast {
        warnings.push(
            "Cargo's default fail-fast may skip later test harnesses after a failure; use one exact package+harness target or --no-fail-fast to prove selection exhaustion"
                .to_string(),
        );
    }
    let mut result = provider_result(
        "cargo_rustc.v1",
        input_format,
        if structured_seen { 0.99 } else { 0.9 },
        complete,
        selection,
        input_bytes,
        lines.len(),
        diagnostics.len().saturating_add(tests.len()),
        bound_hit,
        json!({
            "diagnostics": diagnostics,
            "tests": tests,
            "structured_seen": structured_seen,
            "test_summary_seen": test_summary_seen,
            "counts": test_summary_seen.then(|| test_counts.to_value()),
            "test_failure_seen": test_failure_seen,
            "exact_harness": exact_harness,
            "no_fail_fast": no_fail_fast
        }),
        warnings,
    );
    // #308: every harness Cargo started finished its report, and every test
    // a report announced is named (`cargo test -q` names none), so a test
    // absent from this run's names never ran in it. A compile failure starts
    // no harness, so Cargo's text cannot say nothing was built: no marker.
    let unreliable = test_invocation
        .then(|| cargo_test_gap(args, &harnesses, &result))
        .flatten();
    let names_every_test_that_ran = test_invocation
        && result.complete
        && !binary_crashed
        && !harnesses.starts.is_empty()
        && harnesses.owners().is_some()
        && unreliable.is_none()
        && harnesses.names_every_test();
    if test_invocation && let Some(normalized) = result.normalized.as_object_mut() {
        normalized.insert(
            "harnesses".to_string(),
            json!({
                "started": harnesses.starts.len(),
                "reports": harnesses.len(),
                "finished": harnesses.finished(),
                "unfinished": harnesses.unfinished(),
            }),
        );
        normalized.insert(
            NAMES_EVERY_TEST_THAT_RAN.to_string(),
            Value::Bool(names_every_test_that_ran),
        );
        if harnesses.one_package() {
            normalized.insert(ONE_PACKAGE.to_string(), Value::Bool(true));
        }
        if let Some(reason) = unreliable {
            normalized.insert(UNRELIABLE_RESULTS.to_string(), Value::from(reason));
        }
    }
    result
}

/// Why this `cargo test` run's named results cannot prove anything, if so.
fn cargo_test_gap(
    args: &[String],
    harnesses: &libtest::Reports,
    result: &CodingProviderResult,
) -> Option<&'static str> {
    let named = named_results(&result.normalized).next().is_some();
    if libtest::uncaptured(args) {
        return Some(
            "with --nocapture a test can print lines that read like test results; rerun without it to prove a fix",
        );
    }
    if let Some(gap) = harnesses.gap() {
        return Some(gap);
    }
    (named
        && harnesses.any()
        && harnesses.starts.is_empty()
        && harnesses.names_every_test()
        && libtest::hides_binaries(args))
    .then_some(
        "quiet Cargo output does not say which test binary ran each test; rerun without -q to prove a fix",
    )
}

fn measured_count(pairs: &str) -> u64 {
    pairs
        .split(';')
        .filter_map(|part| part.trim().strip_suffix(" measured"))
        .filter_map(|count| count.trim().parse::<u64>().ok())
        .sum()
}

/// The size libtest announces in its `running 3 tests` / `running 1 test`
/// report header.
fn libtest_report_size(line: &str) -> Option<u64> {
    line.strip_prefix("running ")
        .and_then(|rest| {
            rest.strip_suffix(" tests")
                .or_else(|| rest.strip_suffix(" test"))
        })
        .filter(|count| !count.is_empty() && count.chars().all(|ch| ch.is_ascii_digit()))?
        .parse()
        .ok()
}

fn cargo_exact_test_harness(args: &[String]) -> bool {
    let Some((subcommand_index, "test")) = cargo_subcommand(args) else {
        return false;
    };
    let cargo_args = args[subcommand_index + 1..]
        .split(|arg| arg == "--")
        .next()
        .unwrap_or_default();
    let packages = cargo_option_values(cargo_args, &["-p", "--package"]);
    if packages.len() != 1 || !is_exact_cargo_selector(&packages[0]) {
        return false;
    }
    if cargo_args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--all-targets" | "--bins" | "--examples" | "--tests" | "--benches" | "--doc"
        )
    }) {
        return false;
    }

    let mut harnesses = cargo_option_values(cargo_args, &["--test", "--bin", "--example"]);
    if cargo_args.iter().any(|arg| arg == "--lib") {
        harnesses.push("lib".to_string());
    }
    harnesses.len() == 1 && is_exact_cargo_selector(&harnesses[0])
}

fn cargo_no_fail_fast(args: &[String]) -> bool {
    let Some((subcommand_index, "test")) = cargo_subcommand(args) else {
        return false;
    };
    args[subcommand_index + 1..]
        .split(|arg| arg == "--")
        .next()
        .unwrap_or_default()
        .iter()
        .any(|arg| arg == "--no-fail-fast")
}

fn cargo_option_values(args: &[String], names: &[&str]) -> Vec<String> {
    let mut values = Vec::new();
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if names.iter().any(|name| arg == name)
            && let Some(value) = args.get(index + 1)
        {
            values.push(value.clone());
            index += 2;
            continue;
        }
        if let Some((name, value)) = arg.split_once('=')
            && names.contains(&name)
        {
            values.push(value.to_string());
        }
        index += 1;
    }
    values
}

fn is_exact_cargo_selector(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value
            .chars()
            .any(|character| matches!(character, '*' | '?' | '[' | ']'))
}

fn cargo_rust_scopes(program: &str, args: &[String]) -> Vec<String> {
    if program == "rustc" {
        return vec![format!(
            "rustc:{}",
            args.iter()
                .find(|arg| !arg.starts_with('-'))
                .map_or("invocation", String::as_str)
        )];
    }
    let (subcommand_index, subcommand) = cargo_subcommand(args).unwrap_or((0, "invocation"));
    let cargo_args = args
        .get(subcommand_index + 1..)
        .unwrap_or_default()
        .split(|arg| arg == "--")
        .next()
        .unwrap_or_default();
    let mut targets = cargo_args
        .windows(2)
        .filter_map(|pair| match pair[0].as_str() {
            "--bin" => Some(format!("bin={}", bounded_text(&pair[1]))),
            "--example" => Some(format!("example={}", bounded_text(&pair[1]))),
            "--package" | "-p" => Some(format!("package={}", bounded_text(&pair[1]))),
            "--test" => Some(format!("test={}", bounded_text(&pair[1]))),
            "--exclude" => Some(format!("exclude={}", bounded_text(&pair[1]))),
            _ => None,
        })
        .collect::<Vec<_>>();
    for arg in cargo_args {
        if let Some((name, value)) = arg.split_once('=') {
            let name = match name {
                "--bin" => Some("bin"),
                "--example" => Some("example"),
                "--package" => Some("package"),
                "--test" => Some("test"),
                "--exclude" => Some("exclude"),
                _ => None,
            };
            if let Some(name) = name {
                targets.push(format!("{name}={}", bounded_text(value)));
            }
        }
    }
    for (flag, scope) in [
        ("--all-targets", "all-targets"),
        ("--bins", "bins"),
        ("--examples", "examples"),
        ("--lib", "lib"),
        ("--tests", "tests"),
        ("--workspace", "workspace"),
        ("--all", "workspace"),
    ] {
        if cargo_args.iter().any(|arg| arg == flag) {
            targets.push(scope.to_string());
        }
    }
    targets.sort();
    targets.dedup();
    if targets.is_empty() {
        vec![format!("cargo:{subcommand}:default")]
    } else {
        targets
            .into_iter()
            .map(|target| format!("cargo:{subcommand}:{target}"))
            .collect()
    }
}

fn rust_json_diagnostic(value: &Value, line: &InputLine<'_>) -> Option<NormalizedDiagnostic> {
    let message = value.get("message").filter(|message| message.is_object())?;
    let severity = message.get("level")?.as_str()?;
    if !matches!(severity, "error" | "warning") {
        return None;
    }
    let diagnostic_code = message
        .get("code")
        .and_then(|code| code.get("code"))
        .and_then(Value::as_str)
        .map(bounded_text);
    let text = message.get("message")?.as_str().map(bounded_text)?;
    let mut spans = message
        .get("spans")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|span| {
            Some(NormalizedSpan {
                path: bounded_text(span.get("file_name")?.as_str()?),
                line: span.get("line_start")?.as_u64()?,
                column: span.get("column_start")?.as_u64()?,
                primary: span
                    .get("is_primary")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                label: span.get("label").and_then(Value::as_str).map(bounded_text),
            })
        })
        .take(32)
        .collect::<Vec<_>>();
    spans.sort();
    Some(NormalizedDiagnostic {
        severity: severity.to_string(),
        diagnostic_code,
        message: text,
        spans,
        evidence_stream: line.stream,
        evidence_line: line.number.try_into().unwrap_or(u64::MAX),
    })
}

fn rust_text_diagnostic(lines: &[InputLine<'_>], index: usize) -> Option<NormalizedDiagnostic> {
    let line = lines[index];
    let trimmed = line.text.trim();
    let (severity, rest) = trimmed
        .strip_prefix("error")
        .map(|rest| ("error", rest))
        .or_else(|| {
            trimmed
                .strip_prefix("warning")
                .map(|rest| ("warning", rest))
        })?;
    let (diagnostic_code, rest) = if let Some(rest) = rest.strip_prefix('[') {
        let (code, rest) = rest.split_once(']')?;
        (Some(bounded_text(code)), rest)
    } else {
        (None, rest)
    };
    let message = rest.strip_prefix(':')?.trim();
    if message.is_empty() {
        return None;
    }
    let spans = lines
        .iter()
        .skip(index + 1)
        .take(4)
        .find_map(|candidate| parse_rust_arrow(candidate.text))
        .into_iter()
        .collect();
    Some(NormalizedDiagnostic {
        severity: severity.to_string(),
        diagnostic_code,
        message: bounded_text(message),
        spans,
        evidence_stream: line.stream,
        evidence_line: line.number.try_into().unwrap_or(u64::MAX),
    })
}

fn parse_rust_arrow(line: &str) -> Option<NormalizedSpan> {
    let location = line.trim().strip_prefix("-->")?.trim();
    let (prefix, column) = location.rsplit_once(':')?;
    let (path, line) = prefix.rsplit_once(':')?;
    Some(NormalizedSpan {
        path: bounded_text(path),
        line: line.parse().ok()?,
        column: column.parse().ok()?,
        primary: true,
        label: None,
    })
}

/// One entry of libtest's closing failure list: four spaces, then a test path
/// and nothing else. The first `failures:` block (captured output) never has
/// such lines, so its contents end the list instead of joining it.
fn libtest_failure_list_entry(line: &str) -> Option<&str> {
    let name = line.strip_prefix("    ")?.trim_end();
    let valid = !name.is_empty()
        && !name.starts_with(' ')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':'));
    valid.then_some(name)
}

fn libtest_line(line: &str, input: &InputLine<'_>) -> Option<NormalizedTest> {
    let rest = line.strip_prefix("test ")?;
    let (node_id, status) = rest.rsplit_once(" ... ")?;
    let status = match status.trim() {
        "ok" => "passed",
        "FAILED" => "failed",
        // `#[ignore = "reason"]` prints `ignored, reason`.
        status if status == "ignored" || status.starts_with("ignored, ") => "skipped",
        _ => return None,
    };
    Some(NormalizedTest {
        node_id: bounded_text(node_id),
        harness: None,
        status: status.to_string(),
        message: None,
        evidence_stream: input.stream,
        evidence_line: Some(input.number.try_into().unwrap_or(u64::MAX)),
        report_pointer: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn provider_result(
    provider: &str,
    input_format: &str,
    match_confidence: f64,
    complete: bool,
    mut selection: SelectionCoverage,
    input_bytes: usize,
    lines_examined: usize,
    items_emitted: usize,
    bound_hit: bool,
    normalized: Value,
    mut warnings: Vec<String>,
) -> CodingProviderResult {
    let (normalized, output_bytes, output_bound_hit, emitted) = bound_normalized_output(normalized);
    let bound_hit = bound_hit || output_bound_hit;
    selection.exhaustive &= !bound_hit;
    if bound_hit {
        warnings.push("provider work or output limit was reached".to_string());
    }
    CodingProviderResult {
        schema: "prog.coding_provider".to_string(),
        provider: provider.to_string(),
        input_format: input_format.to_string(),
        match_confidence,
        complete: complete && !bound_hit,
        selection,
        limits: CodingProviderLimits {
            max_input_bytes: MAX_PROVIDER_BYTES as u64,
            max_lines: MAX_PROVIDER_LINES as u64,
            max_items: MAX_PROVIDER_ITEMS as u64,
            max_output_bytes: MAX_PROVIDER_OUTPUT_BYTES as u64,
            input_bytes: input_bytes.try_into().unwrap_or(u64::MAX),
            lines_examined: lines_examined.try_into().unwrap_or(u64::MAX),
            items_emitted: items_emitted.min(emitted).try_into().unwrap_or(u64::MAX),
            output_bytes: output_bytes.try_into().unwrap_or(u64::MAX),
            bound_hit,
        },
        normalized,
        warnings,
    }
}

/// The identity of one `tests` record: its name, inside the test binary that
/// ran it when the runner has several.
fn test_identity(record: &Value) -> Option<String> {
    let id = record.get("node_id")?.as_str()?;
    Some(match record.get("harness").and_then(Value::as_str) {
        Some(harness) => format!("{harness} {id}"),
        None => id.to_string(),
    })
}

/// The id of a title that several tests of one run share, when the runner says
/// nothing else about them. Deleting one of them changes the id.
pub(crate) fn repeated_title(title: &str, count: usize) -> String {
    format!("{title} [{count}{REPEATED_TITLE}")
}

/// The title and how many tests have it.
pub(crate) fn split_repeated_title(id: &str) -> (&str, u64) {
    id.strip_suffix(REPEATED_TITLE)
        .and_then(|id| id.rsplit_once(" ["))
        .and_then(|(title, count)| Some((title, count.parse().ok()?)))
        .unwrap_or((id, 1))
}

const REPEATED_TITLE: &str = " tests with this title]";

/// Every test result a provider named, as `(identity, status)`.
pub(crate) fn named_results(normalized: &Value) -> impl Iterator<Item = (String, &str)> {
    let records = normalized
        .get("tests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|record| Some((test_identity(record)?, record.get("status")?.as_str()?)));
    let more = normalized
        .get(MORE_TESTS)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .flat_map(|(status, ids)| {
            ids.as_str()
                .unwrap_or_default()
                .lines()
                .map(|id| (id.to_string(), status.as_str()))
        });
    records.chain(more)
}

fn bound_normalized_output(mut normalized: Value) -> (Value, usize, bool, usize) {
    let mut pending = Vec::new();
    {
        let Some(map) = normalized.as_object_mut() else {
            let bytes = serde_json::to_vec(&normalized).map_or(0, |encoded| encoded.len());
            return (normalized, bytes, bytes > MAX_PROVIDER_OUTPUT_BYTES, 0);
        };
        for key in ["diagnostics", "tests"] {
            if let Some(items) = map.get_mut(key).and_then(Value::as_array_mut) {
                pending.push((key.to_string(), std::mem::take(items)));
            }
        }
    }

    let mut output_bytes = serde_json::to_vec(&normalized).map_or(0, |encoded| encoded.len());
    let mut emitted = 0usize;
    let mut bound_hit = false;
    let mut more_tests = BTreeMap::<String, String>::new();
    for (key, items) in pending {
        let mut kept = Vec::new();
        let room = MAX_PROVIDER_ITEMS.saturating_sub(emitted);
        let failing = |item: &Value| matches!(item["status"].as_str(), Some("failed" | "error"));
        let failures = items.iter().filter(|item| failing(item)).count();
        let (mut failing_room, mut other_room) = (room, room.saturating_sub(failures));
        for item in items {
            bound_hit |= item["node_id"].as_str().is_some_and(is_cut);
            if key == "tests" {
                let room = if failing(&item) {
                    &mut failing_room
                } else {
                    &mut other_room
                };
                if *room == 0 {
                    let (Some(id), Some(status)) = (test_identity(&item), item["status"].as_str())
                    else {
                        bound_hit = true;
                        continue;
                    };
                    // The encoded name, and the keys around the first one.
                    let bytes = serde_json::to_string(&id).map_or(id.len(), |id| id.len())
                        + if more_tests.is_empty() { 256 } else { 0 };
                    // One line per test: an id with a line break has no place.
                    if id.contains(['\n', '\r'])
                        || output_bytes.saturating_add(bytes) > MAX_PROVIDER_OUTPUT_BYTES
                    {
                        bound_hit = true;
                        continue;
                    }
                    output_bytes = output_bytes.saturating_add(bytes);
                    let ids = more_tests.entry(status.to_string()).or_default();
                    ids.push_str(&id);
                    ids.push('\n');
                    continue;
                }
                *room -= 1;
            }
            let item_bytes = serde_json::to_vec(&item).map_or(MAX_PROVIDER_OUTPUT_BYTES, |value| {
                value.len().saturating_add(1)
            });
            if emitted >= MAX_PROVIDER_ITEMS
                || output_bytes.saturating_add(item_bytes) > MAX_PROVIDER_OUTPUT_BYTES
            {
                bound_hit = true;
                continue;
            }
            output_bytes = output_bytes.saturating_add(item_bytes);
            emitted += 1;
            kept.push(item);
        }
        normalized
            .as_object_mut()
            .expect("provider normalized output stays an object")
            .insert(key, Value::Array(kept));
    }
    if !more_tests.is_empty() {
        normalized[MORE_TESTS] = json!(more_tests);
    }
    output_bytes = serde_json::to_vec(&normalized).map_or(output_bytes, |encoded| encoded.len());
    (normalized, output_bytes, bound_hit, emitted)
}

/// Whether [`bounded_text`] cut this id. Two long ids that share their first
/// characters became the same test, so the result cannot be complete.
fn is_cut(id: &str) -> bool {
    let (id, _) = split_repeated_title(id);
    id.ends_with('…') && id.chars().count() == MAX_MESSAGE_CHARS
}

fn bounded_text(value: &str) -> String {
    if value.chars().count() <= MAX_MESSAGE_CHARS {
        return value.to_string();
    }
    let mut output = value
        .chars()
        .take(MAX_MESSAGE_CHARS.saturating_sub(1))
        .collect::<String>();
    output.push('…');
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn a_cut_test_id_never_identifies_a_test() {
        let long = "x".repeat(MAX_MESSAGE_CHARS);
        for (argv, out) in [
            (
                ["pytest", "-v"],
                format!("t/a.py::p[{long}a] PASSED\n1 passed in 0.01s\n"),
            ),
            (
                ["cargo", "test"],
                format!(
                    "running 1 test\ntest {long}a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
                ),
            ),
            (
                ["jest", "--json"],
                json!({
                    "success": true,
                    "numTotalTests": 2,
                    "numPassedTests": 2,
                    "testResults": [{"name": "a.test.js", "status": "passed", "assertionResults": [
                        {"title": format!("{long}a"), "status": "passed", "failing": false},
                        {"title": format!("{long}b"), "status": "passed", "failing": false},
                    ]}],
                })
                .to_string(),
            ),
        ] {
            let result = normalize_coding_output(&strings(&argv), &out, "", true, Some(0)).unwrap();
            assert!(!result.complete, "{argv:?}");
            assert!(!result.selection.exhaustive, "{argv:?}");
        }
    }

    /// One line may hold a megabyte of text that looks like the start of a
    /// result again and again. Work that grows with its square takes minutes.
    #[test]
    fn a_long_line_is_read_in_one_pass() {
        let started = std::time::Instant::now();
        let fill = |unit: &str| unit.repeat(900_000 / unit.len());
        let node =
            "ℹ tests 1\nℹ suites 0\nℹ pass 1\nℹ fail 0\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\n";
        let pytest = "t.py::a PASSED\n=== short test summary info ===\n";
        for (argv, out) in [
            (["node", "--test"], format!("✔ {}\n{node}", fill(" ("))),
            (["node", "--test"], format!("✔ {}\n{node}", fill(" (1ms) "))),
            (["node", "--test"], format!("x{}\n{node}", fill("✔ a"))),
            (["node", "--test"], format!("x{}\n{node}", fill("✔ (1"))),
            (
                ["pytest", "-v"],
                format!("{pytest}FAILED t.py::a[{}\n", fill(" - ")),
            ),
            (
                ["pytest", "-v"],
                format!("{pytest}FAILED t.py::a[{}\n", fill("] - ")),
            ),
            (
                ["pytest", "-v"],
                format!("t.py::a[{})\n1 passed in 1s\n", fill(" SKIPPED (")),
            ),
            (
                ["pytest", "-v"],
                format!("t.py::a[{}\n1 passed in 1s\n", fill(" SUBFAILED")),
            ),
        ] {
            normalize_coding_output(&strings(&argv), &out, "", true, Some(0)).unwrap();
        }
        // Every reading of the long line is as long as a named test.
        let id = format!("t.py::a[{}]", "] - ".repeat(100_000));
        let named = format!("{id} FAILED\n{pytest}FAILED {id} - x] - y\n1 failed in 1s\n");
        let result =
            normalize_coding_output(&strings(&["pytest", "-v"]), &named, "", true, Some(1))
                .unwrap();
        assert!(!result.complete);
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }

    /// A suite's title is part of each id below it, however long it is.
    #[test]
    fn a_long_suite_title_does_not_multiply() {
        let title = "s".repeat(400_000);
        let mut out = format!("▶ {title}\n");
        for test in 0..5_000 {
            out.push_str(&format!("  ✔ t{test} (0.1ms)\n"));
        }
        out.push_str(&format!("✔ {title} (1ms)\nℹ tests 5000\nℹ suites 1\nℹ pass 5000\nℹ fail 0\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\n"));
        let result =
            normalize_coding_output(&strings(&["node", "--test"]), &out, "", true, Some(0))
                .unwrap();
        // The ids are cut, so they name no test for sure.
        assert!(!result.complete);
        assert_eq!(result.normalized["counts"]["passed"], 5_000);
    }

    /// #312: `uv run` is judged by the command it runs; an option whose
    /// arity prog does not know leaves the run unjudged instead of guessing.
    #[test]
    fn uv_run_is_judged_by_the_command_it_runs() {
        let pytest_out = "tests/test_a.py::test_x PASSED\n1 passed in 0.01s\n";
        let provider = |argv: &[&str], out: &str| {
            normalize_coding_output(&strings(argv), out, "", true, Some(0))
                .map(|result| result.provider)
        };
        for argv in [
            &["uv", "run", "pytest", "-v"][..],
            &["/usr/local/bin/uv", "run", "pytest", "-v"],
            &["uv", "run", "--frozen", "-q", "pytest", "-v"],
            &["uv", "run", "--with", "pytest-xdist", "pytest", "-v"],
            &["uv", "run", "-w", "pytest-xdist", "pytest", "-v"],
            &["uv", "run", "--python=3.12", "--no-sync", "pytest", "-v"],
            &["uv", "run", "--package", "core", "--", "pytest", "-v"],
            &["uv", "run", "python", "-m", "pytest", "-v"],
            &["uv", "run", "-m", "pytest", "-v"],
            &["uv", "run", "--module", "pytest", "-v"],
        ] {
            assert_eq!(
                provider(argv, pytest_out).as_deref(),
                Some("pytest.v1"),
                "{argv:?}"
            );
        }
        let unittest_out = "test_a (t.T.test_a) ... ok\n\n----------------------------------------------------------------------\nRan 1 test in 0.001s\n\nOK\n";
        for argv in [
            &["uv", "run", "python3", "-m", "unittest", "-v"][..],
            &["uv", "run", "-m", "unittest", "-v"],
        ] {
            assert_eq!(
                provider(argv, unittest_out).as_deref(),
                Some("unittest.v1"),
                "{argv:?}"
            );
        }
        // The inner command keeps its own arguments: `-q` belongs to pytest.
        let quiet = normalize_coding_output(
            &strings(&["uv", "run", "--frozen", "pytest", "-q"]),
            "1 passed in 0.01s\n",
            "",
            true,
            Some(0),
        )
        .unwrap();
        assert_eq!(quiet.provider, "pytest.v1");
        assert!(quiet.normalized["tests"].as_array().unwrap().is_empty());
        for argv in [
            // Unknown arity, scripts, missing commands, and other subcommands.
            &["uv", "run", "--some-future-option", "pytest", "-v"][..],
            &["uv", "run", "--some-future-option=1", "pytest", "-v"],
            &["uv", "run", "-x", "pytest", "-v"],
            &["uv", "run", "--script", "check.py"],
            &["uv", "run", "-m", "http.server"],
            &["uv", "run", "python", "script.py"],
            &["uv", "run"],
            &["uv", "run", "--frozen"],
            &["uv", "sync"],
            &["uv", "pip", "install", "pytest"],
        ] {
            assert_eq!(provider(argv, pytest_out), None, "{argv:?}");
        }
    }

    #[test]
    fn pytest_identity_survives_reordering_unicode_and_line_shifts() {
        let argv = strings(&["pytest", "-q"]);
        let first = normalize_coding_output(
            &argv,
            "FAILED tests/test_api.py::test_total[€] - AssertionError: nope\n1 failed in 0.1s\n",
            "",
            true,
            Some(1),
        )
        .unwrap();
        let shifted = normalize_coding_output(
            &argv,
            "noise\nnoise\nFAILED tests/test_api.py::test_total[€] - AssertionError: nope\n1 failed in 0.2s\n",
            "",
            true, Some(1)
        )
        .unwrap();
        assert!(first.complete);
        assert_eq!(
            first.normalized["tests"][0]["node_id"],
            shifted.normalized["tests"][0]["node_id"]
        );
        assert_eq!(
            first.normalized["tests"][0]["message"],
            shifted.normalized["tests"][0]["message"]
        );
        assert_ne!(
            first.normalized["tests"][0]["evidence_line"],
            shifted.normalized["tests"][0]["evidence_line"]
        );
    }

    #[test]
    fn targeted_early_or_truncated_pytest_tracks_both_completion_axes() {
        // `-x` stops only at a failure, so a green `-x` run covered everything
        // and a failing one may not have (#299).
        let green = normalize_coding_output(
            &strings(&["pytest", "-x"]),
            "1 passed in 0.1s\n",
            "",
            true,
            Some(0),
        )
        .unwrap();
        assert!(green.selection.exhaustive, "{:?}", green.warnings);
        let stopped = normalize_coding_output(
            &strings(&["pytest", "-x"]),
            "FAILED tests/test_api.py::test_total - AssertionError\n1 failed, 1 passed in 0.1s\n",
            "",
            true,
            Some(1),
        )
        .unwrap();
        assert!(!stopped.selection.exhaustive);
        for args in [&["pytest", "--lf"][..], &["pytest", "--sw"]] {
            let stateful =
                normalize_coding_output(&strings(args), "1 passed in 0.1s\n", "", true, Some(0))
                    .unwrap();
            assert!(!stateful.selection.exhaustive, "{args:?}");
        }
        for (argv, capture_complete) in [
            (strings(&["pytest", "tests/test_api.py::test_total"]), true),
            (strings(&["pytest"]), false),
        ] {
            let result =
                normalize_coding_output(&argv, "1 passed in 0.1s\n", "", capture_complete, Some(0))
                    .unwrap();
            if !capture_complete {
                assert!(!result.complete);
            } else {
                assert!(result.complete);
            }
            if !capture_complete {
                assert!(!result.selection.exhaustive);
            }
            if argv.iter().any(|arg| arg.contains("::")) {
                assert_eq!(
                    result.selection.scopes[0],
                    "pytest:tests/test_api.py::test_total"
                );
            }
        }
    }

    #[test]
    fn cargo_failure_requires_proven_harness_exhaustion() {
        let output = "test module::case ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n";
        let broad = normalize_coding_output(
            &strings(&["cargo", "test", "--lib"]),
            output,
            "",
            true,
            Some(101),
        )
        .unwrap();
        assert!(broad.complete);
        assert!(!broad.selection.exhaustive);
        assert_eq!(broad.normalized["exact_harness"], false);

        let exact = normalize_coding_output(
            &strings(&["cargo", "test", "-p", "fixture", "--lib"]),
            output,
            "",
            true,
            Some(101),
        )
        .unwrap();
        assert!(exact.complete);
        assert!(exact.selection.exhaustive);
        assert_eq!(exact.normalized["exact_harness"], true);

        let all_harnesses = normalize_coding_output(
            &strings(&["cargo", "test", "--workspace", "--no-fail-fast"]),
            output,
            "",
            true,
            Some(101),
        )
        .unwrap();
        assert!(all_harnesses.complete);
        assert!(all_harnesses.selection.exhaustive);
        assert_eq!(all_harnesses.normalized["no_fail_fast"], true);

        let success = normalize_coding_output(
            &strings(&["cargo", "test", "--workspace"]),
            "test module::case ... ok\ntest result: ok. 1 passed; 0 failed\n",
            "",
            true,
            Some(0),
        )
        .unwrap();
        assert!(success.selection.exhaustive);
        assert_eq!(success.normalized["test_failure_seen"], false);
    }

    /// #313: real cargo 1.98 `--no-fail-fast` output where `tests/a.rs`
    /// aborted before reporting. Starts are on stderr, reports on stdout.
    #[test]
    fn cargo_harness_accounting_names_the_harness_that_never_reported() {
        let stdout = "\nrunning 1 test\ntest tests::lib_ok ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n\nrunning 1 test\n\nrunning 1 test\ntest b_ok ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n";
        let stderr = "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.00s\n     Running unittests src/lib.rs (target/debug/deps/nff-7c4eb23bac9b648c)\n     Running tests/a.rs (target/debug/deps/a-7c1c85b1797f517a)\nerror: test failed, to rerun pass `--test a`\n\nCaused by:\n  process didn't exit successfully: `target/debug/deps/a-7c1c85b1797f517a` (signal: 6, SIGABRT: process abort signal)\n     Running tests/b.rs (target/debug/deps/b-4bc7015006488a54)\n   Doc-tests nff\nerror: 1 target failed:\n    `--test a`\n";
        let result = normalize_coding_output(
            &strings(&["cargo", "test", "--no-fail-fast"]),
            stdout,
            stderr,
            true,
            Some(101),
        )
        .unwrap();
        assert_eq!(
            result.normalized["harnesses"],
            json!({"started": 4, "reports": 4, "finished": 3, "unfinished": ["tests/a.rs"]})
        );
        // A crash before the report header leaves nothing to pair: counts only.
        let crashed = normalize_coding_output(
            &strings(&["cargo", "test"]),
            "",
            "     Running unittests src/lib.rs (target/debug/deps/a-1)\nerror: test failed, to rerun pass `--lib`\n",
            true,
            Some(101),
        )
        .unwrap();
        assert_eq!(
            crashed.normalized["harnesses"],
            json!({"started": 1, "reports": 0, "finished": 0, "unfinished": []})
        );
        // Not a test invocation: no harness accounting at all.
        let check =
            normalize_coding_output(&strings(&["cargo", "check"]), "", "", true, Some(0)).unwrap();
        assert!(check.normalized.get("harnesses").is_none());
    }

    /// #308: the marker is set only when every started harness, package,
    /// or file finished and named its tests.
    #[test]
    fn names_every_test_that_ran_requires_finished_and_named_reports() {
        let marker = |argv: &[&str], stdout: &str, stderr: &str, exit: i32| {
            normalize_coding_output(&strings(argv), stdout, stderr, true, Some(exit))
                .map(|result| result.normalized[NAMES_EVERY_TEST_THAT_RAN].clone())
        };
        let started = "     Running unittests src/lib.rs (target/debug/deps/calc-1)\nerror: test failed, to rerun pass `--lib`\n";
        let failfast = "\nrunning 2 tests\ntest tests::zero ... ok\ntest tests::adds ... FAILED\n\nfailures:\n    tests::adds\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        // A fail-fast cargo baseline names both tests of the harness it ran.
        assert_eq!(
            marker(&["cargo", "test"], failfast, started, 101),
            Some(json!(true))
        );
        // Quiet output announces two tests and names only the failure.
        let quiet = "\nrunning 2 tests\n.F\nfailures:\n    tests::adds\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        assert_eq!(
            marker(&["cargo", "test", "-q"], quiet, started, 101),
            Some(json!(false))
        );
        // A binary that died before reporting.
        let crashed = format!(
            "{started}\nCaused by:\n  process didn't exit successfully: `target/debug/deps/calc-1` (signal: 6, SIGABRT: process abort signal)\n"
        );
        assert_eq!(
            marker(&["cargo", "test"], "\nrunning 2 tests\n", &crashed, 101),
            Some(json!(false))
        );
        // A signal after a finished report still refuses.
        assert_eq!(
            marker(&["cargo", "test"], failfast, &crashed, 101),
            Some(json!(false))
        );
        // A compile failure starts no harness: Cargo's text cannot say nothing was built.
        assert_eq!(
            marker(
                &["cargo", "test"],
                "",
                "error[E0425]: cannot find value `x`\n --> src/lib.rs:1:1\nerror: could not compile `calc` (lib test) due to 1 previous error\n",
                101
            ),
            Some(json!(false))
        );
        // Go: an init panic fails the package with no failing test, so
        // tests may have run unnamed; a build failure ran none.
        assert_eq!(
            marker(
                &["go", "test", "-v", "./..."],
                "panic: init boom\n\ngoroutine 1 [running]:\nFAIL\texample.com/m\t0.36s\nFAIL\n",
                "",
                1
            ),
            Some(json!(false))
        );
        assert_eq!(
            marker(
                &["go", "test", "-v", "./..."],
                "FAIL\texample.com/calc [build failed]\nFAIL\n",
                "# example.com/calc\n./calc.go:3:37: syntax error\n",
                1
            ),
            Some(json!(true))
        );
        // Go without -v names failures only.
        assert_eq!(
            marker(
                &["go", "test", "./..."],
                "--- FAIL: TestAdd (0.00s)\nFAIL\nFAIL\texample.com/calc\t0.01s\nFAIL\n",
                "",
                1
            ),
            Some(json!(false))
        );
        // unittest: a loader failure hides a module's tests.
        assert_eq!(
            marker(
                &["python3", "-m", "unittest", "-v"],
                "",
                "test_broken (unittest.loader._FailedTest.test_broken) ... ERROR\ntest_ok (test_ok.U.test_ok) ... ok\n\n----------------------------------------------------------------------\nRan 2 tests in 0.000s\n\nFAILED (errors=1)\n",
                1
            ),
            Some(json!(false))
        );
        // pytest: verbose and consistent, versus an internal error.
        assert_eq!(
            marker(
                &["pytest", "-v"],
                "tests/test_a.py::test_a FAILED\ntests/test_a.py::test_b PASSED\n=== 1 failed, 1 passed in 0.01s ===\n",
                "",
                1
            ),
            Some(json!(true))
        );
        assert_eq!(
            marker(
                &["pytest", "-q"],
                "F.\n=== 1 failed, 1 passed in 0.01s ===\n",
                "",
                1
            ),
            Some(json!(false))
        );
        assert_eq!(
            marker(
                &["pytest", "-v"],
                "INTERNALERROR> RuntimeError: boom\n=== no tests ran in 0.01s ===\n",
                "",
                3
            ),
            Some(json!(false))
        );
    }

    #[test]
    fn cargo_scopes_are_canonical_and_stop_at_harness_arguments() {
        let args = strings(&[
            "test",
            "--package=fixture",
            "--test=api",
            "--",
            "--test",
            "not-a-cargo-target",
        ]);
        assert_eq!(
            cargo_rust_scopes("cargo", &args),
            strings(&["cargo:test:package=fixture", "cargo:test:test=api"])
        );
        assert!(cargo_exact_test_harness(&args));

        let wildcard = strings(&["test", "-p", "fixture*", "--lib"]);
        assert!(!cargo_exact_test_harness(&wildcard));
    }

    #[test]
    fn structured_and_text_rust_diagnostics_share_identity_components() {
        let argv = strings(&["cargo", "check", "--message-format=json"]);
        let structured = normalize_coding_output(
            &argv,
            r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","code":{"code":"E0308"},"spans":[{"file_name":"src/lib.rs","line_start":20,"column_start":5,"is_primary":true,"label":"expected u8"},{"file_name":"src/lib.rs","line_start":7,"column_start":1,"is_primary":false,"label":"defined here"}]}}"#,
            "",
            true, Some(101)
        )
        .unwrap();
        let text = normalize_coding_output(
            &strings(&["rustc", "src/lib.rs"]),
            "",
            "error[E0308]: mismatched types\n  --> src/lib.rs:99:5\n",
            true,
            Some(1),
        )
        .unwrap();
        let structured = &structured.normalized["diagnostics"][0];
        let text = &text.normalized["diagnostics"][0];
        assert_eq!(structured["diagnostic_code"], text["diagnostic_code"]);
        assert_eq!(structured["message"], text["message"]);
        assert_eq!(structured["spans"].as_array().unwrap().len(), 2);
        assert_ne!(structured["spans"][0]["line"], text["spans"][0]["line"]);
    }

    #[test]
    fn malformed_structured_output_falls_back_without_claiming_completeness() {
        let result = normalize_coding_output(
            &strings(&["cargo", "test", "--lib", "--message-format=json"]),
            "{malformed}\ntest module::case ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n",
            "",
            true,
            Some(101),
        )
        .unwrap();
        assert!(!result.complete);
        assert_eq!(result.normalized["tests"][0]["node_id"], "module::case");
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("malformed"))
        );
    }

    #[test]
    fn unknown_commands_do_not_claim_a_provider() {
        assert!(
            normalize_coding_output(&strings(&["custom", "test"]), "error", "", true, Some(1))
                .is_none()
        );
    }

    #[test]
    fn very_long_line_and_item_flood_hit_bounds_without_partial_parsing() {
        let long_line = "x".repeat(MAX_PROVIDER_BYTES + 32);
        let long =
            normalize_coding_output(&strings(&["pytest"]), &long_line, "", true, Some(0)).unwrap();
        assert!(long.limits.bound_hit);
        assert_eq!(long.limits.lines_examined, 0);
        assert!(!long.complete);

        let mut flood = (0..MAX_PROVIDER_TESTS + 20)
            .map(|index| format!("tests/test_many.py::test_{index} PASSED"))
            .collect::<Vec<_>>()
            .join("\n");
        flood.push_str("\n500 passed in 1.0s\n");
        let flooded =
            normalize_coding_output(&strings(&["pytest"]), &flood, "", true, Some(0)).unwrap();
        assert!(flooded.limits.bound_hit);
        assert_eq!(flooded.limits.items_emitted, MAX_PROVIDER_ITEMS as u64);
        assert!(!flooded.complete);
        assert!(!flooded.selection.exhaustive);
    }

    #[test]
    fn tests_beyond_the_full_records_keep_their_names_failures_first() {
        let status = |index: usize| match index {
            700..=701 => "FAILED",
            800 => "SKIPPED (no)",
            _ => "PASSED",
        };
        let run = |name: &dyn Fn(usize) -> String| {
            let mut out = (0..1_000)
                .map(|index| format!("t.py::{} {}\n", name(index), status(index)))
                .collect::<String>();
            out.push_str("==== 2 failed, 997 passed, 1 skipped in 1.0s ====\n");
            normalize_coding_output(&strings(&["pytest", "-v"]), &out, "", true, Some(1)).unwrap()
        };
        let result = run(&|index| format!("test_{index:04}"));
        assert!(result.complete, "{:?}", result.warnings);
        assert_eq!(result.limits.items_emitted, MAX_PROVIDER_ITEMS as u64);
        assert_eq!(result.normalized[NAMES_EVERY_TEST_THAT_RAN], true);
        let records = result.normalized["tests"].as_array().unwrap();
        assert_eq!(records.len(), MAX_PROVIDER_ITEMS);
        let failed = |record: &&Value| record["status"] == "failed";
        assert_eq!(records.iter().filter(failed).count(), 2);
        let named = named_results(&result.normalized).collect::<BTreeMap<_, _>>();
        assert_eq!(named.len(), 1_000);
        assert_eq!(named["t.py::test_0800"], "skipped");
        assert_eq!(named["t.py::test_0999"], "passed");

        // Names too long for the output limit: the run is not complete.
        let long = run(&|index| format!("test_{index:04}{}", "x".repeat(1_030)));
        assert!(!long.complete);
    }

    proptest! {
        #[test]
        fn normalization_is_deterministic_and_bounded_for_arbitrary_text(
            fragments in prop::collection::vec(".{0,80}", 0..500),
            provider in 0usize..5,
            capture_complete in any::<bool>(),
        ) {
            let text = fragments.join("\n");
            let argv = strings(match provider {
                0 => &["cargo", "check", "--message-format=json"][..],
                1 => &["pytest", "-q"],
                2 => &["python3", "-m", "unittest", "-v"],
                3 => &["go", "test", "-v", "./..."],
                _ => &["npx", "jest", "--json"],
            });
            let first = normalize_coding_output(&argv, &text, "", capture_complete, Some(0)).unwrap();
            let second = normalize_coding_output(&argv, &text, "", capture_complete, Some(0)).unwrap();
            prop_assert_eq!(&first, &second);
            prop_assert!(first.limits.lines_examined <= first.limits.max_lines);
            prop_assert!(first.limits.items_emitted <= first.limits.max_items);
            prop_assert!(first.limits.output_bytes <= first.limits.max_output_bytes);
        }
    }
}
