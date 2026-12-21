# ⛏️ Prospect: do Rust `resolved` CALLS edges match rust-analyzer ≥ 95%? (YES: 0.992 pooled vs 0.95)

> NON-PRODUCTION APPARATUS, never merges. v3 = the shelf-trigger re-run of v2 (REPORT.md).

## 🎯 Question
On real Rust repositories, do Egregore's `CALLS` edges labeled `resolution: resolved` point at the
callee rust-analyzer picks ≥ 95% of the time (≥ 90% worst corpus), with Symbol→Symbol recall
≥ 60%? Decision: keep `resolved` at confidence 1.0 and back the impact lanes with it (YES), or
recalibrate and charter a type-checked call provenance for Keystone (NO). Decider: Mark.

## ⚖️ Pre-registration
PREREG.md (eacdee3) → PREREG-v2.md (0147bb3) → PREREG-v3.md (93b6cab, 2026-12-21T09:08Z, pushed
before the v3 binary was downloaded). Lines unchanged since eacdee3. Trigger: trunk 5371604
"label unproven-receiver method calls ambiguous, not resolved (#589)".

## 🔍 Prior art
v2 (2026-12-14, edge deb46ea): UNDETERMINED, pooled `P_res` 0.945, 97% of false positives were
non-`self` receiver method calls matched by unique name. Issue #589 was closed by the fix without
a measurement; this run supplies it.

## 🧪 Apparatus and stubs
`run_v2.sh`, `assay_v2.py`, `pool_v2.py`, `fp_class.py`, `fp_v2.py`, byte-unchanged since 23bdc38.
Stubs (unchanged from v2): the oracle sees only code rust-analyzer analyzed (default features,
workspace members); call detection is "reference to a `().` symbol followed by `(` or `::<`";
edges are deduplicated (caller, callee) pairs, not call sites; enum-variant/tuple-struct
constructors are outside the contract and the oracle; single toolchain (rust-analyzer 1.95.0).

## 📊 Assay (edge b8b8fd9, rust-analyzer 1.95.0, 4 vCPU / 15 GB)

| corpus | v2 P_res | **v3 P_res** | v3 resolved edges | v2 → v3 resolved TPs | R (any resolution) | gate (resolved scored) |
|---|---|---|---|---|---|---|
| regex | 0.961 (3429/3569) | **0.992** (2709/2731) | 3273 | 3429 → 2709 | 0.813 (unchanged) | 0.834 valid |
| http | 0.867 (436/503) | **0.992** (365/368) | 392 | 436 → 365 | 0.718 (unchanged) | 0.939 valid |
| bytes | 0.912 (446/489) | **0.993** (284/286) | 347 | 446 → 284 | 0.649 (unchanged) | 0.824 valid |
| clap | 0.790 (4080/5162) | **0.998** (1289/1291) | 1877 | 4080 → 1289 | 0.694 (unchanged) | 0.688 **excluded** |

Pooled (regex, http, bytes; clap excluded by the registered gate): **`P_res` 0.9920**, worst
0.9918, `R` 0.7882 (v2 0.7882, drift 0.000), control precision 0.047, margin 0.945.
Worst case disclosed: clap fails the validity gate (only 69% of its `resolved` edges land on
judged code), but on the edges that are judged it is the most precise corpus (0.998).
Determinism: a second `eg scan` of http is identical after removing the scan-time stamps
(`producer_started_at`, `valid_time`, `coverage_generation`).

Secondary (registered, not in the verdict):
1. Recall drift 0.000: the fix relabels, it drops no edges.
2. Cost of the fix: `resolved` true positives fell 21% (regex), 16% (http), 36% (bytes), 68%
   (clap). Those correct edges are now `ambiguous`, so lanes that read only `resolved` see fewer
   true calls; lanes that read any resolution are unchanged.
3. Residual false positives, 29 total, 15 + 9 + 4 + 1 (was 1,332 in v2 incl. clap):
   - 15 path calls (`Config::default()`, `ParserBuilder::default()`) linked to `default` of a *different*
     same-named type in another module (regex-automata defines 9 `pub struct Config` types).
   - 9 `self.m()` that picked a trait-impl or foreign-type method of the same name over the
     inherent/std one (`self.as_str()` in `impl … for String`, `self.stride2()`).
   - 4 local bindings resolved to an unrelated same-named fn: closures `let span = || …`,
     `let flag = |name| …`, `let new = |r| …` and an import alias `use core::mem::size_of as s`. This is issue
     #656's class, confirmed on public corpora (closure + import alias).
   - 1 call inside a `#[cfg(not(feature = "color"))]` branch (oracle blind spot, likely correct).

## 🏁 Verdict: **YES**
All four registered conditions clear: pooled 0.992 ≥ 0.95, worst 0.992 ≥ 0.90, `R` 0.788 ≥
0.60, margin 0.945 ≥ 0.05. The pre-registered YES action: keep `resolved` at confidence 1.0,
record these numbers in `docs/feature-contracts.md`, no SCIP-import charter for Keystone.

## 💰 Cost to productionize
Nothing to build: the resolver change already shipped (5371604). Remaining items are optional:
a docs line (the registered YES action); #656 fix covers 3 of 29 residual FPs; same-named-type
path calls (15/29) are the largest residual class if precision on regex-scale workspaces matters.

## 🔬 Reproduce
```bash
mkdir -p /tmp/corpora && cd /tmp/corpora
git clone https://github.com/rust-lang/regex && git -C regex checkout fde4946
git clone https://github.com/hyperium/http && git -C http checkout e8e7ef1
git clone https://github.com/tokio-rs/bytes && git -C bytes checkout 67edc2b
git clone https://github.com/clap-rs/clap && git -C clap checkout 275db34e
rustup component add rust-analyzer --toolchain 1.95.0
# edge eg b8b8fd9: REST asset download, see project memory eg-self-scan.md
prospect/2026-12-14-rust-calls-accuracy/run_v2.sh /path/to/eg /tmp/corpora /tmp/prospect3
for n in regex http bytes clap; do prospect/2026-12-14-rust-calls-accuracy/fp_class.py \
  /tmp/corpora/$n /tmp/prospect3/$n.graph.jsonl /tmp/prospect3/$n.scip; done
```
Raw results: `results/v3/`.
