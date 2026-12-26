# `query hash-order` baselines (Bolt)

Deterministic counters for `eg query hash-order --graph`, recorded with
`scripts/perf/hash-order-callgrind.sh`. Wall-clock is not a counter here: the
containers these runs use have shared vCPUs.

## Workload

| graph | repositories | records |
|---|---|---:|
| r2 | semver `280ebcb` + serde_json `fb0e084` | 13,646 |
| r4 | itoa `9339ca9` + semver + serde_json + ripgrep `3e85c6c` | 63,518 |
| self | egregore `fd4f0c4` (answers only) | 552,878 |

`all.*` asks about every function; `from.r4` about what one function reaches.
The lane parses each stored Rust body with Tree-sitter, so its cost is in the
lane: 70% of `all.r4`, against 21% for reading the graph.

Columns are inclusive instructions. `allocs` counts calls into `__rust_alloc`.
The dhat row counts Tree-sitter's C allocations only: `eg` links jemalloc for
its Rust allocations (ADR 0022), which valgrind's dhat does not see.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/hash-order-callgrind.sh /path/to/corpus --dhat --out-dir /tmp/ho
```

## Baseline (trunk fd4f0c4)

| run | Ir | `TypeReader::parse` | `Body::new` | `Body::sites` | allocs |
|---|---:|---:|---:|---:|---:|
| all.r2 | 1,600,136,733 | 561,014,755 | 408,853,560 | 199,982,767 | 288,650 |
| all.r4 | 5,476,352,308 | 1,726,767,699 | 1,275,471,883 | 691,775,134 | 1,204,718 |
| from.r4 | 1,671,930,537 | 390,099 | 282,654 | 526,677 | 1,168,365 |

dhat (C heap), `all.r4`: 286,574,306 bytes in 1,519,823 blocks.

`Body::new` (23.3% of `all.r4`) collects every name a function binds and every
sort it runs. `Body::sites` (12.6%) then looks for iterations. That is three
walks of each of 4,523 bodies, each allocating a Tree-sitter cursor per named
node, although most functions iterate over nothing and never look up a name.

Answers: 12 (6 flag sets over r4 and self), sha256
`cd2780741d9edb3fa993e8f9e498c67396bf4298dec9c2a92e6a23710c70eb38`.

## After: names and sorts read on demand, one cursor per walk

`Body` now collects its bindings on the first name lookup and its sorts when
the first list in random order needs one, so a function that iterates over
nothing pays for one walk instead of three. `each_node` moves one cursor
through the subtree instead of allocating one per named node. The bindings
that are still read now count under `Body::sites`.

| run | Ir | Δ Ir | `parse` | `new` + `sites` | Δ | allocs |
|---|---:|---:|---:|---:|---:|---:|
| all.r2 | 1,179,983,554 | −26.3% | 563,187,287 | 183,849,422 | −69.8% | 279,428 |
| all.r4 | 4,197,884,982 | −23.3% | 1,730,421,314 | 677,728,795 | −65.5% | 1,177,494 |
| from.r4 | 1,670,815,670 | −0.1% | 390,099 | 732,798 | −9.5% | 1,168,359 |

dhat (C heap), `all.r4`: 68,263,138 bytes (−76.2%) in 663,164 blocks (−56.4%).

`from.r4` judges a handful of functions and is almost all graph reading, so it
does not move. What is left of `all.r4` is Tree-sitter parsing (41%) and
reading the graph (28%).

Answers sha256: `cd2780741d9edb3fa993e8f9e498c67396bf4298dec9c2a92e6a23710c70eb38`
(identical to the baseline, over the same graphs).
