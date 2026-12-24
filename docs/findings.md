# Findings ranking

`prog-core` ships a generic evidence-ranking engine
([`crates/prog-core/src/findings.rs`](../crates/prog-core/src/findings.rs)) that
projects a ranked, navigable view over an **already-redacted and stored**
payload. It is the read-only optic behind `prog inspect`, initial envelope
findings, lens finding providers, and `prog evidence`.

The engine is **pure, store-less, and deterministic**. It never mutates cursor
state (effect policy I6/I7 are untouched: ranking is a read-only projection),
never fabricates cursors (fail-closed `pc1_` cursors, I9), and only ever reads
text that has already been through redaction. Reason and title text are static
literals — payload values are never echoed into reasons, and secrets are never
persisted or replayed.

Recognized pytest and Cargo/rustc commands may also contribute a bounded,
deterministic `/provider/normalized` subtree before ranking. Provider and parser
identities participate in cross-observation fingerprints; raw line numbers do
not. If provider derivation is incomplete, the observation cannot prove
absence. See [coding-output providers](coding-providers.md).

## Entry points

```rust
// Low-level stable primitive: pure, deterministic, no store.
pub fn ranked_findings(payload: &Value, options: &FindingOptions)
    -> Result<Vec<Finding>>;

// The same scan, plus the total number of findings and what was not checked.
pub fn scan_findings(payload: &Value, options: &FindingOptions)
    -> Result<FindingScan>;

// Full response assembly used by the `prog inspect` CLI.
pub fn build_inspect_response(payload: &Value, request: &InspectRequest)
    -> Result<InspectResponse>;
```

`InspectRequest { goal, cursor (required), scope_path, limit, hints }` is an
**input** boundary type. It is *not* a contract type and is *not* serialized as
part of `InspectResponse`; it lives at the request edge so the non-optional
`InspectResponse::cursor` is enforced before assembly instead of being
panic-recovered later. Use `InspectRequest::builder(cursor)` to construct one.

`schema` on the response is stamped from the existing
`prog.inspect` const (`INSPECT_SCHEMA` in `contracts.rs`) — there is no
second version constant to drift.

`FindingScan { findings, total, gaps }` keeps the result honest: `total` counts
the distinct findings before `limit`, and `gaps` holds one sentence for each part
of the scope that was not examined. The CLI copies both into `findings_total`
and `warnings`, in the full and the compact view, so a short list is never
mistaken for a complete one.

## How a payload becomes findings

1. **Scope.** `options.scope_path` (a JSON Pointer) is resolved with
   `pointer::get`. A missing scope yields no findings; an invalid pointer errors
   `bad_pointer`. An empty `scope_path` (`""`) ranks the whole payload.
2. **Collect.** Two passes walk the scoped value. A scan examines up to
   1,000,000 values and text lines and 64 levels; where it stops, it reports a
   gap. Proof of absence has a separate and much lower bound of 10,000 (see
   `finding_derivation_is_complete`): finding more evidence is always safe,
   claiming more absence is not.
   - `collect_run_signals` — recognizes the `run` shape (`command` metadata +
     `failure_sections`).
   - `collect_generic_signals` — walks every object/array/string recursively,
     classifying by field name (`key_signal`), object severity
     (`collect_object_level_signal`), and string contents (`string_signal`).
   `options.kind` is applied here, before any limit, so a rare kind is not
   crowded out by a frequent one. `head` and `tail` windows are skipped when the
   full text is stored too, so one log line is one finding.
3. **Dedup.** Only the best candidate per `(path, kind, fingerprint)` is kept.
   Different error lines of one text therefore stay separate findings.
4. **Score.** Each candidate gets `score = confidence + kind_bonus(kind, intent)
   + adjustments`, clamped to `[0, 1.25]`.
5. **Order.** `sort_by(compare_candidates)` and truncate to `options.limit`
   (default `10`). Ranks are assigned `1..=len`.

## Signal kinds

