# The store

The store of ADR [the-database-is-the-engine](../adr/the-database-is-the-engine.md),
in `src/engine/store`. [`eg init`](../cli/init.md), `eg refresh`, `eg watch` and `eg serve` make it
in a new directory. [The extractor](extractor.md) writes code to it, the feeds and `eg ingest`
write [reports](reports.md), and [the tools](tools.md) and [the lanes of `eg query`](lanes.md) read
both. A directory that an `eg`
from before this store made is refused ([store-upgrade.md](../cli/store-upgrade.md)).

## What it holds

`src/engine/store/schema.rs` is the list: each label, its properties,
their types and indexes, and which labels an edge can join. A write of anything
else is an error.

The store adds three properties to each node:

| Property | Meaning |
|---|---|
| `key` | The key, unique in the label: the database refuses a second node with it. It has an ordered index |
| `live` | `false` when the node is deleted. A query that wants the current code must ask for `live: true` |
| `since` | The time from which this version is true, in microseconds |

Properties marked `fixed` never change in the life of a node. Property indexes
hold the current state only, so a question about the past finds the node by a
fixed property and then reads it at the time. A node that was deleted and comes
back starts another life, and its fixed properties can differ. Then a lookup by
the old value no longer finds the first life. Only a repository that somebody
forgot and scanned again has such nodes: its commits.

## How a write works

A `Batch` says what must be there and what must be gone, from one moment.
`Store::apply` writes it in one transaction, all or nothing.

| Stored | Wanted | Write |
|---|---|---|
| Nothing | Content | A new node |
| Live, same content | Content | None |
| Live, other content | Content | A version |
| Deleted | Content | A version, on the same node |
| Live | Gone | A version with `live: false`. Its edges end, but not the `ABOUT` of a report on it |
| Nothing, or deleted | Gone | None |

This table is `rule::choose`, and Verus proves what follows from it
([formal/verus](../../formal/verus/README.md)).

- The versions of a node go forward in time. When a commit date goes
  back, the version starts one microsecond after the one before it. A date in
  the future counts as now.
- A batch can be a **correction**: the last write was wrong, and nothing changed
  in the world. A node or edge that stays keeps the time of its last version, so
  `since` still says when the code changed. A read of the past gives the better
  content, and `Store::history` leaves out what it replaced. The replaced content
  stays in the database at the time when it was written, so a correction removes
  no secret. What was missing starts at the time of the correction, and what
  should not be there ends then.
- An edge that ends stays readable at the times before its end.
- A batch that changes what an earlier one wrote needs a later time. A commit
  whose date is not later takes the time of the commit before it and one
  microsecond. Then a read of any moment is exact.
- When a node comes back, its edges must be given again.
- A batch can give a node its own date (`Batch::date`), so reports of many moments
  go in one transaction.
- `Store::apply_from` makes a batch from what the store says. No other write comes
  between the read and the write.
- One batch needs at most 50,000 writes, the limit of one AletheiaDB
  transaction. A larger one is an error, and nothing is written.

## How a read works

- `Store::entry`, `arrows` and `read_entry` read one node or its links, now or at
  a time (`entry_at`, `arrows_at`).
- `Store::ask` runs a fixed Cypher text with parameters and returns nodes.
  `visit` does the same and gives them one at a time. `explain` returns the plan.
- `Store::question` runs a text that a person or an agent wrote, in Cypher or
  AQL. It refuses each clause that writes, and returns an open iterator, so a
  large answer takes no memory until somebody reads it. `db/columns.rs` names the
  columns and applies `DISTINCT` where AletheiaDB 0.6.0 does not.
- Every query stops at 300 s or 256 MB of its own memory.

## Vectors

`src/engine/store/db/vectors.rs` has the two questions of the vector index: what is near to a
vector, and which nodes had a change of at least a distance. Both are approximate about which
node to look at, and the versions of the nodes give the exact answer.

- A property of the kind `Vector` holds one. `index_vectors` gives the property an index with a
  width, which stays for the life of the store.
- A `Vector` node says in `of` what its text is of, and in `model` which `EmbeddingModel` made
  it. `src/engine/tools/vectors.rs` keeps these in step with the code.
- The index of the past has a snapshot for each transaction. The last two are in memory.
- With encryption, the files of the index are encrypted too.

ADR [vectors-in-the-store](../adr/vectors-in-the-store.md) has the reasons and the numbers.

## Old versions are on disk

Memory holds the current version of each node and link. The versions before it are in the
cold tier of AletheiaDB, sorted files under `cold.redb.sorted/` in the store directory. A
read of the past finds a version in memory or on disk and answers the same.

- While the store is open, a background flush moves old versions to disk. It runs often
  enough for a long history: a feed of many commits does not keep them all in memory.
- `Store::save` moves the rest, then saves the indexes. So the next open does not load them.
- A save writes what changed since the last one, not the whole store.
- With encryption, the cold tier is encrypted too.
- A private copy for a read has the cold tier, and moves nothing.

## The directory

The file `egregore-store` in the directory names the layout (`layout 1`). The
store opens a new or empty directory, or one with this file. It refuses a store
of an older layout.

### The log

AletheiaDB writes each change to the log in `wal/` first. It deletes a file of the log only when
a save has everything in it and no unique constraint is recorded in it. So the first file stays.

A new store gets the empty file `egregore-small-log`. Its log has files of 4 MB, and one full
file stays beside the open one. A write is never split, so a large first commit makes one larger
file. Each `eg query --data-dir` copies and reads the log, so a small one makes each query
cheaper.

A store without that file is from before. It keeps files of 64 MB, and two full ones. To get a
small log, build the store again with `eg init`
([how to keep the reports](../cli/store-upgrade.md#a-smaller-log)).

The deleted log is of no use to recovery. It would be needed only to restore a moment of the past
from the log, or for a replica that was away. Egregore does neither.

## The budget

`cargo xtask store` [scans](extractor.md) this repository
and opens the store in a new process. CI fails past these limits:

| | Limit | Measured 2026-12-31, 4 cores |
|---|---:|---:|
| Memory at rest | 520 MB | 362 MB |
| Open | 5 s | 1.5 s |
| Most memory of a scan | 1,300 MB | 859 MB |

The scan had 926 files, 30,682 nodes and 168,095 edges. The repository grows, so
look at these counts first when a limit is passed.

A whole history, first commit to last, with `cargo run --release --example engine_replay -- <repo>`
on 2026-12-31. The first number is AletheiaDB 0.6.0, which kept old versions in memory:

| | zerg, 235 commits | egregore, 160 commits |
|---|---:|---:|
| Memory at rest | 358 → 313 MB | 586 → 536 MB |
| Most memory of the replay | 572 → 588 MB | 1,197 → 1,035 MB |
| Open | 1.4 → 1.2 s | 2.7 → 2.2 s |
| Save with nothing new | 987 → 4 ms | 1,761 → 3 ms |

Most of the memory at rest is the current code, so it follows the size of the code and not the
length of the history.
