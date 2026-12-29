# `eg scan-history` — Replay Git History, Optionally Through a Commit Window

**Issues:** history replay (MVP); #256 — _scope history replay to a commit
window, not always full history_

---

## Overview

`eg scan-history <repo> --out <history.jsonl>` replays a repository's Git
history into deterministic temporal graph records (`Repository`, `Commit`,
`Change`, …). With no window flags it replays **full history** — every commit
reachable from `HEAD`. It writes per-commit deltas (see
[Per-commit deltas](#per-commit-deltas)).

```sh
eg scan-history . --out history.jsonl
```

After writing the JSONL, `eg scan-history` also builds the sidecar index
`<out>.idx` (issue #447) — see [`index.md`](index.md). A history graph's
index records `has_temporal_history`, so the query loader keeps its
cold-scan fallback for history stores; the sidecar still certifies the
graph's validity and freshness. A `--resume-from` run that replays new
commits rebuilds the index; a zero-new-commit resume writes no graph and
builds no index. The build is best-effort (a failure warns on stderr,
never fails the replay); pass `--no-index` to skip it.

Three window flags scope the replay to a subset of commits. At most one
window form may be given:

```sh
# The 50 most-recent commits reachable from HEAD.
eg scan-history . --out recent.jsonl --max-commits 50

# Commits at or after an RFC 3339 instant (inclusive).
eg scan-history . --out since.jsonl --since 2026-01-04T00:00:00Z

# A revision range: <from> excluded, <to> included.
eg scan-history . --out range.jsonl --from v1.2.0 --to v1.3.0
```

The replay stays read-only: every command is Git plumbing run with
`GIT_OPTIONAL_LOCKS=0` — no checkout, no index writes, no working-tree
mutation (see [`history-safety.md`](history-safety.md)). Window bounds are
pushed down into `git rev-list` itself, so the walk cost scales with the
window rather than total history depth.

## Window forms

| Flag | Meaning | Defaults |
|------|---------|----------|
| `--max-commits N` | The N most-recent commits reachable from `HEAD` (N ≥ 1). Output stays oldest-to-newest. | — |
| `--since <RFC3339>` | Commits whose committer time is at or after the instant (**inclusive**). The instant must be valid RFC 3339 **with an explicit offset** — a bare date is rejected. Offsets are normalized to UTC (`2026-01-04T02:00:00+02:00` ≡ `2026-01-04T00:00:00Z`). | — |
| `--from <rev> [--to <rev>]` | Git-style range: `<from>` **excluded**, `<to>` **included**. | `--to` defaults to `HEAD` |
| `[--from <rev>] --to <rev>` | With only `--to`: everything reachable from that revision. | — |

`--max-commits`, `--since`, and the `--from`/`--to` pair conflict pairwise:
giving more than one window form is an error.

## The `HistoryReplayWindow` node

Every **windowed** replay records its resolved window as a stated,
deterministic, queryable graph fact — one `HistoryReplayWindow` node,
attached to its `Repository` by a `CONTAINS` edge (citable, never an orphan,
accepted by `eg validate`). Windowed replays record **no** history-replay
tip, so a plain `--resume-from` refuses them. `--extend-window` goes on from
one (see [below](#go-on-from-a-window---extend-window)).

```json
{"record_type":"node","kind":"HistoryReplayWindow","id":"codegraph:v10:…",
 "history_replay_window":{
   "window":"count",
   "selected_commit_count":50,
   "max_commits":50,
   "oldest_commit_sha":"<sha>",
   "newest_commit_sha":"<sha>"
 },
 "schema_version":10, …}
```

Only the fields that apply to the window form are serialized — the other
optional fields are **omitted**, not `null` (a `since` window carries
`since_instant` instead of `max_commits`; a `range` window carries
`from_rev`/`to_rev`/`from_sha`/`to_sha`).

Field notes:

* `window` is one of `"count"`, `"since"`, `"range"`.
* `since_instant` is the `--since` value normalized to UTC `Z` form.
* `from_rev` / `to_rev` are the operator-supplied revs as given (`to_rev`
  is `"HEAD"` when `--from` was given alone); `from_sha` / `to_sha` are the
  resolved commit SHAs.
* `selected_commit_count` is always ≥ 1 — an empty window is rejected before
  any record is emitted.

A windowed graph is **referentially closed**: it passes `eg validate` and
ingests into an embedded store like a full replay. Commit ancestry
(`PARENT_OF`) is recorded only between two replayed commits. The parents of
the window's oldest commit (and of any merge whose other side falls outside
the window) are never replayed, so no `PARENT_OF` edge is minted from them;
those parent SHAs stay on each commit's `temporal.git_parent_commits` field,
and the window node above records where history was cut. A full replay keeps
every parent edge and is unchanged.

A window may end before the checkout HEAD (`--to v1.3.0`). Current-state
queries over it answer for the window's newest commit, not for the checkout:
see [`corpus-modes.md`](corpus-modes.md#a-window-that-leaves-head-out).

The payload carries no paths or PII (window kind, counts, SHAs, revs, one
UTC instant), so the node is redaction-exempt deterministic code-graph data,
classified `SourceDerived` for trust and `CodeGraph` for blind-spot analysis.

## The `HistoryReplayTip` node and `--resume-from`

Every **full, unwindowed** replay ends at a named frontier: one
`HistoryReplayTip` node, attached to its `Repository` by a `CONTAINS` edge,
recording the newest commit covered and how many commits the replay covered.
(This is why full-replay output is no longer byte-identical to pre-#224
replays — the tip node is new. Windowed replays are unchanged.)

```json
{"record_type":"node","kind":"HistoryReplayTip","id":"codegraph:v10:…",
 "history_replay_tip":{
   "repository_id":"<repository id>",
   "tip_sha":"<full SHA of HEAD>",
   "covered_commit_count":150,
   "tip_committed_at":"2026-01-03T00:00:00Z"
 },
 "schema_version":10, …}
```

The tip ID folds in only the repository identity
(`stable_id(["node","history-replay-tip",repository_id])`), so a resumed
replay replaces the previous tip in place — every store holds exactly one
tip per repository. Like the window node, the tip is redaction-exempt
deterministic code-graph data, classified `SourceDerived` for trust and
`CodeGraph` for blind-spot analysis.

`--resume-from <frontier.jsonl>` replays **only the commits that landed
after the frontier's tip** and merges them with the frontier's records:

```sh
$ eg scan-history . --out current.jsonl --resume-from prior.jsonl
{"processed":10,"skipped":150}
```

`processed` counts the commits read from Git in this run; `skipped` counts
the commits the frontier already covered. The merged output is
**byte-identical** to a fresh full replay, and a zero-new-commit resume is a
no-op: `--out` is not written at all (left untouched, preserving its mtime),
while the `{"processed":0,"skipped":N}` report still prints.

Rules:

* `--resume-from` cannot be combined with any window flag
  (`resume_with_window`).
* The frontier file must be readable JSONL, or the run fails with
  `invalid_frontier`.
* The frontier must carry a tip for the repository being scanned, or the run
  fails with `no_resume_point` (a plain `scan` graph is not a frontier, and a
  windowed replay is one only with `--extend-window`).
* Resume points never cross repository identities
  (`repository_identity_mismatch`), even inside a shared multi-repo store.
* If the stored tip is no longer an ancestor of `HEAD` — the history was
  rewritten by a force-push or rebase — the run fails with
  `history_rewrite_detected`; resuming would fork the timeline, so the
  documented recovery is a full replay without `--resume-from`.
* The run must walk the history as the frontier did: `--first-parent`
  exactly when the frontier's tip says `first_parent: true`, or the run
  fails with `history_walk_mismatch` (see below).
* A first-parent frontier's tip must be on the first-parent chain of `HEAD`,
  not only an ancestor of it, or the run fails with `history_tip_off_trunk`.

Every failure prints exactly one machine-readable JSON line on stderr and
exits 2 without writing partial output. The tip check (`merge-base
--is-ancestor`) and the range replay (`rev-list <tip>..HEAD`) read only
committed Git objects; the checkout is never mutated.

### Go on from a window: `--extend-window`

```sh
eg scan-history . --first-parent --max-commits 50 --out window.jsonl
# …3 new commits later
eg scan-history . --first-parent --resume-from window.jsonl --extend-window --out window.jsonl
```

The window keeps its oldest commit and grows by the new commits. The output is
byte-identical to a fresh `--max-commits 53`, so only the new commits add
records. A new `--max-commits 50` would start three commits later, and its
first commit is a full copy of the tree.

It needs `--first-parent`, and exactly one count window that was made with it.
Any other frontier without a tip fails with `no_resume_point`, and so does a
window made with `--raw-literals` that this run would redact: replay the window
instead. A window of another repository identity fails with
`repository_identity_mismatch`. A full frontier resumes as it does without the flag.

## The first-parent walk (`--first-parent`, issue #651)

By default the replay walks every commit reachable from `HEAD` in topo order
and delta-encodes each commit against the commit it replayed just before
(see "Per-commit deltas" below). On a history whose branches fork from an
old trunk and merge late, as agent fleets make them, that commit is often
not a parent: the replay jumps between unrelated trees, and each jump
re-emits most of the tree. On `autumn-foundation/littleguy`, a 10-commit
topo window wrote 600,853 records (693 MB) and peaked at 3.2 GiB; one merge
alone wrote 213k records against a base that was its second parent, and a
2-file merge wrote 28k.

`--first-parent` replays only the first-parent chain of `HEAD`:

```sh
eg scan-history . --out trunk.jsonl --first-parent
eg scan-history . --out recent.jsonl --first-parent --max-commits 50
```

* Each commit's delta base is its first parent, so a merge costs what it
  brought into the trunk.
* A merge's `Change` records are its diff against its first parent only.
  The default walk lists its diff against every parent (`diff-tree -m`),
  and against the second parent that is everything the trunk gained since
  the branch forked.
* Side-branch commits are not replayed. A merge's other parents get no
  `PARENT_OF` edge (as a window's cut parents do); their SHAs stay on
  `temporal.git_parent_commits`.
* A window counts first-parent commits: `--max-commits 50` is the 50 newest
  trunk commits.
* The tip and any window node carry `"first_parent": true`, and a
  first-parent window node has its own ID. A default replay writes no
  `first_parent` key, so its bytes do not change.
* The head commit's tree facts are the same under both walks (pinned by
  `tests/integration/history_first_parent.rs`); only the per-commit history
  between them differs.

Measured on `littleguy` at `69ac3a68` (1,069 commits, 240 on the trunk),
dev build, peak RSS from `getrusage`:

| run | records | JSONL | peak RSS |
| --- | ---: | ---: | ---: |
| topo, `--max-commits 10` | 600,853 | 693 MB | 3,202 MiB |
| `--first-parent --max-commits 10` | 289,098 | 304 MB | 2,824 MiB |
| `--first-parent --max-commits 50` | 419,507 | 464 MB | 2,512 MiB |
| `--first-parent`, all 240 trunk commits | 1,103,128 | 1,290 MB | 2,527 MiB |

The peak stays at about one tree (one `littleguy` snapshot alone takes
about 2–3 GiB), flat in the number of commits.

The `eg serve` code feed always replays this way (see
[`serve.md`](serve.md#the-code-feed-feedcode-and-feedstatus)).

## Failure diagnostics

A conflicting, empty, or unparseable window fails with **non-zero exit**,
**exactly one** machine-readable JSON line on **stderr**, and **no partial
output** — the `--out` file is only written after the complete graph
serializes successfully.

```sh
$ eg scan-history . --out out.jsonl --max-commits 2 --since 2026-01-04T00:00:00Z
{"code":"conflicting_window","message":"only one of --max-commits, --since, or --from/--to may be given"}
$ echo $?
2
```

| `code` | When |
|--------|------|
| `conflicting_window` | More than one window form given. |
| `invalid_window` | `--max-commits` is not a positive integer, or `--since` is not valid RFC 3339. |
| `unresolvable_rev` | `--from` / `--to` does not resolve to a commit. |
| `empty_window` | The window selects no commits (e.g. a `--since` in the future, or an empty range). |
| `history_walk_mismatch` | `--resume-from` with a frontier of the other walk: `--first-parent` given for a topo frontier, or left out for a first-parent one. |
| `history_tip_off_trunk` | `--first-parent --resume-from` with a frontier whose tip is not on the first-parent chain of `HEAD`: it was made on a branch that merged as a later parent. A fresh first-parent replay never visits that tip, so the recovery is a full replay. |

The pre-existing `git_unavailable`, `not_a_git_repository`, and
`git_history_unreadable` diagnostics are unchanged.

### Partial clones

`eg` never downloads Git objects: a repository's `.git/config` would choose
the host and the programs of that download. Replay reads every commit's
source, so in a partial clone (`git clone --filter=blob:none`) it fails on the
first object that is missing. Fetch the missing objects yourself, then replay:

```sh
git fetch --refetch --no-filter origin
```

## Per-commit deltas

Replay computes the **whole tree's state at every commit**, but it writes only
what changed. (Since ADR 0014 it also *derives* only what changed: unchanged
files keep their cached records, and only files whose blob or per-commit
context changed are re-extracted and re-derived. The output is byte-identical
to a full rebuild; see [ADR 0014](../adr/0013-unit-cached-history-replay.md).) A commit's records are compared, by stable ID, with the records of the
commit replayed just before it (temporal provenance and producer aside): an
unchanged record is left out, a changed or new one is written stamped with the
commit, and the IDs that disappeared are listed on the commit's `Commit` node
in a `history_delta` marker:

```json
"history_delta":{"base_commit":"<previous replayed commit>","retired":["<id>", "..."]}
```

The first replayed commit has no `base_commit` and writes its whole tree. A
commit's full state is the base commit's state, minus `retired`, with the
commit's own records put in place of the records of the same ID.

Readers rebuild that state before they answer. A history lane, a pinned
read (`--at`, `--as-of`) or an `--all-history` read gets each commit's full
state, each carried record stamped with the commit it is carried to, which is
exactly what a full-copy replay wrote, but only at the commits and of the
record kinds the read needs, within a record budget
([ADR 0016](../adr/0016-history-windows-and-budgets.md), `--max-commits`,
`--commits-since`, `--history-budget` on `eg query`). A current-state lane with none of those
flags reads the *head view* instead ([ADR 0015](../adr/0015-head-view-history-reads.md)):
the full state at `HEAD` plus the last version of every deleted node, which
answers it identically in about one tree's memory, streamed from a `--graph`
file without holding it. `EGREGORE_HISTORY_VIEW=every` forces the full
rebuild. So `--at`, `--as-of`, HEAD-anchored lanes, `lifeline`, and
deleted-symbol rows answer as before. The rebuild is idempotent, so a full-copy graph from an older replay
still reads unchanged, and `eg export` writes the stored deltas back out.

Ingest writes only the deltas. An edge stamped with a commit at which one of
its endpoints did not change resolves to that endpoint's version live at the
commit (the nearest earlier version on the chain, unless the endpoint was
retired in between).

A resumed replay (`--resume-from`) encodes its first new commit against the
frontier's tip; a frontier written before deltas starts a new chain with a
full first commit. A rewritten history replayed into the same store branches
from the shared prefix, and each branch rebuilds on its own. The history lanes
then answer about HEAD's branch ([corpus modes](corpus-modes.md#two-lines-of-one-repository)).

A windowed replay (`--max-commits`, the `eg serve` code feed's bound) roots
its chain at the window's first commit. When the window moves, that commit is
written again as a full copy with an empty marker, so its `Commit` node is
stored twice at one commit; an edge that names it resolves to the newest
write at that commit.

The format change bumped the code-graph `SCHEMA_VERSION` to 12: a v11 reader
would take the deltas for sparse snapshots, so it refuses them instead. See
[ADR 0009](../adr/0009-per-commit-history-deltas.md).

Honest limit: two repositories ingested into one store that share a commit
SHA (a fork and its upstream) route each record stamped with a shared commit
by its owning repository, found by walking edges from each `Repository` node.
A record no edge reaches from exactly one repository is applied to both
chains. The same check runs when the other repository's replay is a legacy
full copy with no marker: its records stay as stored. With different replay
windows over shared SHAs (say upstream replayed A→B→C and the fork only C→D),
ingest keeps each `Commit` node's marker and resolves an unchanged endpoint
through the longest chain that reaches the edge's commit; if two chains
disagree, the endpoint is left unresolved instead of guessed.

Only replay-owned code facts are carried from commit to commit. A record that
another command stamped with a chain commit, such as a `capture-bench`
`BenchmarkRun` or a commit-pinned agent-memory evidence edge, stays at its own
commit.

## Memory: replay streams commit by commit (issue #519)

Output used to grow with commits × tree size: on Egregore's own repository one
commit is about 527k records / 624 MB of JSONL, three quarters of it ambiguous
`CALLS` fan-out. Per-commit deltas (above) cut that to the records a commit
changes.

Replay no longer holds that output in memory. Each commit is replayed into its
own batch, redacted, and appended to an unstamped spill file in a temporary
directory beside `--out`; the spill is then producer-stamped and fed through a
bounded external sort (128 MiB runs) whose sorted runs are k-way merged into
`--out`, replacing it atomically. Peak memory is one commit's records plus one
sort run, flat in the number of commits (measured on this repository: 4.3 GB
for 5 commits, where 3 commits used to be OOM-killed at 13.9 GB). The price is
disk and time: peak disk is about twice the output size, and every line is
serialized twice.

The streamed deltas, rebuilt to every commit's full state, are byte-identical
to the in-memory replay → redact → sort for every window form (pinned by
`tests/integration/history_streaming.rs`).

`--resume-from` streams too (issue #651). It reads the frontier three times:
once for the tip, the delta chain (a few fields per record), the languages and
a redaction check; once to fingerprint the records of the tip state; and once
to stamp each prior record with the new producer into the external sort, with
the new commits, replayed and delta-encoded one at a time, merged in. Its
memory is the chain fields plus one new commit's tree, not the frontier: on
`littleguy` a resume of 3 trunk commits from a 1.29 GB frontier peaked at
2,753 MiB in 147 s, byte-identical to a fresh replay, where the in-memory
resume passed 6,986 MiB before it finished parsing. Three frontiers still
resume in memory, with the same bytes: one of several repositories, one whose
delta chains share a commit SHA with an unmarked commit, and one written with
`--raw-literals` that a run without it redacts.

## Determinism

A fixed repository plus a fixed window produces **byte-identical** output
across runs: commit order, node IDs, the window/tip payloads, and the
transaction time (derived from `HEAD`'s committer date, not wall-clock) are
all stable.
