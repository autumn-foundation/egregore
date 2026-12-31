# ADR 0015: Current-State Lanes Read the Head View of History

## Status

Proposed, 2026-12-15. Follow-up to [ADR 0009](0009-per-commit-history-deltas.md)
(per-commit deltas), whose readers still rebuilt every commit's full state.

> **Update:** this is about graph files now (`--graph`). A store has the code of now by an index
> ([The Database Is the Engine](the-database-is-the-engine.md)).

## Context

ADR 0009 shrank what `scan-history` writes, but every reader rebuilt the full
state of every commit before answering (`history_delta::materialize`). A
`--graph` read held the whole file plus one copy of the tree per commit. On
Egregore's own history (646 commits, a 4.6 GB graph with 3.6M stored records)
any query ran out of memory; so did a 3-commit graph (705 MB) at 13.6 GB.

Most lanes do not need those copies. A current-state lane over a history graph
is HEAD-anchored by default (`docs/cli/corpus-modes.md`): it keeps the IDs live
at HEAD, picks their HEAD version, and answers deleted code from the last
version before it was removed. The per-commit copies in between are read and
then discarded.

## Decision

### The head view

A delta-encoded history graph can be rebuilt under two views
(`history_delta::HistoryView`):

- **EveryCommit** (unchanged): every commit's full state.
- **Head**: each stored version once, stamped with the last commit it is live
  at, kept only when that commit is a chain tip (the replayed `HEAD`), or when
  the next commit retires its ID and the record is a node or a containment
  edge (`CONTAINS`, `DEFINES`). Versions a later commit replaced are left out,
  and so are the other retired edges (calls, imports, references, change
  links): they describe code that no longer exists and HEAD-anchored lanes
  never read them.

So the head view is the full state at HEAD plus the last version of every
deleted node and the edges that place it in its file and repository. That is
what keeps deleted code searchable (`status: deleted` rows with a `commit`
basis) and nothing more.

*Amended 2026-12-28 (issue #779).* A store can hold several branches, so a
chain has several tips and `HEAD` need not be one of them. The full state is
taken at the commit that the `Repository` node is stamped with. At the other
tips, as at a retirement, only nodes and containment edges are kept. An ID that
`HEAD` has appears once, at `HEAD`: a version of it from another branch, or from
before it was deleted and came back, is left out. When the stamped `HEAD` is
not in the graph (a window that ends before it, issue #616), each tip still
counts as `HEAD`.

### Which reads use it

`eg query` selects the view once per command (`head_view_eligible` in
`src/cli/mod.rs`): a current-state lane with no `--at`, `--as-of`,
`--tx-as-of` or `--all-history` reads the head view. Everything else (history
lanes such as `lifeline`, `churn`, `deltas`; pinned and union reads; every
non-query command) keeps the full rebuild. The list is an allow-list: a new
lane reads every commit until it is added with an equivalence test.
`EGREGORE_HISTORY_VIEW=every` forces the full rebuild for any read.

### Streaming

A `--graph` read of a history graph never holds the file. A byte scan looks
for a delta marker; without one the file is read as before. Otherwise a first
pass decodes a few fields per record (`ChainStub`); the same chain logic, made
generic over `ChainRecord`, plans the view (`HistoryReadPlanner`); a second
pass decodes only the lines the plan keeps. Graphs whose chains share commit SHAs across
repositories need ownership routing over every edge and fall back to the
in-memory head view. A `--data-dir` read applies the same view to the store's
physical records (`read_all_records_with_view`).

### What each pass checks

The first pass checks every line for JSON syntax, its schema version, and the
fields a plan reads: `record_type`, `id`, `kind` or `label`, `domain`,
`source`, `target`, `deleted_id`, `temporal` and `history_delta`. A fault
there fails the read with the error and line number of a whole-file read
(`HistoryReadPlanner::push_line` decodes such a line whole, for its error).
The second pass checks every field of the lines it keeps. A window scoped with
`--repo` also reads `Repository` nodes and tombstones whole, to resolve the
name.

So a mistyped or missing field that no plan reads (a `summary`, a `span`), on
a line the view drops, does not fail the read. `eg validate` is the complete
check of a graph file.

*Amended 2026-12-22 (issue #652).* At first the first pass decoded and
validated every record in full, to report the same errors as a whole-file
read. That was more than half of the instructions of an answer, about 90% of
it spent on records the view then dropped, and it grew with the length of the
history while the answer grows with the tree. A dropped record's other fields
never reach an answer, so checking them bought nothing but the error.

### Invariants

- **I1 (same answers).** For every lane on the allow-list, output under the
  head view is byte-identical to output under the full rebuild.
  `tests/integration/history_head_view.rs` runs every listed lane both ways
  over `--graph` and `--data-dir` on a history that edits, deletes, re-adds
  and moves code.
- **I2 (definition).** The head view equals its definition computed directly
  from the full-copy commits (property tests over random histories,
  `head_view_is_the_tip_state_plus_the_last_version_of_each_retired_id`, and
  over random branches with any commit as `HEAD`,
  `head_view_is_the_state_at_the_stamped_head_of_a_branched_history`).
- **I3 (streaming = in memory).** The streaming plan equals the in-memory head
  view, record for record and in order
  (`the_streaming_plan_equals_the_in_memory_head_view`).
- **I4 (stub from line = stub from record).** The stub read from a line equals
  the stub of the record it decodes to, for every node kind and edge label
  (`a_stub_read_from_a_line_equals_the_stub_of_its_record`).

Two lanes did not meet I1 at first, because they did not HEAD-anchor at all:
`orient` counted every commit's copy of every symbol (37 symbols in a file
that has 12), and `locate` listed every historical version of the located
file while disclosing `head_anchored`. Both now read the HEAD-anchored corpus
(`query::head_anchored_view`), as `context` and `subsystem` already did
(#558), so their answers over a history graph change to the HEAD answer.

## Measured

Egregore's full history graph (646 commits, 4.6 GB, 3.6M stored records),
release build, 4 cores:

| Query | Before | After |
| --- | --- | --- |
| `query symbol history_delta::materialize` | out of memory (killed at 13.4 GB) | 54 s, 6.6 GB peak |
| `query orient` | out of memory | 52 s, 6.6 GB peak |
| `query who-imports crate::adapters` | out of memory | 49 s, 6.6 GB peak |

The view keeps 658,733 of 3,613,154 stored records. The first pass holds
about 1 GB of stubs; the rest is the kept records as `GraphRecord`s.

## Consequences

- History graphs from a full `eg init` are usable for the default lanes.
- `--data-dir` reads still load the store's physical records before the view
  is applied, so a store holding a long history still needs memory for its
  stored deltas. Streaming the store read is follow-up work.
- History lanes and `--all-history` still rebuild every commit; bounding them
  to the commits they ask for is the next step.
- A `GraphRecord` costs about 10 KB in memory here, so even the head view of
  a large repository is several GB. Shrinking the record (it is 3.5 KB
  inline) would help every reader.
