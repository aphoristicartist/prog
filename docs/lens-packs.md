# First-party lens packs

`prog` embeds its first-party lens pack in the executable. The canonical
manifests live in `lenses/`, but installed binaries do not need that directory.
Use the pack when the artifact family is known and the next useful slice is not.

```bash
prog run --lens run.failures -- cargo test
prog observe --file service.log --mime text/plain --lens observe.text.logs
prog call github list_issues --args '{}' --lens github.issues.triage
```

The first-party pack is deliberately boring: each lens is declarative, fixture
backed, and tested. A wrong lens fails through `match` checks instead of
silently producing a misleading preview.

## Included lenses

| Lens | Use |
|---|---|
| `run.failures` | Show command status, ranked failure sections, stdout/stderr heads, and expandable full streams. |
| `run.streams` | Show stdout/stderr heads and tails for successful or noisy command captures. |
| `observe.text.logs` | Show log head/tail, byte count, and line count while omitting expandable `/lines`. |
| `observe.ndjson.records` | Show bounded event records and omit expandable payloads/stacks. |
| `json.items.triage` | Triage observed JSON objects with an `/items` collection. |
| `github.issues.triage` | Triage issue-list responses while omitting expandable issue bodies and PR metadata. |
| `cargo-test`, `pytest`, `npm-test`, `go-test` | Normalize one-shot test runs around existing failure sections and ranked evidence. |
| `junit`, `sarif` | Rank parsed test failures and static-analysis diagnostics. |
| `github-issues`, `kubectl-json` | Navigate cached GitHub CLI output and unhealthy Kubernetes resource status. |
| `unified-diff`, `logs` | Rank risky hunks and error/warning log lines. |

## Quality Rules

CI validates that:

- every top-level lens parses and passes `LensManifest` validation
- the packaged `crates/prog-cli/assets/lenses/` copies match the canonical pack
- every recipe and its evidence follow-ups work outside the source checkout
- lens ids are unique
- every lens has positive and counterexample fixtures
- every lens declares invariants
- positive fixture projections are smaller than raw fixture payloads
- positive fixture projections beat a simple 2 KiB truncation baseline
- projected fixtures do not expose unredacted `plain-secret` counterexamples
- declarative finding paths cannot escape `view.root`
- wildcard finding rules emit only for paths that exist in the redacted payload
- every lens reports a failing artifact of its own format and reports nothing on
  a healthy one, through the real commands (`tests/lens_audit.rs`)
- every concrete `expand` or `evidence` path suggested for those artifacts can be
  opened as given

`lenses/fixtures/passing/` holds the healthy payloads. They were produced by
prog's own parsers. Unrelated JSON is not enough as a counterexample: it cannot
show that a rule fires on every report of its format.

The build itself fails when `lenses/` and `crates/prog-cli/assets/lenses/`
differ. Edit `lenses/`, then copy the manifests over.

CLI tests also exercise real `run`, `observe`, and `call` flows with first-party
lenses and expansion from the redacted cache.

The `vitest`, `playwright`, `bun-test`, and `deno-test` recipes feed generated
reports to `junit`; `ruff`, `biome`, and `semgrep` feed generated reports to
`sarif`. These routes reuse the same parsers and manifests rather than adding
tool-specific formats.

## Counterexamples

Do not use the pack when a native query can return exactly the fields needed, a
known `jq` expression is clearer, the payload is tiny, or the workflow requires
live streaming output instead of cached expansion.
