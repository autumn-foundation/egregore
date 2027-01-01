# `eg export` — Dump an Embedded Store to Canonical JSONL

**Issue:** #155 — _Export a store as record JSONL_

---

## Overview

`eg export` answers one question: **what is in this store, in a form that I can read and
diff?** It writes the records of `eg scan` for the code of now, and every report, to one file.
It needs no network and no model. Every `eg query` lane reads the file with `--graph`.

It is **distinct from the issue #68 evidence bundle** — a bundle is a record-closure-scoped,
manifest-wrapped artifact for sharing scoped evidence, while export is the whole
store as plain records with no header, manifest, or timestamp.

```
eg export --data-dir <dir> --out <file.jsonl>
```

Both flags are required: `--data-dir` names the embedded store to read, `--out`
names the JSONL file to create or overwrite.

## What is in it

- **The code of now**, with the record IDs of `eg scan`. The code of the past is not there: Git
  has it, and `eg init` reads it again. A symbol that the code no longer has is not there either.
  `eg scan-history` writes a file with the history.
- **The commits, and which files each one changed**, for `churn`, `coupling` and `ownership`.
  A file that the code no longer has is there for them, with the stamp (`temporal`) of the last
  commit that had it. So the lanes about the code of now leave it out, as they do over the store.
  When nobody has committed the deletion, that commit is `HEAD`, and a `Tombstone` says that the
  file is gone. A source file of now is there twice: as it is, and with the stamp of `HEAD`.
- **Every report**: tasks, reviews, checks, claims, posts, errors and spans
  ([reports.md](../schema/reports.md)).

`eg ingest` takes reports only, so it refuses a whole export of a store that has code. To copy a
store, copy its directory while no process has it open. A new store of the same repository
comes from `eg init`, and the reports from their files.

### Read-only guarantee

Export is strictly read-only. It reads a throwaway private copy of the store
([embedded-concurrency.md](embedded-concurrency.md)), so it works next to a running
`eg serve`.

The store is fully read into memory before the output file is written, so a
mid-read failure never leaves a partial `--out` file behind.

### The forget / forget-repo exception

Export leaves out hidden records on purpose: a record hidden by an `eg forget` retraction (issue #231) OR an `eg forget-repo`
eviction (issue #248) is never re-emitted. Re-exporting its body would resurface
exactly the bytes those commands were invoked to hide — a redaction / eviction
leak — so export drops it.

- **Dropped:** the record, and every edge from or to it, so no edge names a node that is not
  there.
- **Kept:** the audit trail — the `Retraction` event node, which names the record in its
  `source_handle`, and its `Tombstone`.

What `eg forget-repo` hid needs its repository. Reports that come back without it have no owner,
so they are in the export.

### Redaction

Records are redacted at persistence time (PR-10); export carries them as-is. No
raw transcript text, command output, patch hunks, or issue/comment bodies are
ever rehydrated. Protected raw payloads stay as `protected:v1:` handles and
hashes and are never resolved to bytes. Export moves redacted records; it never
un-redacts them.

### Order and determinism

Edges come first, then nodes, then tombstones, each by record ID. Each version of a record is there once.

The output carries no header, manifest, run id, or timestamp, and does not
depend on physical store iteration order. Repeated exports of an unchanged store
are byte-identical.

## Errors

A missing, empty, unreadable, or non-Egregore `--data-dir` fails with a stable
diagnostic that names the path, and **no output file is written**. It is never reported
as a valid-but-empty export.

```
error: embedded store not found at <path> - run `eg init <repository> --data-dir <path>` first
error: embedded store at <path> is empty - run `eg init <repository> --data-dir <path>` first
error: <path> is not an embedded store - run `eg init <repository> --data-dir <path>` first
```

A store with nothing in it, such as one from an empty file, ends with
`embedded store at <path> contains no Egregore records`.

Any other failure ends the whole export with a diagnostic that names the path. Without the `embedded-aletheiadb` feature, export bails with `exporting
<path> requires the 'embedded-aletheiadb' feature`.

## Out of scope

Record-closure-scoped, manifest-wrapped sharing artifacts belong to the evidence
bundle (`eg bundle export`, #68). Store composition counts and summaries belong
to `eg inspect`. Encryption,
compression, and store synchronization are out of scope.
