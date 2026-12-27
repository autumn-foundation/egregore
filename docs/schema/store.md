# The new store

The store of ADR [the-database-is-the-engine](../adr/the-database-is-the-engine.md),
in `crates/egregore-store`. **Nothing in `eg` uses it yet.** The extractor
writes to it from step 2 of the plan. Until step 5, `--data-dir` means a store
of the old layout ([schema-versioning.md](schema-versioning.md)).

## What it holds

`crates/egregore-store/src/schema.rs` is the list: each label, its properties,
their types and indexes, and which labels an edge can join. A write of anything
else is an error.

The store adds three properties to each node:

| Property | Meaning |
|---|---|
| `key` | The key, unique in the label. It has an ordered index |
| `live` | `false` when the node is deleted. A query that wants the current code must ask for `live: true` |
| `since` | The time from which this version is true, in microseconds |

Properties marked `fixed` never change in the life of a node. Property indexes
hold the current state only, so a question about the past finds the node by a
fixed property and then reads it at the time.

## How a write works

A `Batch` says what must be there and what must be gone, from one moment.
`Store::apply` writes it in one transaction, all or nothing.

| Stored | Wanted | Write |
|---|---|---|
| Nothing | Content | A new node |
| Live, same content | Content | None |
| Live, other content | Content | A version |
| Deleted | Content | A version, on the same node |
| Live | Gone | A version with `live: false`. Its edges end |
| Nothing, or deleted | Gone | None |

This table is `rule::choose`, and Verus proves what follows from it
([formal/verus](../../formal/verus/README.md)).

- The versions of a node always go forward in time. When a commit date goes
  back, the version starts one microsecond after the one before it. A date in
  the future counts as now.
- An edge that ends stays readable at the times before its end.
- A batch that changes what an earlier one wrote needs a later time. A commit
  whose date is not later takes the time of the commit before it and one
  microsecond. Then a read of any moment is exact.
- When a node comes back, its edges must be given again.
- One batch needs at most 50,000 writes, the limit of one AletheiaDB
  transaction. A larger one is an error, and nothing is written.

## The directory

The file `egregore-store` in the directory names the layout (`layout 1`). The
store opens a new or empty directory, or one with this file. It refuses a store
of the old layout, so the two never mix.

## The budget

`cargo xtask store` runs the tests, then writes one fixed scan with the counts of
this repository and opens it in a new process. CI fails past these limits:

| | Limit | Measured 2026-12-27, 4 cores | Old layout, same size |
|---|---:|---:|---:|
| Memory at rest | 450 MB | 372 MB | 1,593 MB |
| Open | 5 s | 1.7 s | 17.3 s |

The scan is generated, because the extractor of step 2 is not there yet. The old
layout was measured on a real scan of this repository.
