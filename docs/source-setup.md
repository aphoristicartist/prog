# Source setup

`prog source` creates simple source profiles without hand-writing seed JSON.
Generated seeds are returned in the command output so agents and humans can
review exactly what was persisted.

## Tour With The Bundled Fixture

From a checkout, this registers the repository's deterministic CLI fixture
(30 JSON items with large `body` fields), calls it once, and navigates the
cached result. `crates/prog-cli/tests/docs_examples.rs` runs the same flow.

```sh
rm -rf /tmp/prog-demo
prog --dir /tmp/prog-demo --pretty source add-cli demo_cli --operation list --read-only -- python3 fixtures/cli/list_items.py
prog --dir /tmp/prog-demo --pretty call demo_cli list --args '{}'
CURSOR=$(prog --dir /tmp/prog-demo call demo_cli list --args '{}' | python3 -c 'import json,sys; print(json.load(sys.stdin)["cursor"])')
prog --dir /tmp/prog-demo --pretty expand "$CURSOR" --path /items --limit 3 --depth 3
prog --dir /tmp/prog-demo --pretty inspect "$CURSOR" --goal "find important evidence"
prog --dir /tmp/prog-demo --pretty search "$CURSOR" "Item 2"
prog --dir /tmp/prog-demo --pretty hints demo_cli list
prog --dir /tmp/prog-demo --pretty meta SourceProfile
```

The command runs once, for the first cache entry; the second `call` is served
from the cache. The cursor then drives expansion, ranked inspection, and search
from the local store without contacting the source. `meta` returns prog's own
public contracts through the same envelope. [`cache.md`](cache.md) continues
with this store.

## HTTP From A URL

```bash
prog source add-http api --operation list --url https://api.example.test/items
prog call api list --args '{}'
```

`add-http` splits the URL into `base_url`, `path`, and static query parameters.
Only `http://` and `https://` URLs are accepted. URL fragments and embedded
credentials are rejected.

The query in `--url` is read as already encoded: `q=a%20b` is stored as `a b`
and encoded once when the request is sent. An encoded brace (`%7B`, `%7D`) is
rejected, because a stored value is a template; write `filter={filter}` and
pass the value with `--args`.

## Credentials

Profiles are stored as plain text, so every `source add-*` command, and
`discover --import` with `--base-url` or `--command-base`, refuses a literal
credential in the command, its headers, or the URL, and stores nothing.
The error names the argument or query parameter, not its value. Use one of:

- a CLI or MCP command that reads the credential from an environment variable;
  it inherits the environment of the `prog` process,
- a wrapper script that adds the credential,
- for HTTP, a seed with an `auth` entry, which stores only the variable's name:

```json
{
  "kind": "http",
  "base_url": "https://api.example.test",
  "auth": [{"name": "api", "env": "API_TOKEN", "header": "Authorization", "format": "Bearer {value}"}],
  "operations": [{"name": "list", "method": "GET", "path": "/items"}]
}
```

```bash
prog discover api --kind http --seed seed.json
```

`$NAME`, `${NAME}` and `{placeholder}` are accepted as references. Commands run
without a shell, so `$NAME` is passed on as written, not expanded. If an
ordinary argument is refused, add its name to `PROG_REDACTION_ALLOWLIST`.
`discover --seed` stores a seed as you wrote it and does not check it for
literal credentials.

`GET` operations are generated as read-only, cacheable, and non-mutating.
Non-`GET` methods are generated as confirmation-gated and non-cacheable:

```bash
prog source add-http api --operation create --method POST --url https://api.example.test/items
prog call api create --args '{}' --yes
```

A `{name}` in the URL becomes a required argument. Values are percent-encoded,
and a path value can never leave its own segment:

```bash
prog source add-http api --operation get --url 'https://api.example.test/items/{id}?view={view}'
prog call api get --args '{"id":"42","view":"full"}'
```

Pass `--probe` when the generated operation is safe to execute immediately and
you want the profile to learn an output shape during setup.

## Changing A Stored Source

