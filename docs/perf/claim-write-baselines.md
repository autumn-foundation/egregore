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
| `resent` | `batch` again, which the store holds already |
| `place` | a claim about a path, a span and a commit, with no record ID |
| `kept` | `cited`, right after a question that read the whole store, which the daemon keeps until the next write |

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

## Read the cited symbol and the commits only

The state of one record at each commit follows from its own stored versions and
from the delta chain, which is in the `Commit` nodes. So a citation by record ID
now reads its targets, every `Commit` node and the repository of each, once for
the batch (`EmbeddedAletheiaSink::read_with_commits`).

These still read every record: a retraction, a link by place (`place`), and a
store in which two repositories share a commit, because only the edges of the
whole store then tell whose a record is.

| Store | Write | Instructions | | Decoded | Allocator calls |
| --- | --- | ---: | ---: | ---: | ---: |
| h100 | cited | 2,479,925,872 → 180,536,775 | −92.7% | 72,073 → 217 | 1,942,981 → 237,021 |
| h100 | pinned | 2,478,200,637 → 172,775,632 | −93.0% | 72,075 → 217 | 1,857,242 → 151,233 |
| h100 | batch | 2,774,602,713 → 290,452,084 | −89.5% | 72,172 → 434 | 1,934,002 → 233,059 |
| h100 | plain | 134,374,837 → 134,330,045 | 0.0% | 11 → 11 | 710,872 → 710,872 |
| h100 | place | 2,460,382,144 → 2,452,824,824 | −0.3% | 72,070 → 72,070 | 2,513,211 → 2,513,211 |
| h100 | kept | 171,706,680 → 170,863,503 | −0.5% | | |
| h200 | cited | 2,762,654,786 → 219,963,005 | −92.0% | 78,017 → 418 | 2,190,173 → 287,865 |
| h200 | pinned | 2,746,462,942 → 205,642,582 | −92.5% | 78,019 → 418 | 2,084,122 → 181,768 |
| h200 | batch | 3,179,200,517 → 408,113,727 | −87.2% | 78,116 → 655 | 2,201,766 → 305,331 |
| h200 | plain | 144,815,062 → 144,749,735 | 0.0% | 11 → 11 | 781,359 → 781,359 |
| h200 | place | 2,716,945,327 → 2,711,685,238 | −0.2% | 78,014 → 78,014 | 2,812,297 → 2,812,297 |
| h200 | kept | 192,485,039 → 192,588,843 | +0.1% | | |
| h400 | cited | 4,691,583,972 → 394,068,044 | −91.6% | 117,520 → 822 | 3,749,895 → 482,534 |
| h400 | pinned | 4,659,597,625 → 347,205,976 | −92.5% | 117,522 → 822 | 3,568,826 → 301,406 |
| h400 | batch | 5,610,371,500 → 717,174,980 | −87.2% | 117,619 → 1,171 | 3,723,884 → 466,530 |
| h400 | plain | 205,677,226 → 205,603,628 | 0.0% | 11 → 11 | 1,237,891 → 1,237,891 |
| h400 | place | 4,618,531,539 → 4,618,552,000 | 0.0% | 117,517 → 117,517 | 4,733,515 → 4,733,515 |
| h400 | kept | 322,701,790 → 321,466,254 | −0.4% | | |

`kept` has no call counts: those of the question before it are in the same dump.

What it does not improve:

- The cost of a claim still grows with the number of commits: each `Commit` node
  is decoded, and the chain is built from them. At 400 commits this is a third
  of the write.
- `plain` shows what is left on every write: `build_edge_index` reads every edge
  of the store to index them, also for a write of four records.

The harness posted 985 writes to four stores, before and after: h100, one with a
file that refreshes deleted and restored and with an evicted repository, one
with a fork that shares its commits, and one with history as versions. They cite
symbols, files, commits and repositories, with no pin and with pins to three
commits, a commit and a target that are not there, and a batch that writes a
newer version of what it cites. Every fifth write follows a question that reads
the store. All answers, and all records of the stores after them, are
byte-identical (sha256 `bfd36d41…`).

## Baseline of the edge index (trunk e4fb2a4, AletheiaDB 0.6.0)

`Edges` counts the edges read from the engine (`AletheiaDB::get_edge`). `resent`
is `batch` posted a second time, as a feed does when it catches up: the store
holds all of it.

| Store | Write | Instructions | Edges | Decoded | Allocator calls |
| --- | --- | ---: | ---: | ---: | ---: |
| h100 | plain | 130,235,947 | 54,496 | 11 | 697,408 |
| h100 | cited | 175,671,170 | 54,797 | 217 | 232,543 |
| h100 | pinned | 168,607,179 | 54,798 | 217 | 148,113 |
| h100 | batch | 283,382,521 | 54,818 | 434 | 229,839 |
| h100 | resent | 276,816,757 | 54,878 | 472 | 220,531 |
| h100 | place | 2,425,896,677 | 163,444 | 70,759 | 1,825,976 |
| h100 | kept | 162,005,969 | | | |
| h200 | plain | 140,772,015 | 58,827 | 11 | 767,755 |
| h200 | cited | 214,966,606 | 59,428 | 418 | 276,323 |
| h200 | pinned | 200,903,054 | 59,429 | 418 | 178,563 |
| h200 | batch | 392,347,853 | 59,449 | 655 | 310,187 |
| h200 | resent | 381,675,476 | 59,509 | 693 | 298,976 |
| h200 | place | 2,697,996,460 | 176,437 | 76,695 | 2,050,756 |
| h200 | kept | 174,918,327 | | | |
| h400 | plain | 200,470,110 | 82,538 | 11 | 1,223,101 |
| h400 | cited | 387,092,620 | 83,739 | 822 | 477,956 |
| h400 | pinned | 340,609,171 | 83,740 | 822 | 301,568 |
| h400 | batch | 692,547,025 | 83,760 | 1,171 | 461,240 |
| h400 | resent | 682,187,420 | 83,820 | 1,209 | 450,718 |
| h400 | place | 4,595,143,707 | 247,568 | 116,220 | 3,533,435 |
| h400 | kept | 268,949,483 | | | |

