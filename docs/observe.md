# Profile-free observations

`prog observe` captures stdin or a file without requiring a source profile. It
uses the same redaction, cache, cursor, envelope, and expansion contracts as
profile-backed `prog call`.

Use `observe` for one-off artifacts such as JSON payloads, SARIF reports,
NDJSON logs, JUnit XML, HTML pages, unified diffs, plain text logs, test output
saved to a file, or pasted command output.

See [Path discovery](paths.md) for filtering omitted regions and using ranked
`next_actions`.

## Acquisition limits

`observe` reads at most **16 MiB** of artifact input by default and waits at
most **30 seconds** for acquisition, including stdin EOF. These limits are
independent of the response disclosure budget and the store retention policy.
Override them explicitly for a larger or slower artifact:

```bash
prog observe --file ./large.json --max-input-bytes 33554432 --timeout-ms 60000
producer | prog observe --stdin --max-input-bytes 1048576 --timeout-ms 5000
```

Acquisition uses small bounded reads, with at most one extra byte to detect
an overflow. `--max-input-bytes 0` accepts only an empty input; it does not
remove the cap. `--timeout-ms` must be positive. An input exactly at the byte
cap is accepted only when EOF is observed. A producer holding stdin open
still reaches the acquisition deadline, even if it stops writing at the cap.

Stdin uses nonblocking reads. SIGINT and SIGTERM cancel acquisition and return
a nonzero exit status with JSON error kind `capture_stopped`. Overflow,
timeout, and cancellation reject the whole artifact before normalization or
persistence; no cursor or observation is created. The error's optional
`capture` field records the stop reason, bytes actually read (including any
overflow probe), zero stored bytes, and `can_prove_absence: false`. The total
input size remains unknown without EOF. No input content is included in this
error. Retry is explicit; `observe` does not rerun the producer.

`--file` accepts regular files. Use stdin for pipes and devices; a FIFO passed
as `--file` is rejected without waiting for a writer. Regular-file deadline
and cancellation checks run between bounded reads; filesystem system calls
still follow the operating system's I/O semantics. Normalization starts only
after successful acquisition and is outside the acquisition deadline. The
input cap bounds acquired bytes, while normalization can use more memory.

For a complete artifact, `observation.capture.total_bytes` and `captured_bytes`
count original input bytes. `stored_bytes` counts the normalized, redacted
payload; `summary.envelope_bytes` counts delivered stdout. The artifact's
capture limit is also reported under the top-level `capture_budget`.
Capture-limit facts remain visible under a small disclosure budget. If required
metadata cannot fit, the command returns a bounded `budget_too_small` error
with the required response size. Raising the disclosure budget does not raise
the acquisition cap.

File and generated-report recipes use the same cap. Their `--max-input-bytes`
option overrides it, and `--timeout-ms` applies separately to each command or
artifact acquisition stage. Expanded recipe argv records these limits.

## Parser/Indexer Pipeline

`prog observe` selects one parser from a deterministic parser/indexer registry.
The current registry recognizes JSON, SARIF, NDJSON, JUnit XML, basic HTML,
unified diff, tables (CSV, TSV, Markdown, aligned columns), and bounded text
fallback artifacts.

Without `--mime`, the format comes from the extension where that is
unambiguous (`.ndjson`, `.jsonl`, `.sarif`, `.diff`, `.patch`, `.csv`, `.tsv`),
else from the content: a JSON document, two or more JSON lines, or an XML prologue. `--mime`
always wins. A UTF-8 byte order mark is ignored, and colour codes do not make
output binary.

Text whose format is not declared is read as a table only when every row has as
many cells as the header. Anything else, such as a log with commas in its
messages, stays text. With a `.csv` or `.tsv` name, or `--mime text/csv`,
`text/tab-separated-values`, or `text/markdown`, a row that does not fit keeps
all its cells, and a warning says so.

The selected parser is reported under `observation.parser`:

```json
{
  "id": "json",
  "label": "JSON",
  "confidence": 1.0,
  "lossy": false,
  "fallback": false,
  "reason": "mime type and JSON syntax matched",
  "path_semantics": "JSON Pointer",
  "range_semantics": "JSON value ranges"
}
```

`confidence` explains how strong the parser match was. `lossy` is true when the
preview is a bounded or extracted representation instead of the complete source
structure. `fallback` is true when no structured parser accepted the artifact
and the text fallback was used instead.

Malformed structured inputs, unknown text MIME types, mixed encodings, long
lines, and repeated stack traces fall back to bounded text observations when the
content is text-like. Binary-looking input is rejected with a structured error.

## JSON and SARIF

```bash
prog observe --file ./large.json --mime application/json --name large-json
prog observe --file ./large.json --mime application/json --lens json.items.triage
```

Observation cache entries default to a 24-hour TTL. Override it when a fixture
or workflow needs shorter-lived evidence:

```bash
prog observe --file ./large.json --ttl-seconds 300
```

