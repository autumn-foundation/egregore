# `eg query blast-radius`

Shows what a change can reach before it lands (ADR 0008). The command
composes lanes that already exist into one answer:

- **code**: the `change-impact` groups (callers, callees, referencing
  files, implementations, containing context, construction sites) to
  `--depth` hops. The default depth is 2; the cap is 5.
- **tests**: the tests that reach an anchor through the inbound call graph
  (`covering`, with `hop` and `anchor_id`), and the anchor symbols that no
  test reaches (`untested_symbols`). A file anchor adds the symbols that the
  file defines.
- **project**: in-flight tasks (`open`, `in_progress`, and the other
  non-terminal statuses of `task-overlap`) whose footprint meets the radius,
  with the handles they share. A store with no tasks reports
  `no_project_data`, never an empty success.
- **history**: prior runtime and agent failures on the radius, from
  `eg query failures`.
- **runtime**: `ErrorSignature` records whose `resolved` or `path_only`
  frames land in the radius (`"source": "log"`). Ambiguous and unresolved
  frames never count. `SpanSignature` records whose code location resolves
  into the radius join them (`"source": "span"`, ADR
  `spans-in-the-index`). A span row carries `basis` (`pinned` or
  `revision_unpinned`), `at_commit`, and a `window` of the last 168 hours
  of buckets: `buckets`, `count`, `errors`, `error_rate` (a four-place
  decimal string), `p95_us_at_most` and `max_us`. The window ends at the
  newest bucket hour in the store, never at the wall clock, so an
  unchanged store answers the same bytes. `p95_us_at_most` is the upper
  edge of the merged-histogram bucket that holds the 95th percentile, so it
  is within a factor of two. A span resolves when the lane runs, with the
  ladder of `resolve-frames`, so a fed store needs no resolution pass.
  `counts.runtime` counts both kinds and `counts.runtime_spans` the spans.

The radius of a file includes every symbol that the file defines, so a task,
a failure or an error on one of them is a row also when nothing calls that
symbol.

Every row is a lead to inspect, never proof of breakage. The absence of a
row is not proof that a change is safe.

## Usage

```sh
eg query blast-radius <HANDLE> --graph graph.jsonl
eg query blast-radius <HANDLE> --data-dir .egregore [--repo acme/widget] [--depth 3]
eg query blast-radius --range BASE..HEAD --graph history.graph.jsonl
```

`HANDLE` is a symbol record ID, an exact symbol name, or a repo-relative
file path. A name that two symbols in one repository share anchors on both.
A name that matches in two repositories without `--repo` is
`ambiguous_handle`.

`--range BASE..HEAD` reads a `scan-history` store. The anchors are the
symbols that the range added, modified or removed. When the range changed
no symbol, the anchors are the files it added or modified. The envelope
adds a `range` object with the commit count and the changed record IDs.

The radius of a range is the one of now: the rows come from the state at
`HEAD`, and only the files and symbols come from the commits of the range. A
caller that `HEAD` no longer has is not a row.

Over a history store a handle reads the HEAD-anchored corpus by default.
`--all-history` reads the union of all snapshots, and `--at-head` makes the
default explicit. Neither flag applies to `--range`.

Without `--all-history` the command reads the head view (ADR 0015), so its
cost does not grow with the number of commits, and each row cites its version
at `HEAD`. Two things add records of older commits: a `--range`, which counts
against `--history-budget`, and a span signature with the `revision` of an
older build, which adds only the files and symbols that the spans name. The
window flags (`--max-commits`, `--commits-since`) do not apply to a handle
without `--all-history` (`history_window_not_applicable`).

## Exit codes

| Code | Meaning |
|---|---|
| 0 | The radius is returned. |
| 1 | `malformed_range`, `unsupported_combination` (both or neither of HANDLE and `--range`, or a corpus flag with `--range`), `ambiguous_handle`, `unsupported_handle` (a task, source or non-code handle), or a range error such as `identical_endpoints`. |
| 2 | `no_match`, `stale_handle`, `missing_commit` or `empty_history`, or a refused history read (`docs/cli/corpus-modes.md`). |

The output is one JSON object on stdout, deterministic and byte-identical
across runs. The MCP tool `blast_radius` returns the same object plus the
`freshness` stamp (see `docs/schema/mcp.md` §4.9). The tool gets its
answer from the daemon, which reads only the part of the store that the radius
reaches (ADR 0024). The command reads the whole graph or store.

## Not in this slice

- Branch collisions (two open branches whose radii meet) wait for the
  branches-as-snapshots feed of ADR 0008.
- Co-change coupling partners are not yet folded in; run
  `eg query coupling` for them.
