# ADR 0026: Reads Take From the Versions Only What They Show

## Status

Accepted, 2026-12-26. Applies to stores with versioned history (ADR 0025).
Stores of copies are read as before.

> **Update:** replaced by [The Database Is the Engine](the-database-is-the-engine.md).

## Context

ADR 0025 keeps the history of the code as AletheiaDB versions. Its reads gave
back the whole ingested record stream first, and each reader then rebuilt its
view from that. A question about the current code decoded every version of every
record. On tokio's 60 commits that took 3.4 GB for an answer of a few lines, and
each daemon tool did the same.

What a view shows follows from the lines alone: they say which commit changed
which record. A version does not have to be read for that.

## Decision

1. **Plan first, then read.** For a view of the history (the current code, a
   window, every commit), the command line gives the planner of ADR 0016 one
   entry for each stored change: its ID, its kind and its commit. The planner
   says which entries the view shows, and only those versions are read. It is
   the same planner that reads a graph file, so both follow one set of rules.
2. **A `CHANGED_IN` edge is a place in a list until it is shown.** These edges
   are most of a history. They are made, planned and dropped, and made again if
   the view shows them.
3. **The daemon tools walk the versions as they walk copies** (ADR 0024). A
   record has one node on each line, and the walk looks at all of them. The ID
   of a record says its kind, its path, its name and the ends of an edge, so the
   newest version is enough to decide. The walk picks IDs, and every version of
   a picked ID is read.
4. **The Browse list counts the nodes of a versioned history too.** Its pass
   over the store decodes no record, and each field that it matches is part of
   the ID of a code record, so one version of each is enough.
5. **When the plan cannot be sure, everything is read.** That is a store with a
   commit whose `Commit` node was cut off, and one where two repositories share
   a commit.

Tests compare each view with a rebuild of the whole store, in the same order. For
each question of the daemon tools they compare the records that are read with
those from a store of copies.

## Consequences

- Answers do not change. Time and memory do: see
  [`docs/perf/ingest-baselines.md`](../perf/ingest-baselines.md).
- Opening the store is now most of the memory of a small question. AletheiaDB
  holds the newest version of each record in memory.
- An export and a read of every commit still decode every version.
