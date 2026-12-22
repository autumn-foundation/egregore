# eg query advisories

Which **locked dependencies carry a known advisory**, and how close does the code come to the
affected functions? The lane joins three facts:

1. the locked version of every directly-declared Cargo dependency (the
   [`manifest-deps`](manifest-deps.md) facts, issue #180);
2. a **local** checkout of the [RustSec advisory database](https://github.com/rustsec/advisory-db)
   that the caller names with `--advisory-db` (nothing is fetched; update the checkout yourself);
3. the graph's `use` declarations ([`who-imports`](who-imports.md), #444) and alias-resolved
   external call sites ([`dep-usage`](query.md), #258).

Each affected (declaration, advisory) pair becomes one row with an **exposure** lead and the code
sites behind it.

> **Leads, never proof.** Exposure comes from parsed `use` and call sites. It never proves that a
> vulnerability is reachable or exploitable, and `crate_referenced` / `no_reference_seen` never
> prove safety. Transitive dependencies are covered by [`advisory-paths`](advisory-paths.md).

## Synopsis

```text
eg query advisories --graph <PATH>    --advisory-db <DIR> [--name <CRATE>] [--repo <SELECTOR>] [--format json|text]
eg query advisories --data-dir <DIR>  --advisory-db <DIR> [--name <CRATE>] [--repo <SELECTOR>] [--format json|text]
```

```bash
git clone --depth 1 https://github.com/rustsec/advisory-db /tmp/advisory-db   # once; you own the refresh
eg scan . --out graph.jsonl
eg query advisories --graph graph.jsonl --advisory-db /tmp/advisory-db --format text
```

`--name <CRATE>` checks only declarations of that exact real crate name. `--repo <SELECTOR>`
restricts a multi-repo store to one repository. `--data-dir` reads a private copy of the store, like
every read-only lane.

## Matching

- **Affected version.** A locked version is affected when it lies in no `patched` and no
  `unaffected` range of the advisory (an advisory with neither list affects every version).
  Requirements are parsed with the `semver` crate and matched the way RustSec matches advisories
  (its OSV range conversion), not the way Cargo selects dependencies: each requirement becomes an
  ordered range over semver precedence, so `2.0.0-beta.1` is inside `>= 1.0.0` (patched), `^` and
  `~` end just below the next breaking version's lowest prerelease (`^1.2.0` does not cover
  `2.0.0-alpha`), and build metadata is ignored. A requirement shape RustSec rejects (a wildcard,
  two lower bounds, `^`/`~`/`=` paired with another bound) makes the file a `skipped_advisory`
  (`invalid_field`).
- **Withdrawn** advisories never produce a row; they are counted in `summary.withdrawn_ignored`.
- **Affected functions** (`[affected.functions]`) apply only when the locked version is inside the
  function's own ranges (an empty range list applies to every affected version). Generic arguments
  are dropped from a path (`foo::Bar<Baz>::quux` is matched as `foo::Bar::quux`, since a call or
  `use` never writes them on a type path). A function whose path or ranges cannot be classified is
  left out of the function tiers and counted in `unclassified_function_count`; the advisory itself
  still counts. A path's first segment is taken as the library crate root (so a `[lib] name` override is
  matched as written); a `package = "…"` rename replaces it with the alias the code writes. A renamed
  dependency (`alias = { package = "real" }`) is matched under the alias the code writes.
- Only `crates/<name>/*.md` for the declared crate names is read. A name is checked against Cargo's
  package-name rule before it becomes a path component. Symlinks, non-regular files, files over
  256 KiB, non-UTF-8 files and malformed front matter are skipped with a diagnostic, never parsed.

## Exposure (ranked, strongest first)

| Exposure | Meaning | `sites` |
| --- | --- | --- |
| `affected_function_called` | an alias-resolved external call site names an affected function (`use zstd::stream::raw::Decoder as D; D::with_context(..)`) | every matching call |
| `affected_path_imported` | a `use` names an affected function, its type or its module (`use ring::aead::Key;` for `ring::aead::Key::open`) | every matching import |
| `crate_referenced` | the crate is imported or called, but no affected path was seen (also every row of an advisory that lists no functions) | the first 5 crate sites |
| `no_reference_seen` | no import or call site names the crate | none |

How a `use` is grouped does not change the rank: every leaf of a nested group
(`use zstd::{stream::{raw::{self, Decoder}}};`) is read under its full path.

References count only for the package that owns them: a site's validated crate attribution (the
manifest the scan resolved for its file), else the deepest declaring manifest whose directory
encloses the file. Directory containment alone is not enough, because a root package's directory
also holds every nested member, so neither a sibling's nor a nested member's import ever exposes
another package's declaration. Within a package, the dependency kind is honored the way Cargo
builds targets: the build script (`build.rs` beside the manifest) uses only
`[build-dependencies]`, so a `build.rs` site counts only for a `build` declaration and a `build`
declaration counts only `build.rs` sites. Normal and dev declarations both count every other site. `crate_reference_count` is the full count behind the
sample.

