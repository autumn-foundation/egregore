# Indexed `--graph` read baselines (Ledger)

Harness: `scripts/perf/indexed-read-callgrind.sh` (valgrind callgrind,
strace; deterministic counts, wall-clock is not a counter here).

## Workload

One query of each lane that reads through the `<graph>.idx` sidecar `eg scan`
writes by default, over multi-repository scan graphs of three sizes:

| graph | records | tombstones | contents |
| --- | ---: | ---: | --- |
| r1 | 1,414 | 0 | semver 280ebcb |
| r2 | 13,646 | 0 | semver + serde_json fb0e084 |
| r4 | 63,518 | 0 | itoa 9339ca9 + semver + serde_json + ripgrep 3e85c6c |
| churn | 107,022 | 2,010 | itoa + semver + serde_json, ripgrep 72a1303 (3e85c6c~300), one tombstone per ID the newer scan dropped, ripgrep 3e85c6c |
| hist | 9,701 | 0 | `scan-history` of semver, 100 commits (equivalence only) |

A record line of r4 is 779 bytes on average; 72 of its 63,518 lines are longer
than 8 KiB.

| run | query |
| --- | --- |
| symbol, change-impact | `VersionReq` |
| deps, callers, callees, tests | `identifier::Identifier::is_empty` |
| at, file | `src/parse.rs:40`, `src/parse.rs` |
| who-imports | `std::fmt` |
| hub-impact | `change-impact convert::str --depth 3`, the widest read |

Columns of the first two tables: `Ir` total instructions; `lines` calls into
`schema_version::read_record_line` (graph records decoded); `line read + decode`
the inclusive Ir share of `graph_index::read_record_in_file`; `memset` its self
Ir share; `heap bytes` and `heap blocks` dhat totals; `preads` and `pread bytes`
positional reads of the graph file.

## Baseline (trunk bbce2a5)

| run | graph | Ir | lines | line read + decode | memset | heap bytes | heap blocks | preads | pread bytes |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| symbol | r1 | 29,411,180 | 383 | 41.2% | 11.0% | 9,383,949 | 20,474 | 448 | 3,403,776 |
| deps | r1 | 30,955,895 | 434 | 42.9% | 11.7% | 10,718,570 | 20,683 | 500 | 3,829,760 |
| at | r1 | 20,852,788 | 209 | 32.9% | 8.5% | 6,325,057 | 13,146 | 275 | 1,981,608 |
| file | r1 | 21,779,464 | 209 | 31.6% | 8.1% | 6,693,399 | 14,379 | 275 | 1,981,608 |
| who-imports | r1 | 15,134,322 | 61 | 16.7% | 3.5% | 4,208,198 | 9,817 | 126 | 761,000 |
| callers | r1 | 42,172,860 | 603 | 44.7% | 12.0% | 13,747,966 | 29,235 | 669 | 5,203,529 |
| callees | r1 | 35,229,975 | 487 | 42.6% | 11.6% | 11,748,193 | 23,805 | 553 | 4,261,455 |
| tests | r1 | 41,622,067 | 603 | 45.3% | 12.1% | 13,561,634 | 29,254 | 669 | 5,203,529 |
| change-impact | r1 | 18,436,977 | 140 | 29.8% | 6.5% | 5,475,054 | 10,871 | 207 | 1,424,552 |
| symbol | r2 | 43,772,502 | 667 | 49.0% | 12.8% | 13,992,203 | 31,215 | 732 | 5,730,304 |
| deps | r2 | 31,382,601 | 435 | 42.5% | 11.6% | 10,784,650 | 21,356 | 501 | 3,837,952 |
| at | r2 | 21,259,199 | 210 | 32.5% | 8.4% | 6,391,898 | 13,777 | 276 | 1,994,752 |
| file | r2 | 22,184,853 | 210 | 31.2% | 8.1% | 6,762,252 | 15,022 | 276 | 1,994,752 |
| who-imports | r2 | 34,680,887 | 334 | 40.0% | 8.2% | 9,163,028 | 27,947 | 399 | 3,002,368 |
| callers | r2 | 43,099,609 | 604 | 43.8% | 11.8% | 13,887,906 | 30,724 | 670 | 5,222,400 |
| callees | r2 | 35,777,595 | 488 | 42.1% | 11.4% | 11,832,277 | 24,683 | 554 | 4,272,128 |
| tests | r2 | 42,531,721 | 604 | 44.4% | 12.0% | 13,701,574 | 30,743 | 670 | 5,222,400 |
| change-impact | r2 | 31,649,508 | 413 | 53.3% | 10.9% | 9,038,144 | 17,758 | 480 | 3,665,920 |
| symbol | r4 | 53,876,171 | 817 | 49.6% | 12.9% | 16,830,998 | 40,479 | 883 | 6,967,296 |
| deps | r4 | 31,717,053 | 437 | 42.3% | 11.6% | 10,843,676 | 21,753 | 503 | 3,854,336 |
| at | r4 | 21,655,699 | 212 | 32.3% | 8.4% | 6,460,122 | 14,317 | 278 | 2,011,136 |
| file | r4 | 22,586,201 | 212 | 31.0% | 8.1% | 6,834,236 | 15,585 | 278 | 2,011,136 |
| who-imports | r4 | 68,246,713 | 756 | 46.8% | 9.4% | 17,120,846 | 61,057 | 821 | 6,453,666 |
| callers | r4 | 43,750,385 | 606 | 43.4% | 11.7% | 14,026,645 | 31,627 | 672 | 5,238,784 |
| callees | r4 | 36,222,601 | 490 | 41.8% | 11.4% | 11,902,692 | 25,241 | 556 | 4,288,512 |
| tests | r4 | 43,188,817 | 606 | 43.9% | 11.9% | 13,840,313 | 31,646 | 672 | 5,238,784 |
| change-impact | r4 | 53,171,567 | 835 | 65.6% | 13.0% | 14,634,661 | 28,620 | 902 | 7,117,218 |
| hub-impact | r4 | 924,028,040 | 11,938 | 40.0% | 11.7% | 246,799,391 | 898,949 | 12,035 | 98,318,754 |

