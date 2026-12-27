# The Database Is the Engine

## Status

Proposed, 2026-12-27. Mark asked for it: use the cursors and property indexes
of AletheiaDB 0.6, and stop doing in Egregore what the database does.

If accepted, this replaces ADRs 0009, 0013, 0015, 0016, 0020, 0024, 0025 and
0026, and the daemon half of ADR 0003. Those ADRs make whole-store reads
cheaper. This one removes the whole-store reads.

## Context

Egregore links a graph database and does not query it. `src/` has about 290,000
lines outside tests, and none of them runs an AQL, Cypher or query-builder
query. None creates a property index. The adapter stores records, reads them
back by scan or by edge list, decodes each one, and answers in Rust.

Four choices cause most of the cost.

1. **Its own indexes.** At open, the adapter reads every node and edge to build
   maps from record ID to node. The database already has indexes that do this.
2. **A guess per candidate.** A method call that the parser cannot resolve gets
   one edge to each method with that name. In this repository `as_str` alone
   makes 221,573 edges. Guessed calls are 65% of all records here and 54% in
   littleguy.
3. **Line numbers inside each record.** When a file grows by a line, every
   symbol below it is stored again. Over 60 commits of zerg, 126,348 code nodes
   were stored again only because they moved. 2,884 changed.
4. **Two processes.** `eg serve` answers agents by calling `egd` over HTTP. One
   question (`symbol_at` with `tx_as_of`) still copies the whole store across.

The surface also grew past what is used. There are 101 query lanes. The fleet
calls 14 tools and seven feeds.

## Measured

One scan of this repository (625,018 records), 4 cores, Linux, AletheiaDB 0.6.0.
"New" is a throwaway loader that stores the same scan in the layout below. Open
time includes the index rebuild.

| | Egregore now | New layout |
|---|---:|---:|
| Memory at rest, after open | 1,593 MB | 420 MB |
| Open | 17.3 s | 1.8 s |
| Disk | 877 MB | 115 MB |
| Nodes and edges | 625,018 | 213,741 |

60 commits of zerg:

| | Copies (default) | `--history-versions` | New layout |
|---|---:|---:|---:|
| Memory at rest, after open | 1,448 MB | 941 MB | 237 MB |
| Open | 12.7 s | 6.9 s | 0.7 s |
| Disk | 919 MB | 464 MB | 83 MB |

Queries on the new layout, in process, best of five:

| Question | Time | Rows |
|---|---:|---:|
| Symbol by name | 3 µs | 1 |
| Symbols by name prefix | 53 µs | 135 |
| Symbols of a file | 94 µs | 386 |
| Direct callers | 30 µs | 34 |
| Callers to three hops | 96 µs | 104 |
| Possible callers of an `as_str` | 2.6 ms | 2,418 |
| Ten most complex functions | 19 µs | 10 |

The 34 direct callers and the 2,418 possible callers are the counts that
Egregore gives today.

On the same scan, `eg query symbol --data-dir` takes 28 s and 3.1 GB, because it
copies and opens the store first. Through the daemon, the first call hit the
query time limit and the second took 2.6 s. The tools of ADR 0024 are much
better than that: 0.1 to 0.3 s for `symbol_context` on a store of 840,000
records.

What these numbers leave out:

- The query times have no rendering and no network.
- The new layout does not store the `producer` block of each record. It keeps
  one edge per file and outside name in place of 46,331 `Diagnostic` nodes, so
  it loses the line of each outside call.
- The history loader did not write deletions.
- The index Sprite also holds logs, runs, board posts and GitHub records. They
  were not measured.

## Decision

### 1. A schema that the engine can query

Properties have real types. Nothing that a question filters on is inside a JSON
string.

