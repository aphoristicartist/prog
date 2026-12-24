# Coding-output providers

`prog run` applies a small, internal normalization layer to recognized pytest,
`python -m unittest`, Cargo/rustc, `go test`, `node --test`, and Jest/Vitest invocations. The provider is pure over captured argv, stdout,
and stderr (plus the Vitest test files a report names, see below): it never
executes another command, and the original redacted
capture remains stored and cursor-addressable if matching or parsing fails.

The normalized value is stored at `/provider`. Its observation record exposes
the provider and parser identities plus the exact selection and completeness
assessment:

```bash
prog run -- pytest -q
prog expand pc1_... --path /provider
prog cache observations --limit 1
```

## Supported inputs

| Provider | Recognized invocations | Preferred input | Text fallback |
|---|---|---|---|
| `pytest.v1` | `pytest`, `py.test`, `python -m pytest` | A complete `pytest-json-report` object captured on stdout or stderr | Node IDs, statuses, terminal summary, targets, and early-stop markers |
| `cargo_rustc.v1` | `rustc`; Cargo `bench`, `build`, `check`, `clippy`, `rustc`, and `test` | Cargo/rustc JSON diagnostics | rustc diagnostics and stable libtest lines |
| `unittest.v1` | `python`, `python3`, or `python3.N` `-m unittest` (with or without `discover`) | — | `-v` per-test lines (Python 3.9 to 3.15 id formats), `FAIL:`/`ERROR:`/`UNEXPECTED SUCCESS:` blocks, and the `Ran N tests` summary |
| `go_test.v1` | `go test` | `-json` events (test2json) | `-v` lines (`=== RUN`, `--- PASS/FAIL/SKIP:`) and per-package `ok`/`FAIL`/`?` lines |
| `node_test.v1` | `node [options] --test [options] [files]`, not `node script.js --test` | TAP (`--test-reporter=tap`, the default without a terminal before Node 23) | The spec reporter (the default since Node 23) |
| `js_test.v1` | `jest`, `vitest`, `npx`/`bunx`/`pnpx jest\|vitest`, `pnpm\|yarn [exec] jest\|vitest`, and `npm\|pnpm\|yarn\|bun [run] test` when the output is recognized | The JSON report on stdout: `jest --json`, `vitest run --reporter=json --outputFile=/dev/stdout` | The `Tests:` summary and the failing tests it names |

## Which runs can prove a fix

A fix is proven only from output that names every test that ran, so a
missing test means it did not run:

| Runner | Provable | Never provable |
|---|---|---|
| Cargo | `cargo test` (verbose by default) | `cargo test -q`, `-- --nocapture`, a run with a test binary that never finished a libtest report |
| pytest | `pytest -v` (also under pytest-xdist), a `pytest-json-report` | `pytest -q`, default `pytest`, `-k`, `--lf`, `--ff`, `--sw`, `-s`, a failing `-x` run, a test that passed only on a rerun, `--reruns` with a JSON report |
| unittest | `python -m unittest -v` | default verbosity, `-q`, `-k`, `-c` |
| Go | `go test -v`, `go test -json` | `go test` without `-v` or `-json`, `-run`, `-skip`, `-list` |
| Jest | `jest --json` (also through `npx` or `npm test -- --json`) | any text output, `-t`, `--onlyChanged`, `--shard`, a test that passed only on a retry, a `test.failing` test |
| Vitest | `vitest run --reporter=json --outputFile=/dev/stdout` | any text output, `--reporter=json` without `--outputFile=/dev/stdout`, `-t`, `--changed`, a test that passed only on a retry, a `test.fails` test |
| Playwright | `playwright test --reporter=json` (also through `npx`, `pnpm exec`, or a package script) | the `list`, `line`, and `dot` reporters, `--grep`, `--project`, `file:line`, `--last-failed`, `--only-changed`, `--shard`, a flaky test that passed only on retry, a `test.fail()` test, a failing `-x` run |
| Bun | never: `bun test` names only failures in agent sessions and has no stdout report | every `bun test` run gives failures and counts only |
| Node | `node --test` with the spec or TAP reporter (Node 20 to 26; Node 18 with TAP) | the `dot`, `junit`, and custom reporters, `--test-name-pattern`, `--test-skip-pattern`, `--test-only`, `--test-shard`, `--test-force-exit`, `--test-rerun-failures`, a `todo` or `expectFailure` test |

Cargo test ids start with the test binary that ran them: `calc tests::adds`
for a crate's unit tests, `calc tests/it.rs adds` for an integration test.
libtest prints only `tests::adds`, which repeats across crates, so without the
binary a passing test of one crate could stand in for a deleted test of
another. Cargo announces binaries on stderr and each prints its report on
stdout; prog pairs them in order and refuses the run when they do not pair up.
Before Cargo 1.100 the announcement does not say which package an integration
test belongs to, so prog keeps the binary's build hash
(`tests/it.rs#c95c9318`). When a new dependency changes that hash, the failure
stays unproven unless the run selected one package. Two packages whose
libraries or programs have one name get the hash too. Doctest names already
carry their source path. They carry the line number as well
(`src/lib.rs - add (line 3)`), so a failing doctest that moves to another line
stays unproven; fix the code first and edit the lines above it later.

