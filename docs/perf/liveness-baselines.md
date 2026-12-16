# Liveness gate baselines (Ledger)

Harness: `scripts/perf/liveness-callgrind.sh` (valgrind callgrind, deterministic
instruction and call counts; wall-clock is not a counter here).

## Workload

Six `--graph` query lanes (`who-imports crate::identifier`, `context Version`,
`deps Version`, `symbol Version`, `unreferenced`, `cycles`) over four
multi-repository scan graphs, cold-scanned (no `.idx` sidecar):

| graph | records | tombstones | contents |
| --- | ---: | ---: | --- |
| r1 | 1,396 | 0 | semver 280ebcb |
| r2 | 13,260 | 0 | semver + serde_json fb0e084 |
| r4 | 60,915 | 0 | itoa 9339ca9 + semver + serde_json + ripgrep 3e85c6c |
| churn | 102,885 | 1,940 | itoa + semver + serde_json, ripgrep 72a1303 (3e85c6c~300), one tombstone per ID the newer scan dropped, ripgrep 3e85c6c |

`context`, `deps` over r4/churn answer `ambiguous` (rc 1): `Version` exists in
two repositories there. That is still a full answer path.

Columns: `Ir` total instructions; `Liveness::new Ir` inclusive instructions
under `query::liveness::Liveness::new`; `builds` calls into it per answer;
`allocs` calls into `__rust_alloc`.

## Baseline (trunk 0463701)

| lane | graph | rc | Ir | Liveness::new Ir | share | builds | allocs |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| who-imports | r1 | 0 | 69,213,454 | 7,873,602 | 11.4% | 3 | 55,136 |
| who-imports | r2 | 0 | 570,144,058 | 90,850,002 | 15.9% | 3 | 465,273 |
| who-imports | r4 | 0 | 2,560,740,643 | 473,561,500 | 18.5% | 3 | 1,952,569 |
| who-imports | churn | 0 | 3,793,869,885 | 618,744,293 | 16.3% | 3 | 2,653,503 |
| context | r1 | 0 | 87,979,085 | 15,757,115 | 17.9% | 6 | 59,665 |
| context | r2 | 0 | 772,179,448 | 181,465,425 | 23.5% | 6 | 506,764 |
| context | r4 | 1 | 2,109,215,652 | 315,964,693 | 15.0% | 2 | 1,920,542 |
| context | churn | 1 | 3,233,569,397 | 459,011,460 | 14.2% | 2 | 2,623,275 |
| deps | r1 | 0 | 75,635,676 | 13,119,746 | 17.3% | 5 | 55,274 |
| deps | r2 | 0 | 646,646,781 | 151,257,606 | 23.4% | 5 | 469,858 |
| deps | r4 | 1 | 2,361,141,836 | 631,169,658 | 26.7% | 4 | 1,956,056 |
| deps | churn | 1 | 3,483,462,789 | 778,487,413 | 22.3% | 4 | 2,657,493 |
| symbol | r1 | 0 | 76,564,877 | 10,495,566 | 13.7% | 4 | 54,711 |
| symbol | r2 | 0 | 643,663,544 | 121,267,173 | 18.8% | 4 | 464,077 |
| symbol | r4 | 0 | 2,976,783,567 | 631,792,230 | 21.2% | 4 | 1,957,342 |
| symbol | churn | 0 | 4,446,167,790 | 917,850,703 | 20.6% | 4 | 2,663,938 |
| unreferenced | r1 | 0 | 68,530,325 | 7,873,692 | 11.5% | 3 | 37,563 |
| unreferenced | r2 | 0 | 955,973,936 | 90,951,816 | 9.5% | 3 | 482,611 |
| unreferenced | r4 | 0 | 12,117,270,574 | 473,974,612 | 3.9% | 3 | 5,300,490 |
| unreferenced | churn | 0 | 34,017,080,683 | 688,511,927 | 2.0% | 3 | 14,522,071 |
| cycles | r1 | 0 | 70,708,731 | 7,873,919 | 11.1% | 3 | 54,731 |
| cycles | r2 | 0 | 593,859,642 | 90,850,176 | 15.3% | 3 | 464,868 |
| cycles | r4 | 0 | 2,681,732,286 | 473,561,547 | 17.7% | 3 | 1,954,873 |
| cycles | churn | 0 | 3,939,081,681 | 618,744,168 | 15.7% | 3 | 2,655,807 |

dhat (`context Version`): r4 1,115,119,268 bytes in 1,941,982 blocks; churn
1,820,185,744 bytes in 2,659,910 blocks.

Every lane builds the liveness view 2 to 6 times per answer
(`RepositoryIndex::build`, `as_of::worktree_retired_code_ids`, the lane), and
each build inserts every record ID into four `BTreeMap`s, although only an ID
that carries a tombstone can ever be reported deleted.

## After: tombstone-first build, lazy version maps

`Liveness::new` now collects tombstones first and records `last_write` /
`has_temporal` only for tombstoned IDs (hashed, lookup-only); the per-kind
`last_edge_write` / `last_node_write` maps are built on first use. Same harness,
same fixtures, same answers (rc and builds per answer unchanged):

