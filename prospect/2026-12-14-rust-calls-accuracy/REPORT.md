# ⛏️ Prospect: do Rust `CALLS` "resolved" edges pick the callee the type checker picks? (undetermined: 0.945 pooled precision vs 0.95 line)

> NON-PRODUCTION. Apparatus on branch `claude/project-thread-gurmlr`; never merges.

## 🎯 Question
Do Egregore's Rust `CALLS` edges labeled `resolution: resolved` (asserted confidence 1.0) match
rust-analyzer's type-checked callee ≥ 95% of the time, and do Symbol→Symbol `CALLS` cover ≥ 60%
of in-repo calls? Decision: keep `resolved` at 1.0 and let the Tree-sitter resolver back the
impact lanes, or recalibrate it and charter a type-checked call provenance (SCIP import, Keystone).
Decider: Mark.

## ⚖️ Pre-registration
- v1: `PREREG.md`, commit eacdee3 (before any measurement).
- v2 re-charter: `PREREG-v2.md`, commit 0147bb3 (after v1, before any measurement on the v2
  corpora). Numeric lines identical to v1; only the oracle's scope and the validity gate changed.
- YES: pooled `P_res` ≥ 0.95, worst corpus ≥ 0.90, pooled `R` ≥ 0.60, beat control by ≥ 0.05.
  NO: pooled `P_res` < 0.90, any corpus < 0.80, `R` < 0.40, or no win over control.

## 🔍 Prior art
No earlier Prospect assay. `corpus/accuracy_labels.json` states CALLS precision 0.98 / recall
0.95 but is checked only on one synthetic `lib.rs`. PRD 0001 documents the resolver scope;
`docs/cli/change-impact.md` names rust-analyzer as the type-checked alternative without a number.

## 🧪 Apparatus
`run.sh`/`assay.py`/`pool.py` (v1), `run_v2.sh`/`assay_v2.py`/`pool_v2.py` (v2), `fp.py`,
`fp_v2.py`, `fp_class.py`. Oracle = `rust-analyzer scip`; Egregore = edge `eg scan` (trunk deb46ea).

Stubs list (what the measurement does NOT prove):
1. "Call" = reference followed by `(` or `::<`; function pointers passed as values are not calls.
2. rust-analyzer resolves generic `T: Trait` calls to the trait declaration, often in std; those
   in-repo edges count as false positives against Egregore when Egregore picked a concrete impl.
3. Judged = innermost Egregore fn Symbol holding exactly one unique `().` SCIP definition;
   rust-analyzer's "Duplicate symbol" ids and cfg-inactive / non-workspace code are unjudged.
4. Hand-rolled protobuf decoder for SCIP (fields 1/2/3/6 only).
5. Control is a textual `name(` matcher over fn spans (comments/strings included).
6. Rust only; plain scan (no history); one run per corpus (both tools are deterministic).

## 📊 Assay
v1 (semver, aho-corasick, json, ripgrep): **UNDETERMINED by validity gate** (json and ripgrep
mapping failures 11.4% / 26.8% > 10%; enum-variant constructors and `rgtest!` macro bodies).
Valid-corpus aho-corasick `P_res` 0.751, inflated by unjudgeable code. See `RESULTS-v1.md`.

v2 (fresh corpora), `results/v2/pooled.md`:

| corpus | oracle judged | eg resolved scored | oracle edges | P_res | R (all CALLS) | control P |
|---|---|---|---|---|---|---|
| regex fde4946 | 0.975 | 0.833 | 9158 | **0.961** (3429/3569) | 0.813 | 0.041 |
| http e8e7ef1 | 0.990 | 0.951 | 1014 | **0.867** (436/503) | 0.718 | 0.107 |
| bytes 67edc2b | 0.986 | 0.884 | 1098 | **0.912** (446/489) | 0.649 | 0.170 |
| clap 275db34e (excluded: 0.795 < 0.80 scored) | 0.944 | 0.795 | 11185 | 0.790 (4080/5162) | 0.694 | 0.126 |

Pooled (regex+http+bytes): `P_res` **0.945**, worst 0.867 (http), `R` 0.788, control precision
0.047 (resolver margin +0.898).

Precision by label (v2): `resolved` 0.79–0.96; `ambiguous` 0.055–0.229 over 1.4k–62k edges
(regex alone mints 61,840 ambiguous edges); label-absent 0.05–0.29.

**Where `resolved` goes wrong** (`results/v2/fp-classes.txt`): 1,296 of 1,332 false positives
(97%) are method calls on a non-`self` receiver whose name matches exactly one in-repo method:
`s.as_bytes()` on a `String` → `HeaderValue::as_bytes`, `v.set_len(..)` on a `Vec` →
`BytesMut::set_len`, `pos.is_some()` → `header::map::Pos::is_some`. The resolver treats "one
in-repo candidate" as "resolved" even when the receiver is a std type.

Secondary, seen data only (v1 corpora under v2 rules, not in the verdict):
semver 0.993, aho-corasick 0.947, json 0.914, ripgrep 0.892.

Timing: rust-analyzer scip 7–56 s per corpus; `eg scan` 0–3 s.

## 🏁 Verdict: UNDETERMINED
Pooled `P_res` 0.945 misses the 0.95 YES line by 0.005 and http (0.867) misses the 0.90
worst-corpus line, but nothing crosses the kill line (pooled ≥ 0.90, no valid corpus < 0.80,
recall 0.79 ≥ 0.60, control crushed). The excluded worst case (clap, 0.790) would have crossed it.

What is decided anyway: `resolved` is not a 1.0-confidence fact on real code; it is about
87–96% precise, and almost all of the error is one shape (non-`self` receiver method calls).
A type-checked import is not yet justified by these numbers.

**Shelf with trigger:** re-run `run_v2.sh` unchanged (same corpora, same lines) when the resolver
stops labeling non-`self` receiver method calls `resolved` on a unique name match. If the 97%
false-positive class were removed outright (and every correct edge kept), regex/http/bytes precision would be 0.98–0.99; that is an
extrapolation, not a measurement, and is why the re-run is the trigger.

## 🔬 Reproduce
```bash
mkdir -p /tmp/corpora && cd /tmp/corpora
git clone https://github.com/rust-lang/regex && git -C regex checkout fde4946
git clone https://github.com/hyperium/http && git -C http checkout e8e7ef1
git clone https://github.com/tokio-rs/bytes && git -C bytes checkout 67edc2b
git clone https://github.com/clap-rs/clap && git -C clap checkout 275db34e
rustup component add rust-analyzer --toolchain 1.95.0
# edge eg binary: see project memory eg-self-scan.md (REST asset download)
prospect/2026-12-14-rust-calls-accuracy/run_v2.sh /path/to/eg /tmp/corpora /tmp/prospect2
prospect/2026-12-14-rust-calls-accuracy/fp_class.py /tmp/corpora/http /tmp/prospect2/http.graph.jsonl /tmp/prospect2/http.scip
```
v1: `run.sh` with semver 9e60e4c, aho-corasick 6c0abf5, json fb0e084, ripgrep 3e85c6c.
