# ADR 0013: An Ephemeral Sidecar Store Beside the Graph

## Status

Accepted, 2026-12-14. Mark asked whether the index could keep "anywhere
from a day to weeks worth of actual otel spans", which "doesn't need to be
versioned because it [is] log data", while keeping "log, project, code,
agent, and otel all in one place". He chose a sidecar store beside the graph
over raw spans as graph nodes and over raw traces only in OpenObserve. He
then asked for the sidecar to be a general home for "more temporary
artifacts", and for DuckDB (through `autumn-plugin-duckdb`) as its engine.

This ADR amends [Spans in the Index](spans-in-the-index.md). That ADR still
holds for rollups: `span-rollup/1`, `SpanSignature`, `SpanBucket`,
`SPAN_RESOLVES_TO` and `query hot-paths` are unchanged. What changes is its
rejection of raw spans in Egregore: they now have a home, but it is not the
graph.

## Context

The graph is bi-temporal. Every record is a versioned node with provenance,
kept until `eg forget` retracts it. That is right for code facts, history,
decisions and project state. It is wrong for data that is:

- **written once and never revised**, so versioning buys nothing;
- **high volume**: a fleet of ten agents sends about 100,000 spans a day,
  about 6 GiB a month as graph nodes;
- **useful for days, not forever**: dropping it from the graph would cost
  one retraction record per item, so the store grows while it empties;
- **asked about by time range and id**, which is a scan-and-aggregate
  question the graph answers badly.

Raw OTel spans are the first such data. They are not the only one (see
"Tenants"). The rollup ADR's answer was to keep them in an external OTLP
backend. Mark ruled that out: raw data must stay joinable with symbols,
history, agent runs and project state from one `eg` / MCP query.

## Decision

### One sidecar, many tenants

`<data-dir>/sidecar/` holds unversioned, append-only, time-partitioned
data next to the AletheiaDB files, never in them. Each kind of data is a
**tenant** with its own directory, schema and retention:

```text
<data-dir>/sidecar/
  sidecar.json                         # SIDECAR_VERSION, per-tenant policy and watermark
  .lease                               # the sidecar write lease
  raw_spans/
    manifests/gen-0000137.json         # the live file list of generation 137
    manifests/CURRENT                  # names the newest generation
    day=2026-12-13/part-000.parquet    # sealed: compacted, never written again
    day=2026-12-14/batch-0000041.parquet
    day=2026-12-14/batch-0000042.parquet
```

A tenant is defined in code by a `SidecarTenant` impl that gives:

| Part | Meaning |
|---|---|
| `name` | Directory name, `[a-z_]+`, also the SQL view name |
| `schema` | The closed column list (an allow-list; see "Row shape") |
| `partition_time` | The column that picks the day partition |
| `dedup_key` | The columns that make a row unique within a day |
| `join_keys` | The columns that join to graph record ids |
| `default_retention` | Days and bytes |
| `trust` | The trust class of every row (`runtime_observation` for spans) |

The sidecar has no tenant-specific code outside that impl. Retention,
sealing, the lease, the watermark and the read path are shared.

### Engine: Parquet files, read and written with DuckDB

The engine is DuckDB through `autumn-plugin-duckdb` 0.5 with the
`parquet` feature (Mark's pick, reusing the Autumn plugin instead of a
direct `duckdb` dependency). The plugin's `DuckDb::open` works without an
Autumn app, and its `bundled` feature builds DuckDB from source, so no
system library is needed.

Data at rest is **Parquet, not a DuckDB database file**:

- **Write.** A batch is validated, then written by an in-memory DuckDB
  connection with `COPY ... TO 'batch-<seq>.parquet.tmp'` and renamed into
  place. The rename is the commit: a reader sees the whole batch or none
  of it.
- **Seal.** When the newest partition day has moved past a day plus the
  late-arrival grace (2 hours), the writer compacts that day's batches
  into one `part-000.parquet`, sorted by the tenant's stable order and
  deduplicated on `dedup_key`, renames it in, and publishes a generation
  that lists it in place of the batch files. The batch files are retired,
  not deleted (see "Generations and reader safety"). A late row for a sealed day is refused with
  `sidecar_partition_sealed` and counted. It is never silently dropped.
- **Read.** Each read pins one generation (below), opens its own
  in-memory DuckDB, and queries `read_parquet([...])` over exactly the
  file list of that generation. A read never globs the directory, so a
  half-written `.tmp` file or a file published after the read began is
  never seen.

This shape is chosen because DuckDB allows only one process to open a
database file for writing, and `eg` reads run beside a live writer.
Parquet files are immutable once renamed in, so readers never touch a
lock the writer waits on, never write a `-wal`, and never need a private
copy. That keeps the read-only rule (`open_read_snapshot` doctrine) true.
Immutability alone does not keep a file *on disk* for the length of a
read, though; the next section does.

