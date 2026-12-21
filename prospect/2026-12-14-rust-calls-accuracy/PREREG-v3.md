# ⛏️ Prospect v3 pre-registration: shelf trigger fired, re-run `run_v2.sh` unchanged

> NON-PRODUCTION APPARATUS, never merges. Registered 2026-12-21 BEFORE any v3 measurement
> (no v3 binary downloaded, no v3 scan run when this file was committed).

## Why now (new information, not a re-dig)

REPORT.md shelved the assay UNDETERMINED (pooled `P_res` 0.945 vs 0.95) with this trigger:
"re-run `run_v2.sh` unchanged (same corpora, same lines) when the resolver stops labeling
non-`self` receiver method calls `resolved` on a unique name match." Trunk commit 5371604
("fix(calls): label unproven-receiver method calls ambiguous, not resolved (#589)") is exactly
that change. Issue #589 was closed on it without a measurement. This run is that measurement.

## Question, decision, decider: unchanged from PREREG.md

Decider: Mark. YES → keep `resolved` at confidence 1.0, record measured precision/recall in
`docs/feature-contracts.md`, no SCIP-import charter. NO → recalibrate `resolved` confidence and
hand Keystone a type-checked call-provenance charter question. UNDETERMINED → publish, shelf.

## Numeric lines: unchanged from PREREG.md / PREREG-v2.md (copied, not moved)

YES iff pooled `P_res` ≥ 0.95 AND worst-corpus `P_res` ≥ 0.90 AND pooled `R` ≥ 0.60 AND
pooled `P_res` − control pooled precision ≥ 0.05.
NO iff pooled `P_res` < 0.90 OR any corpus `P_res` < 0.80 OR pooled `R` < 0.40 OR pooled
`P_res` ≤ control pooled precision. Else UNDETERMINED.

Validity gate: the v2 gate, unchanged (≥ 80% of a corpus's `resolved` Symbol→Symbol edges
scored AND ≥ 80% of its oracle call occurrences judged; > 1 invalid corpus → UNDETERMINED).
Which corpora enter the pool is decided by the gate on the v3 data, not carried over from v2:
if clap passes the gate now, it is in the pool; if it fails, it is out.

## Conditions

- System under test: the `edge` release `eg-x86_64-unknown-linux-gnu` built from trunk
  b8b8fd9 (published 2026-12-21T03:52Z), sha256-checked against its release asset.
- Oracle, corpora, commits, container, scripts: identical to PREREG-v2.md. `run_v2.sh`,
  `assay_v2.py` and `pool_v2.py` are run byte-unchanged (this commit touches only this file).
- Control: unchanged (name-only same-named-callee baseline computed inside `assay_v2.py`).
- Incumbent comparison: the v2 numbers (results/v2/, edge deb46ea) are the "before"; the v3
  numbers are the "after". Both are reported side by side.

## Secondary disclosures (registered now, not part of the verdict)

1. Recall drift: `R` counts edges of any resolution, so relabeling alone should not move it.
   If pooled `R` moves by more than 0.02 from v2, report it as an unexpected change.
2. Residual false-positive classes of v3 `resolved` edges via `fp_v2.py` / `fp_class.py`,
   including whether local-closure-binding calls (issue #656) appear among them.

## Time box, budget, containment

This session (≤ 1 day), no paid spend, no store opened (`eg scan` to JSONL only), apparatus on
the marked branch `claude/project-thread-56m5ni`, no PR (apparatus never merges).