`read_record_in_file` allocates and zeroes a fresh 8 KiB chunk for every line it
reads, to copy out a line that averages 779 bytes. By dhat allocation site over
r4, that one chunk is 33.1% of all heap bytes of `deps`, 35.5% of `callers`,
36.1% of `who-imports`, 39.7% of `hub-impact` and 46.8% of `change-impact`.
Zeroing it is most of the `memset` column, 3.5–13.0% of instructions.

Equivalence: 420 answers (15 handles x 8 lane and flag forms, 5 files x 3 lanes,
4 modules and one `--repo` read, over r4, churn and hist), 226 of them rc 0,
each row's scan-time `valid_time` masked. The indexed answers equal the cold
scan's. Equivalence sha256
`7a9a9ee8d992a025973d587c6e279ffb5c4e20dfe319c81f2a269a277dca69a0`.

## After: one line buffer an index

`FileView` owns the buffer and `read_record_in_file` reads every line into it.
The buffer only grows, to the longest line read so far rounded up to a chunk, so
it is zeroed once. Which lines are read, and the reads that fetch them, are
unchanged: `(=)` marks a counter equal to its baseline.

| run | graph | heap bytes | Δ | heap blocks | Δ | Ir | Δ | memset | lines | pread bytes |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| symbol | r1 | 5,966,755 | −36.4% | 19,709 | −3.7% | 26,176,794 | −11.0% | 0.3% | 383 (=) | 3,403,776 (=) |
| deps | r1 | 6,832,375 | −36.3% | 19,815 | −4.2% | 27,312,935 | −11.8% | 0.2% | 434 (=) | 3,829,760 (=) |
| at | r1 | 4,451,717 | −29.6% | 12,728 | −3.2% | 19,113,363 | −8.3% | 0.3% | 209 (=) | 1,981,608 (=) |
| file | r1 | 4,820,059 | −28.0% | 13,961 | −2.9% | 20,024,090 | −8.1% | 0.3% | 209 (=) | 1,981,608 (=) |
| who-imports | r1 | 3,672,015 | −12.7% | 9,696 | −1.2% | 14,635,835 | −3.3% | 0.3% | 61 (=) | 761,000 (=) |
| callers | r1 | 8,355,593 | −39.2% | 28,029 | −4.1% | 37,106,025 | −12.0% | 0.3% | 603 (=) | 5,203,529 (=) |
| callees | r1 | 7,390,011 | −37.1% | 22,831 | −4.1% | 31,123,764 | −11.7% | 0.2% | 487 (=) | 4,261,455 (=) |
| tests | r1 | 8,169,253 | −39.8% | 28,048 | −4.1% | 36,543,941 | −12.2% | 0.3% | 603 (=) | 5,203,529 (=) |
| change-impact | r1 | 4,172,661 | −23.8% | 10,587 | −2.6% | 17,278,194 | −6.3% | 0.3% | 140 (=) | 1,424,552 (=) |
| symbol | r2 | 8,022,067 | −42.7% | 29,882 | −4.3% | 38,152,850 | −12.8% | 0.4% | 667 (=) | 5,730,304 (=) |
| deps | r2 | 6,889,399 | −36.1% | 20,486 | −4.1% | 27,726,593 | −11.6% | 0.3% | 435 (=) | 3,837,952 (=) |
| at | r2 | 4,504,550 | −29.5% | 13,357 | −3.0% | 19,505,610 | −8.2% | 0.4% | 210 (=) | 1,994,752 (=) |
| file | r2 | 4,874,904 | −27.9% | 14,602 | −2.8% | 20,432,346 | −7.9% | 0.4% | 210 (=) | 1,994,752 (=) |
| who-imports | r2 | 6,163,485 | −32.7% | 27,280 | −2.4% | 31,860,135 | −8.1% | 0.3% | 334 (=) | 3,002,368 (=) |
| callers | r2 | 8,475,798 | −39.0% | 29,516 | −3.9% | 38,042,163 | −11.7% | 0.4% | 604 (=) | 5,222,400 (=) |
| callees | r2 | 7,462,558 | −36.9% | 23,707 | −4.0% | 31,663,960 | −11.5% | 0.3% | 488 (=) | 4,272,128 (=) |
| tests | r2 | 8,289,458 | −39.5% | 29,535 | −3.9% | 37,435,863 | −12.0% | 0.4% | 604 (=) | 5,222,400 (=) |
| change-impact | r2 | 5,272,391 | −41.7% | 16,928 | −4.7% | 28,201,450 | −10.9% | 0.2% | 413 (=) | 3,665,920 (=) |
| symbol | r4 | 9,498,797 | −43.6% | 38,845 | −4.0% | 46,991,207 | −12.8% | 0.5% | 817 (=) | 6,967,296 (=) |
| deps | r4 | 6,930,297 | −36.1% | 20,879 | −4.0% | 28,043,267 | −11.6% | 0.3% | 437 (=) | 3,854,336 (=) |
| at | r4 | 4,554,646 | −29.5% | 13,893 | −3.0% | 19,882,151 | −8.2% | 0.4% | 212 (=) | 2,011,136 (=) |
| file | r4 | 4,928,760 | −27.9% | 15,161 | −2.7% | 20,812,106 | −7.9% | 0.4% | 212 (=) | 2,011,136 (=) |
| who-imports | r4 | 10,295,744 | −39.9% | 59,546 | −2.5% | 61,880,152 | −9.3% | 0.4% | 756 (=) | 6,453,666 (=) |
| callers | r4 | 8,596,409 | −38.7% | 30,415 | −3.8% | 38,648,343 | −11.7% | 0.4% | 606 (=) | 5,238,784 (=) |
| callees | r4 | 7,514,845 | −36.9% | 24,261 | −3.9% | 32,087,369 | −11.4% | 0.3% | 490 (=) | 4,288,512 (=) |
| tests | r4 | 8,410,069 | −39.2% | 30,434 | −3.8% | 38,080,067 | −11.8% | 0.4% | 606 (=) | 5,238,784 (=) |
| change-impact | r4 | 7,043,349 | −51.9% | 26,946 | −5.8% | 46,243,010 | −13.0% | 0.1% | 835 (=) | 7,117,218 (=) |
| hub-impact | r4 | 139,686,359 | −43.4% | 875,034 | −2.7% | 824,493,223 | −10.8% | 1.2% | 11,938 (=) | 98,318,754 (=) |

