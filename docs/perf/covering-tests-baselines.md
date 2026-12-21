# `query tests --graph` baselines (Ledger)

Harness: `scripts/perf/covering-tests-callgrind.sh` (valgrind callgrind,
deterministic instruction and call counts; wall-clock is not a counter here).

## Workload

`eg query tests <handle> --graph G`, the "which tests cover X?" question
CLAUDE.md's dogfooding table answers, over four multi-repository scan graphs,
each with the `<graph>.idx` sidecar `eg scan` writes by default (the same
graphs as `transitive-callers-baselines.md`):

| graph | records | tombstones | contents |
| --- | ---: | ---: | --- |
| r1 | 1,396 | 0 | semver 280ebcb |
| r2 | 13,260 | 0 | semver + serde_json fb0e084 |
| r4 | 60,915 | 0 | itoa 9339ca9 + semver + serde_json + ripgrep 3e85c6c |
| churn | 102,885 | 1,940 | itoa + semver + serde_json, ripgrep 72a1303 (3e85c6c~300), one tombstone per ID the newer scan dropped, ripgrep 3e85c6c |

Handles: `narrow` = `Comparator::parse --max-depth 1` (1 covering test),
`wide` = `identifier::Identifier::is_empty` at the default depth (3 covering
tests, up to hop 3), `id` = the `wide` symbol's `codegraph:` record ID,
`--max-depth 1`.

Columns: `Ir` total instructions; `lines` calls into
`schema_version::read_record_line` (graph records decoded); `allocs` calls
into `__rust_alloc`; `cold load` the inclusive Ir share of
`records::load_records_from_jsonl`; `walk` the inclusive share of
`query::covering_tests`.

## Baseline (trunk b8b8fd9)

| run | graph | rc | Ir | lines | allocs | cold load | walk |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| narrow | r1 | 0 | 64,190,656 | 1,396 | 53,890 | 55.5% | 3.4% |
| wide | r1 | 0 | 64,579,051 | 1,396 | 54,041 | 55.2% | 3.7% |
| id | r1 | 0 | 65,616,777 | 1,396 | 53,877 | 54.3% | 3.5% |
| narrow | r2 | 0 | 530,753,163 | 13,260 | 455,004 | 58.4% | 5.2% |
| wide | r2 | 0 | 517,003,415 | 13,260 | 455,155 | 60.0% | 5.4% |
| id | r2 | 0 | 542,284,547 | 13,260 | 454,994 | 57.2% | 5.1% |
| narrow | r4 | 0 | 2,324,109,662 | 60,915 | 1,915,421 | 56.1% | 7.4% |
| wide | r4 | 0 | 2,324,614,559 | 60,915 | 1,915,572 | 56.1% | 7.4% |
| id | r4 | 0 | 2,396,229,925 | 60,915 | 1,915,414 | 54.4% | 7.2% |
| wide | churn | 0 | 3,648,378,793 | 102,885 | 2,617,201 | 59.2% | 6.7% |

dhat, `wide` over r4: 1,118,265,341 bytes in 1,939,258 blocks.

Every answer decodes every record of the graph (`lines` = record count) even
though the `.idx` sidecar is present: the lane calls the cold loader
`load_records_from_jsonl` unconditionally. Ir grows with the graph (r1 → r4:
44x records, 36x Ir) for an answer that does not change (the semver symbols'
covering tests are the same rows in every graph). The cold load is 54–60% of
Ir; nearly all of the rest is per-record work downstream of it
(`RepositoryIndex::build`, the HEAD-anchored view, `Liveness::new`, handle
resolution, the walk's inbound-edge index), all of which scale with the
records handed to the lane.

Equivalence: 162 answers (20 handles x 4 flag sets x {r4, churn}, plus
`--repo semver` on each), 82 rc 0, the rest ambiguous / unsupported (rc 1) or
no_match / stale (rc 2), each row's scan-time `valid_time` masked. Indexed
answers == cold answers; equivalence sha256
`03e21b818cec5c0b1d3f183d2623ad20a46e34a10591abcf1a5b97b56d9d1290`.
