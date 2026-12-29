# `eg query hash-order`

List the Rust functions that let the iteration order of a `HashMap` or
`HashSet` into what they build. Rust seeds the default hasher afresh, so two
runs over the same content walk the collection in two orders. A `Vec` collected
from it, a line printed in the loop, the first match or the winner of a tie can
then differ from run to run.

```bash
eg scan . --out graph.jsonl
eg query hash-order --graph graph.jsonl --format text
eg query hash-order --graph graph.jsonl --from api::export --format text
eg query hash-order --graph graph.jsonl --include-unclear
eg query hash-order --data-dir .egregore --repo my-repo --under src/render
```

```text
eg query hash-order (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX>] [--from <NAME|RECORD_ID>] [--max-depth N]
    [--include-ambiguous] [--include-tests] [--include-unclear]
    [--limit N] [--format json|text]
```

## Why

Most iterations over a map are harmless: the function counts, or fills a
`BTreeMap`, or sorts the list on the next line. Clippy's
`iter_over_hash_type` flags every `for` loop alike, and no iterator chain. This
lane reads what happens to the items and lists only the iterations whose order
gets out.

- **Is this function's output stable?** `--from <name>` keeps the functions it
  reaches, each with the call chain.
- **What should I sort?** The rows, one per iteration.

## Verdicts

Every iteration over a random-order collection gets one:

| Verdict | Meaning | In the answer |
| --- | --- | --- |
| `exposed` | The order can reach a result | a row |
| `unclear` | The items go somewhere this lane does not judge | counted; a row with `--include-unclear` |
| `settled` | Nothing in the function can show the order | counted in `settled_count` |

`order_use` says what decides it:

| `order_use` | The function |
| --- | --- |
| `collected` | collects into a `Vec`, `String` or other list that it does not sort afterwards |
| `appended` | pushes onto, or extends, such a list |
| `written` | prints or writes inside the loop |
| `first_match` | takes `next`, `find`, `take(n)`, ..., or returns an item from the loop. `unclear` when the loop has two ways out with different answers, neither of them an item |
| `tie_break` | picks with `max_by_key` and the like, where two equal keys can swap. `unclear` when the key is a tuple or a `then` chain, which may break every tie |
| `position` | numbers the items (`enumerate`, `position`) |
| `float_sum` | adds `f32` or `f64` values, whose sum depends on the order of its terms. `unclear` when nothing states that the values are integers |
| `passed_on` | (`unclear`) hands the iterator to a call, a `fold` or its caller |
| `loop_effect` | (`unclear`) does something in a step that this lane does not know to be harmless: see below |
| `heap_order` | (`unclear`) fills a `BinaryHeap` that leaves the function, or that it reads other than with `pop`, `peek` or `into_sorted_vec` (`into_vec`, `iter`) |
| `maybe_sorted` | (`unclear`) sorts the list on some paths only: in a branch or a closure, or after something read, copied or returned the list |

An iteration is `settled` only when every part of it is known not to show the
order. What the lane does not know is `unclear`. Settled are:

- `count`, `any`, `all`, `min`, `max`, a sum of integers and `find(..).is_some()`;
- collecting into a B-tree or another map, and inserting into one under a key
  that comes from the item;
- a list that the same function always sorts later, by a `sort*` method or by a
  call whose name contains `sort`;
- a local `BinaryHeap` that is only drained in order;
- a running value whose steps commute (`n += k`, `n |= k`), and a flag that every
  step sets to the same value;
- a call whose value the step uses, when it cannot write through its receiver or
  an argument (`out.insert(k, score(k))`).

`loop_effect` covers the rest of what a step can do:

- a call made for its effect (`log.add(k)`, `tx.send(k).unwrap()`, `job.run()`) or
  one that can write to what outlives the step (`ids.next()`, `intern(&mut ids, k)`);
- a macro that is not known to be pure (`info!`);
- an assignment to a variable that outlives the loop, and a running value whose
  steps may not commute (`n %= k`, `n *= 31; n += k`, a total read inside the loop);
- a collection that is filled and also measured or copied in the loop
  (`ids.insert(k, ids.len())`);