Over r4 every lane allocates 27.9–51.9% fewer heap bytes. The smallest gain is
`who-imports` on r1 (−12.7%), which reads 61 lines. Instructions fall 3.3–13.0%,
almost all of it the zeroing (`memset` 3.5–13.0% before, at most 1.2% after).

Equivalence: the same 420 answers, sha256
`7a9a9ee8d992a025973d587c6e279ffb5c4e20dfe319c81f2a269a277dca69a0`, identical to
the baseline and to the cold scan.

## What is left: index lookups

Each posting-list lookup is a binary search over the table on disk, two
positional reads a step (the entry, then its key). Over r4 those reads outnumber
the reads of the graph itself:

| run | preads of the graph | preads of the index | index bytes read |
| --- | ---: | ---: | ---: |
| callers r1 | 669 | 9,079 | 424,666 |
| callers r2 | 670 | 11,888 | 567,777 |
| callers r4 | 672 | 13,344 | 641,372 |
| change-impact r4 | 902 | 2,800 | 137,627 |
| symbol r4 | 883 | 22,211 | 1,091,348 |
| who-imports r4 | 821 | 24,925 | 1,179,159 |
| hub-impact r4 | 12,035 | 1,101,116 | 52,411,672 |

The index file of r4 is 9,589,244 bytes, so `hub-impact` reads it more than five
times over. That change does not touch them; the next one does.

