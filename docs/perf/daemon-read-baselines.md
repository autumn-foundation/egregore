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

`load_all_records_for_verb` (current-state branch) and
`load_cross_domain_records` now read through the daemon's
`read_current_records`: the guard covers `read_all_records_physical` only, and
`EmbeddedAletheiaSink::current_state_from_physical` (the same function
`read_all_records` applies) runs after `drop(sink)`.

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
