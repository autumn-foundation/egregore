# Upgrading an embedded store across `AletheiaDB` releases

Egregore's embedded store (`--data-dir`) is an `AletheiaDB` data directory.
Egregore now links `AletheiaDB` **0.6.0** (0.5.0 before it, then 0.4.0, 0.3.0,
0.2.0 and 0.1.1).
This page is for operators who have an existing `.egregore` directory written
by an older `eg` build.

## `AletheiaDB` 0.5.0 → 0.6.0

**Short version:** a store written by a 0.5.0-linked `eg` opens in place, also
after a crash. There is no WAL drain, no re-ingest, and no data migration.
Record IDs, schema versions, the JSONL contract, and determinism are unchanged.

**You can go back to 0.5.0.** The WAL, index, and backup format versions are the
same in both releases. A 0.5.0-linked `eg` opens a store that 0.6.0 wrote to,
unless the store has grown past a 0.5.0 size limit (below). This was checked on
a store of 47,579 records: `eg export` gave the same bytes from both builds,
in both directions, and also after an ingest that was killed in the middle.
Going back further, to 0.4.0, is still not possible.

What 0.6.0 changes for Egregore:

- **A large store opens again.** 0.5.0 could save a store that it then refused
  to open. The first limit was a string table file of 256 MiB
  (`indexes/indexes/strings/interner.idx` in the data directory). Egregore
  stores many distinct strings, so its stores reach that size at about one
  million records. The load has no size limit now, and a store that was locked
  out opens without a repair.
