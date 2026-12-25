# `eg query call-habits`

List the functions that skip a call their peers always make. When nine of the
ten functions that call `open_store` also call `check_store`, this lane names
the tenth.

Nobody has to write the rule down. The call graph already states it, and the
lane reads it from there ("bugs as deviant behavior", Engler et al., SOSP 2001).

```bash
eg scan . --out graph.jsonl
eg query call-habits --graph graph.jsonl --format text
eg query call-habits --graph graph.jsonl --under src/cli
eg query call-habits --graph graph.jsonl --min-support 8 --min-confidence 90
eg query call-habits --data-dir .egregore --repo my-repo
```

```text
eg query call-habits (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX>] [--min-support N] [--min-confidence PERCENT]
    [--limit N] [--format json|text]
```

## Why

Tests and types check what someone thought of. A missing validation, a missing
unlock or a query that forgot the shared filter is what nobody thought of, and
the other callers are the only place the rule is written.

- **Did I forget something?** After adding a function, ask with
  `--under <its file>`. The rows show which peers to compare it with.
- **Which convention is slipping?** The whole answer, strongest habit first.

## What a habit is

A habit is a pair: an **anchor** and a **companion**. Of the production
functions that call the anchor,

- at least `--min-support` (default 5, 2..=100000) also call the companion, and
- they are at least `--min-confidence` percent (default 80, 50..=99) of all the
  anchor's callers.

An anchor that calls the companion itself makes no habit, because its callers
get the companion either way.

Only proven calls count: `resolved` `CALLS` edges, and same-file ones that carry
no resolution. Test code neither teaches nor breaks a habit.

## What explains a break

A caller of the anchor that does not call the companion breaks the habit. The
break is counted in `explained`, not listed, when the graph shows another way to
the companion. The first that applies counts:

| `explained` | The function |
| --- | --- |
| `delegated` | calls a function that calls the companion |
| `named` | names the companion in its body without a proven call: an ambiguous call, a function passed as a value, a macro argument |
| `covered_by_callers` | is only called by production functions that call the companion themselves |

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.

- `function_count`, `habit_count`, `unbroken_habit_count` (habits that every
  caller keeps): the same with and without `--under`, which narrows the rows and
  `explained` only.
- `explained`, `total_row_count`, `limit`, `truncated`.
- `rows`: one per function and missing companion.

| Row field | Meaning |
| --- | --- |
| `record_id`, `symbol_name`, `repo_relative_path`, `span` | the function that breaks the habit |
| `missing` | the companion it does not call, cited the same way |
| `anchor`, `anchor_edge_record_id` | the function it does call, and the `CALLS` edge |
| `keeper_count`, `caller_count`, `confidence_permille` | how many of the anchor's callers keep the habit |
| `strength_permille` | `(keeper_count + 1) / (caller_count + 2)`, the ranking value |
| `other_habit_count` | weaker habits, with other anchors, that miss the same call |
| `keeper_examples` | up to three functions that keep it, same file first |
| `body_read` | `false` when the graph stores no body, so the `named` check could not read it |

Rows are ordered by strength, then path, position, name and record ID, then the
missing function's name and record ID. Strength is Laplace's rule of succession:
50 of 60 outranks 5 of 6. It is compared exactly in integers. When several
habits miss the same call, the strongest one is shown, and of equals the one
with the smallest anchor record ID.

The answer is byte-identical across runs and independent of record order.

### Tried on this repository

5,756 production functions show 139 habits. 77 have no exception, 45 breaks are
explained and 26 are rows. Running the commands behind them confirmed one defect:
`eg query similar` opens a store without the check that 12 of 14 callers make,
and so reports a missing store as one "ingested without --embed". No other row
was confirmed as a defect. Expect to dismiss most rows, quickly, from the peers
they cite.

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's
`HEAD` state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=1000, `--min-support`, `--min-confidence`), a bad `--repo` |
| 2 | `no_functions`, `scope_not_found` (`--under` matches no production function), `no_habits` (no pair of calls is common enough), `no_broken_habits` (no unexplained break in scope; with `habit_count`, `unbroken_habit_count` and `explained`) |

## Limits

A row is a lead. The difference may be the whole point of the function, and a
function without a row is **not** proven right. The lane does not see:

- calls the resolver could not bind, and calls into dependencies or `std`, so
  "locks but never unlocks" is found only for your own `lock` and `unlock`;
- the order, arguments and conditions of a call: a check made too late, or in
  one branch only, still counts as made;
- work done by a `Drop` implementation or by a macro's expansion;
- a companion more than one call away, below or above, which makes a row that
  the call chain would explain;
- a rule that fewer than `--min-support` functions follow.
