# The query lanes on the new store

Step 6 of ADR [the-database-is-the-engine](../adr/the-database-is-the-engine.md).
`--data-dir` of `eg query` can name a store of the old layout or
[the new store](store.md) of `eg serve --engine`. This page says which lanes read
the new store, how, and what is different.

## How a lane reads

A lane is a function over records, and it stays that function. What changes is
where its records come from. `src/engine/records.rs` makes the records of
`eg scan` again from the nodes and links of the store, with **the same record
IDs**. `src/cli/engine_read.rs` says what each lane needs:

| Reads | Lanes |
|---|---|
| One symbol or file and what its answer needs, found by index and link | `symbol`, `file`, `at`, `deps`, `transitive-callers`, `transitive-callees`, `tests`, `change-impact` |
| The files that have imports | `who-imports` |
| All the code | `symbols`, `diagram`, `path`, `who-constructs`, `implementors`, `uses`, `cycles`, `load-bearing`, `stability`, `orient`; and `symbol --package`, `who-imports --repo` |

A handle that names nothing makes a lane of the first group read all the code,
because its answer then suggests names.

A lane reads a private copy of the store, as with the old layout
([embedded-concurrency.md](../cli/embedded-concurrency.md)). So it works next to a
running `eg serve`, and never writes.

`--graph` still reads JSONL. The lane is the same function, so both give one
answer.

## Lanes that refuse the new store

Every other lane, and `ingest`, `refresh`, `export` and the audits, say that they
do not read the new store yet, and end with an error. They never give an empty
answer. The same is true for `--at`, `--as-of`, `--tx-as-of` and `--all-history`
of the lanes above, and for a handle of a task, such as `#12`. `context`, `locate`,
`subsystem`, `blast-radius`, `evidence-path`, `cost` and `resolve` are about code,
but they join tasks, claims or runtime data, so they come with that group. The
tools of `eg serve` answer most of these questions today ([tools.md](tools.md)).

## Cost

This repository on 2026-12-29, about 812,000 records, 4 cores:

| Lane | Old store | New store |
|---|---|---|
| `symbol`, `file`, `deps`, `change-impact`, `who-imports` | 30 to 33 s, 3.3 to 3.5 GB | 2.4 to 2.7 s, 0.5 GB |
| `cycles`, `load-bearing` | 28 to 30 s, 3.4 to 3.5 GB | 11 to 12 s, 3.7 to 3.9 GB |

`tests` and `transitive-callees` follow guessed calls too, which reach a large part
of this repository: 7 to 8 s and about 2 GB.

The old store had 10% fewer records in this test, because `eg scan` obeys the
`exclude` of `egregore.toml`. Most of the 2.5 s opens the store. A lane that reads
all the code still holds all its records in memory.

## What is different

Tests compare the records with those of a scan
(`tests/engine/records.rs`), and the answer of each lane with `--graph`
(`tests/engine/records/lanes.rs`). `cargo xtask store` compares all records of this
repository. `tests/engine/records/same.rs` allows these differences and no others:

- **Time.** `valid_time` says from when the code is as it is. A scan gives the time
  when it ran.
- **Who wrote it.** There is no `producer`.
- **Text of a file.** The summary of a `File` has its first line only. The source
  of a symbol is there.
- **Words.** The summary of an edge is made again. A scan can take a part of a long
  name for a secret and hide it in a summary, but never in the `name`. The store
  hides secrets in sources, signatures and docs, and shows the name.
- **More calls inside one file.** The store has guessed calls that the scan
  overlooks, so a count such as `calls_ambiguous_excluded` can be higher.
- **Edges that a scan writes twice** are there once. A count of edges can be lower.
- **Role of a module.** A module in a file that only tests use has the role `test`.
  A scan can say `production`.
- **An import that an owner has more than once.** Its places are kept. Its role and
  doc are one for all of them.
- **The place of an unknown name** is the first one in the file.
- **Findings of the run.** `ScanCoverage`, `redaction_evidence` and syntax errors are
  in the `Ingest` node, and are no records yet. So `extraction_completeness` does not
  name a file with a syntax error.

An import, a mark or an unknown name has no node of its own, so its record ID is
looked for file by file. A mark is not found by its name.

A deleted symbol comes back as `status: deleted`, with the same `deletion` as in the
[tools](tools.md#what-is-different-from-today): `commit`, `absent_at_head`, or
`refresh` for a working tree with uncommitted changes, and no `tombstone_record_id`.

A store that `eg serve --engine` made before this page needs the next code feed
before a lane can read it. Until then the error says that the repository has no
record ID.
