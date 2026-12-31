# `eg query async-blocking`

List the calls in async Rust code that block the thread they run on: a
synchronous sleep, a wait for a child process, a socket, a file or a nested
`block_on`. The call graph finds them also when they are several synchronous
calls below the async function.

```bash
eg scan . --out graph.jsonl
eg query async-blocking --graph graph.jsonl --format text
eg query async-blocking --graph graph.jsonl --kind sleep,process,network
eg query async-blocking --graph graph.jsonl --entry store::load --format text
eg query async-blocking --graph graph.jsonl --also network=postgres::Client
eg query async-blocking --data-dir .egregore --repo my-repo --under src/api
```

```text
eg query async-blocking (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX> | --entry <NAME|RECORD_ID>] [--kind KIND[,KIND...]]
    [--also KIND=PATH]... [--max-depth N] [--include-ambiguous]
    [--include-tests] [--limit N] [--format json|text]
```

## Why

An async runtime polls many tasks on a few threads. A task that waits the
synchronous way holds its thread, and every other task on it waits too. The
compiler accepts this. A lint sees at most the line itself, and the line is
often not in the async function: `get(key).await` calls `load`, which calls
`read_page`, which reads a file, and `load` is fine everywhere else.

`eg serve` had this bug. Its tools are synchronous and waited for another process, and
they ran on async worker threads. A few slow calls stopped every worker, and the
server then answered nothing, not even `/health`. Over the code from before the
fix, `--entry mcp::EgregoreMcpServer::browse_nodes --include-ambiguous` gives the
chain down to `TcpStream::connect_timeout`.

- **Which async functions stop their thread, and through what?** The default.
- **Can async code call this function?** `--entry <name>` reads one synchronous
  function as if it ran on a worker thread. Ask before you call it, or when a
  framework calls it for you (the tools of `rmcp`, `Service::call` of `tower`).

## Rows

A row is one call in async code: the one to move into `spawn_blocking`, or to
replace with its async twin.

- `operation`: the callee as written in the async code; `site_count` says how
  often it is written that way there.
- `context`: the async code that makes the call. `async_fn`, `async_block`,
  `async_closure`, `poll_fn` (a hand-written `poll..` that takes a `Context`),
  or `entry` for a synchronous `--entry` function.
- `kind` and `api`: the worst API that the call reaches, the nearest of its
  kind. `reached_kinds` names every kind it reaches.
- `hop` and `witness`: the shortest chain of functions to `api`. At `hop` 0 the
  async code calls the API itself.

| `kind`, worst first | The thread waits for |
| --- | --- |
| `block_on` | another future: `.block_on(..)`, `futures::executor::block_on`. Tokio panics here |
| `sleep` | time: `std::thread::sleep`, `park` |
| `process` | a child process: `output()`, `status()` or `wait()` on a `std` `Command` or its child |
| `network` | a socket or a name lookup: `TcpStream::connect`, `to_socket_addrs()`, `reqwest::blocking`, `call()` or `send..()` on a request that `ureq::get`, `post`, ... built |
| `fs_write` | a change to the file system: `std::fs::write`, `create_dir_all`, `OpenOptions..open` |
| `fs_read` | a read from it: `std::fs::read`, `metadata`, `File::open` |

`--also KIND=PATH` adds every function at or below a path, for a blocking client
that is not in this list.

The walk stops at async functions. What they do wrong is a row of their own, so
one blocking call is not repeated for everything that awaits it.

## Which thread a call runs on

Each stored body is parsed. A call runs on an async worker when it is in async
code, except in a closure:

| The closure is handed to | Its calls |
| --- | --- |
| `spawn_blocking`, `block_in_place`, `thread::spawn`, a `Builder`'s or scope's `spawn`, `asyncify`, `unblock` | run where blocking is fine: counted in `offloaded_call_count` |
| a method that calls it at once (`map`, `for_each`, `unwrap_or_else`, `get_or_init`, ...) | run where the method is called |
| a lazy iterator (`map`, `filter`, `flat_map`, ...) bound to a variable | run where the variable is used, see below |
| a function of the repository | run where its body calls that parameter, or hands it on: on its caller's thread, or in one of the offloading calls above. Each closure of a call has its own answer. One that the body never names does not run, and is not counted |
| anything else, or a variable | are not known: counted in `unjudged_call_count` |

`AssertUnwindSafe(..)` only wraps a closure: the call around it decides, as in
`catch_unwind(AssertUnwindSafe(|| ..))`. With no call around it, the closure
counts as a variable. A closure called on the spot, `(|| ..)()`, runs there.