Adding an operation, or running `discover` again with the same id, updates the
stored profile:

- All operations of a source share one kind and one server. If the new
  operations need another kind or server and a stored operation would be left
  behind, the command is refused; use another source id. When every stored
  operation is defined again, the source moves, but its stored `auth` does not
  move with it.
- `auth`, `default_headers`, the limits, `cache`, and `redaction` are kept unless
  the new seed sets them. `"auth": []` in a seed removes the stored entries.
- `trust.allow_network: false` and `trust.auto_upgrade: false` are never turned
  on again by adding or discovering. To allow network calls again, set
  `trust.allow_network` to `true` in `profiles/<source id>.json` in the prog data
  directory.

## CLI From A Command

```bash
prog source add-cli local --operation list --read-only -- python3 fixtures/cli/list_items.py
prog call local list --args '{}'
```

`--read-only` marks the command as safe to invoke automatically, non-mutating,
cacheable, and non-sensitive. Omit `--read-only` for commands whose effects are
unknown; the generated operation stays fail-closed and requires `--yes`:

```bash
prog source add-cli local --operation inspect -- python3 tool.py
prog call local inspect --args '{}' --yes
```

A `{name}` in an argument is a required argument here too, and stays one argv
element whatever its value contains. Braces that are not a plain name, such as
those of a JSON literal, are passed through. So are braces right after `$` or
`@`, as in `${HOME}` and `HEAD@{upstream}`; for an argument in that place, as in
`user@{host}`, use a seed whose `input_schema` declares the name.

A text value that would start an argument with `-` is refused, because the
command could read it as an option. Register the command with `--` before the
placeholder, or as `--flag={name}`, if such values are expected. JSON numbers may
be negative.

The command is stored as argv, not as a shell string. Shell-backed sources still
require explicit seed/profile editing because shell trust should be reviewed.

`source add-cli` detects existing `--json`, `--format json`, `--output json`,
`-o json`, and Cargo JSON message flags. For known invocations of `gh`,
`kubectl`, Cargo, and structured npm commands it returns a conservative
`structured_output` suggestion. Nothing is changed by default. Pass
`--prefer-json` to apply only a high-confidence suggestion:

```bash
prog source add-cli pods --operation list --read-only --prefer-json -- kubectl get pods
```

Unknown or ambiguous CLIs fail `--prefer-json` with an actionable error instead
of guessing a flag. Detection never executes help commands.

## MCP From A Command

Register an MCP stdio server directly as argv. This uses the same validated
discovery path as `discover --kind mcp --seed` and never invokes a shell:

```bash
prog source add-mcp docs -- python3 fixtures/mcp/fixture_mcp.py
prog call docs search_docs --args '{"query":"release"}'
```

The server is started during discovery so `prog` can record the operations and
their advertised effect annotations. Operations without proven read-only
annotations remain confirmation-gated.

| Offered by the server | Operation id | Arguments | Without `--yes` |
|---|---|---|---|
| Tool | its name | its `inputSchema` | Only with `readOnlyHint: true` and no contradiction |
| Resource | `resource:<name>` | none | Yes |
| Resource template | `resource-template:<name>` | the variables of its URI template | Yes |
| Prompt | `prompt:<name>` | its declared arguments, as strings | No |

Resources or templates that share a name use their URI in the id instead. A
template that uses a prefix modifier (`{name:3}`) is listed but not callable.

When a server cannot start or dies during a request, the error carries its exit
status and its last stderr lines, redacted. A message longer than
`max_message_bytes` (default 16 MiB) fails the request instead of being cut.

Each MCP operation owns a stdio connection. The seed's `timeout_ms` applies
separately to initialization, each request, graceful shutdown, and the final
stderr drain; it is not one deadline for the entire operation. A shutdown that
times out stops diagnostic collection immediately. Failed or interrupted
connections abort their stderr reader and request termination of the owned
process group, including descendants that retained its pipes. Descendants that
created a separate process group can survive; local diagnostic collection still
ends within its bound. Successful shutdown with stderr EOF releases ownership
without killing background workers that have released the transport pipes.

