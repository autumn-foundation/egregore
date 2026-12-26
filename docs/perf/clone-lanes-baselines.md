# Clone lane baselines (Bolt)

Deterministic counters for `eg query near-clones` and `eg query rename-slips`
over `--graph`, recorded with `scripts/perf/clone-lanes-callgrind.sh`.
Wall-clock is not a counter here: the containers these runs use have shared
vCPUs.

## Workload

| graph | repositories | records |
|---|---|---:|
| r2 | semver `280ebcb` + serde_json `fb0e084` | 13,646 |
| r4 | itoa `9339ca9` + semver + serde_json + ripgrep `3e85c6c` | 63,518 |
| self | egregore `fd4f0c4` (answers only) | 552,878 |

`near.*` is `near-clones`, `families.r4` is `near-clones --families
--rename-insensitive`, `slips.*` is `rename-slips`, all with default limits.
Columns are inclusive instructions; `tokens` includes `parse`. `allocs` counts
calls into `__rust_alloc`. The dhat rows count Tree-sitter's C allocations
only: `eg` links jemalloc for its Rust allocations (ADR 0022), which
valgrind's dhat does not see.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/clone-lanes-callgrind.sh /path/to/corpus --dhat --out-dir /tmp/cl
```

## Baseline (trunk 9da9516)

| run | Ir | `parse` | `tokens` | `shingles` | allocs |
|---|---:|---:|---:|---:|---:|
| near.r2 | 1,110,239,210 | 367,957,973 | 499,923,042 | 131,594,163 | 389,972 |
| near.r4 | 3,727,912,668 | 1,066,632,175 | 1,450,696,917 | 376,769,582 | 1,587,040 |
| families.r4 | 3,632,375,020 | 1,066,764,217 | 1,447,358,235 | 365,605,874 | 1,570,307 |
| slips.r2 | 1,157,894,656 | 367,845,474 | 688,869,179 | 0 | 495,772 |
| slips.r4 | 3,800,029,312 | 1,066,764,217 | 1,972,171,763 | 0 | 1,963,651 |

dhat (C heap), r4: `near-clones` 63,233,656 bytes in 476,135 blocks;
`rename-slips` 62,440,568 bytes in 473,042 blocks.

Where `slips.r4` goes: reading the graph 30.8%, Tree-sitter parsing 28.1%, the
token walk (`Walker::walk`) 22.3%. Of the walk, 359,271,604 instructions (9.5%
of the lane) are 70,269 `Node::parent` calls, and 51,338,523 (1.4%) are 5,776
sibling lookups: Tree-sitter 0.26 nodes hold no parent link, so each call
descends again from the root of the body.

Where `near.r4` goes: reading the graph 31.4%, parsing 28.6%, `shingle_set`
10.1%, the token walk (`push_leaves`) 8.8%. `shingle_set` starts a BLAKE3
hasher per 5-token window (180,207 of them) and feeds it each token and its
separator on its own (1,802,070 `update` calls).

Both walks open a Tree-sitter cursor per inner node (118,006 in the
`near-clones` run).

Answers: 14 (7 flag sets over r4 and self), sha256
`1559a0aea84bb71906e36648cb1a72587f984fd4a9ca91c8852b8b31b429c3cd`.

## After: links kept from the walk, windows hashed as slices

- Both tokenizers move one Tree-sitter cursor through the body instead of
  opening one per inner node.
- `rename-slips` keeps the path of ancestors it walked down, and the sibling it
  just left, instead of asking each identifier for them. `Node::parent`,
  `Node::prev_sibling` and `Node::next_sibling` are gone from the lane.
- `shingle_set` lays the separated tokens out once and hashes each window as
  one slice, and sorts and deduplicates in place. The digests are the same.

| run | Ir | Δ Ir | `tokens` − `parse` | Δ | `shingles` | Δ | allocs |
|---|---:|---:|---:|---:|---:|---:|---:|
| near.r2 | 1,030,155,376 | −7.2% | 128,168,404 | −2.9% | 55,084,118 | −58.1% | 384,606 |
| near.r4 | 3,497,516,316 | −6.2% | 372,330,660 | −3.1% | 156,867,631 | −58.4% | 1,571,833 |
| families.r4 | 3,407,722,524 | −6.2% | 369,323,236 | −3.0% | 152,587,332 | −58.3% | 1,557,684 |
| slips.r2 | 1,021,987,006 | −11.7% | 181,866,448 | −43.3% | 0 | | 497,057 |
| slips.r4 | 3,427,148,467 | −9.8% | 520,744,826 | −42.5% | 0 | | 1,967,451 |

dhat (C heap), r4: `near-clones` 39,010,424 bytes (−38.3%) in 367,592 blocks
(−22.8%); `rename-slips` 43,928,920 bytes (−29.6%) in 371,814 blocks (−21.4%).

`near-clones` gains its instructions in `shingle_set`; its single cursor
mostly saves C allocations. `rename-slips` allocates 0.2% more on the Rust
side, for the ancestor stack of each body.

Answers sha256: `1559a0aea84bb71906e36648cb1a72587f984fd4a9ca91c8852b8b31b429c3cd`
(identical to the baseline, over the same graphs). What is left is reading the
graph (about a third of each lane) and Tree-sitter parsing (about 31%).
