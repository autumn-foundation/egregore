# `query transitive-callees --graph` baselines (Ledger)

Harness: `scripts/perf/transitive-callees-callgrind.sh` (valgrind callgrind,
deterministic instruction and call counts; wall-clock is not a counter here).

## Workload

`eg query transitive-callees <handle> --graph G`, the "what does X reach?"
question, over four multi-repository scan graphs, each with the `<graph>.idx`
sidecar `eg scan` writes by default:

| graph | records | tombstones | contents |
| --- | ---: | ---: | --- |
| r1 | 1,396 | 0 | semver 280ebcb |
| r2 | 13,260 | 0 | semver + serde_json fb0e084 |
| r4 | 60,915 | 0 | itoa 9339ca9 + semver + serde_json + ripgrep 3e85c6c |
| churn | 102,885 | 1,940 | itoa + semver + serde_json, ripgrep 72a1303 (3e85c6c~300), one tombstone per ID the newer scan dropped, ripgrep 3e85c6c |

Handles: `narrow` = `identifier::Identifier::is_empty --max-depth 1`, `wide` =
`parse::FromStr for Version::from_str` at the default depth 5, `id` = the
`wide` symbol's `codegraph:` record ID with `--max-depth 1`, `hub` = ripgrep's
`search_parallel` at the default depth. `hub` is the worst case in r4: its
outbound reach is 2,779 nodes, the largest of any uniquely named symbol. The
reach is bimodal there: between 20% and 30% of the uniquely named symbols
reach one component of about 2,200 nodes, and the median symbol reaches 2.

Columns: `Ir` total instructions; `lines` calls into
`schema_version::read_record_line` (graph records decoded); `allocs` calls
into `__rust_alloc`; `cold load` the inclusive Ir share of
`records::load_records_from_jsonl`; `walk` the inclusive share of
`query::transitive_callees`.

## Baseline (trunk dfff906)

| run | graph | rc | Ir | lines | allocs | cold load | walk |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| narrow | r1 | 0 | 64,151,605 | 1,396 | 53,879 | 55.4% | 3.6% |
| wide | r1 | 0 | 64,913,343 | 1,396 | 53,965 | 54.7% | 3.9% |
| id | r1 | 0 | 65,729,631 | 1,396 | 53,924 | 54.0% | 3.7% |
| narrow | r2 | 0 | 518,445,792 | 13,260 | 455,432 | 59.8% | 5.7% |
| wide | r2 | 0 | 519,259,011 | 13,260 | 455,518 | 59.7% | 5.7% |
| id | r2 | 0 | 530,149,240 | 13,260 | 455,480 | 58.5% | 5.6% |
| narrow | r4 | 0 | 2,331,051,350 | 60,915 | 1,916,084 | 55.9% | 7.7% |
| wide | r4 | 0 | 2,331,898,241 | 60,915 | 1,916,170 | 55.9% | 7.7% |
| id | r4 | 0 | 2,403,267,406 | 60,915 | 1,916,135 | 54.2% | 7.5% |
| hub | r4 | 0 | 2,454,628,073 | 60,915 | 1,924,252 | 53.1% | 9.9% |
| wide | churn | 0 | 3,655,784,992 | 102,885 | 2,617,799 | 59.1% | 6.8% |

dhat over r4: `wide` 1,118,858,800 bytes in 1,941,140 blocks, `hub`
1,133,278,087 bytes in 1,959,201 blocks.

Every answer decodes every record of the graph (`lines` = record count) even
though the `.idx` sidecar is present: the lane calls the cold loader
`load_records_from_jsonl` unconditionally. The cold load is 53–60% of Ir;
nearly all of the rest is per-record work downstream of it
(`RepositoryIndex::build`, the HEAD-anchored view, `Liveness::new`, handle
resolution, the walk's outbound-edge index), all of which scale with the
records handed to the lane.

Equivalence: 302 answers (25 handles x 6 flag sets x {r4, churn}, plus
`--repo semver` on each), 170 rc 0, 72 rc 1, 60 rc 2, each row's scan-time
`valid_time` masked. Indexed answers == cold answers; equivalence sha256
`03820fcdc76a47a49bcccdf8f012b7e208cec991118a2dfbd496c238d726b9b2`.
