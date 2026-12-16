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
