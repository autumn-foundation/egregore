# `eg scan` — Extract a Code Graph, with File-Level Coverage

**Issues:** graph extraction (MVP); #135 — _scan coverage as a stated,
deterministic, queryable fact_

---

## Overview

`eg scan <repo> --out <graph.jsonl>` walks a repository and emits deterministic
code-graph records (`Repository`, `File`, `Module`, `Symbol`, `Import`, …) for
every **indexed source file**. The indexed languages are **Rust, Python,
TypeScript, and Go** (`.rs`, `.py`, `.ts`/`.tsx`, `.go`). Every other file is
walked but not indexed.

```
eg scan . --out graph.jsonl
```

After writing the JSONL, `eg scan` also builds the sidecar index
`<out>.idx` (issue #447) so targeted `eg query … --graph` lanes seek
instead of cold-scanning the whole file — see
[`index.md`](index.md). The build is best-effort: a failure prints a
one-line warning on stderr and never fails the scan. Pass `--no-index`
to skip it (e.g. for a throwaway graph).

## Scan coverage (issue #135)

Before #135, files that were not indexed were silently dropped and nothing said
how much of the repository was actually covered. `eg scan` now makes coverage a
**stated, deterministic, machine-readable fact**:

* A single `ScanCoverage` node rides in the emitted JSONL, attached to its
  `Repository` by a `CONTAINS` edge (so it is citable and never an orphan, and
  `eg validate` accepts it).
* When the repository is a Git working tree, `eg scan` also prints a
  human-readable summary to **stderr**:

```
scan coverage: 61 files walked, 41 indexed, 20 skipped
  skipped by extension: md: 12, toml: 6, (no-ext): 2
indexed languages: Rust, Python, TypeScript, Go
```

### The `ScanCoverage` node shape

```json
{
  "record_type": "node",
  "kind": "ScanCoverage",
  "id": "codegraph:v6:<hash>",
  "schema_version": 6,
  "scan_coverage": {
    "files_walked": 61,
    "files_indexed": 41,
    "skipped_by_extension": { "": 2, "md": 12, "toml": 6 },
    "indexed_languages": ["Rust", "Python", "TypeScript", "Go"],
    "coverage_complete": true
  }
}
```

Field notes:

* `files_walked` — files the walk visited (see the excluded-directory contract
  below; excluded files are never counted).
* `files_indexed` — every walked file that received a graph `File` node, whether
  from source-symbol extraction (`.rs`/`.py`/`.ts`/`.go`) **or** from a
  non-source File producer such as manifest/dependency extraction (issue #180): a
  tracked `Cargo.toml` that declares dependencies gets a `File` node plus
  queryable `DependencyDeclaration` facts (`eg query manifest-deps`), so it is
  counted here — never mislabeled as skipped when the graph in fact holds a node
  for it (issue #135). Finalized after all File-producing extractors run.
* `skipped_by_extension` — per-extension count of walked files that received
  **no** graph `File` node, keyed on the **lowercased final extension** (`""` for
  a file with no extension). A `Cargo.toml` with no declared dependencies mints
  no `File` node and so is honestly counted here under `toml`. A sorted map for
  byte-stable output.
* `indexed_languages` — the human-facing names of the parsed **source** languages
  `eg scan` indexes, derived from the extractor's real capability so the named
  scope can never drift from what is actually parsed (#135 AC6). The issue text
  said "Rust only"; that was stale — the extractor indexes
  Rust/Python/TypeScript/Go. This names the source-language scope specifically; a
  manifest counted under `files_indexed` is not a parsed "language" and adds no
  entry here.
* `coverage_complete` — `true` on the Git-tracked-files walk, which yields a
  complete walked/skipped accounting. `false` on the non-Git filesystem-walk
  fallback, which enumerates only matching source files and therefore has no
  walked/skipped denominator; there `files_walked == files_indexed`,
  `skipped_by_extension` is empty, and the stderr summary is **suppressed** rather
  than print a misleading partial tally. A denominator is never fabricated.

### Complete accounting

Whenever `coverage_complete` is `true`,

```
files_indexed + sum(skipped_by_extension.values()) == files_walked
```

Zero files are silently unaccounted (#135 AC4).

### Excluded-directory contract (#135 AC7)

Directories that are structurally not part of the indexed repository are
**excluded from the walk entirely** — they are never counted as walked and never
appear in `skipped_by_extension`, so coverage percentages are not diluted:

* `.git`
* `target`
* nested Git worktrees / submodules / vendored clones (a directory containing its
  own `.git`)

A file tracked under `target/` is excluded exactly like an untracked one: it
never enters `files_walked` or the skip tally, and never becomes a graph node.

### Nothing outside the repository is read

A repository's content is attacker-controlled, and `git clone` checks a
committed symlink out as a symlink. So the scan never reads a file that
resolves outside the scanned root (`crate::fs::resolves_within_repo`):

* A symlinked source file is not walked (it is not a regular file).
* A tracked path whose directory resolves outside the root (a shipped
  checkout whose index lists `vendor/lib.rs` while `vendor` is a symlink out)
  is not walked either. Git never tracks a path beneath a symlink, so such a
  path is an index/working-tree mismatch, never a real source file.
* `Cargo.lock` and the `Cargo.toml` files the manifest reader opens by name
  (workspace roots, `package.workspace` pointers, path-dependency closures,
  member globs) are refused when they resolve outside the root. A refused
  lockfile reads as present but unreadable (`lockfile_unreadable`), never as
  `locked`; a refused workspace manifest is unverifiable.
* `eg import docs` treats a doc root (`docs/adr`, …) that resolves outside
  the root as absent, and `eg brief` counts zero lines for an untracked path
  that resolves outside the root or is not a regular file (`/dev/zero`, a
  FIFO).

A symlink that stays inside the repository is followed as before.

### Operator scan scope (`[scan] include` / `exclude`)

`egregore.toml` can pin which tracked paths are in scope. A repository often
tracks source that is not the project: toy fixture crates, evaluation corpora
that copy real modules, vendored trees. Indexed, they double symbol hits and add
fake entry points (dogfooding this repository found 15 in `query orient`).

```toml
[scan]
exclude = ["tests/fixtures/**", "corpus/**"]
```

* Patterns are globs over the repo-relative, `/`-separated path. `*` and `?`
  never cross a `/`; `**` matches any number of directories. They are validated
  when the config loads: an invalid glob fails with `config_invalid`.
* A path is in scope when it matches some `include` pattern (or no `include` is
  pinned) and no `exclude` pattern. Exclude wins. `include = []` admits nothing.
* An out-of-scope path is excluded exactly like `target/`: never walked, never
  counted in `files_walked` or `skipped_by_extension`, never a graph node. Cargo
  manifests follow the same rule, so an excluded fixture crate's `Cargo.toml`
  attributes nothing and declares no dependencies.
* The same scope prunes `eg scan-history`'s replayed trees, `eg refresh`,
  `eg init`, `eg verify-scan` and the incremental cache, so a store built from
  any of them agrees on the file set. When the scope actually left a path
  out, a source-walking command says
  `note: scan scope from <config> left paths out: include=… exclude=…` once on
  stderr, so a scoped graph is never mistaken for a full one. A scope that
  matched nothing in the scanned tree stays silent.
* The scope comes from the `egregore.toml` discovered from the working
  directory, like every other config pin, not from the scanned repository.
* Honest limits: `Change` records in `scan-history` still describe every path a
  commit touched (they record the commit, not extracted source), so `churn` and
  `coupling` can still name out-of-scope files. The freshness dirty probe is not
  scoped: an edit under an excluded path reads `stale_dirty`, the conservative
  direction. Changing the scope does not rewrite an existing store: records
  already ingested (in particular replayed history) keep the old file set, so
  after changing the scope, re-run `eg init` into a fresh `--data-dir`.

Pinned by `tests/integration/scan_scope.rs` (scan, include-only, history replay,
invalid glob) and `scan_scope::tests` (glob semantics).

### Skipped source files

A file in an indexed language that cannot be extracted is SKIPPED, never an
abort of the scan: it gets no `File` node, is tallied under its extension in
`skipped_by_extension`, and is named by one `Diagnostic` whose `name` is the
skip class. `eg scan-history` records the same class per commit, and
`eg refresh` caches it like any other file.

| `name` | Cause |
|---|---|
| `unreadable_source` | the file could not be read |
| `non_utf8_source` | the bytes are not valid UTF-8 |
| `unparseable_source` | Tree-sitter's parse root is not the language's file root |
| `syntax_too_deep` | the file parses, but its syntax tree nests deeper than `MAX_SYNTAX_DEPTH` (512) levels |
| `name_too_long` | the file parses, but a name in it is longer than `MAX_NAME_BYTES` (2048 bytes), counted with the names of the scopes around it, or an item inherits `cfg` conditions longer than `MAX_CFG_BYTES` (8192 bytes) in total |

`syntax_too_deep` exists because the extractors walk the tree recursively: a
generated file with, say, a 10 000-term `1 + 1 + …` expression or thousands of
nested scopes used to overflow the stack and abort the whole process. Trees
deeper than 96 levels (`INLINE_SYNTAX_DEPTH`; hand-written code stays well
below) are walked on a dedicated large-stack thread and extract normally up to
the 512 cap.

`name_too_long` exists because records repeat the names around them: a method's
qualified name holds its type and modules, and an imported name's path holds the
whole group prefix. One long name with many short members costs the product of
the two, so a file of 200 KB used to exhaust memory and abort the scan. A name
here is an identifier, a path, or the trait and type of an `impl`. A `cfg`
condition on a scope is repeated by each item in it in the same way.

Valid Rust can still hit `unparseable_source`, because the Tree-sitter grammar
does not know every form `rustc` accepts. One such form is handled: an attribute
on a struct-pattern field (`E::A { a, #[cfg(x)] b } => …`), which made `eg` drop
its own `src/cli/mod.rs` (issue #680). When a Rust file has syntax errors, the
extractor blanks those attributes, keeping every offset, and parses again. The
stored symbol text and spans are those of the real source, and an
`#[allow(...)]` there is still recorded as a `LintSuppression`. A `cfg` there
gates no record, since a pattern field is not a symbol.

### Determinism

The `ScanCoverage` node (with a fixed transaction time) and the stderr summary
are byte-identical across repeated scans of an unchanged repository. The
per-extension skip groups use a sorted map, so their order is stable (#135 AC5).

The auto-stamped scan `valid_time`/`transaction_time` is at **seconds**
precision. When an exported JSONL (`eg export`) holds multiple `ScanCoverage`
versions for the same repository, `eg inspect <GRAPH>` picks the current one by
`valid_time` instant, then — on a same-UTC-second tie — by the record's
full-precision `coverage_generation` instant (a nanosecond RFC 3339 timestamp
captured at scan time; non-identity, additive per schema-versioning §2), so the
**newer** of two same-second scans wins deterministically regardless of physical
line order (issue #406). The residual tie — two scans within the same
**nanosecond**, or a legacy record produced before `coverage_generation` existed
— falls through to a content tiebreak; `eg inspect --data-dir` (authoritative,
ordered by store write-order) resolves those.

## Reading coverage back

* `eg inspect <graph.jsonl>` and `eg inspect --data-dir <store>` both surface a
  `coverage` block — see `docs/cli/inspect.md`. This lets an agent tell "0
  results because absent" from "0 results because that language was never
  indexed" (#135 AC3).
* The node survives an embedded-store round-trip (`parse_node_kind`) and
  validates cleanly under `eg validate`.
* `eg refresh` (the incremental path) maintains the same `ScanCoverage` node
  (issue #403): every refresh recomputes coverage against the current tree and
  re-emits the repo-keyed node, superseding the prior full-scan or refresh
  version in the store. So after adding or removing files and running
  `eg refresh`, `eg inspect --data-dir` reports the up-to-date
  `files_walked`/`files_indexed`, never the stale pre-refresh numbers. Refresh
  runs manifest dependency extraction before finalizing coverage (mirroring the
  full-scan path), so a dependency-declaring `Cargo.toml` stays counted under
  `files_indexed`, never misclassified as skipped `toml`.

## Out of scope for this slice

Adding non-Rust/Python/TypeScript/Go parsers, `.gitignore`-semantics changes, and
per-file partial-parse counts are out of scope: `ScanCoverage` is file-level
indexed/skipped accounting only. A file that parses with syntax errors counts as
indexed. It has a `syntax_error` marker instead, which `eg query diagnostics`
lists and which makes its `extraction_completeness` `partial` (issue #777).
