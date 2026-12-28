# Claims that agents write to the daemon

Harness: [`scripts/perf/claim-write-callgrind.py`](../../scripts/perf/claim-write-callgrind.py).
It serves a store with `eg daemon run` under callgrind and posts observations
to `POST /v1/records/ingest`. The counters cover `apply_write`, which the one
write worker of the daemon runs for each write. Wall-clock is not a counter
here.

```bash
cargo build --release --bin eg
scripts/perf/claim-write-callgrind.py <corpus-dir>
scripts/perf/claim-write-callgrind.py <corpus-dir> --sizes 100 --equivalence
```

Each store holds a `scan-history` of semver (100, 200 or 400 commits), scans of
itoa, serde_json and ripgrep, and 60 failures and 60 observations about semver
symbols. The pins are in `scripts/perf/tool-answers-callgrind.sh`.

| Write | What it posts |
| --- | --- |
| `plain` | a claim about a symbol of a plain scan, which no commit stamps |
| `cited` | a claim about a symbol of the history |
| `pinned` | the same with `as_of_commit` |
| `batch` | 20 claims about 20 symbols of the history |
| `place` | a claim about a path, a span and a commit, with no record ID |

`Check` is the instructions of `validate_and_synthesize_evidence_edges`, which
finds the version that a citation means. `Decoded` counts the records decoded
from the store.

## Baseline (trunk 2b8eddb)

| Store | Write | Instructions | Check | Check share | Decoded | Allocator calls |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| h100 | plain | 134,374,837 | 157,904 | 0.1% | 11 | 710,872 |
| h100 | cited | 2,479,925,872 | 2,333,707,247 | 94.1% | 72,073 | 1,942,981 |
| h100 | pinned | 2,478,200,637 | 2,339,552,590 | 94.4% | 72,075 | 1,857,242 |
| h100 | batch | 2,774,602,713 | 2,627,983,116 | 94.7% | 72,172 | 1,934,002 |
| h100 | place | 2,467,325,229 | 2,332,656,688 | 94.5% | 72,116 | 1,856,945 |
| h200 | plain | 144,815,062 | 159,644 | 0.1% | 11 | 781,359 |
| h200 | cited | 2,762,654,786 | 2,599,390,526 | 94.1% | 78,017 | 2,190,173 |
| h200 | pinned | 2,746,462,942 | 2,596,967,137 | 94.6% | 78,019 | 2,084,122 |
| h200 | batch | 3,179,200,517 | 3,022,418,213 | 95.1% | 78,116 | 2,201,766 |
| h200 | place | 2,741,521,140 | 2,596,184,015 | 94.7% | 78,060 | 2,082,133 |
| h400 | plain | 205,677,226 | 156,516 | 0.1% | 11 | 1,237,891 |
| h400 | cited | 4,691,583,972 | 4,430,683,637 | 94.4% | 117,520 | 3,749,895 |
| h400 | pinned | 4,659,597,625 | 4,445,211,637 | 95.4% | 117,522 | 3,568,826 |
| h400 | batch | 5,610,371,500 | 5,388,462,054 | 96.0% | 117,619 | 3,723,884 |
| h400 | place | 4,621,517,807 | 4,415,875,785 | 95.6% | 117,563 | 3,564,126 |

One claim about a symbol with history decodes every record of the store, to
learn at which commits that one symbol is live. This is 94% of the write, and it
grows with the store. A write makes the kept copy of the store out of date, so
the next claim reads the store again.
