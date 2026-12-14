# `eg refresh` — Incremental Store Refresh

**Issue:** #98 — _Incrementally refresh an ingested store from working-tree edits_

---

## Overview

`eg refresh` updates an already-ingested embedded store from only the files that
changed since the last scan.  It combines the incremental file-cache scan (BLAKE3
per-file hashing) with the tombstone-aware embedded re-ingest in a single command,
so refresh cost tracks the edit, not the whole repository.

```
eg refresh <repo_path> --data-dir <dir> [--cache <path>] [--format json|text] [--embed]
```

---

## Shortest Workflow

```sh
# 1. First-time build.
eg init . --data-dir .egregore

# 2. Edit source files …

# 3. Incremental refresh — re-extracts only changed/added/removed files.
eg refresh . --data-dir .egregore

# 4. Query the updated store.
eg query symbol my_function --data-dir .egregore
```

After step 3 the store reflects the current working tree.  Repeat steps 2–3 for
every subsequent edit cycle.

---

## How It Differs from `eg init`

| | `eg init` | `eg refresh` |
|---|---|---|
| **Files processed** | Every file in the repository | Only changed/added/removed files |
| **Cost** | O(repository size) | O(diff size) |
| **Use case** | First-time build or full rebuild | Subsequent updates from working-tree edits |
| **Cache required** | No | Built automatically on first refresh; fails with `no_prior_scan` if the embedded store does not yet exist |

---

## How It Relates to the Staleness Signal (#82)

Issue #82 adds a **read-only** freshness check — it tells you whether the store's
stored snapshot matches the current working tree.  `eg refresh` is the **write**
counterpart: it makes a stale store current.

Detect-then-refresh workflow:

```sh
# Detect staleness (issue #82 — when implemented):
eg query symbol my_fn --data-dir .egregore   # returns stale spans if tree changed

# Refresh:
eg refresh . --data-dir .egregore

# Re-query with fresh spans:
eg query symbol my_fn --data-dir .egregore
```

A successful `eg refresh` always reports `freshness_after_refresh: "fresh"` (visible
in `--format json`), confirming the store now matches the working tree.

---

## How It Differs from Runtime-State Repair (#49 / #72)

| | `eg refresh` | `eg repair` |
|---|---|---|
| **What it fixes** | Store is healthy but code graph is outdated | Store runtime state is broken (crashed daemon, stale metadata) |
| **Records touched** | Deterministic code-graph records and tombstones only | Runtime metadata files only; never graph records |
| **When to use** | After editing source files | After a daemon crash or ownership conflict |

Do not use `eg repair` to refresh source facts — it is read-only with respect to the
graph itself.  Do not use `eg refresh` after a crash — it operates on graph records
and will not fix broken runtime state.

---

## Machine-Readable JSON Report (`--format json`)

```json
{
  "rebuilt_files": ["src/foo.rs"],
  "rebuilt_count": 1,
  "reused_files": ["src/bar.rs", "src/baz.rs"],
  "reused_count": 2,
  "tombstoned_files": [],
  "tombstoned_count": 0,
  "cold_cache_retired_records": 0,
  "ingest_attempted": 15,
  "ingest_succeeded": 15,
  "ingest_failed": 0,
  "embed_status": "not_requested",
  "freshness_after_refresh": "fresh"
}
```

The caller can verify that work was proportional to the diff: `rebuilt_count` equals
the number of changed or added files, and `tombstoned_count` equals the number of
deleted files.

### The first refresh (no cache yet)

`eg init` and `eg scan` + `eg ingest` write no `codegraph-cache.json`, and a
failed refresh deletes it. A refresh with no cache rebuilds every file, and has
no previous per-file record sets to diff, so it reads the stored diff from the
store instead: every live, non-history code record that a working-tree scan
wrote for THIS repository and that the refreshed tree no longer produces is
tombstoned, and counted in `cold_cache_retired_records`. History-replay
versions, other repositories, and records other producers wrote are never
touched. With a cache present this is always `0` (the per-file diff covers it).

Before this, the first refresh after a bootstrap retired nothing: a file
deleted, or a function renamed, before that refresh stayed live in every
query forever.

---

## Embedding Behavior (`--embed`)

### Without `--embed` (default)

Structural records (Symbol, File, Module, Import, Repository, Tombstone) are
updated.  The semantic index is **not** updated.  If the store was built with
`eg ingest --embed`, the semantic index may serve embeddings for nodes whose source
has since changed.

`embed_status` in the JSON report: `"not_requested"`

To rebuild the full semantic index after a refresh, re-run:

```sh
eg scan . --out graph.jsonl
eg ingest graph.jsonl --adapter embedded --embed --data-dir .egregore
```

### With `--embed`

Changed file and symbol nodes receive fresh embeddings.  Tombstoned nodes are
removed from the semantic index.

