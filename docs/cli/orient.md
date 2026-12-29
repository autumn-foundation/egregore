# eg query orient

Return a repository orientation map for cold-starting in an unfamiliar
repository (issue #95): entry points, the directory/file tree with transitive
symbol counts, and the most-referenced symbols.

```text
eg query orient (--graph <graph.jsonl> | --data-dir <dir>) [--repo <id>]
                [--depth <N>] [--limit <N>] [--format json|text]
```

Read-only and byte-identical across runs on an unchanged graph.

## Sections

* **Entry points**: crate roots and binaries by path convention (`src/lib.rs`,
  `src/main.rs`, `src/bin/*`, Go `main.go`/`cmd/`, TS/JS `index`/`main`, Python
  `main.py`/`app.py`). Paths only: binary target names are not extracted.
* **Module tree**: every indexed file under its directories, each node with
  its transitive symbol count. Directories carry `absent_handle_reason:
  no_span_module_level` (a directory has no span); files carry their `File`
  record ID.
* **Top referenced symbols** (`--limit`, default 20): symbols ranked by inbound
  code-edge count (`CONTAINS`, `DEFINES`, `IMPORTS`, `REFERENCES`, `CALLS`,
  `IMPLEMENTS`, `MENTIONS`, `CONSTRUCTS`, `REGISTERS_ROUTE`), ties by record ID.

## Several repositories in one store

Without `--repo` the map covers every repository in the store and keeps them
apart, because two of them can hold the same path (issue #778):

* Each repository has its own module tree. `module_tree` lists them one after
  the other, by repository handle, then ID, so it can hold two top-level nodes
  with the same `path`.
* Entry points, top-level tree nodes and top referenced symbols carry
  `repository_id` and `repository`, also when the store holds one repository.
  The fields are absent when the graph does not say who owns a row. A node
  below the top level belongs to the repository of its top-level node.
* Text output with several repositories prints a `Repository <name> (<id>):`
  line above each tree and `[<name>]` after the other rows. Rows without an
  owner say `unattributed`.
* `--limit` applies to the whole ranking, so a large repository can fill it.
  Use `--repo <id>` for the map of one repository.

The order of ingestion does not change the answer.

## `--depth` (dogfooding follow-up to #532)

Cuts the module tree at `N` levels (`1` = top-level entries only; `0` is read
as `1`). A directory at the cut keeps its `symbol_count`, drops its `children`,
and reports `elided_files`: the number of files below it. Files are never cut
from their own level. Text renders the count as `(N symbols, M files below)`.
Without `--depth` the whole tree prints, as before.

On this repository the unlimited JSON map is about 220 KB; `--depth 2 --format
text` is about 17 KB, small enough to read at the start of an agent run.

## Firm references only

An edge counts toward a symbol's degree only when its call resolution is
absent or `resolved`. `ambiguous`, `unresolved` and `unresolved_dispatch`
edges do not count: an unproven-receiver call such as `x.as_str()` carries an
edge to every same-named method, which used to make ten `as_str`/`path`
methods this repository's "most referenced" symbols with ~1,600 references
each. Same rule as `eg query load-bearing`.

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Map printed. |
| `3` | `empty_graph`: the graph holds no code-graph nodes. |
| `4` | `no_entry_points`: no file matches an entry-point convention. |

## Honest limits

* A symbol without a recorded owner counts toward the file at its path when one
  repository has that path. When several do, no attributed file counts it.
* The map reflects what the scan indexed: pin `[scan] exclude` in
  `egregore.toml` to keep fixture crates and corpora out of it (see
  `docs/cli/scan.md`, "Operator scan scope").
* Over a `scan-history` graph or store the map is not HEAD-anchored, and
  loading such a graph rebuilds every commit's state in memory. Orient from a
  tree `eg scan` graph.
