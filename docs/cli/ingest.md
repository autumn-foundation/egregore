# `eg ingest`: reports into a store

```powershell
eg ingest notes.jsonl                                              # checks, writes nothing
eg ingest notes.jsonl --adapter embedded --data-dir .egregore
```

`eg ingest` writes the reports of a graph file to a [store](../schema/store.md): what
`eg write`, `eg scan-logs`, `eg link-evidence` and the importers give. It makes the store when
the directory is new or empty. `--adapter dry-run`, the default, checks the file and opens no
store.

## Code comes from the repository

A store reads code from Git and the working tree, with facts that a scan file does not have.
So `eg ingest` refuses a file with symbols, imports, commits or other code, and names
[`eg refresh`](refresh.md), which writes them. Every other command still reads such a file
with `--graph`.

An importer can name the repository or a file that its reports are about. Those records are no
code. `eg ingest` leaves them out and says how many there were.

## Each report has a time

The store has a history, so it must know when a report was true. A record without
`valid_time`, `observed_at`, `executed_at` or another time of its kind is refused, and the
error names it. Every writer and importer of `eg` gives one.
[reports.md](../schema/reports.md) says where each kind goes.

## Only one writer

One process has a store open to write. While `eg serve` or another writer has it,
`eg ingest` writes nothing and answers `store_contended`
([embedded-concurrency.md](embedded-concurrency.md)). Send the reports to the feeds of that
`eg serve` instead ([serve.md](serve.md)).

## The summary

```text
attempted: 1234
inserted: 34
unchanged: 1200
succeeded: 1234
failed: 0
```

- `inserted`: the new versions of nodes and links that the store wrote, but at most the number
  of records. Several records can be one node, such as a run and its tool calls.
- `unchanged`: the other records. The same file again inserts nothing.
- `failed`: those that were refused, each with its reason on stderr. The command then exits 1.

## Dangling evidence citations (issue #241)

A report can cite code, a check or another report. `eg ingest` looks for the target in the
store and in the file, in any order. A forgotten report is no target. With
`--dangling-citation-policy`:

- `quarantine`, the default, writes the report and leaves out the link to nothing. The record
  still says what it cites, so `eg audit evidence-links` shows it. stderr names each link that
  is left out, and the exit code is 0.
- `reject-batch` writes nothing.

`--adapter dry-run` sees the file only. A citation of something that is in the store and not in
the file counts there as one of nothing, and its report as failed.

The diagnostic is JSON with the code `dangling_evidence_citation`. It names the citation and
never the text of the report:

```json
{"code":"dangling_evidence_citation","citing_record_id":"agent_memory:v1:obs1","target_record_id":"codegraph:v1:ghost","relation":"OBSERVES","target_domain":"codegraph"}
```

## Evidence links become edges (issue #550)

A report carries its evidence in `evidence_links`. The store keeps each one as a link of the
report, also for a claim of `record_observation` of [`eg mcp`](mcp.md), so both ways to write a
claim give the same graph. Each lane and `eg export` read the link as an edge too
(issue #907). An edge that the file has already is not made twice.

- `as_of_commit` names the commit at which the citation holds. The report is skipped with
  `unresolved_evidence_commit` when the target was not there at that commit. A commit that left
  the symbol unchanged is fine (issue #808).
- A link without a commit goes to the target of now.
- Two links that would make one edge and disagree skip their report with
  `conflicting_evidence_links`.
- A link to code that was deleted gives an edge only where the answer has that code, such as with
  `--all-history`.
- A link that names only a path, a span and a commit gets no edge. The lanes that read it find
  its target later.
- A link can name its target as the MCP tools do, such as `Symbol:<key>`: see
  [the IDs of the tools](../schema/lanes.md#the-ids-of-the-tools).

## Sidecar index auto-build (issue #447)

After a successful ingest — every adapter, `dry-run` included — `eg ingest`
(re)builds the sidecar index `<graph>.idx` for its **input graph**, so
targeted `eg query … --graph` lanes seek instead of cold-scanning the whole
JSONL (see [`index.md`](index.md)). This covers graphs produced elsewhere
or whose sidecar went stale. The build is
best-effort: a failure prints a one-line warning on stderr and never fails
an ingest whose writes already succeeded. Pass `--no-index` to skip it.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Every report is in the store. |
| 1 | The file, a report or the store was refused. stderr says why, and the summary counts what was written. |
