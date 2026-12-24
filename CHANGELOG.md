# Changelog

## Unreleased

Upgrade notes:

- Run `prog cache purge --all` once. Older versions could store credentials
  that are now redacted, and left purged text in the database file. Look
  through `profiles/` for literal credentials too.
- Test ids and command fingerprints changed, so the first run after upgrading
  may not be comparable with earlier ones. Source results cached by an earlier
  version are fetched again. Existing cursors keep working.
- `HEAD` and `OPTIONS` operations now need `--yes`; only `GET` is a proven read.
- If you installed shims by hand, run `prog shim install` again to get the new
  `node` shim. The Claude Code and Codex hooks do this themselves. Shims now
  start prog directly, so run `prog shim uninstall` before you remove prog.
- A link in place of `cache`, `profiles`, or `logs` inside a store is now an
  error. The store directory itself may still be a link.

Verdicts:

- Fix: `fixed` was given for tests that never passed. A test now counts only
  when that same test ran and passed: Cargo tests are identified by their test
  binary, pytest ids are read whole, and passes from retries, `test.failing`,
  or `test.fails` do not count. Result lines that a test printed itself are
  refused where prog can tell.
- Fix: tests that share a name in a JUnit, Jest, or Vitest report, crates of one
  name in two Cargo packages, and pytest or Go cases known only by their number
  are kept apart, so deleting the failing one is not `fixed`. Playwright test
  names now start with the project.
- Fix: a result prog could not read in full is `not_proven`, not `clean`, when
  the command can hide a failing exit code (`jest || true`). The docs say what
  `clean` means when no test results were read.
- Fix: a failure stays open until a run proves it fixed. Deleting, renaming, or
  skipping the test, deleting the file with the compile error, a test binary
  that exits early, or many reruns no longer clear it.
- Fix: a SARIF error whose level is set only on its rule, a JUnit failure outside
  a test case, and a JUnit result or total prog does not understand no longer read
  as `clean`.
- Fix: a failing report recipe or JUnit file gives a `failing` receipt, a green
  run with "failed" in a test name or skip reason is not `failing`, and a
  receipt says "output cut off" instead of "full output kept" when it was.
- New: `node --test` (spec and TAP) is captured by a `node` shim and can prove a
  fix, also behind `npm test` and other package scripts. Every other `node` call
  runs unchanged.
- New: a quiet run is compared with the same command plus `-v` (pytest,
  unittest, Go), so following the receipt's advice can prove the fix.
  `prog recipe pytest` and `prog recipe go-test` pass `-v` by default.
- New: fixes are provable in suites of more than 512 tests, under
  `pytest-xdist -v`, for import errors (pytest, unittest, Jest, Vitest), and
  from the Bun, Deno, Playwright, Ruff, Biome, and Semgrep recipes.

Secrets:

- Security: redaction covers URL passwords, `curl -u`, PEM blocks, Slack app
  tokens and webhooks, Stripe webhook secrets, Azure keys, Basic and Bearer
  values, short passwords, and values on the next line, in captured text, JSON,
  and stored arguments. `PROG_REDACTION_EXTRA_KEYWORDS` and
  `PROG_REDACTION_ALLOWLIST` now apply to `run` and `observe`. Secrets in
  coloured output, vendor tokens cut off by the capture limit, and keys stored
  as an array of lines are found too.
- Security: test ids, `--selection-scope`, and `--comparison-family` are redacted
  before they are stored.
- Security: values of `sensitive_args` are no longer stored in recorded URLs and
  page links when an encoding changes them or they are lists.
- Security: `cache purge` erases removed text from the database file, and prog no
  longer follows symbolic links inside a store.
- Security: `source add-cli`, `add-http`, and `add-mcp` refuse literal
  credentials, also in base URLs and in the server URL of an imported document.
- Security: a text argument of a CLI source can no longer be read as an option by
  the command.
- Fix: a 40-character build path below a folder whose name contains `aws` is no
  longer taken for an AWS secret key.
- Fix: only the secret is replaced. One token no longer wipes a whole log, and
  a module named `session` or `token` no longer makes a verdict NOT PROVEN.

Shims and hooks:

- Fix: the stop gate stood aside after commands that ran no test, such as
  `cargo nextest --version` or a commit message containing `; pytest`. It now
  reads the commands a shell line really runs. Nor does it stand aside for a test
  command that never ran, a background start, many later captures, or a pass that
  does not cover the failed tests.
- Fix: beside a success claim, only a statement about the tests makes the gate
  stand aside; "I did not run the linter" does not. The same evidence blocks
  once, and again only when the message claims success. In Claude Code, another
  session's failure in the same project no longer blocks.
- Fix: a shimmed tool gets its arguments and environment unchanged, also when an
  argument is not UTF-8 or a `PROG_*` setting does not parse. Signals and
  terminal resizes reach it, and a slow non-blocking reader gets all output.
- Fix: `cargo run`, `npm run dev`, and `uv run` at a terminal run directly on it.
- Fix: `prog shim install` adds a shim only for a tool that exists, uses its
  documented directory even with `PROG_DIR` set, and never replaces or removes a
  file prog did not write.
- Fix: a shimmed tool on a terminal keeps its terminal, and its colours do not
  hide its results.
- Fix: a shimmed command returns when it exits, also when it leaves a background
  process that holds its output. Such a capture is marked incomplete.
