# The code tools on the new store

Step 3 of ADR [the-database-is-the-engine](../adr/the-database-is-the-engine.md),
in `crates/egregore-tools`. **Nothing in `eg` uses them yet.** `eg serve` answers
as [mcp.md](mcp.md) says until step 5.

`symbol_context`, `symbol_at`, `blast_radius`, `browse_nodes`, `node_neighbors`,
`search_code` and `query` read [the new store](store.md). Each tool runs a few
fixed queries and follows links from what they find. No tool loads the code to
filter it.

## The queries

`questions::all()` lists every fixed query, with what it reads:

- `Index(property)`: the nodes that an index gives.
- `Few`: the repositories, all of them.
- `WholeCode(why)`: a whole label. Only `browse_nodes` does this, to count the
  nodes or to find a text or a repository.

A test runs `EXPLAIN` on each one. It fails when a query of the first kind does
not read the index that it names.

## What is different from today

An answer keeps the fields of [mcp.md](mcp.md) §4. These are the differences:

**All tools**

- A record ID is `<Label>:<key>`, such as `Symbol:1ff6e52c...`. The old form
  `codegraph:v12:<hash>` still finds code, because the key is the start of the
  hash.
- A module is a `Symbol` with `symbol_kind: "module"`. A name finds a module only
  when no other symbol has the name.
- `CONTAINS` takes the place of `DEFINES`.

**`blast_radius`**

- `direct_callers` and `direct_callees` have proven calls only. A call that the
  resolver could not decide is in `possible_callers` or `possible_callees`, with
  `resolution: "ambiguous"` and `choices`, the number of symbols that it can
  mean. The fewest choices come first. The walk does not go on from a guess. In
  this repository, about 95% of the places in the old lists were guesses, and
  they pushed proven callers out.
- A Rust call that only its text shows is a guess too, with `resolution:
  "text_match"`. It links a function to any `new` of its file. Python, TypeScript
  and Go have no resolver, so there the walk follows these calls.
- `outside_names` lists what the code calls outside the repository.
- `site_lines` has the lines of each call or use.
- `tests` has proven paths first, and then tests that reach the code through one
  guess at any place on the path, with `path_resolution: "ambiguous"`.
- A list has at most 200 rows. `counts` has the totals.
- A `range` reads the files that its commits list, at both ends, and no others.
  A merge counts as one commit. Today its second parent counts too.
- The sections `project`, `history` and `runtime` are empty until step 4 brings
  their data.

**`symbol_context`**: the same source facts. The sections of agents and people
are empty until step 4.

**`symbol_at`**: a `commit` is one of the default branch.

**`browse_nodes`, `node_neighbors`**: risk marks, spans and candidates are not
nodes of the old kinds, so the counts of kinds differ. Rows sort by label, then
by key.

**`search_code`**: the same texts get a vector, so the ranking is the same. The
vectors follow the store by the time of each symbol: only what changed is made
again. The store decides whether a match is live.

## `query`

A new tool. An agent asks its own question in Cypher or AQL.

| Argument | Meaning |
|---|---|
| `text` | The query. Without it, the answer lists the labels, their properties, the links and an example |
| `language` | `cypher` (default) or `aql` |
| `parameters` | Texts, whole numbers and flags for a Cypher query |
| `cursor` | The `cursor` of the page before |
| `limit` | Rows of a page: 100, at most 1,000 |

- It only reads. Any clause that writes is the error `read_only`.
- A cursor is an open query. `store_changed` says that a write came since the
  query started. The rows can then miss a part of that write, so ask again when
  that matters. A query is not pinned to one moment, because no property index
  serves `AS OF`.
- A cursor ends after its last page, after 5 minutes, when 8 newer ones are open, or at a restart. Then the
  answer is `cursor_gone`, and the caller asks again.
- The rows of a page have at most 200,000 characters. A row that does not fit
  starts the next page. A row that is larger than a page is the error
  `row_too_large`, and the query ends.
- Rows hold deleted nodes too. Ask for `live = true` to leave them out.
- AletheiaDB 0.6.0 does not aggregate over a pattern with two nodes, and
  compares text with its case. It says so in `query_refused`.

## The checks

- `cargo xtask store` runs the tests, then asks each tool about 200 symbols of
  this repository. It fails past 500 MB or 2 s for an answer.
- A test compares each tool with a scan of a small repository. To compare
  another one:

```powershell
cargo run --release -p egregore-tools --example compare -- 60 <dir>
```

The files and symbols that a range changed are compared with `eg scan-history
--first-parent`: give the example the arguments `ranges 25 <dir>`. There was no
difference in 24 ranges of mercer and 29 of zerg.

On 2026-12-28 there was no difference but those above in 200 answers of
`blast_radius` for each of egregore, littleguy and zerg and 184 for mercer, and
in 60 names for each of the other tools.

| This repository | Mean | Slowest | Today |
|---|---:|---:|---:|
| `blast_radius` | 4 ms | 114 ms | 5 to 6 s |
| `symbol_context`, `symbol_at`, `node_neighbors` | 1 ms | 3 ms | |
| `browse_nodes` | 55 ms | 75 ms | |
| Memory after the questions | | 388 MB | 1,593 MB |
