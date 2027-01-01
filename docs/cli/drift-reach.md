# eg query drift-reach

Rank **semantically drifted symbols by how many callers their drift can
reach**, and name the nearest callers to re-test first. The lane joins two
answers Egregore already gives but never put side by side:

- `eg query drift` ([query.md](query.md#eg-query-drift)) ranks the
  changes of a symbol: "which symbols changed *meaning* the most
  between two commits?"
- `eg query transitive-callers` ([transitive-callers.md](transitive-callers.md),
  issue #139) walks a symbol's inbound `CALLS`/`REFERENCES` closure.

A large drift on a leaf nobody calls is a curiosity; a moderate drift on a
helper forty functions depend on is where a silent behavior change travels
furthest. `drift-reach` puts the two together:

```text
reach_weight(symbol) = max_drift_score(symbol) × transitive_caller_count(symbol)
```

> **Rows are re-test prioritization leads, never proof of breakage.** A drift
> score is an embedding-distance measurement between two versions of a symbol,
> never proof its behavior changed, and a caller is a call path that exists in
> the graph, never proof that caller breaks. Absence of drift or of callers is
> not proof of safety.

The drifts of a store come from its vectors ([`eg embed`](embed.md)) through the temporal vector
index of AletheiaDB. A graph file has them only from an external producer, in the
[semantic drift schema](../schema/semantic-drift.md).

## Synopsis

```text
eg query drift-reach --graph <PATH>   [--repo <SELECTOR>] [--threshold D] [--max-depth N] [--limit N] [--callers-per-row N] [--at-head | --all-history] [--format json|text]
eg query drift-reach --data-dir <DIR> [--repo <SELECTOR>] [--threshold D] [--max-depth N] [--limit N] [--callers-per-row N] [--at-head | --all-history] [--format json|text]
```

| Flag | Default | Meaning |
|---|---|---|
| `--max-depth` | 5 | Hop bound for each caller walk (`>= 1`), the same bound `transitive-callers` uses. Callers beyond it are counted under `callers_beyond_max_depth`, never walked. |
| `--threshold` | 0.20 for a store | How far a change must move the vector of a symbol, as in [`eg query drift`](query.md#eg-query-drift). |
| `--limit` | 20 | Ranked rows returned (`1..=500`); `truncated` says whether it cut. |
| `--callers-per-row` | 5 | Nearest callers listed under `retest_first` (`0..=50`). Bounds the listing, never the count. |
| `--repo` | — | Keep only drift records attributed to one repository. A drift whose target is absent cannot be attributed and is left out of a scoped answer. |
| `--at-head` / `--all-history` | HEAD-anchored | Corpus for the **caller walk** ([corpus-modes.md](corpus-modes.md)). Mutually exclusive (exit 1 `unsupported_combination`). |

## Two corpora, on purpose

Drift records anchor to a **past** `(before, after)` commit pair, so they are
read from the whole store (the history-inclusive view over `--data-dir`). The
**caller walk** follows the issue #427 contract: over a `scan-history` store it
is HEAD-anchored by default, so `transitive_caller_count` counts callers that
exist *now* — the ones you can actually re-test. The walk reads only each ID's
HEAD-stamped version, so a symbol's name and span are its HEAD values, never a
superseded commit's. `--all-history` walks the
union of every commit snapshot instead. The envelope discloses the walk corpus
via `corpus_mode` / `corpus_mode_source` / `corpus_disclaimer`.

## Invariants

These are pinned by `tests/integration/drift_reach.rs`:

- **I1 live targets only.** Every ranked row's target is live in the walk
  corpus. A drift whose target is not is listed under `absent_targets` — never
  ranked with a fabricated zero reach.
- **I2 partition.** Every distinct live drift record lands in exactly one
  place: a row's `drift_record_ids`, an `absent_targets` entry, or
  `invalid_scores_skipped` (non-finite or negative score). Their sizes sum to
  `total_drift_records`.
- **I3 total order.** `reach_weight` descending, then
  `transitive_caller_count` descending, then `max_drift_score` descending, then
  `target_record_id` ascending (`f64::total_cmp`). Only finite, non-negative
  scores are admitted, so every weight is finite and `>= 0`.
- **I4 resolution tally.** `callers_by_path_resolution`
  (`resolved`/`ambiguous`/`unresolved`/`unlabeled`) counts each caller under
  the weakest call resolution on its shortest path (issues #152/#134) and sums
  to `transitive_caller_count`, so ambiguous leads are visible, not blended in.
- **I5 retest leads.** `retest_first` is a prefix of the `transitive-callers`
  row order — `(hop, record_id)` — never a re-ranking.

Tombstoned drift records are ignored (shared latest-write-wins liveness gate).
A drift record repeated across temporal versions counts once, at its maximum
score. A symbol targeted by several drift records is one row; its
`drift_record_ids` order by score descending, then ID.

## Output (JSON)

One line:

```json
{"ok":true,"corpus_mode":"head_anchored","corpus_mode_source":"default","corpus_disclaimer":"…",
 "max_depth":5,"callers_per_row":5,"total_drift_records":6,"total_drifted_symbols":3,"truncated":false,
 "rows":[{"rank":1,"target_record_id":"codegraph:v11:…","kind":"Symbol","name":"hot",
          "repo_relative_path":"src/lib.rs","span":{…},"repository_id":"codegraph:v11:…",
          "max_drift_score":0.4,"drift_count":2,"drift_record_ids":["…","…"],
          "direct_caller_count":2,"transitive_caller_count":3,"callers_beyond_max_depth":0,
          "reach_weight":1.2,
          "callers_by_path_resolution":{"resolved":2,"ambiguous":1,"unresolved":0,"unlabeled":0},
          "retest_first":[{"record_id":"…","kind":"Symbol","name":"a","repo_relative_path":"src/lib.rs",
                           "span":{…},"hop":1,"path_resolution":"resolved"}]}],
 "absent_targets":[{"target_record_id":"…","drift_record_ids":["…"]}],
 "invalid_scores_skipped":["…"],"diagnostics":[],"disclaimer":"…"}
```

`diagnostics` carries `no_live_drift_targets` when drift records exist but none
of their targets is live in the walk corpus (exit 0, empty `rows`).

`--format text` prints one line per row (`#rank name weight score reach direct
beyond_depth [resolution tally] @ path (record id)`), indented `retest` lines,
then `absent target` lines. Store-read names and paths are control-sanitized.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Answer (including the `no_live_drift_targets` empty answer). |
| 1 | `invalid_max_depth`, `invalid_limit`, `invalid_callers_per_row`, or `unsupported_combination` (`--at-head` with `--all-history`). |
| 2 | `no_vectors`: the store has no vectors, or not all of them yet, and `eg embed` makes them. `no_drift`: no change in scope moved a vector that far, or the graph file has no live `SemanticDrift` record. |

Errors print `{"ok":false,"error":{"code":…}}` on stdout.

## Determinism and safety

Pure read-time join: mints no edge, adds no node kind, edge label, trust class,
or schema version. Strictly read-only (`--data-dir` reads a throwaway copy),
no network, no wall clock. Output is byte-identical across runs, across record
order, and across `--graph` vs `--data-dir` for the same records.

## Limits

- One caller walk per distinct drifted target, over one shared index of the calls. 58 targets over
  this repository took 20 s with the load.
- `--repo` scopes drift records, not callers: a cross-repository call edge in a
  shared store still counts toward reach.
- No `--at`/`--as-of` in this slice.