An iterator calls its closures when its items are pulled. The calls in
`let reads = paths.into_iter().map(|p| fs::read(p));` run where `reads` is used,
so `spawn_blocking(move || reads.count())` moves them off the worker. The lane
follows the variable through further `let` bindings. When any use is on the
worker, the row stays. `Option` and `Result` have a `map` too, which runs at once,
so this needs a method that only iterators have (`iter`, `rev`, `count`, ...), in
the chain or on the variable. A `for` loop takes an `Option` too, so it is no proof.
A variable that is never used runs
nothing. An iterator that is put into a struct, given to a function or returned
counts as used at that place.

An `async` block is async code wherever it is written, except one that is handed
to `block_on` on a thread that may block.

## What counts as proven

An API is known by its full path or through the file's imports, as in
[`eg query effects`](effects.md). A name that no import explains, or that the
function may shadow, is counted in `unproven_call_count`. `Command::new`,
`OpenOptions::new`, `DirBuilder::new` and `ureq::get` do nothing by themselves.
The row is the call that waits, opens or sends, on the same chain, on a variable, on a parameter
of that type or on what a function of the repository returns.

The graph keeps one edge per callee, not per call. When a function writes calls
of one name in several ways (`a.save()` and `b.save()`) on different threads, the
graph does not say which of them the edge is. That is counted in
`unproven_call_count` too, never guessed. Calls whose full path or import proves
that they are the callee are placed one by one. A path from the crate or the
module down (`crate::load`, `self::load`, `store::load`) that names one function in
full is a call of that function, not of another whose name ends the same way
(`inner::load`). An edge whose call is not found
in the body, for example because it is in an unread macro, is counted there as
well.

### Checked against public crates

- `tokio` 1.52.3 sends every file operation of its 505 functions with async code
  through `asyncify`. The lane lists none of them and counts 21 as offloaded.
- `hf-hub` 1.0.0: 35 rows in 21 of 127 functions. Each names a call that is in the
  source as often as `site_count` says, outside `spawn_blocking`.
- `hyper-util` 0.1.20: both rows are real. With `local_dns`, the async `execute` of
  the SOCKS4 and SOCKS5 connectors looks the host up with the synchronous
  `to_socket_addrs()`.

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.

- `kind_counts`, `function_count`, `total_row_count`: before `--limit`.
- `async_function_count`: functions in scope that hold async code.
- `offloaded_call_count`, `unjudged_call_count`, `unproven_call_count`: above.
- `unread_macro_count`: macros in async code whose calls are not read, because a
  closure or an `async` block among them, as `select!` often has, hides where
  they run. `stringify!` and `quote!` run nothing. The calls of every other
  macro are taken to run where the macro is.
- `depth_capped_call_count`: calls whose walk stopped at `--max-depth` and had
  found nothing. `test_row_count`: rows in test code, left out unless
  `--include-tests`.
- `unreadable_function_count`: functions in scope whose stored body does not
  parse on its own, for example because a redaction marker cuts a name.
- `rows`: as above, with `path_resolution`, `call_edge_record_id` (the edge to
  the first function of `witness`; absent at hop 0) and the function
  (`record_id`, `symbol_name`, `role`, `repo_relative_path`, `span`).

A row cites the function's span, not the line of the call: the graph stores a
function's body without its line breaks, so `site_span_absent_reason` is always
`stored_body_has_no_line_numbers`.

Rows are ordered by kind, hop, path, position, name, context, operation, record
ID and edge ID. The answer is byte-identical across runs and independent of
record order.

`--max-depth` (default 12, max 32) bounds the walk; 0 keeps the APIs that async
code calls itself. The walk follows resolved calls only, unless
`--include-ambiguous`. `--entry` reads that function alone, test code included.

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's
`HEAD` state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=5000, `--max-depth` 0..=32), `invalid_also`, `ambiguous_symbol` (with `candidates`; pass one as `--entry`), a bad `--repo` |
| 2 | `no_rust_functions`, `scope_not_found` (`--under` matches no function), `no_match` (`--entry` names none; close names are suggested), `no_async_code`, `no_blocking_calls` (with every count above as `coverage`) |

## Limits

A row is a lead. The source does not say how long a call blocks: one small file
read at startup is harmless, the same read for each request may not be. The lane
does not know that a function runs only on another platform (`#[cfg(windows)]`)
or only once.

A function without a row is **not** proven free of blocking calls. The lane does
not see:

- locks, channels, `thread.join()` and long computations;
- methods on a value that already exists (`file.read_to_end(..)`,
  `path.exists()`): the graph has no receiver types;
- synchronous functions that a framework calls from async code. The tools of
  `eg serve` were such functions, so the default answer would not have shown
  them. `--entry` does;
- a method call whose receiver type the graph could not prove, unless
  `--include-ambiguous`;
- calls in a macro that also holds a closure or an `async` block, methods of a
  `Command` in a macro, and functions passed by name (`map(load)`);
- trait-object and generic dispatch, and dependencies without `--also`;
- a closure that a function of the repository leaves out only under some `#[cfg]`;
- languages other than Rust.
