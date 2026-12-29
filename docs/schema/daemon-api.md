# egregored HTTP/JSON Wire Contract — v1

**Status:** Frozen. Changes that alter semantics of existing fields, rename
error codes, or remove response keys require a `/v2/` prefix.

**Source of truth:** This document. `src/daemon.rs` must conform to it; the
design plan (`docs/plans/2026-05-17-egregore-daemon-design.md`) describes
*how* it is implemented, this document owns *what* it exposes.
Daemon discovery before HTTP is specified separately in
[`daemon-runtime.md`](daemon-runtime.md).

---

## 1 — Versioning policy

All routes are prefixed `/v1/`. Within `v1`:

- **Additive changes are allowed**: new optional request fields, new keys in
  the `result` object, new error codes.
- **Breaking changes require `/v2/`**: field renames, semantic changes to
  existing fields, removal of fields, changes to error-code identifiers.

The current API version is surfaced as `"api_version": "v1"` in every
`GET /v1/health` and `GET /v1/status` response.

Record-level `GraphRecord.schema_version` values are governed separately by
[`schema-versioning.md`](schema-versioning.md). A v1 daemon can read and write
multiple record schema versions in one store, and must reject unknown
`(domain, kind, schema_version)` tuples with `unknown_schema_version`.

---

## 2 — Transport and auth

- **Bind**: loopback only (`127.0.0.1`) by default.
- **Protocol**: HTTP/1.1, `Connection: close`.
- **Auth**: every non-`/v1/health` request requires `Authorization: Bearer
  <token>`. The token is written to `egregored.json` in the daemon runtime
  directory when the daemon starts; clients find and validate that file through
  [`daemon-runtime.md`](daemon-runtime.md). Requests missing or with wrong
  tokens receive HTTP 401 + `unauthorized`.
- **Future transports** (Unix socket, Windows named pipe) are reserved but out
  of scope for v1.

---

## 3 — Request envelope

All write and query routes (`POST`) accept a JSON request body with these
top-level fields:

| Field            | Type         | Required for writes | Required for reads | Notes |
|------------------|--------------|---------------------|--------------------|-------|
| `request_id`     | string       | yes                 | yes                | Client-chosen correlation ID; echoed in every response |
| `agent_id`       | string       | yes                 | yes                | Identifies the calling agent |
| `session_id`     | string       | yes                 | yes                | Identifies the agent session |
| `idempotency_key`| string       | yes                 | n/a                | Unique per `(agent_id, route)` for ≥ 24 hours |
| `domain`         | string enum  | yes                 | optional           | `"codegraph"`, `"agent_memory"`, `"verification"`, `"artifact"`, `"project"`, `"semantic"`, `"user_context"`, or `"log"` (record IDs `log:v<N>:`, for the `eg serve` log feed) |
| `created_at`     | RFC 3339     | yes                 | n/a                | Wall-clock time of the write |
| `payload`        | object       | yes                 | yes                | Route-specific content |

Missing required fields → HTTP 400 + `missing_field` with the `field` path.

Reads (`GET`) carry no request body.

---

## 4 — Response envelope

Every non-observability route emits exactly one of:

**Success:**
```json
{
  "ok": true,
  "request_id": "<echoed from request>",
  "result": { /* route-specific */ }
}
```

**Failure:**
```json
{
  "ok": false,
  "request_id": "<echoed, or null if not parsed>",
  "error": {
    "code": "<snake_case enum value>",
    "message": "<human-readable description>",
    "field": "<dotted path, only present for missing_field>",
    "retry_after_ms": <milliseconds, only present when meaningful>
  }
}
```

The `ok: true` and `ok: false` shapes are mutually exclusive — a success
response never has an `"error"` key; a failure response never has a `"result"`
key.

Observability endpoints (`GET /v1/health`, `GET /v1/status`) return flat JSON
with `"api_version": "v1"` rather than the `{ok, result}` envelope.

---

## 5 — Error-code enum