### Generations and reader safety

Seal and prune remove published files. A reader that has already chosen
a file must still be able to open it, so files are never deleted at the
moment they leave the live set.

- **Generations.** Every write that changes a tenant's live file set (a
  new batch, a seal, a prune) writes `manifests/gen-<n>.json` listing the
  live files, then atomically repoints `manifests/CURRENT` at it. `n`
  only grows. A generation also records the files it *retired* compared
  to the one before.
- **Pinning.** A reader reads `CURRENT`, opens that generation's manifest
  file, and holds a **shared advisory lock** on it (`flock` / `LockFileEx`)
  for the whole read. The reader writes nothing to the data dir, and the
  OS drops the lock if the reader crashes, so there are no stale pins to
  clean up.
- **Deferred deletion.** A retired file is unlinked only on a later write,
  and only when (a) every generation that still lists it is older than
  the newest and has no shared lock, tested with a non-blocking exclusive
  lock attempt, and (b) it was retired at least the grace period ago
  (default 10 minutes). Then those old manifests are deleted too. A prune
  retires a whole day directory the same way and removes it once nothing
  pins a generation that lists it.
- **Watermark.** `retained_since` moves when a day leaves the live set, not
  when its files are unlinked, so a new read never sees expired data,
  while a read already in flight finishes on the generation it pinned.
- **Failure.** If a file a pinned generation lists is still missing (an
  operator deleted it by hand), the read fails with
  `sidecar_snapshot_lost`, never with a partial answer.

The writer is the only process that publishes, retires or unlinks, under
the sidecar lease.

Duplicate rows across unsealed batch files (a batch sent twice) are
removed on read with the same `dedup_key`, so a re-send changes no answer.

### Retention: a time window and a byte cap per tenant

`eg sidecar retention <tenant> --keep <duration> --max-bytes <size>` sets
the policy in `sidecar.json`. Raw spans default to 14 days and 2 GiB.
Limits run from 1 to 90 days and from 64 MiB up.

Pruning runs **only on write** (feed, import, or `eg sidecar prune`),
never on read. It retires whole sealed days, oldest first, until both
limits hold, publishes a generation without them, and moves the tenant's
`retained_since` watermark to the start of the oldest remaining day. The
directories are removed later by deferred deletion (above). The newest day
is never pruned. A prune is one directory removal per day: no per-row
work, no vacuum, no graph write.

Two byte counts are kept apart:

- **Live bytes** are the files the newest generation lists. The prune
  stop condition uses only this count: a prune retires the oldest sealed
  day, subtracts its bytes, and stops as soon as live bytes and the time
  window both hold. So it never retires more days than the overage needs,
  even though the retired files are still on disk.
- **Pending bytes** are retired files not yet unlinked (inside the grace
  period, or still listed by a pinned generation). `eg sidecar status`
  reports them beside live bytes.

While reclamation is blocked, writes go on: the disk briefly holds up to
live plus pending bytes. A hard ceiling bounds that. If live plus pending
bytes would pass twice `--max-bytes`, a new batch is refused with
`sidecar_over_capacity` (a typed, retryable outcome that the feed returns
to zerg), until deferred deletion frees space. Nothing already accepted
is dropped to make room.

Size: about 100,000 spans a day at roughly 60–100 bytes a row in
zstd-compressed Parquet is about 6–10 MB a day, so the 14-day default is
well under the cap. (An estimate, to be measured on the first real feed.)

### Expiry leaves a watermark, not a marker per row

Mark's "deleted code stays searchable" rule is about code: a symbol the
code no longer has must never be answered as if it never existed.
Sidecar rows expire by policy and are expected to, so they get no per-row
tombstone. The watermark keeps answers honest:

- A lookup that misses, where the graph or an argument places the target
  **before** `retained_since` (for example a `SpanBucket` exemplar from an
  expired hour), returns `sidecar_expired` with the watermark.
- A lookup with no other evidence returns `sidecar_not_found`.
- A data dir with no sidecar, or a binary built without the `sidecar`
  feature, returns `sidecar_unavailable`.

These, `sidecar_snapshot_lost` and `sidecar_over_capacity` above, are new typed-absence codes
with new exit codes. None renumbers an
existing one. Graph records that point into the sidecar (bucket exemplars)
are kept on their own, longer retention, so a lane can still say a path
ran even after its raw rows are gone.

### Joins with the graph

The sidecar and the graph join on stable ids, never on free text. Each
tenant declares its `join_keys`. For raw spans:

