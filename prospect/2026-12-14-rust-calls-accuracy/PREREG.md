# ⛏️ Prospect assay pre-registration: Rust CALLS accuracy against a type-checked oracle

> NON-PRODUCTION APPARATUS. This directory lives on a marked Prospect branch and never
> merges into `trunk`. It exists so the assay reproduces.

Registered 2026-12-14, before any measurement. The numbers below do not move after data exists.

## Question (falsifiable)

On real Rust repositories, do Egregore's Rust `CALLS` edges labeled `resolution: resolved`
(asserted confidence 1.0, PRD 0001 "Cross-File Call Resolution Boundary", issue #152) point at
the callee a type checker picks at least 95% of the time, and do Egregore's Symbol→Symbol
`CALLS` edges cover at least 60% of the in-repo function/method calls a type checker sees?

It can come back **no**.

## Decision that depends on it

- **Decision:** whether the Tree-sitter call resolver is good enough to back the impact lanes
  (`change-impact`, `blast-radius`, `transitive-callers/-callees`, `path`, `load-bearing`) and
  keep `resolved` at confidence 1.0, or whether Egregore needs to (a) recalibrate the `resolved`
  confidence and (b) charter an optional type-checked call source (e.g. importing
  rust-analyzer SCIP as a separate, higher-trust provenance) — an architectural commitment that
  goes to Keystone.
- **Decider:** Mark (Keystone consulted on any "charter SCIP import" outcome).
- **On YES:** keep confidence 1.0; record the measured precision/recall in
  `docs/feature-contracts.md`; no SCIP-import charter.
- **On NO:** file an issue to recalibrate `resolved` confidence (and name the failing shapes);
  hand Keystone a charter question for a type-checked call provenance.
- **On UNDETERMINED:** publish the numbers, shelf with a trigger.

## Criteria (set now)

Edges are compared as deduplicated (caller Symbol, callee Symbol) pairs in Egregore's own node
space. Per corpus and pooled (micro: summed counts across corpora).

- `P_res` = |Egregore `CALLS` edges with `resolution: resolved` ∩ oracle| / |Egregore `resolved` edges|
- `R` = |Egregore Symbol→Symbol `CALLS` edges (any resolution, incl. absent) ∩ oracle| / |oracle|

**YES (resolver is good enough)** iff ALL of:
1. pooled `P_res` ≥ 0.95
2. worst single-corpus `P_res` ≥ 0.90
3. pooled `R` ≥ 0.60
4. Egregore's pooled `P_res` beats the control's pooled precision by ≥ 0.05

**NO (kill "Tree-sitter resolution suffices")** iff ANY of:
- pooled `P_res` < 0.90
- any single corpus `P_res` < 0.80
- pooled `R` < 0.40
- Egregore's pooled `P_res` does not beat the control's pooled precision at all

Anything else is **UNDETERMINED**.

**Validity gate:** a corpus whose oracle edges fail to map onto Egregore Symbols at a rate
> 10% is reported but excluded from the verdict (mapping failure, not resolver failure). If more
than one corpus is excluded, the verdict is UNDETERMINED.

## Conditions

- Egregore: the `edge` release binary built from trunk `deb46ea` (`eg scan <repo> --out`), plain
  scan (no history), default flags.
- Oracle: `rust-analyzer scip` from the pinned toolchain component, rust-analyzer 1.95.0
  (5980761 2026-04-14), run in each repo root after `cargo fetch`.
- Container: 4 vCPU, 15 GB RAM, Linux x86_64. Deterministic inputs: no seeds involved.
- Corpora (pinned commits):
  | Corpus | Commit | .rs lines | Why |
  |---|---|---|---|
  | dtolnay/semver | 9e60e4c | 3.1k | small, idiomatic |
  | BurntSushi/aho-corasick | 6c0abf5 | 22k | method-heavy, many same-named methods |
  | serde-rs/json | fb0e084 | 24k | macro-heavy, trait impls |
  | BurntSushi/ripgrep | 3e85c6c | 59k | worst case: multi-crate workspace, name collisions across crates |

## Oracle definition

- Take every SCIP occurrence that is a reference (no Definition role) to a symbol whose
  definition occurrence is in the same repository.
- Keep it as a **call** iff the source text right after the occurrence range (skipping
  whitespace) starts with `(` or `::<` (turbofish) — covers `f(..)`, `a::f(..)`, `x.m(..)`,
  `T::m(..)`.
- Caller = innermost Egregore function/method Symbol whose span contains the occurrence.
  Callee = innermost Egregore function/method Symbol whose span contains the callee's SCIP
  definition occurrence. Either side unmapped → counted as a mapping failure.
- Self-loops are kept (recursion is a real call).

## Control (the boring incumbent, same harness)

Textual name match ("grep resolver"): for every Egregore function/method Symbol F and every
identifier token `name` inside F's span immediately followed by `(` or `::<`, emit an edge
F → every in-repo function/method Symbol whose simple name is `name`. Compared to the same
oracle with the same mapping. Its precision is the bar the resolver must beat.

## Riskiest assumption first

That rust-analyzer's SCIP output on these repos is complete enough to be an oracle and maps onto
Egregore spans. Step 1 is running `rust-analyzer scip` on semver and checking the mapping
failure rate before computing any precision number.

## Time box and budget

This run (one session, ≤ 1 day). No paid API/model spend. No network beyond cloning the four
public repos and `cargo fetch` of their dependencies.

## Containment

Branch `claude/project-thread-gurmlr` (marked Prospect apparatus, never merges). Corpora in
`/tmp/corpora`, outputs in `/tmp/prospect`. No AletheiaDB store is opened; no `--data-dir`;
Mark's shared memory store is never touched.

## Prior art checked

- Project memory assay ledger: no prior Prospect assay exists (first run).
- Open/closed issues and PRs: no prior "Prospect" item; no measurement of CALLS accuracy on real
  repos. `corpus/accuracy_labels.json` sets CALLS precision 0.98 / recall 0.95 thresholds, but
  is exercised only on the single synthetic fixture under `corpus/accuracy/` (one `lib.rs`).
- PRD 0001 documents the resolution scope (in/out of scope); `docs/cli/change-impact.md`
  positions rust-analyzer as the type-checked alternative but quotes no comparison number.
- Nova's rename-slips runs measured a different extractor surface (clones), not CALLS.
