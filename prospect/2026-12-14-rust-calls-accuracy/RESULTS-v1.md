# Assay v1 results (pre-registration: PREREG.md, commit eacdee3)

Run 2026-12-14 on edge `eg` (trunk deb46ea) and rust-analyzer 1.95.0. One run per corpus
(both tools are deterministic; re-running `run.sh` reproduces the same counts).

Apparatus fix after the first semver pass, before any verdict: `#[test]` functions carry
`symbol_kind: "test"` in Egregore, so the "function/method Symbol" mapping in PREREG.md must
include them. Without it, 360/547 semver call sites were unmapped. All numbers below include it.

See `results/v1/pooled.md` for the table and the verbatim verdict rule output.

## Verdict: UNDETERMINED (validity gate)

json (11.4%) and ripgrep (26.8%) exceed the 10% mapping-failure gate, and PREREG.md says more
than one excluded corpus makes the verdict UNDETERMINED. Over the two valid corpora the kill line
WAS crossed: aho-corasick `P_res` = 0.751 < 0.80 (pooled valid 0.800 < 0.90).

## Why the gate tripped (diagnosed from the data, not from the resolver)

- Callee side: calls whose SCIP callee is an enum variant or tuple struct (`Value::Object(..)`,
  `Mode::Search(..)`) have no function Symbol to map to. PRD 0001 puts constructor-style calls
  outside the CALLS contract, so these are oracle-scope noise, not misses.
- Caller side (ripgrep): test bodies inside the `rgtest!` macro have no enclosing Egregore Symbol.
- Unjudgeable Egregore edges count as false positives: `benchmarks/` in aho-corasick is not a
  workspace member rust-analyzer indexed; cfg-inactive code (aarch64 NEON tests) has no
  occurrences; rust-analyzer gives every nested `fn test()` the same SCIP symbol ("Duplicate
  symbol"), so the oracle cannot tell them apart.

## Genuine resolver errors seen (aho-corasick false positives)

Method calls on std/external types bound to the unique same-named in-repo method:
`self.states.swap(..)` → `Remapper::swap`, `Vec::extend` → `packed::Builder::extend`,
`u32::to_ne_bytes` → `SmallIndex::to_ne_bytes`; generic `t.hash(..)` → `impl Hash for
Identifier::hash` (semver's one false positive).

These motivate re-charter v2 (PREREG-v2.md): same numeric lines, oracle restricted to code the
type checker actually judged, run on four corpora not yet seen.
