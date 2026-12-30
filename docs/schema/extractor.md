# The extractor of the new store

Step 2 of ADR [the-database-is-the-engine](../adr/the-database-is-the-engine.md),
in `src/engine/extract`. It reads the code of a repository into
[the new store](store.md). `eg serve --engine` feeds a store with it.

The parsers and the rules that resolve calls are those of `eg scan`. The
extractor drops the records of a file before it reads the next one, and keeps
only what the resolver needs. So no graph of the repository is ever in memory.

## Where each fact goes

| `eg scan` | The new store |
|---|---|
| The record ID of the repository | `Repo.record`, whole: it is not made from what the store has |
| `Module` | `Symbol` with `kind: "module"` |
| The span of a symbol | `File.lines`, packed |
| `PanicRiskSite`, `UnsafeSite`, `LintSuppression`, `DebtMarker`, and the `Diagnostic` of a syntax error | `File.marks`, packed |
| Crate attribution | `File.package` and `manifest`, or `no_package` with the reason |
| `CALLS`, resolved | `CALLS` with `sites` |
| `CALLS`, matched by text only | `CALLS` with no `sites`. Python, TypeScript and Go have only these |
| `CALLS`, ambiguous | `MAY_CALL` to a `Candidates` node |
| `CALLS`, unresolved, and unsupported macros | `USES_OUTSIDE` to an `Outside` node, with `sites` |
| `Import` | One `Import` node per text. The `IMPORTS` edge has `sites`, `scope` and `doc` |
| Nothing | `MENTIONS` from an `Import` to each symbol of this repository that its text names |
| `IMPORTS` of a file or a module | `IMPORTS` from the file, with `scope` |
| `DependencyDeclaration` | `Dependency`, contained by the `File` of its manifest |
| Producer, scan coverage, files that no parser could read | The `Ingest` node of the scan |

[The query lanes](lanes.md) get the records of `eg scan` back from these facts.
The last column of a file is in `File.end_column` for them.

`path` starts with the name of the repository. The text of a symbol is in
`Symbol.source`; the text of a whole file is not stored. A marker replaces each
secret in a source, a signature or a doc, as `eg scan` does, and
`Ingest.redacted` counts them. There is no `--raw-literals` here.

`engine::store::pack` reads and writes the packed values. Sites count from the
start of the symbol that has the edge, so code that only moves changes no edge.
The links of the file itself, such as its imports, count from the first line.

## Keys

- A file, a symbol and a dependency keep the start of the hash in the record ID
  of `eg scan`. So one can be found from the other.
- A `Candidates` node is known by its repository, its rule (`breadth`) and its
  name, not by its members. A new method `as_str` adds one `CANDIDATE` edge, and
  no caller changes. A set that no rule describes (`breadth: "these"`) is known
  by its members.
- A set holds every candidate, so it can hold the caller too. A reader leaves the
  caller out.
- `Outside` and `Import` nodes belong to one repository.

## How a scan writes

- It compares each file with what the store has, and writes the difference. The
  same code again writes nothing, also from a new process.
- When no read file and no package of a manifest differs from the last write, an
  extractor does not work out again what the code means. So a commit of the docs
  costs little ([numbers](../perf/store-replay-baselines.md)).
- A write that changes something adds one `Ingest` node, and sets `head`, `dirty`
  and `ingested` of the `Repo`. A new problem, such as a file that no parser can
  read, is a change too. A file with a syntax error is read and is a problem as
  well (`syntax_error <path>`), because symbols of it can be missing.
- A write of the commit that the store already has, with no dirty tree before or
  now, is a [correction](store.md#how-a-write-works). The code is the same, so
  only the extractor can differ. It is true from one microsecond after the last
  write, whatever the clock says, and its `Ingest` node has `corrects: true`. A
  version, or the end of an edge, at the time of such a node is not a change of
  the code.
- So a process that starts first writes the commit in `Repo.head`, and then the
  next one. It has to read all files then anyway. If it skips this, the versions
  of the next commit mix changes of the code with changes of the extractor.
- A write that is not later than the last one starts one microsecond after it.
- A write that fits in one transaction is all or nothing. A first scan of a large
  repository takes several. Each node is written with the link that holds it, and
  removed after everything in it. So a scan that stops half way leaves nothing
  that the next one does not find.

## How history is read

`Extractor::replay` writes the commits of a Git repository that the store does
not have, the oldest first.

- The commits are the first parents of `HEAD`. What a merge brought in is one
  step.
- It reads Git objects and never touches the checkout. Between two commits it
  reads only the files that differ.
- A commit is one `Commit` node, with `PARENT_OF` from the commit before it.
  `changed` lists each file that differs, code or not. The subject and the author
  go through the mask for secrets.
- `Commit.merged` has the other commits that a merge brought in, with their author,
  dates, subject and changed files, each against its first parent. They are packed
  into the merge, because a node costs about 4 KB and the store has no code for them.
- The code of a commit and its node are true from `Commit.time`. When a clock
  goes back, that is one microsecond after the commit before it, and `committed`
  has the time that Git gives. A commit from the future is true from now.
- A call that stops half way goes on after its last commit. After a push that
  replaced commits, it goes on after the last one that is still there.
- The first call of a process that has commits to write first reads the commit in
  `Repo.head` again, so a new extractor corrects it. When Git no longer has that
  commit, this step does not run.
- When a branch goes back to a commit that the store has, the live code becomes
  that of the commit. This is true from just after the last write, and
  `Commit.time` does not change.
- A limit on the number of commits is for the first call. A later one leaves no gap.
- A store that was scanned before it knew a commit takes only the newest one. A
  write is never true before an earlier write.

On 2026-12-28, 4 cores:

| | Commits | Time | First commit | Memory after an open |
|---|---:|---:|---:|---:|
| mercer | 21 | 2.4 s | 0.1 s | 53 MB |
| zerg | 60 | 35 s | 4 s | 267 MB |
| egregore | 40 | 73 s | 11 s | 447 MB |

```powershell
cargo run --release --example engine_replay -- <dir> [newest]
```

## The comparison with `eg scan`

`cargo xtask store` scans this repository both ways and compares every file,
symbol, place, call, guess, import and mark. It fails on any difference but
these:

- `eg scan` finds calls inside one file by their text and overlooks some, such as
  `Self::new(..)`. The store has them. The comparison counts them as `beyond`.
- `eg scan` says `production` of a module in a file that only tests load. The
  store says `test`, as for the functions in it.
- `eg scan` calls a macro with several definitions unsupported. The store has
  them as candidates.

On 2026-12-27:

| | Calls | Beyond | Guesses | Beyond | Missing |
|---|---:|---:|---:|---:|---:|
| egregore | 40,211 | 225 | 486,522 | 1,580 | 0 |
| littleguy | 23,462 | 247 | 199,873 | 619 | 0 |
| zerg | 17,726 | 75 | 102,565 | 182 | 0 |

autumn-harvest (3,167 files, 133,767 nodes, 761,203 edges) takes 48 s to read.
It has no comparison, because `eg scan` of it ran out of memory next to the
store on a machine with 16 GB.

To compare another repository:

```powershell
cargo run --release --example engine_parity -- <dir>
```