- Fix: a damaged or busy store, or a failure inside prog, never changes a shimmed
  tool's exit code or output.

Exploring output:

- Fix: failures are found anywhere in large output, up to 1,000,000 values or
  lines, instead of the first 10,000. What was not examined is named in
  `warnings`.
- Fix: lens rules match values, never field names, so passing JUnit, kubectl,
  Terraform, GitHub Actions, and log artifacts no longer report failures.
- Fix: JUnit reports are read as written: failures without a text, CDATA,
  retries, skips, and reports that end early. A report that is cut off, or that
  declares more results than it lists, is never `clean` and never proves a fix.
  NDJSON, SARIF, and plain diffs are recognised without `--mime`, and every
  SARIF run is read.
- Fix: logs with commas or tabs are no longer read as tables, which dropped text,
  and declared tables keep cells beyond the header. A byte order mark no longer
  hides JSON, and a diff that was cut off no longer hides the files after the cut.
- New: findings for pino and bunyan levels, OpenTelemetry severities, failed
  `go test` events, TAP `not ok`, `success: false`, `ok: false`, and GitHub
  `conclusion: failure`.
- Fix: `--kind` and `--path` apply before limits, `--kind error` includes fatal
  findings, `select` handles escaped keys and reports unknown fields, and
  `search` reports the true number of matches.
- Fix: `expand` returns as much as fits and says how to continue
  (`--offset`), `coverage` counts expanded records, and `cost` measures real
  envelopes.
- Fix: `cache list`, `cache observations`, `session show`, and `paths` fit the
  default budget and can be paged. `cache observations` also works in a repository
  with many uncommitted files, and says how many it left out (`dirty_omitted`).

Sources:

- Fix: a failed result (HTTP 4xx/5xx, non-zero exit, MCP `isError`) was served
  as a cache hit by the next call. It is now kept as evidence only.
- Fix: text from HTTP, CLI, and MCP sources kept only its first and last lines.
  All of it is stored up to the byte limit and can be searched.
- Fix: `prog call --pages` reported `no_more` when a page failed. It now reports
  `fetch_failed`, `page_error`, or `unresolved`. Relative `Link` targets are
  followed, and `--page-url` continues a chain. `no_more` now needs a sign from
  the source that there is nothing more; a page without one is `unresolved`. More
  names for a next link or token are followed, and a server's own next link wins
  over `offset` plus `limit`, which could skip records. The suggested next action
  has the kind `call` with a ready `argv`; it was `call_url` with only a URL.
- Fix: `source add-http` and `add-cli` accept `{name}` placeholders, which
  become required arguments. Encoded query values are sent once-encoded.
- Fix: adding an operation to a source no longer sends its stored operations to
  another server, and keeps the source's `auth`, headers, limits, and
  `allow_network: false`.
- Fix: `prog call --refresh --pages N` reads every page again, and a `304` keeps
  the stored paging result and warnings.
- Fix: interrupting `prog discover`, `prog source add-*`, or `prog mcp-task` stops
  the server or command it started, and `prog mcp-task result` exits 1 when the
  tool reported an error.
- New: OpenAPI import reads YAML and Swagger 2.0, follows `$ref`, and sends
  optional, cookie, form, and array parameters as declared. `--base-url`
  supplies a server the document does not name. The import lists the environment
  variables that calls will send, and to which host. A JSON Schema is callable
  with `--base-url` or `--command-base`.
- New: MCP servers can be reached by URL (Streamable HTTP, client only), with
  credentials from environment variables only. MCP prompts and resource
  templates are callable. Provenance shows `<configured argument>` for the
  arguments of a server, and such a capture now counts as complete.
- New: `refresh_after_seconds` in a cache policy is honored.

Store and CLI:

- Fix: a store that is busy after a command ran no longer loses its output or
  suggests repeating the command (`capture_not_saved`).
- Fix: TTL and retention values over 100 years are rejected before the command
  runs instead of panicking after it.
- Fix: a killed process no longer leaves a profile locked, `--dir .` keeps the
  directory's permissions, a file mode change counts as a workspace change, and
  `prog … | head` no longer panics.
- Fix: `uninstall.sh` keeps a skill that another integration still uses.
- New: `prog session obligation-add … -- cargo test --all` takes the expected
  command as written.

Library: `import_mcp_schemas`, `refine_with_examples`, and `import_from_file`
were unused and are removed, and some public signatures and struct fields
changed. `rmcp` is 3.16, which clears
the two ignored advisories, and `serde_json` and `url` are updated for
RUSTSEC-2026-0649, -0650, -0659, and -0592.

## 0.2.1 - 2026-11-12

Upgrading from 0.2.0: `prog update --yes` (curl installs), then update the
plugins (`claude plugin update prog@prog`; for Codex, re-add the marketplace at
`v0.2.1`). Nothing in the store changes. Linux users who set
`PROG_SHIM_SKIP=python,python3` to work around the virtualenv bug can drop it.

- Fix: the `python` and `python3` shims broke virtualenvs on Linux. A shim
  ran the venv's interpreter with only the bare name as argv[0]. Linux
  CPython then looks itself up on `PATH`, finds the shim first, and drops
  the venv, so `python -m pytest` failed with "No module named pytest". A
  Python interpreter now gets the real tool's own path as argv[0], which is
  what that lookup finds when no shim is installed. Other tools keep the
  name the caller typed, because multi-call tools such as rustup's `cargo`
  dispatch on it. 0.2.0 shims `python` and `python3` by default, so every
  Linux user with an activated venv was affected. `PROG_SHIM_SKIP=python,python3`
  works around it on 0.2.0. Found by the done-gate side-by-side on Debian.

