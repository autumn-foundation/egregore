# `eg query hotspots`

Rank live Rust callables by how often their body changed times how complex
they are now: the churn x complexity hotspot, per symbol.

```bash
eg scan-history . --out history.graph.jsonl
eg query hotspots --graph history.graph.jsonl
eg query hotspots --graph history.graph.jsonl --limit 10 --format text
eg query hotspots --data-dir .egregore --repo my-repo
```

```text
eg query hotspots (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--limit N] [--format json|text]
```

## Why

[`eg query churn`](churn.md) (#128) says where change happens, file by file.
[`eg query complexity`](complexity.md) (#162) says where decisions pile up,
callable by callable. Both docs named the product of the two as the hotspot
signal and left the fusion out of scope. Each half alone misleads: a
generated table changes every week but has no branches, and a gnarly parser
written once and never touched again is complex but stable. The code worth a
second look before a change, or a test first, is where both meet.

This lane does the fusion at symbol granularity, which file churn cannot: a
2,000-line file that churns because of one function points at that function,
not at the file.

## Measures (all source-derived code facts)

Per live callable (`function`, `method` or `test` symbol with a #162
complexity score):

- `change_count`: commits at which the symbol's recorded body differs from
  **every** parent snapshot present in the store.
  - A commit with no parent snapshot **introduces** the symbol and is not a
    change, so code written once and never touched scores 0.
  - A merge whose body equals one parent's is not a change: the edit was
    already counted on the branch commit. A merge that matches neither parent
    (a conflict resolution that wrote new content) counts once.
- `complexity`: the #162 score (`1 + decision points`) of the snapshot at the
  anchor commit.
- `hotspot_score = change_count x complexity` (saturating `u64`).
- `introduced_complexity`: the score of the earliest recorded snapshot, and
  `complexity_growth = complexity - introduced_complexity`. Positive growth is
  a hotspot getting worse while it churns.
- `last_change_commit`: the newest commit that changed the body.

The **anchor** is the current commit per repository: the stamped HEAD when it is
indexed, else the newest indexed commit. [`recency`](recency.md) and
[`churn`](churn.md) use the same one. Never wall-clock time. Only the anchor and
its ancestors count; `off_line_commit_count` on the anchor says how many indexed
commits do not lead to it
([two lines of one repository](corpus-modes.md#two-lines-of-one-repository)).

## Which symbols rank

- **Live only.** A symbol ranks only if it has a snapshot at its repository's
  anchor. History replay writes no tombstone when code is deleted between
  commits, so a removed function or a deleted file is detected by its absence
  at the anchor and never ranks as a live hotspot. An explicit `Tombstone`
  record also removes the symbol, unless a later write of the same ID follows
  it (latest write wins, as in the embedded read).
- **Score above zero.** Unchanged code is not a hotspot, however complex.
- **Scored callables.** Symbols with no complexity score (Python, TypeScript
  and Go callables, and non-callable Rust items today) never rank.

## Ranking

`hotspot_score` descending, then `change_count` descending (more evidence of
churn first at equal score), then `complexity` descending, then
`repo_relative_path` ascending, then `record_id` ascending. The answer is
byte-identical across runs and independent of record order.

## Output

`--format json` (default) prints one line:

```jsonc
{"ok":true,"result":{
  "ranking_basis":"change_count_x_complexity",
  "tie_break":"hotspot_score_desc,change_count_desc,complexity_desc,repo_relative_path_asc,record_id_asc",
  "change_basis":"commits whose recorded body differs from every parent snapshot; introductions are not changes",
  "limit":20,"total_symbol_count":2,"returned_symbol_count":2,"truncated":false,
  "anchors":[{"repository_id":"…","repository":"…","commit_sha":"c3…"}],
  "symbols":[{
    "rank":1,"record_id":"…","symbol_name":"hot::hot","symbol_kind":"function",
    "schema_version":11,"repo_relative_path":"src/hot.rs","span":{…},
    "hotspot_score":8,"change_count":2,"complexity":4,
    "introduced_complexity":2,"complexity_growth":2,
    "last_change_commit":"c3…","repository_id":"…","repository":"…"}],
  "corpus_mode":"union","corpus_mode_source":"default","corpus_disclaimer":"…",
  "disclaimer":"Leads, not proof: …"}}
```

`--format text` prints the header, one `anchor` line per repository, one row
per symbol, a truncation line when `--limit` cut the answer, the corpus mode
and the disclaimer:

```text
1. src/hot.rs:1-1 hot::hot score=8 changes=2 complexity=4 (+2) last_change=c3… (record-id)
```

Paths and names are control-character sanitized in text output.

## Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `--graph <PATH>` | one of | Graph JSONL produced by `eg scan-history`. |
| `--data-dir <DIR>` | one of | Embedded store ingested from a `scan-history` graph. Both is an error. |
| `--repo <SELECTOR>` | no | Restrict to one repository; each repository is measured at its own anchor. Unknown or ambiguous selectors exit `1`. |
| `--limit N` | no | Rows returned, default `20`, `1..=500`. Out of range is `invalid_limit`, exit `1`. |
| `--format` | no | `json` (default) or `text`. |

An evicted repository's snapshots leave the corpus before the lane reads it
(#561).

## Exit codes and typed outcomes

| Exit | Code | When |
|------|------|------|
| 0 | | Ranking returned. |
| 1 | `invalid_limit` | `--limit` outside `1..=500` (stderr diagnostic). |
| 1 | | Load error, or an unknown or ambiguous `--repo` selector. |
| 2 | `no_history` | No `Commit` node in scope: a plain `eg scan` graph cannot say what changed. |
| 2 | `no_match` | History exists but no live scored callable changed after it was introduced. |

## Corpus

This is a history-analysis lane: it reads every snapshot, by design, and
discloses `corpus_mode: union` over a `scan-history` store. A `scan-history
--from/--to` window counts only the changes inside the window and anchors at
the window's newest commit.

## Honest limits

- **Leads, not proof.** A high score says where change and decision density
  meet, not that the code is wrong. Every answer carries the `disclaimer`.
- **Body text, not semantics.** A change is any difference in the recorded
  body text, so a pure rename of a local counts the same as a logic change.
- **Identity follows ADR-0004.** A symbol renamed or moved to another file is a
  new record ID, so its churn restarts at the move.
- **Rust only** while #162 complexity is Rust only.
- **Change count, not lines changed.** A one-character fix and a rewrite each
  count once.
