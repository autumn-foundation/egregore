# `query transitive-callers --graph` baselines (Ledger)

Harness: `scripts/perf/transitive-callers-callgrind.sh` (valgrind callgrind,
deterministic instruction and call counts; wall-clock is not a counter here).

## Workload

`eg query transitive-callers <handle> --graph G`, the "who calls X?" question
CLAUDE.md's dogfooding table answers, over four multi-repository scan graphs,
each with the `<graph>.idx` sidecar `eg scan` writes by default:

| graph | records | tombstones | contents |
| --- | ---: | ---: | --- |
| r1 | 1,396 | 0 | semver 280ebcb |
| r2 | 13,260 | 0 | semver + serde_json fb0e084 |
| r4 | 60,915 | 0 | itoa 9339ca9 + semver + serde_json + ripgrep 3e85c6c |
| churn | 102,885 | 1,940 | itoa + semver + serde_json, ripgrep 72a1303 (3e85c6c~300), one tombstone per ID the newer scan dropped, ripgrep 3e85c6c |

Handles: `narrow` = `Comparator::parse --max-depth 1` (7 callers), `wide` =
`identifier::Identifier::is_empty` at the default depth 5 (19 direct inbound
edges), `id` = the `wide` symbol's `codegraph:` record ID, `--max-depth 1`.

Columns: `Ir` total instructions; `lines` calls into
`schema_version::read_record_line` (graph records decoded); `allocs` calls
into `__rust_alloc`; `cold load` the inclusive Ir share of
`records::load_records_from_jsonl`; `walk` the inclusive share of
`query::transitive_callers`.

## Baseline (trunk 06b6887)

| run | graph | rc | Ir | lines | allocs | cold load | walk |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| narrow | r1 | 0 | 64,207,318 | 1,396 | 53,811 | 55.5% | 3.5% |
| wide | r1 | 0 | 65,333,444 | 1,396 | 53,960 | 54.5% | 3.9% |
| id | r1 | 0 | 65,870,591 | 1,396 | 53,873 | 54.1% | 3.7% |
| narrow | r2 | 0 | 545,983,194 | 13,260 | 455,208 | 56.8% | 5.3% |
| wide | r2 | 0 | 547,186,873 | 13,260 | 455,357 | 56.7% | 5.4% |
| id | r2 | 0 | 557,789,439 | 13,260 | 455,273 | 55.6% | 5.3% |
| narrow | r4 | 0 | 2,330,610,860 | 60,915 | 1,916,014 | 55.9% | 7.7% |
| wide | r4 | 0 | 2,331,777,412 | 60,915 | 1,916,163 | 55.9% | 7.7% |
| id | r4 | 0 | 2,402,907,641 | 60,915 | 1,916,082 | 54.3% | 7.5% |
| wide | churn | 0 | 3,655,453,931 | 102,885 | 2,617,792 | 59.1% | 6.8% |

dhat, `wide` over r4: 1,119,224,516 bytes in 1,940,477 blocks.

Every answer decodes every record of the graph (`lines` = record count) even
though the `.idx` sidecar is present: the lane calls the cold loader
`load_records_from_jsonl` unconditionally. Ir grows with the graph (r1 → r4:
44x records, 36x Ir) for an answer that does not change (the semver symbols'
callers are the same 7 / 19 rows in every graph). The cold load is 54–59% of
Ir; nearly all of the rest is per-record work downstream of it
(`RepositoryIndex::build`, the HEAD-anchored view, `Liveness::new`, handle
resolution, the walk's inbound-edge index), all of which scale with the
records handed to the lane.

Equivalence: 242 answers (18 handles x 6 flag sets x {r4, churn}, plus
`--repo semver` on each), 122 rc 0, 60 rc 1 (ambiguous / unsupported), 60 rc 2
(no_match / stale), each row's scan-time `valid_time` masked. Indexed answers
== cold answers; equivalence sha256
`40ec2e8e8d2d7741058c7dc00e2ecc3299cbbc327f89b7e4e3d965aec027f4af`.

## After: the `Callers` sidecar closure

The lane now reads through `load_transitive_callers_records_from_jsonl`: the
handle's own closure (as `deps`), every node whose path is the handle, and the
handle's inbound `CALLS`/`REFERENCES` reach (`Selector::Callers`), kept only
when it resolves the handle.

| run | graph | rc | Ir | Δ Ir | lines | allocs | Δ allocs |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| narrow | r1 | 0 | 37,907,283 | −41.0% | 689 | 21,721 | −59.6% |
| wide | r1 | 0 | 68,480,661 | +4.8% | 1,431 | 39,006 | −27.7% |
| id | r1 | 0 | 68,721,918 | +4.3% | 1,429 | 38,862 | −27.9% |
| narrow | r2 | 0 | 38,396,204 | −93.0% | 691 | 21,836 | −95.2% |
| wide | r2 | 0 | 69,284,727 | −87.3% | 1,433 | 39,119 | −91.4% |
| id | r2 | 0 | 69,522,095 | −87.5% | 1,431 | 38,975 | −91.4% |
| narrow | r4 | 0 | 38,913,037 | −98.3% | 695 | 22,071 | −98.8% |
| wide | r4 | 0 | 70,117,840 | −97.0% | 1,437 | 39,354 | −97.9% |
| id | r4 | 0 | 70,367,188 | −97.1% | 1,435 | 39,210 | −98.0% |
| wide | churn | 0 | 72,195,540 | −98.0% | 1,439 | 39,405 | −98.5% |

dhat, `wide` over r4: 27,820,382 bytes in 48,140 blocks (−97.5% bytes, −97.5%
blocks).

Ir no longer grows with the graph: 37.9M / 38.4M / 38.9M for `narrow` over
1.4k / 13k / 61k records (was 64M / 546M / 2,331M). `lines` counts the
closure walk's decodes too (each walked node's incident edges, then the
hydration), so it can exceed the hydrated record count. The one regression is
`wide` / `id` over r1 (+4–5% Ir, allocations still −28%): there the inbound
reach of `Identifier::is_empty` at depth 5 plus the handle closure's ancestry
is the whole single-repository graph (1,431 decodes for 1,396 records), so the
walk's extra decodes cost more than the index saves.

Equivalence: the same 242 answers, sha256
`40ec2e8e8d2d7741058c7dc00e2ecc3299cbbc327f89b7e4e3d965aec027f4af`,
identical to the baseline, and indexed == cold for the new binary.
