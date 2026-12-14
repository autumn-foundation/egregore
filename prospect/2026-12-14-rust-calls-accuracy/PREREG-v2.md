# ⛏️ Prospect re-charter v2 pre-registration: Rust CALLS accuracy on judged code

> NON-PRODUCTION APPARATUS, never merges. Registered 2026-12-14 after v1 (RESULTS-v1.md) and
> BEFORE any measurement on the v2 corpora below. v1's corpora are re-run only as a labeled
> secondary disclosure, never in the verdict.

## Question, decision, decider: unchanged from PREREG.md

## Numeric lines: unchanged from PREREG.md (copied, not moved)

YES iff pooled `P_res` ≥ 0.95 AND worst-corpus `P_res` ≥ 0.90 AND pooled `R` ≥ 0.60 AND
pooled `P_res` − control pooled precision ≥ 0.05.
NO iff pooled `P_res` < 0.90 OR any corpus `P_res` < 0.80 OR pooled `R` < 0.40 OR pooled
`P_res` ≤ control pooled precision. Else UNDETERMINED.

## What changes: the oracle only judges code the type checker saw

v1 tripped its validity gate on oracle-scope noise (RESULTS-v1.md). v2 definitions:

- **Judged function:** an Egregore function/method/test Symbol whose span contains exactly one
  SCIP *definition* occurrence that (a) names a symbol ending in `().` (a function/method), (b)
  sits at the start of the Symbol's name token, and (c) is defined exactly once in the index
  (rust-analyzer "Duplicate symbol" ids are excluded). Concretely: the innermost Egregore fn
  Symbol containing a unique-symbol `().` definition occurrence is judged and bound to that SCIP
  symbol. Code rust-analyzer did not analyze (non-member dirs, cfg-inactive) has no definition
  occurrence, so it is not judged.
- **Oracle edge:** a SCIP reference occurrence to a symbol ending in `().` that is bound to a
  judged callee, followed (after whitespace) by `(` or `::<`, whose innermost enclosing Egregore
  fn Symbol is judged. Enum-variant / tuple-struct constructions (symbols ending `#`) are outside
  the CALLS contract (PRD 0001) and outside the oracle.
- **Scored Egregore edge:** a Symbol→Symbol `CALLS` edge whose caller and callee are both judged.
  Unscored edges are reported, not counted.
- `P_res`, `R` and the control are computed over scored edges and oracle edges only, exactly as
  in PREREG.md otherwise.

## Validity gate (v2)

A corpus is valid iff ≥ 80% of its Egregore `resolved` Symbol→Symbol edges are scored AND ≥ 80%
of its oracle call occurrences (references to `().` symbols followed by `(`/`::<`) land on
judged caller and callee. More than one invalid corpus → UNDETERMINED.

## Conditions

Same tools and container as PREREG.md (edge `eg` from trunk deb46ea, rust-analyzer 1.95.0).
v2 corpora (cloned, not yet measured):

| Corpus | Commit | .rs lines | Why |
|---|---|---|---|
| rust-lang/regex | fde4946 | 162k | large multi-crate workspace, many same-named methods across crates |
| hyperium/http | e8e7ef1 | 19k | idiomatic library, std-trait heavy |
| tokio-rs/bytes | 67edc2b | 14k | trait-method heavy (`Buf`/`BufMut`) |
| clap-rs/clap | 275db34e | 85k | worst case: derive/macro heavy workspace |

## Time box, budget, containment: unchanged (same session, no spend, no store opened)
