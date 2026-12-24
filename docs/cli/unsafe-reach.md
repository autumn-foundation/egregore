# `eg query unsafe-reach`

Rank the public entry points of a Rust library by the `unsafe` code they can
reach through the call graph, **safe wrappers first**, with the nearest
`unsafe` site and one witness call chain per entry point.

```bash
eg scan . --out graph.jsonl
eg query unsafe-reach --graph graph.jsonl
eg query unsafe-reach --graph graph.jsonl --format text --limit 10
eg query unsafe-reach --graph graph.jsonl --max-depth 0
eg query unsafe-reach --graph graph.jsonl --include-ambiguous
eg query unsafe-reach --data-dir .egregore --repo my-repo
```

```text
eg query unsafe-reach (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--max-depth N] [--include-ambiguous] [--limit N] [--format json|text]
```

## Why

[`unsafe-sites`](unsafe-sites.md) (#222) lists where a crate writes `unsafe`.
That is an inventory, not a review plan. In Rust the unit a soundness reviewer
actually audits is the **safe function that encapsulates unsafe code**: a safe
`pub fn` promises that no argument a caller can construct makes the `unsafe`
underneath misbehave. Every such function is an encapsulation claim, and an
unsound one is a bug any safe caller can trigger.

This lane is the join that turns the inventory into that review queue. It
uses the same entry points and the same call-graph walk as
[`panic-reach`](panic-reach.md), with `unsafe` sites in place of panic sites,
and labels every row:

| `entry_safety` | Meaning |
| --- | --- |
| `safe_wrapper` | the entry point is a safe function: the crate upholds the safety contract, so the row is a review obligation. Ranked first. |
| `unsafe_api` | the entry point is itself an `unsafe fn`: its caller discharges the contract. Ranked after every safe wrapper. |

On `smallvec` 1.15.1 the lane finds 54 public entry points: 41 safe wrappers
reach `unsafe`, 4 are `unsafe` APIs (`set_len`, `from_raw_parts`, ...), and 9
reach none. Half of the 60 unsafe sites are reached by no public entry point
within 6 hops.

## Entry points

The closed set `panic-reach` uses (`public_fn`, `reexported_fn`,
`public_method`), over the library crates that `public-api`
reads. Test-role symbols are
never entry points. See [panic-reach.md](panic-reach.md#entry-points-closed-set).

## Unsafe sites (closed set)

| `UnsafeSite` kind | Treatment |
| --- | --- |
| `block` | `unsafe { .. }`: walked; executed by calling its enclosing symbol |
| `fn` | an `unsafe fn` declaration: walked; it marks the symbol it declares (same file and start byte) `unsafe_api` when that symbol is an entry point. A foreign `unsafe fn` declared in an `extern` block inside a safe body is a site of that body, never its declaration, so the wrapper stays `safe_wrapper` |
| `impl` | `unsafe impl Send for T`: a promise about a type, never executed by a call. Counted in `impl_site_count`, never walked |

A site whose enclosing symbol is test code never counts. A walkable site with
no enclosing symbol is counted in `unattributed_site_count`, never dropped
silently.

## The walk

Identical to `panic-reach`: a level-synchronized BFS over outbound `CALLS`
edges up to `--max-depth` hops (default 6, max 32; 0 = the entry point's own
body), `resolved` edges only unless `--include-ambiguous`, with
`path_resolution` and `depth_capped` on every row. Both lanes share one
implementation of the head gate, the call adjacency and the walk.

## Output

JSON (default) is one line: `{"ok": true, "result": {...}}`. The result has:

- `entry_point_count`, `exposed_entry_point_count`, `safe_wrapper_count`,
  `unsafe_api_count`, `clean_entry_point_count` (all counted before
  `--limit` truncation);
- `site_count` (walkable sites with an enclosing symbol),
  `unreached_site_count` (unsafe code no public entry point reaches),
  `unattributed_site_count`, `impl_site_count`;
- `rows`, each with `rank`, `record_id`, `symbol_name`, `symbol_kind`,
  `api_path`, `entry_basis`, `entry_safety`, `repo_relative_path`, `span`,
  `reachable_site_count`, `direct_site_count`, `unsafe_symbol_count`,
  `site_kinds` (`block` / `fn` counts), `nearest_hop`, `nearest_site`
  (record ID, `category` = site kind, path, span), `witness` (entry point
  first; each hop cites its symbol record ID, path, span and the `CALLS` edge
  record ID that reached it), `path_resolution`, `depth_capped`,
  `repository_id`;
- `ranking_basis`, `tie_break`, `site_basis`, `traversal`, `max_depth`,
  `include_ambiguous`, `limit`, `returned_row_count`, `truncated`,
  `corpus_mode` (`head_anchored`), `disclaimer`.

Ordering: `entry_safety` (`safe_wrapper` first), then `reachable_site_count`
descending, `nearest_hop` ascending, then `repo_relative_path`,
`symbol_name`, `record_id` ascending. Output is byte-identical across runs and
independent of record order.

`--format text` prints one line per entry point (`[entry_safety entry_basis]`)
and a `via a -> b -> c => unsafe <kind> at path:line` witness line; repository
values are control-character sanitized.

## Exit codes

| Exit | Code | Meaning |
| --- | --- | --- |
| 0 | | ranking returned |
| 1 | `invalid_limit`, `invalid_max_depth` | `--limit` outside 1..=1000 or `--max-depth` above 32 |
| 1 | | load error, unknown or ambiguous `--repo` |
| 2 | `no_entry_points` | no public Rust function or method in scope |
| 2 | `no_unsafe_sites` | no `unsafe` block or `unsafe fn` outside test code (an `unsafe impl` alone is not walkable) |
| 2 | `no_match` | entry points and sites exist, but none is reachable within the bound |

## Corpus

HEAD-anchored per record, exactly like `panic-reach`: over a `scan-history`
store only the version written at the repository's stamped HEAD is read, so an
unsafe-site ID (file, kind, ordinal) that moved between functions is
attributed where it sits at HEAD. There is no `--at`.

## Honest limits

- **Leads, not proof.** A row says a call path exists in the parsed graph. It
  does not say the `unsafe` code is unsound, or that it runs for any input.
  A clean entry point is not proven free of `unsafe`: unsafe code in
  dependencies and the standard library, code generated by macros,
  trait-object and generic dispatch, and calls the resolver could not bind are
  outside this lane.
- `entry_safety` reads the declaration only: a safe function that is `pub`
  but documented "do not call" is still a `safe_wrapper`.
- Rust only: `UnsafeSite` is extracted for Rust.
