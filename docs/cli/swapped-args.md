# `eg query swapped-args`

Which calls pass two arguments in each other's place? `copy(dst, src)` for
`fn copy(src: &Path, dst: &Path)` compiles, because both have one type. Only the
names give it away, so this lane compares them at every call the graph can bind.

```bash
eg scan . --out graph.jsonl
eg query swapped-args --graph graph.jsonl --format text
eg query swapped-args --graph graph.jsonl --callee fs::copy --include-tests --format text
eg query swapped-args --data-dir .egregore --repo my-repo --under src/engine
```

```text
eg query swapped-args (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--callee <FUNCTION>] [--under <PREFIX>] [--include-explained]
    [--include-ambiguous] [--include-tests] [--limit N] [--format json|text]
```

## Why

- **Is any call the wrong way round?** Without `--callee`, the answer is the list
  of suspects over all functions. It is short.
- **I changed the order of two parameters. Which calls did I miss?** rustc reports
  none of them when the two have one type. `--callee <FUNCTION>` lists every call
  with a verdict; those that nobody touched are now `swapped`.
- **Can the arguments of this function be mixed up at all?** If no two parameters
  have one type, `--callee` answers `no_swappable_parameters`.

The idea of reading argument names against parameter names is from "Detecting
argument selection defects" (Rice et al., OOPSLA 2017).

## How a call is judged

An argument goes by the name next to the call: `path` for `path`, `&self.path`,
`entry.path()`, `path.clone()`, `path as u32` and `Some(path)`. A literal, an index
or a sum has no name. A name is a set of words, `src_path` is `src` and `path`, and
two names fit as well as the share of their words that they have in common.

| `verdict` | When |
| --- | --- |
| `swapped` | for two parameters of one type, each argument fits the other's parameter better than its own |
| `unclear` | the names say nothing, or only one of the two points the other way |
| `in_order` | no argument fits another's parameter better, and for every two parameters at least one fits its own better |

Types are compared as written, without lifetimes: `&'a str` and `&'b str` are one
type, `&str` and `&String` are not.

`strength` says how well the names of a swap fit: `exact`, `partial`, or `letters`
when they share nothing but single letters. `n, m` for `m, n` is often meant.

Some swaps are explained by the code itself. They are counted in
`coverage.explained_swap_count` and listed with `--include-explained`. With
`--callee` they are always listed.

| `explained_by` | When |
| --- | --- |
| `both_orders` | the same function also calls the same callee the other way round, as in `subset(a, b) \|\| subset(b, a)` |
| `reversing_closure` | the closure around the call takes the two in the other order, as in `sort_by(\|a, b\| compare(b, a))` |
| `named_reversal` | the function that calls or is called has a word such as `reverse`, `swap`, `inverse`, `transpose` or `symmetry` in its name |

## How a call is bound

The `CALLS` edges of the graph say which function a call goes to, and where the call
is. When the graph has as many places for a name as the body has calls, they pair up
in source order, and the row has a `call_span`. Otherwise one of the calls goes to
something that the graph does not know. Then a call is bound when the name has one
function and all its calls are written alike, or when its path names the type or the
module, as `fs::copy(..)`; the row says
`call_span_absent_reason: graph_has_no_place_for_this_call`. A name that the calling
function may declare itself, as in `let copy = |a, b| ..`, is not bound this way. A call
that neither rule binds is counted in `coverage.unproven_call_count`. So is a call of a
function whose stored signature is missing or does not parse, when the same function
also calls one of that name that can be judged.

A method on a value of unknown type is linked to every method of that name. Such
calls are counted in `coverage.ambiguous_call_count`. `--include-ambiguous` reads the
ones whose candidates all take the same parameters; their rows say
`resolution: ambiguous`. When the signature of one candidate cannot be read, the call
is counted in `coverage.unproven_call_count`.

## Checked with planted swaps

In a scratch copy of this repository, a script exchanged two arguments of one type in
600 calls, each in another function.

- rustc rejected 20 of the 600, for lifetimes. The others compile.
- In 270 of the 600 the names tell. The lane found all 270.
- In the other 330 at least one argument has no name that points anywhere, such as
  `None` or `format!(..)`. The lane cannot see those.

On the code as it is, the lane has no row for this repository: 12,677 calls judged,
8 swaps explained by the code. Over 109 published crates it judged
26,179 calls and lists 17, five of them only by letters. One is a plain bug: a benchmark in
`xet-core-structures` 1.8.1 hands `args.contiguity` over as `file_contiguity` and the
other way round, so each of the two options sets the other. In
`candle-transformers` 0.11.1 the calls are right and the parameters of
`QMatMul::new` have each other's name.

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.

- `verdict_counts`, `total_row_count`: over all rows, before `--limit`.
- Row: `verdict`, `strength`, `explained_by`; `arguments`, each with `position` (from
  0, `self` not counted), `parameter` and `argument`; `parameter_type`; the `callee`
  with record ID, file and span; `call_edge_record_id`, `resolution`, `call_span`,
  `call_ordinal`; and the record ID, name, file and span of the function that calls.
  A call with several swapped pairs gives one row, for the strongest pair.
- `coverage`: `judged_call_count`, `unclear_call_count`, `explained_swap_count`,
  `test_row_count` (listed with `--include-tests`), `unproven_call_count`,
  `ambiguous_call_count`, `unreadable_function_count`.

Rows are ordered by verdict, unexplained first, strength, file, position, name, record
ID and place in the function. The answer is byte-identical across runs and
independent of record order.

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's `HEAD`
state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=5000), `ambiguous_symbol` (with `candidates`), a bad `--repo` |
| 2 | `no_swapped_arguments` and `no_calls` (both with `coverage`), `no_swappable_parameters`, `no_match` (no such function), `scope_not_found` (`--under` matches nothing), `no_rust_functions` |

## Limits

A row is a lead. The call may be right and the names wrong, or both right: a caller may
use the same word for another thing.

A missing row is no proof that a call is right. The lane does not see:

- arguments without a telling name;
- parameters whose types are written differently but accept the same value, such as
  `&Path` and `impl AsRef<Path>`;
- calls of functions in other repositories, of closures and function pointers, and of
  tuple structs;
- calls of a function that was imported under another name;
- calls in the input of a macro that is not known to take expressions, such as
  `json!`;
- fields in a struct literal;
- languages other than Rust.
