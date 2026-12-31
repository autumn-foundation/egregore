# ADR 0025: Code History as AletheiaDB Versions

## Status

Accepted, 2026-12-26, behind a flag (`--history-versions`). The copies of
ADR 0009 stay the default until a store can be converted.

> **Update:** replaced by [The Database Is the Engine](the-database-is-the-engine.md), where every store holds versions.

## Context

AletheiaDB is bi-temporal: a node has versions, each with the time from which
it is true and the time at which it was written. Egregore did not use that. For
each change of a record, the ingest wrote a new node, and Egregore's own tables
worked out which one was current. In this repository 98.8% of the changes only
move line numbers, and a full history has about 2 million records, each with a
full property map in memory. The engine could not say what a symbol was in
March, because to the engine the copies are strangers.

A plain chain of versions is not enough. History is a graph: two branches
disagree about the same symbol at the same time. In the repositories we
measured, 4% (ripgrep) to 72% (git) of the commits are off the first-parent
path, and not every repository has a main branch.

## Decision

1. **A line is a path of first parents.** Each commit is on exactly one line.
   No branch is special, and no name is read. A line that starts from a commit
   of another line *rests on* it and stores only what differs from it. When a
   line merges newer code, it can rest on that from there, if this takes fewer
   writes.
2. **A line that rests on another is an AletheiaDB namespace.** Within one, a
   record has one node or edge, and each change is a version of it, valid from
   the commit.
3. **What a commit has is found by one rule**: the newest version at or before
   it on its line, else what its base has, else nothing.
   `src/history_lines.rs` states the rule and its properties without a store,
   and its tests check them on random histories against a model that keeps every
   commit's whole state.
4. **Deleted is a version.** It has the last content and `deleted: true`, so
   deleted code stays searchable, and a file that comes back goes on on the same
   node. AletheiaDB cannot update a node again after a retraction.
5. **A placement node per commit** (`HistoryCommit`, with its list of versions
   in `HistoryCommitPart` nodes) holds the line, the base, the time and the
   versions written. It is completed last, so a commit whose ingest was cut off
   is not there, and the next ingest writes it again.
6. **Time on a line only goes forward.** A version is valid from the committer
   date, or from one microsecond after the version before it when the clock went
   back. A date in the future counts as now. The records keep the real date.
7. **`CHANGED_IN` edges are not stored.** They were 58% of the records of
   flask's history, and say only which records are in the files that a commit
   changed. The placement lists those, and a read rebuilds the edges. A commit
   whose edges say anything else keeps them.
8. **A read gives the records of the ingested file.** Every reader works on the
   delta stream of ADR 0009, so the sink rebuilds exactly that stream. Lanes,
   exports, the daemon and the head view are unchanged, and tests compare them
   with a store of copies.
9. **A store has one layout.** The first ingest decides. Later ones, and
   `eg refresh`, go on the same way without the flag. A history as copies takes
   no versions, and the other way round.

## Consequences

- The engine answers a question about the past of a record by itself: a read of
  the node at a valid time gives its content then.
- A history takes less memory and disk where records change often. See
  [`docs/perf/ingest-baselines.md`](../perf/ingest-baselines.md).
- Known commits are checked, not written. If another extractor reads them
  otherwise, the ingest is refused (`history_versions_refused`), because its
  later deltas would not apply. Such a history needs a new store.
- A question reads only the versions that its answer shows
  ([ADR 0026](0026-reads-from-history-versions.md)).
- The daemon refuses records of commits that it does not hold: only `eg ingest`,
  `eg init` and `eg refresh` place commits.
- After `eg forget-repo` the store takes no further history.
- An ingest that was cut off can leave versions that no placement lists.
  Egregore never reads them, but a direct AletheiaDB query can see them.

## Later

Keep tasks, notes and other records as versions; convert a store of copies, then
make this the default.
