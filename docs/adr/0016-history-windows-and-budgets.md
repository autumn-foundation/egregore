# ADR 0016: History Reads Are Windowed, Targeted and Budgeted

## Status

Proposed, 2026-12-15. Follow-up to [ADR 0015](0015-head-view-history-reads.md),
which moved current-state lanes to the head view but left every other read of a
`scan-history` graph rebuilding every commit.

> **Update:** this is about graph files now (`--graph`). A lane over a store needs no budget
> ([The Database Is the Engine](the-database-is-the-engine.md)).

## Context

After ADR 0015, three kinds of read still rebuilt every commit's full state
(`HistoryView::EveryCommit`):

- history lanes: `churn`, `recency`, `coupling`, `lifeline`, `ownership`,
  `deltas`, `public-api-deltas`;
- any lane pinned to a commit (`--at`, `--as-of`);
- `--all-history` reads.

One commit of Egregore's own tree is about 566k records, 76% of them `CALLS`
edges, and the rebuild clones a record for every commit it is live at. Over
the repository's 646 commits that is several hundred million records: every
one of these reads ran out of memory, and nothing told the user why or what to
do instead.

Measured cost: a rebuilt record costs about 9 KB of resident memory (the
record, its temporal metadata, and its line key for file order).

## Decision

### 1. A windowed rebuild

`HistoryView::Window(HistoryWindow)` rebuilds each commit's state only at the
commits a `CommitFilter` selects, and only the record kinds a `RecordClasses`
keeps:

| Filter | Selects | Used by |
| --- | --- | --- |
| `All` | every commit | history lanes, `--all-history`, any other read |
| `Latest(N)` | the newest N commits of each repository (committer time, ties by SHA) | `--max-commits N` |
| `Since(t)` | commits at or after `t` | `--commits-since t` |
| `Pinned(prefixes)` | commits whose SHA starts with a prefix (every match, so ambiguity stays visible) | `--at <sha>` |
| `AsOf(t)` | commits at or before `t` | `--as-of t` |
| `Range{base, head}` | ancestors of `head` that are not ancestors of `base`, plus `base`, `head` and every parent of a range commit | `deltas`, `public-api-deltas` |

A copy stamped with an unselected chain commit is left out, as if history
began at the window. The targeted filters (`Pinned`, `AsOf`, `Range`) also keep
each commit's own topology records (`Commit` nodes, `PARENT_OF` edges) so a
lane still resolves prefixes, reports ambiguity, and walks ancestry exactly as
over the full rebuild, and each stored `File` node version once, at the commit
that wrote it, so `file` / `locate` still tell a path absent at the pinned
commit (`file_absent_at_point`) from one history never had (`unknown_path`).
Records another producer stamped with a chain commit (semantic-drift
measurements, benchmark runs) are stored once and never copied, so a targeted
read keeps them all and the lane filters rows to its commits: `deltas` still
tells a store with no drift measurements from one with none in the range.
A range resolves within each repository on its own: two repositories of one
store can share SHAs, and each keeps its whole `base..head` range.

`RecordClasses` lists node kinds and edge labels; tombstones are always kept,
and a `CONTAINS` edge is kept only when it points at a node of a kept kind
(most containment edges tie files to panic-risk sites). History lanes declare
what they read (`src/cli/history_window.rs`, `lane_classes`):

- `churn`, `coupling`, `ownership`: `Repository`, `File`, `Commit`, `Change`
  nodes; `CONTAINS`, `CHANGED_IN`, `PARENT_OF` edges.
- `recency`, `lifeline`, `deltas`: `Repository`, `File`, `Commit`, `Module`,
  `Symbol` nodes; `CONTAINS`, `DEFINES`, `PARENT_OF` edges.
- `public-api-deltas`: the `deltas` set plus `Import` nodes and `CALLS`,
  `IMPORTS` edges.

### 2. Which read a command makes

`eg query` resolves one `HistoryRead` before loading
(`history_window::resolve_history_read`):

1. A head-view lane (ADR 0015 allow-list) reads the head view. A window flag on
   it is refused (`history_window_not_applicable`): the head view never
   rebuilds past commits.
