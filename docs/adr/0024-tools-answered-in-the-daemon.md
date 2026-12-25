# ADR 0024: The Daemon Answers the Tools From the Store

## Status

Accepted, 2026-12-25. Takes the next step that ADR 0022 names.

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
   of the whole store tell their records apart.
4. **One large read at a time.** A read of more than 50,000 record IDs waits
   for the one before it, without a hold on the store, so writes go on. A small
   read never waits. A widely called file reaches 400,000 edges and takes 1.5 GB
   for some seconds.
5. **A rebuild orders the records in place.** Each record is 1.5 KB without its
   strings. The rebuild made up to three vectors of them. It now drops, stamps
   and permutes them in one, and works the order out on indexes. Every reader
   of a history store gains from this.

Still over a full read: `inspect_store`, which counts every record; `symbol_at`
and the `range` of `blast_radius`, which need other commits; and the explorer,
which keeps its slim copy.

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

- In the last three rows, `eg serve` also held the explorer's copy (250 MB).
- A store with many tasks and agent records reads all of them for each answer.
- Several large radii at once wait for each other. The client allows 60 s, then
  the tool answers `query_timeout`.
- A client that meets a daemon without the verb reads the records as before.