`embed_status` in the JSON report: `"refreshed"`

Refresh re-embeds changed nodes under the *same* model the store was built
with. To move the *whole* store to a *different* model without re-scanning
sources, use `eg re-embed` instead (issue #167) — see `docs/cli/re-embed.md`.

---

## Precondition Failures (Exit Code 2)

These are expected, documented conditions — not crashes.  Both produce a
machine-readable JSON object on stderr.

### `no_prior_scan`

```json
{"code":"no_prior_scan","message":"..."}
```

The `--data-dir` does not exist.  The store has not been built yet.  Run:

```sh
eg scan . --out graph.jsonl && eg ingest graph.jsonl --adapter embedded --data-dir .egregore
```

### `repository_identity_mismatch`

```json
{"code":"repository_identity_mismatch","cached_id":"...","current_id":"...","message":"..."}
```

The incremental cache (`<data-dir>/codegraph-cache.json`) was built for a different
repository.  This can happen if the `--data-dir` was moved, shared, or reused across
repositories.  Fix:

```sh
rm .egregore/codegraph-cache.json
eg scan . --out graph.jsonl && eg ingest graph.jsonl --adapter embedded --data-dir .egregore
```

---

## Caching and Cache Path

The incremental cache is stored at `<data-dir>/codegraph-cache.json` by default.
Override with `--cache <path>`.

The cache records a BLAKE3 hash and the extracted graph records for every previously
scanned source file.  On each refresh:

- Files whose content hash is unchanged are **reused** — their cached records are
  restamped with the current transaction time but not re-extracted.
- Files whose hash changed are **rebuilt** — re-extracted and their old records
  tombstoned if the stable IDs changed.
- Files that no longer exist are **tombstoned** — a `Tombstone` record is emitted
  so the embedded store can retire the deleted nodes.

The cache is updated atomically at the end of each refresh.

---

## Trust Preservation

`eg refresh` only writes deterministic code-graph records and tombstones.  It never
reads, modifies, or deletes agent-memory, project, artifact, or verification records
that share the same embedded store.

---

## Manifest Dependencies

Declared Cargo dependencies (`DependencyDeclaration` records and the `File` node
of a dependency-declaring `Cargo.toml`) are regenerated on every refresh rather
than per-file cached. Their record IDs are kept in the cache, so a dependency
removed from a manifest, a renamed package, or a deleted manifest is tombstoned on
the next refresh, and `eg query manifest-deps` over a refreshed store matches a
fresh `eg scan` + `eg ingest` of the same tree. A cache written before this was
tracked has no manifest IDs to compare against, so declarations that went stale
before the upgrade stay live until the store is rebuilt.

### A refresh with no source change writes (almost) nothing (issue #553)

Every refresh stamps current-tree nodes with the refresh's own wall-clock
instant as `valid_time` (`valid_time_source: "inferred_from_transaction_time"`).
The embedded store's unchanged check ignores that stamp, the same way it
ignores `producer.producer_started_at` (see the re-ingest convergence section
of [`ingest.md`](ingest.md)). A node whose content did not change is therefore
not written again: the stored version stays current and keeps the `valid_time`
of the refresh that first wrote it, so its time handle reads "recorded since
first seen". An edge has always behaved this way.

What a no-change refresh does write: the `Repository` node (its source
snapshot's `scanned_at` moves) and the `ScanCoverage` node (its generation
moves). It also writes any node whose stable ID one scan emits more than once
with different content, because the copies replace each other. The
`ingest_attempted` count still covers every record, since every record goes
through the check.

Before this, every refresh wrote a new version of every node. On serde_json,
10 no-change refreshes took the store from 23,724 to 60,824 stored records,
and `eg query symbol` ran 144% more instructions for the same answer. See
[`docs/perf/refresh-convergence-baselines.md`](../perf/refresh-convergence-baselines.md).

The first refresh after `eg scan` + `eg ingest` still writes every record
once, because the producer kind changes from `code_graph_extractor` to
`incremental_cache`. That is a real provenance change.

---

## Determinism

Starting from the same prior store state and applying the same working-tree change,
`eg refresh` produces byte-identical `rebuilt_files`, `reused_files`, and
`tombstoned_files` sets across consecutive runs (BLAKE3 hashing and BTreeMap ordering
are both deterministic).

---

## Options Reference

| Option | Default | Description |
|--------|---------|-------------|
| `<repo_path>` | required | Repository path to scan |
| `--data-dir <path>` | `.egregore` | Embedded AletheiaDB data directory |
| `--cache <path>` | `<data-dir>/codegraph-cache.json` | Incremental scan cache file |
| `--format json\|text` | `text` | Report format |
| `--embed` | off | Refresh semantic embeddings for changed nodes |
