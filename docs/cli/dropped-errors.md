# `eg query dropped-errors`

List the places where a Rust function throws an error away, when the failed
call was writing a file, starting a process, opening a socket or reading a file.
The call graph says so even when that happens several calls down.

```bash
eg scan . --out graph.jsonl
eg query dropped-errors --graph graph.jsonl --format text
eg query dropped-errors --graph graph.jsonl --effect fs_write,process
eg query dropped-errors --graph graph.jsonl --from cli::export::run --format text
eg query dropped-errors --data-dir .egregore --repo my-repo --under src/daemon
```

```text
eg query dropped-errors (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX>] [--effect EFFECT[,EFFECT...]] [--loss silent|replaced]
    [--from <NAME|RECORD_ID>] [--max-depth N] [--include-ambiguous]
    [--include-tests] [--limit N] [--format json|text]
```

## Why

`text.parse().ok()` and `save(&state).ok()` look alike. The first drops nothing
worth knowing. If `save` writes a file three calls down, the second loses data
and says nothing. Clippy's `let_underscore_must_use` and `unused_result_ok` flag
both alike, because neither can see what the call does. This lane joins the
dropped error with [`eg query effects`](effects.md) over the call graph, lists
the calls that touch the outside world, and counts the rest.

- **Which failed writes does nobody hear of?** `--effect fs_write`.
- **This command said it worked and did nothing. What could it have
  swallowed?** `--from <name>` keeps the functions it reaches, each with the
  call chain.

## Losses

| `loss` | Meaning |
| --- | --- |
| `silent` | Nothing is left of the failure: the function goes on as if the call had worked |
| `replaced` | The failure became an ordinary value (`None`, `0`, `""`, a constant) that a success could give too |

`dropped_by` names the shape:

| `dropped_by` | Code | `loss` |
| --- | --- | --- |
| `let_underscore` | `let _ = save();` | `silent` |
| `ok_ignored` | `save().ok();`, `let _ = save().ok();` | `silent` |
| `items_skipped` | `read_dir(p)?.flatten()`, `.filter_map(Result::ok)` | `silent` |
| `ok_to_none` | `load().ok()` | `replaced` |
| `fallback_value` | `unwrap_or(0)`, `unwrap_or_default()`, `map_or(..)`, `unwrap_or_else(\|_\| ..)` | `replaced` |
| `if_let_ok` | `if let Ok(x) = load() { .. }`, also in a `&&` chain | either |
| `let_ok_else` | `let Ok(x) = load() else { .. };` | either |
| `err_arm` | `match load() { Ok(x) => .., Err(_) => .. }`, or `_` as the arm | either |

In the last three, the failure path decides: `{}`, `return;` and `continue` are
`silent`, and `None` or `return 0` is `replaced`.

A failure path that may tell somebody is no row. It is counted in
`unjudged_count` when it holds a macro (`eprintln!`), a call with arguments,
several statements, or a named state (`Read::Unreadable`). The same holds for
`if let Ok(x) = f() { return x; }`, whose failure path is the code below it, and
for `.ok().ok_or(..)`.

An error can also be told on its way to the drop. `.inspect_err(..)` always
counts as that. `.map_err(..)` and `.with_context(..)` do unless their closure
only builds a value: a constructor or conversion (`Failure::Io(e)`,
`Error::from`), `format!`, or a part of the error (`e.kind()`). What handles the
`None` after `.ok()` is read like any other failure path.

## Effects

`effect` is the worst thing the operation can reach, in answer order:

| `effect` | The operation |
| --- | --- |
| `fs_write` | creates or changes a file or directory, or opens one with `OpenOptions` |
| `process` | starts a child process |
| `network` | opens or listens on a socket |
| `fs_read` | reads a file, a directory or its metadata |
| `fs_remove` | removes one; most often best-effort cleanup, so it comes last |

`operation` is the callee as written. It is one of:

- a cataloged API (`fs::write`), or a method on what one returns in the same
  expression (`Command::new(..).output`, `File::create(..).write_all`): `hop` 0;
- a function of the repository from which resolved `CALLS` lead to such an API:
  `hop` counts the calls, `witness` is the shortest chain, and `api` its end.

