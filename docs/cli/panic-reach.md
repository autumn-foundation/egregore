# `eg query panic-reach`

Rank the public entry points of a Rust library by the production panic sites
they can reach through the call graph, with the nearest site and one witness
call chain per entry point.

```bash
eg scan . --out graph.jsonl
eg query panic-reach --graph graph.jsonl
eg query panic-reach --graph graph.jsonl --format text --limit 10
eg query panic-reach --graph graph.jsonl --max-depth 2
eg query panic-reach --graph graph.jsonl --include-ambiguous
eg query panic-reach --data-dir .egregore --repo my-repo
```

```text
eg query panic-reach (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--max-depth N] [--include-ambiguous] [--limit N] [--format json|text]
```

## Why

Egregore already knows where code can panic and what a caller can name, in
separate lanes:

- [`unwrap-expect`](unwrap-expect.md) (#223) lists `.unwrap()` / `.expect()`
  call sites;
- [`risk-markers`](risk-markers.md) (#210) lists `panic!`, `todo!`,
  `unimplemented!` and `unreachable!`;
- [`public-api`](public-api.md) (#213) lists what is reachable from outside
  the crate;
- [`transitive-callees`](transitive-callees.md) walks the call graph.

None of them answers the question a library user, a reviewer or an agent
about to call a function asks: *if I call this public function, can it panic,
and how?* An inventory of 400 unwraps is noise; "these 12 public functions can
reach one, and here is the chain" is a review list. This lane is that join.

## Entry points (closed set)

| `entry_basis` | Meaning |
| --- | --- |
| `public_fn` | a `function` item on the public API surface, declared in a public module |
| `reexported_fn` | a `function` that reaches the surface only through a `pub use` |
| `public_method` | a `method` with visibility exactly `pub` whose owner is a `struct`, `enum` or `trait` on the public API surface |

The surface is the one [`public-api`](public-api.md) computes: the library
crates of the repository root and of every workspace member with a `src/lib.rs`
(not `src/bin/**`, tests, examples or benches). Test-role
symbols (including helpers in a `#[cfg(test)] pub mod`) are never entry
points, and methods are read from library crates only, so a same-named type
in `src/bin/**` or in another workspace member never lends its methods to a
library's API. Trait-impl methods (no `pub` keyword) are not
entry points in this slice.

A method's owner is the type its `impl` block names, wherever that block sits
(#619): `impl crate::Gate`, `impl super::Gate` in another file, `impl Gate`
after `use super::Gate`, and `impl crate::Door` where `Door` is a `pub use`
all give `Gate` its methods. The lane reads the type's record ID from the
`impl`'s `IMPLEMENTS` edge. An `impl` without that edge (a generic one, or one
that names a re-export) has its path resolved against its own module and that
module's imports. `api_path` is always the public type's path, not the
`impl`'s. A private type never lends its methods to a public type of the same
name.

## Panic sites (closed set, production only)

| `category` | Source |
| --- | --- |
| `unwrap`, `expect` | `PanicRiskSite` records in `production` context (#223) |
| `panic` | `panic!` markers (#210) whose enclosing symbol is not test code |
| `stub` | `todo!` / `unimplemented!` / `unreachable!` markers (#210), same rule |

A site with no enclosing symbol (module top level) cannot be reached by a call:
it is counted in `unattributed_site_count`, never dropped silently.

## The walk

For each entry point, a level-synchronized BFS over **outbound `CALLS`**
edges, up to `--max-depth` hops (default 6, max 32). Hop 0 is the entry
point's own body, so `--max-depth 0` lists only entry points that panic
directly.

- By default only `resolved` call edges are walked: every witness is a chain
  the resolver bound to exactly one definition.
- `--include-ambiguous` also walks `ambiguous` edges (a call with several
  same-named candidates, or a method call whose receiver type is unproven).
  Reach grows and witnesses weaken; each row says `path_resolution:
  resolved | ambiguous`.
- `unresolved` and `unresolved_dispatch` edges point at markers, not code, and
  are never walked.
- `depth_capped: true` means the walk stopped at the bound with unvisited
  callees left, so the row's counts are lower bounds.

The witness is the shortest chain to the **nearest** panicking symbol (smallest
hop, then smallest record ID). Each hop takes the smallest `(parent record ID,
edge record ID)` pointer at its depth, so the chain is byte-stable.

## Output

JSON (default) is one line: `{"ok": true, "result": {...}}`. The result has:

- `entry_point_count`, `exposed_entry_point_count` (reach a site),
  `clean_entry_point_count` (reach none within the bound);
- `site_count` (production sites with an enclosing symbol),
  `unreached_site_count` (no entry point reaches them: panics only internal
  callers or tests can hit), `unattributed_site_count`;
- `rows`, each with `rank`, `record_id`, `symbol_name`, `symbol_kind`,
  `api_path`, `entry_basis`, `repo_relative_path`, `span`,
  `reachable_site_count`, `direct_site_count`, `panicking_symbol_count`,
  `categories` (per-category counts), `nearest_hop`, `nearest_site`
  (record ID, category, path, span), `witness` (entry point first; each hop
  cites its symbol record ID, path, span and the `CALLS` edge record ID that
  reached it), `path_resolution`, `depth_capped`, `repository_id`;
- `ranking_basis`, `tie_break`, `site_basis`, `traversal`, `max_depth`,
  `include_ambiguous`, `limit`, `returned_row_count`, `truncated`,
  `corpus_mode` (`head_anchored`), `disclaimer`.

Ordering: `reachable_site_count` descending, then `nearest_hop` ascending,
then `repo_relative_path`, `symbol_name`, `record_id` ascending. Output is
byte-identical across runs and independent of record order.

`--format text` prints one line per entry point and a `via a -> b -> c =>
category at path:line` witness line; repository values are control-character
sanitized.

## Exit codes

| Exit | Code | Meaning |
| --- | --- | --- |
| 0 | | ranking returned |
| 1 | `invalid_limit`, `invalid_max_depth` | `--limit` outside 1..=1000 or `--max-depth` above 32 |
| 1 | | load error, unknown or ambiguous `--repo` |
| 2 | `no_entry_points` | no public Rust function or method in scope |
| 2 | `no_panic_sites` | no production unwrap/expect/panic!/stub site in scope |
| 2 | `no_match` | entry points and sites exist, but none is reachable within the bound |

## Corpus

HEAD-anchored, per record. Over a `scan-history` store only the version of a
node or edge written at its repository's stamped HEAD is read, so a deleted
function never reaches or is reached, and a panic-site ID (file, category,
ordinal) that moved from one function to another is attributed where it sits
at HEAD. A plain `scan` graph is its own HEAD. There is no `--at`.

## Honest limits

- **Leads, not proof.** A call path in the parsed graph is not a runtime path:
  a guard (`if v.is_some()`) can make the unwrap unreachable. A clean entry
  point is not proven panic-free: indexing, arithmetic overflow, `assert!`,
  panics inside dependencies and calls the resolver could not bind are outside
  this lane.
- An `impl` whose type path cannot be resolved adds no entry points, and
  nothing in the output says so. This covers an `impl` of a type alias, a path
  through a private `use` re-export or a glob re-export, a name two
  `cfg`-gated imports bind to different paths, and an `impl` generated by a
  macro. A generic `impl` is also missed when its module and a function in the
  same file repeat the same `use` line, because the graph stores one record
  (and one span) per distinct `use` text in a file.
- Rust only: the panic inventories are Rust-only.
- Closures and function pointers passed as values are not call edges; a panic
  inside a callback the entry point hands to an iterator adapter counts only if
  the closure body sits inside an enclosing symbol the walk reaches (it does:
  closure bodies belong to the enclosing function).
