# The Database Is the Engine

## Status

Accepted, 2026-12-27. Mark asked for it: use the cursors and property indexes
of AletheiaDB 0.6, and stop doing in Egregore what the database does.

All seven steps are built: [the store](../schema/store.md), [its extractor](../schema/extractor.md),
[the tools](../schema/tools.md), [one service](../cli/serve.md) and
[the lanes and audits](../schema/lanes.md). The old adapter, the daemon and the delta code of the
store are gone. This replaces ADRs 0013, 0020, 0023, 0024, 0025 and 0026, and the daemon half of ADR
0003. ADRs 0009, 0015 and 0016 still hold for the graph files of `eg scan-history`. Those ADRs make
whole-store reads cheaper. This one removes the whole-store reads.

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

Whole-code questions on the same store, through `execute_query`. It is an
iterator, and large scans run on all cores (AletheiaDB ADR-0087). Best of seven,
4 cores:

| Question | Rows read | One core | All cores |
|---|---:|---:|---:|
| Every symbol, listed (clones, dead code) | 23,517 | 7.7 ms | 6.9 ms |
| Every proven call, listed (cycles) | 39,248 | 23 ms | 25 ms |
| Most-called symbols, top 20 | 39,248 | 51 ms | 42 ms |
| Calls into complex functions, by file | 39,248 | 34 ms | 17 ms |
| Text search in the docs of every symbol | 23,517 | 15 ms | 8 ms |
| Calls two deep, counted | 61,266 | 57 ms | 29 ms |
| Calls one to three deep, counted | 143,691 | 67 ms | 39 ms |
| Every guessed call, counted | 406,761 | 100 ms | 65 ms |

No question added more than 4 MB to the 380 to 430 MB at rest. For scale,
`eg query load-bearing --graph` takes 12.0 s and 2.4 GB on this scan today, and
`eg query cycles` 5.8 s and 2.4 GB. Those two load the file and also render, and
their answers have more fields, so this is not the same work. The gain comes from
the layout and from not loading everything. The cores add up to a factor of two on
counts, groups and filters, and nothing on a plain list.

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
| `File` | path | `key` (ordered), `path` (ordered) |
| `Symbol` | symbol | `key` (ordered), `name` (ordered), `short_name`, `path`, `complexity` (ordered) |
| `Candidates` | distinct set of guesses | `name` |
| `Outside` | name with no definition in the repository | `name` (ordered) |
| `Commit` | commit | `sha` (ordered), time (ordered) |
| `Ingest` | run of the extractor or of a feed | time (ordered) |
| `Task`, `Run`, `Decision`, `Failure`, `Observation`, `Post`, `ErrorSignature`, `SpanSignature` | thing that an agent or feed reports | `key` (ordered), and time (ordered) |

`path` starts with the repository, so a prefix read stays in one repository.
There is one edge per source, label and target. Call sites are a property of it,
counted from the first line of the caller, so a caller that moves changes no edge.
Every label has an ordered index on `key`. [store.md](../schema/store.md) has the
rest.

### 2. A guess is stored once

An unresolved call is `(caller)-[:MAY_CALL]->(Candidates)-[:CANDIDATE]->(symbol)`.
Callers with the same possible targets share one `Candidates` node. The node is
known by its rule and its name, such as every method `as_str`, so a new method
changes one edge and no caller. No candidate is lost:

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
- Valid time on a node only goes forward. ADR 0025 point 6 stays, with the one
  exception below.

**A new extractor corrects, it does not change** (added 2026-12-28). A new
extractor can read the same code otherwise. ADR 0025 refused that: "Such a
history needs a new store". But `CACHE_SCHEMA_VERSION`, which counts changes of
what the extractor says, went from 30 to 49 between 2026-12-10 and 2026-12-27,
and the new store also holds records that no feed can send again. A new store
each time is not an answer. Without a rule, each difference is a version that
looks like a change of the code. So:

- A write of the commit that the store already has, with no dirty tree, is a
  correction. A node or edge that stays keeps its time, and the past reads the
  better content. AletheiaDB does this itself: a write with the valid time of the
  last version replaces it, and the old content stays at its transaction time.
- What the old extractor missed or made up starts or ends at the time of the
  correction. The `Ingest` node of that time says `corrects`.
