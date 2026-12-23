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
