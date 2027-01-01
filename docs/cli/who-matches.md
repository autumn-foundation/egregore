# `eg query who-matches`

What happens to the code when an enum gets one more variant? This lane lists
every place that tells the enum's values apart, and says for each whether the
compiler will point at it or the new variant slips through.

```bash
eg scan . --out graph.jsonl
eg query who-matches ir::NodeKind --graph graph.jsonl --format text
eg query who-matches NodeKind --graph graph.jsonl --names SpanSignature --format text
eg query who-matches Event --graph graph.jsonl --outcome absorbed --under src/serve
```

```text
eg query who-matches <ENUM> (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX>] [--outcome OUTCOME[,OUTCOME...]] [--names <VARIANT>]
    [--include-tests] [--limit N] [--format json|text]
```

`<ENUM>` is a qualified name (`ir::NodeKind`), the end of one (`NodeKind`), or a
record ID.

## Why

Add a variant, follow the compiler errors, done: that is only half of the work.
rustc stops at each `match` that has no catch-all arm. It says nothing about
`_ => {}`, `matches!(kind, A | B)` or `kind == A`. Those places decided about
every variant of their day, and nobody asks them again.

- **What will the compiler not tell me?** The first rows of the answer:
  `absorbed`, the ones that name nearly every variant on top.
- **I add a variant like `SpanSignature`: where do I have to look?**
  `--names SpanSignature` keeps the places that name it.
- **How many places break?** `--outcome stops_compiling`.

It is the enum side of [`who-constructs`](who-constructs.md), which says what
breaks when a struct gets one more field.

## Rows

A row is one place.

| `outcome`, in answer order | What a new variant does there |
| --- | --- |
| `absorbed` | a catch-all arm (`_`, a name) takes it and carries on |
| `unclear` | it depends on more than the variant: only arms that also look at another part of the value could take it, as `(_, None)`, or such an arm, or one with an `if`, ends differently than the catch-all behind it |
| `returns_error` | a catch-all arm ends in `Err(..)` or `bail!` |
| `panics` | a catch-all arm ends in `panic!`, `unreachable!`, `todo!` or `unimplemented!` |
| `unmatched` | `if let`, `while let`, `let .. else`, `matches!`, `==` or `!=` treats it as none of the variants it names |
| `stops_compiling` | no arm takes it: rustc reports E0004, or E0005 for a plain `let` |

- `form`: `match`, `matches_macro`, `if_let`, `while_let`, `let_else`, `let` or
  `comparison`.
- `position`: where in the value the enum sits, when it is not the value itself.
  `Some.0` is the value in `Some(..)`, `1` the second part of a tuple, `Node.kind`
  a field. A `match` that names variants at two positions gives two rows.
- `named_variants`: the variants that the place names there, with or without an
  `if` guard. `unnamed_variants`: all others. They go today where a new one would
  go, so a short list next to `absorbed` is worth a look.
- The record ID, name, file and span of the function, `const` or `static`, and
  `site_ordinal`, the number of the place in it. A place has no line of its own:
  the graph stores a body without its line breaks, so `site_span_absent_reason`
  is always `stored_body_has_no_line_numbers`.

## How a place is read

The patterns are compared as rustc compares them. A guarded arm does not count as
a catch-all, but it makes the place `unclear` when it could take the new variant and
ends differently. `Some(_)` takes a new variant in `Some(..)`; `None` does not. A
`match` inside the input of another macro, such as `json!`, is read as well.

A capitalised name alone, as `Rest => ..`, takes nothing new when it is a constant or
an import that the graph shows. Otherwise it may be a catch-all, and the place is
`unclear`.

A lowercase name alone, as `rest => ..`, is a binding and so a catch-all, unless a
`const` of that name is in scope: declared in the same module or in a block around
the place, or brought in by a `use`, a rename, a glob or a re-export. A constant of
that name elsewhere, an associated constant, and an imported function or module
change nothing.

The nearest value of the name decides, as in rustc. A function that the module
declares or imports by name hides a constant behind a glob of that module, and the
name is a binding. A module or a type of that name hides nothing.
A module that a `use` names, as in `use actual as alias; use alias::*;`, is followed to
the module it stands for, also through re-exports and into another package of the
repository. The nearest name decides here too: an alias in a block hides a module of
that name outside it.
When the graph cannot show whether an imported name is a value, as with one from
another repository, and a constant of that name stands further away, the place is
`unclear`.

A path is followed through `use` declarations, renames, `use Enum::*`, `Self` and
re-exports, of the enum or of one variant, to the enum it means. When the repository has several types of that
name and the source does not say which one is meant, the place is counted in
`unproven_site_count` and gives no row.

## Checked against the compiler

Every enum in `src/` of this repository, 525 of them, got one more variant in a
scratch copy, and `cargo check` listed what broke:

- rustc reported 1,000 places. 985 of them have a `stops_compiling` row, and no
  row was wrong.
- The other 15: seven have an `unclear` row, matches on tuples where the other
  parts decide. Five are in the arms of a `macro_rules!`. Two are in files that
  the scan had left out, because git did not track them yet. One is in a function
  whose stored body does not parse, because a masked secret took code with it.

clippy's `wildcard_enum_match_arm` checks the silent half. It names the variants
that each `_` stands for. For 123 of its 146 reports on an enum of this repository
that the graph has, a row has exactly the same `unnamed_variants`. For 21 more the
row leaves out a variant that is named, but only with an `if` guard. Two are in a
function whose stored body does not parse.

For `ir::NodeKind`, with 70 variants, the compiler finds 11 places in production
code. 529 more take a new variant without a word.

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.

- `target`: the enum with its `variants`, in declaration order.
- `outcome_counts`, `total_row_count`: over all places that the filters keep,
  before `--limit`.
- `coverage.test_site_count`: places in test code, left out unless
  `--include-tests`.
- `coverage.unread_site_count`: macro input and slice patterns that mention the
  enum and were not read.
- `coverage.unreadable_item_count`: functions that mention it and whose stored
  body does not parse, mostly because a masked secret took code with it.
- `coverage.unproven_site_count`: above.

Rows are ordered by outcome, number of `unnamed_variants`, file, position, name
and record ID. The answer is byte-identical across runs and independent of record
order.

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's
`HEAD` state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=5000), `ambiguous_symbol` (with `candidates`), `not_an_enum`, `unknown_variant` (`--names`; `known_variants` lists them), a bad `--repo` |
| 2 | `no_match` (no such enum), `no_variants` (its stored declaration lists none), `scope_not_found` (`--under` matches nothing), `no_match_sites` (with `coverage`) |

## Limits

A row is a lead. Most catch-all arms are meant: "everything else is not my
business" is often the right answer for a new variant too. Only rustc proves that
a `match` stops compiling.

A missing row is no proof that nothing changes. The lane does not see:

- an enum that a macro declares: the graph has no record of it, so the answer is
  `no_match`;
- places that a macro generates, and the arms of a `macro_rules!`;
- a type alias of the enum (`type K = Kind; K::A`);
- a lowercase constant that a macro declares, or that comes from another repository:
  its name in a pattern is read as a catch-all;
- a `mod` in the body of a function, as a name that hides a module outside it;
- a function in an `extern` block: the graph has no record of it, so it does not hide a
  constant behind a glob;
- function and closure parameters and `for` patterns that take the enum apart;
- derived code, `as` casts, `#[serde]` names and strings that spell a variant;
- a `HashMap` or an array with an entry for each variant;
- other repositories. In another crate a `#[non_exhaustive]` enum always needs a
  catch-all arm;
- languages other than Rust.