- **The string cap of 10 000 000 is Egregore's own now.** Upstream removed its
  default. Egregore keeps the bound, and the ingest preflight still refuses at
  it (see [ingest](ingest.md#capacity-preflight-and-fatal-capacity-classification-issue-439)).
- **A reopened store takes less memory.** The current state and the newest
  version of a record share one property map again after a restart, and property
  maps are more compact.
- **A store with a looped version chain opens.** Such a store (a replay before
  0.5.0 could write one) made every open run forever on one core. The open now
  breaks the loop and logs a warning. The current state is complete, but an
  as-of read can miss a change of that chain.
- **`eg query semantic --tx-as-of` sees whole commits.** A temporal vector
  snapshot could miss vectors of the commit that made it.
- **Inert for Egregore:** the AQL, Cypher, and SQL changes, ordered property
  indexes, the server, MCP, CLI and replica changes, and the provenance chain
  changes. Egregore uses none of them on an operator's store.

## `AletheiaDB` 0.4.0 → 0.5.0

**Short version:** a store written by a 0.4.0-linked `eg` opens in place, also
after a crash. There is no WAL drain, no re-ingest, and no data migration.

**Do not downgrade afterwards.** 0.5.0 writes a newer WAL segment version (17,
or 18 when encrypted), because it logs the version ID of each new node and edge.
Once a 0.5.0-linked `eg` has written to a data directory, a 0.4.0-linked `eg`
refuses to open it (`Unsupported WAL version`) and changes nothing in it. Copy a
store you cannot regenerate before its first 0.5.0 open: that copy is the only
way back.

What 0.5.0 changes for Egregore:

- **A read no longer rewrites the indexes of its private copy** (#645). Closing
  a store used to persist every index, even for a copy that the read deletes
  right after. Egregore now sets `persist_on_shutdown = false` on every private
  copy. A store that a writer opens still persists when it closes.
- **One live handle per directory.** Every open takes an OS lock on
  `writer.lock` in `wal/` and `indexes/`, and a second open fails while the
  first is alive. Egregore's store lease already allows one writer, and reads
  open a private copy, so no `eg` command opens a live directory twice. A
  program of your own that opens the directory beside a running daemon is now
  refused.
- **An open can fail where it used to lose history.** If the persisted version
  history does not restore, the open now fails; it used to warn, open with part
  of the history, and save that part at the next persist.
- **Inert for Egregore:** the AQL, Cypher, and SQL changes, the server and MCP
  changes, `.albk` backups, Parquet import, and the provenance chain changes
  (Egregore uses none of them on an operator's store), and the opt-in `cnsa2`
  crypto profile (encrypted stores keep HKDF-SHA256).

## `AletheiaDB` 0.3.0 → 0.4.0

**Short version:** a store written by a 0.3.0-linked `eg` opens in place. There
is no WAL drain, no re-ingest, and no data migration. Upstream's 0.4.0 is a
correctness release: it leaves the WAL segment version and op tags, the
index-persistence manifest, the cold-storage format, and the `.albk` backup
format unchanged. Record IDs, schema versions, the JSONL contract, query
output, and determinism are unchanged for Egregore.

Upstream ships no end-to-end test that opens a directory written by a released
0.3.0 binary, so, as before, copy a store you cannot regenerate before its first
0.4.0 open. Because the on-disk formats did not change, a 0.3.0-linked `eg` is
not known to misread a store 0.4.0 wrote, but no one has tested that direction;
do not rely on downgrading.

What 0.4.0 changes for Egregore:

- **Durability and recovery fixes apply to every embedded store.** A WAL
  `flush()` could return before an earlier append was on disk; an open could
  fail with `Temporal(InvalidTimeRange)` after a crash or hard stop (replay
  closed a later head at an earlier transaction time). Both are fixed upstream
  and need nothing from Egregore.
- **A kill during an index persist could still swap stored strings.** 0.4.0
  replaces the string table and the files that use it one after another. Egregore
  now keeps the table append-only, so either order reads correctly
  ([ADR 0018](../adr/0018-string-ids-stay-append-only.md), #613). For a store
  that was damaged before, see
  [`eg repair run --records`](repair.md#stored-record-repair-issue-613).
- **Temporal vector snapshots are change records, not HNSWs** (upstream
  ADR-0072). Opening a copy for
  [`eg query semantic --tx-as-of`](semantic-index-identity.md#answering-for-the-stores-past---tx-as-of)
  no longer builds one HNSW per vector-changing commit; an as-of search scans a
  small snapshot exactly (up to 4 096 vectors) or builds an HNSW on first use.
  Old snapshots can spill to `temporal_vector_spill/` under the data dir. That
  happens only inside the throwaway copy the lane opens, which is removed after
  the query, so it never reaches your data dir. The snapshot cap
  (`DEFAULT_MAX_SNAPSHOTS`, 10 000) is unchanged, so the exit-15
  `temporal_index_coverage_exceeded` contract is unchanged.
- **Inert for Egregore:** the breaking `WHERE` null-semantics change (Egregore
  issues no AQL/Cypher/SQL), the `with_config`/`with_wal_config` constructor
  changes (Egregore opens every store through `with_unified_config` with an
  explicit data dir), the AS
  OF *traversal* fixes (Egregore reads history by id through
  `get_node_at_time`/`get_edge_at_time`, not adjacency traversals), the
  stricter snapshot-isolation conflict check (every embedded write holds the
  exclusive store lease, so there is no concurrent writer to conflict with),
  and the opt-in `crypto_profile` / `pq-tls` post-quantum work.

## `AletheiaDB` 0.2.0 → 0.3.0

**Short version:** a store written by a 0.2.0-linked `eg` opens in place. There
is no WAL drain, no re-ingest, and no data migration. Record IDs, schema
versions, the JSONL contract, query output, and determinism are unchanged.

**Do not downgrade afterwards.** Once a 0.3.0-linked `eg` has written to a data
directory, a 0.2.0-linked `eg` must not open it again:

- 0.3.0 can write a new WAL record (`AbortTx`, op tag 14) when a commit fails
  after its WAL append. 0.2.0 reads that record as a torn tail and REPLAYS the
  aborted transaction.
- 0.3.0 writes *structural versions* (upstream ADR-0061: valid-time updates are
  append-only supersessions), which 0.2.0 does not understand.

Upstream ships no end-to-end test that opens a directory written by a released
0.2.0 binary, so copy a store you cannot regenerate before its first 0.3.0
open. Egregore's stores are regenerable from `eg scan`/`eg scan-history` JSONL
plus your imported agent memory; the copy is for the latter.

What 0.3.0 changes for Egregore:

- **The temporal vector index survives a reopen** (upstream issue #3888,
  ADR-0063). `enable_temporal_vector_index` now REBUILDS its snapshots from the
  store's history, so it covers vectors written long before the call — before
  0.3.0 it started empty at every open and could never answer for an existing
  store's past. Egregore uses this for
  [`eg query semantic --tx-as-of`](semantic-index-identity.md#answering-for-the-stores-past---tx-as-of).
  Egregore does **not** enable the index on any write path: an enabled index is
  recorded in a sidecar (`indexes/temporal_vector_indexes.dat`) and rebuilt at
  EVERY later open, which would tax every unrelated command. It is enabled per
  query on a throwaway copy of the store instead, so the sidecar never reaches
  your data dir.
- **Realistic default caps.** The historical per-entity version cap rose from
  1 000 to 1 000 000 (the old cap made the 1 001st write to one entity fail —
  reachable for long-lived fixed-id records such as the `#104` embedding
  identity). Egregore does not override these.
- **Model loading stays offline.** 0.3.0's `embed_anything` 0.7 moved to
  `hf-hub` 1.x, which asks the Hub FIRST for a symbolic revision such as `main`
  and falls back to the local cache only on a transient network failure. A
  reachable Hub answering 401/404 — as it does for the `local/<slug>` id that
  `eg re-embed --model <dir>` / `--embed-model <dir>` stage a model directory
  under — was fatal, and even a successful answer meant a network round-trip
  per query. Egregore now loads every cached model at its cached 40-hex commit
  revision (staged directories are filed under one), which `hf-hub` serves from
  the cache with no request at all. Egregore's cache-root lookup also follows
  `hf-hub` 1.x's order (`HF_HUB_CACHE`, `HUGGINGFACE_HUB_CACHE`, `HF_HOME/hub`,
  `XDG_CACHE_HOME/huggingface/hub`, `~/.cache/huggingface/hub`).
- **Toolchain pin.** `embed_anything` 0.7's `hf-xet` 1.7+ line needs
  `sysinfo` 0.39 (Rust 1.95), above this repo's 1.94.1 pin, so `Cargo.lock`
  holds `hf-xet`/`xet-*` at 1.6.0. Drop that pin when the toolchain moves.
- **Inert for Egregore:** the HTTP/MCP server, rate limiting, replication
  protocol v2, and the other breaking changes in the upstream changelog live
  behind features Egregore does not enable.

## `AletheiaDB` 0.1.1 → 0.2.0

**Short version:** if your old `eg` process exited cleanly, there is nothing to
do. Every `eg` command that opens a store writes its indexes and shuts the store
down through the normal drop path, so a directory left behind by a completed
command opens under 0.2.0 with full integrity. The one failure mode below is
reachable only when a writer was killed mid-run.

### The one refusal you can hit

`AletheiaDB` 0.2.0 **refuses to open** a data directory that still holds an
unreplayed **pre-v13 write-ahead-log tail** — the shape left behind when an
`eg` build linked against 0.1.x was hard-killed (SIGKILL, container OOM, power
loss) before it drained its WAL.

This is a refusal, not corruption, and it is deliberately fail-closed. 0.1.x
wrote WAL labels as *process-local string-interner ids* rather than as strings.
0.2.0 rebuilds its interner in a different order, so replaying such a tail would
resolve those ids to unrelated strings — silently mislabelling every record
recovered from the tail, with no way to recover the original (the string was
never on disk). Upstream refuses rather than corrupt. **The failed open modifies
nothing**; the directory is exactly as it was.

Egregore surfaces this as an open failure naming the data directory, stating
that nothing was modified, and carrying the remedy plus the upstream detail.

#### Remedy

1. **Re-open the directory once with the previous `eg` build.** It drains its
   own WAL and shuts down cleanly. Then re-run under the current build. This is
   the lossless path and the one to prefer.
2. **If the old build is unavailable**, re-ingest from JSONL into a **fresh**
   `--data-dir`. Note that `eg export` reads through the same refused open, so
   exporting the stranded store also requires the old build — recover the JSONL
   from wherever `eg scan` wrote it, not from the store.

There is no in-place repair, and no backup/restore off-ramp: `AletheiaDB`'s
`.albk` backup format did not exist in 0.1.x, so a 0.1.x-era store cannot be
backed up on the old version and restored on the new one. In-place open of a
drained directory is the only migration path.

Going forward this cannot recur: 0.2.0 writes WAL segments that carry labels as
strings, so a hard-killed 0.2.0 writer replays correctly.

### String-interner headroom

The other operator-visible change is a **100× relaxation**. 0.1.1 capped its
process-global string interner at a hardcoded 100 000 entries; 0.2.0 makes it
configurable and Egregore sets it explicitly to **10 000 000**. Graphs that
0.1.1 refused to ingest outright now ingest normally. 0.2.0 also removed the
background-persistence retry loop that turned an overflow into a hang.

Full contract — the preflight estimate, `--force`, and the exit-2 capacity
class — is in [`ingest.md`](ingest.md#capacity-preflight-and-fatal-capacity-classification-issue-439).

### Vector indexes now fail quietly — and Egregore makes that loud again

0.2.0 loads per-property vector indexes in parallel **with error isolation**: a
corrupted or unreadable one is skipped with a warning instead of aborting the
load of every remaining index. 0.1.1 would have failed the open outright, so an
operator with a damaged semantic index used to find out immediately.

A skipped index is absent from the engine's index list, which is exactly how a
never-embedded store looks — so without help, `eg query semantic` would have
reported `semantic_index_absent` ("re-run ingest with `--embed`") about a store
whose embeddings exist and are **corrupt**. Egregore therefore probes the
store's persisted index directory when the engine reports no index, and reports
the two states apart:

* `semantic_index_unreadable` (exit `11`) — the index files are on disk and the
  engine skipped them.
* `semantic_index_absent` (exit `2`) — genuinely never embedded. Unchanged.

`eg inspect --data-dir` carries the same three-way state as
`semantic_index.index_status` (`loaded` / `unreadable` / `absent`), and
`eg ingest --embed` **refuses** a store in the unreadable state rather than
enabling an index over the skipped files — upstream documents that doing so
creates an empty index whose next persistence cycle overwrites them,
permanently losing the indexed vectors. The remedy is a fresh `--data-dir`;
Egregore performs no automatic repair. Full contract in
[`semantic-index-identity.md`](semantic-index-identity.md#a-corrupt-index-is-not-an-absent-one-issue-489).

### What did not change

Record IDs, schema versions, the JSONL contract, query output, and determinism
are all unaffected: this is a storage-substrate upgrade, not a schema change. A
graph exported before the upgrade re-ingests byte-identically after it.
`AletheiaDB` 0.2.0's new opt-in subsystems (namespaces, property indexes,
changefeed, encryption, replication, multi-tenancy) are inert — Egregore does not
enable any of them.

**Schema constraints** are the one exception, and they are still off by default:
no Egregore write path declares them, so an untouched store is fully schemaless
exactly as before. An operator can opt in with
[`eg audit schema-constraints --declare`](schema-constraints.md), and `--drop`
retracts it.

## Upgrading a store across a codegraph `SCHEMA_VERSION` bump

Separate from the `AletheiaDB` substrate upgrade above. Since ADR 0014, a
codegraph record ID carries the **identity epoch** (`CODEGRAPH_ID_EPOCH`, frozen
at 12), not `SCHEMA_VERSION`. There are now two kinds of bump:

- **A `SCHEMA_VERSION` bump after 12 (record shape only).** Every
  `codegraph:v12:` ID stays the same, so re-ingesting the re-scanned graph
  supersedes the old records by ID, as an ordinary refresh does. Agent-memory
  and verification evidence links into code keep resolving. No fresh
  `--data-dir` is needed for identity's sake.
- **An identity-epoch bump (an ADR-0004 preimage change), and every bump up to
  and including `11 → 12`.** **Every `codegraph:v<N>:` record ID changes.** The
  rest of this section describes that case.

On such a bump, the same symbol in the same file mints a different ID before
and after. The change is not confined to the prefix: a record whose identity
preimage holds another record's ID (an edge's endpoints, a symbol's repository)
gets a different hash suffix too, so only root records such as `Repository`
can be matched across a bump by suffix (ADR 0014 measured 1 of 32,605 records).

That has one operator-visible consequence:

- **Re-ingesting a v9 graph into a store that already holds v8 records adds
  them alongside, it does not supersede them.** Supersession keys on record ID,
  and the IDs differ, so the store ends up carrying two live generations of the
  same facts. `eg inspect --data-dir` will show both under
  `schema_version codegraph <Kind> v8` and `… v9`.

- **There is no in-place migration.** The remedy is a **fresh `--data-dir`**:

  ```powershell
  eg scan . --out graph.jsonl
  eg ingest graph.jsonl --adapter embedded --data-dir .egregore-v9
  ```

  Re-extraction from source regenerates every code-graph record deterministically
  under the current version, so nothing is lost that a re-scan cannot rebuild.
  Agent-memory, verification, project, artifact, and log records are versioned
  per-domain and keep their own IDs across a codegraph bump; `eg export` from the
  old store and re-ingest into the new one carries them across. **Their evidence
  links into code do not survive:** a link targets a `codegraph:v<N>:` ID that
  the rebuilt store no longer holds, and `eg audit evidence-links` reports it
  broken. Nothing maps the old target to the new one without re-extraction. See
  [ADR 0014](../adr/0014-codegraph-id-prefix-epoch.md) for the measured cost
  and the identity epoch that keeps shape-only bumps from re-keying.

- **The incremental cache invalidates itself.** `CACHE_SCHEMA_VERSION` bumps in
  lockstep, so the next `eg refresh` rebuilds from source rather than replaying
  cached records that carry stale-prefix IDs.

- **`eg query producer-drift` will report drift** for every pre-bump record in an
  existing store, since the producer signature changed. Drift never changes the
  command's exit code — it is a report of what re-extraction would change.

The reader gate is a **range** (`1..=SCHEMA_VERSION`), so an older codegraph
record is still readable after a bump; it is not rejected with
`unknown_schema_version`. The duplication above is the cost of mixing
generations, not a read failure.