The detector ladder is ordered most-specific first so that, for example, a rustc
diagnostic is never double-counted as a generic compile error.

| Kind | Source | Meaning |
|------|--------|---------|
| `command_timeout` | run.command / failure_sections | command metadata reports a timeout |
| `command_spawn_error` | run.command / failure_sections | command metadata reports a spawn error |
| `nonzero_exit` | run.command | command exited unsuccessfully |
| `rust_compile_error` | string / failure_sections | `error[Ennnn]` rustc diagnostic marker |
| `compile_error` | string / failure_sections | generic build framing: `could not compile`, `cargo: error`, `rustc: error`, `gmake`/`ninja` + error |
| `rust_panic` | string / failure_sections | `panicked at` |
| `python_traceback` | failure_sections | `Traceback (most recent call last)` inside a run failure section |
| `stack_trace` | string | a traceback marker in arbitrary text |
| `test_failure` | string / failure_sections / field / object | `AssertionError` / `assertion failed`, a `failure` field, Go's `--- FAIL:` line or `"Action": "fail"` event, or a TAP `not ok` line without `# TODO` or `# SKIP` |
| `test_name` | string / failure_sections | a failing test: pytest nodeid with `FAILED`, cargo result line (`test foo ... FAILED`), `1 failing` |
| `test_reference` | string | names a test without evidence that it failed; severity `info` |
| `log_fatal` | string / object | a FATAL, PANIC, or CRITICAL log line, a structured `level=fatal`, or a crash marker (segmentation fault, core dumped, kernel panic, a fatal signal), or a numeric level: 60 in pino and bunyan records, `severityNumber` 21 and above in OpenTelemetry |
| `log_error` | string / object | an ERROR log line, a structured level (`level=error`, `"severity": "ERROR"`), or a numeric level: 50 in pino and bunyan records, `severityNumber` 17 to 20 in OpenTelemetry |
| `error_metric` | field | a nonzero error count or rate; severity `info`, because a rate alone does not show a failure |
| `exception` | string / failure_sections / field | generic exception marker or field, or a typed error such as `ValueError: …` |
| `stderr_error` | string / failure_sections | generic `error:` / `failed` text, a nonzero count (`2 errors`, `failures: 3`), or a failed `make` or `npm` step |
| `diff_hunk` | string / field | unified-diff markers (`diff --git`, `@@ ... @@`, `+++ `/`--- ` headers); severity `None` — diffs are evidence to review, not errors |
| `generic_error_field` | field | an `error`/`errors` field |
| `diagnostic` | object severity / field | object `severity`/`level`/`status` is `error`/`err`/`failed`/`failure`/`critical`/`fatal`, `success` or `ok` is `false` and no field names the error, a GitHub `conclusion` is `failure`, or a `diagnostic` field |
| `warning` | string / field | `warning:` text or a `warning` field |

### What is not a finding

- **Stated absence.** `0 errors`, `no exception raised`, `error: none`, and
  `last_error: ""` say that nothing failed. The words are read together with the
  negation or the value next to them, never alone. Text that only resembles such
  a statement is still a failure: `error: none of the packages matched`,
  `java.lang.RuntimeException: null`, `tests passed but teardown failed`.
- **Names.** A passing test called `reports_error_when_login_failed`, an `error
  handler`, and settings such as `on_failure` or `continue-on-error` contain
  failure words without reporting a failure. The names in a JUnit report, and
  those of passed tests in Jest's JSON report, are never findings.
- **prog's own notes.** Parser advice under `/provider/warnings` is already in
  the response's `warnings`.

### Requested kinds

`--kind error` returns every finding of error severity or worse, including
`fatal` and `critical`. `--kind warning` and `--kind info` match that severity.
Any other value matches the exact finding kind, such as `test_failure`.

### SARIF

A SARIF log is read by its structure: all runs are examined, and severity comes
from the result's `level`, or the rule's default level when the result has none.
Words in the message or in rule descriptions do not count. Suppressed results
and results with `baselineState: "absent"` are not findings.

