# eg query hidden-coupling

Rank the **file pairs that keep changing together while the code graph shows
no edge between them**: the coupling an import or call graph cannot show. A
wire format and its hand-written parser, a schema table and the code that
mirrors it, a fixture and the struct it pins, two constant tables kept in
step by hand: the next edit to one needs the other, and neither `deps` nor
`who-imports` will say so.

`eg query coupling` answers "what changes with *this* file?" for one target.
This lane answers the repository-wide question in between the two signals:
which pairs are coupled **by history alone**?

> **Leads, not proof.** A hidden pair co-changed in the recorded history and
> has no direct extracted code edge between its files at HEAD. The dependency
> may be real but indirect, textual (a format, a table, a fixture) or outside
> the graph; the co-change may also be coincidence. Absence of an edge is not
> proof of independence, and absence of a row is not proof of none.

## Synopsis

```text
eg query hidden-coupling --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [OPTIONS]
eg query hidden-coupling --data-dir <DIR>  [--repo <SELECTOR>] [--under <PREFIX>] [OPTIONS]

OPTIONS:
  --min-support <N>        shared counted commits a pair needs (default 3, 1..=100)
  --max-commit-files <N>   skip commits that changed more files (default 30, 2..=1000)
  --include-linked         list pairs a direct code edge links too
  --limit <N>              row cap (default 20, 1..=500)
  --format json|text       output format (default json)
```

History lane: the commit side reads every commit of a `scan-history` store,
but only the change record kinds (`Repository`, `File`, `Commit`, `Change`
nodes; `CONTAINS`, `CHANGED_IN`, `PARENT_OF` edges), so the global window
flags apply (`--max-commits N`, `--commits-since <RFC 3339>`,
`--history-budget`, ADR 0016). The structure side reads the head view (ADR
0015), one tree, never windowed. Read-only: no record, index or runtime file
is written. Over this repository's last 150 commits (a 2.1 GB history graph)
a debug build answers in about four minutes, almost all of it loading.

```sh
eg scan-history . --out history.graph.jsonl
eg query hidden-coupling --graph history.graph.jsonl --format text
eg query hidden-coupling --graph history.graph.jsonl --max-commits 200 --under src/parser
```

## How a pair is counted

1. **Changed files per commit.** The `CHANGED_IN` edges `scan-history`
   records, plus its `Change` records so a deletion counts (the same rule as
   `coupling`).
2. **Skipped commits**, each counted in the answer:
   - **merges** (more than one parent): a branch's change is already counted
     at the branch commit;
   - **boundary** commits (no parent inside the store): the root commit, or
     the first commit of a `--max-commits` / `--commits-since` window, which
     "adds" every file at once;
   - **large** commits that changed more than `--max-commit-files` files
     (bulk reformat, rename, vendoring).
3. Every other commit is **counted** and adds one to each pair of files it
   changed. A file's `change_count` is its counted commits.
4. A pair is kept at `co_change_count >= --min-support` when both files are
   live at HEAD. A pair with a file retired at HEAD is counted as
   `retired_pair_count` and never listed.
5. `--under <PREFIX>` keeps a pair when at least one of its files is at or
   under the prefix.

## What counts as a structural link

The structure side reads the **HEAD-anchored view** (one version per live
ID, issue #558). Two files are **linked** when a live edge labelled `CALLS`,
`CONSTRUCTS`, `CONTAINS`, `DEFINES`, `IMPLEMENTS`, `IMPORTS`, `MENTIONS`,
`REFERENCES` or `REGISTERS_ROUTE` has its source in one file and its target in
the other, in either direction. Call resolution does not matter: an ambiguous
call is still a lead that the pair is visible in the graph, so it is never
called hidden. The labels are a closed, exhaustive classification
(`links_files`, #247) and are echoed as `link_labels`.

Only **direct** links are checked: two files joined through a third file are
hidden here. A pair with a link is `structural_link: "direct"` and is listed
only with `--include-linked`; hidden rows are `"none"`.

## Ranking

By Jaccard strength `co / (a + b - co)` over counted commits (the `coupling`
lane's `jaccard_v1`), compared exactly by integer cross-multiplication, then
`co_change_count` descending, then the two paths and the repository ID
ascending. `coupling_basis_points` is the floored strength in basis points.
Every row is byte-identical across runs and record orders.

## Outcomes and exit codes

| Condition | Exit | Output |
|-----------|------|--------|
| Answer, rows or an explicit empty | `0` | `{"ok":true,"result":{...}}` |
| Out-of-range bound | `1` | `{"ok":false,"error":{"code":"invalid_limit","flag":...}}` |
| Unknown or ambiguous `--repo` | `1` | stderr diagnostic |
| No `Commit` node in scope | `2` | `{"ok":false,"error":{"code":"no_history",...}}` |
| No live `File` node in scope at HEAD (under `--repo` and `--under`) | `2` | `{"ok":false,"error":{"code":"no_match",...}}` |

An empty answer always carries one diagnostic: `no_co_changing_pair` (no
pair reached `--min-support`) or `every_co_changing_pair_is_linked` (pairs
exist, all linked; `--include-linked` lists them).

## Response shape

```json
{
  "ok": true,
  "result": {
    "min_support": 3, "max_commit_files": 30, "limit": 20, "include_linked": false,
    "coupling_metric": "jaccard_v1",
    "link_labels": ["CALLS", "CONSTRUCTS", "CONTAINS", "DEFINES", "IMPLEMENTS",
                    "IMPORTS", "MENTIONS", "REFERENCES", "REGISTERS_ROUTE"],
    "commit_count": 15, "counted_commit_count": 12,
    "merge_commits_skipped": 1, "boundary_commits_skipped": 1, "large_commits_skipped": 0,
    "co_changing_pair_count": 2, "linked_pair_count": 1, "hidden_pair_count": 1,
    "retired_pair_count": 1,
    "total_pair_count": 1, "returned_pair_count": 1, "truncated": false,
    "diagnostics": [],
    "corpus_mode": "union", "structure_corpus_mode": "head_anchored",
    "disclaimer": "Leads, not proof: ...",
    "pairs": [{
      "rank": 1,
      "a": {"repo_relative_path": "src/mirror.rs", "record_id": "codegraph:v1:...", "change_count": 5},
      "b": {"repo_relative_path": "src/schema.rs", "record_id": "codegraph:v1:...", "change_count": 5},
      "co_change_count": 5, "coupling_basis_points": 10000,
      "last_co_change_commit": "9f1c...", "last_co_change_valid_time": "2026-01-15T00:00:00+00:00",
      "structural_link": "none", "link_labels": [],
      "repository_id": "codegraph:v1:...", "repository": "repo",
      "trust": "historical_co_change_lead"
    }]
  }
}
```

`--format text` prints a summary line, a commit-accounting line, one line per
pair (`#rank a <-> b co_changes=N (a/b) coupling=P% last=<sha> link=...`),
the diagnostics and the disclaimer. Store-read values are control-sanitized.

## Honest limits

- **File granularity.** Two functions in one file never pair; a symbol-level
  variant is a follow-up.
- **Direct links only.** A pair joined through a third file is hidden.
- **Only indexed files pair.** Markdown, TOML, JSON and other files the
  scanner does not index have no `File` node, so a code file coupled to a doc
  or a config file is out of reach.
- **Squashed history** (one commit per PR) still counts: a PR that touched
  both files counts once.
- Edges the extractor does not see (macro-generated calls, dynamic dispatch
  the resolver leaves unresolved with no candidate) make a real dependency look
  hidden; that is what `--include-linked` and the disclaimer are for.
