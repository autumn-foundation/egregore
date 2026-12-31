# The new store

The store of ADR [the-database-is-the-engine](../adr/the-database-is-the-engine.md),
in `src/engine/store`. [`eg init`](../cli/init.md), `eg refresh`, `eg watch` and `eg serve` make it
in a new directory. [The extractor](extractor.md) writes code to it, the feeds and `eg ingest`
write [reports](reports.md), and [the tools](tools.md) and [the lanes of `eg query`](lanes.md) read
both. A directory that an earlier `eg` made keeps the old layout
([schema-versioning.md](schema-versioning.md)).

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

## The directory

The file `egregore-store` in the directory names the layout (`layout 1`). The
store opens a new or empty directory, or one with this file. It refuses a store
of the old layout, so the two never mix.

## The budget

`cargo xtask store` [scans](extractor.md) this repository
and opens the store in a new process. CI fails past these limits:

| | Limit | Measured 2026-12-27, 4 cores | Old layout, same size |
|---|---:|---:|---:|
| Memory at rest | 520 MB | 369 MB | 1,593 MB |
| Open | 5 s | 1.6 s | 17.3 s |
| Most memory of a scan | 1,300 MB | 982 MB | 3,400 MB |

The scan had 882 files, 31,768 nodes and 180,290 edges. The repository grows, so
look at these counts first when a limit is passed. On 2026-12-30 it had 34,643 nodes
and 204,980 edges, and took 449 MB at rest. The first limit was 450 MB.
