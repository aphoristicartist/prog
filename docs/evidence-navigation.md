# Evidence navigation

Evidence navigation is offline and cursor-backed. `inspect`, `search`, `find`,
and `evidence` resolve the same validated cursor used by `expand`; they never
contact an upstream API or rerun a command.

```bash
prog run -- cargo test
prog inspect pc1_... --goal "find the root cause" --limit 5
prog search pc1_... "E0308" --path /failure_sections
prog find pc1_... --kind error
prog evidence pc1_... --path /failure_sections/0
```

`inspect` combines deterministic generic findings with the lens recorded on the
cursor. `--kind` filters semantic kinds, while `--path` scopes traversal inside
the cursor root. Both filters run before `--limit`, and `--kind error` includes
`fatal` and `critical` findings. Missing, expired, and foreign/out-of-scope cursors fail
through the same structured errors as `expand`.

`search` matches string values, keys, and JSON Pointer paths. Matching is
case-insensitive by default; `--regex` uses a size-bounded Rust regex. `find`
is the structural form for JSON types and semantic kinds such as `error`,
`warning`, and `test_failure`. Both commands report the true number of matches in
`matched`. When fewer are returned, `warnings` says how many and how to see the
rest. A search examines up to 1,000,000 values; if it stops there, or skips
values nested more than 64 levels deep, `warnings` names the first path that was
not searched. Partial results also carry `node_budget` omission metadata.
Numbers and booleans are not searched. When nothing matches but some of them
equal the query, a warning names the first one; `prog select --where` finds them.

`evidence` emits a compact citation-oriented block with a stable `EvidenceRef`,
bounded excerpt, parser line/byte ranges when known, safe source command,
redaction state, cache age, and expansion commands.

## Recipes and sessions

Recipes compose these primitives without becoming an agent runtime:

```bash
prog recipe cargo-test -- cargo test
prog recipe pytest -- pytest -q
prog recipe vitest -- vitest run
prog recipe playwright -- playwright test
prog recipe ruff -- ruff check .
prog recipe biome -- biome check .
prog recipe semgrep -- semgrep scan --config p/default .
prog recipe diff-review --file change.diff
prog recipe logs-root-cause --file service.log
```

Every navigation action is recorded as metadata in the current local session.
No payload body is copied into the trail.

The Cargo recipe prefers compiler JSON without hiding the argv change. For
example, `prog recipe cargo-test -- cargo test` records and executes
`["cargo", "test", "--message-format=json"]`; explicit existing
`--message-format` options are preserved.

Vitest, Playwright, Bun, and Deno recipes configure the runner's JUnit output
to a private temporary file, then observe that file once with the `junit` lens.
Ruff, Biome, and Semgrep do the same with SARIF and the `sarif` lens. The recipe
envelope records the exact runner argv, the report-observation step, and the
child exit status. A failing tool can therefore return ranked,
cursor-backed diagnostics without claiming the command succeeded. Conflicting
user-supplied reporter destinations are rejected instead of silently selecting
an arbitrary report.

See [modern-toolchain-recipes.md](modern-toolchain-recipes.md) for the exact
flags, compatibility notes, and the checked-in raw-output comparison.

```bash
prog session start --goal "debug checkout failure"
prog session show
prog session note "failure came from stale database credentials"
```

`cache purge --all` also purges session trails. `session show` marks expired or
missing cursor references instead of hiding them. When a trail is larger than
the disclosure budget, the latest events are shown and `compaction` states how
many of the total were retained; raise `--budget-bytes` to see older ones.
