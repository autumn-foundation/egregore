# eg query advisory-paths

Which **transitive** `Cargo.lock` packages carry a known advisory, **which direct dependency drags
each one in**, and does the code even name that direct dependency?

[`advisories`](advisories.md) answers for directly-declared dependencies, because only those are
graph facts. In a real lock most advisories sit further down (`rustls-webpki` behind `ureq`,
`zstd-safe` behind a storage engine), and triaging one by hand means walking `Cargo.lock` back up
to something your manifest declares. This lane does that walk:

1. it parses the `Cargo.lock` named by `--lockfile` into packages and `dependencies` edges
   (nothing runs `cargo`, nothing is fetched);
2. it matches every **transitive** package against a **local** RustSec advisory-db checkout named
   by `--advisory-db`, with exactly the version rules of `advisories`;
3. for each affected package it lists every **head** (a direct dependency of a workspace or path
   package) that reaches it, with the **shortest chain** from that head, and classifies the head
   against the graph's import and call sites the way `advisories` classifies a direct dependency.

> **Leads, never proof.** A lockfile lists the packages of every target and every feature and does
> not record dependency kinds, so a chain says the package *can* be built, never that it is
> compiled for your target or that its vulnerable code is reached. Run `cargo tree -i <pkg>
> --target <triple> -e normal` to confirm a lead.

## Synopsis

```text
eg query advisory-paths --graph <PATH>   --lockfile <FILE> --advisory-db <DIR> [--name <CRATE>] [--repo <SELECTOR>] [--format json|text]
eg query advisory-paths --data-dir <DIR> --lockfile <FILE> --advisory-db <DIR> [--name <CRATE>] [--repo <SELECTOR>] [--format json|text]
```

```bash
git clone --depth 1 https://github.com/rustsec/advisory-db /tmp/advisory-db   # once; you own the refresh
eg scan . --out graph.jsonl
eg query advisories     --graph graph.jsonl --advisory-db /tmp/advisory-db --format text                         # direct
eg query advisory-paths --graph graph.jsonl --advisory-db /tmp/advisory-db --lockfile Cargo.lock --format text   # transitive
```

`--name <CRATE>` checks only transitive packages with that exact name. `--repo <SELECTOR>`
restricts the graph declarations (the code side) to one repository of a multi-repo store.
`--data-dir` reads a private copy of the store, like every read-only lane.

## Definitions

| Term | Meaning |
| --- | --- |
| root | a lock package with no `source`: a workspace member or an in-tree path package |
| head | a non-root package that some root lists in its `dependencies` |
| transitive | a package that is neither a root nor a head |

Heads that carry an advisory are `advisories`' rows, never this lane's, so the two lanes partition
the lock. A dependency entry (`name`, `name version` or `name version (source)`) that names no
single package is reported as `unresolved_lock_dependency`, never guessed. Entries are read the way
Cargo writes them: a git entry's source omits the `#<commit>` of the package's own `source`, and
`name version` with several packages at that version names the path package.

## Chains

For each affected package and each (root, head) pair that reaches it, the row carries the shortest
chain `head → … → package`. A chain never passes through another root (that root's own heads
carry it). When several chains tie on length, the one whose sequence of (name, version, source)
keys sorts first wins, so the chain is a function of the lock graph, never of file order. `hops`
on the finding is the shortest chain over all heads, counted in edges from the head (a dependency
of a head is 1 hop).

## Exposure (ranked, strongest first)

| Exposure | Meaning |
| --- | --- |
| `via_referenced_dependency` | at least one head is imported or called by code its root owns |
| `via_unreferenced_dependency` | every head has a graph declaration, and no code site names any of them |
| `via_undeclared_dependency` | no head has a graph declaration by its root (stale graph, or a lockfile from another workspace) |

Each head carries its own `head_exposure` (`crate_referenced`, `no_reference_seen` or
`undeclared`), its `crate_reference_count`, up to five cited sites, and its declaration (record ID,
`dependency_kind`, manifest). A head declared as both a normal and a dev dependency appears once
per declaration, so a dev-only path is visible as such. When a root locks two versions of one crate under two aliases
(`foo_old = { package = "foo", version = "1" }`, `foo_new = { …, version = "2" }`), each head
takes only the declarations the graph locked to its own version, so `foo_new`'s sites never vouch
for a path through foo 1.x; a declaration locked to a version that no same-named head has is
reported once as `lockfile_version_drift`. Site ownership and the build-script rule
are the ones `advisories` documents.

Findings sort by exposure, advisory kind (`vulnerability`, `unsound`, `unmaintained`, `notice`,
`other`), package name, version, source and advisory id; heads by (root, chain, declaration ID).

## Output

