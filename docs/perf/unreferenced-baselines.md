# `query unreferenced` baselines (Bolt)

Deterministic counters for `eg query unreferenced --graph`, recorded with
`scripts/perf/unreferenced-callgrind.sh`. Wall-clock is not a counter here:
the containers these runs use have shared vCPUs.

## Workload

| graph | repositories | records | extractor markers |
|---|---|---:|---:|
| r2 | semver `280ebcb` + serde_json `fb0e084` | 13,646 | 1,197 |
| r4 | itoa `9339ca9` + semver + serde_json + ripgrep `3e85c6c` | 63,518 | 4,816 |
| self | egregore `fd4f0c4` | 624,623 | 46,356 |
| history | `scan-history --max-commits 60` of semver (answers only) | 6,773 | 458 |

`lane` is inclusive under `unreferenced_symbols`. `hashes` counts calls into
`ir::stable_id`, `hash_ir` is their inclusive cost, and `allocs` counts calls
into `__rust_alloc`.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/unreferenced-callgrind.sh /path/to/corpus --out-dir /tmp/un
```

## Baseline (trunk 1bcc57e)

| run | Ir | `lane` | `hashes` | `hash_ir` | allocs |
|---|---:|---:|---:|---:|---:|
| r2 | 843,137,919 | 418,638,958 | 69,389 | 293,130,959 | 482,507 |
| r4 | 11,539,204,784 | 9,826,234,831 | 1,932,669 | 8,801,610,566 | 5,308,343 |
| self | 36,868,394,919 | 12,335,064,956 | 1,493,045 | 6,644,214,586 | 21,064,206 |

On r4 the other query lanes cost 1.4 to 2.3 billion instructions, so this one
is five to eight times dearer. `stable_id` is 76.3% of it (18.0% on self).

An extractor marker does not say which repository it is from. The lane finds
out by hashing the ID the marker would have in each repository, for each
ordinal from 0 up to the number of markers with the same path and name. Every
marker starts again from 0, so k alike markers cost about k² / 2 hashes in
their own repository and k² in each repository that comes before it. One
ripgrep file holds 605 `assert_eq!` markers.

Answers: 12 (3 flag sets over the 4 graphs), sha256
`30df5b76cf316132d7f7c1db5faf656205f99d481cc0ac14e26e159f6b91206f`.

## After: alike markers looked up together

`attribute_markers` groups the markers by path and name. It hashes each
(repository, ordinal) ID once per group, takes the marker with that ID out of
the group, and stops when the group is empty. k alike markers cost at most k
hashes per repository.

| run | Ir | Δ Ir | `lane` | Δ | `hashes` | Δ | allocs | Δ |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| r2 | 547,285,693 | −35.1% | 122,812,388 | −70.7% | 2,766 | −96.0% | 350,358 | −27.4% |
| r4 | 2,368,172,744 | −79.5% | 656,298,275 | −93.3% | 21,120 | −98.9% | 1,488,405 | −72.0% |
| self | 30,151,700,057 | −18.2% | 5,618,014,394 | −54.5% | 49,597 | −96.7% | 18,234,253 | −13.4% |

Hashes per marker over the three graphs, r2 / r4 / self: 58 / 401 / 32 before,
2.3 / 4.4 / 1.1 after. They follow the size of the largest group before, and
the number of repositories after.

Answers sha256: `30df5b76cf316132d7f7c1db5faf656205f99d481cc0ac14e26e159f6b91206f`
(identical to the baseline, over the same graphs). What is left on self is
mostly reading the graph.
