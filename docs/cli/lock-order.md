# `eg query lock-order`

List the orders in which Rust code takes two locks, and which of those orders
can deadlock. The call graph finds them also when the second lock is taken
several calls below the function that holds the first.

```bash
eg scan . --out graph.jsonl
eg query lock-order --graph graph.jsonl --format text
eg query lock-order --graph graph.jsonl --verdict cycle,relock
eg query lock-order --graph graph.jsonl --lock Store.index --format text
eg query lock-order --data-dir .egregore --repo my-repo --under src/daemon
```

```text
eg query lock-order (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX>] [--lock <NAME|RECORD_ID>] [--verdict VERDICT[,VERDICT...]]
    [--max-depth N] [--include-ambiguous] [--include-tests]
    [--edition 2021|2024] [--limit N] [--format json|text]
```

## Why

Two threads that take the same two locks in opposite orders can wait for each
other forever. The compiler accepts this, and a test sees it only when the
threads meet at the wrong moment. Each function looks right on its own: one holds
`jobs` and calls `save`, and `save`, three calls down, takes `index`. Which order
the program wants is at best in a comment.

- **Can two orders deadlock?** `--verdict cycle,relock`.
- **What may I take while I hold this lock?** `--lock Store.index` lists the
  orders on both sides of it. Ask before you add a lock to a function.
- **Is the comment about the lock order still true?** The `consistent` rows are
  the order the code has.

## Rows

A row is one order: `then` is taken while a guard of `first` is alive.

| `verdict`, in answer order | Meaning |
| --- | --- |
| `cycle` | other orders lead from `then` back to `first`. `cycles` names the locks of each cycle, whatever the filters keep |
| `relock` | `then` is the very lock that is already held: a std or tokio lock then waits for itself |
| `same_declaration` | `then` has the declaration of `first`, and the source does not say whether it is the same instance: `self.lock` and `other.lock` |
| `consistent` | no order leads back |

- `first` and `then`: the locks, each with `name`, `kind` (`mutex`, `rw_lock`,
  `reentrant`), `declared_as` and the record, file and span of the declaration.
  A `field` is named `Type.field` and cites the struct. A `static` has its own
  name. A `function` that returns a lock, as `env_lock()`, stands for it.
- `first_mode` and `then_mode`: `exclusive`, or `shared` for a reader. Two shared
  modes wait for each other only when a writer waits in between.
- `witness`: the best chain of functions, from the one that holds `first` to the
  one that takes `then`: the best `path_resolution`, then the shortest, then the
  first by record ID. `hop` is the number of calls. A function comes back in the
  chain when a closure of it is called: `under_lock > save` says that `under_lock`
  runs a closure that is written in `save`.
- `named_by`: the function that passes the locks in, when the first function of
  `witness` takes them as parameters.
- `function_count`: functions that hold `first` while `then` is taken.
- `path_resolution`: the weakest call of the chain. `resolved` in the graph;
  `stated`, one of several candidates there, and the source states the type of
  the receiver or the module; `ambiguous`, one of several, only with
  `--include-ambiguous`.

A row cites the span of each function, not the line of the lock: the graph
stores a function's body without its line breaks, so `site_span_absent_reason`
is always `stored_body_has_no_line_numbers`.

## How long a guard is held

Each stored body is read in the order it runs, with Rust's own scopes:

| The guard | Is held |
| --- | --- |
| `let g = m.lock().unwrap();` | to the end of the block, or until `drop(g)` or `g` is passed on by value |
| `let x = &*m.lock().unwrap();` | to the end of the block, also when `x` is passed on or replaced: `x` is only a reference |
| `m.lock().unwrap().len()` | to the end of the statement |
| `let _ = m.lock();` | not at all |
| `match m.lock().unwrap().len() { .. }` | in every arm |
| `while let Some(x) = m.lock().unwrap().pop() { .. }`, `for x in m.lock().unwrap().iter() { .. }` | in the body |
| `if let Some(x) = m.lock().unwrap().pop() { .. } else { .. }` | in the body; in the `else` only before edition 2024 (`--edition 2021`) |
| `if m.lock().unwrap().is_empty() { .. }`, an operand of `&&` or `\|\|` | only in the condition |
| `g = condvar.wait(g).unwrap()` | still held after it |
| `g = None` | until then |
| `m.lock()` of an async lock (`tokio`, `async_lock`, `async_std`, `futures`) | only with an `.await` around it in the same expression |