```jsonc
{
  "ok": true,
  "query": "advisory-paths",
  "advisory_db_revision": "6fe4086e…",          // only when --advisory-db is itself a git checkout
  "disclaimer": "Walks a local Cargo.lock …",
  "summary": {
    "lock_packages": 11, "roots": 1, "transitive_checked": 6, "advisories_read": 3,
    "withdrawn_ignored": 0, "findings": 3,
    "by_exposure": {"via_referenced_dependency": 2, "via_undeclared_dependency": 0,
                    "via_unreferenced_dependency": 1}
  },
  "findings": [{
    "advisory_id": "RUSTSEC-2026-0001", "kind": "vulnerability",
    "package": "webpki", "version": "0.103.0", "patched": [">=0.103.10"],
    "title": "…", "date": "2026-10-16", "aliases": [], "affected_functions": [],
    "exposure": "via_referenced_dependency", "hops": 2,
    "heads": [{
      "root": {"name": "app", "version": "0.1.0"},
      "chain": [{"name": "ureq", "version": "2.0.0"}, {"name": "rustls", "version": "0.23.0"},
                {"name": "webpki", "version": "0.103.0"}],
      "head_exposure": "crate_referenced", "crate_reference_count": 1,
      "sites": [{"record_id": "codegraph:v12:…", "site_kind": "call",
                 "repo_relative_path": "src/lib.rs", "line": 2, "written": "ureq::get"}],
      "declaration": {"record_id": "codegraph:v12:…", "repository": "…",
                      "dependency_kind": "normal", "manifest_path": "Cargo.toml"}
    }]
  }],
  "diagnostics": []
}
```

Neither the lockfile path nor the database path is echoed (both are host paths). Text output
prints one line per finding, one `via root -> head -> … -> package [exposure, N site(s)]` line per
head with its declaration's kind and record ID, and the cited sites (a declaration whose site list repeats the previous one on the same chain, such as a normal and a dev declaration, prints them once).

## Exit codes and diagnostics

| Condition | Exit | Output |
| --- | --- | --- |
| Findings, or a clean answer | `0` | JSON on stdout, `ok: true` |
| `--lockfile` missing, not a regular file, over 32 MiB, or not UTF-8 | non-zero | `lockfile_unreadable` on stderr |
| `--lockfile` is not TOML or has no `[[package]]` tables | non-zero | `lockfile_unrecognized` on stderr |
| `--advisory-db` missing or not a directory / has no `crates/` | non-zero | `advisory_db_unreadable` / `advisory_db_unrecognized` on stderr |
| Unreadable graph, both or neither of `--graph` / `--data-dir`, bad `--repo` | non-zero | message on stderr |

A clean or qualified answer is a success with typed diagnostics, never a silent empty list:

| Code | Meaning |
| --- | --- |
| `no_affected_transitive_packages` | transitive packages were checked and none is affected |
| `no_match_for_name` | `--name` matched no transitive package (a head or root never matches) |
| `no_lockfile_roots` | the lockfile has no source-less package, so nothing is a head |
| `lockfile_roots_not_in_graph` | no root of the lockfile declares anything in the graph (detail: the root names); every head will be `undeclared` |
| `lockfile_version_drift` | the graph locked a head at a different version than this lockfile (`<crate>: graph X, lockfile Y`, cites the declaration): rescan or pass the matching lockfile |
| `unresolved_lock_dependency` | `<pkg> <version> -> <entry>`: a dependency entry named no single package |
| `version_unknown` | an advisory-carrying package's lock version is not semver |
| `skipped_advisory` | shared with `advisories`: an advisory file that could not be used |

## Determinism

Byte-identical across runs for a fixed graph, lockfile and database checkout, independent of the
order of the lock's `[[package]]` tables and `dependencies` lists and of graph record order. No
clock is read.

## Honest limits

- Targets, features and dependency kinds are not in a lockfile, so a Windows-only or
  feature-gated package is reported like any other (see the disclaimer).
- The code side says whether a **head** is named, never whether the affected function of the
  transitive package is reached through it; `affected_functions` is listed for reading only.
- Only the lockfile you pass is walked. A repository with several lockfiles needs one run each;
  `lockfile_roots_not_in_graph` and `lockfile_version_drift` catch the wrong one.
- Advisories under the database's `rust/` tree (the standard library) are not read.

## Example on this repository

At trunk `b8b8fd9` with advisory-db `6fe4086` (2026-12-20): 739 lock packages, 2 roots, 700
transitive packages, **40 transitive findings**, all `via_referenced_dependency`; 29 of them are
reached only through `aletheiadb`, 8 through `aletheiadb` and `jsonschema`. Together with the 6
direct rows of `advisories` that is the 46-row lock-wide join that previously needed a hand script.
Debug build: 33 s.
