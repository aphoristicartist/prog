# Safety model

`prog` treats source profiles as executable configuration. The safety model is intentionally fail-closed: missing or partial effect metadata becomes restrictive instead of permissive.

## Effect flags

Each operation has an `effects` set:

| Flag | Meaning |
|---|---|
| `read_only` | The operation should not mutate upstream state. |
| `mutating` | The operation may write, delete, create, or otherwise change state. |
| `network` | The operation uses network access. |
| `shell` | The operation runs through a shell-backed CLI path. |
| `sensitive` | The operation may handle secrets or sensitive payloads. |
| `cacheable` | The response may be persisted when cache policy allows it. |
| `requires_confirmation` | A human confirmation flag is required before call execution. |

HTTP `GET` defaults are hardened toward read-only network access. Non-GET HTTP operations become mutating and require confirmation. CLI operations without complete effect metadata are treated as unsafe. MCP tools use server annotations such as `readOnlyHint`, then harden conflicting or missing claims.

Effects are grounded in the configured adapter, not only in profile metadata.
An operation served by the HTTP adapter is always network-backed and an
operation served by the shell-backed CLI adapter is always shell-backed, even
if a hand-authored profile tries to understate those flags. Adapter facts are
tightened into the effective effect set before policy, cache identity, or
discovery see them.

## Fail-closed rules

Discovery probing only invokes operations that are read-only, non-mutating, and do not require confirmation. Unsafe operations stay in the profile but are skipped during `--probe`.
Calls enforce three gates:

```bash
prog call <source-id> <operation> --args '<json>' --yes
```

`--yes` is required for mutating operations or operations marked
`requires_confirmation`. It is not enough for shell-backed or network-backed
operations.

```json
{
  "trust": {
    "allow_shell": true,
    "allow_network": true
  }
}
```

`trust.allow_shell` must be present in the source profile before shell-backed
operations can run, and `trust.allow_network` must be present before
network-backed operations can run. Both gates fire before transport — even
`--yes` does not bypass them, and a missing flag is a `network_not_trusted` or
`shell_not_trusted` error rather than a silent attempt. Set them only for
profiles whose source you are willing to contact or execute.

Discovery sets `trust.allow_network` for a new HTTP source or MCP URL. After you
set it to `false` in `profiles/<source id>.json`, adding operations or
discovering the source again leaves it `false` and says so; only editing the
file turns it on.

### Network boundary

Once network access is trusted, it stays scoped to the declared source origin:

- HTTP redirects are followed only within the source origin (scheme, host,
  and port must match); a cross-origin redirect is refused before the foreign
  server is contacted, and more than ten redirects are refused as well.
- Pagination continuations (`Link rel="next"` or body cursor fields) must
  target the same origin and are issued as forced GETs that never replay the
  base operation's request body. A relative link is resolved against the URL
  that answered. `--page-url`, which continues from a link by hand, obeys the
  same rules and only read-only, non-sensitive operations accept it.
- MCP servers reached by URL follow the same rules, and refuse any redirect
  that would turn the message into a `GET`.
- A path argument of `.`, `..`, or an empty string is refused, because it would
  address a different resource.
- Transport error messages are stripped of request and redirect URLs and
  scanned for secret-shaped text before they can reach structured output, so
  a failed connection cannot leak a credential-bearing URL.
- The final URL recorded in provenance is redacted of sensitive argument
  values, including query parameters introduced by a redirect.

## Graded evidence and auto-upgrade

Importers stamp a `requires_confirmation` gate plus a graded `evidence_grade` on every derived operation, recording how strongly the source descriptor declares the effect. Trust policy then evaluates that evidence at call and discovery time.

| Grade | Meaning | May skip confirmation? |
|---|---|---|
| `proven` | The descriptor explicitly declares the effect: HTTP `GET`, an MCP tool with `readOnlyHint: true` and no contradictory `destructiveHint`, an MCP resource or resource template. | Yes, under `trust.auto_upgrade: true` (the default). |
| `assumed` | The effect is inferred from method or shape, not declared: a JSON Schema synthesized op. | Never. Hard-fenced. |
| `unproven` | Ambiguous or absent: non-GET HTTP (including `HEAD` and `OPTIONS`), an MCP prompt, an MCP tool without `readOnlyHint`, a contradictory `readOnlyHint`+`destructiveHint`, CLI help text. | Never. |

