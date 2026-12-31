# ADR 0020: The Daemon Keeps the Head View and Rebuilds Only What a Verb Names

## Status

Accepted, 2026-12-22 (issue #638). Extends [ADR 0015](0015-head-view-history-reads.md)
and [ADR 0016](0016-history-windows-and-budgets.md), which covered `eg query`,
to the `egregored` query verbs.

> **Update:** the daemon is gone, replaced by [The Database Is the Engine](the-database-is-the-engine.md).

## Context

A `scan-history` ingest stores one commit's changes per commit (ADR 0009). The
daemon rebuilt every commit's full state from them before answering any verb.
On the 300-commit benchmark store that rebuild was 8.3 of the 13.0 billion
instructions of a `symbol_by_name` request, and it grew with the number of
commits, not with the answer.

Two earlier changes reduced how often it ran and what waited for it: the
rebuilt copy was kept until the next write (#646), and the rebuild moved out
of the store lock (#637). The first read after each write still paid for it,
a daemon under steady writes paid for it on almost every read, and the kept
copy held one version of every record per commit in memory.

The current-state verbs also answered from it directly: `symbol_by_name` over
a history store returned one row per commit, without saying which row is the
current code or that a symbol no longer exists.

## Decision

1. **The daemon keeps two reads per write generation**: the records as they are
   stored, and the head view of them (ADR 0015: the state at HEAD plus the last
   version of everything deleted before it). The every-commit rebuild is never
   made or kept as a whole. The code is `src/daemon/snapshots.rs`.

2. **Current-state verbs answer from HEAD.** `symbol_by_name`, `file_defines`,
   `observations_for_symbol` and `clone_classes` use the corpus rule of
   `eg query`: one HEAD version per live record when the store knows its HEAD.
   `symbol_by_name` and `file_defines` disclose it as `corpus_mode`.
   An unpinned `locate` reads the same corpus, and `resolve_record` checks its
   verdict against it, so a handle to deleted code is `dangling_handle`, or
   `drifted` under a pin.

3. **`symbol_by_name` marks deleted symbols.** A symbol the current code no
   longer has comes back after the live rows with `status: "deleted"` and the
   `deletion` object of `eg query symbol`. `all_history: true` asks for the
   previous answer, one row per commit.

4. **A question about past commits rebuilds only what it names**:

   | Question | Rebuilds |
   | --- | --- |
   | one name, path or record ID at any commit (`symbol_at_commit`, `resolve_record`, `symbol_by_name` with `as_of` or `all_history`, evidence links of a write) | the matching records, at every commit |
   | everything at one commit or instant (`locate`, `tests_for_symbol` with `at` / `as_of`, `as_of.valid_time` on the cross-domain verbs) | every record, at the commits it selects (ADR 0016) |
   | records that are never copied (drift measurements, embeddings) | nothing |

   `StoreHistory::rebuild` in `src/history_delta.rs` does both. It works out the
   commit chains once per generation.

### Invariants

- A partial rebuild is the full rebuild with the other records removed, in the
  same order: `history_delta::tests::a_partial_store_rebuild_is_a_subsequence_of_the_full_one`
  checks 200 random histories.
- The stored records give the same repository index as the full rebuild
  (`the_stored_records_give_the_same_repository_index`), so repository
  attribution needs no rebuild. The issue listed this as a blocker; it is not
  one, because a rebuilt copy adds no ID, edge or endpoint.
- The head view is built after the store lock is released, and a write's
  evidence checks never build it.
- The daemon and the local lanes give the same answers over one store:
  `tests/integration/daemon_history_reads.rs`.

## Alternatives considered

- **Keep only the cache of the full rebuild** (option 1 of the issue, landed as
  #646). It leaves the cost on the first read after each write, and the memory.
- **Keep one row per commit as the default of `symbol_by_name`.** It needs no
  answer change, but the daemon and `eg query symbol` keep disagreeing over the
  same store, and a caller cannot tell current code from deleted code.
- **Leave deleted symbols out.** Deleted code must stay searchable.

## Consequences

- Clients that read the per-commit rows of an unpinned `symbol_by_name` must
  send `all_history: true`. Stores without a delta-encoded history are
  unaffected, except that a symbol retired by `eg refresh` or a tombstone now
  answers as a deleted row where it was an empty answer.
- `file_defines` over a history store used to answer with no rows, because it
  only accepted file records that carry no commit. It now lists the file at HEAD.
- `eg query clones` over a history store grouped every commit's bodies, so a
  deleted copy counted as live. It now reads the same HEAD corpus as the verb.
- `as_of.valid_time` on the cross-domain verbs, `clone_classes` and the pinned
  forms of `locate` and `tests_for_symbol` still rebuild every commit up to the
  instant, on each request.
- Measurements: [`docs/perf/daemon-read-baselines.md`](../perf/daemon-read-baselines.md).