A received response remains evidence even if stderr collection is interrupted.
`provenance.adapter.diagnostics.stderr` retains a redacted prefix of at most
`max_stderr_bytes` and reports:

- `complete` and `stop_reason`: only `eof` proves collection reached the end.
  Other reasons are `timeout`, `shutdown_timeout`, `shutdown_failed`,
  `read_error`, `reader_failed`, and `unavailable`.
- `byte_count`: the exact total after EOF, otherwise `null`.
  `observed_byte_count` counts bytes actually read and is only a lower bound
  without EOF; `captured_byte_count` counts retained prefix bytes before
  redaction.
- `line_count`: exact only after EOF with the whole stream retained, otherwise
  `null`. `captured_line_count` counts lines in the retained prefix, including a
  possible partial final line. `head` and `tail` show at most ten lines each
  from that prefix; `tail` is not necessarily the end of the source stream.
- `truncated`: true when collection is incomplete, bytes were discarded at the
  prefix limit, or lines were omitted between the displayed head and tail.

Incomplete collection also adds a warning. Known-empty stderr has
`complete: true`, `stop_reason: "eof"`, and `byte_count: 0`; interrupted or
unavailable collection never claims an empty total.

## MCP Over HTTP

A server that speaks Streamable HTTP is registered with a seed that has `url`
instead of `command`:

```json
{
  "url": "https://mcp.example.test/mcp",
  "auth": [
    {"name": "api", "env": "EXAMPLE_TOKEN", "header": "Authorization", "format": "Bearer {value}"}
  ],
  "default_headers": {"X-Team": "platform"},
  "timeout_ms": 30000
}
```

```bash
prog discover remote --kind mcp --seed remote.json
prog call remote search --args '{"query":"release"}'
```

`prog` is only ever the client. The rules are those of HTTP sources:

- Credentials come from the environment variables named in `auth`. A URL or
  `default_headers` entry that `prog` recognizes as a credential, by its name or
  its form, is refused before any request. If a variable is not set, the request
  is sent without that header and says so.
- Redirects are followed only within the origin, and only when they repeat the
  same request (307 and 308).
- `timeout_ms` and `max_message_bytes` bound every request.
- Every operation is network-backed, so it needs `trust.allow_network`, which
  discovery sets because the seed names the server. `mcp-task` obeys it too.
- A tool call is never sent twice. If a session expires or a stream ends
  without an answer, the call fails and says why.

A server's stderr stays on its own machine, so
`provenance.adapter.diagnostics.stderr` is `null`.

## Import Existing Descriptors

`prog discover --import` seeds profiles from descriptors that tools already
publish. Imports never execute upstream calls during discovery, even if
`--probe` is passed.

```bash
prog discover api --kind http --seed openapi.json --import openapi
prog discover old_api --kind http --seed swagger.yaml --import openapi --base-url https://api.example.test/v2
prog discover item --kind http --seed schema.json --import json-schema --base-url 'https://api.example.test/items/{id}'
prog discover taskctl --kind cli --seed taskctl.help --import cli-help --command-base taskctl
```

Use `--import auto` to detect an OpenAPI 3.x, Swagger 2.0, or JSON Schema
document, in JSON or YAML. CLI help imports need `--command-base` so the
generated profile records the exact executable.

**OpenAPI and Swagger.** Optional parameters may be left out of `--args`, and
are then not sent. References inside the document are followed; a recursive
schema ends where it repeats. Cookie parameters, form bodies, and the declared
encoding of array parameters are sent as written. Parameters that share a name
get separate arguments: the second is prefixed with its location, as in
`query_id`. Header credentials become `auth` entries read from the environment.
The document chooses the names of these variables, and usually the server too,
so the first warning of the import lists the variables and where they are sent.
Check it before the first call.