### JUnit

A parsed JUnit report is judged by the `status` of its cases. What a passing test
printed, and why a test was skipped, is not a failure. Text outside every case,
such as a suite-level `<system-err>`, is still examined. A case the report ends
inside, or whose result prog does not know (`status="crashed"`), is
`incomplete`: the `junit` lens reports it as a warning, and such a report never
proves that a finding is gone.

**Precedence note.** `rust_compile_error` (`error[`) is checked *before*
`compile_error`, so `error[E0308]: mismatched types` classifies as
`rust_compile_error`, never double-counted as the generic `compile_error`.

## Intent from the goal

The free-text `goal` is normalized (lower-cased; `_`/`-` -> space) and matched
against keyword buckets, first match wins:

| GoalIntent | Keyword bucket | `as_str()` |
|------------|----------------|------------|
| `RootCause` | `root cause`, `why`, `debug`, `fix` | `root_cause` |
| `TestFailure` | `test`, `pytest`, `cargo`, `fail` | `test_failure` |
| `SummarizeIssues` | `issue`, `summar`, `triage` | `summarize_issues` |
| `Security` | `security`, `secret`, `vulnerab`, `cve` | `security` |
| `Logs` | `log` | `logs` |
| `DiffReview` | `diff`, `review` | `diff_review` |
| `General` | (otherwise) | `general` |

`normalized_goal(goal)` projects the `as_str()` of the inferred intent (or
`None` for an empty goal).

## `kind_bonus(kind, intent)` table

The additive bonus the intent pays each kind. Rows not listed fall through to the
intent's default arm (shown via `_` in the column header).

| kind \ intent | RootCause | TestFailure | SummarizeIssues | Security | Logs | DiffReview | General |
|---------------|-----------|-------------|-----------------|----------|------|------------|---------|
| `rust_compile_error` | +0.12 | +0.14 | 0 | 0 | 0 | 0 | 0 |
| `compile_error` | +0.12 | +0.14 | 0 | 0 | 0 | 0 | 0 |
| `rust_panic` | +0.12 | +0.14 | 0 | 0 | 0 | 0 | 0 |
| `python_traceback` | +0.12 | +0.14 | 0 | 0 | 0 | 0 | 0 |
| `command_timeout` | +0.12 | _ +0.02 | 0 | 0 | 0 | 0 | 0 |
| `command_spawn_error` | +0.12 | _ +0.02 | 0 | 0 | 0 | 0 | 0 |
| `test_failure` | +0.12 | +0.14 | 0 | 0 | 0 | 0 | 0 |
| `test_name` | +0.04 | +0.10 | 0 | 0 | 0 | 0 | 0 |
| `nonzero_exit` | +0.02 | _ +0.02 | 0 | 0 | 0 | 0 | 0 |
| `diff_hunk` | -0.05 | _ +0.02 | 0 | 0 | 0 | **+0.14** | 0 |
| `warning` | -0.08 | -0.08 | +0.06 | 0 | +0.08 | +0.04 | 0 |
| `generic_error_field` | _ +0.04 | _ +0.02 | +0.06 | +0.04 | 0 | 0 | 0 |
| `diagnostic` | _ +0.04 | _ +0.02 | +0.06 | +0.04 | 0 | +0.04 | 0 |
| `stack_trace` | _ +0.04 | _ +0.02 | 0 | 0 | +0.08 | 0 | 0 |
| `stderr_error` | _ +0.04 | _ +0.02 | 0 | 0 | +0.08 | 0 | 0 |
| `exception` | _ +0.04 | _ +0.02 | 0 | 0 | +0.08 | 0 | 0 |

`_ +0.0X` means the kind falls through to the intent's wildcard arm (RootCause
default `+0.04`, TestFailure default `+0.02`, all others `0.0`).

### Score adjustments

In addition to `kind_bonus`:

