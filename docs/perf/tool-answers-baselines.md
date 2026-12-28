# Tool answers of the daemon

Harness: [`scripts/perf/tool-answers-callgrind.sh`](../../scripts/perf/tool-answers-callgrind.sh).
It serves a store with `eg daemon run` under callgrind and asks the questions
that `eg serve` and `eg mcp` ask for their read tools (ADR 0024). Counters are
callgrind instructions, engine reads (calls to get one node or edge, or to list
the edges of one node) and allocator calls. Wall-clock is not a counter here.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/tool-answers-callgrind.sh <corpus-dir>
```

Each store holds a `scan-history` of semver (100, 200 or 400 commits), scans of
itoa, serde_json and ripgrep, one log with 40 error signatures, and 60 failures
and 60 observations about semver symbols. The pins are in the script. The graph
files of the largest store hold 119,095 records.

`freshness` and `again` are two `freshness_basis` calls with no write between.
Every `search_code`, `store_freshness` and explorer call asks for one, to stamp
its answer.

## Baseline (trunk 9da9516)

| Store | Question | Instructions | Walk | Read | Engine reads | Allocator calls |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| h100 | freshness | 76,589,142 | 4,072,797 | 50,647,189 | 4,334 | 48,891 |
| h100 | again | 76,632,239 | 4,077,617 | 50,674,961 | 4,334 | 48,891 |
| h100 | context | 366,417,265 | 127,192,275 | 154,226,333 | 112,930 | 203,817 |
| h100 | failures | 349,308,369 | 127,203,509 | 154,079,596 | 112,930 | 199,743 |
| h100 | radius | 396,197,778 | 132,044,634 | 166,516,077 | 116,331 | 230,127 |
| h100 | at | 93,646,250 | 10,670,147 | 50,812,534 | 12,116 | 60,057 |
| h200 | freshness | 107,174,511 | 5,644,047 | 67,654,618 | 6,054 | 72,785 |
| h200 | again | 107,087,054 | 5,637,505 | 67,641,416 | 6,054 | 72,785 |
| h200 | context | 421,687,721 | 128,510,318 | 186,098,890 | 116,733 | 243,537 |
| h200 | failures | 403,013,900 | 128,609,737 | 186,096,704 | 116,733 | 239,204 |
| h200 | radius | 456,553,978 | 133,887,806 | 199,842,430 | 120,640 | 273,342 |
| h200 | at | 130,599,602 | 12,882,495 | 67,822,578 | 14,577 | 91,832 |
| h400 | freshness | 216,751,965 | 9,697,314 | 132,782,031 | 10,415 | 152,906 |
| h400 | again | 216,841,542 | 9,687,536 | 132,775,283 | 10,415 | 152,906 |
| h400 | context | 617,617,130 | 139,289,957 | 316,732,605 | 132,660 | 366,362 |
| h400 | failures | 596,944,333 | 139,300,411 | 316,731,052 | 132,660 | 361,713 |
| h400 | radius | 722,427,961 | 149,666,874 | 383,055,072 | 143,862 | 444,570 |
| h400 | at | 265,525,806 | 22,309,705 | 132,839,453 | 25,160 | 200,561 |

Where a `freshness_basis` call spends its instructions on h400:

| Step | Share |
| --- | ---: |
| read the picked records from the store | 61.2% |
| of which decode 1,013 node versions | 39.3% |
| rebuild the state at `HEAD` from them | 29.3% |
| walk the store for their IDs | 4.5% |

The second call costs what the first did, for the same answer, and both grow
with the length of the history.

## Keep the freshness basis until the next write

`freshness_basis` takes no parameter and answers at `HEAD` only, so its answer
depends on the store alone. The daemon now keeps it under the write count of
the store, as it already keeps the counts of `inspect_store`.

| Store | `again`: instructions | | Engine reads | Allocator calls |
| --- | ---: | ---: | ---: | ---: |
| h100 | 76,632,239 → 336,469 | −99.56% | 4,334 → 0 | 48,891 → 1,199 |
| h200 | 107,087,054 → 338,861 | −99.68% | 6,054 → 0 | 72,785 → 1,199 |
| h400 | 216,841,542 → 343,645 | −99.84% | 10,415 → 0 | 152,906 → 1,220 |

The repeated answer no longer grows with the history, and takes no store lock.

What it does not improve:

- The first call after a write, or after two minutes without a call, reads the
  store as before. It makes about 300 more allocator calls (+0.2 to +0.6%), for
  the copy that is kept.
- Every question that still reads the store shows 1.2 to 1.8% more
  instructions, with the same engine reads and, within 3, the same allocator
  calls. No code on their path changed. The function profiles of `context` on
  h100 show that the compiler now inlines AletheiaDB's `StringInterner::get_id`
  into its callers, and that the lookups under it cost slightly more so.

All 236 answers of the equivalence set are byte-identical before and after
(sha256 `5966a8ec…`), over the three stores and over one with deleted,
restored, retracted and evicted records. The set asks for the freshness basis
again after a write through the daemon, and that answer names the new file.

## Baseline with more agent memory (trunk 1bcc57e)

`SIZES="100x60 100x240 100x960"`: the same 100 commits and the same question,
with 60, 240 or 960 failures and as many observations. Several claims can be
about one symbol.

| Store | Question | Instructions | Walk | Read | Engine reads | Allocator calls |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| h100x60 | freshness | 78,706,673 | 4,296,884 | 52,400,551 | 4,334 | 49,854 |
| h100x60 | again | 334,624 | 0 | 0 | 0 | 1,199 |
| h100x60 | context | 375,779,640 | 130,464,246 | 160,030,638 | 112,930 | 206,674 |
| h100x60 | failures | 358,557,141 | 130,485,705 | 160,045,681 | 112,930 | 202,595 |
| h100x60 | radius | 406,147,207 | 135,443,675 | 172,764,476 | 116,331 | 233,058 |
| h100x60 | at | 96,098,956 | 11,244,176 | 52,489,850 | 12,116 | 60,713 |
| h100x240 | freshness | 79,351,370 | 4,320,291 | 53,023,265 | 4,334 | 49,854 |
| h100x240 | again | 334,291 | 0 | 0 | 0 | 1,199 |
| h100x240 | context | 693,991,003 | 267,792,174 | 278,773,110 | 235,604 | 363,991 |
| h100x240 | failures | 662,140,331 | 267,790,641 | 278,535,155 | 235,604 | 357,312 |
| h100x240 | radius | 709,000,463 | 272,356,081 | 281,005,183 | 238,179 | 380,376 |
| h100x240 | at | 96,795,837 | 11,289,067 | 53,165,349 | 12,116 | 60,713 |
| h100x960 | freshness | 79,413,845 | 4,318,535 | 53,092,707 | 4,334 | 49,854 |
| h100x960 | again | 334,625 | 0 | 0 | 0 | 1,199 |
| h100x960 | context | 1,580,487,606 | 781,107,055 | 495,643,298 | 705,938 | 781,982 |
| h100x960 | failures | 1,503,081,814 | 781,155,319 | 494,812,520 | 705,938 | 766,124 |
| h100x960 | radius | 1,582,813,713 | 785,721,996 | 496,659,628 | 708,513 | 792,799 |
| h100x960 | at | 96,766,664 | 11,311,370 | 53,230,385 | 12,116 | 60,713 |

## Ask the store about each claim once

A question about evidence walks every record outside the code graph, to find
the code that it names. For each one the walk asked the store for its edges 100
times, once for each of the 50 labels in each direction, and nearly every
answer was empty. Then it decoded the whole record to look at two fields, and
the read decoded the same record again.

1. **Edges**: `Walk::every_hop` lists the edges of a node once in each
   direction and takes the label from the edge.
2. **Decode**: the walk parses only the evidence links and the log payload.

Each step was measured alone, on top of the one before:

| Store | Question | Instructions: before | 1. edges | 2. decode | Total |
| --- | --- | ---: | ---: | ---: | ---: |
| h100x60 | context | 375,779,640 | 335,774,589 | 282,145,746 | −24.9% |
| h100x60 | failures | 358,557,141 | 318,795,185 | 264,851,530 | −26.1% |
| h100x60 | radius | 406,147,207 | 366,371,696 | 312,262,930 | −23.1% |
| h100x240 | context | 693,991,003 | 595,982,857 | 478,643,049 | −31.0% |
| h100x240 | failures | 662,140,331 | 564,715,771 | 446,963,571 | −32.5% |
| h100x240 | radius | 709,000,463 | 611,504,413 | 491,731,102 | −30.6% |
| h100x960 | context | 1,580,487,606 | 1,291,413,979 | 932,514,023 | −41.0% |
| h100x960 | failures | 1,503,081,814 | 1,213,211,269 | 855,542,493 | −43.1% |
| h100x960 | radius | 1,582,813,713 | 1,294,330,601 | 936,343,251 | −40.8% |

| Store | Question | Walk instructions | | Engine reads | | Allocator calls | |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| h100x60 | context | 130,464,246 → 36,390,030 | −72.1% | 112,930 → 26,543 | −76.5% | 206,674 → 182,154 | −11.9% |
| h100x60 | failures | 130,485,705 → 36,374,568 | −72.1% | 112,930 → 26,543 | −76.5% | 202,595 → 170,938 | −15.6% |
| h100x60 | radius | 135,443,675 → 41,392,665 | −69.4% | 116,331 → 29,993 | −74.2% | 233,058 → 201,415 | −13.6% |
| h100x240 | context | 267,792,174 → 57,463,776 | −78.5% | 235,604 → 43,377 | −81.6% | 363,991 → 306,351 | −15.8% |
| h100x240 | failures | 267,790,641 → 57,450,308 | −78.5% | 235,604 → 43,377 | −81.6% | 357,312 → 291,995 | −18.3% |
| h100x240 | radius | 272,356,081 → 62,035,882 | −77.2% | 238,179 → 46,001 | −80.7% | 380,376 → 315,073 | −17.2% |
| h100x960 | context | 781,107,055 → 132,487,800 | −83.0% | 705,938 → 90,351 | −87.2% | 781,982 → 591,862 | −24.3% |
| h100x960 | failures | 781,155,319 → 132,550,125 | −83.0% | 705,938 → 90,351 | −87.2% | 766,124 → 566,167 | −26.1% |
| h100x960 | radius | 785,721,996 → 137,170,815 | −82.5% | 708,513 → 92,975 | −86.9% | 792,799 → 592,856 | −25.2% |

From 120 to 1,920 claims, one more claim costs `context` 361,316 instructions
instead of 669,282, and 35 engine reads instead of 329.

What it does not improve:

- The cost still grows with the number of claims: the read decodes each of them
  (`read_physical`, about half of what is left), and the renderer looks at each.
- `freshness` and `at` do not walk the claims. They moved by less than 1%, with
  the same engine reads and allocator calls.

All 236 answers of the equivalence set are byte-identical before and after
(sha256 `a20f9805…`, `SIZES="100x60 100x960 200"`), over those stores and over
the one with deleted, restored, retracted and evicted records.
