# `eg ingest`

Ingest a graph JSONL (from `eg scan` / `eg scan-history`) into a sink with
read-back verification.

```powershell
eg ingest graph.jsonl --adapter dry-run
eg ingest graph.jsonl --adapter embedded --data-dir .egregore
eg ingest graph.jsonl --adapter daemon --data-dir .egregore --idempotency-key <key>
```

`--adapter` selects the destination: `dry-run` (verify only, no store),
`embedded` (open the local `AletheiaDB` store directly), or `daemon` (route
through a running daemon). Concurrency rules for the embedded/daemon writers are
in [`embedded-concurrency.md`](embedded-concurrency.md).

## Bulk write path (batched transactions)

For `--adapter embedded`, records are committed in **multi-record
transactions** by default — the JSONL analog of `AletheiaDB`'s bulk CSV
import path (`nodes_from_csv` / `edges_from_csv`, which commit
`batch_size`-row chunks through a single `db.write`). The embedded sink
classifies each record against shared snapshots (one active-tombstone set
per chunk; one edge index per ingest, maintained as chunks commit) instead
of paying one transaction commit per record plus — for edges — one full
store scan per record. A chunk whose transaction fails is redone through
the per-record path, and a record that fails inside a chunk fails alone
with the same message it would have produced per-record. An edge whose
endpoint resolution could depend on a node write pending in the same
chunk (a temporal edge, or an edge to a node being rewritten) is likewise
routed through the per-record path at its exact stream position, after
the pending writes commit. A stable ID that occurs more than once in one
ingest also takes the per-record path, EXCEPT when every occurrence is a
temporal observation at a distinct commit — the shape `eg scan-history`
emits for most of its records — because those observations are classified
and resolved per commit and cannot affect one another. The ingest report and
the resulting store are identical either way; only the cost changes. Measured on this repo's
dogfood corpora (debug build, 2026-10-28): the 14,613-record hipp graph
ingests in 10.1 s instead of 720.5 s through `--no-bulk` with the same
binary (856 s with the previous release binary), and a 1,805-record
LintSuppression-heavy slice in 3.4 s instead of 64.0 s — with
byte-identical `eg export` dumps from the two paths' stores. For
`scan-history` graphs, batching distinct-commit observations cut write
transactions per record from 0.81 to 0.025 (itoa, 50 commits, 11,792 records:
108 s to 3.8 s), with byte-identical exports; see
[`docs/perf/ingest-baselines.md`](../perf/ingest-baselines.md).