An assignment works out its right side first: `*a.lock().unwrap() =
*b.lock().unwrap()` takes `b`, then `a`. So does `+=` on a number, unless the source
shows something else than a number on its right (a reference counts). On another
type, or one that the source does not state, `+=` is read left side first.

Where branches meet, a guard counts as held only when every branch that goes on
still holds it. After `if done { drop(g); return; }` it is held; after
`if done { drop(g); }` it is not.

`try_lock`, `try_read` and `try_write` do not wait, so they are never `then`.
What is taken under them still is.

A function that returns a guard takes the lock for its caller. A closure runs
under the locks of the code that calls it: at once for `for_each` or
`unwrap_or_else`, where a function of the repository calls its parameter, and
with nothing held in `spawn`, in a variable or in an `async` block. An `async`
function runs where it is awaited.

## Checked against public code

- `xet-client` 1.8.1, a dependency of `hf-hub`: one `relock`, of `DiskCache.state`
  in `put_impl > validate_match > remove_item`. `while let Some(item) =
  self.state.read().await.find_match(..)` keeps the reader in the loop body, and
  the body asks for the writer. A program that puts a range, deletes or cuts the
  cached file and puts the range again waits forever. `hf-hub` 1.0.0 passes no
  such cache, so `eg` does not run into it.
- This repository: the order `head`, then another slot, then the store lock,
  which `src/daemon/snapshots.rs` states in a comment, comes back as
  `consistent` rows, with no cycle.
- `redb` 4.1.0: one cycle among `allocated_since_commit`, `unpersisted` and
  `state` of `TransactionalMemory`. Its functions do take them in different
  orders. Only one write transaction runs at a time, which is what keeps it from
  a deadlock and what the source of the two functions does not say.

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.

- `verdict_counts`, `total_row_count`: before `--limit`. `cycles`: above.
- `lock_count`: declared locks met. `named_acquisition_count`: calls that take
  one of them.
- `unnamed_acquisition_count`: calls of a lock method on something with no known
  declaration: a local lock, an element of a list, a field of a type that the
  repository does not declare.
- `unproven_call_count`: calls under a lock whose callee is one of several.
- `unread_macro_count`: macros that hold a lock call and were not read. The
  arguments of `println!`, `assert!`, `format!` and the like are read.
- `test_order_count`: orders that only test code makes, left out unless
  `--include-tests`.
- `unreadable_function_count`: functions that may take a lock and whose stored
  body does not parse. `depth_capped`: a chain was cut at `--max-depth`.

Rows are ordered by verdict, names and record IDs. The answer is byte-identical
across runs and independent of record order.

`--under` keeps the orders whose first lock is held by a function under a
prefix, and `--lock` those with a lock on either side; cycles are found over all
of them. `--max-depth` (default 12, max 32) bounds the calls between two locks; 0
keeps the orders that one function makes itself.

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's
`HEAD` state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=5000, `--max-depth` 0..=32), `ambiguous_lock` (with `candidates`; pass a longer name or a record ID), a bad `--repo` |
| 2 | `no_rust_functions`, `scope_not_found` (`--under` matches no function), `no_match` (`--lock` names none; `known_locks` lists them), `no_locks`, `no_lock_orders` (both with every count above as `coverage`) |

## Limits

A row is a lead. The source does not say that two threads run the two orders at
the same time. A cycle whose orders all happen under one more lock, or in a phase
with one thread, cannot deadlock.

A lock is its declaration, not its instance. Two `Shard` values have one
`Shard.state`, so a cycle may join locks that never meet, and an order between two
shards is `same_declaration`.

No cycle is **not** a proof that the program cannot deadlock. The lane does not
see:

- locks in local variables, lists and tuples, and those of dependencies;
- a guard kept in a struct, and what a function does with a guard it gets by
  value: it does not count as held there;
- an async lock whose future is kept in a variable and awaited later, and a guard
  that a variable gets after its `let mut g = None;` or from the last expression
  of an `if` branch;
- waiting for a condition variable, a channel, `join()` or a semaphore while a
  lock is held;
- trait-object and generic dispatch, functions passed by name, and calls of one
  of several functions with the same name, unless the source states the type or
  `--include-ambiguous` is given;
- a typed method call when one file has several functions of that name: the graph
  then keeps an edge to one of them only;
- languages other than Rust.
