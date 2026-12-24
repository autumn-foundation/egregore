# `eg refresh` after a one-file edit

Harness: [`scripts/perf/refresh-edit-callgrind.sh`](../../scripts/perf/refresh-edit-callgrind.sh).
It ingests a scan into a fresh store, builds the file cache with one refresh,
appends one function to one file, and profiles the refresh of that edit. This
is the loop `eg refresh --watch` runs on every save. Counters are callgrind
instructions, DHAT heap blocks and bytes, and `strace` byte sums. Wall-clock is
not a counter here.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/refresh-edit-callgrind.sh /tmp/corp/serde_json --file src/de.rs --dhat
scripts/perf/refresh-edit-callgrind.sh /tmp/corp/ripgrep --file crates/core/search.rs --dhat
```

The repositories are pinned in `scan-callgrind.sh`: ripgrep `3e85c6c`,
serde_json `fb0e084`. History catch-up is off (`--no-history`), so only the
tree refresh is measured.

## Baseline (trunk 4031dad plus #708, which makes it compile)

| Counter | serde_json | ripgrep |
| --- | ---: | ---: |
| instructions | 5,528,364,696 | 18,692,868,370 |
| heap blocks | 3,983,192 | 14,112,986 |
| heap bytes | 1,269,410,614 | 4,957,592,015 |
| peak heap bytes | 269,704,731 | 1,021,064,293 |
| bytes read | 35,198,456 | 108,664,740 |
| bytes written | 45,591,734 | 157,778,884 |

Where the instructions go, as direct callees of `refresh_once`:

| Step | serde_json | ripgrep |
| --- | ---: | ---: |
| open the store | 31.3% | 34.6% |
| incremental scan (cache load and save included) | 22.3% | 16.0% |
| ingest (nearly all of it proves records unchanged) | 14.2% | 16.6% |
| persist the indexes | 10.6% | 11.4% |
| parse the cache into a JSON tree to read `repository_id`, and drop it | 6.5% | 5.3% |
| copy every scanned record once more | 1.0% | 1.1% |

## Read one field, keep one copy of the records

`refresh_once` checks that the cache belongs to this repository before it
scans. It parsed the whole cache, every extracted record included, into a
`serde_json::Value` for that one string, and the scan then parsed the same file
again. `incremental::cached_repository_id` now reads the string and skips the
rest without building it. The refresh also takes the scanned records out of
the graph instead of copying them.

| Counter | serde_json | | ripgrep | |
| --- | ---: | ---: | ---: | ---: |
| instructions | 5,149,446,477 | −6.9% | 17,580,812,240 | −5.9% |
| heap blocks | 3,443,965 | −13.5% | 11,986,800 | −15.1% |
| heap bytes | 1,187,059,513 | −6.5% | 4,322,032,903 | −12.8% |
| peak heap bytes | 214,832,126 | −20.3% | 803,326,614 | −21.3% |

Bytes read and written do not change. The exported store and the cache hash
the same before and after on both repositories. Skipping over the cache text
still costs 1.6% of instructions on ripgrep (280M).

## Baseline (trunk 4a034ca)

| Counter | serde_json | ripgrep |
| --- | ---: | ---: |
| instructions | 5,356,859,239 | 18,007,496,134 |
| heap blocks | 3,540,466 | 11,933,626 |
| heap bytes | 1,234,283,792 | 4,463,150,656 |
| peak heap bytes | 219,802,954 | 824,064,976 |
| bytes read | 37,825,127 | 116,966,915 |
| bytes written | 47,829,347 | 167,016,519 |

A one-file edit still proves every other record unchanged. For each one the
sink rebuilds the stored record, then calls `GraphRecord::convergence_form` on
both sides, and each call clones the whole record to clear one or two
timestamps. Those clones are 12.6% of ripgrep's heap blocks and 11.5% of
serde_json's.

## Compare in place

`GraphRecord::converges_with` answers the same question on the record the sink
has just rebuilt and already owns: it copies the ignored stamps over from the
incoming record, then uses the ordinary `==`. Neither record is cloned.
`convergence_form` stays as the definition, and
`converges_with_agrees_with_the_convergence_form_on_every_pair` checks the two
against each other.

| Counter | serde_json | | ripgrep | |
| --- | ---: | ---: | ---: | ---: |
| instructions | 5,196,019,830 | −3.0% | 17,411,091,542 | −3.3% |
| heap blocks | 3,132,993 | −11.5% | 10,424,517 | −12.6% |
| heap bytes | 1,206,758,441 | −2.2% | 4,357,906,754 | −2.4% |
| peak heap bytes | 219,802,954 | 0% | 824,098,180 | 0% |

Bytes written do not change, and the exported store and the cache hash the
same before and after on both repositories.
