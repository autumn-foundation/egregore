# The tools

They are in `src/engine/tools`. [`eg serve`](../cli/serve.md) and [`eg mcp`](../cli/mcp.md)
answer with them. [mcp.md](mcp.md) has the fields of each answer.

`symbol_context`, `symbol_at`, `blast_radius`, `browse_nodes`, `node_neighbors`,
`search_code` and `query` read the code in [the store](store.md).
`failure_history`, `task_evidence` and `hot_paths` read the
[reports](reports.md), and `record_observation`, `record_decision` and
`record_failure` write them. `inspect_store` and `store_freshness` are about the
store itself. Each tool runs a few fixed queries and follows links from what they
find. No tool loads the code to filter it.

## The queries

`questions::all()` lists every fixed query, with what it reads:

- `Index(property)`: the nodes that an index gives.
- `WholeCode(why)`: a whole label. Only `browse_nodes` does this, to count the
  nodes or to find a text or a repository.

A test runs `EXPLAIN` on each one. It fails when a query of the first kind does
not read the index that it names.

## How the tools answer

**All tools**

- A record ID is `<Label>:<key>`, such as `Symbol:1ff6e52c...`. The old form
  `codegraph:v12:<hash>` still finds code, because the key is the start of the
  hash. The commands of `eg` take the new form too: see
  [the IDs of the tools](lanes.md#the-ids-of-the-tools).
- A module is a `Symbol` with `symbol_kind: "module"`. A name finds a module only
  when no other symbol has the name.
- `CONTAINS` takes the place of `DEFINES`.

**`blast_radius`**

- `direct_callers` and `direct_callees` have proven calls only. A call that the
  resolver could not decide is in `possible_callers` or `possible_callees`, with
  `resolution: "ambiguous"` and `choices`, the number of symbols that it can
  mean. The walk does not go on from a guess. In
  this repository, about 95% of the places are guesses, so one list would push
  proven callers out.
- A Rust call that only its text shows is a guess too, with `resolution:
  "text_match"`. It links a function to any `new` of its file. Python, TypeScript
  and Go have no resolver, so there the walk follows these calls.
- `possible_callers` has the likeliest callers first. The field `evidence` of a
  row says why it has its place: see [The order of the possible
  callers](#the-order-of-the-possible-callers). `possible_callees` has the fewest
  choices first, which says little about which guess is true.
- `outside_names` lists what the code calls outside the repository.
- `site_lines` has the lines of each call or use.
- `tests` has proven paths first, and then tests that reach the code through one
  guess at any place on the path, with `path_resolution: "ambiguous"`.
- A list has at most 200 rows. `counts` has the totals.
- A `range` reads the files that its commits list, at both ends, and no others.
  A merge counts as one commit.
- The anchors of a `range` are live. A symbol or a file that the range removed is
  in `range.removed_symbols` or `range.removed_files` only, because its links ended
  with it.
- Tasks, attempts, errors and spans come from the whole radius. A group has at
  most 200 rows, and `truncations` says when it has more. `counts` has the totals.
- A task also comes in through a link that an observation itself gives.
- An error has its `severity` and `text`. Its code is found when somebody asks, so
  no `resolve-frames` has to run first.
- Spans come with the busiest first. Their window ends with the last hour in the
  store. Spans also count when the code of their repository is not in the store.
- `edge_record_id` of an error is its link to the place in the backtrace.
- `drift_history` has the changes of the symbol that moved its vector by 0.20 or more. It is
  empty when the store has no vectors ([embed.md](../cli/embed.md)).
- `policy` is empty. `eg query context` gives the policy of a symbol.

**Code that nobody has committed** (`symbol_context`, and the code of other answers)

- `git_commit` is `null` for code in a file that differs from `HEAD`, as in
  [the lanes](lanes.md). `eg serve` has no such code, because it reads commits only.

**Deleted code** (`error.deleted` of `symbol_context` and `failure_history`, and
`source_facts` of `task_evidence`)

- The row has the fields of [mcp.md](mcp.md) §5.8. `span` and `git_commit` are
  those of the last change of its content or its place.
- `deletion.basis` is `commit` when a commit that the current `HEAD` comes from
  removed the code. The commits are the first parents of the default branch, so a
  merge is one commit.
  When a push replaced the commit that removed it, the row names the commit of the
  new line that did.
- It is `absent_at_head` when no such commit did: only another line had the code, or
  a newer `eg` no longer extracts it. It then names no commit.
- It is `refresh` only when the store took a working tree with changes that are not
  committed. `eg serve` never does.
- There is no `tombstone_record_id`, because this store has no tombstones.
- `failure_history` answers `stale_handle` for deleted code.

**`failure_history`, `task_evidence`**

- A check has one source, its artifact. There is no `source_handle` next to it.
- There is no `stdout_hash` and no `protected`. `eg protected list` gives the protected artifacts.
- A criterion is shown by its ID, without a name.
- A link outside is shown as the ID of its task.
- An old record ID of an agent or of a session finds nothing, because they are
  not nodes. A local task is found by its handle and its own URL, not by that of
  another link.
- An unknown `Label:key` answers `no_match`.

**`record_observation`, `record_decision`, `record_failure`**: the rules and the
redaction are those of [write-decision](../cli/write-decision.md) and `eg write`.
A claim names nodes that the store has. When one is not there, nothing is
written. A `Check` can be a command in the transcript of an agent, or a
`CommandEvidence`, whose exit code the agent gave. Its record ID starts with
`agent_memory:`, so it is no `verification` for a claim: the answer is
`invalid_field`. `browse_nodes` and `inspect_store` count by label, so they list
it with the other checks.

**`inspect_store`**: the counts are by the labels of the store. A deleted
node counts as a tombstone.

**`store_freshness`**: a repository with no commit reads as
`no_git`, and the verdict is still unknown. `freshness.repositories` finds the
repositories of an answer from the record IDs in it, 50 at most.

**`symbol_at`**: a `commit` is one of the default branch.

**`browse_nodes`, `node_neighbors`**: risk marks, spans and candidates have no
node of a record kind, so the counts of kinds differ from those of a scan. Rows sort by label, then
by key. Deleted code has `status: "deleted"`, also code that only a plain scan
wrote. Its links are those that it had at its end. A live node shows its live
links only: a call that was removed while both ends stayed is not there.

**`search_code`** asks the vector index of the store for the nearest symbols, and compares
their vectors again for the exact order. The vectors follow the store by the time of each
symbol: only what changed is made again, and the same text goes to the model once. The store
decides whether a match is live. The model is the one that made the vectors
([embed.md](../cli/embed.md)). `eg mcp` has a copy of the store. It makes the missing vectors
there with a model that runs on this machine, and never sends code to an API.

## The order of the possible callers

The owner of a method is its type, or the trait that declares it. The owner of a
function is its module. `evidence` is the first of these that holds:

| `evidence` | Meaning |
|---|---|
| `caller_names_owner` | The source of the caller names the owner |
| `same_file` | The caller is in the file of the target |
| `file_names_owner` | Other code of the caller's file, or an import there, names the owner |
| `same_crate` | The caller has the same `Cargo.toml` as the target |
| `name_only` | Only the name of the call fits |

Then the fewest choices come first, then the path. For a file or a module, a
caller has its best guess about any symbol in it. The order drops nothing, and
no evidence is a proof: a true caller can be `name_only`.

[Issue 800](https://github.com/autumn-foundation/egregore/issues/800) measured
this against rust-analyzer on 1,664 symbols of six Rust repositories with more
than 20 possible callers. The number is the part of the true callers in the first
20 rows, of those that fit there:

| Repository | By choices and path | By evidence |
|---|---:|---:|
| egregore | 0.332 | 0.809 |
| toml | 0.448 | 0.884 |
| regex | 0.460 | 0.883 |
| jiff | 0.411 | 0.795 |
| clap | 0.676 | 0.856 |
| h2 | 0.689 | 0.814 |
| Mean | 0.503 | 0.840 |

- The evidence comes from the source and the imports in the store. The store has
  no comments, so a name in a comment does not count.
- An owner is only a name. Another type with the same name counts too.
- The answer reads the source of each caller. On 2026-12-28 the slowest symbol of
  this repository took 0.2 s and the slowest file 0.5 s, against 0.06 s and
  0.3 s by choices and path.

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
- A row has the columns that `RETURN` names, and no others: `s.path`, or `p` for
  `s.path AS p`. A whole node or link is one column, such as `s`, with its
  properties and its `id`. A property that a node does not have is null.
- `DISTINCT` compares the columns, and `SKIP` and `LIMIT` count the rows that it
  leaves.
- `RETURN` holds variables, properties and aggregates. Another function, two
  columns with one name, or a variable that the row does not hold is
  `query_refused`. After `OPTIONAL MATCH` or `WITH`, a row holds only the last
  node.
- An AQL query without `RETURN` gives each node as the column `result`.
- Rows hold deleted nodes too. Ask for `live = true` to leave them out.
- AletheiaDB does not aggregate over a pattern with two nodes, and
  compares text with its case. It says so in `query_refused`.

## The checks

- `cargo xtask store` asks each tool about 200 symbols of
  this repository, next to 2,000 tasks, 6,000 claims, 500 kinds of error and
  84,000 span hours. It fails past 650 MB or 2 s for an answer.
  It takes 602 MB, of which 28 MB are the kept records of the reports.
- A test compares each tool with a scan of a small repository. To compare
  another one:

```powershell
cargo run --release --example engine_compare -- 60 <dir>
```

The files and symbols that a range changed are compared with `eg scan-history
--first-parent`: give the example the arguments `ranges 25 <dir>`. There was no
difference in 24 ranges of mercer and 29 of zerg.

On 2026-12-28 there was no difference but those above in 200 answers of
`blast_radius` for each of egregore, littleguy and zerg and 184 for mercer, and
in 60 names for each of the other tools.

| This repository, with the reports | Mean | Slowest |
|---|---:|---:|
| `blast_radius` | 29 ms | 217 ms |
| `symbol_context`, `symbol_at`, `node_neighbors` | 1 ms | 30 ms |
| `browse_nodes` | 72 ms | 102 ms |
| `failure_history`, `task_evidence` | 1 ms | 20 ms |
| `hot_paths` | 362 ms | 455 ms |
| `inspect_store` | 61 ms | 61 ms |
| Memory after the questions | | 544 MB |

The code alone takes 388 MB.