| Label | One node per | Indexes |
|---|---|---|
| `Repo` | repository | `key` |
| `File` | path | `key`, `path` (ordered) |
| `Symbol` | symbol | `key`, `name` (ordered), `short_name`, `path`, `complexity` (ordered) |
| `Candidates` | distinct set of guesses | `name` |
| `Outside` | name with no definition in the repository | `name` (ordered) |
| `Commit` | commit | `sha` (ordered) |
| `Task`, `Run`, `Decision`, `Failure`, `Observation`, `Post`, `ErrorSignature`, `SpanSignature` | thing that an agent or feed reports | `key`, and time (ordered) |

`path` starts with the repository, so a prefix read stays in one repository.
There is one edge per source, label and target. Call sites are a property of it.

### 2. A guess is stored once

An unresolved call is `(caller)-[:MAY_CALL]->(Candidates)-[:CANDIDATE]->(symbol)`.
Callers with the same possible targets share one `Candidates` node. No candidate
is lost:

| Repository | Guessed edges now | Sets | Edges after |
|---|---:|---:|---:|
| egregore | 406,761 | 1,073 | 48,210 |
| littleguy | 199,873 | 2,093 | 37,311 |
| zerg | 102,565 | 1,379 | 21,519 |

`MAY_CALL` is its own label. A walk over `CALLS` never crosses a guess unless the
question asks for it.

### 3. History is the versions of a node

- A symbol is one node for its whole life. A commit that changes it adds one
  version, valid from the commit time.
- Line numbers live in one property of the `File` node. A commit adds one
  version per changed file, not one per symbol that moved.
- History follows the first parents of the default branch, as the code feed does
  already. The namespaces of ADR 0025 for side branches go away.
- A deleted symbol gets a version with `live: false`. It stays searchable, and a
  file that returns continues on the same node.
- Valid time on a node only goes forward. ADR 0025 point 6 stays.

A question about the past finds the node by its key, name or path, which never
change, and then reads that node at the time. This takes 4 µs. An `AS OF` query
by name took 23 ms on the same store, because property indexes hold the current
state only.

### 4. A tool is a query and a renderer

Each tool runs one or a few fixed queries and formats the rows. It never loads a
label to filter it in Rust. A test runs `EXPLAIN` on every fixed query and fails
on a scan of a label that grows with the code, unless the lane is a whole-code
analysis (section 6). Long lists page with a cursor.

Agents also get one new tool, `query`: read-only Cypher with a cursor and the
AletheiaDB resource limits.
A new question then needs no Egregore release.

### 5. One process owns the store

`eg serve` opens the store and answers from it. `egd`, the HTTP protocol between
them, the kept copies and the private read copies go away. Local commands talk
to a running `eg serve`, or open the store when none runs.

The extractor hands over one file at a time, and one commit is one transaction.
The scan no longer holds the whole graph: it peaked at 3.4 GB here.

### 6. Every command stays

Mark chose on 2026-12-27 to keep the whole surface: the 101 query lanes, the
audits, the importers, evidence packs and protected artifacts, next to the 14
tools and seven feeds of the fleet. What goes is the machinery under them: lookup
maps, deltas, head views, read plans, read copies and the sidecar index.

- **Lookups and walks** (`deps`, `who-imports`, `task`, `lifeline`) become fixed
  queries.
- **Whole-code analyses** (`clones`, `cycles`, `hash-order`) must see all the
  code. They page through it with a cursor and keep only the fields that they
  compare. They never build a full copy of the records.
- **`--graph` reads** load the file into an in-memory AletheiaDB store and run
  the same query. So a lane has one implementation.
- **Facts that only some lanes read** keep a place. The lines of an outside call
  are a property of its edge. The `producer` block is one node per ingest, for
  `producer-drift`.

## Invariants

1. One key has one node. One source, label and target has one live edge.
2. A write whose content is equal to the stored content adds no version.
3. A deleted symbol is never answered as live.
4. An agent claim, a code fact, a check and a runtime record keep separate
   labels. A claim is never evidence for itself.