- A process that starts first writes the commit that the store has, then the next
  one. A new extractor always comes with a new process, and that process reads
  all files anyway.

Measured on this repository, one commit, read by an older extractor and then by
today's. "Older" is today's without one change:

| Without this change | Symbols that looked changed, of 26,536 | Now |
|---|---:|---:|
| `complexity` on a symbol, a new fact | 19,642 | 0 |
| Header and query credentials masked whole (2cf5c79e) | 6 | 0 |
| Private keys masked whole (f6c88b82) | 1 | 0 |
| Names too long together (8e1cb462), macro bindings (822f4e4c), star re-exports (9d55a297) | 0 | 0 |

So most fixes touch little, and a new fact touches most symbols. For
comparison, two days of real work here (76 commits) changed or added 2,067
symbols.

A question about the past finds the node by its key, name or path, which never
change, and then reads that node at the time. This takes 4 µs. An `AS OF` query
by name took 23 ms on the same store, because property indexes hold the current
state only.

### 4. A tool is a query and a renderer

Each tool runs one or a few fixed queries and formats the rows. It never loads a
label to filter it in Rust. A test runs `EXPLAIN` on every fixed query and fails
on a scan of a label that grows with the code, unless the lane is a whole-code
analysis (section 6).

Long lists page in one of three ways. AletheiaDB 0.6.0 has all of them:

- **A fixed list** is sorted by one ordered property, then by `key`, which is
  unique. The page token is that pair, so it survives a restart and no row is lost
  where many rows share a value. A page is at most three queries: the rest of the
  value (`n.p = $v AND n.key > $k ORDER BY n.key LIMIT 500`), the next values
  (`n.p > $v ORDER BY n.p LIMIT 500`), and the last of those values again by `key`,
  because the index does not order equal values by `key`. `key` has an ordered index.
  On 60,000 test nodes, 60% with one value, pages of 500 gave every row once, in
  order: 6 ms on average, 25 ms at most. A list sorted by a unique property needs
  one query, about 1 ms.
- **A whole-code analysis** reads the `execute_query` iterator to its end.
- **The `query` tool** keeps the iterator of an open cursor in `eg serve`, with a
  cap on open cursors. The iterator is owned and `Send`, and writes go on while it
  is open. It ends after 300 s or a restart, and the tool then says to ask again.

Rules for the iterator, each seen in a test on 0.6.0:

- A scan of the current state can miss a write made while it is open. A reader that
  needs one fixed moment pins it with `AS OF`, from `create_snapshot`.
- An `AS OF` scan reads only the first 50,000 nodes and gives no error past that.
  The store sets `max_schema_as_of_entities` above its node count, and a test
  checks that a pinned scan returns every node.
- The time limit runs from the start of the query, also while nobody reads.

Agents also get one new tool, `query`: read-only AQL and Cypher with a cursor and
the AletheiaDB resource limits. AQL is there because Cypher does not take
`[:CALLS*1..3]` from a filtered start.
A new question then needs no Egregore release.

### 5. One process owns the store

`eg serve` opens the store and answers from it. `egd`, the HTTP protocol between
them, the kept copies and the private read copies go away. Local commands talk
to a running `eg serve`, or open the store when none runs.

The extractor hands over one file at a time, and one commit is one transaction.
AletheiaDB holds 50,000 writes in a transaction, so the first scan takes several.
The scan no longer holds the whole graph: it peaked at 3.4 GB here.

### 6. Every command stays

Mark chose on 2026-12-27 to keep the whole surface: the 101 query lanes, the
audits, the importers, evidence packs and protected artifacts, next to the 14
tools and seven feeds of the fleet. What goes is the machinery under them: lookup
maps, deltas, head views, read plans, read copies and the sidecar index.

- **Lookups and walks** (`deps`, `who-imports`, `task`, `lifeline`) become fixed
  queries.
- **Whole-code analyses** (`clones`, `cycles`, `hash-order`) must see all the
  code. They read it as a stream and keep only the fields that they
  compare. They never build a full copy of the records.
