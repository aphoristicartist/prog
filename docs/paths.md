# Path discovery and planner actions

`prog paths <cursor>` lists expandable JSON Pointer paths from a cached,
redacted payload. It never contacts the upstream API, CLI, or MCP server.

Use it when a preview is useful but incomplete:

```bash
prog call demo list --args '{}'
prog paths pc1_... --prefix /items
prog expand pc1_... --path /items/0/body
```

Every `DisclosureEnvelope` also includes `next_actions`. Expansion actions are
ranked and include:

- `path`: the exact JSON Pointer to inspect
- `omitted_reason`: why the preview omitted or redacted it
- `detail`: source-specific size or omission detail when available
- `kind`: the key of one reusable entry in top-level `action_templates`

Each action template is symbolic argv, never a shell string. Replace
`{cursor}` with the response cursor and `{path}` with the action path. Its typed
`scope: "cached_evidence"` declares once that these actions read the persisted,
redacted payload and do not contact upstream. Direct rerun actions use their own
exact `argv` instead of a template.

Agents should prefer `next_actions` first, then use `prog paths` when they need
to search or filter the address space.

## Filters

List only omitted regions:

```bash
prog paths pc1_... --omitted-only
```

Filter by omission reason:

```bash
prog paths pc1_... --reason large_string
prog paths pc1_... --reason long_array
prog paths pc1_... --reason many_fields
prog paths pc1_... --reason deep_object
prog paths pc1_... --reason redacted
```

Filter by field name:

```bash
prog paths pc1_... --field body
prog paths pc1_... --field token --expandable-only
```

Narrow traversal with `--prefix` before raising `--limit` or `--depth`:

```bash
prog paths pc1_... --prefix /items --limit 50 --depth 4
```

## Invariants

- Paths are deterministic JSON Pointers.
- Path discovery is bounded by `--limit`, `--depth`, and the disclosure budget.
  A warning names the bound that cut the listing short.
- Filters run before `--limit`, so matching paths are not crowded out.
- For a wildcard omission such as `/items/*/body`, `next_actions` uses a concrete
  path that exists.
- Cursor root boundaries are enforced before path resolution.
- Redacted paths remain redacted in `paths`, `next_actions`, and `expand`.
- Expansion reads cache only; refresh requires rerunning the original call or
  observation.