- `--bulk-batch-size <N>` sets the records committed per transaction
  (default 1000, matching `AletheiaDB`'s importer default).
- `--no-bulk` restores the historical one-transaction-per-record path.

The daemon adapter routes through the daemon's own ingest handler, which
uses the same sink machinery server-side; the flags themselves apply to
the embedded adapter only. `--embed` ingests use the bulk path too: the
prepared node write carries the record's embedding vector exactly as the
per-record write does, and matched-node embedding backfill runs in both
paths.

## The daemon adapter sends each record domain on its own (issue #559)

The daemon checks every record of an ingest request against the one domain
the request names (`codegraph`, `verification`, `artifact`, `project`,
`semantic`, `log`, `agent_memory`, `user_context`). `eg ingest --adapter
daemon` therefore splits its graph by the prefix of each record ID and sends
one request per domain. Before issue #559 it sent every record as
`codegraph`, so the daemon refused all output of `eg write …`, `eg
scan-logs`, and the importers, and any mixed `eg export` dump.

- **Send order.** `codegraph`; then the `Agent` and `AgentSession` nodes
  of agent memory (domain `agent_memory`, key name `agent_sessions`),
  because a `PatchArtifact` names its producer session (their edges go
  with the rest of agent memory, since an importer's `SESSION_OF` edge
  starts at an `AgentRun`);
  then `verification`, `artifact`, `project`, `semantic`, `log`; then the
  rest of `agent_memory`; then `user_context`. Agent memory cites the code
  graph, verification evidence, and artifacts, so it goes after them: an
  observation that cites a record of the same file finds its target already
  written, wherever the two lines sit in the file. File order is kept
  within a group. `eg write artifact` output (session plus artifact) goes
  through as one file.
- **Idempotency keys.** A graph of one domain is sent under the key of the
  ingest unchanged, so a daemon receipt from before this change still
  answers its retry. A graph of several domains sends each request under
  `<key>:<group>`, for example `k1:agent_sessions` and `k1:artifact`. A
  graph with any record outside the code graph never takes the batched
  path (below): some domains check fields that name another record of the
  same request (a project `Task` and its `ExternalLink`), which a batch
  boundary could split, so it goes whole, one request per domain. A retry with the same key replays every
  request and reports `idempotent: true` only when every one was a replay.
- **An unknown domain.** A record whose ID names none of these domains is
  refused before anything is sent, with
  `record '<id>' has an ID that names no domain the daemon ingests` (the ID
  control-sanitized and capped at 200 characters), exit 1.
- **A refused record.** The domain whose request has a refused record ends
  the ingest. Each refused record is printed, then one line
  `not sent: <n> <domain> records, after a refused record` for each domain
  after it, and the ingest exits 1. The domains before it stay written; a
  retry with the same key replays them. A request the daemon refuses whole
  (HTTP error) fails with `daemon ingest of <domain> records failed;
  already written: <domains>`.
- **Edges the daemon makes itself (issue #578).** Every record of the file
  is sent. The importers write the `EXTERNAL_HANDLE`, `OWNED_BY_TASK` and
  `CLOSES_ACCEPTANCE_CRITERION` edges for an embedded store, and an `eg
  export` dump carries the evidence and user-context edges next to the
  nodes they come from. The daemon makes those same edges from node fields.
  A submitted edge with the ID of an edge the daemon makes in the same
  request is a restatement when the two agree on every field but `summary`
  and `producer` (label, endpoints, schema version, confidence, temporal
  metadata): the daemon writes the submitted edge, drops its own copy,
  and counts the edge once. Writing the submitted edge keeps the pending
  idempotency receipt (which holds the submitted records) equal to the
  store, so restart recovery and offline receipt repair find it durable. A submitted record that reuses such an ID for anything else is a
  conflict, `synthesized edge ID '<id>' conflicts with a submitted record
  that is not the same edge`, and the whole request is refused (exit 1).
  So importer output and `eg export` dumps go through the daemon whole, and
  an edge no node field makes (a criterion's `EXTERNAL_HANDLE`) is kept.

The summary adds up the counts of every request.

## Chunked ingest: the graph streams from disk (issue #519)

An embedded ingest without `--embed` no longer reads the whole graph into
memory before writing. A first streaming pass validates every line (the same
parse errors and line numbers as before) and runs the capacity preflight; the
records then go to the store in 20,000-record chunks, read from the file in
three filtered passes (nodes, then edges, then tombstones) so the write order
is exactly the whole-batch order. The ingest's own working set is one chunk
instead of the file text plus every parsed record; the embedded store itself
still grows with what it holds. Measured on a 2-commit `scan-history` graph of
Egregore's own repository (1.08M records, 1.2 GB of JSONL, debug build, 15 GB
container): the chunked ingest finished at an 8.8 GB peak, while the
whole-batch ingest of the same records was OOM-killed at 13.6 GB.

Within the nodes, and within the edges, records are written by ID, with the file
order kept for one ID. One case differs (issue #713): when an ID has both
commit-stamped versions and working-tree versions, as in the `eg export` of a
store with Git history, a working-tree version that follows the commit versions
in the file is written after every commit-stamped record of the graph, and one
that precedes them before every one. A store reads its commits as blocks, so in
plain ID order a restored store would take a commit for newer than the edit that
replaced it. Such a graph takes up to one more pass per extra group, and goes to
a daemon whole.

The result is the same store and the same summary as a whole-batch ingest
(pinned by `tests/integration/ingest_chunked.rs` and the unit tests in
`src/adapters/chunked.rs`). Two kinds of graph keep the whole-batch path,
which stays correct for them:

- a graph whose records are not in ID order within each record type (every
  `eg` writer emits canonical order, so this means a hand-edited or
  concatenated file), or one with a working-tree version between two commit
  versions of one ID;
- a graph that carries checked cross-domain evidence citations, because the
  dangling-citation check below resolves them against the entire batch.

`--embed` and the dry-run adapter also keep the whole-batch path: embedding
generation needs every record at once. The price of streaming is time: the
file is parsed once per pass.

### The daemon adapter sends bounded batches

`eg ingest --adapter daemon` streams an eligible graph the same way. It sends
the records in the same three passes, as daemon requests of at most 20,000
records and about 8 MiB of JSONL each, so no request passes the daemon's
32 MiB request limit (issue #513) and the client holds one batch at a time.
All records of one ID go in the same batch, because the daemon checks
duplicate IDs within a request. So a batch can pass its bound only by the
records of its last ID.

### A graph that repeats a record ID

A graph scanned before issue #623 was fixed can hold two records under one ID:
the same `use` in two functions of one file, or one module declared under two
`cfg` gates. A current scan gives each its own ID ([ADR
0019](../adr/0019-repeated-import-and-module-identity.md)); older graphs still
ingest. The daemon refuses a request that
holds one recovery key twice (HTTP 409 `idempotency_conflict`, "ingest
payload has duplicate record IDs that are not idempotently recoverable").
The recovery key is the ID of a node or a tombstone, the ID and commit of a
temporal node, and the ID, commit and content of an edge.

So the client splits each code-graph request, whole or batched, in which a
key repeats into parts, with keys `<request key>:part:<n>` from 0. A request
with no repeat goes as before, under its own key. The parts write what the
embedded ingest writes, in the same order for each ID, so the last record of
an ID stands:

- a record whose key is already in the current part of its ID starts the
  next part of that ID;
- the records of different IDs share the parts;
- each class starts in the last part of the class before it: every edge goes
  after the last write of every node, because a node write makes a new
  physical node and an edge binds to the endpoints that exist when it is
  written; every tombstone goes after the last node and edge write.

The other domains keep the refusal: two records of one ID there are a
conflict, not two writes of one fact.

A graph that fits one request (20,000 records and 8 MiB) still goes whole
under the key of the ingest, so a daemon receipt of an earlier whole ingest
still answers its retry. A larger graph is batched as follows.

The `Repository` nodes of the graph go first, in their own request, so the
daemon checks the repository identity (the local-path guard) before it writes
any other record of the graph. A graph with a tombstone goes in one request,
because the daemon allows an identity migration only when the tombstone of
the old `Repository` comes in the same request as the new one.

Each batch carries its own idempotency key, `<key>:batch:<n>` from 0. No
batch reuses the key of the ingest itself, so a daemon that kept a receipt of
a whole ingest under that key does not refuse a smaller payload as a reused
key. A retry of the whole ingest with the same key is answered from the
daemon's idempotency record of each batch, and reports `idempotent: true`
only when every batch was a replay. A refused batch ends the ingest with
`daemon ingest batch <n> failed`; the batches before it stay written, and a
retry with the same key replays them.
The summary adds up the counts of every batch. Each batch asks the daemon
to defer its index persist, and the ingest asks for one checkpoint after
the last batch, so the cost of a batch does not grow with every index of
the store. A batch waits up to 600 s for its answer. An ineligible graph
(above) still goes in one request.

## History as versions (`--history-versions`)

```bash
eg scan-history . --out history.jsonl
eg ingest history.jsonl --adapter embedded --data-dir .egregore --history-versions
```

By default each change of a code record is stored as a new node or edge. With
`--history-versions` a record has one node or edge per branch, and each change
is an AletheiaDB version of it, valid from the commit that made it
([ADR 0025](../adr/0025-history-as-versions.md)). Every lane gives the same
answers. The store takes less memory and disk where records change often.

- Opt-in, for `--adapter embedded` and a store that holds no history yet. The
  store then keeps this layout: later ingests and `eg refresh` go on the same
  way without the flag. Do not write to it with an `eg` from before this flag:
  that release does not know the layout.
- The input is a `scan-history` graph. Other records in the file, and other
  graphs, are written as usual.
- The report has two more lines: `history_commits` (the commits that the store
  did not hold) and `history_versions` (the versions written for them).
- A cut-off ingest is repaired by the same command: commits that were written
  whole stay, and the others are written again.
- Refused with `history_versions_refused` (exit 1): a store that holds the
  history as copies; records of a commit without a delta marker; a commit that
  continues from one that the store does not hold; known commits that the
  graph reads otherwise, because another extractor, another `[scan]` scope or
  another walk (`--first-parent`) wrote it; a store after `eg forget-repo`; `--embed` with a
  history graph. To search by meaning, embed the `eg scan` graph of the tree, as
  `eg init` does.
- `eg ingest --adapter daemon` can not add commits to such a store.

## Sidecar index auto-build (issue #447)

After a successful ingest — every adapter, `dry-run` included — `eg ingest`
(re)builds the sidecar index `<graph>.idx` for its **input graph**, so
targeted `eg query … --graph` lanes seek instead of cold-scanning the whole
JSONL (see [`index.md`](index.md)). This covers graphs produced elsewhere
or whose sidecar went stale. It is distinct from the embedded store's own
indexes, which ingest persists via `persist_indexes`. The build is
best-effort: a failure prints a one-line warning on stderr and never fails
an ingest whose writes already succeeded. Pass `--no-index` to skip it.

## `--embed` and the vector-index model identity (issue #104)

`--embed` (embedded adapter only) generates dense embeddings and enables the
store's queryable vector index. It also writes **one extra record**: a
semantic-domain `EmbeddingModel` node recording the identity of the model that
produced the index (provider, name, version, dimension, content hash). That
record is what lets `eg query semantic` prove the query embedder shares the
index's vector space instead of silently ranking across incompatible ones — two
different models can share a dimension, so a dimension check alone is not enough.

Because the record ID is derived from the identity tuple, re-running the same
`--embed` ingest is idempotent (one record), while embedding the same store with
a *different* model leaves a second record and makes the mixed vector space
detectable at query time rather than silently ranked. The identity therefore adds
`+1` to `attempted`/`succeeded` counts on an `--embed` ingest.

Read the identity back with `eg inspect --data-dir <DIR>`; the full contract and
the re-ingest workflow are in
[`semantic-index-identity.md`](semantic-index-identity.md).

## Re-ingest convergence: an unchanged source is a no-op (issue #130)

Record IDs are stable content hashes (blake3, issue #12), so re-ingesting the
same `graph.jsonl` bytes addresses the same records. Before writing, the
embedded sink compares each record byte-for-byte against the stored state
(`ExpectedRecordState::Matched`); a record that matches is **skipped** — no
duplicate physical version is written, no transaction-time history inflates the
census, and every code-graph node/edge identity keeps resolving to exactly one
current record. The one exception is deliberate: a byte-identical re-emit of a
record whose stable ID is *actively tombstoned* writes a fresh version so the
newer write supersedes the tombstone and the record is revived (issues #231,
#333); tombstones themselves are likewise re-issued only once they go stale.

Every ingest therefore reports an explicit upsert summary:

```powershell
eg ingest graph.jsonl --adapter embedded --data-dir .egregore
# attempted: 1234
# inserted: 1234
# unchanged: 0
# succeeded: 1234
# failed: 0
```

- `inserted` — records newly written (or superseding a prior version).
- `unchanged` — records skipped because the store already held
  byte-identical state.
- `succeeded` — the `inserted + unchanged` total, kept for back-compat.

Re-ingesting the identical graph converges to a visible no-op:

```powershell
eg ingest graph.jsonl --adapter embedded --data-dir .egregore
# attempted: 1234
# inserted: 0
# unchanged: 1234
# succeeded: 1234
# failed: 0
```

`inserted: 0` / `unchanged: N` is the convergence signal — it replaces what
used to look like silent `+N` growth (`succeeded: N` on every run gave no way
to tell a fresh ingest from a no-op). The daemon adapter reports the same
breakdown in its response (`inserted` / `unchanged` alongside `idempotent`).

After a no-op re-ingest, `eg inspect --data-dir <DIR>` produces a
byte-identical census (records, nodes, edges, tombstones), and
`eg query symbol <NAME>` / `eg query file <PATH>` return the same id set with
the same count as after the first ingest — no duplicate current nodes or
edges. Net new *current* (queryable) logical records added by a no-op
re-ingest is 0. This holds for structural-only stores and for `--embed`
stores alike, and for `eg import-traj` artifacts: the importer derives stable
IDs from the trajectory bytes, so ingesting the same trajectory twice does
not duplicate `AgentSession` / `AgentRun` / `Observation` / `Failure` records.

**A rescan converges too (issue #553).** Two `eg scan` runs over the same
tree never produce the same bytes. Each run stamps `producer.producer_started_at`,
and stamps every current-tree node's `valid_time` with the scan's wall-clock
instant (`valid_time_source: "inferred_from_transaction_time"`). The sink
compares records in their *convergence form* (`GraphRecord::convergence_form`),
which clears both stamps. An inferred `valid_time` is cleared only when it is
inferred, so it only ever matches another inferred stamp; a committer-date
(`scan-history`) or agent-set `valid_time` is compared exactly. Ingesting a
fresh scan of an unchanged tree therefore inserts only the records whose
content really moves with each scan: the `Repository` node (source snapshot
`scanned_at`) and the `ScanCoverage` node (coverage generation). An unchanged
node keeps its stored version, and its `valid_time` stays the time it was
first recorded. `eg refresh` takes the same path (see
[`refresh.md`](refresh.md)).

A project node's `transaction_time` is the instant of its import, so the
convergence form clears it as well (issue #639). A file that holds several
revisions of one task still writes them all again: each is compared with the
current version, which is the last revision.

Out of scope: incremental refresh from working-tree *edits* (issue #98) and
daemon request-level idempotency keys (already in `src/daemon.rs`) are
separate mechanisms with their own contracts.

## Capacity preflight and fatal capacity classification (issue #439)

`AletheiaDB` bounds its **process-global string interner** — a DoS-protection
limit on a monotonic/append-only structure. At write time only node/edge labels
and property *keys* are interned, so tens of thousands of records write without
complaint. At index-**persist** time the serializer interns every per-record
property *value* string (record id, path, name, summary, signature, doc,
boxed-payload JSON, ...). The interner, not the record count, is therefore the
binding limit on how large a graph one embedded store can hold.

Since the `AletheiaDB` 0.2.0 upgrade the cap is **10 000 000** entries. Egregore
sets it **explicitly** on every embedded store open via
`PersistenceConfig.max_interned_strings`, from the same
`adapters::preflight::MAX_INTERNED_STRINGS` constant that bounds the preflight
estimate below — so the number Egregore refuses at and the number the store
enforces are the same by construction, and an upstream default change cannot
silently desync them. (Since 0.6.0 upstream has no default cap, so this bound is
Egregore's own.) The interner is process-global and read once at open, so
this is a per-**process** budget shared by every store the process opens, not a
per-store one. Roughly 100 bytes of resident memory per interned string (~1 GB
at the cap).

**What this changed.** On `AletheiaDB` 0.1.1 the cap was a hardcoded
`MAX_STRING_COUNT` of **100 000**, overridable only by an environment variable,
and an overflow made the store's background persistence thread hot-loop on
`CapacityExceeded` forever — the observed "ingest hangs" symptom, and the reason
a pre-open refusal was the only safe defense. 0.2.0 raised the cap 100× *and*
removed that retry loop. Graphs in the 100 000–10 000 000 band that 0.1.1
refused outright now ingest normally, with no `--force`.

### Preflight refusal

The preflight is retained, but it is no longer load-bearing against a hang: it
is now an early, well-diagnosed refusal in place of a long write that would fail
at persist time.

For `--adapter embedded`, before the store is opened, `eg ingest` estimates the
distinct value strings the graph would intern and **refuses fast** when that
estimate reaches the cap — so a doomed writer is never spawned. The estimate is
a deterministic count over the graph's string-bearing property values plus one
per-record store-side sequence string; integer properties (spans,
`schema_version`) are not counted because they are never interned as strings.

On refusal, `eg ingest` prints a machine-readable envelope on stdout, a
one-line human summary on stderr, and exits with code **2**:

```json
{"ok":false,"error":{"code":"ingest_capacity_exceeded","estimated_distinct_strings":12345678,"limit":10000000,"record_count":4100000,"message":"...","workaround":"...","data_dir":".egregore"}}
```

### Runtime refusal (fatal backstop)

If a capacity overflow instead surfaces during the write or the synchronous
`persist_indexes` (for example against a store that was already partway to the
cap before this ingest), that error is classified as the fatal
`CapacityExceeded` class — never a generic per-record failure — and the same
envelope is printed with `records_written` (how far the ingest got) in place of
`estimated_distinct_strings`, again exiting with code **2**.

### `--force`

`--force` bypasses the **preflight estimate** only. It does not make a real
capacity overflow non-fatal: a genuine interner overflow during write/persist
still classifies as fatal and exits 2 even under `--force`. Use `--force` for
the rare false refusal (see the pre-existing-store gap below).

### Known gap: pre-existing store contents

The preflight is a **graph-only** estimate. It does not account for strings
already interned in a store this graph is being appended to, so a store already
near the cap can still overflow on a graph the preflight passes. That gap is on
the safe side — the preflight refuses eagerly on what it can see, the runtime
`CapacityExceeded` classification is the backstop for the pre-existing-store
case, and `--force` is the escape hatch for a false refusal.

### Workarounds

- Split the graph into smaller per-crate / per-subsystem ingests.
- Query the JSONL directly with the `--graph` query path, which needs no
  embedded store at all.

## Dangling cross-domain evidence citations (issue #241)

At ingest — dry-run, embedded, and daemon adapters — every cross-domain
evidence citation (`OBSERVES`, `VALIDATED_BY`, and the other
agent/verification→target edges in the closed evidence vocabulary shared with
the `evidence-link-audit`) is resolved against the union of the destination
store and the batch itself, order-independently: a forward reference to a
target defined later in the same batch resolves. A citation whose target
resolves to nothing (never existed, or only a tombstone — tombstones are
non-resolving, so ingest and the audit agree on what "dangling" means) never
enters the store as a live, backed claim.

`--dangling-citation-policy` selects what happens to the citing record:

- `quarantine` (default): the citing record is skipped with a machine-readable
  diagnostic and the rest of the batch ingests. Quarantine cascades: a record
  citing a quarantined record is itself quarantined, so no dangling edge can
  enter through a chain of in-batch citations. The default never corrupts an
  otherwise-valid batch.
- `reject-batch`: the whole batch fails and nothing is written.

The diagnostic is JSON under the stable code `dangling_evidence_citation` and
names exactly the `(citing_record_id, target_record_id, relation,
target_domain)` tuple — it never echoes observation text or payload values:

```json
{"code":"dangling_evidence_citation","citing_record_id":"agent_memory:v1:obs1","target_record_id":"codegraph:v1:ghost","relation":"OBSERVES","target_domain":"codegraph"}
```

For `--adapter daemon` the flag is forwarded to the daemon in the ingest
request (`dangling_citation_policy` payload field; unknown values are a 400).
The offline `eg write` step is unchanged: it cannot see the store, so
enforcement lives at the ingest boundary, which can see both batch and store.

## Inline evidence links become traversal edges (issue #550)

`docs/schema/agent-memory.md` §5 stores every evidence link twice: inline, in
the citing node's `evidence_links` array, and as a graph edge for the
traversal lanes (`evidence-path`, `sessions`, `blind-spots`, `load-bearing`,
`track-record`). Every adapter (dry-run, embedded, chunked, daemon) writes
both. A batch from `eg write observation|decision|failure --out` carries only
the inline links, so ingest builds the edge for each one, with the same ID,
label, endpoints and confidence the daemon applier gives it, and an
`as_of_commit` routes it to that commit's observation of the target. The
same observation therefore stores the same graph whether it went through
`eg write` + `eg ingest` or MCP `record_observation`.

- The summary counts the built edges: an observation batch of 5 records with
  one evidence target reports `attempted: 6`.
- An edge the batch already carries (a daemon write, a re-ingested
  `eg export`) is not built again, and re-ingesting is a no-op.
- A quarantined citer gets no edge, and neither does a link whose target does
  not resolve, as the daemon leaves out an unresolved link.
- A link the daemon would refuse quarantines its citer before anything is
  written, so the node and its edges land together or not at all:
  `unresolved_evidence_commit` when `as_of_commit` names no observation of
  the target in the batch or store, and `conflicting_evidence_links` when two
  links map to one edge but disagree on confidence or routing commit. A link
  with no commit counts as routed to the target's current commit (below), so
  it agrees with a link pinned to that commit and the two store one edge,
  while a pin to an older commit still conflicts (issue #580). Both
  diagnostics are JSON carrying only IDs, the relation and the commit, and
  `--dangling-citation-policy reject-batch` fails the whole batch on either.
- A link with no `as_of_commit` to a target held at several commits (a
  scan-history store) is routed to the target's current observation, the
  newest by `(valid_time, observed_at, git_commit)`, as the daemon routes it.
  `eg write` has no commit flag, so this is how a CLI observation about a
  symbol with history gets its edge.
- Triple-only links (no `target_record_id`) get no edge at ingest: they name
  no record, and only the daemon resolves the triple against the store.
- Only `agent_memory:v1:` and `verification:v1:` nodes carry evidence links;
  the project-only relations are written as project edges by their importers.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Every record ingested (and, for `embedded`, indexes persisted). |
| 1 | A generic per-record ingest failure (surfaced through `anyhow`). |
| 1 | `history_versions_refused`: the versioned layout does not take this history. |
| 2 | Fatal capacity refusal — the preflight estimate reached, or a real write/persist overflow hit, the configured `AletheiaDB` string-interner cap of 10 000 000 (issue #439). |