All error codes are snake\_case identifiers. String literals at call sites in
`src/daemon.rs` are forbidden; use the `ErrorCode` enum.

| Code                  | HTTP | Retryable | `retry_after_ms` | Routes |
|-----------------------|------|-----------|------------------|--------|
| `unauthorized`        | 401  | no        | no               | all    |
| `bad_request`         | 400  | no        | no               | all    |
| `missing_field`       | 400  | no        | no               | all writes/queries |
| `invalid_domain`      | 400  | no        | no               | ingest, jobs/ingest |
| `idempotency_conflict`| 409  | no        | no               | ingest, jobs/ingest |
| `not_found`           | 404  | no        | no               | records/{id}, jobs/{id} |
| `payload_too_large`   | 413  | no        | no               | ingest, jobs/ingest |
| `queue_full`          | 429  | yes       | yes              | ingest |
| `write_pending`       | 504  | yes (same key) | yes         | ingest, agents/register |
| `query_timeout`       | 408  | yes       | no               | query  |
| `internal_error`      | 500  | yes       | no               | all    |
| `not_implemented`     | 501  | no        | no               | reserved |
| `ambiguous_commit_prefix` | 400 | no     | no               | query (symbol_at_commit) |
| `invalid_limit`       | 400  | no        | no               | query (agent_sessions_for_repo) |
| `runtime_permissions_unsafe` | 500 | no | no               | daemon startup |
| `token_rotated`       | 401  | yes (once) | no              | all (issue #70) |
| `shutdown_in_progress`| 503  | yes       | yes              | all    |
| `redaction_required`  | 422  | no        | no               | ingest (future) |
| `unresolved_evidence_target` | 422 | no  | no               | ingest, jobs/ingest |
| `missing_evidence_handle` | 422 | no    | no               | ingest, jobs/ingest |
| `patch_status_pinned` | 422 | no       | no               | ingest, jobs/ingest |
| `inline_payload_exceeds_ceiling` | 400 | no | no             | ingest, jobs/ingest |
| `acceptance_criterion_missing_verification` | 422 | no | no | ingest, jobs/ingest |
| `drift_prior_target_mismatch` | 422 | no | no | ingest, jobs/ingest |
| `drift_record_immutable` | 422 | no | no | ingest, jobs/ingest |
| `unknown_schema_version` | 422 | no | no | ingest, jobs/ingest, query/read |
| `insufficient_promotion_evidence` | 422 | no | no | ingest, jobs/ingest |
| `unapproved_durable_user_context` | 422 | no | no | ingest, jobs/ingest |

Adding a new code is additive. Renaming or removing a code requires `/v2/`.

Coordination: issue #14 adds `acceptance_criterion_missing_verification` for
project-domain `AcceptanceCriterion` writes. See
[`docs/schema/project-graph.md`](project-graph.md).

Coordination: issue #15 adds `semantic` domain writes,
`drift_prior_target_mismatch`, and `drift_record_immutable`. See
[`docs/schema/semantic-drift.md`](semantic-drift.md).

Coordination: issue #16 reserves `unknown_schema_version` for record-level
version compatibility. See [`docs/schema/schema-versioning.md`](schema-versioning.md).

Coordination: issue #18 reserves `runtime_permissions_unsafe` and
`token_rotated`. Runtime-dir discovery, stale-file detection, and the
`egregored.json` schema live in [`daemon-runtime.md`](daemon-runtime.md).
Coordination: issue #70 implements `token_rotated` for daemon access-token
rotation — see the retry contract below and
[`daemon-runtime.md`](daemon-runtime.md) § 8.

### 5.1 — `token_rotated` retry contract

`token_rotated` (HTTP 401) means the bearer the client sent was superseded by
a rotation past the documented cutover window (`ttl / 2`). The request was
rejected before executing any read or write, and the envelope carries no
token material — only the stable code, a retry-guidance message, and the
standard envelope fields.

Clients MUST handle it as exactly one re-read + one retry:

1. Re-read `egregored.json` through the normal discovery flow (staleness and
   liveness checks first — rotation never weakens them).
2. Retry the identical request once with the fresh token: same `request_id`,
   same idempotency key, same body.
3. Surface whatever the retry returns. Never attempt a third request.

`DaemonClient` implements this for its data-plane calls; the documented `eg`
workflow is `eg ingest --adapter daemon`. A second `token_rotated` means the
on-disk metadata does not belong to the live daemon generation — re-run
discovery or restart the daemon instead of looping.

Coordination: issue #19 reserves `insufficient_promotion_evidence` and
`unapproved_durable_user_context` for authorization-derived user-context writes.
See [`docs/schema/user-context.md`](user-context.md).

Coordination: issue #45 freezes the write-admission pressure contract carried by
`GET /v1/status` and the `queue_full` retry envelope. See
[§ 10 — Write-admission pressure](#10--write-admission-pressure).

---

## 6 — Idempotency contract

Scope: `(agent_id, route, idempotency_key)`.

- **Retention**: at least 24 hours after first commit. The daemon drops older
  receipts at startup and then once an hour. A write that has not committed
  keeps its receipt, however old.
- **Replay after retention**: is a new write, under any payload. Records the
  store already holds count as `unchanged`. If a record has changed since, the
  replay writes the submitted version again as the newest one, so do not retry
  a write that is more than 24 hours old without checking the store first.
- **Background jobs**: a job that completed or failed is dropped by the same
  sweep. `GET /v1/jobs/{job_id}` then answers `not_found`. A queued or running
  job is never dropped.
- **Replay, same payload**: returns the original `result` with HTTP 200.
- **Replay, different payload**: returns `idempotency_conflict` (HTTP 409).
- **Persistence**: state survives daemon restart via the `idempotency.*` files
  in the daemon runtime directory (`docs/schema/daemon-runtime.md`).
- **Health reporting**: `GET /v1/status` reports `"idempotency_store_size"` so
  operators can size retention.

---

## 7 — Read budgets

Every read (`POST /v1/query`) accepts an optional `payload.budget` object:

```json
"payload": {
  "budget": { "max_results": 1000, "timeout_ms": 3000 },
  "record_ids": ["..."]
}
```

Server-enforced defaults (when budget is omitted): `max_results = 5000`,
`timeout_ms = 5000`. Exceeding the timeout returns `query_timeout` (HTTP 408)
with `"partial_result": false`; no partial JSON is emitted.

Valid-time and transaction-time selectors are **reserved** (named, not yet
honored) and will be added additively in a future slice.  The selector grammar
is specified in [`docs/schema/temporal-selectors.md`](temporal-selectors.md).
Any request including `tx_as_of` or `tx_since` fields must receive a
`not_implemented` error response until the transaction-time axis is wired up.

---

## 8 — Route reference

### `GET /v1/health` — no auth required

```json
{
  "api_version": "v1",
  "status": "ok",
  "version": "<crate version>",
  "data_dir": "<canonical store path>"
}
```

### `GET /v1/status` — auth required

```json
{
  "api_version": "v1",
  "status": "running",
  "data_dir": "<canonical store path>",
  "jobs": <integer>,
  "agents": <integer>,
  "idempotency_store_size": <integer>,
  "jobs_by_state": {
    "queued": <integer>,
    "running": <integer>,
    "completed": <integer>,
    "failed": <integer>
  },
  "oldest_active_job": {
    "start_time_unix_ms": <integer>,
    "age_ms": <integer>
  },
  "error_counts": {
    "retryable_overload": <integer>,
    "timeout": <integer>,
    "auth": <integer>,
    "schema_validation": <integer>
  },
  "pressure": {
    "state": "idle",
    "alive": true,
    "queue_capacity": <integer>,
    "queue_depth": <integer>,
    "oldest_pending": { "start_time_unix_ms": <integer>, "age_ms": <integer> } or null,
    "total_rejections": <integer>,
    "saturation_transitions": <integer>,
    "last_saturated_at_unix_ms": <integer or null>,
    "last_recovered_at_unix_ms": <integer or null>,
    "recent_events": [ <PressureEvent...> ],
    "retry_after_ms": <integer, only present while saturated>
  },
  "write_stages": {
    "queue_wait":    { "count": <integer>, "last_ms": <integer>, "max_ms": <integer>, "total_ms": <integer> },
    "validate":      { ... },
    "receipt":       { ... },
    "ingest":        { ... },
    "index_persist": { ... }
  },
  "store_generation": <integer>,
  "code_search": { "state": "ready", "symbols": <integer>, "waiting": <integer> }
}
```

The `pressure` block is the machine-readable write-admission pressure contract.
It is the stable surface that clients and SDKs read; the `eg daemon status` CLI
renders the same data for humans but is not a contract. See
[§ 10 — Write-admission pressure](#10--write-admission-pressure).

The `jobs_by_state`, `oldest_active_job`, and `error_counts` blocks (issue #61)
are the operational-status surface. Their fields, canonicalization rules, and the
liveness-vs-operational distinction are documented for operators in
[`docs/cli/daemon-status.md`](../cli/daemon-status.md):

- `jobs_by_state` — job counts by the closed lifecycle set
  `{queued, running, completed, failed}`. A job's free-string status is
  canonicalized: `running`/`completed`/`failed` map to themselves, and every
  other value (the initial `queued`, plus any unknown/legacy string) maps to
  `queued`, so no job is dropped from the totals. The counts always sum to the
  scalar `jobs`.
- `oldest_active_job` — over active (queued or running) jobs, the earliest
  creation stamp: `start_time_unix_ms` and its `age_ms`
  (`now − start_time`, floored at 0). `null` when no job is active.
- `error_counts` — process-lifetime **monotonic** counters for four error
  classes: `retryable_overload` (`queue_full` write-admission rejections, #45),
  `timeout` (`query_timeout`), `auth` (`unauthorized`), and `schema_validation`
  (`unknown_schema_version`). Counters only ever increase; a status read never
  resets or mutates them.

- `write_stages` — where the time of a write goes, since this daemon started
  (issue #639). See [Write stages](#write-stages).

- `code_search` — how far the vectors of a daemon with `--embed` are, as the
  `coverage` of the `code_search` verb; `null` without the flag.
- `store_generation` — the writes the write worker has finished since this
  daemon started. It moves after each write is visible, failed writes
  included. A reader that sees the same value twice saw no write land in
  between, so records it read after the first are still current. A restarted
  daemon counts from zero again: pair the value with the `pid` and
  `started_at_unix_ms` of `egregored.json`. `eg serve` and `eg mcp` key their
  records cache on it (`docs/cli/serve.md`). A daemon that predates it omits
  the field.

Every field on this endpoint is a count, age, timestamp, or stable code — no
payload, record body, transcript, command output, or secret. All of it is safe
to paste into a bug report.

### `POST /v1/records/ingest` — synchronous write

`payload`: `{ "records": [ <GraphRecord...> ] }`

Optional payload fields:

- `dangling_citation_policy`: `"quarantine"` (default) or `"reject-batch"`.
- `persist_indexes`: `true` (default) asks for a persist of the store
  indexes. The write worker runs it after it answers the write: once the
  write queue has been quiet for 2 seconds, at least every 30 seconds while
  writes keep coming, and when the daemon stops. It runs none of these until
  more than one write in 40, or 20,000 writes, came since the last persist:
  over 960,000 records a persist takes 23 seconds, and the next write waits
  for it. The count of persisted writes is in `saved-indexes.seq` in the data
  directory, so a daemon that is killed often still persists in time. `false`
  asks for none and leaves it to a later write or
  `POST /v1/admin/checkpoint`, which persists at once. The WAL keeps the write durable either way; a persist only
  shortens the WAL replay of the next start. Before, the worker persisted
  inside every write that asked, under the store write lock: a persist
  rewrites every index, two seconds and more over 140,000 records, so every
  feed batch held readers and the next write that long. `eg ingest --adapter daemon`
  sends `false` on each batch and one checkpoint after the last, because a
  persist rewrites every index and a persist per batch makes a long ingest
  quadratic. The field is not part of the idempotency payload hash.
- `wait_ms`: how long the caller waits for the answer, in milliseconds.
  Default 25,000; the most the daemon waits is 595,000. When the wait ends
  first, the answer says what became of the write (issue #639):
  - `429 queue_full`: the worker had not started the write. The daemon gave
    it up and wrote nothing. Send the same request again.
  - `504 write_pending`: the worker is running the write, and it may still
    commit. Send the same request again, with the same `idempotency_key`,
    for its result.

  `DaemonClient` names 5 seconds less than its own socket timeout, so the
  answer always comes before the client gives up on the connection. Before,
  the daemon waited with no bound: the client saw a dropped read, and the
  write stayed in the queue with nobody waiting for it. A background job
  (`POST /v1/jobs/ingest`) has no waiting client and no bound.

Success result:

```json
{
  "attempted": 3,
  "succeeded": 3,
  "failed": 0,
  "failures": [],
  "record_ids": ["..."],
  "idempotent": false
}
```

### `GET /v1/records/{record_id}` — read-back

Success result: `{ "record": <GraphRecord or null> }`

### `GET /v1/semantic-index` — auth required

Says whether the store has a semantic vector index, without reading a
record. A client asks before it loads an embedding model: a load costs
seconds, and on a host with an empty model cache it downloads the model. A
store fed through `eg serve` has no vectors, so `semantic_search` on it
always ends in `missing_semantic_index`. `eg serve`'s `search_code` tool
asks first, and then sends the question to the `code_search` verb, which a
daemon started with `--embed` answers from its own vectors.

- No index: `422` with the `missing_semantic_index` error, the same error
  `semantic_search` answers for that store.
- An index: `200`, `{"ok":true,"result":{"state":"loaded","dimensions":384}}`.
- An index on disk that did not load: `200`, `state: "unreadable"`. Its
  refusal names the identity of the query model, so only `semantic_search`
  answers it.

A build without the `embeddings` feature answers `404 not_found`, as does a
daemon that predates the route. A client then calls `semantic_search`, which
decides.

### `POST /v1/query`

Verb-dispatched query surface. Full spec: [`docs/schema/daemon-query.md`](daemon-query.md).

Top-level fields: `request_id`, `agent_id` (optional), `verb` (required),
`params` (verb-specific), `as_of` (optional bi-temporal selector), `budget`
(optional read limits).

Success result:

```json
{
  "verb":     "<verb>",
  "snapshot": "<RFC 3339>",
  "records":  [ /* verb-specific objects */ ],
  "page":     { "cursor": null, "has_more": false, "returned": N }
}
```

Verb set: `get_records`, `symbol_by_name`, `symbol_at_commit`, `file_defines`,
`drift_top_n`, `semantic_search`, `observations_for_symbol`,
`criteria_for_task`, `blast_radius`, `symbol_context`, `task_evidence`,
`failure_history`, `inspect_store`, `symbol_at`, `hot_paths`,
`browse_nodes`, `node_neighbors`,
`freshness_basis`, `agent_sessions_for_repo` (issue #112; see
[`daemon-query.md`](daemon-query.md) for the full verb table); reserved:
`drift`. Clients should derive the verb set at runtime from
`GET /v1/capabilities` rather than hard-coding this list.

### `GET /v1/capabilities` — auth required

Discovery endpoint (issue #166). Reports the daemon's live query surface and
the record schema versions it accepts, so integration bridges (MCP/SDK) can
negotiate features at startup with zero `not_implemented` round-trips. Flat
JSON, no `ok`/`result` envelope (same shape as the observability endpoints):

```json
{
  "api_version": "v1",
  "daemon_query_schema_version": 1,
  "verbs": [
    { "name": "agent_sessions_for_repo", "status": "implemented" },
    { "name": "drift", "status": "reserved" }
  ],
  "accepted_record_tuples": [
    { "domain": "codegraph", "kind": "*", "schema_version": 12 }
  ]
}
```

- `verbs` lists every verb in the dispatch registry, sorted by name, each
  with an explicit `implemented` or `reserved` status. The set reported
  `implemented` is exactly the set of verbs that do not return
  `not_implemented` under live dispatch (proven by the manifest-vs-dispatch
  cross-check test).
- `accepted_record_tuples` lists every `(domain, kind, schema_version)`
  tuple the daemon accepts on ingest/read. `kind` is the `"*"` wildcard: the
  gate checks domain + schema_version only, never the record kind. A client
  whose tuple's domain + schema_version is absent from this list would get
  `unknown_schema_version`, and can detect that before sending records.

Full field contract: [`docs/schema/daemon-query.md`](daemon-query.md) §10.

### `POST /v1/agents/register`

Top-level fields: `request_id`, `agent_id`, `session_id`, `agent_kind`,
`project_scope`, `created_at` (RFC 3339, required — used as the registration
timestamp; must be identical across retries for the same `(agent_id, session_id)`
pair so that registration records hash-stabilise and hit the idempotency cache).
Success result:

```json
{ "status": "registered", "record_ids": ["..."], "node_kinds": ["Agent", "AgentSession"] }
```

### `POST /v1/agents/heartbeat`

Top-level fields: `request_id`, `agent_id`, `session_id`.
Success result: `{ "status": "ok" }`

`agents` in `GET /v1/status` counts the sessions that registered with this
daemon run. The hourly sweep (section 6) drops a session from that count once it
has sent no registration or heartbeat for 24 hours. A later heartbeat does not
bring it back; a new registration does. The `Agent` and `AgentSession` records in
the store stay.

### `POST /v1/jobs/ingest` — async write (returns 202)

Same envelope as `/v1/records/ingest`. Success result (202 Accepted):

```json
{ "job_id": "...", "status": "queued" }
```

### `GET /v1/jobs/{job_id}`

Success result: `{ "job_id": "...", "status": "...", "report": <IngestReport or null>, "events": ["..."] }`

### `GET /v1/jobs/{job_id}/events`

Success result: `{ "job_id": "...", "events": ["..."] }`

### `POST /v1/admin/checkpoint` — force index flush

Success result: `{ "status": "checkpointed" }`

### `POST /v1/admin/shutdown` — graceful shutdown

Success result: `{ "status": "stopping" }`

---

## 9 — Worked example: `POST /v1/records/ingest`

### Success

```http
POST /v1/records/ingest HTTP/1.1
Authorization: Bearer <token>
Content-Type: application/json

{
  "request_id": "req-abc123",
  "agent_id":   "codex-agent-1",
  "session_id": "session-42",
  "idempotency_key": "scan-2026-05-18-001",
  "domain":     "codegraph",
  "created_at": "2026-05-18T10:00:00Z",
  "payload": {
    "records": [
      {
        "record_type": "node",
        "id": "codegraph:v1:abc",
        "schema_version": 1,
        "kind": "File",
        "repo_relative_path": "src/lib.rs",
        "summary": "Library root"
      }
    ]
  }
}
```

```json
HTTP/1.1 200 OK

{
  "ok": true,
  "request_id": "req-abc123",
  "result": {
    "attempted": 1,
    "succeeded": 1,
    "failed": 0,
    "failures": [],
    "record_ids": ["codegraph:v1:abc"],
    "idempotent": false
  }
}
```

### Idempotent replay (same `idempotency_key`, same payload)

```json
HTTP/1.1 200 OK

{
  "ok": true,
  "request_id": "req-abc124",
  "result": {
    "attempted": 1,
    "succeeded": 1,
    "failed": 0,
    "failures": [],
    "record_ids": ["codegraph:v1:abc"],
    "idempotent": true
  }
}
```

### Missing field

```json
HTTP/1.1 400 Bad Request

{
  "ok": false,
  "request_id": "req-abc125",
  "error": {
    "code": "missing_field",
    "message": "required field is missing: idempotency_key",
    "field": "idempotency_key"
  }
}
```

### Queue full

```json
HTTP/1.1 429 Too Many Requests

{
  "ok": false,
  "request_id": "req-abc126",
  "error": {
    "code": "queue_full",
    "message": "write queue is full",
    "retry_after_ms": 500
  }
}
```

Every `queue_full` rejection echoes the caller's `request_id`, carries a
positive `retry_after_ms`, and never echoes graph records, command output,
secrets, or any other submitted payload text. The message is one of two fixed
strings: the queue was full, or the write waited too long in it. The caller
does the same for both.

---

## 10 — Write-admission pressure

The daemon is the single owner of a local store, so when several agents write
at once a transiently overloaded daemon must be distinguishable from a broken
one. `GET /v1/status` exposes a bounded, redacted `pressure` block for this.

### What a write costs the worker

The one write worker takes each write in turn, so the time it spends on a
write is the time the next one waits. On a store of 143,000 records a write
of 7 records took 4.5 seconds, and nearly all of it read the whole store:
semantic validation read it for every write, each evidence link read it
again, the shared-store check read back every node twice to find the
`Repository` nodes, and the write then persisted every index. A slow feed
batch made the queue fill (`queue_full`). Now:

- Semantic validation reads the store only for a batch with a semantic
  drift node.
- An evidence link that names its target by `target_record_id` reads the
  stored versions of that target and the commits, once for the whole batch.
  On a store with 400 commits of history a claim about one symbol decodes 822
  records instead of 117,520 (`docs/perf/claim-write-baselines.md`).
- A retraction, a link by path, span and commit, and a store in which two
  repositories share a commit still need every record. They check against one
  shared read, the snapshot that readers use while no write lands
  (`StoreSnapshots` in `src/daemon/snapshots.rs`).
- The shared-store check finds the `Repository` nodes through the label
  index of `AletheiaDB`, and edges outside the codegraph domain through the
  adapter's edge index.
- A write compares an edge with the stored edges of the same record ID only,
  which the adapter's edge index names. It reads no other edge of the store.
- The index persist is deferred (`persist_indexes` above).

The same write took 0.4 seconds after that. `GET /v1/records` and the query verbs
read the store through the same snapshot, so the store lock is held for a
full read at most once between two writes.

### Write stages

`write_stages` in `GET /v1/status` times each stage of the write path. Each
stage carries `count`, `last_ms`, `max_ms` and `total_ms`, since the daemon
started. A stage that fails counts too.

| Stage | What it covers |
|-------|----------------|
| `queue_wait` | From admission until the worker takes the write. |
| `validate` | The checks before the write, and the edges made from evidence links. |
| `receipt` | Writing the idempotency receipts: once before the write and once after. |
| `ingest` | Writing the records, with the wait for the store lock. |
| `index_persist` | Persisting the store indexes: after the answer, on a checkpoint, and at stop. |

Average milliseconds per write of 20 new records, release build, before and
after the receipts became a journal (`docs/schema/daemon-runtime.md`,
section 2):

| Records in the store | `validate` | `receipt` before | `receipt` after | `ingest` | one `index_persist` |
|---:|---:|---:|---:|---:|---:|
| 200 | 0.1 | 6.7 | 1.5 | 4.5 | 6 |
| 30,600 | 2.3 | 28.5 | 2.4 | 7.0 | 398 |
| 101,200 | 5.7 | 125.3 | 1.8 | 7.1 | 1,243 |

With the persist deferred, the receipts were what still grew: the daemon
rewrote the receipt of every earlier write, twice for each new one. The
persist still grows with the store, but it runs after the answer, once for a
burst of writes, and only holds up a write that arrives while it runs.

### Connections

The daemon serves at most `write_queue_capacity` + 64 connections at once,
each on its own thread. A waiting write keeps its connection, so even a full
queue leaves 64 for reads and `GET /v1/health`. At the cap the daemon takes
no new connection: the next one waits in the listen backlog, where it holds
no thread and no request body.

### Pressure states

| `state`     | Meaning | Operator action |
|-------------|---------|-----------------|
| `idle`      | No writes queued or in flight. | None. |
| `busy`      | Writes are queued or in flight; the queue is admitting them. | None; the daemon is healthy. |
| `saturated` | The bounded write queue rejected at least one write and is shedding load via `queue_full`. | Back off and retry per `retry_after_ms`; the daemon is **alive**, not failed. |

Saturation is *sticky*: it is raised on the first `queue_full` rejection and
cleared only once the backlog drains to the recovery watermark. A status sample
taken any time after a rejection classifies the daemon as `saturated` until it
actually recovers, so a saturated daemon never looks idle.

### Pressure fields

- `state` — one of `idle`, `busy`, `saturated`.
- `alive` — always `true`; pressure is backpressure, never a liveness signal.
- `queue_capacity` — the bounded write-queue capacity.
- `queue_depth` — writes currently admitted but not yet completed.
- `oldest_pending` — when the oldest of those writes was admitted, and its
  age. `null` when none is pending. An age that climbs while `queue_depth`
  stays above zero means one write is slow or stuck.
- `total_rejections` — monotonic count of `queue_full` rejections, a write
  given up in the queue included.
- `saturation_transitions` — count of distinct entries into saturation.
- `last_saturated_at_unix_ms` / `last_recovered_at_unix_ms` — transition
  timestamps, or `null` if the transition has not occurred.
- `recent_events` — a bounded ring buffer (most recent first-in-first-out) of
  pressure-transition diagnostics. Each `PressureEvent` is:

  ```json
  {
    "at_unix_ms": 1748649600000,
    "transition": "entered_saturation",
    "operation": "records/ingest",
    "code": "queue_full",
    "request_id": "req-abc126"
  }
  ```

  `transition` is `entered_saturation` or `exited_saturation`. Events carry only
  bounded metadata — never payload bodies, graph records, command output, or
  secrets. The `request_id` is the caller's correlation id truncated to a
  bounded length for the diagnostic copy (the full id is still echoed in the
  `queue_full` error envelope). The same event is also emitted as a one-line
  structured `stderr` log (`"egregore_event": "daemon_pressure"`) for operators
  tailing daemon output.

- `retry_after_ms` — present only while `state` is `saturated`; the minimum
  back-off before retrying, matching the `queue_full` error field.

### How an agent should respond to `queue_full`

1. **Wait at least `retry_after_ms`** before retrying. The value is positive on
   every rejection.
2. **Retry with the same `idempotency_key`** when the write is otherwise
   unchanged. Idempotency semantics are unchanged by pressure: a replayed write
   returns the original result, and a different payload under the same key still
   returns `idempotency_conflict`.
3. **Do not bypass the daemon with direct embedded writes.** The daemon is the
   single owner of the store (ADR 0003); falling back to embedded writes under
   load reintroduces the contention the daemon exists to remove. Embedded
   fallback rules are unchanged — fall back only when the daemon is *absent*,
   not when it is `saturated`.

Egregore's own client (`DaemonClient`, behind `eg ingest --adapter daemon`,
the `eg serve` feeds and the MCP write tools) does this itself: on
`queue_full` it waits `retry_after_ms`, doubling each time up to 5 seconds,
and sends the same request again, until 30 seconds have passed
(`QUEUE_FULL_RETRY_BUDGET`). Only then does the busy answer reach its
caller. `shutdown_in_progress` comes back at once.

A `saturated` daemon that keeps returning `queue_full` with `alive: true` is
healthy and backpressuring; escalate to operator inspection only if status
calls themselves fail or the daemon stops responding.
