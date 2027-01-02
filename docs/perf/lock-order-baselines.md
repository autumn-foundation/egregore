# `query lock-order` baselines (Bolt)

Deterministic counters for `eg query lock-order --graph`, recorded with
`scripts/perf/lock-order-callgrind.sh`. Wall-clock is not a counter here: the
containers these runs use have shared vCPUs.

## Workload

`eg scan` graphs of ripgrep `3e85c6c`, bevy_ecs of bevy `bdeecf1` and tokio
`96a844a`, with the default flags of the lane. The answers also cover this
repository at `dae883f`.

`lane` is the inclusive cost of `query::lock_order::lock_order`; most of the
rest is the read of the graph. `callees` asks which functions a call may be of.
`rewrite` writes macros such as `assert!(..)` as calls, so that the syntax tree
holds what they run. `parses` counts calls into Tree-sitter's parser.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/lock-order-callgrind.sh /path/to/corpus --out-dir /tmp/lo
```

## Baseline (trunk dae883f)

| graph | records | Ir | `lane` | `callees` | share | `rewrite` | share | parses |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| ripgrep | 51,626 | 2,224,912,948 | 1,171,512,209 | 290,610,260 | 13.1% | 212,833,843 | 9.6% | 703 |
| bevy_ecs | 188,988 | 18,257,045,376 | 14,663,830,644 | 6,127,037,913 | 33.6% | 3,623,337,746 | 19.8% | 6,293 |
| tokio | 281,627 | 26,008,398,624 | 20,453,933,651 | 7,347,885,851 | 28.3% | 5,484,056,343 | 21.1% | 14,685 |

The lane asks 44,336 times on tokio which functions a call may be of. Each time
it goes through every edge of the calling function, looks up the function at the
other end by its record ID, and then compares the name. A function there has one
edge for each candidate of each ambiguous call.

The rewrite parses a text to find its macros, parses the text with the calls to
see whether that is still Rust, and then parses the same text again for the next
round. The lane parses it once more to walk it. A body with one `assert!(..)` is
parsed four times, for two texts. `swapped-args` and `who-matches` share the
rewrite.

Answers: 28 (`lock-order` with three flag sets, `swapped-args` with three,
`who-matches` with one, over the four graphs), 5,678,909 bytes, sha256
`5fe3f1c995353f8224f55cd87148d9d824ddbd9f61290d59b64e9524d6c95fc6`.
