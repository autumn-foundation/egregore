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
           [--no-history]
           [--watch [--poll-interval-ms N] [--settle-polls N] [--max-refreshes N]]
```

`--watch` keeps the store current automatically until stopped; see
[Auto-refresh (`--watch`)](#auto-refresh---watch).

In a [store of the new layout](../schema/store.md), which [`eg init`](init.md) makes, it is simpler
than the rest of this page says: there is no cache, and the store itself is what each file is
compared with. [lanes.md](../schema/lanes.md#refresh) says what differs. An empty directory
becomes such a store. A directory that does not exist is still `no_prior_scan`, so that a typing
error makes no store.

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
  "head_stale_retired_records": 0,
  "ingest_attempted": 15,
  "ingest_succeeded": 15,
  "ingest_failed": 0,
  "embed_status": "not_requested",
  "freshness_after_refresh": "fresh",
  "history": {
    "status": "advanced",
    "tip": "<HEAD sha>",
    "processed_commits": 2,
    "records_written": 29
  }
}
```

The caller can verify that work was proportional to the diff: `rebuilt_count` equals
the number of changed or added files, and `tombstoned_count` equals the number of
deleted files.

### The first refresh (no cache yet)

`eg scan` + `eg ingest` write no `codegraph-cache.json`, and a failed
refresh deletes an existing one. A refresh with no cache rebuilds every file, and has
no previous per-file record sets to diff, so it reads the stored diff from the
store instead: every live, non-history code record that a working-tree scan
wrote for THIS repository and that the refreshed tree no longer produces is
tombstoned, and counted in `cold_cache_retired_records`. History-replay
versions, other repositories, and records other producers wrote are never
touched. With a cache present this is always `0` (the per-file diff covers it).

Before this, the first refresh after a bootstrap retired nothing: a file
deleted, or a function renamed, before that refresh stayed live in every
query forever.

A symlink at the cache path counts as no cache. The refresh neither reads nor
writes its target, and replaces the link with a regular file.

### Committed, then deleted before the refresh

History records are stamped at the commit they were replayed at, and the
HEAD-anchored view reads the version stamped at HEAD. When a commit adds a
symbol (or a file) and an uncommitted edit removes it again before the next
refresh, the history catch-up stores it stamped at HEAD, and no file cache
ever held it, so the per-file diff has nothing to retire. On a dirty tree,
when the catch-up wrote history (or the cache is cold), the refresh replays
the HEAD commit alone (one commit, the memory of one tree scan, never a read
of the stored history) and tombstones every record of it that the working
tree no longer produces, counted in `head_stale_retired_records`. A clean
tree equals HEAD and skips this.
Only tree-shaped kinds (files, symbols, imports, their edges, and the other
facts a working-tree scan emits) qualify; `Commit`, `Change`, the replay tip
and the `Repository` node never do. The tombstone is a current-state
retirement: `query symbol` shows the record as `status: deleted`, and
`--at`, `--as-of` and `--all-history` still read every history version.

---

## History catch-up

When `HEAD` has moved past the commit the store's history was replayed to
(its `HistoryReplayTip`), a refresh appends the new commits to the history
as well, after the tree. It replays only `tip..HEAD` and ingests only the
records the store does not already hold, so the cost tracks the new
commits.

To resume, the store keeps the last replay as a frontier at
`<data-dir>/history-frontier.jsonl`. It costs one more copy of the history
graph on disk.

The resume streams the frontier, so its memory is a few fields per stored
record plus one new commit's tree, not the whole history (issue #651). The
frontiers that `eg scan-history --resume-from` cannot stream
([memory](scan-history.md)) are resumed in memory instead, and the refresh
says so on stderr.

`history.status` in the report says what happened. `--format text` prints it
as `history:`, and its `message`, when there is one, as `history_message:`.