Imported read-only operations are **stored** with `requires_confirmation: true` (the conservative default) and **relaxed** to `false` at call/discovery time when the descriptor is *proven* read-only and `trust.auto_upgrade` is enabled. Mutating, shell-backed, and sensitive operations are never relaxed (I7 preserved); `assumed`/`unproven` evidence is never relaxed.

`trust.auto_upgrade` is a per-source escape hatch and a live post-import knob:

```json
{
  "trust": {
    "auto_upgrade": false
  }
}
```

Flipping it to `false` re-gates even *proven* read-only operations, restoring the strict V1 behavior (calls need `--yes`, discovery skips them with the I6 warning) without re-importing. Default is `true`.

Every auto-upgrade records its evidence chain so the decision is inspectable: the relaxed `EffectSet` carries an `extra.auto_upgrade` stamp, and the call envelope surfaces a structured record under `observation.trust.extra.auto_upgrade` (`{grade, relaxed_requires_confirmation, reason}`). A call that was not upgraded leaves that field absent.

## Redaction

Before inference and persistence, `prog` redacts object fields whose names look secret-bearing:

`password`, `passwd`, `passphrase`, `secret`, `token`, `api_key`, `apikey`, `authorization`, `credential`, `private_key`, `session`, `cookie`, `bearer`, `pwd`, `access_key`, and `signing_key`.

`PROG_REDACTION_EXTRA_KEYWORDS` (comma-separated) adds names and
`PROG_REDACTION_ALLOWLIST` exempts exact names. Both apply to field names and to
`name=value` text, for `call`, `run`, and `observe`. A source profile can set
the same per source under `redaction`.

HTTP and CLI adapters also redact sensitive argument values from provenance URLs, command argv, and recorded args. A URL is recorded as it would look without those values. When the server wrote the URL, in a redirect or a next-page link, and the request had a sensitive argument in its path or query, only the origin is recorded. Operation seeds can list explicit `sensitive_args` to extend this behavior; imported cookie parameters are always listed.

The arguments of an MCP server command are withheld from provenance as `<configured argument>`. That says nothing about the payload, so it does not mark the observation as redacted.

Text and JSON strings are scanned with one set of rules. A rule replaces only
the secret, so one credential in a long log leaves the rest of the log readable:

- **Name and value**: `password=...`, `API key: ...`, `--token ...`,
  `"secret": "..."`, `{"name": "DB_PASSWORD", "value": "..."}`, JSON nested in a
  JSON string, argument vectors, and values on the next line (a YAML block, a
  shell continuation, one argument per line).
  An unquoted password runs to the end of the line or to the next `name=`,
  `name: `, or `--flag`. The next line counts only when it is indented as a
  value or is one word that looks like a credential. A test result, a compiler
  message, or a stack trace is never taken for one.
- **URL passwords** in any scheme (`postgres://user:...@host`), sensitive query
  parameters, and `curl -u user:...`.
- **`Bearer` and `Basic` credentials**, JWTs, and PEM blocks, including a block
  whose first or last line was not captured or whose lines are separate items
  of a JSON array.
- **Vendor formats**, recognized without a name next to them: GitHub (`ghp_`,
  `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`), AWS access key ids
  (`AKIA`/`ASIA`/...) and secret keys that follow AWS context on the same line,
  Anthropic (`sk-ant-`), OpenAI (`sk-proj-`, `sk-svcacct-`, `sk-admin-`, and the
  legacy marker form), Slack (`xox?-`, `xapp-`, and webhook URLs), Stripe
  (`sk_`/`rk_` `live`/`test`, and `whsec_`), GitLab (`glpat-`), npm (`npm_`),
  Google API keys (`AIza`), Hugging Face (`hf_`), SendGrid (`SG.`), and Azure
  storage keys and shared access signatures. A token that the capture limit cut
  off is recognized by its prefix at the end of the text.

