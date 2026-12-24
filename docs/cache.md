# Cache behavior

`prog call` stores read-only, cacheable, non-sensitive responses in the local store under `--dir`. `prog expand` reads those cached payloads by cursor and never contacts the upstream source.

## Cache identity and isolation

Every cache entry is keyed by a SHA-256 hash of the configured
adapter and the selected operation's execution semantics, the resolved auth
principal, the redaction and cache policy, the declared output schema,
pagination and source-state configuration, and the call arguments. CLI and
MCP stdio calls also include their resolved process context, described below.
These inputs isolate invocations; they do not prove that upstream data or
executable files stayed unchanged during a cache entry's TTL.

Consequences:

- Rotating a credential produces a different key, so evidence captured under
  one principal is never served to another. Resolved credential values exist
  only in the transient hash input; no credential value or reusable digest is
  persisted.
- Editing the adapter configuration or the operation's execution semantics
  produces a different key, so a stale entry can never make changed execution
  appear reusable under a false cache identity.
- Mutating operations are never served from cache and never persist one:
  reuse requires `read_only`, non-`mutating`, non-`sensitive`, and
  `cacheable` effects, enforced on both the lookup and the write.
- A failed result is never served by a later call: an HTTP 4xx or 5xx, a
  non-zero exit, or an MCP `isError`. It stays readable through its own cursor
  as evidence, teaches the profile nothing, and the next call reaches the
  source again.
- Warnings about how a result was captured, such as a truncated body or a
  missing credential, are repeated on every cache hit.
- Redacted provenance and prefetched pagination pages carry their own
  redaction truth; an observation whose provenance was redacted is recorded
  as redacted and cannot prove absence.

## Process context

Before looking up a CLI or MCP stdio result, `prog` captures the inherited
environment and resolves the effective working directory. Execution uses that
same snapshot, including for explicitly requested pagination calls.

- An unset CLI `working_dir` uses the caller's current directory. A relative
  value resolves against that directory; an absolute value selects that
  directory directly. Symlinks resolve to the canonical directory used by the
  child. Missing or invalid directories fail before cache reuse.
- MCP stdio uses the caller's canonical current directory. It has the same
  environment snapshot policy as CLI sources.
- The full inherited environment is included, with exact OS bytes for names
  and values. Missing, empty, and non-UTF-8 values remain distinct. Changing
  even an unrelated or subsequently overridden variable conservatively changes
  the key. Identical context remains eligible for a hit.
- Configured CLI environment templates and MCP environment values override
  inherited values in the child. Their configuration and call arguments are
  already part of the source-call identity.
- On the supported POSIX platforms, bare executable names use the child's
  effective `PATH`; relative `PATH` entries and executable paths resolve from
  the child's directory. The directory, inherited `PATH`, and any configured
  `PATH` override are included in identity. Executable contents, files the tool
  reads, remote state, and other external dependencies are **not** hashed.
  Use `--refresh` or `--no-cache` when these may have changed within the TTL.

The snapshot is transient and is not serialized into profiles, provenance,
responses, or diagnostics. Only the final call fingerprint is persisted;
environment values and the intermediate context digest are not. This does not
change output redaction policy: a tool's own output still passes through the
existing redaction pipeline.

An MCP server reached by URL does not see this process's environment, so only
its resolved credentials are part of its identity.

The `source_call_cache_v4` identity separates these invocations from older
entries, which could hold a failed result. Existing cursors still address their
original captured evidence; this identity change does not reset the store.

## Parallel agents and worktrees

Multiple `prog` processes can share a store. Database ownership is released
while a command or upstream source is running; brief transaction collisions are
retried with bounded backoff. If contention outlasts that bound, the JSON error
uses `kind: "storage_busy"`, `retryable: true`, and reports the attempt count.

Once a command or upstream call has run, `prog` waits longer (about 20 seconds)
to record it, because giving up would lose the result. If the store is still
busy, the error is `kind: "capture_not_saved"` with `retryable: false`: the side
effects have already happened, so do not repeat the operation to recover its
output. When the result may be stored at all, `saved_to` names a private file
with the redacted payload; read it with `prog observe --file <path>`.

The default store is `./.prog`, resolved from the process working directory.
Separate Git worktree roots therefore get separate stores by default. Keep that
isolation when agents should not share cursors or observations. Set the same
`PROG_DIR` (or pass the same `--dir`) only when those processes intentionally
share evidence; cursors are scoped to the store that created them.

## TTLs

Profiles and operations can define a `cache` policy with `enabled`, `ttl_seconds`, and `refresh_after_seconds`. If no policy is enabled but the operation effects say `cacheable: true` and `sensitive: false`, `prog` enables a default TTL of 86400 seconds.

The envelope reports cache state:

```json
{
  "cache": {
    "status": "stored",
    "ttl_seconds": 86400,
    "expires_at": "2026-07-05T21:50:56Z",
    "age_seconds": 0
  }
}
```

Expired entries are treated as unavailable. Re-run the original call to refresh them.

A TTL can be at most 100 years (3155760000 seconds). Larger values are rejected
before any command or call runs.

An expired payload is no longer served by cursor, but `delta` and `receipt` can
still use it as a baseline. It is removed when you run `cache purge --expired`,
or automatically 7 days after it expired.

## Durable retention

Configure bounds that are enforced on every cache write:

```bash
prog --dir /tmp/prog-demo cache retention \
  --max-payload-bytes 33554432 \
  --max-age-seconds 604800
```