Rows sort by exposure, then kind (`vulnerability`, `unsound`, `unmaintained`, `notice`, `other`,
from the advisory's `informational` key), crate, advisory id, manifest path and declaration id.

## Output

```jsonc
{
  "ok": true,
  "query": "advisories",
  "advisory_db_revision": "34c4348e…",          // only when --advisory-db is itself a git checkout
  "disclaimer": "Joins the locked versions …",
  "summary": {
    "declarations_checked": 6, "crates_checked": 5, "advisories_read": 5,
    "withdrawn_ignored": 1, "findings": 5,
    "by_exposure": {"affected_function_called": 1, "affected_path_imported": 1,
                    "crate_referenced": 1, "no_reference_seen": 2}
  },
  "findings": [{
    "advisory_id": "RUSTSEC-2026-0391", "kind": "vulnerability",
    "crate": "zstd", "resolved_version": "0.13.3", "patched": ["^0.13.4", ">=0.14.3"],
    "title": "Data from an abandoned stream leaks …", "date": "2026-10-16", "aliases": [],
    "affected_functions": ["zstd::stream::raw::Decoder::with_context"],
    "exposure": "affected_function_called", "crate_reference_count": 2,
    "sites": [{"record_id": "codegraph:v12:…", "site_kind": "call",
               "repo_relative_path": "src/lib.rs", "line": 4,
               "written": "Decoder::with_context",
               "resolved": "zstd::stream::raw::Decoder::with_context"}],
    "declaration": {"record_id": "codegraph:v12:…", "repository": "…",
                    "declaring_package": "fx", "dependency_kind": "normal",
                    "manifest_path": "Cargo.toml"}
  }],
  "diagnostics": []
}
```

The database path is never echoed (it is a host path). Advisory titles are control-sanitized and
length-capped; ids and aliases must be ASCII tokens of at most 64 characters, and function paths
`::`-separated identifiers, or the advisory (or alias) is dropped.

`--format text` prints one line per finding (`<exposure> <id> [<kind>] <crate> <version> (patched:
…) <manifest> (<record id>)`), the title, and one indented line per site.

## Exit codes and diagnostics

| Condition | Exit | Output |
| --- | --- | --- |
| Findings, or a clean answer | `0` | JSON on stdout, `ok: true` |
| `--advisory-db` missing or not a directory | non-zero | `advisory_db_unreadable` on stderr |
| `--advisory-db` has no `crates/` directory | non-zero | `advisory_db_unrecognized` on stderr |
| Unreadable graph, both or neither of `--graph` / `--data-dir`, bad `--repo` | non-zero | message on stderr |

A clean answer is a success with a typed diagnostic, never a silent empty list:

| Code | Meaning |
| --- | --- |
| `no_affected_dependencies` | declarations were checked and none is affected |
| `empty_dependency_surface` | the graph declares no dependencies |
| `no_match_for_name` | `--name` matched no declaration |
| `version_unknown` | a declaration with advisories has no locked version (`resolution` is not `locked`); its record id is cited |
| `skipped_advisory` | `<db-relative path>: <reason>` (`crates/<name>/: unreadable` when a crate's directory exists but cannot be enumerated: a coverage hole, never "no advisories"), reason one of `missing_front_matter`, `invalid_toml`, `missing_field`, `invalid_field`, `package_mismatch`, `unreadable`, `too_large`, `not_regular_file` |
| `skipped_manifest` | shared with `manifest-deps`: a manifest the scan could not read, so coverage has holes |

## Determinism

Byte-identical across runs for a fixed graph and database checkout, independent of record order.
The answer reads no clock; the database revision is reported so two answers can be compared.

## Honest limits

- **Direct dependencies only.** Transitive packages in `Cargo.lock` are not graph facts, so an
  advisory against `rustls` reached through `ureq` is not reported here: run
  [`advisory-paths`](advisory-paths.md) with `--lockfile` for the transitive packages and the
  direct dependency that pulls each one in.
- Method calls on a value (`decoder.with_context()`) and macro expansions are not call-path sites,
  so `affected_path_imported` is the strongest lead for them.
- Cargo features, `[affected] arch` / `os`, and dynamic use are not modeled. A custom
  `[package] build = "…"` script path is not modeled (only `build.rs`), and `#[cfg(test)]` code in
  `src/` is not told apart from normal code, so normal and dev declarations of one crate share
  those sites.
- Advisories under the database's `rust/` tree (the standard library) are not read.
- A dependency whose `[lib] name` differs from its package name (`engine-core` shipping `engine`)
  is matched through the library roots its advisory's `[affected.functions]` paths name. When the
  advisory names no functions, the lane only knows the package name, so a `no_reference_seen` row
  for such a crate means "no site names the package's ident", not "unused".