Every write reads every edge of the store. `write_chunk_bulk_pass`, where
`build_edge_index` does it, is 86.9% of `plain`, 66.9% of `cited`, 43.2% of
`batch` and 41.8% of `resent` at h100.

## Classify an edge through the open store's index

An open store already holds every edge by record ID (`edge_ids_by_record`), and
each write keeps it exact. A bulk write now compares an edge with those of its
ID, as a write of one record does, so `build_edge_index` is gone.

| Store | Write | Instructions | | Edges | Decoded | Allocator calls |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| h100 | plain | 130,235,947 → 1,141,218 | −99.1% | 54,496 → 1 | 11 → 11 | |
| h100 | cited | 175,671,170 → 41,341,748 | −76.5% | 54,797 → 301 | 217 → 217 | 232,543 → 110,636 |
| h100 | pinned | 168,607,179 → 33,703,692 | −80.0% | 54,798 → 301 | 217 → 217 | 148,113 → 26,205 |
| h100 | batch | 283,382,521 → 147,294,233 | −48.0% | 54,818 → 320 | 434 → 434 | 229,839 → 107,886 |
| h100 | resent | 276,816,757 → 145,727,393 | −47.4% | 54,878 → 360 | 472 → 472 | 220,531 → 98,575 |
| h100 | place | 2,425,896,677 → 2,301,752,394 | −5.1% | 163,444 → 108,926 | 70,759 → 70,759 | 1,825,976 → 1,710,314 |
| h100 | kept | 162,005,969 → 16,903,382 | −89.6% | | | |
| h200 | plain | 140,772,015 → 1,124,855 | −99.2% | 58,827 → 1 | 11 → 11 | |
| h200 | cited | 214,966,606 → 69,145,069 | −67.8% | 59,428 → 601 | 418 → 418 | 276,323 → 145,021 |
| h200 | pinned | 200,903,054 → 55,251,217 | −72.5% | 59,429 → 601 | 418 → 418 | 178,563 → 47,260 |
| h200 | batch | 392,347,853 → 243,030,271 | −38.1% | 59,449 → 620 | 655 → 655 | 310,187 → 178,280 |
| h200 | resent | 381,675,476 → 240,023,489 | −37.1% | 59,509 → 660 | 693 → 693 | 298,976 → 167,625 |
| h200 | place | 2,697,996,460 → 2,549,652,664 | −5.5% | 176,437 → 117,588 | 76,695 → 76,695 | 2,050,756 → 1,926,400 |
| h200 | kept | 174,918,327 → 25,488,693 | −85.4% | | | |
| h400 | plain | 200,470,110 → 1,115,095 | −99.4% | 82,538 → 1 | 11 → 11 | |
| h400 | cited | 387,092,620 → 177,009,460 | −54.3% | 83,739 → 1,201 | 822 → 822 | 477,956 → 294,949 |
| h400 | pinned | 340,609,171 → 129,359,284 | −62.0% | 83,740 → 1,201 | 822 → 822 | 301,568 → 118,557 |
| h400 | batch | 692,547,025 → 480,772,553 | −30.6% | 83,760 → 1,220 | 1,171 → 1,171 | 461,240 → 278,184 |
| h400 | resent | 682,187,420 → 476,294,985 | −30.2% | 83,820 → 1,260 | 1,209 → 1,209 | 450,718 → 267,659 |
| h400 | place | 4,595,143,707 → 4,391,167,368 | −4.4% | 247,568 → 165,008 | 116,220 → 116,220 | 3,533,435 → 3,363,306 |
| h400 | kept | 268,949,483 → 58,288,016 | −78.3% | | | |

A plain claim no longer grows with the store. Calls outside `apply_write` are in
the first dump too, so `plain` has no count of allocator calls.

What it does not improve:

- `place` still reads every record (see above), and that is nearly all of it.
- The rest of `cited` is the commit chain, which grows with the history.
- `eg ingest` opens the store for each call, and that costs far more: a fresh
  ingest of the 100-commit history takes 0.4% fewer instructions, the same
  ingest again 0.5% fewer, and five stored records into h100 1.4% fewer.

The harness posted 990 writes to the four stores above, before and after. All
answers, and all records of the stores after them, are byte-identical (sha256
`7388fc7a…`). Stores that the new binary built from the same graphs gave the
same bytes too, but for the churn store: its refreshes stamp the time, and hash
it into the IDs of their tombstones. With both masked, its records are the same.

One answer changed on purpose. `build_edge_index` left out edges that start at a
symbol of a versioned history (`eg ingest --history-versions`). A batch that
brought such an edge again wrote it again each time. It is now `unchanged`, as a
write of that one record was before.
