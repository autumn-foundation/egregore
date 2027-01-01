# The query lanes on the store

`--data-dir` of `eg query` names [a store](store.md). This page says how each lane reads
it, and what is different from the same lane over a file (`--graph`).

## How a lane reads

A lane is a function over records, and it stays that function. Only the
place of its records differs. `src/engine/records.rs` makes the records of
`eg scan` again from the nodes and links of the store, with **the same record
IDs**. `src/cli/engine_read.rs` says what each lane needs:

| Reads | Lanes |
|---|---|
| One symbol or file and what its answer needs, found by index and link | `symbol`, `file`, `at`, `deps`, `transitive-callers`, `transitive-callees`, `tests`, `change-impact` |
| The files that have imports | `who-imports` |
| The commits and the files that each one changed | `churn`, `coupling`, `hidden-coupling` (and all the code of now), `ownership` |
| The versions of one symbol | `lifeline`, `who` |
| The code at two commits, and what differs between them | `deltas`, `public-api-deltas` |
| Each version of every symbol | `recency`, `hotspots`, `clone-divergence` |
| All the code | `symbols`, `diagram`, `path`, `who-constructs`, `implementors`, `uses`, `cycles`, `load-bearing`, `stability`, `orient`; and `symbol --package`, `who-imports --repo` |
| All the code, to list something of it | `public-api`, `undocumented`, `unreferenced`, `dead-code`, `deprecated-symbols`, `complexity`, `diagnostics`, `risk-markers`, `suppressions`, `unsafe-sites`, `unsafe-reach`, `panic-reach`, `effects`, `async-blocking`, `dropped-errors`, `lock-order`, `who-matches`, `swapped-args`, `test-hazards`, `hash-order`, `call-habits`, `unwrap-expect`, `debt-markers`, `manifest-deps`, `advisories`, `advisory-paths`, `clones`, `near-clones`, `rename-slips`, `stale-mentions` |
| Every report, and the code that reports name | `task-ready`, `task-overlap`, `task-evidence-gate`, `task-list`, `candidates`, `policy`, `audit`, `retirement`, `memory`, `sessions`, `session`, `track-record`, `cost` |
| Every report, and all the code | `context`, `subsystem`, `locate`, `resolve`, `evidence-path`, `failures`, `failure-hotspots`, `blind-spots`, `belief-timeline`, `conflicts`, `task`, `verification-coverage`, `verification-freshness`, `trust-audit`, `redaction-audit` |
| Every report, and the commits | `bench` |
| Every report, all the code, and at each commit what the frames of errors name | `error-context`, `log-deltas` |
| Every report, all the code, and what the spans of an older build ran | `hot-paths`, `blast-radius`; with `--range` also what differs between the two commits |
| Every report, all the code, and the commits with their files | `error-owners` |
| Every report, the commits, and code of the past | `evidence-freshness` (each version, and each place of the code that claims cite), `origin` (one symbol), `changes` (the files of each commit in the range) |

A handle that names nothing makes a lane of the first group read all the code,
because its answer then suggests names.

`--at`, `--as-of` and `--all-history` of these lanes read the same records of the code
as it was. A name and a path never change for a node, so the indexes of now find the
nodes of then, and the store gives the version and the links of that time.
`--all-history` reads the records of the answer at each commit of the main line. It
stops at `--history-budget`, so ask it about a symbol or a file and not about all
the code.

`--all-history` of a lane that reads reports, such as `context`, reads the code of each
commit too, and has the same budget.

`--max-commits` and `--commits-since` make the history begin later, with the rules of
[the history window](../adr/0016-history-windows-and-budgets.md). A version from before the first
commit of the window begins there.

`symbol --tx-as-of` and `semantic --tx-as-of` ask what the store knew at a time, and not
what was true. Each version has the time of its write in the database, and that is what
these read. The time of a row is the later one of the version and its commit. The answer
of `semantic` says 0 for `temporal_snapshots`, because it reads the versions themselves.