| From | To | Key |
|---|---|---|
| `SpanBucket` exemplar | raw trace | `trace_id` |
| raw span | `SpanSignature` | `signature_id` |
| `SpanSignature` | `Symbol` | `SPAN_RESOLVES_TO` (existing frame ladder) |
| raw span | `AgentRun` | `agent` + time window, the `link-logs` rule |
| raw span | `ErrorSignature` | `error_kind` + signature, as a lead only |

A lane resolves graph ids first, then passes them to the sidecar query
as bound parameters. The sidecar never reads the graph and the graph
never reads the sidecar; the lane is the join.

### First tenant: raw OTel spans

#### Row shape: an allow-list, never attribute bags

| Column | Source | Rule |
|---|---|---|
| `trace_id` | span | 32 lowercase hex |
| `span_id` | span | 16 lowercase hex |
| `parent_span_id` | span | 16 lowercase hex or null |
| `service` | resource `service.name` | same rule as `span-rollup/1` |
| `revision` | resource `vcs.ref.head.revision` | 40 hex or null |
| `name` | span name | templated as `span-rollup/1` (`<N>` for digit and hex runs) |
| `kind` | span kind | `internal`, `server`, `client`, `producer`, `consumer` |
| `start_unix_us` | span | integer microseconds; the partition time |
| `duration_us` | span | integer microseconds, 0 or more |
| `status` | span status | `unset`, `ok`, `error` |
| `error_kind` | `error.type` | the `span-rollup/1` `error_kinds` rule, or null |
| `code_path`, `code_line`, `code_function` | `code.*` | the `span-rollup/1` `code` rules |
| `agent` | resource agent name | the `littleguy-run/1` rule, or null |
| `signature_id` | derived | the `span:v1:` `SpanSignature` id of (repository, service, revision, name, code) |

`dedup_key` is (`trace_id`, `span_id`). Every other attribute of an
incoming span is dropped at the feed boundary, so no prompt, model output,
tool text or free-form value can reach the sidecar. `signature_id` uses
the rollup import's identity function, so a raw span joins to its
signature before a rollup for its hour arrives.

#### Input: a feed, not an OTLP receiver

