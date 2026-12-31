# `eg inspect` — Store and Graph Composition Summaries

**Issue:** #125

---

## Overview

`eg inspect` answers one question: **what landed in this graph or store, and is
source truth visibly separated from agent-authored memory?** It reports totals
(records, nodes, edges, tombstones, diagnostics, repository summaries) plus
per-`domain`, per-`kind`, and per-`schema_version` counts grouped into the
vision's trust classes.

```
eg inspect <graph.jsonl>            [--format text|json]   # pre-ingest JSONL file
eg inspect --data-dir <dir>         [--format json|text]   # a store
```

The two modes are mutually exclusive.

## A store

```
eg init . --data-dir .egregore
eg inspect --data-dir .egregore
```

`eg inspect --data-dir` counts the **nodes and links** of the [store](../schema/store.md) by
their labels, and not the records of a scan. It needs no network and no model. To count
records, inspect an export: `eg export --data-dir .egregore --out all.jsonl`, then
`eg inspect all.jsonl`.

### Read-only guarantee

Inspection is strictly read-only. It reads a throwaway private copy of the store
([embedded-concurrency.md](embedded-concurrency.md)), so it works next to a running
`eg serve`. Running it again on an unchanged store gives byte-identical output.

### Trust classes

Domains are grouped so deterministic source facts stay distinguishable from
subjective memory:

| Domain         | Trust class                 |
| -------------- | --------------------------- |
| `codegraph`    | Deterministic Source Facts  |
| `semantic`     | Derived Measurements        |
| `agent_memory` | Agent-Authored Claims       |
| `project`      | Project/Work State          |
| `artifact`     | Artifacts                   |
| `verification` | Verification Evidence       |
| `user_context` | User Context                |

### Unknown schema versions

A record whose `(domain, kind, schema_version)` tuple is not known to this
binary is counted and labeled distinctly under `unknown_schema_versions` —
never silently folded into the known-version counts. This matches the
behavior of JSONL inspection.

### Redaction

Output never includes raw transcript text, command output, patch hunks,
issue/comment bodies, summaries, environment values, or tokens — only counts,
domains, kinds, schema versions, and repository handles.

## JSON contract (`--data-dir`, agent/SDK-facing)

For `eg inspect --data-dir`, output defaults to newline-delimited JSON: a
single-line JSON object terminated by a newline. `--format text` produces the
same human-readable layout as JSONL inspection. The object is deterministic
(keys serialize in stable order, repository summaries sort by record ID, and
there is deliberately no timestamp), so it is byte-identical across runs on an
unchanged store.

```json
{
  "source": { "mode": "embedded", "data_dir": "<path as given>" },
  "records": 17,
  "nodes": 11,
  "edges": 6,
  "tombstones": 0,
  "diagnostics": 0,
  "domain_counts": {
    "Agent-Authored Claims": { "Observation v1": 5 },
    "Deterministic Source Facts": { "Commit v1": 1, "File v1": 1, "Ingest v1": 1, "Repo v1": 1, "Symbol v1": 1 },
    "Project/Work State": { "Task v1": 1 }
  },
  "schema_versions": { "agent_memory:Observation:1": 5, "codegraph:File:1": 1 },
  "unknown_schema_versions": {},
  "repositories": [ { "id": "codegraph:v12:...", "identity_summary": "remote: ..." } ],
  "coverage": [],
  "producer_kinds": {},
  "egregore_versions": {}
}
```

Field notes:

* `source` — embedded-mode descriptor; `data_dir` echoes the operator-supplied path.
* `records` — nodes and links together. Of a file: every record, including those of an unknown schema version.
* `nodes` / `edges` / `tombstones` / `diagnostics` — totals over known-version records.
* `domain_counts` — per-trust-class `"<kind> v<version>": count` breakdown.
* `schema_versions` / `unknown_schema_versions` — `"<domain>:<kind>:<version>": count`.
* `repositories` — stable record ID plus a redaction-safe identity summary, sorted by ID.
* `coverage`, `producer_kinds` and `egregore_versions` are empty for a store, because the command
  does not read its code. `eg query producer-drift` says what read each file.
* `coverage` (of a file) — one entry per `ScanCoverage` node (issue #135), sorted by record
  ID: file-level indexing coverage for the repository the scan visited. Lets an
  agent tell "0 results because absent" from "0 results because that file was
  never indexed". `files_indexed` counts every walked file that received a graph
  `File` node — source symbols **or** manifest/dependency facts (a dependency-
  declaring `Cargo.toml` is indexed, not skipped); `skipped_by_extension` counts
  only walked files with no `File` node. See the field-level shape and the
  excluded-directory contract in `docs/cli/scan.md`. `coverage_complete`
  is `true` only for the Git-tracked-files walk; the non-Git fallback reports
  best-effort counts with `coverage_complete: false`. The text layout prints one
  `coverage: <walked> files walked, <indexed> indexed, <skipped> skipped
  (complete: <bool>)` line plus one indented line per skipped extension and the
  indexed-language scope.
* `producer_kinds` / `egregore_versions` — provenance breakdown; records that
  predate producer stamping count under `legacy_pre_v1`.

JSONL inspection keeps its pretty-printed JSON
envelope, which additionally carries a `snapshot_timestamp`.

### ScanCoverage freshness on exported JSONL (issue #406)

When reading an **exported** JSONL (`eg export`) that contains multiple physical
`ScanCoverage` versions for the same repository, `eg inspect <GRAPH>` resolves
the current version by `valid_time` at RFC 3339 **instant** precision, THEN — on
a tie — by the record's full-precision `coverage_generation` instant. The
full-scan path stamps `valid_time` at **seconds** precision, so two full scans of
the same repository within the **same UTC second** share a `valid_time`; the
`coverage_generation` field (a nanosecond RFC 3339 instant captured at scan time,
non-identity, additive) breaks that tie so the **newer** version wins
deterministically, regardless of physical line order (a sorted or concatenated
file included).

Residual ties fall through to the byte-deterministic content tiebreak: two scans
within the **same nanosecond**, or a legacy `ScanCoverage` record produced before
`coverage_generation` existed (only seconds `valid_time`, field absent).

A node that is deleted or forgotten counts under `tombstones`. Its content is never shown.

## Errors

A missing store, wrong `--data-dir`, or unreadable store fails with a non-zero
exit and an operator-facing diagnostic that names the path — it is never
reported as a valid-but-empty store. When the directory has a store in its `.egregore`, the
diagnostic names that path instead:

```
error: embedded store not found at <path> - run `eg init <repository> --data-dir <path>` first
error: embedded store at <path> is empty - run `eg init <repository> --data-dir <path>` first
error: <path> is not an embedded store - run `eg init <repository> --data-dir <path>` first
```

A corrupt record with a *known* schema version fails the whole inspection (it
indicates store damage, not version skew).

## Out of scope

Graph traversal questions belong to the `eg query` verbs;
store-vs-working-tree staleness belongs to `eg freshness` (#82).