`producer-drift` compares the `eg` that runs with the one that read each file. A file node
says that in `reader` (`src/engine/reader.rs`), and its symbols and links have it from
there. A commit reads only the files that it changed, so after a new `eg` the others keep the
older one. `eg refresh` of a tree with an uncommitted edit reads every file again. A
repository, and a file that an `eg` from before this wrote, says nothing, and counts as
`legacy_pre_v1`.

An edit that nobody has committed belongs to no commit. So `--at HEAD` answers with the
code of the commit, also after a refresh of a tree with edits. The code of now says it too:

- `git_commit` is there only when that commit has the file with the same bytes. A file with
  an edit, or a new one, gives `git_commit` to none of its rows, also not to a symbol that
  the edit left as it is, because its lines can have moved. `eg scan` gives none either.
- The other files of the tree keep the commit of `HEAD`. A file whose edit was taken back does
  too.
- A dependency is compared on its own, because the store has no hash of a manifest.
- `eg export` and `ownership` have the files of `HEAD` as the commit has them, and no file that
  is not in it.
- A link (`edge_git_commit`) names the commit when the code at both of its ends does.
- Lanes about the code of now keep a row without a commit: it is what the working tree has.
- Git can change the ends of lines at a checkout (`core.autocrlf`). Then the bytes of each file
  differ from the commit, so a tree with an edit names no commit at all. A tree without edits is
  read from the commit and is not affected.

A scan of the history has each symbol again at each commit. The store has a version
for each change. So `recency`, `hotspots` and `clone-divergence` read one record
for a version, and `Held` (`src/query/held.rs`) says for which commits it stands. No
lane needs `--max-commits` or `--history-budget` to fit into memory.

A lane reads a private copy of the store
([embedded-concurrency.md](../cli/embedded-concurrency.md)). So it works next to a
running `eg serve`, and never writes.

`--graph` still reads JSONL. The lane is the same function, so both give one
answer.

A claim that a tool of `eg serve` or `eg mcp` wrote names its target by the key of the node, twice
(`codegraph:v1:<key><key>`). `src/engine/records/reports.rs` gives it the record ID of the target when it
reads the claim, so it joins as a claim of `eg ingest` does.

## The IDs of the tools

The MCP tools name a record `<Label>:<key>`, such as `Observation:971a9620...`. Every command
with a `--data-dir` takes this form wherever it takes a record ID, so an ID from an agent works
in `eg forget`, `eg retire` or `eg query memory` as it is. A lane that gets its store from
`data_dir` of `egregore.toml` takes it too. `src/cli/tool_ids.rs` asks the store
for the record ID before the command runs, and the answer shows the record ID.

- An ID that the store does not have stays as it is, and the command says that nothing matches.
- A forgotten report and deleted code still have their ID.
- The words of a person (`--reason`, `--text`, `--rationale`, `--decision` and
  `--edited-rule-text`) stay as they are.
- A file of `--graph` has no keys of nodes, so there only the record ID works.
- `eg write` without `--data-dir` keeps the form that it got in `evidence_links`. The lanes give
  it the record ID when they read the claim from the store, also for claims from before this rule.
  A claim about a commit keeps `Commit:<key>`, because only that form makes a link to the commit
  when an export comes back.
- A name of a store node that stands for no record, such as `Frame:<key>`, names nothing here.

## Changes of meaning

`drift` and `drift-reach` ask the temporal vector index of the store
([vectors-in-the-store](../adr/vectors-in-the-store.md)). `context`, `subsystem`, `deltas`,
`changes` and `lifeline` show the changes that they are about.

- The store needs vectors: [`eg embed`](../cli/embed.md). Without them, the two drift lanes end
  with `no_vectors` and exit code 2. The others show no drift.
- The store holds no `SemanticDrift` record. The answer makes one for each change, with the ID
  that [semantic-drift.md](semantic-drift.md) gives it. So it has the same ID in each answer, and
  `eg export` has none.
- `before_commit` is the commit that wrote the older text, not the last one that had it.
- The first commit that has a text counts, also when an edit was in the store before. A text that
  no commit ever had does not count.
