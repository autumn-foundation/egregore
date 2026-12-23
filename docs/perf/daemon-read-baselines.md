# Daemon query read baselines (Ledger)

Harness: [`scripts/perf/daemon-read-callgrind.sh`](../../scripts/perf/daemon-read-callgrind.sh).
Counters are valgrind callgrind instruction counts (`Ir`) collected inside
`handle_query` for one request against `eg daemon run`, so they do not depend
on machine load. Wall-clock is not a counter here.

## Workload

`egregored` answers every `POST /v1/query` verb by reading the whole store
under the shared sink read lock (`ServerState::sink`). The single write worker
takes the same lock exclusively for every ingest, so every instruction a reader
runs under the guard is time the writer waits, and with a writer queued, every
later reader waits too.

Over a `scan-history` ingest, the current-state read
(`EmbeddedAletheiaSink::read_all_records`) is the physical store read plus a
rebuild of every commit's full state from the stored deltas
(`history_delta::materialize_in_store_order`). The rebuild is a pure function
of the records the physical read returned.

Fixture (one embedded store per size, one ingest per source):

| size | sources | graph lines ingested |
| --- | --- | --- |
| h50 | semver `scan-history --max-commits 50` + itoa + serde_json scans | 18,070 |
| h100 | semver `scan-history --max-commits 100` + itoa + serde_json scans | 21,749 |
| h300 | semver `scan-history --max-commits 300` + itoa + serde_json scans | 37,932 |

Pins: itoa `9339ca9`, semver `280ebcb`, serde_json `fb0e084`.

Verbs: `symbol_by_name` (`load_all_records_for_verb`, shared by seven verbs)
and `observations_for_symbol` (`load_cross_domain_records`, shared by four),
both for `eval::matches_req`.

Columns: `Ir` whole request; `phys_ir` inclusive Ir of
`read_all_records_physical`; `mat_ir` inclusive Ir of
`materialize_in_store_order_with`; `guard_ir` Ir executed while the sink read
guard is held; `allocs` calls into `__rust_alloc`.

## Baseline (trunk 26523ac)

The rebuild runs inside `sink.read_all_records()`, under the guard.

| size | verb | Ir | phys_ir | mat_ir | guard_ir | guard share | allocs |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| h50 | symbol | 2,819,570,107 | 678,818,363 | 1,520,604,304 | 2,199,422,667 | 78.0% | 2,634,048 |
| h50 | obs | 3,390,208,648 | 679,195,375 | 1,520,618,769 | 2,199,814,144 | 64.9% | 2,672,407 |
| h100 | symbol | 5,009,432,075 | 824,786,637 | 3,008,874,098 | 3,833,660,735 | 76.5% | 4,897,205 |
| h100 | obs | 6,063,581,727 | 824,841,085 | 3,009,232,059 | 3,834,073,144 | 63.2% | 4,946,865 |
| h300 | symbol | 12,972,499,973 | 1,488,070,721 | 8,335,709,371 | 9,823,780,092 | 75.7% | 12,858,592 |
| h300 | obs | 15,878,888,287 | 1,489,761,485 | 8,335,646,243 | 9,825,407,728 | 61.9% | 12,953,088 |

Equivalence sha256 (every answer of five requests per size, snapshot masked):
`d90263b732a1f7f59f878bc1a32dfba361d62a2624aa5dea07e8de657ddc770b`.

## After: rebuild after the guard is released

First version of the change (on trunk 26523ac): `load_all_records_for_verb`
(current-state branch) and `load_cross_domain_records` read through a daemon
helper whose guard covered `read_all_records_physical` only;
`EmbeddedAletheiaSink::current_state_from_physical` (the same function
`read_all_records` applies) ran after `drop(sink)`.

| size | verb | Ir | phys_ir | mat_ir | guard_ir | guard share | guard_ir Δ | allocs |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| h50 | symbol | 2,820,432,356 | 679,631,038 | 1,520,658,518 | 679,631,038 | 24.1% | −69.1% | 2,634,048 |
| h50 | obs | 3,388,841,432 | 677,814,359 | 1,520,657,989 | 677,814,359 | 20.0% | −69.2% | 2,672,407 |
| h100 | symbol | 5,009,724,459 | 824,962,041 | 3,008,996,668 | 824,962,041 | 16.5% | −78.5% | 4,897,205 |
| h100 | obs | 6,064,331,924 | 824,611,982 | 3,009,313,206 | 824,611,982 | 13.6% | −78.5% | 4,946,865 |
| h300 | symbol | 12,972,658,272 | 1,489,141,869 | 8,335,582,164 | 1,489,141,869 | 11.5% | −84.8% | 12,858,592 |
| h300 | obs | 15,878,710,303 | 1,489,270,601 | 8,335,557,357 | 1,489,270,601 | 9.4% | −84.8% | 12,953,088 |

Scaling: from h50 to h300 the guard-held work grew 4.47× before
(2.20G → 9.82G, with the rebuilt commit copies) and 2.19× after
(0.68G → 1.49G, with the stored records). Whole-request Ir and allocations are
unchanged (±0.05%): the same work runs, outside the lock.