A binary that opened its report and never closed it (a test called
`process::exit(0)`) makes the run `not_proven` even when Cargo exits 0, and
the receipt names it. A binary with its own harness (`harness = false`, which
includes Criterion benches under `--all-targets`) reports nothing prog can
read, so a run that includes one cannot prove a fix; select the libtest
targets instead (`--lib`, `--test name`).

pytest ids are read whole, including spaces inside parameters
(`test_p[hello world]`), and each status comes from the word pytest prints
after or before the id, never from a skip reason or a parameter. Result lines
count only before the first report section (`= FAILURES =`, `= PASSES =`), so
captured output shown later is not a result. A failed subtest fails its test.

pytest and Go number test cases that have no name of their own by position:
`test_p[cfg1]`, `TestP/x#01`. Deleting `cfg1` turns `cfg2` into `cfg1`. When a
failing test has such a number and the rerun has fewer cases of that name, prog
calls it `renumbered` and proves nothing. prog cannot see that the failing case
was replaced by another one in the same list, or that cases are gone when the
failing run was quiet and named only its failures. It does not know the numbers
other tools add (`case_1` in rstest). Give the cases names (`ids=` in pytest)
to compare them safely.

Only tests in `.py` files have a node id prog reads. A doctest in a text file
(`README.rst::README.rst`, from `--doctest-glob`) is counted but never named, so
its fix stays unproven.

A pass that needed a rerun (pytest-rerunfailures, pytest-retry, `flaky`) does
not prove a fix. The text report shows reruns; a JSON report keeps only the
last attempt, so prog refuses one when the argv asks for `--reruns` or the
test is marked `flaky`. Reruns configured only in an ini file are invisible in
a JSON report.

A test that is expected to fail (`test.failing`, `test.fails`) reports
`passed` while it still fails, so prog records it as `xfailed`. Jest's JSON
report marks such tests. Vitest's (5.1) does not, so prog looks for the marker
in the test file the report names: `test.fails('title', …)` marks that test,
and a marker without a plain title (`.each`, `{ fails: true }`) leaves every
pass of that file `unverified`. So does a test file prog cannot read: one that
is missing, or larger than 1 MiB. A marker behind an alias or a helper from
another file is not found. Both reports show retries: Jest counts
`invocations`, and Vitest keeps the failed attempt's error.

Two Jest or Vitest tests may have one name: `test.each` without a placeholder,
or a file that runs in two projects. Their id says so
(`a.test.js > adds [2 tests with this title]`), so the failure stays unproven
when one of them is deleted.

A test can print a line that looks like a result. prog reads result lines only
where the runner prints them, and refuses a run whose named results do not add
up to its own summary, or that lets tests write to the same stream
(`cargo test -- --nocapture`, `pytest -s`). `go test -v` always shares the
stream, so a result for a test that is not running counts as printed;
`go test -json` tells test output apart, and also copes with a test that
prints no newline before its result. prog cannot detect output that a
test forges completely and consistently, or capture turned off only in a
configuration file (`addopts = -s`).

`node --test` does not say which file a passing test is in. An id is the test's
title below its suites (`calc > adds`), and a title that several tests share
says so: `adds [2 tests with this title]`. When one of them is deleted, the id
changes and the failure stays unproven. Node prints a test's own output between
the results, so the results must be exactly the ones Node's summary counts;
otherwise the run proves nothing. A line that reads like a failed test
(`✖ inner (1.2ms)`) makes the run `not_proven` instead of `failing` when Node
counts no failure and exits 0. A test that regularly prints lines like
`✔ done (3ms)`, or a title with a line break, needs `--test-reporter=tap`. A
file Node could not load is listed like a test, by its path. prog counts it as
an error and names no test for it, so no later run can prove that failure
fixed; like a compile error, it stays open for eight runs, and for as long as
the file is missing.

A package script (`npm test`, `pnpm test`, `bun run unit`) counts as
`node --test` when the package manager prints that command and prog can read
all of it: `node --test`, also after variables (`NODE_ENV=test`) and next to
steps of other programs joined with `&&` (`tsc && node --test`). A command that
runs `node --test` more than once (`npm test --workspaces`, `node --test a &&
node --test b`) prints several summaries and never proves a fix; capture each
run by itself. Filters in the script count like filters on the
command line. A script with other shell syntax (`|| true`, `;`, pipes, `$NAME`)
reports its failures but never proves a fix. With `--silent` the command is not
printed, so the run is stored but names no test.

