# `eg mcp` — the agent integration path (issue #260)

`eg mcp` is the **primary way a coding agent talks to Egregore**: a stdio
[Model Context Protocol](https://modelcontextprotocol.io/) server exposing
**read-only**, citation-bearing tools, and three that record what an agent says.
Register it once in your agent host; the agent then calls Egregore's
evidence tools over MCP instead of shelling out to `eg query …` per question —
which keeps tool discovery, the structured-output contract, and the citation
envelope intact.

> Shipped (issue #53). Earlier design docs called this a "future" server —
> see the note at the bottom. The surface below is additive; the contract is
> not yet frozen (issue #194).

## The 5-step path (binary → connected agent → citation handle)

1. **Build** (once):

   ```sh
   cargo build --release
   # binaries: target/release/egregore and the short alias target/release/eg
   ```

2. **Make the store** that you want the agent to read:

   ```sh
   eg init /abs/path/to/repo --data-dir /abs/path/to/.egregore
   ```

   It needs no daemon. See [How it uses the store](#how-it-uses-the-store).

3. **Register the server** in your agent host with one of the copy-paste
   configs below (replace the absolute paths).

4. **Smoke-test the handshake** over stdio:

   ```sh
   printf '%s\n' \
     '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}' \
     '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
     '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
   | eg mcp --data-dir /abs/path/to/.egregore --repo-path /abs/path/to/repo | head -3
   ```

   The first line must contain `"serverInfo":{"name":"egregore",…}` and the
   third must list exactly `inspect_store`, `symbol_context`, `task_evidence`,
   `store_freshness`, `failure_history`, `search_code`, `symbol_at`,
   `blast_radius`, `browse_nodes`, `node_neighbors`, `hot_paths`,
   `record_observation`, `record_failure`, `record_decision`, and `query`.
   (This is the same handshake `tests/integration/mcp_stdio.rs` proves on
   every CI run.)

5. **Issue one tool call** (via your agent host, or raw JSON-RPC):

   ```jsonc
   // tools/call
   { "name": "symbol_context",
     "arguments": { "symbol_name": "DaemonClient::from_data_dir",
                    "data_dir": "/abs/path/to/.egregore" } }
   ```

   The `content[0].text` payload is JSON with `"ok": true` and items carrying
   `record_id` plus a `repo_relative_path`/`span` citation handle — e.g.
   `"repo_relative_path": "src/daemon.rs"` with
   `"span": {"start_line": 1699, …}`.

## How it uses the store

One process at a time can have a store open, and several agents can each run an `eg mcp`.
So the server does not keep the store of [`eg init`](init.md) open:

- **A read** opens a private copy, and keeps it for the next calls. When another process
  changed the store, the next call makes a new copy. Reads work next to a running
  `eg serve`, `eg refresh` or a second `eg mcp`, and each sees what the others wrote. The copy
  goes after two minutes without a call.
- **A write** opens the store itself for as long as the write takes. It waits up to ten seconds
  for another process that has it open, and then answers `store_contended`. An `eg serve` has
  its store open all the time, so there an agent writes through its `/mcp`.
- **`search_code`** makes the vectors of the code at its first call for a copy, and that call
  waits for them. The first one of all downloads the model.
- **`query`** takes a question in Cypher or AQL. The pages of an answer come from the copy that
  gave the first one. They end when a later call read a changed store, or after two minutes.

For a store of the old layout, each call asks the running daemon as before: start it with
`eg daemon start --data-dir <dir>`. What this page says of the daemon is about such a store.

## Server registration

Use absolute paths: agent hosts spawn the server with their own working
directory, so a relative binary path or `--data-dir` will resolve somewhere
unexpected. `eg` and `egregore` are the same binary; either works.

Pass `--repo-path` with the repository the store was built from. Every answer
carries a [freshness verdict](#freshness-stamping) that compares the store
with a working tree, and without the flag that tree is the server's working
directory, which under an agent host is the host's, not your repository's.
A server registered without it answers `fresh: false` for a store you just
built: `unknown` when the host starts in a folder outside Git, and
`stale_head` ("re-scan before citing them") when it starts in another
checkout, where re-scanning cannot help. A call's own `repo_path` argument
still wins over the flag.

### Claude Code

Add to `.mcp.json` (project) or `~/.claude.json` (global), under `mcpServers`:

```json
{
  "mcpServers": {
    "egregore": {
      "command": "/abs/path/to/eg",
      "args": ["mcp", "--data-dir", "/abs/path/to/.egregore",
               "--repo-path", "/abs/path/to/repo"]
    }
  }
}
```

Then `/mcp` in Claude Code lists `egregore`; call e.g.
`mcp__egregore__symbol_context` with `{"symbol_name": "<name>"}`.

### Codex CLI

Add to `~/.codex/config.toml`:

```toml
[mcp_servers.egregore]
command = "/abs/path/to/eg"
args = ["mcp", "--data-dir", "/abs/path/to/.egregore",
        "--repo-path", "/abs/path/to/repo"]
```

### Cursor

Add to `~/.cursor/mcp.json`:

```json
{
  "mcpServers": {
    "egregore": {
      "command": "/abs/path/to/eg",
      "args": ["mcp", "--data-dir", "/abs/path/to/.egregore",
               "--repo-path", "/abs/path/to/repo"]
    }
  }
}
```

## Tools

Every tool takes an optional `data_dir` argument (string, defaults to the
`--data-dir` the server was started with) and returns a JSON text payload.
The top-level shape is stable: **`"ok": true`** with data fields, or
**`"ok": false`** with an `"error"` object — never a bare string, never an
HTTP-style status. The tool names are stable; the response is additive
(fields may be added, existing fields are not renamed or removed without a
contract change — tracked by issue #194).

### `inspect_store`

Store-inspection summary: record counts, domain breakdown, schema versions,
repository identities. Requires a running daemon.

Arguments: `{ "data_dir"?: string, "repo_path"?: string }`

Stable `ok: true` fields:

| Field | Meaning |
|---|---|
| `snapshot_timestamp` | RFC 3339 timestamp the daemon reported with the record snapshot |
| `records`, `nodes`, `edges`, `tombstones`, `diagnostics` | counts |
| `domain_counts` | per-domain-kind counts, keyed by display category (`"Deterministic Source Facts"`, `"Derived Measurements"`, `"Agent-Authored Claims"`, `"Project/Work State"`, `"Artifacts"`, `"Verification Evidence"`, `"User Context"`, `"Runtime Observations"`) |
| `schema_versions` | `"<domain>:<kind>:<version>" → count` |
| `unknown_schema_versions` | same key shape, for records the daemon flagged |
| `repositories` | `[{ "id", "identity_summary" }]` per repository node |
| `freshness` | store-freshness object (issue #220) — see [Freshness stamping](#freshness-stamping) |

### `symbol_context`

Evidence-backed context for a named code symbol, trust-separated by domain.
Every item carries `record_id`, a `trust` class, and at least one citation
handle; observations are agent-authored — never treat them as source truth.

Arguments: `{ "symbol_name": string (required, non-empty), "data_dir"?: string, "repo_path"?: string }`

Stable `ok: true` fields: `symbol_name`, then sections
`source_facts`, `topology_edges`, `observations`, `project_state`,
`artifacts`, `verification_evidence`, `drift_history`, `unresolved`,
`policy` (issue #169 — active approved user-context policy whose scope
applies to the symbol; each row cites its `approval_decision_id`; always
present, possibly empty — see
[`docs/cli/policy-context.md`](policy-context.md)),
plus the `freshness` object (issue #220) — see [Freshness stamping](#freshness-stamping).

Citation handles per item:

- code-graph facts: `record_id`, `repo_relative_path`, `span`
  (`start_byte`/`end_byte`/`start_line`/`end_line`), `git_commit`
- observations: `record_id`, `provenance_handle` (`agent_id:session_id`),
  `evidence_links[]` with `target_record_id`
- edges: `record_id`, `label`, `source_id`, `target_id`
- unresolved: `source_record_id`, `target_handle`, `verification_status:
  "unresolved"`

Stable error codes: `missing_argument` (empty `symbol_name`),
`no_match` (symbol absent), `ambiguous_symbol` (with `candidates`), plus the
daemon codes below.

Over a store that holds Git history the answer is about the code at `HEAD`,
like `eg query context`: a live symbol is listed once, at its current span. A
deleted one is `no_match`, and `error.deleted` says where it was and which
commit or refresh removed it (issue #756). Use `symbol_at` for code that is
gone.

### `task_evidence`

Evidence-backed context for a task: canonical record ID, GitHub URL, GitHub
short handle, or local JSONL handle.

Arguments: `{ "id_or_handle": string, "data_dir"?: string, "repo_path"?: string }`

Stable `ok: true` fields: `task_id`, then sections `tasks`,
`acceptance_criteria` (verified ACs carry an embedded `verification_record`),
`source_facts`, `observations`, `artifacts`, `verification_evidence`,
`reviews`, `external_links`, `unresolved`,
plus the `freshness` object (issue #220) — see [Freshness stamping](#freshness-stamping).
`source_facts` lists each cited code record once, at `HEAD`. A record that the
current code no longer has carries `status: "deleted"` and `deletion` (#767).

Stable error codes: `no_match`, `ambiguous_handle` (with `candidates`),
`unsupported_handle` (with `message`), plus the daemon codes below.

### `store_freshness`

Whole-store freshness verdict: does the store still match the working tree?
No symbol or task argument required. Requires a running daemon.

Arguments: `{ "data_dir"?: string, "repo_path"?: string }`

Stable `ok: true` fields: `freshness` — the same object the other tools stamp
(see [Freshness stamping](#freshness-stamping)).

### `failure_history`

Prior failed attempts for a symbol, file, or task handle (issue #188) —
the same answer as `eg query failures`, trust-separated for agents.
Requires a running daemon.

Arguments: `{ "handle": string (required, non-empty), "data_dir"?: string, "repo_path"?: string }`

The `handle` resolves in `eg query failures` order: canonical code record
ID, task/task-source handle, repo-relative file path, exact symbol name,
source/provenance handle.

Stable `ok: true` fields: `handle`, `target_type`
(`symbol` | `file` | `task` | `source`), `target_ids`, then the
trust-separated sections:

| Field | Meaning |
|---|---|
| `runtime_failures` | runtime verification failures (trust `verification_evidence`) |
| `agent_failures` | agent-authored failure claims (trust `agent_authored`) |
| `superseding_successes` | later passing verifications (never hide the older failures) |
| `patch_artifacts` | patch artifacts produced by the failures |
| `diagnostics` | stable failure-history diagnostics (`code`, `source_record_id`, `target_handle`) |
| `safety_note` | states the safety semantics: absence of recorded failure is not evidence of safety, and no failure cause is inferred |
| `freshness` | store-freshness object (issue #220) — see [Freshness stamping](#freshness-stamping) |

Every failure carries a stable `record_id`/evidence handle and a read-time
`resolution_status` (`still_failing` | `since_resolved`); sections are
canonically ordered oldest-first, so identical stores yield byte-identical
output. Rows are redaction-safe: no raw transcript text, command
stdout/stderr, or patch hunks appear anywhere — only hashes, handles,
bounded summaries, and redaction markers.

A resolved target with no recorded failures returns a successful,
explicitly-empty answer (empty sections + `safety_note`) — distinct from an
unresolvable handle.

Stable error codes: `missing_argument` (empty `handle`), `unsupported_handle`
(malformed canonical ID), `ambiguous_handle` (cross-repository collision, with
`candidates`), `no_match` (handle resolved to nothing live, which includes code
deleted or moved away before `HEAD`; `error.deleted` then names the deletion),
`stale_handle` (handle named only tombstoned records), plus the daemon codes
below.

### `search_code`

Semantic code search over the embedded vector index (issue #182) — the
natural-language entry point the MCP surface was missing. Embeds the query
with the default local model and ranks it through the daemon's
`semantic_search` verb, returning the same ranked matches as
`eg query semantic`: per-match `record_id`, `score`, `name`,
`repo_relative_path`, `span`, plus the per-row confidence rendering
(`confidence_band`, `selection_threshold`, `selection_basis`), the issue #243
`embedding_provenance` envelope (query/index model identity, metric, index
fingerprint, model-match verdict), and the issue #221 `confidence` verdict.
Requires a running daemon, and either a daemon started with `--embed` or a
store ingested with `--embed`. With the first, the daemon embeds the question
itself, and the answer covers functions and types, not tests or constants; the
payload gains `coverage`. With the second, the daemon
applies the same issue #104 vector-space gate as `eg query semantic` against the
built-in model's identity (#59/#53): a store indexed by a different model is
refused, never ranked.

Arguments: `{ "query": string (required, non-empty), "data_dir"?: string, "limit"?: integer, "repo_path"?: string, "tx_as_of"?: string, "repo"?: string }`

`repo` keeps the code of one repository, by name, remote or record ID.

`tx_as_of` (#59/#53) is an RFC 3339 instant: the answer is the ranking as the
store knew it then on its own commit clock, exactly like
`eg query semantic --tx-as-of`, and the payload gains a `tx_as_of` disclosure
object (`tx_as_of` normalized to UTC microseconds, `clock:
"store_commit_clock"`, `temporal_snapshots`, `disclaimer`). A malformed instant
is rejected with `invalid_timestamp` (field `tx_as_of`) before any daemon
contact or model load.

`limit` defaults to 10 (the `eg query semantic` default) and is clamped to
100, the daemon verb's ceiling. An empty query is rejected with the stable
`missing_argument` envelope before any daemon is contacted.

Stable `ok: true` fields: `query` (echoed), `limit` (effective),
`matches` (ranked rows, daemon order), `embedding_provenance`,
`confidence`, `compatibility_note`, `freshness`, and `tx_as_of` when
requested. An index with no vectors
clearing the relevance floor is a successful, explicitly-empty answer
(`matches: []` with a `no_semantic_matches` message) — never a fabricated
record.

Stable error codes: `missing_semantic_index` (structural-only store, never
`--embed`ed, and a daemon started without `--embed`),
`semantic_index_building` and `embedding_model_unavailable` (from a daemon with
`--embed`), `semantic_index_unreadable`
(present but damaged index, refused as data loss, never misreported as
"never embedded"), `embedding_dimension_mismatch` (the issue #104 refusal:
query embedding width disagrees with the index), `embedding_identity_unrecorded`,
`embedding_identity_ambiguous`, `embedding_model_mismatch` (the rest of the #104
gate — each envelope is the CLI's refusal object verbatim, with `remedy` and
the allow-listed identity fields), `semantic_index_absent_as_of` and
`temporal_index_coverage_exceeded` (with `tx_as_of`), `invalid_timestamp`,
`embeddings_unavailable`
(the build lacks the `embeddings` feature or the model failed to load), plus
the daemon codes below.

Rows are redaction-safe: bounded handles only — no raw source text,
summaries, or payload bytes appear anywhere.

### `symbol_at`

Temporal symbol lookup (issue #181) — the temporal counterpart to
`symbol_context`, mirroring `eg query symbol --at` / `--as-of`. Looks up a
symbol's state at a Git commit or as of a valid-time instant and returns the
citable row for that version: `record_id`, `name`, `kind`,
`repo_relative_path`, `span`, `git_commit`, `valid_time`.

Arguments: `{ "symbol_name": string (required, non-empty), "commit"?: string,
"as_of"?: string, "tx_as_of"?: string, "candidate"?: string, "data_dir"?: string,
"repo_path"?: string }`

Without `tx_as_of`, exactly one of `commit` / `as_of` is required (both, or
neither, is a `bad_request` parameter error, raised before any daemon is
contacted).
`commit` is a full SHA or unique prefix, as with `--at`; an ambiguous prefix
yields the stable `ambiguous_commit_prefix` code (with `commit_prefix` and
`matching_commits`). `as_of` is an RFC 3339 instant, as with `--as-of`; a
malformed instant is rejected with `invalid_timestamp`. A same-name collision
across repositories fails closed with `ambiguous_repository` (issue #67).
Within one repository, two or more distinct symbols sharing the name in view
(e.g. `Foo::new` and `Bar::new` both named `new`) fail closed with
`ambiguous_symbol` listing `candidates` (`record_id`, `repo_relative_path`,
`span`, `valid_time`, `file_span_handle`) — under every selector, never the
first row (ADR 0007). Re-run with `candidate` set to one candidate's
`record_id` or `file_span_handle`; a symbol removed before the instant is not
in view but stays reachable through its `record_id`. A miss yields
`no_match`.

`tx_as_of` (an RFC 3339 instant) answers as the *store* knew the symbol at
that transaction time, mirroring `eg query symbol --tx-as-of`. It works alone,
or with `as_of` for the bitemporal view (the version valid at `as_of`, as
known at `tx_as_of`); `commit` + `tx_as_of` is `unsupported_combination`, as
on the CLI. A malformed `tx_as_of` / `as_of` is `invalid_timestamp` with
`field` naming the argument, raised before any daemon contact. The view runs
on the daemon's history-inclusive `symbol_by_name` + `as_of.transaction_time`
verb (the `--tx-as-of --daemon` lane), so superseded versions count.
Tombstones are ignored on this axis: a symbol deleted after the instant is
still answered, because the store knew it then. The row additionally carries
`transaction_time` (and `repository_id` when attributed), the payload carries
the resolver's `diagnostics` (e.g. `after_latest_transaction`), and an empty
view is `no_match` with those diagnostics under `error.diagnostics`
(`before_first_transaction`, `symbol_not_yet_known`, `no_named_symbol`).

Stable `ok: true` fields: `symbol_name` (echoed), `selector` (`kind` +
`value`, echoing the validated temporal selector; `valid_time` too for
`tx_as_of`), `symbol` (the citable row), `diagnostics` (for `tx_as_of`),
`freshness`.

### `blast_radius`

Blast radius of a change (ADR 0008), the MCP twin of
[`eg query blast-radius`](blast-radius.md). Give `handle` (symbol record ID,
exact symbol name, or repo-relative file path) or `range` (`BASE..HEAD`).
Returns code leads to `depth` hops, the tests that reach the radius and the
symbols no test reaches, in-flight tasks whose footprint meets the radius,
prior failures, and runtime error signatures that resolve into the radius.

Arguments: `{ "handle"?: string, "range"?: string, "depth"?: integer,
"repo"?: string, "data_dir"?: string, "repo_path"?: string }`

### `browse_nodes` and `node_neighbors`

The read side of the zerg index explorer (`src/explore.rs`). `browse_nodes`
lists one page of the nodes that match `text`, `kind`, `domain` and
`repo`, sorted by record ID, with `next_after` for the next page and the
counts of each kind and domain. `node_neighbors` returns one node by `id`,
its stored fields, and the edges in and out of it with a row for the node at
the other end. Over a history store both show the version at `HEAD`. Code and
edges that `HEAD` no longer has stay in the answer, with `status: "deleted"`.
See `docs/schema/mcp.md` §4.12 and §4.13.

Arguments: `{ "text"?: string, "kind"?: string, "domain"?: string,
"repo"?: string, "after"?: string, "limit"?: integer }` and `{ "id": string,
"limit"?: integer }`, each with `data_dir` and `repo_path`.

### `hot_paths`

The span signatures of the store by p95, error rate or count, over a window
or between two releases: the answer of `eg query hot-paths` with `ok: true`.
The Runtime tab of zerg reads it. See `docs/schema/mcp.md` §4.14.

Arguments: `{ "repo"?: string, "under"?: string, "hours"?: integer,
"sort"?: "p95" | "error_rate" | "count", "range"?: string, "limit"?: integer,
"data_dir"?: string, "repo_path"?: string }`

### `record_failure` and `record_decision`

Write tools (ADR 0008), the MCP twins of
[`eg write failure`](write-failure.md) and `eg write decision`. They take the
provenance fields of `record_observation`. `record_failure` adds
`failure_kind`, `text`, an optional `exit_code`, and `failed_on` and/or
`references_task`. `record_decision` adds `decision_text`,
`rationale_summary`, `scope`, `confidence` and `evidence`. Both return the
new `record_id`. See `docs/schema/mcp.md` §4.10 and §4.11.

## Freshness stamping

Every successful tool response carries a non-fatal, machine-readable
`freshness` **object** (issue #220): the store-freshness verdict from the
#186 contract (`fresh` / `stale_head` / `stale_dirty` / `unknown`), the stored
source-snapshot identity the answer was derived from, and the working-tree
state it was compared against — a trust signal, never suppression. A
non-`fresh` verdict still returns the full answer payload; gate trust in the
cited handles, not the answer itself.

- `repo_path` (optional on every tool) selects the working tree the verdict is
  computed against; it defaults to the MCP server's current directory,
  mirroring `eg freshness`'s default `.`.
- The verdict always agrees with `eg freshness` for the same store and tree —
  both run the identical classification path.
- `stored_snapshot.head.state` is `"pre_stamping"` for stores that predate
  snapshot stamping (explicit, never a silent absence, never a false `fresh`);
  `"no_git"` / `"unborn_head"` reuse the on-disk head serialization.
- The probe is strictly read-only and offline (`git rev-parse` /
  `git status` with `GIT_OPTIONAL_LOCKS=0`); stamping creates, modifies, or
  deletes nothing. For a fixed store + working-tree state the object is
  byte-identical across calls.

See [`docs/cli/freshness.md`](freshness.md) for the full contract.

## Error envelope

```jsonc
// no store in this directory:
{ "ok": false,
  "error": { "code": "store_not_found",
             "message": "… run `eg init <repository> --data-dir …` first" } }

// another process keeps the store open, for a write:
{ "ok": false,
  "error": { "code": "store_contended", "message": "…" } }

// daemon not reachable for this data dir:
{ "ok": false,
  "error": { "code": "daemon_not_running",
             "message": "<daemon client error text>" } }

// daemon metadata present but stale (crashed/killed daemon, moved data dir):
{ "ok": false,
  "error": { "code": "daemon_stale",
             "message": "<daemon client error text>" } }
```

**Agent gating rule:** on `ok: false`, branch on `error.code`. For
`store_not_found`, tell the operator to run `eg init`. `store_contended` can go away, so try
the write again later. For
`daemon_not_running` / `daemon_stale`, tell the operator to run
`eg daemon start --data-dir <dir>` (or `eg doctor --data-dir <dir>` to
diagnose) — do not retry the tool call in a loop, do not shell out to
`eg query …` as a silent fallback, and do not fabricate an answer from
training data. For `no_match` / `ambiguous_handle`, surface the code and the
handle to the user; these are answerable states, not infrastructure failures.

## Read-only boundary

The only write tools are `record_observation`, `record_failure` and
`record_decision`, and each writes only into the `agent_memory` domain. There
are no raw-text tools: you cannot ingest arbitrary records or fetch protected
payloads (transcripts, patch bodies, issue bodies) through MCP. Those
surfaces exist only in the CLI and daemon HTTP API today. The tool surface is additive by design:

- #181 — semantic-search tool
- #182 — temporal-lookup tool
- #183 — observation-write tool
- #220 — (further tool expansion)
- #194 — freeze/version the MCP tool I/O contract

## Design history note

`docs/adr/0003-egregore-daemon-shared-store.md` and
`docs/plans/2026-05-17-egregore-daemon-design.md` were written when the MCP
server was still "future". It shipped in issue #53 as a read-only stdio
server (`EgregoreMcpServer`, `src/mcp.rs`); both documents are annotated to
say so. Nothing about the daemon-first decision changed — the server discovers
the daemon per tool call via the same `DaemonClient::from_data_dir` contract.
