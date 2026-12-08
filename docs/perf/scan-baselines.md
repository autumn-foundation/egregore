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

Inclusive `Ir` share from `callgrind_annotate --inclusive=yes`:

| Function | Inclusive Ir |
|---|---|
| `scan_repository_with_exclusions` | 88.3% |
| `rust::RustExtractor::walk` (whole per-file extraction) | 86.4% |
| `common::collect_excluded_ranges` (per-body comment/literal mask walk) | 19.6% |
| `common::emit_reference_edges` (same-file CALLS/REFERENCES text pass) | 18.8% |
| `cross_file::DefinitionIndex::candidates` | 8.7% |
| `cross_file::crate_root_id` | 7.8% |
| `ir::Graph::to_jsonl` | 5.6% |
| `redaction::redact_code_graph` | 4.8% |

The single hottest self-cost entry is `core::str::pattern::StrSearcher::new`
(10.6% self, 12.2% with its slice-index helper): substring-search setup that
`emit_reference_edges` pays once per (body, definition) pair through
`contains_identifier` and `looks_like_call`.