zerg authenticates agents and owns the parse of prompt-bearing attributes
(the rollup ADR's reason for no OTLP receiver in `eg serve`, unchanged).
zerg sends each batch already reduced to the row shape, as `raw-span/1`
JSONL:

- `POST /feed/spans/raw?repo=<pick>` on `eg serve`, behind the serve token
  (ADR 0008).
- `eg import raw-spans <file> --data-dir <dir>` for local and dogfood use.

Unknown keys are refused. A line that breaks a rule fails the whole batch
with its line number and field, and nothing is written (the
`span-rollup/1` contract). The format gets its own schema doc,
`docs/schema/raw-span.md`, with the implementation.

#### Query surface

Two new lanes, CLI and MCP, under every cross-cutting invariant:

- `eg query trace <trace_id>` returns every retained span of a trace as a
  tree ordered by start time then span id, each with its signature,
  resolved symbol (if any) and citations.
- `eg query spans` filters by `--symbol`, `--signature`, `--path`,
  `--service`, `--agent`, `--status error`, `--since` / `--until` and
  `--slowest N`, ordered by duration desc, then trace id, then span id.

`blast_radius`'s `runtime` section and `hot-paths` gain, per signature,
the exemplar trace ids that are still retained, so an agent can follow one
with `query trace`.

**Relative times are anchored to the data, not the wall clock.**
`--since 24h` means 24 hours before the newest retained row of the
tenant, the rule `recency` uses with the newest indexed commit. An
absolute RFC 3339 time is taken as given. A read over an unchanged
sidecar is byte-identical whenever it runs.

Rows carry the `runtime_observation` trust class and its disclaimer. A
raw span is the program's claim about its own run. It is never evidence
for a claim, and never verification.

### Other candidate tenants

Not part of this decision; each needs its own short ADR or amendment
naming its row shape and join keys:

- **Raw log lines** behind an `ErrorSignature`, allow-listed the way
  `scan-logs` frames are, so `error-context` can show a recent occurrence
  instead of only the signature.
- **Raw `capture-tests` runs** (per-test outcome and duration per run),
  where the graph keeps only the verification facts.
- **Served feed batches** of `eg serve`, kept for replay and audit for a
  few days instead of as history JSONL files.
- **Raw OTel metrics** and **OTel logs** from zerg, when a lane needs them.

### Concurrency and the read-only rule

- Sidecar writes take the sidecar lease (`<data-dir>/sidecar/.lease`),
  separate from the graph write lease, so a span feed never contends with
  `ingest`, `refresh` or the daemon. A second sidecar writer gets
  `store_contended` naming the sidecar lease.
- Reads take no lease. They pin a generation with a shared advisory lock
  on its manifest and read only the files it lists (see "Generations and
  reader safety").

### Build boundary

- The sidecar sits behind a `SidecarStore` trait in `src/adapters/`, with
  the DuckDB/Parquet store as its one implementation, so the lanes and the
  feed formats do not depend on the engine.
- The DuckDB dependency is behind a `sidecar` cargo feature, off in
  `default` and in `no-default-features`, on in `all-features` and in the
  release build. A binary without it answers `sidecar_unavailable`.
- `autumn-plugin-duckdb` 0.5 needs Rust 1.97. The `rust-toolchain.toml`
  pin moves from 1.95.0 to a 1.97 or later release as its own commit,
  with the full verification matrix run under it first (the pin's own
  rule in `CLAUDE.md`).

## Alternatives Considered

### Raw data as graph nodes

Rejected. Every span would be versioned forever unless retracted one by
one, at roughly 100 times the size of the rollups, and a retraction per
expired span would grow the store while emptying it.

### Raw spans only in an external OTLP backend

Rejected after Mark's follow-up. Raw traces would not be joinable with
symbols, history, agent runs or project state from one `eg` / MCP query.
Owners who run OpenObserve can keep doing so: zerg still fans batches out.

### SQLite, one file per day

The first draft of this ADR. Good for point lookups by trace id, but
percentiles and group-bys are hand-written, and a WAL reader beside a
live writer needs a private copy. DuckDB over Parquet answers the
analytic questions in plain SQL and makes readers lock-free.

### RocksDB (`autumn-plugin-rocksdb`)

Rejected. It has write-side TTL and fast appends, but no query layer:
every lane would become hand-written prefix scans and in-process
aggregation. It also builds a large C++ library.

### SurrealKV (`autumn-plugin-surrealdb`)

Rejected. The plugin exposes SurrealKV only through Autumn fleet mode,
which needs a Postgres or SQLite fleet backend, and SurrealKV is a
versioned (MVCC) store, the property this data is meant to avoid.

### A DuckDB database file as the store

Rejected. DuckDB allows a single writing process per file, so every `eg`
read would need a private copy of a growing file. Parquet partitions are
immutable and need none.

### An OTLP receiver in `eg serve`

Still rejected, for the rollup ADR's reasons.

## Consequences

- A second, unversioned store in the data dir with its own lease,
  retention and typed-absence codes. The graph's `SCHEMA_VERSION`s do not
  change. `sidecar.json` carries `SIDECAR_VERSION`, and a tenant's schema
  carries its own version; a mismatch is refused with a rebuild hint,
  never migrated in place.
- New dependencies under the `sidecar` feature: `autumn-plugin-duckdb`
  (and with it `autumn-web`, `axum` and a bundled DuckDB). The C++ build
  adds minutes to the `all-features` CI config and to release builds.
- A toolchain bump to Rust 1.97 or later.
- zerg gains a second output per owner, `raw-span/1`, beside
  `span-rollup/1`. Rollups stay zerg's job in this cut. Because DuckDB can
  compute them from raw spans, re-deriving rollups inside Egregore is a
  possible follow-up.
- Retention is by time and bytes only. Sampling (keep every error trace,
  sample the rest) is a follow-up.
- Dogfooding overlap: Egregore has no tracing of its own today.
  Instrumenting `eg` with `tracing` spans that carry `code.*` attributes
  would let it answer "which `eg` lane is slow on this repo" from its own
  sidecar. That belongs to the dogfooding work, not this ADR. The code
  graph auto-refresh work is unaffected.

## Build order

1. Toolchain bump to 1.97+, full matrix green, own commit.
2. `SidecarStore` trait, `SidecarTenant`, and the DuckDB/Parquet store:
   atomic batch write, re-send dedup, seal and compaction, late-row
   refusal, prune by time and by bytes, the watermark, manifest
   generations with shared-lock pins and deferred deletion. Property tests for
   "prune never removes the newest day", "prune retires the fewest days
   that bring live bytes under the cap", "`retained_since` only moves
   forward", "a file listed by a pinned generation is never unlinked"
   (a reader pinned across seal and prune still completes) and "a re-sent
   batch changes no query answer".
3. `raw-span/1` schema doc and validator, with RED tests for every
   refusal (unknown key, bad id, untemplated name, oversize field).
4. `eg import raw-spans` and `POST /feed/spans/raw` under the sidecar
   lease; `eg sidecar retention` and `eg sidecar prune`.
5. `query trace` and `query spans` (CLI and MCP), the new absence
   codes, data-anchored relative times.
6. Exemplar handles in `blast_radius` and `hot-paths`, once the rollup
   ADR's records land.