`uv run [options] <command>` is judged as the command it runs, so
`uv run pytest -v` and `uv run -m pytest -v` prove a fix exactly like
`pytest -v`. A package script (`npm test`, `npm run e2e`) is judged by the
runner its output shows: Jest or Vitest, then Playwright, then Bun.

Jest 30 and Vitest 5 switch to a failures-only reporter when they detect an AI
agent (`CLAUDECODE`, `CODEX_THREAD_ID`, `AI_AGENT`, ...). Their text output then
never names passing tests, even with `--verbose`, so only the JSON report can
prove a fix. Bun 1.3 does the same for `bun test` and has no report on stdout;
`prog recipe bun-test` reads its JUnit report
([recipes](modern-toolchain-recipes.md#comparing-report-runs)).
Playwright's `list` reporter names passing tests, but `line` and `dot` do not,
and their summary counts a `test.fail()` test that failed as passed, so only
`--reporter=json` proves a fix (checked against Playwright 1.65.0 and Bun
1.3.14). Vitest 5 writes `--reporter=json` to `.vitest/json/output.json`
unless `--outputFile=/dev/stdout` is given; prog never reads report files.

Runs that stop at the first failure (`cargo test` without `--no-fail-fast`,
`pytest -x`, `python -m unittest -f`, `go test -failfast`, `jest --bail`) can be the failing
run of a comparison, never the passing one unless it ran to completion. Each
provider also refuses: a summary that disagrees with the process exit code, a
cut-off stream (no `Ran N tests`, no package result, a truncated report), a
module, package, or test file that failed to import, build, or load
(`unittest.loader._FailedTest`, `[build failed]`, Jest's "Test suite failed
to run", which RTK's filters have reported as passing), and a test that
panicked or timed out before later tests ran.

`prog recipe cargo-test` adds `--message-format=json` to a Cargo test argv when
the option is absent. The expanded argv is recorded in the recipe envelope.
User-supplied argv is never converted into a shell string.

Structured and text encodings retain distinct `input_format` values inside
`/provider`, but share one stable observation parser identity per provider.
Equivalent evidence therefore remains comparable across a format transition.

## Completeness and selection

Two independent axes are recorded per observation, and only the combination
permits absence claims:

- `provider.complete` — whether the captured input was fully normalized
  within provider bounds. It is `false` when the capture itself was
  truncated, a provider bound (items, lines, bytes, spans, string length)
  was hit, or Cargo/rustc structured output was malformed. A line that starts
  with `{` counts as malformed only when the command asked for JSON or the
  output holds a Cargo message; otherwise a test printed it. Incomplete
  provider output changes the observation's capture stop reason to
  `derivation_windowed`; it cannot prove a finding resolved.
- `selection.exhaustive` — whether the executed command plausibly covered
  the whole selected test universe. A pytest run that stopped early, a JSON
  report without `exitcode` or with deselected tests, or a failing Cargo
  test invocation without one exact package+harness target or
  `--no-fail-fast` keep normalization complete but mark selection
  non-exhaustive. A non-exhaustive subject cannot authorize `resolved`; the
  warning names the unproven side. A non-exhaustive baseline can, against an
  exhaustive rerun of the same command, because it still reports every
  failure it saw (see [delta.md](delta.md)). Runner-reported skips mark the
  selection `excludes_skipped_tests` when they are its only gap.

Targets become explicit selection scopes. A targeted pytest run is exhaustive
only for that target, never for a broader suite. Cargo target flags likewise
become namespaced scopes. Delta comparison still requires the normal
invocation, scope, provider/parser, capture, workspace, and source-state proof.

## Bounds and fallback

Provider work is capped at 1 MiB of input, 10,000 lines, 512 normalized items,
1 MiB of normalized output, 32 spans per structured diagnostic, and 2,048
characters per retained string. Hitting any bound makes the result incomplete.

A run with more than 512 tests keeps full records for its failing tests first.
The other tests are kept by name in `/provider/normalized/more_tests`, one
string of names per status, and count like any other test when runs are
compared. Finding derivation visits 10,000 nodes per capture, and each line of
output counts twice. A run that names more than 512 tests can therefore prove a
fix up to about 3,600 lines of output (3,644 tests with `pytest -v`; fewer with
`go test -v` or TAP, which print several lines per test). A longer one says
`derivation_windowed`.

Malformed and unsupported output remains available through `/stdout/text`,
`/stderr/text`, and `/failure_sections`. Generic deterministic findings remain
the fallback; provider failure never removes captured evidence or causes a
second execution.

The unittest, Go, and Jest/Vitest providers keep their real-tool fixtures
(Python 3.9 and 3.15, Go 1.27, Jest 30, Vitest 5) and refusal cases next to
the code in `crates/prog-core/src/coding_provider/`. The checked-in golden
matrix for pytest and Cargo lives under
`crates/prog-core/tests/fixtures/providers/` and includes success, failure,
negative, malformed, truncated, reordered, Unicode, line-shift,
tool-output-variant, and no-match cases. Property tests pin deterministic
bounded behavior.