Text with color codes is scanned as a terminal shows it. Only the secret is
replaced; the codes stay.

Object keys are scanned as well as values. `run` redacts each complete stream
before deriving text/head/tail views, and uses that stream's full context when
redacting interleaved output fragments.

Text that names a secret without containing one is left alone, so test and build
output stays usable as evidence: module paths (`auth::session::x`), comparisons
(`assert token == expected`), type annotations (`token: &str`), calls with plain
arguments (`token = read_token(path)`), `None`, `<PLACEHOLDER>`, `$ENV_NAME`,
`****`, and validation messages (`password: must be at least 8 characters`).
Such an exemption must fit the whole value, not only its start, and a value over
256 bytes gets none. When a rule cannot tell, it redacts, so a string literal in
a call (`Token::new("...")`) or a mixed-case word (`LiveKeyAbCd`) is replaced
even in source code. In JSON strings, `token`, `session`, and `cookie` need a value
of at least 8 characters; every other name has no minimum.

Tests keep these rules free of false positives on this repository's code, docs,
and fixtures, and on a corpus of build and test output. Redaction still does not
guarantee detection of arbitrary secret formats. Add names outside the list,
such as `DB_PASS`, to `PROG_REDACTION_EXTRA_KEYWORDS`.

A password in a short option of a program `prog` does not know, such as
`mysql -pPASSWORD` or `sshpass -p PASSWORD`, is not recognized: the same letter
means a port or a path elsewhere. Pass it through the environment or a file.

The selection and the comparison family stored with an observation are redacted
too. The marker is always the same, so two runs of one command stay comparable.
Declared `--selection-scope` or `--comparison-family` values that contained a
secret can no longer be told apart, so they do not prove that anything is absent.

Verification obligation descriptions and advisory reasons pass through text and
persistence redaction at `Store::put_obligation`. Extension metadata uses the
default persistence policy. Recognized sensitive data in exact argv (including
advisory argv), source operations, scope/family constraints, or identity fields
is rejected with a structured error that does not echo the input. These fields
are never silently rewritten into a different check. The store returns the safe
declaration for display, preserving system identifiers such as `session_id`.

The pre-release store contract resets older local observation/session stores on
opening; records written without the obligation metadata and multiline adapter
text boundaries are not reused. CLI output and MCP diagnostics/tool/resource
text are redacted before line projection, and existing redaction markers keep
source captures from proving absence, including on cache reuse.

Sensitive operations are not cached. If a persisted payload would contain redacted fields, the envelope includes a warning with the count of redacted paths.

## Files on disk

Payloads, observations and sessions are in `cache/data.redb`, and source
profiles in `profiles/`. `prog` creates both directories with mode 0700 and
their files with mode 0600. If the store directory itself already exists, for
example with `--dir .`, its permissions are left alone.

Removed text is overwritten in the database file, not only unlinked; see
[erasing removed text](cache.md#erasing-removed-text). If the database file is
damaged, commands return `storage_damaged`. A shimmed tool keeps its own output
and exit code, and host hooks stay silent, whatever goes wrong in `prog`.

A store may come with a cloned repository, so `prog` does not follow symbolic
links in it. A link in place of `cache`, `profiles`, the database file, or a
profile lock is an error, and nothing is written or deleted through one. The
store directory itself may be a link.

## Profiles and cache

Profiles are committable when they describe stable sources and do not embed secrets. Use environment references in `auth` instead of literal credentials. Cache data is not committable: it contains captured upstream payloads, cursor state, and provenance.

## Counterexamples

- A `POST` seed that claims `read_only: true` is hardened to mutating and requires `--yes`.
- A CLI seed with only `read_only: true` still defaults missing flags to unsafe values and is skipped by discovery probing.
- A shell-backed operation with `--yes` still fails unless the profile has `trust.allow_shell: true`.
- A network-backed operation with `--yes` still fails before transport unless the profile has `trust.allow_network: true`, even when profile metadata claims `effects.network: false`.
- An HTTP redirect to a different origin is refused before the foreign host is contacted, and the resulting error never includes the credential-bearing URL.
- A response containing `token` is persisted with that value replaced by a redaction marker.