An operation is refused by name, in `warnings`, when it cannot be sent as
declared: it uploads a file, requires a multipart body, has a parameter defined
outside the document or a required one without a usable name, or is served by
another server than the rest. A document whose server URL contains a credential
is refused as a whole; pass `--base-url` without it.
`--base-url` replaces every server the document names, and is needed when it
names none. In YAML, only `true` and `false` are booleans, so a parameter or an
enum value named `y`, `no`, or `on` keeps its name.

**JSON Schema.** A schema describes a value, not how to get it. Give
`--base-url` the URL that returns the value, or give `--kind cli
--command-base` the command that prints it; `{name}` in either is an argument.
Without one the operation is schema-only: the import says so, and calls are
refused. Either way it needs `--yes`, because nothing declares the read safe.

Imported schemas are bounded by `--max-schema-depth`; a reference outside the
document is kept without its content. Declared schemas are stored as
`declared_output_schema`; later probes or calls learn `output_shape`
separately, so observations refine priors without overwriting them.

CLI help imports are conservative: parsed commands are not marked read-only,
are not cacheable, and require `--yes`. Subcommands that differ only in
punctuation get numbered ids. MCP tools without `readOnlyHint: true` follow the
same fail-closed rule.

### Graded evidence and confirmation

Importers stamp a graded `evidence_grade` on every derived operation:
*proven* (HTTP `GET`; an MCP tool with `readOnlyHint: true`
and no contradictory `destructiveHint`; an MCP resource), *assumed* (a JSON
Schema synthesized op), or *unproven* (non-GET HTTP, MCP tools without a read
hint, CLI help). Imported read-only operations are **stored** with
`requires_confirmation: true` and **relaxed** at call/discovery time when the
descriptor is *proven* read-only and `trust.auto_upgrade` is enabled (the
default). So a committed OpenAPI or trusted-MCP source can be explored without
passing `--yes` on every read-only call, while `assumed`/`unproven` ops stay
gated. Set `trust.auto_upgrade: false` on a profile to re-gate even *proven*
read-only ops and restore the strict behavior; discovering the source again
keeps that choice. See `docs/safety.md` for the
full grade table and the audit location.

## Generated Output

Both source-add commands return:

- `generated_seed`: the seed JSON used for discovery
- `discovery`: the same report returned by `prog discover`
- `next_steps`: copy-pasteable `prog hints` and `prog call` commands
- `structured_output`: detected or suggested JSON-mode flags with confidence
- `warnings`: confirmation-gating, probe, or discovery warnings

Use `prog discover --seed` when you need advanced seed features such as auth
refs, headers, shell-backed commands, or MCP servers.

## Seed Fields

| Field | Where | Effect |
|---|---|---|
| `timeout_ms` | Seed, or one HTTP or CLI operation | Deadline for a whole request or command. |
| `max_response_bytes` | HTTP seed or operation | Response bytes kept. |
| `max_stdout_bytes`, `max_stderr_bytes` | CLI seed or operation | Output bytes kept. |
| `max_content_bytes`, `max_message_bytes`, `max_stderr_bytes` | MCP seed | Result bytes kept, largest message accepted, stderr bytes kept. |
| `default_headers` | HTTP or MCP URL seed | Headers sent with every request. |
| `query`, `headers`, `cookies` | HTTP operation | Name to value template. |
| `json_body` or `form_body` | HTTP operation | Request body, as JSON or form-encoded. |
| `query_styles` | HTTP operation | How an array argument is written: `repeat` (default), `comma`, `space`, `pipe`, `tab`, or `deep_object` for objects. |
| `input_schema` | Operation | Arguments. Derived from the `{name}` templates when absent. |

A limit on an operation overrides the seed's. Limits must be positive integers;
anything else is refused at discovery. A template argument that `input_schema`
declares but does not require may be left out: the parameter, header, cookie, or
body field that uses it is then not sent.

An advanced operation may also declare an exact `source_state.path` JSON
Pointer and optional `expires_at_path`. Selected values are hashed immediately,
never persisted raw, and malformed or missing selectors cannot establish
freshness. See [source-state evidence](source-state.md).
