# `eg query load-bearing`

Rank the files of a repository by how much of the codebase rests on them:
each file's size times the number of other files that depend on it.

```bash
eg query load-bearing --graph graph.jsonl
eg query load-bearing --graph graph.jsonl --by lines --limit 10
eg query load-bearing --data-dir .egregore --repo my-repo --format text
```

```text
eg query load-bearing (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--by load|lines|bytes|symbols|fan-in] [--limit N] [--dependents-per-row N]
    [--at-head | --all-history] [--format json|text]
```

## Why

An agent cold-starting in a large repository needs to know where the weight
sits before it edits anything. `eg query orient` gives the tree and symbol
counts, and `eg query complexity` ranks single callables, but neither answers
"which files are both big and widely leaned on?" That is the file where a
change is expensive to read and felt in many places. The Lodestone
self-orientation probe (issue #532, claim 13) could not answer "the largest
files are `daemon.rs` and `evidence_pack.rs`" from any lane; this lane does.

## Measures (all source-derived code facts)

Per live `File` node in scope:

| Field | Meaning |
| --- | --- |
| `lines` | The file node's span `end_line` (its last line, 1-based). |
| `bytes` | The file node's span `end_byte`. |
| `symbol_count` | Live `Symbol` nodes at the same repository and path. |
| `fan_in_files` | Distinct **other** files (same repository) holding the source of at least one counted edge into this file. |
| `fan_in_edges` | Counted edges into this file from other files. |
| `load` | `lines x fan_in_files` (saturating). |
| `role` | The file's `production` / `test` role when the extractor stamped one. |
| `top_dependents` | Up to `--dependents-per-row` dependent files, most edges first, then path. |

**Counted edges** are code-dependency edges whose target node lives in the
file and whose source node lives in a different file of the same repository:
`CALLS`, `REFERENCES`, `IMPLEMENTS`, `CONSTRUCTS`, `REGISTERS_ROUTE`,
`IMPORTS` (resolved file/module targets, issue #444) and the reserved
`MENTIONS`. The classification is an exhaustive `match` over `EdgeLabel`
(no wildcard arm), so a new label fails to compile until it is classified.
Edges inside one file never count: a file does not lean on itself.
An edge whose `resolution` is `ambiguous`, `unresolved` or
`unresolved_dispatch` never counts: a guessed target must not inflate a
file's fan-in. Those cross-file edges are tallied in
`skipped_unresolved_edges` instead (an exhaustive `match` over
`CallResolution`). Edges with no resolution field (`REFERENCES`, `IMPORTS`,
...) and `resolved` calls count.

## Ranking

`--by` picks the key (default `load`): `load`, `lines`, `bytes`, `symbols`
(`symbol_count`) or `fan-in` (`fan_in_files`). Rows sort by that key
descending, then `repo_relative_path` ascending, then file record ID
ascending. `rank` is 1-based after ordering. `--limit` (1..=500, default 20)
truncates after ordering; `truncated` and `total_file_count` say so.

A `File` node with no span cannot be measured. It is never ranked as zero:
it is counted in `files_without_span` and left out of the rows.

## Corpus

Current-state lane. Over a `scan-history` store it is HEAD-anchored by
default and discloses `corpus_mode`; `--all-history` reads the union. When
one record ID has several temporal versions, the one with the latest
`(valid_time, git_commit)` speaks for it, so the pick never depends on record
order (the embedded store returns history in commit-SHA order, JSONL in write
order). Non-temporal rewrites keep last-write-wins. `--at-head` forces
the default and conflicts with `--all-history` (`unsupported_combination`,
exit 1). Tombstoned records are dropped by the shared latest-write-wins
liveness gate. See [corpus-modes.md](corpus-modes.md).

## Output

JSON (default) is one line:

```json
{"ok":true,"corpus_mode":"single_snapshot","corpus_mode_source":"default",
 "corpus_disclaimer":"...","ranking_basis":"load","tie_break":"repo_relative_path",
 "limit":20,"total_file_count":3,"returned_file_count":3,"truncated":false,
 "files_without_span":0,"skipped_unresolved_edges":0,"counted_edge_labels":["CALLS","CONSTRUCTS","IMPLEMENTS","IMPORTS","MENTIONS","REFERENCES","REGISTERS_ROUTE"],
 "disclaimer":"...","files":[{"rank":1,"repo_relative_path":"src/core.rs",
 "file_record_id":"codegraph:v11:...","schema_version":11,"role":"production",
 "lines":120,"bytes":3400,"symbol_count":9,"fan_in_files":2,"fan_in_edges":7,
 "load":240,"top_dependents":[{"repo_relative_path":"src/a.rs","edges":5}]}]}
```

`--format text` prints one line per file. Path and record-ID text is
control-sanitized before it reaches the terminal.

## Exit codes and typed outcomes

| Exit | Code | When |
| --- | --- | --- |
| 0 | — | Ranking returned (possibly with every `fan_in_files` = 0). |
| 1 | `invalid_limit` | `--limit` outside 1..=500 or `--dependents-per-row` outside 0..=50. |
| 1 | `unsupported_combination` | `--at-head` with `--all-history`. |
| 1 | — | Load error, unknown or ambiguous `--repo`. |
| 2 | `no_match` | No live `File` node in scope. |

## Honest limits

- Rows are **leads, never proof**: a high `load` says a change here is large
  and widely referenced in the graph, not that it will break anything.
- Fan-in sees only edges the extractors emit. Python, TypeScript and Go
  resolve fewer cross-file edges than Rust, so their fan-in reads low.
- `lines` is the extractor's file span, not a `wc -l`; a trailing newline
  does not add a line.
- Read-only: `--data-dir` reads go through a private snapshot, never the
  write lease. Output is byte-identical across runs on an unchanged input.