| Status | Meaning |
|---|---|
| `advanced` | New commits replayed from the frontier and ingested. |
| `bootstrapped` | No usable frontier (an older store, or a deleted file): the full history replayed once and a frontier was kept. |
| `current` | The newest commit of the store's history already is `HEAD` (a full or a bounded history). |
| `bounded_history` | The store was built with a history window (`--max-commits`, `--since`, `--from`/`--to`) that does not reach `HEAD`. Nothing is replayed: a refresh does not extend a bounded history. `tip` is the window's newest commit, and `message` names the `eg init` command that makes a new store with them. |
| `no_history` | The store holds no history for this repository (built by `scan` + `ingest`, or an unborn `HEAD`). Nothing is replayed. |
| `diverged` | The tip is not an ancestor of `HEAD`: a branch switch, rebase or force push. Nothing is replayed; the store keeps the history it has, and returning to that line resumes. To replay the new line instead, delete the frontier and refresh. |
| `skipped_encrypted_store` | An encrypted store keeps no plaintext frontier beside it, so its history is not caught up. |
| `not_requested` | `--no-history` was passed. |
| `head_unchanged` | `--watch` only: `HEAD` did not move since the last refresh. |
| `failed` | The catch-up failed; `message` (one line, at most 400 characters) says where. The tree was still refreshed. The new history tip is written only after every other record, so the next refresh retries. `eg refresh` exits 1. |

History replay reads committed Git objects only; the working tree, the
index and `HEAD` are never changed.

A store built with `--history-versions` gets the new commits as versions too,
without a flag ([ADR 0025](../adr/0025-history-as-versions.md)).

---

## Auto-refresh (`--watch`)

```sh
eg refresh . --data-dir .egregore --watch
```

`--watch` keeps the store current until stopped. Every `--poll-interval-ms`
(default 2000, at least 50) it reads a cheap signature of the repository:
`HEAD`, plus the status, size and modification time of every changed
tracked file. When the signature changes and then stays the same for
`--settle-polls` polls (default 1), it runs one ordinary refresh. So a burst
of saves, a checkout or a rebase refreshes once, at the end, and an edit
reverted before it settles refreshes nothing.

- **What counts.** Tracked files only, as the scanner reads them. Untracked
  and ignored files, the data directory and the cache never trigger a
  refresh. The probe runs `git status` read-only (`GIT_OPTIONAL_LOCKS=0`),
  and also stats `assume-unchanged` / `skip-worktree` source files, whose
  edits `git status` does not report.
- **History.** A refresh whose settled `HEAD` moved catches history up (see
  [History catch-up](#history-catch-up)); one whose `HEAD` did not reports
  `head_unchanged`.
- **Output.** One line per refresh on stdout: the compact JSON report with
  `--format json`, or a one-line summary with `--format text`. A failed
  probe or refresh prints `{"event":"probe_failed"|"refresh_failed","message":"…"}`
  on the same stream, and the loop goes on.
- **The write lease.** Each refresh takes the store's write lease for that
  refresh only, so queries never wait on the watcher. When another writer
  holds the lease, the refresh fails with `store_contended` and is retried
  after 1, 2, 4, … polls, at most 32. A failed history catch-up is retried
  the same way. A failed refresh may have written part of its work, so the
  loop forgets what it last refreshed: whatever state settles next refreshes,
  even one it had refreshed before.
- **Stopping.** Ctrl-C (or SIGTERM on Unix) stops the loop after the
  refresh in progress, never in the middle of a write. `--max-refreshes N`
  exits 0 after N refreshes, for scripts and tests.
- **Exit 2** before the loop starts, as one JSON line on stderr:
  `no_prior_scan`, `repository_identity_mismatch` (also if it appears
  later), `not_a_git_repository` (`--watch` needs a Git working tree) and
  `watch_requires_repository_root`: a subdirectory scan walks untracked and
  ignored files the probe cannot see, so `--watch` takes the repository root
  only.

`--embed` reloads the embedding model for each refresh.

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

Counters for a one-file edit are in
[`docs/perf/refresh-edit-baselines.md`](../perf/refresh-edit-baselines.md).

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

## A store of the new kind

`--data-dir` can name a store that `eg serve --engine` made. The history step and the cache differ: see
[`docs/schema/lanes.md`](../schema/lanes.md#refresh).