`max_payload_bytes` limits the total bytes of deduplicated, redacted payload
blobs. `max_age_seconds` expires old entries. Omit either option to leave its
current setting unchanged; clear one with `--clear-max-payload-bytes` or
`--clear-max-age-seconds`. Run `cache retention` with no options to inspect the
persisted policy.

Eviction is oldest-first, removes dependent cursors, and keeps observation
lineage as `metadata_only`. A just-captured payload that exceeds the policy is
reported as skipped and does not receive a reusable cursor. `cache purge --all`
clears data and sessions but preserves the retention policy.

`max_age_seconds` has the same 100-year limit as a TTL. When two captures were
stored within the same second, the one just written is kept.

### Erasing removed text

Removing an entry from the database only unlinks it; the bytes can stay in the
file. Every `cache purge` therefore also overwrites the freed pages and shrinks
the file, and reports the difference as `reclaimed_bytes`. Changing the
retention policy does the same when it evicts something. Text evicted by the
policy during a normal capture is erased by housekeeping that runs with a later
capture, at most once an hour and only for stores up to 256 MiB. Run
`cache purge --expired` to erase it at once. Copies outside the store, such as
filesystem snapshots, backups or old blocks on an SSD, are not affected.

## Refresh and bypass

Use `--refresh` when you want a new upstream call even if a cached entry exists:

```bash
prog --dir /tmp/prog-demo call demo_cli list --args '{}' --refresh
```

Use `--no-cache` to execute the upstream call but skip persistence:

```bash
prog --dir /tmp/prog-demo call demo_cli list --args '{}' --no-cache
```

`--no-cache` also means no reusable cursor can be created for later offline expansion.

## Freshness metadata

Cached envelopes and evidence references report `age_seconds`,
`stale_after_seconds`, `stale`, and `refresh_recommended`. A cache hit remains
fresh for its reported TTL; merely being older than one second does not make it
stale. Expired entries and cursors fail closed instead of returning old data.

When a cache policy sets `refresh_after_seconds`, `refresh_recommended` turns
true at that age while the entry is still served and `stale` stays false.
`prog` never refreshes on its own; use `--refresh`.

Use `--refresh` when the workflow needs a new observation before the TTL ends.
Cache age does not prove whether an upstream entity changed. HTTP validators,
declared change tokens, and MCP modification annotations are recorded as a
separate source-state dimension; see [source-state evidence](source-state.md).

A failed refresh is retained as a separate error observation and does not
replace the prior successful cache entry.

`--refresh` sends the stored HTTP validator, and a `304` confirms that one
response. With `--pages N` no validator is sent and every page is read again.

## Further pages

`prog call --pages N` stores the next pages of a read-only operation, within
page, byte, and time caps. `pagination.stop_reason` says why it stopped:

| Value | Meaning |
|---|---|
| `no_more` | The source reported the end. Only this means that nothing is left. |
| `page_cap`, `byte_cap`, `time_cap` | A cap was reached. |
| `fetch_failed` | The next page could not be retrieved. |
| `page_error` | The source answered the next page with an error, kept as `pagination.failed_page`. |
| `unresolved` | There is or may be more, but no request for it could be derived, or nothing shows that this was the end. |

After any other reason than `no_more`, the envelope offers the call that
continues, when there is one. A source that names its next page only as a URL is
continued with `prog call SOURCE OP --args '{}' --page-url <URL>`.

The end counts as reported when a page says so (`has_more: false`, or an empty
next field), or when a page names no next page after an earlier page of the same
call named one by a token or a link. A response without any paging signal that `prog` knows is
`unresolved`, with a warning, also when it is the only page.

A next page is read from a `Link` header, from top-level fields such as `next`,
`next_cursor`, `nextCursor`, `nextPageToken`, and `next_page_token`, and from
`response_metadata.next_cursor`, `@odata.nextLink`, `links.next`, and
`_links.next.href`. A cursor token comes first, then a link, and only then a
request computed from the `page`, or `offset` and `limit`, arguments. An offset
advances by the records the page held or the `limit` it reported; when the page
shows neither, the chain ends as `unresolved`.

## Purge behavior

List entries:

```bash
prog --dir /tmp/prog-demo cache list
```

`cache list` and `cache observations` are ordered newest first. A page ends at
`--limit` or where the disclosure budget does, whichever comes first. `total`
counts everything stored; when `next_offset` is present, pass it as `--offset`
to continue. An observation lists the changed files of its repository; when they
would fill the page, the last ones are left out and `dirty_omitted` counts them.
`--limit 1` or a larger `--budget-bytes` shows more.

Read one entry by cache key:

```bash
prog --dir /tmp/prog-demo cache get sha256:e29b6ba3f44898f322fc681bb5246e17bcbce606816e89be34379435f341c6cd
```

Purge all cache state:

```bash
prog --dir /tmp/prog-demo cache purge --all
```

Purge expired entries:

```bash
prog --dir /tmp/prog-demo cache purge --expired
```

Purge all entries for one source:

```bash
prog --dir /tmp/prog-demo cache purge --source demo_cli
```

Purging entries also removes their payloads and cascades to cursors that point at those entries. After purge, old cursors fail closed with a cache-miss or cursor-not-found JSON error. Run records stay after `--source` and `--expired`: the command, its outcome, and the names of tests that failed and were not yet proven fixed, so purging never turns an open failure into `clean`. `--all` removes them too.

`--all` and `--expired` also remove results kept in `cache/unsaved` because the
store was busy. Only files that `prog` named are removed, and a symbolic link is
never followed.

## What to commit

Profiles under `--dir/profiles` are intentionally readable JSON and can be committed when they describe stable local sources. Cache entries, payloads, cursors, and temporary output files are runtime state and should not be committed.