- A commit that a merge brought in counts as the merge, as in [`lifeline`](../cli/lifeline.md).

## The other commands that read a store

The audits, `repos`, `freshness`, `brief`, `bundle export`, `export` and `export scip`
read the commits, all the code of now, and the reports. `since` reads the same.

- **`export`** writes the code of now and the reports, and not the code of the past. Git
  has that, and the code feed reads it again. A deleted file that a commit changed is there
  with the stamp of the last commit that had it ([export.md](../cli/export.md)). What `forget` and `forget-repo` hid stays out, also
  when a later write brought it back. After `forget-repo`, that needs the repository: reports that
  come back without it have no owner, so they are in the export.
- **`since`** gives reports only. The store does not say when it learned of the code, and
  `changes` answers that question from Git. The answer counts the records without a time.

## Search by meaning

`semantic`, `similar`, `semantic-context`, `semantic-memory`, `audit semantic-relevance`,
`audit citations`, `eval-semantic` and `eval-memory-recall` use the vectors of the store
([embed.md](../cli/embed.md)). A store without any can answer too: the command then makes them
itself with the default model, for the code or for the memory that the question is about
(`src/cli/meaning.rs`).

- The model is the one that made the vectors, or `minishlab/blink-code-16M-int8`.
  `embedding_provenance` names it. `--embed-model` with another one is refused: `eg embed` changes
  the model.
- A text that has no vector yet gets one for this answer from a model on this machine. For a model
  behind an API it stays out, and stderr says how many. Only the question goes to the API.
- The scores are on the scale of the model. For the default one: confident from 0.50, weak from
  0.37. The rows and the verdict give these numbers. For another one they say `uncalibrated`.
- Tests and modules are not ranked, as in the tools of `eg serve`.
- `eg audit semantic-relevance` works, but its floors are those of the issue that asked for
  them, and the model does not reach them over this whole repository. The first five answers
  have the expected one for 41% of the labeled questions.
- The first question downloads the model. After that it comes from the cache.

## The commands that write

`ingest`, `retire`, `reinstate`, `forget` and `decide` write to the store
that `--data-dir` names, and `write` checks a claim that a new one replaces
(`src/cli/engine_write.rs`). `tests/engine/records/writes.rs` has their rules:

- **`ingest` takes reports only.** It refuses a file with symbols or commits, because the
  store reads the code from the repository, with facts that a scan file does not have.
- A **link to nothing** is left out of the graph, and the report is written. The
  command says so on stderr. The record still says what it cites, so `eg audit
  evidence-links` shows a citation of nothing. `--dangling-citation-policy reject-batch`
  writes nothing.
- A **link to a commit** at which the store does not have the target refuses its report, and
  so do two links to one target that disagree. The store
  has code for the first-parent commits only, so it also refuses a commit that a merge
  brought in.
- **One process** has the store open. While `eg serve` has it, these commands end with
  `store_contended`: send the records to its tools and feeds instead.

### `init`, `watch`, `mcp`, `serve` and `ingest`

