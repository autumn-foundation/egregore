# `eg scan` deterministic-counter baselines

Recorded with `scripts/perf/scan-callgrind.sh` (valgrind 3.22, callgrind and
DHAT) on a release build with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`.
Instruction counts (`Ir`) and allocation counts are the gate; wall-clock time
is not recorded because it is not reproducible on shared vCPUs. Run-to-run
`Ir` noise on these workloads is under 0.01%.

`graph_sha256` hashes the scan output with its four wall-clock stamps masked
(see the script). An optimization must leave it unchanged.

| Workload | Commit | Records | Ir | DHAT total allocs | DHAT total bytes | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep | `3e85c6c` | 47,427 | 10,832,384,511 | 6,494,463 | 1,924,470,280 | `4c6beaff…00f3` |
| serde_json | `fb0e084` | 11,864 | 3,760,562,346 | | | `156da411…5a42` |

Baseline commit: trunk `c54c567`.

## Where the cost goes (ripgrep, baseline)

Inclusive `Ir` share from `callgrind_annotate --inclusive=yes`. For a
recursive function read the non-recursive entry frame (or its caller):
callgrind's `'2` recursion frames over-count inclusive cost.

| Function | Inclusive Ir |
|---|---|
| `scan_repository_with_exclusions` | 88.3% |
| `rust::RustExtractor::walk` (whole per-file extraction) | 86.4% |
| `common::reference_text` (per-body comment/literal mask walk) | 3.6% |
| `common::emit_reference_edges` (same-file CALLS/REFERENCES text pass) | 18.8% |
| `cross_file::DefinitionIndex::candidates` | 8.7% |
| `cross_file::crate_root_id` | 7.8% |
| `ir::Graph::to_jsonl` | 5.6% |
| `redaction::redact_code_graph` | 4.8% |

The single hottest self-cost entry is `core::str::pattern::StrSearcher::new`
(10.6% self, 12.2% with its slice-index helper): substring-search setup that
`emit_reference_edges` pays once per (body, definition) pair through
`contains_identifier` and `looks_like_call`.

## After: one identifier pass per body in `emit_reference_edges`

Same harness, same machine and session. `emit_reference_edges` builds one set
of maximal identifier runs per symbol body (and the runs followed by `(`), then
answers each (body, definition) check by set lookup. Qualified names
(`module::Type::method`) are first rejected exactly when any of their
identifier runs is absent from the body, and only fall back to the substring
search when every run is present. Verdicts are identical to
`contains_identifier`/`looks_like_call` (property-checked in
`languages::common::tests`).

| Workload | Ir before | Ir after | Δ Ir | graph_sha256 |
|---|---|---|---|---|
| ripgrep | 10,832,384,511 | 9,567,691,895 | −11.7% | unchanged (`4c6beaff…00f3`) |
| serde_json | 3,760,562,346 | 3,417,393,973 | −9.1% | unchanged (`156da411…5a42`) |

DHAT on ripgrep: 6,494,463 → 6,497,171 allocations (+0.04%), 1,924,470,280 →
1,927,520,364 bytes (+0.16%), peak heap unchanged (447.65 MB). The small
increase is the per-body hash sets. `emit_reference_edges` falls from 18.8% to
7.8% inclusive of the ripgrep scan.

Next candidates by inclusive share on ripgrep: `cross_file::DefinitionIndex::candidates`
(8.7%, most of it collecting candidate `Vec`s) and `cross_file::crate_root_id`
(7.8%). Not investigated in this change.

## Baseline: per-candidate crate-root recomputation (trunk `83195d2`)

Same harness, re-measured on trunk `83195d2` (after #521 and later trunk work).

| Workload | Records | Ir | DHAT total allocs | DHAT total bytes | graph_sha256 |
|---|---|---|---|---|---|
| ripgrep | 47,427 | 9,634,342,476 | 6,497,195 | 1,927,539,503 | `4c6beaff…00f3` |
| serde_json | 11,864 | 3,444,763,750 | 1,630,988 | 571,772,282 | `156da411…5a42` |

Where the cost goes now (ripgrep, inclusive Ir): `cross_file::DefinitionIndex::candidates`
9.85%, of which `cross_file::crate_root_id` is 8.72% (211,418 calls from the
candidate filter closures, each splitting the definition's path into owned
segments and formatting a fresh `String`). The definition set is fixed once the
index is built, so the same few hundred paths are re-derived on every
(call site, candidate) pair.

## After: crate-root table built once per `DefinitionIndex`

Same harness, same machine and session. `DefinitionIndex::build` computes the
path-derived `crate_root_id` once per distinct definition file and the candidate
filters (`definition_crate_root`, trait-dispatch confinement) read it from that
table. Values are exactly `crate_root_id`, and the aux-helper remap (#475) still
wins (pinned by `precomputed_crate_roots_match_crate_root_id_for_every_layout`).

| Workload | Ir before | Ir after | Δ Ir | Allocs before | Allocs after | Δ allocs | Δ bytes | graph_sha256 |
|---|---|---|---|---|---|---|---|---|
| ripgrep | 9,634,342,476 | 8,894,684,263 | −7.68% | 6,497,195 | 3,799,639 | −41.5% | −3.2% | unchanged (`4c6beaff…00f3`) |
| serde_json | 3,444,763,750 | 3,441,390,888 | −0.10% | 1,630,988 | 1,589,387 | −2.6% | −0.2% | unchanged (`156da411…5a42`) |

serde_json makes few qualified-path calls (the filter that re-derived roots), so
it barely moves; the gain scales with `Path`/trait-dispatch call sites times
same-named candidates. Peak heap is unchanged on both.

`DefinitionIndex::candidates` falls from 9.85% to 2.20% inclusive of the ripgrep
scan; `crate_root_id` calls drop from 211,418 under the candidate filters to the
~100 table builds (one per distinct definition file).

## Baseline: repeated `prev_sibling` attribute walks (trunk `f6c16e8`)

Same harness, re-measured on trunk `f6c16e8` (after #527 and later trunk work).

| Workload | Records | Ir | DHAT total allocs | DHAT total bytes | graph_sha256 |
|---|---|---|---|---|---|
| ripgrep | 47,427 | 9,198,712,508 | 3,800,152 | 1,865,842,308 | `4c6beaff…00f3` |
| serde_json | 11,864 | 3,553,685,579 | | | `156da411…5a42` |

Where the cost goes now (ripgrep, inclusive Ir): `tree_sitter::Node::prev_sibling`
is 6.49% (95,382 calls, ~6,200 Ir each). 60% of that is `ts_node_parent`, which
re-finds the parent by descending from the tree root on every call; the rest
rescans the parent's children. The callers are the Rust extractor's
attribute/doc readers, each walking the same run of attributes and comments
above an item: `add_symbol` (inlined readers) 2.75%, `own_cfg_gates` 1.34%
(re-run on every ancestor of every symbol), `symbol_doc` 0.91%, `symbol_role`
0.89%, `has_test_attribute` 0.58%. A symbol with k doc/attribute lines pays
k+1 `prev_sibling` calls per reader, about five readers per symbol.