## Index lookup baseline (trunk 1d22df4)

Since ADR 0022 the binary links jemalloc, which dhat cannot see, so the harness
now counts allocator calls in callgrind instead: `allocs` is calls into
`__rust_alloc` and `__rust_alloc_zeroed`. Heap bytes are not counted any more.
`lookups` is posting-list lookups, `lookup Ir` their inclusive share of
instructions, `idx preads` and `idx bytes` the positional reads of the index.
Callgrind sees user code only, so the kernel's share of each read is not in `Ir`.

| run | graph | Ir | lookup Ir | lookups | idx preads | idx bytes | allocs | graph preads |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| symbol | r1 | 24,533,975 | 7.9% | 620 | 7,466 | 353,939 | 18,948 | 448 |
| deps | r1 | 25,696,229 | 4.1% | 325 | 3,967 | 190,649 | 19,040 | 500 |
| at | r1 | 18,186,000 | 5.5% | 316 | 3,800 | 182,884 | 12,050 | 275 |
| file | r1 | 18,830,293 | 5.3% | 316 | 3,800 | 182,884 | 13,193 | 275 |
| who-imports | r1 | 13,991,683 | 2.6% | 124 | 1,406 | 63,785 | 9,103 | 126 |
| callers | r1 | 34,936,311 | 6.8% | 756 | 9,079 | 424,666 | 26,886 | 669 |
| callees | r1 | 29,382,681 | 4.7% | 427 | 5,227 | 247,846 | 21,920 | 553 |
| tests | r1 | 34,325,328 | 6.9% | 756 | 9,079 | 424,666 | 27,112 | 669 |
| change-impact | r1 | 16,446,340 | 2.9% | 139 | 1,819 | 83,007 | 9,928 | 207 |
| symbol | r2 | 35,442,980 | 10.1% | 846 | 13,840 | 672,841 | 29,069 | 732 |
| deps | r2 | 26,068,160 | 5.2% | 327 | 5,186 | 252,717 | 19,709 | 501 |
| at | r2 | 18,553,544 | 6.9% | 318 | 4,957 | 241,581 | 12,678 | 276 |
| file | r2 | 19,210,128 | 6.7% | 318 | 4,957 | 241,581 | 13,833 | 276 |
| who-imports | r2 | 30,000,059 | 8.2% | 670 | 9,537 | 445,433 | 26,603 | 399 |
| callers | r2 | 35,730,910 | 8.7% | 758 | 11,888 | 567,777 | 28,371 | 670 |
| callees | r2 | 29,827,625 | 6.0% | 429 | 6,814 | 328,635 | 22,794 | 554 |
| tests | r2 | 35,138,202 | 8.8% | 758 | 11,888 | 567,777 | 28,597 | 670 |
| change-impact | r2 | 26,505,458 | 2.4% | 141 | 2,390 | 113,694 | 16,245 | 480 |
| symbol | r4 | 43,603,270 | 13.2% | 1,217 | 22,211 | 1,091,348 | 37,957 | 883 |
| deps | r4 | 26,354,706 | 5.7% | 331 | 5,724 | 279,761 | 20,104 | 503 |
| at | r4 | 18,875,161 | 8.0% | 322 | 5,825 | 285,487 | 13,216 | 278 |
| file | r4 | 19,545,700 | 7.7% | 322 | 5,825 | 285,487 | 14,394 | 278 |
| who-imports | r4 | 57,656,702 | 11.1% | 1,514 | 24,925 | 1,179,159 | 58,048 | 821 |
| callers | r4 | 36,305,474 | 9.6% | 762 | 13,344 | 641,372 | 29,269 | 672 |
| callees | r4 | 30,189,084 | 6.6% | 433 | 7,586 | 367,346 | 23,350 | 556 |
| tests | r4 | 35,737,249 | 9.8% | 762 | 13,344 | 641,372 | 29,495 | 672 |
| change-impact | r4 | 43,213,543 | 1.7% | 145 | 2,800 | 137,627 | 25,891 | 902 |
| hub-impact | r4 | 771,977,659 | 36.5% | 55,885 | 1,101,116 | 52,411,672 | 868,854 | 12,035 |

