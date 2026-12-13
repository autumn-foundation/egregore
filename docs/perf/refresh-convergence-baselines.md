# Repeated no-change `eg refresh`: write amplification and read cost

Harness: [`scripts/perf/refresh-convergence-callgrind.sh`](../../scripts/perf/refresh-convergence-callgrind.sh)
(issue #553). The query instruction counts come from a valgrind callgrind
profile, and record and byte counts are read straight off the store, so none
of these numbers depends on machine load. Wall-clock is not a counter here.

Workload: serde-rs/json `fb0e084` (73 indexed Rust files; `eg scan` emits
11,864 records: 3,710 nodes and 8,154 edges) is scanned and ingested into a
fresh embedded store. Then `eg refresh` runs 11 times with **no source
change**. Refresh 1 builds the incremental cache.

```bash
git clone https://github.com/serde-rs/json /tmp/w/sj && git -C /tmp/w/sj checkout fb0e084
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/refresh-convergence-callgrind.sh /tmp/w/sj --eg target/release/eg
```

Counters: `records_added` = growth in the `eg export` record count, which
counts every physical version; `bytes_written` = summed
`write`/`pwrite64`/`writev`/`pwritev` return values under `strace -f`;
`query_Ir` = callgrind instructions of
`eg query symbol Value --data-dir <copy>`; `query_sha` = sha256 prefix of
that query's stdout.

## Baseline (trunk 0d7afd6)

| After refresh | stored records | store bytes | query_Ir | query_sha |
| ---: | ---: | ---: | ---: | --- |
| 1 | 23,724 | 43,260,887 | 3,140,420,502 | `3aff2c6397648585` |
| 6 | 42,274 | 76,163,536 | 5,738,895,453 | `3aff2c6397648585` |
| 11 | 60,824 | 108,596,169 | 7,660,378,899 | `3aff2c6397648585` |

| Refresh | rebuilt files | records added | bytes written |
| ---: | ---: | ---: | ---: |
| 1 (cold) | 73 | 11,862 | 58,179,812 |
| 2 | 0 | 3,710 | 52,759,647 |
| 3 | 0 | 3,710 | 54,492,670 |
| 4 | 0 | 3,710 | 56,225,618 |
| 5 | 0 | 3,710 | 60,778,020 |
| 6 | 0 | 3,710 | 62,980,876 |
| 7 | 0 | 3,710 | 65,183,706 |
| 8 | 0 | 3,710 | 67,386,558 |
| 9 | 0 | 3,710 | 69,589,410 |
| 10 | 0 | 3,710 | 71,792,262 |
| 11 | 0 | 3,710 | 73,995,092 |

Every no-change refresh writes a new version of **every node** (3,710 of
3,710). Two consecutive versions differ only in `producer.producer_started_at`
and `valid_time`, because current-tree nodes carry the scan's wall-clock
instant as `valid_time` (`valid_time_source: "inferred_from_transaction_time"`)
and the adapter's unchanged check clears only the producer start time. The
answer never changes (same `query_sha`). The cost of producing it does: +144%
instructions after 10 no-change refreshes, mostly engine open restoring the
extra historical versions. Edges carry no inferred `valid_time` and converge.

Refresh 1 re-versions every record once, edges included, because
`producer_kind` changes from `code_graph_extractor` to `incremental_cache`.
That is a real provenance change and stays.

## After (issue #553 fix: `GraphRecord::convergence_form`)

The unchanged check clears a node's inferred `valid_time` along with the
producer start time. Same harness, same fixture:

| After refresh | stored records | store bytes | query_Ir | query_sha |
| ---: | ---: | ---: | ---: | --- |
| 1 | 23,724 | 43,260,887 | 3,142,852,662 | `3aff2c6397648585` |
| 6 | 23,770 | 43,324,308 | 3,149,255,064 | `3aff2c6397648585` |
| 11 | 23,815 | 43,386,724 | 3,153,605,580 | `3aff2c6397648585` |

| Refresh | rebuilt files | records added | bytes written |
| ---: | ---: | ---: | ---: |
| 1 (cold) | 73 | 11,862 | 58,179,812 |
| 2 | 0 | 10 | 45,615,354 |
| 3 to 11 | 0 | 9 each | 45,623,968 to 45,698,422 |

| Counter, after 11 refreshes | trunk | fix | delta |
| --- | ---: | ---: | ---: |
| records added per no-change refresh | 3,710 | 9 | −99.8% |
| stored records | 60,824 | 23,815 | −60.8% |
| store bytes | 108,596,169 | 43,386,724 | −60.0% |
| `query symbol Value` Ir | 7,660,378,899 | 3,153,605,580 | −58.8% |
| bytes written by refresh 11 | 73,995,092 | 45,698,422 | −38.2% |

The 9 records a no-change refresh still writes on serde_json: the `Repository`
and `ScanCoverage` nodes, whose content really changes every scan, plus 7
versions of three nodes (two `Import`, one `Module`) whose stable ID one scan
emits two or three times with different content (issue #553, side
observation). Those copies replace each other on every ingest, on trunk too.
Refresh 1 is unchanged: the producer-kind change re-versions every record once.
The rest of what a no-change refresh writes (~45.6 MB) is the full index
snapshot, persisted twice (issue #553, second finding).