Each of these makes a store in a directory that is empty or not there, and goes on with the
store that is there otherwise. So does `refresh`, in a directory that exists.
[`eg init`](../cli/init.md) is `refresh` with a report for a first start, and
[`eg mcp`](../cli/mcp.md#how-it-uses-the-store) says how several agents share a store.

### `refresh`

`eg refresh` needs no cache: the extractor compares each file with the store
(`src/cli/engine_refresh.rs`). It writes the new commits, and then what the working tree has
besides them. In its report:

- `rebuilt_files` has the files whose content changed in the store. A file that only a new
  `eg` reads otherwise is one of them.
- `ingest_attempted` counts the nodes and links that were written, so it is 0 when nothing
  changed.
- The first refresh of an empty store reads the whole history of first parents.
- A change of a `Cargo.toml` or a `Cargo.lock` is read too. `freshness` does not
  count it. The store marks the repository `edited`, so the refresh after the change is gone
  reads the commit again.

### `forget`

A report keeps some records in its own node, such as the session of a run. `forget` of one
takes it out of each report that keeps it, with its links. So a criterion whose check is
forgotten is `unverified`, because no link to the check is left. It refuses one hour of a kind of
span: forget the span signature.

### `forget-repo`

The code, the commits and the
logs of the repository go from the store (`src/cli/engine_forget.rs`), and the event stays.
`temporal_snapshots_retained` is always empty, and `--at` no longer finds its commits. The bytes stay in the versions of the past. A refresh brings the repository
back.

### `inspect`

It counts the nodes and links of the store by label, and not the records of a scan.
`coverage`, `producer_kinds` and `egregore_versions` are empty, because it does not read the code.

### `link-logs` and `resolve-frames`

They read the store and write a file. The file has the same records, and the count of an
error is that over every log, as in each lane.

## What a merge brought in

The store has the code of the commits along the first parents of `HEAD`, the main
line. Of a commit that a merge brought in, it has the author, the dates, the subject
and the changed files ([extractor.md](extractor.md#how-history-is-read)).

- `churn`, `coupling`, `hidden-coupling` and `ownership` count files, so they count
  these commits too, as with a scan.
  A **merge** counts for a file that differs from its first parent, as
  `git log --diff-merges=first-parent` has it. A scan also counts it for each file
  that differs from the other parent, and that is every file that the main line
  changed while the branch was open. The history of zerg has 733 commits. The file
  `web/pages.rs` has 199 of them in a scan and 117 here. The other 82 are merges that
  did not touch it.
- For `recency`, `hotspots`, `clone-divergence`, `lifeline`, `deltas` and
  `public-api-deltas`, what a merge brought in is **one change, made by the merge**.
  With a scan it is one change for each commit on the branch, and `recency` can name
  the merge as well.
- `who` names the last of the merged commits that changed the file of the symbol, and
  passes over merges on the branch. When several of them changed the file, that one can
  have changed another part of it, and the answer has
  `last_change_basis: last_in_merge`. For 50 functions of zerg, it was the commit that
  `git log -L` gives for 39, and its author for 49. A scan compares the symbol
  itself, and cannot read the history of zerg for that: it asks for 128 million records.
- `--as-of` takes the last commit of the main line at that time, and `--all-history`
  has the commits of the main line only.
- A question that names a merged commit, such as `symbol --at` or an end of `deltas`,
  ends with an error that says why.

A repository without merges, or one that squashes them, gives the answers of a scan.
`tests/engine/records/lanes.rs` compares both kinds.

## Cost

This repository on 2026-12-29, about 812,000 records, 4 cores:

| Lane | Time and memory |
|---|---|
| `symbol`, `file`, `deps`, `change-impact`, `who-imports` | 2.4 to 2.7 s, 0.5 GB |
| `cycles`, `load-bearing` | 11 to 12 s, 3.7 to 3.9 GB |

The whole history of zerg on 2026-12-30, 733 commits. The store has 73 MB on disk,
and the scan in JSONL has 6.2 GB:

| Lane | Scan of the history | Store |
|---|---|---|
| `churn`, `ownership` | 43 to 50 s, 8.0 GB | 1.7 s, 0.6 GB |
| `deltas` over 20 commits | 35 s, 4.6 GB | 2.1 s, 0.5 GB |
| `deltas` over 195 commits, `recency`, `hotspots`, `clone-divergence` | | 1.9 to 3.1 s, 0.5 to 0.6 GB |
| `hidden-coupling`, which also reads all the code | | 5.1 s, 1.3 GB |

The lanes that list something of all the code, on zerg (237,000 records), take 2.9 to
5 s and 1.2 to 1.8 GB. Three of them do more work of their own and take up to 9 s.
Their answers are those of `eg scan`, but for `unreferenced` and `dead-code`: 4 of the
2,698 symbols that a scan calls dead have a guessed call that it overlooks.

`symbol` and `deps` with `--at`, 100 commits back in zerg, take 1.3 s and 0.4 GB. With
`--all-history` they take 5 to 13 s and 0.8 to 1.6 GB.

`tests` and `transitive-callees` follow guessed calls too, which reach a large part
of this repository: 7 to 8 s and about 2 GB.

Most of the 2.5 s opens the store. A lane that reads
all the code still holds all its records in memory.

## What is different

Tests compare the records with those of a scan
(`tests/engine/records.rs`), and the answer of each lane with `--graph`
(`tests/engine/records/lanes.rs`, `inventory.rs` and `reports.rs`). `cargo xtask store` compares all records of this
repository. `tests/engine/records/same.rs` allows these differences and no others:

- **Time.** `valid_time` says from when the code is as it is. A scan gives the time
  when it ran.
- **Who wrote it.** `producer` says which `eg` read the file, and its time is that of the
  version of the file.
- **Text of a file.** The summary of a `File` has its first line only. The source
  of a symbol is there.
- **Words.** The summary of an edge is made again. A scan can take a part of a long
  name for a secret and hide it in a summary, but never in the `name`. The store
  hides secrets in sources, signatures and docs, and shows the name.
- **More calls inside one file.** The store has guessed calls that the scan
  overlooks, so a count such as `calls_ambiguous_excluded` can be higher, and
  `blind-spots`, which sorts by such a count, can have another order.
- **Edges that a scan writes twice** are there once. A count of edges can be lower.
- **Role of a module.** A module in a file that only tests use has the role `test`.
  A scan can say `production`.
- **An import that an owner has more than once.** Its places are kept. Its role and
  doc are one for all of them.
- **The place of an unknown name** is the first one in the file.
- **Findings of the run.** `ScanCoverage`, `redaction_evidence` and the files that
  could not be read are in the `Ingest` node, and are no records yet.
- **What is gone.** `diagram` draws the code of now. From a scan of the history it also
  draws edges that a later commit removed.

An import, a mark or an unknown name has no node of its own, so its record ID is
looked for file by file. A mark is not found by its name.

A deleted symbol comes back as `status: deleted`, with the same `deletion` as in the
[tools](tools.md#how-the-tools-answer): `commit`, `absent_at_head`, or
`refresh` for a working tree with uncommitted changes, and no `tombstone_record_id`. The
row has no `git_commit`: its version is the one before `deleted_in_commit`.

Of the reports ([reports.md](reports.md#the-records-of-a-report)):

- **An evidence link** comes with its edge. A file of `eg write` has only the link in the
  claim, so `evidence-path` and `blind-spots` do not see it there.
- **A kind of error** counts over the hours of all of its logs. In a file, its record has
  the numbers of one log.
- **An agent or a session** that several reports have is that of the latest report. In a
  file, it is that of the last line.
- **`error-context --at`** cites the code around a frame as it was at that commit, and
  the target of the frame at each commit. A file with the history cites all of it at
  each commit, also a symbol that came later.
- **`changes`** gives what a merge brought in as one change, made by the merge. The
  merged commits and the files that they changed are there too.
- **A span or an error of a merged commit** resolves as one of an unknown revision,
  because the store has no code for it.
- **`evidence-freshness`** gives for a file that changed a `content_hash` of its own,
  because the store has a hash for the text of a file. The verdict is the same.
  A claim pinned to a merged commit cites the place at the time of the claim, because the
  store has no code for that commit.
- **`trust-audit`** skips the code as `legacy_records_skipped`, because it has no
  `producer`. It checks each report.
- **Problems of an import** (`Diagnostic`) are not there. The feed answers with them.
- **A report of an older `eg`** kept no records. The command says on stderr how many there
  are. A feed that sends such a report again adds them.

Of the history:

- **Author emails.** The store hides an address behind a marker,
  `<REDACTED:email:…>`. One address always has the same marker, so counts agree.
- **Times** are in UTC. A scan keeps the offset that Git has.
- **A deleted symbol** has no tombstone.

A store of an `eg` that did not keep the merged commits cannot answer these lanes. The
error says to start an empty store and send the code again.
