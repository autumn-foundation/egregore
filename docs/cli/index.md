# eg index

Build a **persistent sidecar index** next to a graph JSONL so targeted
`eg query … --graph <file>` lanes seek to the records their answer needs instead
of deserializing every physical line of the file (issue #447).

```sh
eg scan . --out graph.jsonl     # also writes graph.jsonl.idx automatically
eg query deps my_symbol --graph graph.jsonl   # now seeks, not full-scans
eg index graph.jsonl            # explicitly rebuild graph.jsonl.idx
```

> **Pure access-path optimization.** The index never changes an answer. Every
> migrated lane returns byte-identical stdout and the same exit code with or
> without the index — it only changes how fast the records are found. A stale,
> corrupt, missing, or version-mismatched index is silently ignored and the
> lane falls back to the cold full-file scan.

## Where it fits

For a 299k-line export, `eg query deps <symbol>` needs only a handful of
records, yet the cold loader deserializes the whole file. `eg index` records,
once, where each record lives so a lane can seek to the bounded closure of
records it needs.

```
eg scan . --out graph.jsonl      # produce the graph AND graph.jsonl.idx
eg query deps <symbol> --graph graph.jsonl        # fast path
eg query context <symbol> --graph graph.jsonl
eg query at <path>:<line> --graph graph.jsonl
eg query locate <path>:<line> --graph graph.jsonl
eg query file <path> --graph graph.jsonl
eg query who-imports <module> --graph graph.jsonl
eg index graph.jsonl             # explicitly rebuild (idempotent, atomic)
```

## Who writes the index

The producer commands build the sidecar automatically, because they are
the steps that create or validate the graph file:

- `eg scan` and `eg scan-history` build `<out>.idx` right after writing
  `<out>`. A `scan-history --resume-from` run that replays new commits
  rebuilds it too; a zero-new-commit resume writes no graph and builds no
  index. (A history graph's index records `has_temporal_history`; the
  query loader still cold-scans history stores by design — see below.)
- `eg ingest` (re)builds `<graph>.idx` for its input graph after a
  successful ingest — every adapter, `dry-run` included (dry-run writes
  no store, but the graph remains the queryable artifact and validating
  it is what dry-run is for). This covers graphs produced elsewhere, or
  whose sidecar went stale. It is the graph sidecar, distinct from the
  embedded store's own indexes that ingest persists via
  `persist_indexes`.
- `eg index <graph>` rebuilds it explicitly (e.g. for a graph produced
  by another tool, or after `--no-index`).
- `eg init` and `eg refresh` build no sidecar: they produce no
  user-facing graph JSONL. Init's internal scan stages write throwaway
  temp-dir graphs that are only ingested in-process (and the history
  graph is rewritten by snapshot alignment immediately after scanning),
  and refresh maintains the embedded store in place.

Query lanes never write the index; auto-build on query is off. Pass
`--no-index` to `eg scan`, `eg scan-history`, or `eg ingest` to opt out
(e.g. for a throwaway graph).

### Failure semantics

The index is a pure optimization, so an automatic build failure never
fails a scan or ingest that otherwise succeeded (an ingest's store may
already be persisted; failing there would invite a misleading retry).
The producer prints a single-line `warning: failed to build sidecar
index …` on stderr naming the remedy (`eg index <graph>`), and queries
fall back to the cold scan until a build succeeds. The explicit
`eg index` command is the opposite: a build failure there *is* the
command's failure (exit 2, see below).

## Sidecar location and format

The index is written to `<graph>.idx` next to the graph (`foo.jsonl` →
`foo.jsonl.idx`). It is a binary file (format version 2):

- **Header:** magic `EGIX`, `format_version` (`u32`), graph byte length (`u64`),
  graph BLAKE3, a stamp of the graph file's times and identity (`u64`), a
  sample fingerprint (BLAKE3 of the length and 66 sampled 4 KiB blocks), and
  the `has_temporal_history` flag (see below).
- **Tables:** six sorted tables (record ids, tombstone `deleted_id`s, node
  names, repo-relative paths, node kinds, edge adjacency). Each maps a key to
  line-start byte offsets.

A query reads the tables in place with binary search. It does not read the
whole graph and does not parse the index. A lookup needs about log n small
reads, so its cost stays almost flat as the graph grows (issue #120).

Two builds over the same file give the same bytes. The header holds a stamp of
the file, so a copy of the file gives different bytes.

The `has_temporal_history` flag is `true` when the indexed graph is a
**history / corpus store**: any record carries temporal provenance, or a
`Commit` node is present. The loader uses it to decide, before hydrating,
whether the fast path is sound (see the next section).

The write is atomic (a temporary file with a random name, then a rename), so a reader never observes a torn
index. Repeated builds of an unchanged graph produce a byte-identical `.idx`.

## Content-addressed validity + transparent fallback

A query uses an index only when the index is present, its magic and
`format_version` match, and it matches the graph. The query checks the match in
two steps:

1. Cheap check: same length, same file stamp, and same sample fingerprint.
2. Full check, when only the stamp differs (a copy or a touch): the full
   BLAKE3 of the graph.

On Unix the stamp includes the inode and the change time, so a copy that keeps
the modification time (`cp -p`) is still seen.

Any mismatch makes the query lane cold-scan and return the current answer. A
mismatch is an absent, corrupt, truncated, or unknown-version index, or a
changed graph. The query path never fails because of the index and never writes
it.

Limits:

- The cheap check can miss a change that keeps the length, the stamp, and every
  sampled block. Run `eg index` again after you edit a graph.
- The tables have no checksum. A failed read makes the query cold-scan. A
  damaged key can still give a missing match. Run `eg index` again if you
  suspect damage.

`eg index` refuses (exit 2, machine-readable `index_build_error`) any graph a
cold load would also reject (a parse error or an unknown schema version) and
writes no `.idx`, so a graph that cold-loads cleanly is the only graph that gets
an index.

## Which lanes use it

Migrated in v1 (fast path taken only for the plain current-state, unscoped
invocation — `--repo`, `--package`, `--at`, `--as-of`, and `--repo-path` keep
the cold scan because they need global topology or the commit timeline):

- `eg query deps <symbol>`
- `eg query context <symbol>` and `eg query symbol <name>`
- `eg query at <path>:<line>` and `eg query locate <path>:<line>`
- `eg query file <path>` (current state)
- `eg query who-imports <module-path>`
- `eg query drift` (unscoped): it reads the drift nodes, then only the closure
  of the top `--limit` rows.
- `eg query transitive-callers <symbol>`: it reads the handle's closure (as
  `deps` does), every node whose path is the handle, and the handle's whole
  inbound `CALLS`/`REFERENCES` reach (the `Callers` closure), whatever
  `--max-depth` is, because the lane counts the frontier past the bound. The
  targeted read is kept only when it resolves the handle; a miss (its
  `no_match` envelope suggests qualified names from the whole graph), a
  task-shaped handle (`owner/repo#N`, a GitHub URL, `project:`, `x.jsonl:id`)
  and a resolution error read the whole file.
- `eg query tests <symbol>`: the same read as `transitive-callers` (its inbound
  `CALLS` walk is contained in the `Callers` closure), with the same fallbacks.
- `eg query transitive-callees <symbol>`: the outbound mirror of the
  `transitive-callers` read. It hydrates the handle's whole outbound
  `CALLS`/`IMPLEMENTS`/`IMPORTS`/`REFERENCES` reach (the `Callees` closure),
  with the same fallbacks.
- `eg query change-impact <symbol | path>`: it reads the `--depth`-hop
  neighbourhood the lane reports (the `Impact` closure) and the containment
  chain of each seed, with the same fallbacks. It also reads every `Import` node
  once, because an importer is matched by name and no edge leads to it, so this
  part of the read grows with the graph's imports.

Every indexed load also hydrates every `Repository` node, because corpus-mode
detection reads the `source_snapshot` they carry: without them a `ByKind`
closure such as `who-imports`' would see a snapshot-less corpus and disclose
`single_snapshot` where the cold read says `head_anchored` (issue #538). `query
symbol` also hydrates the file of each matched symbol (a `ByPath` closure),
because each row's `extraction_completeness` reads the `Diagnostic` markers on
that file, which have no edge to the symbol. The read grows with the matched
files, not with the graph.

Every other `--graph` lane is unchanged (it reads the whole file exactly as
before). The embedded `--data-dir` store has its own indexes and is out of scope
for this command.

### History / corpus stores fall back to the cold scan

Over a `scan-history` (or otherwise temporal / corpus) graph, several migrated
lanes changed semantics in issue #457: `deps` and `who-imports` **HEAD-anchor by
default**, dropping records that are not current at the repository's stamped
HEAD, and other history-view lanes read across commit snapshots. Deciding what
is current at HEAD needs global commit topology and **every** version of every
record — a set a targeted index closure (a bounded neighbourhood of one symbol,
path, or kind) cannot soundly supply. Hydrating only the closure would silently
omit off-HEAD versions or the `Repository` snapshot the gate reads, diverging
from the cold answer.

So the loader composes with #457 by **falling back to the cold whole-file scan
for any migrated lane whenever the index's `has_temporal_history` flag is set**.
A plain current-tree `eg scan` graph (no temporal records, no `Commit` nodes)
keeps the #447 fast path — there head-anchoring drops nothing and the closure is
byte-identical. A history graph still gets a valid `.idx` (and the freshness and
build guarantees above), it simply cold-scans on query; the index answer stays
byte-identical to the cold answer for every lane and every corpus mode.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Index built and written to `<graph>.idx`. |
| 2 | The graph could not be read or a line is not an indexable record (no `.idx` written). |