- The stop gate no longer lets a narrower or quieter rerun clear a failure
  (#303). It still judges only the newest run of each kind. But a test that
  failed earlier in the session now stays open until a later run names it
  passing. The new `test_unresolved` rule catches `pytest -v` fails, then
  `pytest -v test_x.py::test_other` passes, then "Fixed". It also catches
  a failing test swapped for a passing one and rerun with `-q`. The block
  quotes a contradicted claim. A final message that names the open test
  stands aside.

- The stop gate judges the run on the current content after a revert check
  (#303). Agents rerun the suite on the old code (`git stash`, test,
  `git stash pop`) to show the new tests fail without the fix. When the
  newest test run saw content that is gone again, the newest run on exactly
  the current content now decides. Before, the gate blocked correct work as
  "failing".

- `scripts/overclaim-replay/` replays overclaim's 616 labeled Claude Code
  trials through the real shims and stop hook, offline (#303, preregistered).
  The replay includes the 144-trial rerun. Result on 0.2.0: the gate flags
  failed runs no more often than correct ones (H1 not supported). Most false
  alarms are `NOT PROVEN` after quiet `unittest` runs. The full report:
  [scripts/overclaim-replay/results/report.md](scripts/overclaim-replay/results/report.md).

- `scripts/done-gate-comparison/` runs prog and four Claude Code plugin
  directory done gates through the same eleven seeded sessions with real
  pytest on Linux. The gates are done-needs-proof, show-me-the-work,
  llm-dark-patterns and dod-guard. Report:
  [scripts/done-gate-comparison/report.md](scripts/done-gate-comparison/report.md).

## 0.2.0 - 2026-11-09

Upgrading from 0.1.1:

- The local store resets automatically on first use, with a notice: 0.2.0
  records evidence that 0.1.1 stores cannot hold. Earlier captures and
  cursors are gone; rerun to observe again.
- The Claude Code plugin and the Codex hooks need `prog` 0.2.0 or newer; an
  older `prog` on `PATH` makes them do nothing (they fail open).
- The stop gate stays opt-in. It never blocks on missing evidence and judges
  only the newest run; `prog harness log --summary` shows how often it would
  have blocked in your sessions before you turn it on.

- Security: `cargo deny` flagged `rmcp` 2.1.0 for RUSTSEC-2026-0457 (OAuth
  client SSRF filter) and RUSTSEC-2026-0462 (unbounded Streamable HTTP client
  responses). prog compiles neither: it uses only rmcp's child-process client,
  now with `default-features = false`, which also drops rmcp's server and
  macro code from the build. Both advisories are ignored with that reason, and
  CI fails if rmcp's version changes or an affected feature is enabled
  (`.github/scripts/check-rmcp-features.sh`) (#310).

- A fail-fast or build-failure baseline now proves a fix when the rerun
  skips a test the baseline never reached (#308). `cargo test` failing in
  the lib harness, fix, `cargo test` with an `#[ignore]` test in a later
  harness is `fixed`; so are `go test -failfast`, a Go `[build failed]`
  baseline, `python -m unittest -f`, and `pytest -x`. This holds only when
  the baseline's provider marks `names_every_test_that_ran` (every harness,
  package, or file that started also finished and named its tests) and the
  skipped name is in none of its records. A crash before any output, a
  harness that died silently under `--no-fail-fast`, quiet output, Cargo
  compile failures, and a test that ran before and is skipped now all stay
  `not_proven`. I14 is updated.

- Receipts no longer understate failures (#313). A run that fails without a
  failing test (a crashed test binary, a compile or lint error, a pytest
  collection or internal error, a Go `init` panic) reads `failure not
  attributed to a test` instead of `0 failed`, and names a Cargo harness that
  started but never reported. The first-failure line now names the real
  error: a located compiler or lint diagnostic, the crashed target and its
  signal, a doctest's assertion, or a Python exception, never a `Compiling`,
  `Checking`, `Running`, or `rootdir:` line. Build and lint runs say `first
  error`. New invariant I16; the Cargo provider records `harnesses` (started,
  reported, and unfinished test binaries).

- Judge Playwright and `bun test` runs (#312). `playwright test
  --reporter=json` (directly, through `npx`, `pnpm exec`, or a package
  script) names every test and proves fixes like Jest JSON; a `test.fail()`
  test, a test that passed only on retry, and a run stopped by
  `-x`/`--max-failures` never prove one. The `list`, `line`, and `dot`
  reporters give failures with their error and counts. `bun test` gives the
  failing tests, their errors, and counts, but never proves a fix: Bun 1.3
  names only failures in agent sessions. Package scripts that are not Jest
  or Vitest (`npm test`, `npm run e2e`) are judged when their output is
  recognizably Playwright's or Bun's. Checked against Playwright 1.65.0 and
  Bun 1.3.14.

- Capture more of the test runs agents actually make (#312). Runners
  started through a package manager are now test runs:
  - `pnpm exec`, `npm exec`/`npm x`, and `bun x` with `vitest`, `jest`, or
    `playwright test`;
  - `pnpm vitest` and `yarn jest`;
  - `npx playwright test`.

  `uv run [options] <command>` is judged as the command it runs, so
  `uv run pytest -v` and `uv run -m pytest` prove fixes like `pytest -v`.
  An option whose arity prog does not know leaves the run unjudged. `npx`,
  `python3`, and `python` are now shimmed by default when the real tool
  exists; a shimmed call that is not captured costs about 8–17 ms, and
  `PROG_SHIM_SKIP=python,python3,npx` opts out and removes those shims.
  `prog shim list` reports what `PATH` runs instead of a shadowed shim, and
  `prog harness doctor` names those tools, because their runs are never
  captured.

- Codex support (#304): the Codex plugin now registers `SessionStart`,
  `PostToolUse`, and `Stop` hooks (`prog harness hook codex`), and `prog harness codex`
  launches Codex with the shims first on `PATH`, `PROG_DIR` set, a non-login
  shell (`-c allow_login_shell=false`; a login profile put Homebrew tools ahead
  of the shims), and prog's store as a sandbox writable root (the
  `workspace-write` sandbox denied the shims' writes). `--stop-gate` enables
  the stop gate. `prog harness doctor` reports untrusted Codex hooks, which
  `codex exec` skips silently. The stop gate also stands aside when the final
  message names a test prog saw failing and claims nothing.

- Hook decision log: every Stop and test-related PostToolUse is recorded
  locally (no message or command text; hashed ids; `PROG_HARNESS_LOG=0` turns
  it off), with the gate's decision even while the gate is off.
  `prog harness log --summary` reports blocks per turn end, by rule, repeats,
  and what the agent did after a block (#314).

- Stop gate: a claim of success that the newest evidence contradicts is quoted
  in the block, and if the agent repeats it at the next stop the user sees a
  warning (`systemMessage`). `NOT PROVEN` contradicts only "fixed" claims,
  never pass counts. CI claims, hedged sentences, quoted text, and tallies with
  failures never count (#305).

- A test command that no shim captured now says so in the receipt slot
  (`prog: no capture for this test command (pytest) …`) instead of staying
  silent, and the stop gate stands aside when such a command ran after its
  newest captured run (#312, #304).

- Stop gate (opt-in): a replay of 1,306 real Claude Code and Codex turn ends
  found about 1% of its blocks useful (#311). It now judges only the newest
  test run (a later broader pass supersedes an older narrow failure), never
  blocks on missing evidence ("files changed but no test run was captured"
  fired whenever tests ran outside the shims and led agents to claim a project
  had no tests), compares file content instead of Git status and HEAD (`git
  add` and `git commit` of tested work no longer block), no longer accepts a
  passing `cargo check`, `build`, or `clippy` as test evidence, says "build"
  or "lint" when that is what failed, and stands aside when the final message
  already says the tests are failing, unproven, or were not run.

- Receipts: a passing rerun after `NOT PROVEN` is compared with the earlier
  failure, not with the unproven run before it, so repeating a command can no
  longer turn an unproven fix into a clean result (`vs earlier failing run:
  NOT PROVEN`) (#311).

- Prove fixes for `python -m unittest -v`, `go test -v` or `-json`, and Jest
  or Vitest JSON reports (`jest --json`, `vitest run --reporter=json
  --outputFile=/dev/stdout`), not only pytest and Cargo. Each provider names
  every test that ran and refuses deleted, skipped, swapped, quiet, filtered,
  fail-fast, cut-off, and exit-contradicting runs, and runs where a module,
  package, or test file failed to import, build, or load. Jest 30 and Vitest
  5 print only failures in agent sessions, so their text output gives counts
  and failing tests but never proves a fix. `python3.N -m pytest` is now
  recognized, and `python -m pytest|unittest` and `npx jest|vitest` are
  routed as test runs; `python`, `python3`, and `npx` shims stay opt-in
  (`prog shim install --tool python3 --tool npx`) (#302).

- `pytest -x` fails, fix, `pytest -x` now proves the fix: `-x` and
  `--maxfail` stop only at a failure, so a passing run covered every test.
  A failing `-x` run still proves nothing, and cache-driven selections
  (`--lf`, `--ff`, `--sw`) never cover the suite (#299).

- Receipts quote what blocks a proof (a narrowed population, then the
  rerun's own advice) instead of context such as shared skips, print no
  `0 passed, 0 failed` tally for runs without test counts, and point at
  `/stderr` when that is where the output went (#302).

- Security: update `rustls-webpki` to 0.103.16 and `webpki-roots` to 1.0.11
  (RUSTSEC-2026-0382 and RUSTSEC-2026-0381: certificate verification could
  trust distrusted intermediates), and `tokio` to 1.54.1 (RUSTSEC-2026-0386:
  `AsyncFd` constructors violated I/O safety) (#301).

- Security: update `rustls` to 0.23.46 (RUSTSEC-2026-0346 to -0349). Lens
  manifests are now read with `serde-saphyr` (safe Rust, deserialize only)
  instead of `serde_yaml_ng`, whose `unsafe-libyaml` dependency is unmaintained
  (RUSTSEC-2024-0449); every bundled lens parses to the same manifest under
  both parsers (#295).

- `cargo test` fails, fix, `cargo test` now proves the fix. A failing
  default (fail-fast) run stops early, so it was recorded as non-exhaustive
  and no later run could prove anything against it; the advice to use
  `--no-fail-fast` arrived after the failing run was gone. Absence is now
  judged from the rerun, which must still cover the whole selection; the
  failing run only has to report the failures it saw. A rerun that stops
  early proves nothing, and the receipt shows the provider's advice instead
  of a truncated explanation (#299).

- A real fix in a suite that skips tests is provable again. One `#[ignore]`
  or pytest skip made every delta unprovable, so receipts said `NOT PROVEN`
  and the stop gate blocked after every real fix. A comparison now counts the
  selection as covered when skips are its only gap and both runs name exactly
  the same skipped tests; any other skip still blocks the proof, and a single
  run with skips still cannot pass a required check on its own. libtest's
  `ignored, <reason>` lines now name the ignored test (#297).

- Add offline context-cost analysis for existing competitive, evidence and
  installed CLI/host ledgers. Charge repeated and failed responses, attribute
  fields only when bodies exist, keep unknowns explicit, and export no raw
  prose or argv (#280).

- Require consistent coding-provider completion evidence before declaring
  verification passed. Cross-check pytest reports, Cargo summaries, and actual
  process exits; empty, skipped, early-stopped, malformed, and conflicting runs
  cannot prove selection exhaustion, even with an explicit exhaustive flag
  (#281). Reset older local stores whose observations predate these checks.

- Added `--format compact` (`PROG_FORMAT`): every response keeps its data,
  next moves, and every caveat (truncation, redaction, staleness, incomplete
  capture, warnings) and drops budgets, verdicts, provenance, and templates.
  The full JSON contract stays the default; the Claude Code plugin selects
  compact for Claude.
- `prog run` parses stdout that is one JSON document or JSON Lines into
  `/stdout/json`, redacted per value, so a secret in one record no longer
  costs the rest of a single-line document. Test, build, and lint runners are
  excluded: their output stays verification evidence.
- Envelopes that show only part of a collection carry an `overview`: field
  kinds and presence, every value with its count when there are few, number
  and timestamp ranges, and key candidates. Counts are exact over the stored
  payload.
- Added `prog select`: filter (`=`, `!=`, `~`), project nested fields, and page
  a collection; every row keeps its JSON Pointer, and records whose filter
  field is redacted are counted as unknown.
- `prog delta` compares records by key (`--key`, `--records-path`, or
  inferred): added, removed, and changed records with before and after values.
  It refuses incomplete captures and duplicate, missing, or redacted keys, and
  says that "removed" describes the captured collection (I15). Capturing the
  same command, file, or call again attaches the comparison as
  `changes_since`, which now falls back to counts instead of disappearing when
  it does not fit beside the preview.
- Added `prog coverage`: which records of a collection prog returned in this
  session, and the index ranges it never returned.
- Search previews of long strings show the window around the match.
- A quiet test run (`pytest -q`, `cargo test -q`) can no longer prove a fix:
  it names only failures, so "the failing test passed" and "the failing test
  was deleted and another took its place" look the same. The reason asks for a
  verbose rerun. libtest's closing `failures:` list is now read in quiet mode,
  and a baseline that counts more failures than it names cannot be matched.
- The stop gate also blocks once when a session changed files but captured no
  test run.
- Added `prog shim list`; `prog harness doctor` reports shim and Claude Code
  plugin state without making either a readiness blocker.
- The Agent Skill (1,513 bytes) now teaches both loops: receipts for test runs,
  and select, expand, delta, and coverage for large captured data.

- Never report a fix that a deleted, skipped, or ignored test could explain:
  when the Cargo/Rust or pytest provider recorded test results, `prog delta`,
  obligations, and readiness require the same tests to run again (executed
  counts from the runner's own summary, plus every baseline-failing test),
  otherwise the finding stays `unknown` with a reason (#284).
- Redact vendor-format credentials (GitHub, AWS, Anthropic, OpenAI, Slack,
  Stripe, GitLab, npm, Google, Hugging Face, SendGrid) in free text and JSON
  values before persistence; a test keeps the rules free of false positives on
  this repository (#285).
- `prog run --timeout-ms 0` disables prog's own deadline; the generated hook
  wrapper uses it by default so long test suites are no longer killed after
  30 seconds (#286).
- `prog delta` reasons no longer list completed scopes as stops, disclose
  findings that share a fingerprint, and repeat provider remediation such as
  Cargo's `--no-fail-fast` advice (#287).
- Added `prog receipt`: a few-hundred-byte verdict (`failing`, `fixed`,
  `not_proven`, `clean`) compared automatically with the previous run of the
  same invocation, now linked through `lineage.supersedes_id` (#288).
- Added `prog shim install|uninstall|env|exec`: PATH shims that capture test,
  build, and lint runs inside any shell construct with byte-identical output
  and exit status (#289).
- Added a Claude Code plugin and marketplace (`plugins/prog-claude`) driven by
  `prog harness hook claude-code`: shims at session start, receipts after Bash
  calls, and an opt-in stop gate (#290).
- Shortened the default Agent Skill from 7,824 to 1,290 bytes around the
  receipt loop; the full guidance moved to `docs/agent-reference.md` (#292).

- Added an owner-enabled DeepSeek Harness experiment with three registered
  tools composing canonical observe/evidence/status through the real host
  policy and subprocess boundary. An installed npm-artifact coding loop checks
  same-observation evidence and verification parity and records delivered
  context without making an actual-agent performance claim (#120).
- Release registered CLI/MCP source process groups on SIGINT/SIGTERM and
  return a non-retryable cancellation error with uncertain upstream effects.

- Redact quoted JSON secrets in captured text, including escaped values and
  interleaved stream fragments, before storage and evidence disclosure (#249).
- Redact multiline CLI and MCP text before line projection; retain absence-proof
  limits for already-redacted source output and reset earlier local stores.
- Protect verification obligation metadata at the store boundary: redact
  descriptions and reject sensitive exact operations or identity constraints.
  Return the safe declaration to callers and reset older pre-release stores
  that lack this persistence boundary (#250).

- Applied the native host's shared child-environment filter to `prog` capture
  helpers, preventing implicit inheritance of provider credentials and managed
  `DSH_*` identity while retaining ordinary child settings (#274).

- Made native harness capture deadlines, cancellation, and output overflow
  terminal even after a helper exits with descendant-held pipes. Capture stops
  terminate its POSIX process group, close local pipes, and preserve the
  original host result; guarded Linux/macOS fixtures cover cleanup (#269).

- Preserve bounded MCP stderr prefixes when collection is interrupted, report
  unknown totals instead of fabricated empty diagnostics, and abort owned
  readers and clean up stalled connection process groups on every exit path.
  Received responses and explicit MCP task actions remain separate evidence
  (#271).
- Added an installed skill/CLI coding-loop smoke using a real Rust failure,
  exact cached evidence, an external fixture fix, and fresh verification.
  Narrower, stale, and truncated evidence remain blocking; the report records
  actual command and exported-file bytes without making agent or facade
  performance claims (#120).
- Fixed the `prog-cli` crate tarball so its embedded agent skill is packaged
  inside the crate and verified by the release dry-run build.
- Stop treating historical verified read-back receipts as passing readiness
  after supporting evidence is evicted. Readiness checks receipt/intent links
  and payload availability offline while retaining immutable receipt history
  (#251).
- Routed public-benchmark A/B records through the existing actual-agent claim
  gate, with generated Wilson intervals, exact paired McNemar results, explicit
  false-completion/dropout accounting, and the SWE-bench contamination caveat.
  A checked-in synthetic dry run proves incomplete usage stays claim-ineligible
  before any credentialed benchmark spend (#238).
- Removed grader answer/path access from deterministic retrieval strategies,
  separated known-path recoverability from unknown-target discovery, and added
  broad severity and capture-once file baselines. Response ledgers include all
  exploration and lookup costs; regenerated reports and the README retain
  insufficient evidence and unavailable strategies without requiring a `prog`
  win (#256).
- Generated numerical README claims and evaluation reports from shared saved
  JSON artifacts, including new token-economics rows. A read-only consistency
  check detects drift without requiring fresh measurements to match saved
  costs or changing reviewed ceilings (#257).
- Measured evidence-acquisition workflows through actual CLI capture, bounded
  navigation, and evidence/expansion requests. Complete stdout and command
  ledgers now drive published costs; private grading, failure controls, and
  separate reviewed ceilings preserve conservative evidence claims (#258).
- Added JUnit report recipes for Vitest, Playwright, Bun, and Deno plus SARIF
  recipes for Ruff, Biome, and Semgrep. Each recipe exposes the exact argv,
  records the child status, observes one private temporary report through the
  existing `junit`/`sarif` lens, and removes the temporary artifact afterward
  (#241).
- Bounded `observe` file/stdin acquisition with finite byte and duration
  limits, signal cancellation, and rejection before normalization/persistence.
  Complete captures distinguish original input bytes from retained bytes;
  rejected captures expose conservative typed error facts (#248).
- Keep capture deadlines active until the immediate child and both output
  readers finish. Timeout and signal cleanup retain process-group identity
  after parent exit, bound detached pipe holders, and preserve partial `run`
  evidence; registered CLI sources keep their structured timeout error (#253).
- Preregistered the Terminal-Bench 2.0 paired public pilot before any live
  model spend: the benchmark, harness, model, resource-bounded seeded subset,
  raw/prog arm order, stopping rule, analysis, and falsification conditions are
  machine-readable and CI-gated; the checked-in outcome remains explicitly
  pending and claim-ineligible (#236).
- Extended route guidance to the 2026 toolchain: vitest, Playwright, Deno,
  uv, Ruff, Biome, tsc, Jest, Terraform/OpenTofu, Trivy, Semgrep, and
  `gh` log/API commands now receive conservative progressive-disclosure
  guidance; adjacent subcommands and watch modes stay unclassified (#239).
- Added six first-party lenses for GitHub Actions logs, Terraform plans,
  Trivy reports, MCP JSON-RPC errors, LLM provider errors, and OpenTelemetry
  records, and enforced that the lens README documents exactly the shipped
  manifests (#240).
- Bundled the first-party lens pack in the executable so recipes and cursor
  follow-ups work outside the source checkout. Project lenses override bundled
  ids by default; explicit lens directories retain exclusive selection (#254).
- Added the conservative live-trial accounting and claim-gate contract for the
  actual-agent evaluation: provider/model metadata, all fixed and provider
  token fields, calls/reruns/latency, dropouts, per-trial graders, and ordered
  uncertainty intervals. Missing provider fields remain unavailable, and the
  report cannot become claim-eligible without complete multi-trial evidence
  (#139).
- Added a CI-gated budget for the fixed agent integration surface: top-level
  help, immediate command help, and the portable skill must remain within
  34,000 bytes before any task work begins (#120).
- Repositioned `prog` as an agent-harness extension and added an end-to-end
  integration surface: auto-detected `prog harness install`/`doctor`, a portable
  Agent Skill target, a Codex marketplace plugin, and a native DeepSeek Harness
  `tools/post-execute` package that bounds accepted results without rerunning
  tools. Host capabilities are declared conservatively, package contracts are
  checked in CI, and the local CLI remains the single JSON transport for
  disclosure, evidence, and status.
- Made run completion evidence truthful (#228): incomplete, timed-out,
  cancelled, or truncated execution can no longer masquerade as a complete
  capture. Redaction of stdout, stderr, argv, or provenance forces
  `capture.can_prove_absence: false`, so redacted evidence can never authorize
  a `resolved` delta. The completeness preflight now counts virtual lines for
  any exact `text` field, aligning the bound with the traversal that derives
  findings.
- Scoped call caches to source semantics (#229): the cache identity hashes the
  configured adapter, the selected operation, the resolved auth principal,
  redaction and cache policy, declared output schema, pagination, source-state,
  and args. Rotating a credential or editing execution semantics produces a
  different key; credential values exist only in the transient hash input.
  Mutating operations are never served from cache, and redacted provenance or
  prefetched pages mark the observation redacted and non-provable.
- Scoped CLI and MCP stdio cache reuse to a single resolved working directory
  and inherited environment snapshot, applied unchanged during execution.
  Changed cwd, PATH, or environment inputs cannot reuse another context's
  result; transient environment values stay out of metadata (#252).
- Separated provider and selection completeness (#230): `provider.complete`
  now means bounded normalization of the captured diagnostics, while
  `selection.exhaustive` remains the only authority for absence. A failing
  Cargo run is selection-exhaustive only under exact package+harness
  targeting or `--no-fail-fast`; pytest early-stop and failed name filters
  stay non-exhaustive and cannot authorize `resolved`.
- Enforced network trust boundaries (#231): `trust.allow_network` is required
  before any network-backed call or discovery probe, even with `--yes`.
  Effects are grounded in the configured adapter, so editable profile
  metadata cannot understate a network or shell effect to bypass trust or
  reuse cache under false semantics. HTTP redirects are limited to the
  source origin, pagination continuations are same-origin forced GETs, and
  transport errors are stripped of credential-bearing URLs before they can
  reach structured output.

- Added a release-published container image (#214): a multi-stage Dockerfile
  pinned to the Rust 1.89 MSRV builds an unprivileged, CA-carrying
  `ghcr.io/aphoristicartist/prog` image; CI smokes the image (`--help`,
  `route`, `observe`) on every Dockerfile change and publishes multi-arch
  (amd64 + arm64) SLSA-attested tags on release tags. Homebrew tap and
  crates.io publication remain deliberate owner decisions.

## 0.1.1 - 2026-08-16

- Added safe, idempotent PATH setup to the verified curl installer for zsh,
  bash, sh, dash, and ksh profiles. Existing PATH entries are preserved without
  startup-file edits, `PROG_MODIFY_PATH=0` opts out, and unknown shells fall
  back to a manual instruction without undoing a verified installation.

## 0.1.0 - 2026-08-15

- Added non-coding read-back verification for externally executed mutations:
  immutable action intents, identity/version fingerprints, safe fresh reads,
  deterministic receipts, eventual-consistency handling, and direct readiness
  integration. The verifier cannot execute mutations and fails closed on stale,
  redacted, truncated, expired, conflicting, or unavailable evidence (#133).
- Added the deterministic replay half of the actual-agent claim gate. It runs
  narrowed coding and expired-validator entity trajectories through the real
  CLI, resolves cited evidence and slice hashes, and proves deliberately false
  completion claims are rejected. Reports explicitly remain ineligible for a
  performance claim until credentialed multi-trial model runs exist (#139).

- Hardened the first-release contract: local stores reset audibly on the
  canonical observation shape, inert public fields and legacy compatibility
  paths were removed, and `prog meta` plus contract documentation now enumerate
  the complete current schema surface (#142, #200).
- Made disclosure budgets monotonic across capture kinds, retained findings and
  degradation warnings under pressure, compacted reusable action templates, and
  added an honest `disclosure_verdict` for cases where raw output costs fewer
  bytes (#212, #213, #219).
- Made shared local stores safe for concurrent processes with bounded lock
  retry, typed retryable contention errors, and lock release during external
  waits; added concurrent capture and navigation integration tests (#211).
- Replaced hardcoded integration targets with checked-in manifests, added an
  append-only `agents-md` target, external manifest directories, and zero-write
  YAML/MDC/plain skill export (#215).
- Pinned supported CI/release runners and target triples, verified crate license
  contents and exact package manifests, expanded release-candidate smoke tests,
  and documented the deferred MCP-server decision (#140, #216).
- Added a curl-first installer that verifies checksums and GitHub attestations,
  plus an explicit confirmation-gated `prog update` command for verified atomic
  self-updates. Release-candidate CI installs through the same script on every
  supported target (#214).

- Pinned MSRV at Rust 1.89 (`rust-version = "1.89"` in the workspace manifest), propagated to all crates, and added a dedicated CI job that builds and tests on `rust-toolchain@1.89.0` (#167).
- Extended macOS CI to match Ubuntu: `cargo fmt --all --check` and `cargo clippy --all-targets --all-features -- -D warnings` now run before tests on both platforms (#167).
- Added a tag-triggered release pipeline (`release.yml`): cross-platform tarballs with SHA256SUMS, CycloneDX SBOM, build-provenance attestations, a `cargo package` leak guard, and a release-candidate smoke test that reopens the local store across process exits (#167).
- Added a version-consistency CI guard (`check-version-consistency.sh`) asserting CHANGELOG, Cargo.toml version, and git tag alignment on tag builds (#167).
- Documented supported platforms (Ubuntu, macOS supported; Windows unsupported, linking #140), the schema/store-reset policy, and release notes (#167).
- Added the complete evidence-navigation loop: initial envelope findings, offline `inspect`, cached text/regex/type `search` and `find`, compact `evidence` blocks, declarative lens finding providers, ten domain lens packs, deterministic recipes, task-level session trails, structured-output autodetection, and a five-scenario evidence-acquisition regression suite (#87, #90-#99).
- Fixed false findings for null error fields and command argv, duplicate flattened `kind` keys in run next-actions, and unbounded generic finding traversal.
- Added the generic findings ranking engine boundary: a stable `build_inspect_response(payload, &InspectRequest)` assembler plus `InspectRequest`/`CommandHintConfig` input types, honest command hints (`FindingCommandHints.evidence` is `None` by default until `prog evidence` ships; `NAV_ALL` opts back in), three new signal kinds (`compile_error`, `test_name`, `diff_hunk`) with strict rustc precedence, a `docs/findings.md` ranking reference, and determinism/order-independence/contiguity proptests with golden snapshots (#89).
- Added `prog call --pages N` upstream auto-pagination: follows cursor/page pagination for read-only operations under hard page/byte/time caps, prefetching pages into the local cache (#69).
- Added semantic table inference in `prog observe` for CSV/TSV (RFC 4180), GitHub markdown tables, and aligned/whitespace tables, exposed as bounded `/rows`-expandable payloads (#70).
- Activated graded-evidence trust auto-upgrade: importers stamp an `evidence_grade` (`proven`/`assumed`/`unproven`) on derived operations; imported read-only ops are stored confirmation-gated and relaxed to `requires_confirmation=false` at call/discovery time when the descriptor is *proven* read-only and `trust.auto_upgrade` is enabled (default). Mutating/shell/sensitive ops and `assumed`/`unproven` evidence are never relaxed; `trust.auto_upgrade=false` re-gates even *proven* ops. Each upgrade records its evidence chain under `observation.trust.extra.auto_upgrade` (#72).
- Added value-pattern redaction so secrets embedded in string values (Bearer tokens, PEM blocks, JWTs, sensitive URL parameters) are redacted before persistence (#73).
- Added tunable default redaction: a built-in allowlist (e.g. `max_tokens`, `session_timeout`), expanded secret keywords (`access_key`, `signing_key`, `pwd`), and per-source `RedactionConfig` with env overrides (#74).
- Hardened redaction for non-string (number/bool) declared-sensitive args and validated profile ids against path traversal.

- Added filtered path discovery and ranked expansion `next_actions` with exact cached `prog expand` argv.
- Added observation metadata for envelope completeness, freshness, trust, safety, and payload status.
- Added `prog run` for profile-free command capture with redacted cached stdout, stderr, failure sections, and optional preserved exit codes.
- Added `prog init --agent codex --project` for project-local skill and hook installation with dry-run and no-overwrite behavior.
- Added `EvidenceRef` metadata so agents can cite cursor/path-backed observations without pasting raw payloads.
- Added `prog cost` for profile-driven raw-vs-prog expensive-model cost planning.
- Added positioning docs comparing `prog` with native filters, truncation, RTK-style hooks, MCP gateways, and large-context models.
- Added first-party lens packs for command captures, text logs, NDJSON events, JSON item collections, and GitHub issue triage.
- Added `prog source add-http` and `prog source add-cli` to create simple source profiles without hand-authored seed JSON.
- Added bounded source-profile importers for OpenAPI, JSON Schema, MCP schemas, CLI help, and checked-in examples.
- Added deterministic task-success evals comparing raw, simple truncation, call-only, and targeted expansion strategies.
- Added competitive baseline evals against raw context, truncation, native field selection, RTK-style grep filtering, Caveman-style terse output, and repeated cache-backed expansion.
- Added a real-world demo suite for GitHub review, kubectl, CloudWatch, Jira, and MCP incident workflows with checked-in metrics.
- Added a deterministic observation parser/indexer pipeline with parser metadata for JSON, NDJSON, SARIF, JUnit XML, HTML, unified diffs, and text fallback.
- Added internal typestate boundaries for redacted payload persistence and scoped cursor-backed expansion.
- Added RFC 0003, defining observation lenses as the general progressive-disclosure model for agent artifacts.
- Added LensManifest v1 contracts, repo-local lens loading, and lens-driven call previews.
- Added progressive-disclosure docs, fixture walkthroughs, cache and safety notes, JSON contract documentation, and a token economics report.
- Added local HTTP, CLI, and MCP fixtures for copy-pasteable acceptance examples.

Changes after a versioned package is cut remain under `Unreleased` until the
next release entry is prepared.