One lookup makes 11 to 20 positional reads, more as the graph grows: the table's entry count, then an
entry and its key a step, then the posting list. Each key is read into a fresh
allocation, compared once and dropped. Every search of a table starts at the
same middle entries, so the reads mostly repeat.

Equivalence: 420 answers, 226 of them rc 0, sha256
`fbf81d32af5d5b2cedca8137a8d505dff3c1cc457260aba9577ad08db0492726`, indexed
equal to cold. It differs from the sha above, which an older trunk produced: compare
shas only between two binaries run over the same graphs.

## After: each index block is read once

`IndexFile` reads the index in 1 KiB blocks and keeps them for as long as the
index is open, which is one query over one file handle. A key is compared in
place instead of being copied out. A posting list longer than a block still
takes one read of its own and is not kept.

| run | graph | idx preads | Δ | idx bytes | Δ | allocs | Δ | Ir | Δ | graph preads |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| symbol | r1 | 202 | −97.3% | 206,010 | −41.8% | 15,718 | −17.0% | 24,180,371 | −1.4% | 448 (=) |
| deps | r1 | 193 | −95.1% | 196,794 | +3.2% | 17,321 | −9.0% | 25,549,961 | −0.6% | 500 (=) |
| at | r1 | 186 | −95.1% | 188,694 | +3.2% | 10,406 | −13.6% | 18,060,487 | −0.7% | 275 (=) |
| file | r1 | 186 | −95.1% | 188,694 | +3.2% | 11,549 | −12.5% | 18,700,796 | −0.7% | 275 (=) |
| who-imports | r1 | 128 | −90.9% | 130,234 | +104.2% | 8,498 | −6.6% | 13,927,045 | −0.5% | 126 (=) |
| callers | r1 | 221 | −97.6% | 224,534 | −47.1% | 22,949 | −14.6% | 34,523,994 | −1.2% | 669 (=) |
| callees | r1 | 213 | −95.9% | 217,274 | −12.3% | 19,653 | −10.3% | 29,175,717 | −0.7% | 553 (=) |
| tests | r1 | 221 | −97.6% | 224,534 | −47.1% | 23,175 | −14.5% | 33,940,060 | −1.1% | 669 (=) |
| change-impact | r1 | 178 | −90.2% | 181,434 | +118.6% | 9,137 | −8.0% | 16,418,772 | −0.2% | 207 (=) |
| symbol | r2 | 935 | −93.2% | 956,682 | +42.2% | 22,843 | −21.4% | 34,949,771 | −1.4% | 732 (=) |
| deps | r2 | 641 | −87.6% | 655,546 | +159.4% | 17,389 | −11.8% | 25,983,241 | −0.3% | 501 (=) |
| at | r2 | 633 | −87.2% | 647,354 | +168.0% | 10,464 | −17.5% | 18,507,343 | −0.2% | 276 (=) |
| file | r2 | 633 | −87.2% | 647,354 | +168.0% | 11,619 | −16.0% | 19,143,101 | −0.3% | 276 (=) |
| who-imports | r2 | 1,055 | −88.9% | 1,081,114 | +142.7% | 22,357 | −16.0% | 29,797,735 | −0.7% | 399 (=) |
| callers | r2 | 1,211 | −89.8% | 1,238,270 | +118.1% | 23,046 | −18.8% | 35,483,742 | −0.7% | 670 (=) |
| callees | r2 | 899 | −86.8% | 919,738 | +179.9% | 19,746 | −13.4% | 29,770,779 | −0.2% | 554 (=) |
| tests | r2 | 1,211 | −89.8% | 1,238,270 | +118.1% | 23,272 | −18.6% | 34,869,404 | −0.8% | 670 (=) |
| change-impact | r2 | 572 | −76.1% | 586,522 | +415.9% | 15,176 | −6.6% | 26,550,948 | +0.2% | 480 (=) |
| symbol | r4 | 2,123 | −90.4% | 2,173,202 | +99.1% | 27,857 | −26.6% | 43,122,803 | −1.1% | 883 (=) |
| deps | r4 | 977 | −82.9% | 999,610 | +257.3% | 17,524 | −12.8% | 26,465,817 | +0.4% | 503 (=) |
| at | r4 | 986 | −83.1% | 1,008,310 | +253.2% | 10,577 | −20.0% | 19,007,216 | +0.7% | 278 (=) |
| file | r4 | 986 | −83.1% | 1,008,310 | +253.2% | 11,755 | −18.3% | 19,634,763 | +0.5% | 278 (=) |
| who-imports | r4 | 3,733 | −85.0% | 3,826,746 | +224.5% | 46,783 | −19.4% | 57,560,992 | −0.2% | 821 (=) |
| callers | r4 | 2,266 | −83.0% | 2,319,030 | +261.6% | 23,236 | −20.6% | 36,440,207 | +0.4% | 672 (=) |
| callees | r4 | 1,441 | −81.0% | 1,474,746 | +301.5% | 19,927 | −14.7% | 30,396,100 | +0.7% | 556 (=) |
| tests | r4 | 2,266 | −83.0% | 2,319,030 | +261.6% | 23,462 | −20.5% | 35,871,317 | +0.4% | 672 (=) |
| change-impact | r4 | 835 | −70.2% | 859,194 | +524.3% | 24,625 | −4.9% | 43,447,148 | +0.5% | 902 (=) |
| hub-impact | r4 | 8,107 | −99.3% | 8,337,870 | −84.1% | 363,257 | −58.2% | 700,678,774 | −9.2% | 12,035 (=) |