JSON and SARIF observations keep the original JSON shape, so expansion uses
normal JSON Pointer paths. A typical agent loop is observe, list candidate paths,
then expand the specific evidence needed:

```bash
prog paths pc1_... --prefix /items
prog expand pc1_... --path /items/0/body
```

## NDJSON

```bash
cat events.ndjson | prog observe --stdin --mime application/x-ndjson --name events
cat events.ndjson | prog observe --stdin --mime application/x-ndjson --name events --lens observe.ndjson.records
```

NDJSON observations are wrapped as:

```json
{
  "format": "ndjson",
  "records": [],
  "record_count": 0,
  "line_count": 0,
  "byte_count": 0
}
```

List and expand records with paths such as `/records/10`:

```bash
prog paths pc1_... --prefix /records
prog expand pc1_... --path /records/10
```

## JUnit XML, HTML, and Unified Diff

```bash
prog observe --file ./junit.xml --mime application/junit+xml --name tests
prog observe --file ./page.html --mime text/html --name page
prog observe --file ./change.diff --mime text/x-diff --name patch
```

`prog receipt` reports a JUnit report with failed cases, or a SARIF report with
errors, as `failing`. A JUnit report that is cut off, or whose stated totals
disagree with the cases it lists, is `not_proven`: the missing results may hold
a failure. A suite's total may count every case below it, or its direct children
as Node does. Also `not_proven` is a JUnit report

- with a `<failure>` or `<error>` outside its cases, or deeper inside a case than
  prog reads;
- with a `status`, `result`, or `success` prog does not know, such as `crashed`;
- in which Node counts a failed test that no case shows (a parent test that
  fails by itself);
- that defines XML entities, which prog never expands.

The reason is in the payload at `/report/incomplete`. The level of a SARIF
result that states none is the default level of its rule.

These formats are indexed into bounded structured previews while preserving
cursor-backed source lines. Exact expansion is available through text line paths
such as `/lines/5/text`. The parser metadata marks these extracted previews as
lossy and describes their range semantics.

A JUnit report becomes one entry per case under `/testcases`:

| `status` | When |
|---|---|
| `failed` | The case has a `<failure>` element, with or without text, or says so in an attribute (CTest's `status="fail"`). |
| `error` | The case has an `<error>` element. |
| `skipped` | `<skipped>`, or a `skipped`, `disabled`, or `notrun` attribute. |
| `incomplete` | The report ends inside the case. It is never read as passed. |
| `passed` | None of the above. |

`failure` and `error` hold the element's type, message, and text (CDATA and
entities decoded, up to 2,000 characters; `text_truncated` marks a cut one).
A case that failed first and passed on a retry carries `flaky: true`.
`/counts` totals the statuses. A warning says when the report is cut off, or
when the totals it declares disagree with the cases it lists.

Diffs list `files` with their `hunks`, with or without `diff --git` lines;
`old_path` and `new_path` come from the `---` and `+++` lines. When a hunk does not
have as many lines as its header states, the diff was cut off or edited: a
warning names the line, and `lossy` is `true`.

## Text

```bash
cargo test 2>&1 | prog observe --stdin --mime text/plain --name cargo-test
cargo test 2>&1 | prog observe --stdin --mime text/plain --name cargo-test --lens observe.text.logs
```

Text observations expose a bounded head/tail preview plus cursor-backed line
paths:

```json
{
  "format": "text",
  "head": [],
  "tail": [],
  "lines": [{"number": 1, "text": "..."}],
  "line_count": 1,
  "byte_count": 10,
  "utf8_valid": true
}
```

List line paths, then expand a specific line with:

```bash
prog paths pc1_... --prefix /lines
prog expand pc1_... --path /lines/0/text
```

An observed text artifact retains every redacted line under `/lines`, as does
text returned by HTTP, CLI, and MCP sources up to their byte limit. Finding
derivation therefore examines the full stored artifact, not only the preview
windows, up to 1,000,000 values and lines. Beyond that, `warnings` says what was
not checked. Re-observing the same file or named stdin source also keeps a stable
invocation fingerprint when its contents change, so `prog delta` can recognize
a finding that moved to another line as `persisting` rather than treating the
new payload as an unrelated invocation.

## Safety

- JSON and NDJSON are redacted through the normal persistence redaction policy.
- Text observations are redacted as one text, with the rules in
  [safety](safety.md#redaction), before they are split into lines. A PEM block
  or a value on the line after its name is therefore removed completely, and
  line numbers still match the source. `PROG_REDACTION_EXTRA_KEYWORDS` and
  `PROG_REDACTION_ALLOWLIST` apply.
- A capture with any redaction reports `can_prove_absence: false`.
- Invalid UTF-8 text is accepted with replacement characters and a warning.
- Binary-looking input is rejected with a structured error.
- Bulk processing should still use `prog expand --out <file>` rather than
  putting large slices into model context.
