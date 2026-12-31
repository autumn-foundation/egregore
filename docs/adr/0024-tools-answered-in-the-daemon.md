# ADR 0024: The Daemon Answers the Tools From the Store

## Status

Accepted, 2026-12-25. Takes the next step that ADR 0022 names. Extended the
same day to every read tool but the explorer (points 6 to 8), and on
2026-12-26 to the explorer (point 9).

> **Update:** the daemon is gone. [The Database Is the Engine](the-database-is-the-engine.md) has the tools that ask the store.

## Context

A read tool of `eg serve` asked the daemon for every record, rebuilt the state
at `HEAD`, and kept that copy for two minutes. On a history store of 840,000
records the copy took 1.5 GB, for example to look up one file and its few
hundred neighbors. `search_code` read the whole store again on each call, only
to say how fresh it was.

AletheiaDB already has what these lookups need: edges by node, in both
directions, and by label.

## Decision

1. **The daemon has a verb for each tool**: `blast_radius`, `symbol_context`,
   `task_evidence` and `failure_history`. A fifth, `freshness_basis`, returns
   what the freshness stamp reads, for `store_freshness` and `search_code`. A
   verb walks the edges of the store from the handle, picks the record IDs that
   the answer can need, and reads only those
   (`src/adapters/aletheiadb/neighborhood.rs`).
2. **The walk picks, the lane decides.** The walk never says what is current,
   deleted or covered. It reads every stored version of each ID that it picks,
   and the unchanged renderer of the tool answers from them. So there is one set
   of rules, and a full read is the reference that tests compare with. The walk
   errs on the side of more: it picks every record outside the code graph but
   the vector nodes, the code that those records name, and the frame of the
   store (repositories, files, commits, history markers).
3. **A store in which two repositories share a commit is read whole.** The edges
   of the whole store tell their records apart. The explorer (last point) is the
   exception: it reads the containers of each node that it shows, up to the
   repository, and those tell whose version it is.
4. **One large read at a time.** A read of more than 50,000 record IDs waits
   for the one before it, without a hold on the store, so writes go on. A small
   read never waits. A widely called file reaches 400,000 edges and takes 1.5 GB
   for some seconds.
5. **A rebuild orders the records in place.** Each record is 1.5 KB without its
   strings. The rebuild made up to three vectors of them. It now drops, stamps
   and permutes them in one, and works the order out on indexes. Every reader
   of a history store gains from this.

6. **Tools about other commits read delta chains.** The state of a commit is
   what its chain stores. `symbol_at` reads every version of the symbols with
   its name. A `range` of `blast_radius` reads twice: first the files and
   symbols that the two chains store or retire differently, which gives the
   records that the range changed, then the code around those. If a write
   between the two reads changes that set, it reads again.
7. **`inspect_store` counts, and keeps no record.** It visits the records one at
   a time. The daemon keeps the counts until the next write.
8. **The records come in write order.** The full read of a client,
   `GET /v1/records`, gives nodes in no fixed order, so an answer about a
   history store could cite another commit than the CLI did. A partial read
   gives the order of the store, as the CLI reads it. Like the full read, it
   leaves out evicted repositories and unknown schema versions.
9. **The freshness basis is kept until the next write** (added 2026-12-26).
   Every `search_code` asks for it, and it reads every version of every file.
   It takes no parameter and answers at `HEAD` only, so the write count alone
   says whether a kept answer still holds. The count is taken before the read:
   a write that lands meanwhile costs one more read and is never missed.
   Counters: `docs/perf/tool-answers-baselines.md`.

9. **The explorer counts over borrowed nodes.** `browse_nodes` shows a page, but
   its counts cover every node. AletheiaDB lends a stored node without a copy,
   so the daemon matches and counts on the few fields that a match reads, in ID
   order, and decodes no record (`src/adapters/aletheiadb/overview.rs`). Then
   it reads the nodes of the page and their containers. The rows and the counts
   come from the same code as over a full read (`Listing` in `src/explore.rs`).
   A `repo` filter needs the owner of every node, so it also reads the
   containment edges. `node_neighbors` reads the node, its edges and the far
   ends. The fleet writes every few minutes, so nearly every page of the
   explorer paid for a whole read before. A row shows the version at `HEAD`, or
   the last version of deleted code with `status: "deleted"` (#796). The counts
   include deleted code, so they need no head view of the store.

Still over a full read: `symbol_at` with `tx_as_of`, for which the daemon rebuilds every commit. On the
store below that ran a machine with 16 GB out of memory. It needs its own
change.

## Consequences

Measured on a `scan-history` store of 840,000 records (4 cores, Linux,
AletheiaDB 0.5.0). Peaks are of both processes together. The answers were
identical.

| Step | Before | Now |
|---|---|---|
| First call (`store_freshness`) | 25.2 s, peak 7,223 MB | 0.2 s, 4,482 MB |
| `symbol_context`, `failure_history` | 0.3 to 1.3 s, 6,065 MB | 0.1 to 0.3 s, 4,510 MB |
| Held by `eg serve` after those calls | 1,550 MB | 31 MB |
| `blast_radius` of a file with few callers | 5.8 s, 6,108 MB | 0.4 s, 4,863 MB |
| Of a file with 400,000 call edges in reach | 37.1 s, 6,195 MB | 13.7 s, 6,056 MB |
| Four files at once | 28.1 s, 6,727 MB | 29.0 s, 6,167 MB |

- In the last three rows, `eg serve` also held the explorer's copy (250 MB),
  which it no longer takes.
- `browse_nodes` after a write went from about 20 s to 0.35 s on a plain scan of
  960,000 records. See "Memory of a tool call" in `docs/cli/serve.md`.

The tools of points 6 and 7, on the same store and measured the same way:

| Step | Before | Now |
|---|---|---|
| `inspect_store` | 22.4 s, 6,416 MB | 11.7 s, 4,654 MB |
| `inspect_store` again, with no write between | 8.1 s, 6,412 MB | 0.1 s, 4,558 MB |
| `symbol_at` a commit or an instant | 18.6 s, 6,494 MB | 0.2 s, 4,562 MB |
| `hot_paths`, on a store without spans | 17.4 s, 7,347 MB | 0.1 s, 4,562 MB |
| `blast_radius` of a small range | 38.0 s, 8,131 MB | 30.8 s, 5,875 MB |
| Of a wide range | 74.3 s, 9,437 MB | 73.6 s, 7,600 MB |
| Held by `eg serve` after those calls | 1,761 MB | 41 MB |

- A range reads as much as it changed. The wide one has an answer of 85 MB.
- A store with many tasks and agent records reads all of them for each answer.
- Several large radii at once wait for each other. The client allows 60 s, then
  the tool answers `query_timeout`.
- A client that meets a daemon without the verb reads the records as before.