`.await` and adapters such as `map_err` and `context` are read through. An unset
environment variable is an answer, not a failure, so `env` is no effect here.

## What counts as proven

`Ok(..)`, `.ok()` and `|_|` in `unwrap_or_else` fit a `Result` only. `let _ =`,
`unwrap_or(..)`, `unwrap_or_default()` and `map_or(..)` fit other types too, so
there the API or the return type in the callee's signature must say `Result`.

A call that gives a future needs its own `.await` as well. `let _ = save(p);` on
an `async fn` drops the future: the write never ran, so there is no error to
lose, and the statement is neither a row nor counted. A repository function
counts as one by its stored signature (`async fn`), and a `tokio::` or
`async_std::` API by what it is: `Command::spawn` and `UnixListener::bind` of
tokio, for example, run at once and need no `.await`. Clippy's
`let_underscore_future` finds the dropped futures themselves.

The graph keeps one edge per callee, not per call. So when a function writes
calls of one name in several ways (`a::save()` and `b::save()`, or `x.save()` and
`y.save()`), an edge to one `save` proves nothing about the others. Such a call is
followed only when its written path (`store::save`, `A::save`) names the callee.

### Checked against the compiler's types

On this repository, Clippy's `let_underscore_must_use`, which has real types,
flags 319 places in the library. 253 of them are `write!` and `writeln!`. The
lane lists 31 of the other 66, and no place that Clippy does not flag.
Most of the rest are methods on a value that already exists (`child.kill()`,
`file.unlock()`, `thread.join()`), which the lane does not see.

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.

- `effect_counts`, `loss_counts`, `total_row_count`: rows before `--limit`.
- `no_known_effect_count`: dropped errors whose operation shows no such effect.
  It has none, or the graph does not know its target.
- `unjudged_count`, `test_drop_count` (left out unless `--include-tests`),
  `unreadable_function_count` (the stored body does not parse on its own, for
  example because a redaction marker cuts a name).
- `rows`: `effect`, `loss`, `dropped_by`, `operation`, `call_edge_record_id`,
  `api`, `effect_edge_record_id`, `hop`, `path_resolution`, `witness`, the
  function (`record_id`, `symbol_name`, `role`, `repo_relative_path`, `span`),
  `site_ordinal` and, with `--from`, `reach`.

A row cites the function's span, not the line of the call: the graph stores a
function's body without its line breaks, so `site_span_absent_reason` is always
`stored_body_has_no_line_numbers`. `site_ordinal` counts the function's dropped
errors from 0, those without a known effect included.

Rows are ordered by effect, loss (`silent` first), hop, path, position, name,
record ID and ordinal. The answer is byte-identical across runs and independent
of record order.

`--max-depth` (default 12, max 32) bounds both the walk from `--from` and the
one from a dropped call to its effect; 0 keeps direct API calls only. Both
follow resolved calls only, unless `--include-ambiguous`. With it, a dropped
call of unproven receiver is read as every method the graph links it to. The row
shows the worst effect among them and says `path_resolution: ambiguous`.

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's
`HEAD` state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=5000, `--max-depth` 0..=32), `ambiguous_symbol` (with `candidates`; pass one as `--from`), a bad `--repo` |
| 2 | `no_rust_functions`, `scope_not_found` (`--under` matches no function), `no_match` (`--from` names none; close names are suggested), `no_dropped_errors` (nothing to list; with every count above and `depth_capped`) |

## Limits

A row is a lead: dropping an error is often right, and a comment that says so is
not in the stored body. A function without a row is **not** proven to handle its
errors. The lane does not see:

- a method on a value that already exists (`child.wait()`, `file.flush()`,
  `path.canonicalize()`): the graph has no receiver types, so such a drop is
  counted at most;
- a `Result` kept in a variable first (`let r = save(); r.ok();`), a named but
  unused error (`Err(e) => {}`), and `while let Ok(..)`;
- `let _ = writeln!(..)` and everything else inside a macro;
- whether the callee hands on the error of the effect it reaches, or fails for
  another reason;
- an operation that never ran because its future was dropped;
- errors that `map_err(|_| ..)` replaces with another error;
- trait-object and generic dispatch, function values and dependencies;
- languages other than Rust.