Equivalence sha256: `d90263b732a1f7f59f878bc1a32dfba361d62a2624aa5dea07e8de657ddc770b`,
identical to the baseline.

## Re-measured on trunk f6adc22 (store snapshots, #646)

Trunk now keeps one full read per write generation (`StoreSnapshots`), shared
by every query and by the write path's evidence checks. The read that fills a
snapshot still ran `read_all_records` under the store lock. The change now
sits inside `StoreSnapshots::all_records`: the snapshot's `read` returns the
stored records under the lock, and the rebuild runs after the lock is
released, while the snapshot slot stays held so callers at one generation
still share one read. The write path's own snapshot reads get the same split.

Each harness request goes to a freshly started daemon, so every request below
fills the snapshot (the case that holds the lock). Release inlining folds the
snapshot read into `load_all_records_for_verb`, so `guard_ir` is attributed
from the source (`rebuild_under_guard` in the harness); the unit test
`a_store_snapshot_rebuilds_history_after_releasing_the_store_lock` proves the
lock is free during the rebuild.

| size | verb | guard_ir trunk f6adc22 | guard_ir branch | Δ | request Ir trunk → branch | allocs |
| --- | --- | ---: | ---: | ---: | --- | --- |
| h50 | symbol | 2,186,285,358 | 663,919,245 | −69.6% | 3.220G → 3.218G | 4,319,986 → 4,319,986 |
| h50 | obs | 2,186,722,606 | 664,934,432 | −69.6% | 3.821G → 3.821G | 4,358,345 → 4,358,345 |
| h100 | symbol | 3,817,208,438 | 806,803,070 | −78.9% | 5.783G → 5.783G | 8,124,882 → 8,124,882 |
| h100 | obs | 3,817,499,890 | 806,658,447 | −78.9% | 6.896G → 6.895G | 8,174,542 → 8,174,542 |
| h300 | symbol | 9,797,403,346 | 1,457,569,402 | −85.1% | 15.024G → 15.022G | 21,442,768 → 21,442,768 |
| h300 | obs | 9,797,561,409 | 1,456,043,076 | −85.1% | 18.089G → 18.085G | 21,537,264 → 21,537,264 |

Equivalence sha256, trunk f6adc22 and branch:
`d90263b732a1f7f59f878bc1a32dfba361d62a2624aa5dea07e8de657ddc770b` (unchanged
from the first baseline).

## After: head view and partial rebuilds (#638, ADR 0020)

The daemon keeps the stored records and their head view per write generation,
and rebuilds only the records or commits a past-commit request names. Every
harness request goes to a freshly started daemon, so each one below is the
first read after a write, the case the kept snapshot of #646 did not help.
Trunk is dfff906. `mat_ir` on the branch is `StoreHistory::of` plus
`StoreHistory::rebuild`. The third verb, `at`, is `symbol_at_commit` 20 commits
before HEAD.

| size | verb | request Ir trunk → branch | Δ | mat_ir trunk → branch | allocs trunk → branch |
| --- | --- | --- | ---: | --- | --- |
| h50 | symbol | 3.217G → 1.113G | −65.4% | 1.516G → 0.220G | 4,319,985 → 1,047,182 |
| h50 | obs | 3.814G → 1.229G | −67.8% | 1.516G → 0.219G | 4,358,344 → 1,087,809 |
| h50 | at | 3.216G → 0.742G | −76.9% | 1.517G → 0.008G | 4,316,373 → 601,562 |
| h100 | symbol | 5.780G → 1.313G | −77.3% | 3.006G → 0.254G | 8,124,881 → 1,231,275 |
| h100 | obs | 6.889G → 1.427G | −79.3% | 3.005G → 0.254G | 8,174,541 → 1,271,933 |
| h100 | at | 5.777G → 0.909G | −84.3% | 3.006G → 0.012G | 8,117,568 → 763,088 |
| h300 | symbol | 15.021G → 2.209G | −85.3% | 8.335G → 0.400G | 21,442,767 → 2,027,106 |
| h300 | obs | 18.077G → 2.310G | −87.2% | 8.335G → 0.401G | 21,537,263 → 2,067,691 |
| h300 | at | 15.012G → 1.665G | −88.9% | 8.335G → 0.034G | 21,421,394 → 1,465,483 |

`guard_ir` equals `phys_ir` on both sides and does not change (1.46G at h300):
the store lock is held for the store read alone.

Scaling: from h50 to h300 the request grew by 11.8G instructions on trunk and
by 1.1G on the branch, of which the store read is 0.8G. What is left of the
rebuild grows with the stored records, not with commits times tree size.

Answers: `symbol_at_commit`, pinned and as-of `locate`, pinned
`tests_for_symbol`, and `symbol_by_name` with `all_history: true` (trunk ignores
the parameter and always answers so) are byte-identical at the three sizes, with
`snapshot` and `corpus_mode` masked: sha256
`97412b5764412a122110d84a406c0ffbdf55b2990c8ec84aae77da386184ab4c`. The
unpinned answers changed on purpose: `symbol_by_name` for a live symbol returns
1 row instead of 1 per commit, and `file_defines` returns the 9 symbols of
`src/eval.rs` instead of none.
