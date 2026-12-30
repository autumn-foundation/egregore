# `query trust-audit` baselines (Bolt)

Deterministic counters for `eg query trust-audit --graph`, recorded with
`scripts/perf/trust-audit-callgrind.sh`. Wall-clock is not a counter here:
the containers these runs use have shared vCPUs.

## Workload

`eg scan` graphs of rising size: semver `280ebcb`, serde_json `fb0e084`,
ripgrep `3e85c6c` and, with `--large`, bevy_ecs of bevy `bdeecf1`.

`lane` is the inclusive cost of `query::trust_audit::trust_audit`. The rest is
mostly the read of the graph. `per record` is `lane` divided by the records.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/trust-audit-callgrind.sh /path/to/corpus --large --out-dir /tmp/ta
```

## Baseline (trunk c88f68b)

| graph | records | Ir | `lane` | share | per record |
|---|---:|---:|---:|---:|---:|
| semver | 1,389 | 49,611,452 | 6,791,142 | 13.7% | 4,889 |
| serde_json | 11,816 | 739,870,723 | 471,241,040 | 63.7% | 39,881 |
| ripgrep | 48,777 | 6,485,785,927 | 5,561,660,348 | 85.8% | 114,022 |
| bevy_ecs | 184,918 | 54,876,315,848 | 51,674,747,874 | 94.2% | 279,447 |

The lane audits an edge by the kind of its source node, and a tombstone by the
kind of its target. `GraphRecord::resolve_node_kind_in_batch` finds that kind
by a scan of all records from the end. So the cost is edges times records, and
the cost per record grows with the graph.

Answers: 16 (JSON and text over semver, serde_json, ripgrep and a history of
semver, and over a forged copy of each that has violations), sha256
`2f8c04d5b949b01edc2b060ed6e012742b22754ff55f65111a038ee835cbb6cc`.