2. `--max-commits N` or `--commits-since t` (global options of `eg query`)
   select `Latest` or `Since`. Both at once is `conflicting_history_window`;
   a malformed value is `invalid_history_window`.
3. A lane that needs only the commits it names uses its targeted filter (a hex
   `--at`, a parseable `--as-of`, a hex `deltas` range), with or without a
   window flag. Anything else reads the window, or `All`, so the lane reports a
   bad selector itself.
4. A window flag is checked against the store before the rebuild
   (`history_delta::window_gap`, issue #627). If the window leaves out a stored
   commit the query names, the read is refused
   (`commit_outside_history_window`); if it leaves out every stored commit, it
   is refused too (`empty_history_window`). Both exit 2.

Until issue #627 a window replaced the targeted filter, so
`symbol X --at <old sha> --max-commits 20` answered `no_match` for a symbol
that existed there. Intersecting the two filters was rejected for `--as-of`: a
symbol last seen before the window would still be answered as absent.

### 3. A budget, checked before anything is built

The planner counts the records a read would emit (`HistoryReadPlan::emitted`,
`history_delta::planned_emission`) from a light first pass over the graph
(about 1.2 GB for Egregore's 3.6M stored records). Past the budget the read is
refused with exit code 2 and the envelope

```json
{"ok":false,"error":{"code":"history_read_over_budget","emitted":9380697,"budget":1000000,"message":"…"}}
```

The default budget is 1,000,000 records (about 9 GB); `--history-budget N`
changes it. The message suggests a window only for a read a window can narrow.
The head view is never budgeted: it is already the smallest read.

### Invariants

- A targeted read or a class-narrowed read never changes an answer:
  `tests/integration/query_history_windows.rs` runs more than 80 lane
  invocations (pinned, as-of, ranges, history lanes, `--all-history`) as
  shipped and under `EGREGORE_HISTORY_VIEW=every`, over `--graph` and over a
  store, and requires byte-identical exit code, stdout and stderr.
- A window equals the full rebuild cut to the selected commits:
  `history_delta::tests::a_window_is_the_full_rebuild_at_the_selected_commits`
  checks every filter and class narrowing against an oracle built from
  full-copy commits (400 random histories), and that the streaming plan and
  `planned_emission` agree with the in-memory rebuild.
- A window never changes a targeted read's answer: it is byte-identical to the
  read without the flag, or refused
  (`a_window_holding_the_named_commits_answers_as_no_window`,
  `a_window_that_leaves_out_a_named_commit_is_refused`). `window_gap` is
  checked over 200 random histories.
- A refusal happens before the second pass: no rebuilt record is allocated.

## Consequences

- On Egregore's full history: `symbol --at <sha>` answers in 61 s at 5.7 GB;
  `recency --max-commits 20` in 42 s; an over-budget read is refused in under
  80 s at about 1.2 GB. All ran out of memory before.
- Windowed answers are answers about the window (see the amendment below): `churn --max-commits 20`
  counts changes in those 20 commits, and a function deleted before the window
  has no lifeline in it. The flags say so; they are never applied silently.
- `locate --at` now cites only the pinned commit's copies in its context
  bundle; before, it listed every commit's copy of each context record.
- Still open: the store path (`--data-dir`) reads every stored record before
  planning, and every rebuilt copy is a full clone. Sharing copies (reference
  counting) would cut the per-record cost, and history lanes that only compare
  consecutive commits could read the deltas directly instead of rebuilt state.

## Amendment, 2026-12-22: the window is disclosed (issue #628)

The first version printed nothing about the window, and lanes that compare a
commit with its parent took the window's first commit for a change.

- Every windowed answer carries a `history_window` object, and a read that left
  commits out discloses `corpus_mode: windowed_union`. `coupling` echoes
  `window_latest` / `window_since`. A read of only the commits it names ignores
  the window, so it has none to disclose.
- A commit whose parent is not indexed proves nothing about what changed there.
  `recency` and `who` give a bound, `lifeline` says `in_window_at_start`, and
  `origin` refuses. The test is the missing parent, not the flag, so a graph
  from a windowed `scan-history` gets the same treatment.
- Rejected: also rebuilding the parents of the window's first commits, to
  compare against them. In a merge-heavy history most side branches fork before
  the window, so it could double a read whose purpose is to be small.