| lane | graph | Ir before | Ir after | Δ Ir | Liveness::new Ir before → after | Δ | allocs before → after |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| who-imports | r1 | 69,213,454 | 61,757,397 | -10.8% | 7,873,602 → 29,598 | -99.6% | 55,136 → 54,040 |
| who-imports | r2 | 570,144,058 | 501,068,474 | -12.1% | 90,850,002 → 278,371 | -99.7% | 465,273 → 455,171 |
| who-imports | r4 | 2,560,740,643 | 2,136,992,531 | -16.5% | 473,561,500 → 1,278,125 | -99.7% | 1,952,569 → 1,906,473 |
| who-imports | churn | 3,793,869,885 | 3,360,776,840 | -11.4% | 618,744,293 → 116,794,763 | -81.1% | 2,653,503 → 2,607,543 |
| context | r1 | 87,979,085 | 75,465,839 | -14.2% | 15,757,115 → 59,196 | -99.6% | 59,665 → 57,844 |
| context | r2 | 772,179,448 | 647,672,914 | -16.1% | 181,465,425 → 556,000 | -99.7% | 506,764 → 490,130 |
| context | r4 | 2,109,215,652 | 1,848,439,641 | -12.4% | 315,964,693 → 852,998 | -99.7% | 1,920,542 → 1,892,250 |
| context | churn | 3,233,569,397 | 2,939,549,633 | -9.1% | 459,011,460 → 90,177,280 | -80.4% | 2,623,275 → 2,595,430 |
| deps | r1 | 75,635,676 | 63,573,687 | -15.9% | 13,119,746 → 49,330 | -99.6% | 55,274 → 53,494 |
| deps | r2 | 646,646,781 | 526,149,668 | -18.6% | 151,257,606 → 463,457 | -99.7% | 469,858 → 453,503 |
| deps | r4 | 2,361,141,836 | 1,774,197,702 | -24.9% | 631,169,658 → 1,703,252 | -99.7% | 1,956,056 → 1,892,156 |
| deps | churn | 3,483,462,789 | 2,909,101,277 | -16.5% | 778,487,413 → 143,410,668 | -81.6% | 2,657,493 → 2,593,418 |
| symbol | r1 | 76,564,877 | 66,358,562 | -13.3% | 10,495,566 → 39,464 | -99.6% | 54,711 → 53,203 |
| symbol | r2 | 643,663,544 | 528,819,115 | -17.8% | 121,267,173 → 371,656 | -99.7% | 464,077 → 450,126 |
| symbol | r4 | 2,976,783,567 | 2,389,310,981 | -19.7% | 631,792,230 → 1,705,996 | -99.7% | 1,957,342 → 1,893,442 |
| symbol | churn | 4,446,167,790 | 3,771,154,637 | -15.2% | 917,850,703 → 180,376,652 | -80.3% | 2,663,938 → 2,601,469 |
| unreferenced | r1 | 68,530,325 | 61,941,232 | -9.6% | 7,873,692 → 29,598 | -99.6% | 37,563 → 36,607 |
| unreferenced | r2 | 955,973,936 | 883,607,303 | -7.6% | 90,951,816 → 278,742 | -99.7% | 482,611 → 473,954 |
| unreferenced | r4 | 12,117,270,574 | 11,765,359,144 | -2.9% | 473,974,612 → 1,279,497 | -99.7% | 5,300,490 → 5,261,710 |
| unreferenced | churn | 34,017,080,683 | 33,630,918,167 | -1.1% | 688,511,927 → 135,265,580 | -80.4% | 14,522,071 → 14,483,693 |
| cycles | r1 | 70,708,731 | 64,125,421 | -9.3% | 7,873,919 → 29,598 | -99.6% | 54,731 → 53,775 |
| cycles | r2 | 593,859,642 | 521,329,405 | -12.2% | 90,850,176 → 278,371 | -99.7% | 464,868 → 456,211 |
| cycles | r4 | 2,681,732,286 | 2,323,813,728 | -13.3% | 473,561,547 → 1,278,125 | -99.7% | 1,954,873 → 1,916,093 |
| cycles | churn | 3,939,081,681 | 3,562,951,980 | -9.5% | 618,744,168 → 116,797,574 | -81.1% | 2,655,807 → 2,617,163 |

dhat (`context Version`): r4 1,115,119,268 → 1,106,844,211 bytes (−0.7%),
1,941,982 → 1,913,690 blocks (−1.5%); churn 1,820,185,744 → 1,812,866,647 bytes,
2,659,910 → 2,632,065 blocks (−1.0%).

On a tombstone-free graph the gate drops from about 1,900 to about 7
instructions per record per build. Over the churn graph it still hashes every
write against the 1,940 tombstoned IDs (about 380 instructions per record per
build). `unreferenced` is dominated by its own reachability work, so its whole-
answer change is small.

Equivalence: `equivalence.txt` (1,046,114 lines: 25 query answers over r4 and
churn including deleted-symbol rows, `validate`, dry-run ingest, an embedded
ingest of churn and six `--data-dir` answers) has sha256
`14ef0d9a98f6753280602de6362bcd3ad1da85a15b1808878f95c50afab39989` for both
binaries.