- a collection, total or flag that is updated in a loop which can stop early, by
  `break`, `return` or `?`, or by `any`, `all` and the like: what was added before
  the stop depends on the order. A local that nobody sees after the `return` does
  not count.

What a closure in the chain does counts too, and so does the closure of
`extract_if` and `retain`: `keys().inspect(|k| println!("{k}")).count()` and
`m.retain(|k, _| { println!("{k}"); true })` are `written`.

## What counts as proven

A collection is one of `std::collections::{HashMap, HashSet}`,
`hashbrown::{HashMap, HashSet}` and `ahash::{AHashMap, AHashSet}`, read through
the file's `use` declarations as in [effects.md](effects.md#what-counts-as-proven).
One with its own hasher argument (`HashMap<K, V, S>`) is left out, because the
hasher may be a fixed one.

`type_basis` says what states the type:

- `annotation`: a parameter, a `let` type or a turbofish;
- `constructor`: `HashMap::new()` and the like;
- `field`: a struct field (`self.items`), when one struct of that name is in the
  file or the repository;
- `function_return`: the declared return type of the function that a resolved
  `CALLS` edge leads to. Several callees of one name must agree.

Types are read through references, `Box` / `Rc` / `Arc` and lock guards, `?`,
`unwrap`, `Some(..)` and `Ok(..)` patterns, tuples and type aliases. An inner
binding of the same name hides the outer one. An iteration over a type that is
only *named* like one of these is counted in `unproven_site_count`.

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.

- `exposed_count`, `unclear_count`, `settled_count`, `order_use_counts`: taken
  before `--limit`.
- `test_site_count`: iterations in test code, left out unless `--include-tests`.
- `unproven_site_count`, `unreadable_function_count` (functions whose stored body
  does not parse on its own).
- `rows`: `verdict`, `order_use`, `collection` (`self.items`, absent for a longer
  expression), `collection_type`, `type_basis`, `iterated_by`, the function
  (`record_id`, `symbol_name`, `role`, `repo_relative_path`, `span`),
  `site_ordinal` and, with `--from`, `reach` (`hop`, `path_resolution`,
  `witness`).

A row cites the function's span, not the line of the loop: the graph stores a
function's body without its line breaks, so `site_span_absent_reason` is always
`stored_body_has_no_line_numbers`. `site_ordinal` counts the function's
iterations over such collections, settled ones included, from 0.

Rows are ordered by verdict, hop, path, position, name, record ID and ordinal.
The answer is byte-identical across runs and independent of record order.

`--from` follows resolved calls only, unless `--include-ambiguous`. `--max-depth`
(default 12, max 32) bounds the walk, and `from.depth_capped` says whether it cut
anything off.

### Checked against the compiler's types

On this repository, Clippy's `iter_over_hash_type`, which has real types, finds
42 `for` loops in the library. Every function that holds one of 40 of them is
seen here too. The other two loop over the result of a method that the scan
could not resolve.

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's
`HEAD` state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=5000, `--max-depth` 0..=32), `ambiguous_symbol` (with `candidates`; pass one as `--from`), a bad `--repo` |
| 2 | `no_rust_functions`, `scope_not_found` (`--under` matches no function), `no_match` (`--from` names none; close names are suggested), `no_hash_order` (nothing to list; with every count above and `depth_capped`) |

## Limits

A row is a lead, not a verdict on the program: the caller may sort, or the
collection may hold one item. A function without a row is **not** proven
deterministic. The lane does not see:

- iteration written in a macro's arguments (`println!("{:?}", m.keys())`), and
  `{:?}` or serialization of a whole map;
- a type nothing states: `Default::default()`, a closure parameter, a map inside
  another map's value;
- which of several errors `?` returns from a loop, and which value wins when two
  items are inserted under one key or written to one index;
- whether a sort is total: `sort_by_key` on a list in hash order leaves equal
  keys in hash order, and a heap gives out items of equal rank in an order that
  depends on when they arrived;
- what a called function does besides return its value, when the step uses that
  value and hands over nothing that can be written to: it may print, or change a
  `static` or a `RefCell`;
- what a caller does with a returned list, and dependencies;
- languages other than Rust.