5. No raw secret reaches the store.
6. No tool or lane reads a number of rows that grows with the repository, unless
   its answer does or it is on the list of whole-code analyses. A test holds the
   list.

The choice between create, update, delete and no write is a pure function of the
stored and the new state. It gets a Verus proof of invariants 1 to 3, and
property tests against a model.

## What AletheiaDB lacks

| Gap | Effect here |
|---|---|
| Cursors exist only in the MCP and HTTP servers. `execute_query_page`, `find_nodes_page_at` and `stable_now` are private to the crate | **Needed first.** A public paging call in Rust |
| Property indexes do not serve `AS OF` | Worked around: find by a fixed property, then read at the time |
| No index on edges, and none on two properties | Not needed. An edge is found from its node, and `path` holds the repository |
| Backups and replicas do not carry index definitions | `eg serve` enables its indexes at each start, which does nothing when they exist |
| The newest version of every node stays in memory | Sets the memory floor. The new layout has a third of the entities |

## Plan

Each step is one pull request or a short series. The old path works until step 8.

1. **AletheiaDB:** a public paging call in Rust. Then a release.
2. **Store crate:** the schema, the write function with its proof, and a memory
   and open-time budget that CI checks on a fixed scan.
3. **Extractor:** one file at a time, candidate sets, lines on the file.
4. **Code tools:** `symbol_context`, `blast_radius`, `browse_nodes`,
   `node_neighbors`, `symbol_at`, `search_code`, and `query`. A test compares
   each answer with the old one on the fleet's repositories. Each difference is
   fixed or written down.
5. **Memory and feeds:** the write tools, `failure_history`, `task_evidence`,
   `hot_paths`, `inspect_store`, `store_freshness` and the seven feeds.
6. **Switch:** one service in place of two, which needs a zerg change. The new
   store starts in a new directory next to the old one. Code is read again from
   Git. Decisions, failures, observations and other records that no feed can send
   again are copied from an export. The old directory stays until Mark says that
   it can go.
7. **The other lanes and commands**, in groups: structure, history, inventory,
   memory and project, audits and evidence. Each group has the comparison of
   step 4. Until its group is done, a lane reads a store of the old layout, which
   local commands can still make.
8. **Delete** the old adapter, the daemon and the delta code.

**Stop rule:** if step 4 does not keep the memory under half of today's on the
fleet's repositories, or an answer is worse for a reason that the layout cannot
fix, stop and return to this ADR.

## Consequences

- Two layouts live side by side from step 2 to step 8. This is the price of
  keeping every lane. The fleet has its gain at step 6.
- Egregore stays as wide as it is. The code gets smaller where it did the work of
  the database, not where it answers a question.
- Record IDs change. A handle that an agent saved from the old store does not
  resolve in the new one. Step 6 keeps the old ID on the copied records.
- The state at a commit inside a merged side branch is no longer stored. The
  answer names the merge commit that brought it in. The served index has worked
  this way since the code feed was built.
- A bug in the AletheiaDB planner becomes a wrong answer here. The comparison in
  step 4 and the counts above guard against it.
- Issues #756, #767 and #779 are wrong answers about what is current. With one
  node per symbol there is one place to decide it. Each issue still needs its own
  test.

## Alternatives

- **Add property indexes to the current layout.** It removes the maps at open. It
  keeps the 406,761 guessed edges, the copies of moved symbols and the second
  process, which are most of the memory.
- **Make `--history-versions` the default.** It is a third less memory at rest on
  zerg's history, against 84% here. It keeps the rebuild of the record stream on
  top.
- **Use the AletheiaDB server directly.** Agents could query it today, but it
  knows nothing of redaction, authors or code. `eg serve` embeds the database and
  passes the `query` tool through.
- **DuckDB or SQLite for the code graph.** Both would use less memory for rows.
  Neither has versions in two times or graph walks, and it would leave two stores
  to keep equal.