- **`--graph` reads** load the file into an in-memory AletheiaDB store and run
  the same query. So a lane has one implementation.
  *Changed on 2026-12-29:* a lane stays a function over records, and
  `src/engine/records.rs` gives it the records of its answer from the store, with
  the record IDs of `eg scan`. `--graph` reads the file as before. A lane still has
  one implementation, and its answer has the same IDs in both. The first group
  shows the price: a whole-code analysis holds all the records that it reads, 3.9 GB
  for this repository. [lanes.md](../schema/lanes.md) has the numbers.
- **Facts that only some lanes read** keep a place. The lines of an outside call
  are a property of its edge. Panics, unsafe code and lints turned off are one
  packed property of the file. The `producer` block is one node per ingest, for
  `producer-drift`.

**Three commands go with the old store** (added 2026-12-30, chosen by Mark).
`query drift`, `query drift-reach` and `audit schema-constraints` are not brought to
the new store. They work on a store of the old layout until step 7 deletes it. No
`eg` command writes the records that the two drift lanes read. The new store checks
each write against its own schema, which is what `schema-constraints` is for. The
record of issues and pull requests shows no use of any of the three (#870).
*Changed on 2027-01-01 by Mark:* the two drift lanes stay. The store has the vectors of each
version, and the temporal vector index answers them
([Vectors in the Store](vectors-in-the-store.md)).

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

Nothing here blocks the build. It starts on 0.6.0, with no new release.

| Gap | Effect here |
|---|---|
| No public call to resume a query at a position. The iterator of `execute_query` pages inside one process only | Not needed. Only a `query` cursor that outlives a restart would use it |
| `STARTS WITH` takes no parameter in Cypher, and `IN` reads the whole label | Worked around: a range on the ordered index, and one lookup per value |
| `RETURN` of properties of one node gives the whole node, and `DISTINCT` compares nodes | Worked around: the store reads `RETURN` and makes the row (#869) |
| Property indexes do not serve `AS OF` | Worked around: find by a fixed property, then read at the time |
| No index on edges, and none on two properties | Not needed. An edge is found from its node, and `path` holds the repository |
| Backups and replicas do not carry index definitions | `eg serve` enables its indexes at each start, which does nothing when they exist |
| The newest version of every node stays in memory | Sets the memory floor. The new layout has a third of the entities |

## Plan

Each step is one pull request or a short series. The old path works until step 7.

1. **Store crate:** the schema, the write function with its proof, and a memory
   and open-time budget that CI checks on a fixed scan.
2. **Extractor:** one file at a time, candidate sets, lines on the file.
3. **Code tools:** `symbol_context`, `blast_radius`, `browse_nodes`,
   `node_neighbors`, `symbol_at`, `search_code`, and `query`. A test compares
   each answer with the old one on the fleet's repositories. Each difference is
   fixed or written down.
4. **Memory and feeds:** the write tools, `failure_history`, `task_evidence`,
   `hot_paths`, `inspect_store`, `store_freshness` and the seven feeds.
5. **Switch:** one service in place of two, which needs a zerg change. The new
   store starts in a new directory next to the old one. Code is read again from
   Git. Decisions, failures, observations and other records that no feed can send
   again are copied from an export. The old directory stays until Mark says that
   it can go. The published package cannot name a crate that is not published, so
   the store and the extractor move into it or are published first.
6. **The other lanes and commands**, in groups: structure, history, inventory,
   memory and project, audits and evidence. Each group has the comparison of
   step 3. Until its group is done, a lane reads a store of the old layout, which
   local commands can still make.
7. **Delete** the old adapter, the daemon and the delta code, with the three commands
   that section 6 names.

**Stop rule:** if step 3 does not keep the memory under half of today's on the
fleet's repositories, or an answer is worse for a reason that the layout cannot
fix, stop and return to this ADR.

## Consequences

- Two layouts live side by side from step 1 to step 7. This is the price of
  keeping every lane. The fleet has its gain at step 5.
- Egregore stays as wide as it is. The code gets smaller where it did the work of
  the database, not where it answers a question.
- Record IDs change. A handle that an agent saved from the old store does not
  resolve in the new one. Step 5 keeps the old ID on the copied records.
- The state at a commit inside a merged side branch is no longer stored. The
  answer names the merge commit that brought it in. The served index has worked
  this way since the code feed was built.
- A bug in the AletheiaDB planner becomes a wrong answer here. The comparison in
  step 3 and the counts above guard against it.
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
