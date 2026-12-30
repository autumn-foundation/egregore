# Corpus scope for query lanes (`corpus_mode`)

Query lanes read from a store that may hold a single scanned snapshot (`eg scan`)
or the full commit history of a repository (`eg scan-history`). Over a history
store there are two honest answers to "what does the graph contain right now?":
the state at the repository's current HEAD, or the *union* of every commit
snapshot. Issue #427 unified how lanes choose between them and made every lane
**disclose** the choice in its output envelope.

This page documents the contract once. Individual lane pages link here and note
only their own default.

## Envelope disclosure fields

Every Category-A (current-state code) and Category-B (history-analysis) lane
emits three fields in its summary envelope:

| Field | Type | Meaning |
| --- | --- | --- |
| `corpus_mode` | string | Which corpus the answer was computed over — one of the values below. |
| `corpus_mode_source` | string | How that mode was chosen — `default`, `explicit_flag`, or `selector`. |
| `corpus_disclaimer` | string | A one-line human description of the corpus, safe to surface verbatim. |

### `corpus_mode` values

| Value | Meaning |
| --- | --- |
| `head_anchored` | Records current at each repository's stamped HEAD commit (`source_snapshot`, issue #82). An edge or target removed at HEAD is **excluded**, and a record that survives to HEAD contributes exactly **one** observation, its HEAD version (or a later working-tree `eg refresh` write), never its earlier per-commit versions or their stale spans (issue #558). This is the default for current-state code lanes over a snapshot-bearing history store. |
| `union` | The union of all commit snapshots — no head anchoring. An edge or target removed at a later commit **still appears**. This is the by-design default for history-analysis lanes, and the opt-in (`--all-history`) view for the flipped code lanes. |
| `windowed_union` | The union of the commit snapshots inside a `--max-commits` / `--commits-since` window that left older commits out (issue #628). `union` always means every commit. |
| `commit_pinned` | A single commit's snapshot, selected by `--at <sha>` or `--as-of <instant>`. |
| `single_snapshot` | A snapshot-less store (a plain `eg scan`, a non-git filesystem-fallback scan, or a hand-built JSONL fixture with no `Repository.source_snapshot`): a keep-last-per-id current state, where head and union are the same set. Over `--graph`, a version that a later line of the same ID replaces is left out (issue #713), as a store read leaves it out; `--all-history` lists it. Log signatures and occurrence buckets are the exception: each version is one scan's observation, and all of them are read. |

#### A window that leaves HEAD out

`eg scan-history --to v1.3.0` (or any `--to` behind the checkout) stamps the
checkout HEAD, which `eg freshness` needs, but never replays that commit. No
history version can match it, so for such a repository "HEAD" in every
`head_anchored` lane means its **newest indexed commit** (issue #616): the
commit no other indexed commit descends from, latest committer date first when
there are several. The answers are those of the same window replayed with that
commit checked out, and deleted code is marked against that commit.

The stamped HEAD still applies when it is indexed, and when the store also
holds working-tree records of that repository (`eg scan`, `eg init`,
`eg refresh`): those describe the checkout, so an older window beside them
never brings back code the checkout no longer has.

#### A store that also holds another branch

One store can hold the history of several branches: ingest a feature branch,
check out `main`, and ingest again. `head_anchored` lanes then answer `main`,
the commit that the last ingest stamped, also when the other branch has newer
commits (issue #779). Code that only the other branch has is not live at HEAD:
`eg query symbol` returns it as a `status: "deleted"` row with the
`absent_at_head` basis, also when a commit of that branch removed it again: the
`commit` basis names only commits that lead to HEAD (issue #838).

#### Two lines of one repository

A store can hold two lines of one repository: a history from before and after a
force push, or two replayed windows with a gap between them. `recency`,
`churn`, `hotspots` and `clone-divergence` read one line of each repository
(issue #795), as `ownership` does:

- The **anchor** is the stamped HEAD when the read holds that commit, else the
  newest indexed commit as defined above. The length of a line never decides.
- Only the anchor and its indexed ancestors count. Changes on another line are
  not counted, and code that only another line has is not ranked.
- A window before a gap is left out too. The commits that would connect it to
  HEAD are not in the store, so nothing tells it from an abandoned line.
  Replay the missing commits to have it counted.
- The answer says what it left out: `off_line_commit_count` on the repository's
  `anchors[]` entry (`commit_ranges[]` in `churn`), and a note on the anchor
  line in text. The field is absent when every indexed commit is on the line.

`--max-commits` and `--commits-since` pick commits by date from every line. When
such a window holds no HEAD commit, the anchor is the newest commit in the
window.

### `corpus_mode_source` values

| Value | Meaning |
| --- | --- |
| `default` | No corpus flag or temporal selector supplied — the lane's default corpus for the store. |
| `explicit_flag` | An explicit `--at-head` or `--all-history` flag chose the mode. |
| `selector` | An `--at`/`--as-of` temporal selector chose the mode (always `commit_pinned`). |

> Note: a plain `eg scan` over a **git** working tree stamps a `source_snapshot`,
> so its store is snapshot-bearing. Lanes that read the union over a
> single-commit git scan therefore disclose `corpus_mode: "union"` (union of one
> commit == that one commit), not `single_snapshot`. `single_snapshot` appears
> only for a truly snapshot-less store.

## The `--at-head` / `--all-history` flag pair

Flipped current-state code lanes accept two plain boolean flags:

- `--all-history` — read the **union** of all commit snapshots (the pre-#427
  default). Discloses `corpus_mode: "union"`, `corpus_mode_source: "explicit_flag"`.
- `--at-head` — force the **HEAD-anchored** view explicitly. Same result as the
  default over a snapshot-bearing store, but `corpus_mode_source: "explicit_flag"`.

Mutual exclusion (all violations exit `1` with a machine-readable
`unsupported_combination` envelope on stdout):

- `--at-head` cannot be combined with `--all-history`.
- Neither `--at-head` nor `--all-history` can be combined with `--at`/`--as-of`
  (a temporal pin already selects a single-commit corpus).

`eg query symbol` and `eg query file` honor both flags, and refuse the same
combinations, with `--daemon` (issue #712). The daemon answers at HEAD unless
`--all-history` is given, so `--at-head` only makes that explicit. Rows carry the
corpus the daemon reports, so over a store that does not know its HEAD they say
`single_snapshot`, also with `--at-head`. The daemon returns at most 5,000 rows:
when more match, each row carries `result_complete: false` and `total_matches`,
and stderr carries a `daemon_row_limit` diagnostic. A running daemon that is too
old to support `--all-history` is refused with exit 1, never answered at HEAD.

## Per-category defaults

- **Current-state code lanes** default to `head_anchored` over a snapshot-bearing
  history store (and `single_snapshot` over a snapshot-less store). They answer
  "what does the code look like now?", so a symbol/edge removed before HEAD should
  not appear by default.
- **History-analysis lanes** are `union` **by design** — churn, coupling,
  lifelines, deltas, ownership, and recency are questions *about* history and must
  see every commit. They carry the disclosure fields for transparency but expose
  no `--at-head`/`--all-history` flags.

## Which lanes are in which category

| Category | Lanes | Corpus behavior |
| --- | --- | --- |
| **Flipped + flagged** | `deps`, `transitive-callers`, `transitive-callees`, `path`, `who-imports`, `change-impact`, `cycles`, `evidence-path`, `context`, `subsystem`, `task`, `symbol`, `symbols`, `file`, `failures`, `unsafe-sites`, `unwrap-expect`, `debt-markers` | New default `head_anchored`; `--all-history` opts into `union`; `--at-head` forces head. |
| **Head-anchored (already)** | `public-api`, `unreferenced`, `at`, `locate`, `who` (who-changed), `undocumented`, `verification-coverage` | HEAD-anchor by default; disclose `head_anchored` (or `single_snapshot`); `--at`/`--as-of` pin a commit. |
| **History-analysis (union by design)** | `churn`, `coupling`, `lifeline`, `deltas`, `public-api-deltas`, `ownership`, `recency`, `changes` | Union by design; disclose `union`. No corpus flags. |

With issue #456 the last latent Category-A lanes (`change-impact`, `cycles`,
`evidence-path`, `context`, `subsystem`, `symbol`, `failures`, `unsafe-sites`,
`unwrap-expect`, `debt-markers`) are flipped to the `head_anchored` default and
gain the `--at-head`/`--all-history` flag pair under this published contract.
Issue #519 moved `file` from the "already" row into this one: its current-state
listing used to keep every commit version of a symbol whose ID was still live at
HEAD, so over a `scan-history` store each function was listed once per commit.
It now lists each symbol once, at its latest version, and gains the flag pair
(`--all-history` restores the every-version listing, deleted code included).
Issue #585 flipped `symbols` (the partial-name finder) the same way: it listed
every commit version of every symbol, deleted ones as if live. It now lists one
HEAD row per live symbol plus a `status: "deleted"` row per removed match, like
`symbol`, and gains the flag pair.
Issue #767 flipped `task`: its `source_facts` listed every commit version of
each cited record, deleted ones as if live. It now lists one HEAD row per live
record plus a `status: "deleted"` row per removed one, and gains the flag pair,
also with `--daemon`. The flags change `source_facts` only.
`symbol`, `symbols` and `file` disclose the corpus per NDJSON row rather than on an envelope
(`file` stamps rows only over a store that carries commit history); the
inventory lanes that already offered `--at` keep it as `commit_pinned` and reject
`--at` combined with either corpus flag.

`head_anchored` is a VERSION filter, not only an ID filter (issue #529). History
replay re-emits a record at every commit under the same stable ID, so a symbol
that moved and moved back has several versions whose ID is live at HEAD. The
anchored corpus keeps only the version stamped at the repository's HEAD commit
(plus non-temporal records), and of those only the last write per ID, so a
working-tree `eg refresh` write supersedes the HEAD replay version (issue #558).
Over `--data-dir` the store returns code nodes and edges in write
(`egregore_seq`) order, so "last write" means the same thing on both transports:
a plain `eg scan` ingested before a `scan-history` replay is superseded by the
replay's HEAD version, exactly as in the concatenated JSONL.
`deps`, `transitive-callers`, `transitive-callees` and `path` therefore cite the
HEAD span, matching `symbol` and `at`, and never an older commit's location
chosen by record order; `context` and `subsystem` list each live record once.

## Head view (ADR 0015)

Over a delta-encoded `scan-history` graph or store, a lane reading the
default `head_anchored` corpus loads only the *head view*: the full state at
`HEAD` plus the last version of every node that `HEAD` does not have and the
containment edges that place it. It answers byte-identically to a full rebuild of every commit
(`tests/integration/history_head_view.rs`) in about one tree's memory.
`--all-history`, `--at`, `--as-of` and the history lanes rebuild past commits,
narrowed as below (ADR 0016). `EGREGORE_HISTORY_VIEW=every` forces the full,
unbudgeted rebuild for any read.

A streamed `--graph` read (the head view, or a window below) checks every line
for JSON syntax, schema version and the fields that place a record in history.
It checks the other fields only on the lines it keeps, so a mistyped field in
a superseded version does not fail the query. Run `eg validate` to check every
field of every line.

`orient` and `locate` read the HEAD-anchored corpus over a history graph (one
version per live ID); before ADR 0015 they listed every commit's copy.


## History windows and budgets (ADR 0016)

A read that is not the head view rebuilds only what it needs:

- `--at <sha>` rebuilds that commit; `--as-of <instant>` the commits at or
  before it; `deltas` / `public-api-deltas` the `base..head` range and its
  parents. `blast-radius --range` rebuilds the files and symbols of its range
  the same way, beside the head view. Every commit's `Commit` node and `PARENT_OF` edges stay, so prefix
  resolution and ancestry answer as before, and each `File` version stays
  once, so a path deleted before the pinned commit is still absent there, not
  unknown. Answers are byte-identical to the
  full rebuild.
- History lanes (`churn`, `recency`, `coupling`, `lifeline`, `ownership`,
  `deltas`, `public-api-deltas`) rebuild only the record kinds they read.
  Answers are byte-identical.
- `--max-commits N` (newest N commits per repository) or `--commits-since
  <RFC 3339>` cut any history read to a window. The answer is about the
  window: changes before it are not counted, and code deleted before it has
  no history in it. A window flag on a head-view lane is refused with
  `history_window_not_applicable`; both flags at once with
  `conflicting_history_window`; a malformed value with
  `invalid_history_window` (exit 2).
- A windowed answer says so. Its JSON (the `result` or `error` object, the
  header line, or each row of a lane with neither) carries `history_window`:

  ```json
  {"selector":"latest","value":"50","applied":true,"commit_count":50,"total_commit_count":646,
   "repositories":[{"repository_id":"codegraph:v12:…","commit_count":50,"total_commit_count":646,"oldest_commit":"…","newest_commit":"…"}]}
  ```

  `selector` is `latest` or `since`, and `value` the flag as given. `applied`
  is `false` when the window cut nothing because every stored record was read:
  a store with no delta-encoded history, or a `--data-dir` lane that always
  loads every version. A lane that reads only the commits it names (next
  bullet) ignores the window, so its answer carries no `history_window`.
  History lanes print the same as a `history window:` text line. When commits
  were left out, `corpus_mode` is `windowed_union`, not `union`.
- Nothing is dated to the window's first commit as if it happened there:
  `recency` and `who` report a bound (`last_change_basis`), `lifeline` an
  `in_window_at_start` event, and `origin` refuses with
  `introduced_before_history`.
- A window never hides a commit the query names (issue #627). When `--at`,
  `--as-of` or a `base..head` range needs a stored commit the window leaves
  out, the read is refused with exit 2 and
  `{"ok":false,"error":{"code":"commit_outside_history_window","flag":"max-commits","commits":["<sha>"],"message":"…"}}`;
  `commits` lists the full SHAs. When the window holds every named commit, a
  lane that reads only those commits (`symbol`, `file`, `deps`, `deltas` and
  the other lanes in the first bullet) answers exactly as without the flag, so
  the flag does not make such a read smaller. `coupling`, `ownership`,
  `origin`, `who`, `diagram`, `resolve`, `bench` and `changes` still answer
  about the window. A commit the store does not have stays the lane's own
  `no_match` / `missing_commit`.
- A window that holds none of the store's commits is refused with exit 2 and
  `{"ok":false,"error":{"code":"empty_history_window","flag":"commits-since","newest_commit":"<sha>","message":"…"}}`,
  not reported as a store with no history. With `--repo`, both checks look at
  that repository only. Without it, a window that is empty for one repository
  and not for another is not refused. For `--as-of`, a lane that reads only the
  commits it names is then answered when one repository's commit is in the
  window; `coupling` and the other lanes that answer about the window are
  refused if any repository's commit is outside it. Pass `--repo` to settle it.
- Some `--data-dir` reads load every stored version (`since`, `log-deltas`,
  `error-context`, and a pinned lane such as `deps --at`). They refuse the same
  windows, but a window they accept does not narrow them.
- Before rebuilding, the read counts the records it would emit. Past
  `--history-budget` (default 1,000,000, about 9 GB) it is refused with exit 2
  and `{"ok":false,"error":{"code":"history_read_over_budget","emitted":N,"budget":B,…}}`;
  the message says what makes that read smaller (a window for a history lane, a
  shorter range for `deltas`, `--at <sha>` for `--as-of`), or raise the budget.
  The head view is never budgeted.

```powershell
eg query churn --graph history.jsonl --max-commits 50
eg query recency --graph history.jsonl --commits-since 2026-11-01T00:00:00Z
eg query symbol my::fn --graph history.jsonl --at 1a2b3c4d
eg query churn --graph history.jsonl --history-budget 2000000
```