Index reads fall 70.2–99.3% and allocator calls 4.9–58.2%. Instructions stay
within 1.4% either way, except the widest read, which falls 9.2%. The graph lines
read are the same.

What it costs: most queries copy more index bytes, up to 6.2 times as many
(`change-impact` r4, 0.86 MB), because a block carries neighbours the search
skips. The blocks stay in memory for the query, never more than the index file.
Peak resident memory over r4 goes from 25.6 to 27.0 MB (`callers`), 25.9 to
27.0 MB (`symbol`) and 80.1 to 84.6 MB (`hub-impact`), one run each.

### Block size

Measured with a prototype that allocated each block on its own, over r4:

| block | callers preads | callers bytes | callers Ir | hub-impact preads | hub-impact bytes |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 256 | 3,506 | 898,446 | 38,081,120 | 25,978 | 6,721,202 |
| 512 | 2,842 | 1,454,870 | 38,448,988 | 14,986 | 7,731,534 |
| 1,024 | 2,266 | 2,319,030 | 38,741,571 | 8,107 | 8,337,870 |
| 2,048 | 1,713 | 3,504,822 | 39,733,700 | 4,230 | 8,680,478 |
| 4,096 | 1,221 | 4,993,718 | 45,413,766 | 2,167 | 8,874,078 |

One allocation a block made every narrow r4 query 2 to 7% dearer than the
baseline at 1,024 bytes. Holding the blocks side by side in 64 KiB slabs takes
that back.

Equivalence: the same 420 answers, sha256
`fbf81d32af5d5b2cedca8137a8d505dff3c1cc457260aba9577ad08db0492726`, identical to
the baseline and to the cold scan.