- **`+0.08`** when `candidate.source == "generic.run.failure_sections"` — run
  failure sections are the most reliable signal source.
- **`-0.04`** when `candidate.path` ends with `/text` — a raw text blob is
  usually a less specific pointer than a structured failure section.
- The total is clamped to `[0.0, 1.25]`.

### Rounding and truncation

- `confidence` is rounded to 2 decimal places via `round_confidence`
  (`(clamp(0,1) * 100).round() / 100`) and is always within `[0, 1]`.
- `reason` is truncated to `MAX_REASON_CHARS = 180` chars (appending `...`).

## Tie-break chain

When scores tie, `compare_candidates` resolves deterministically:

1. **score** descending
2. **confidence** descending
3. **path** ascending (lexicographic)
4. **kind** ascending (lexicographic)
5. **line** ascending, for several lines of one stored text

Because the order depends only on these values, ranking is **order-independent of JSON key insertion order** —
pinned by the property tests in
[`crates/prog-core/tests/findings_proptest.rs`](../crates/prog-core/tests/findings_proptest.rs)
and recorded in [`INVARIANTS.md`](../INVARIANTS.md).

## Worked example: predicting rank #1

Fixture `tests/fixtures/findings/run-failure.json` with goal
`"why did the run fail"` (intent -> `RootCause` because of `why`).

The Python failure section becomes a candidate:

- `confidence = (0.78 + priority*0.002).clamp(signal_confidence, 0.99)`
  with `priority = 90` and `signal_confidence = 0.92` -> `0.96`.
- `kind_bonus(python_traceback, RootCause) = +0.12`.
- source `generic.run.failure_sections` -> `+0.08`.
- path `/failure_sections/0` does not end in `/text` -> no penalty.
- `score = 0.96 + 0.12 + 0.08 = 1.16` (clamped well within `[0, 1.25]`).

No other candidate reaches that score, so rank #1 is
`{ kind: "python_traceback", path: "/failure_sections/0", confidence: 0.96 }`,
which is exactly what the
[`run-failure.expected.json`](../crates/prog-core/tests/fixtures/findings/run-failure.expected.json)
golden snapshot asserts. Changing the goal to `"review the diff"` over
`diff-review.json` instead promotes `diff_hunk` to rank #1 (DiffReview bonus
`+0.14`), again matching the golden.

## Command hint gating

Each `Finding` carries `commands: FindingCommandHints` populated from
`options.hints: CommandHintConfig`:

- `CommandHintConfig::NAV_EXPAND_ONLY` (the **default**) emits only
  `"expand"` for low-overhead library callers.
- `CommandHintConfig::NAV_ALL` advertises `inspect`, `expand`, `evidence`, and
  semantic `search` navigation kinds.

CLI envelopes and `inspect` use `NAV_ALL`; low-level library callers retain the
minimal default. The response's top-level cursor plus each finding's path and
kind are the complete parameters; the contract no longer repeats four rendered
shell strings on every finding. `search` means the structural `prog find
<cursor> --kind <kind> --path <path>` operation because a text search command
cannot honestly invent a query.

The evidence-acquisition pipeline is documented
separately in [`evidence.md`](./evidence.md).

## Source spans

`Finding.line_range` and `Finding.byte_range` locate material inside the
captured evidence. They are not source-code locations. A finding may instead
carry one `primary_span` and bounded `related_spans`, each with a
workspace-relative `path` or an external/virtual `uri`, one-based positions,
role, extractor origin, and exactness.

The generic extractor accepts only explicit structured diagnostic fields such
as rustc `spans`, SARIF `locations`/`relatedLocations`, and direct structured
location objects. It does not parse traceback or compiler display prose, read
referenced files, resolve a URI, or claim a local file exists. Paths that are
absolute, escaping, malformed, or redacted are omitted; non-file external URIs
remain URIs. This keeps source navigation provenance-backed and independent of
the machine rendering the observation.
