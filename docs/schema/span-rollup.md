# span-rollup JSONL, version 1

**Status:** Proposed. ADR [spans-in-the-index](../adr/spans-in-the-index.md)
names this format. zerg writes it from the spans that its OTLP relay
takes for each owner. `eg import span-rollups` and `POST /feed/spans` of
`eg serve` read it.

The format carries how a code path ran, never what it said. It has no
attribute value, no prompt, no model output and no tool text. Unknown
keys are refused, so a writer cannot add text by accident.

## Line shape

One JSON object per line. A blank line is skipped.

```json
{"format":"span-rollup/1","service":"littleguy","revision":"0c039b0e5a1f4b8f0d6a2c9e7b1d3f5a8c0e2d4b","name":"execute_tool {name}","code":{"path":"crates/littleguy/src/tools/run.rs","line":88},"hour":"2026-12-13T22:00:00Z","count":41,"errors":3,"error_kinds":["timeout"],"p50_us":1200,"p95_us":48000,"max_us":91000,"histogram":{"base_us":1,"counts":[[10,30],[16,8],[17,3]]},"exemplars":["4bf92f3577b34da6a3ce929d0e0e4736"],"agents":["vesper","scout"]}
```

| Field | Type | Required | Rule |
|---|---|---|---|
| `format` | string | yes | Always `span-rollup/1`. |
| `service` | string | yes | 1 to 64 of `a-z`, `0-9`, `-`, `_`, `.`. |
| `revision` | string | no | A 40-hex commit id. Absent means unpinned. |
| `name` | string | yes | 1 to 128 printable ASCII characters. zerg templates digits and hex runs to `<N>`. |
| `code` | object | no | At most one of the two shapes below. Absent means no location. |
| `code.path` | string | with `line` | A relative path, 1 to 256 characters, no `..`, no leading `/`. |
| `code.line` | integer | with `path` | 1 or more. |
| `code.function` | string | alone | 1 to 200 printable ASCII characters. |
| `hour` | RFC 3339 | yes | Floored to the hour, UTC. |
| `count` | integer | yes | 1 or more. |
| `errors` | integer | no | 0 to `count`. Absent means 0. |
| `error_kinds` | array | no | At most 16 codes, each 1 to 64 of `a-z`, `0-9`, `_`, `.`, `-`. |
| `p50_us`, `p95_us`, `max_us` | integer | yes | Microseconds. `p50_us` <= `p95_us` <= `max_us`. |
| `histogram` | object | yes | The latency histogram of the hour, so buckets merge across hours. |
| `histogram.base_us` | integer | yes | Always `1` in version 1. |
| `histogram.counts` | array | yes | Pairs `[index, count]`, sorted by index, indexes unique, each count 1 or more, at most 64 pairs. Index `i` holds latencies in `[2^i, 2^(i+1))` microseconds, `i` from 0 to 40. The counts add up to `count`. |
| `exemplars` | array | no | At most 3 trace ids of 32 lowercase hex. |
| `agents` | array | no | At most 16 agent names, sorted, unique, same rule as `littleguy-run/1`. |

A line that breaks a rule fails the whole batch with its line number and
field, and nothing is written. Two lines with the same signature and
hour in one batch fail it too: the writer merges them first.

## Records

Each line becomes records of the `span:v1:` domain. `observed_at` is
`hour`, so a batch sent twice writes the same records.
`source_artifact_path` is `span-rollup:<service>/<hour>` and
`source_artifact_hash` is the BLAKE3 of the canonical line.

| Record | Key | Notes |
|---|---|---|
| `SpanSignature` | repository, `service`, `revision`, `name`, `code` | `first_seen` and `last_seen` move with each bucket. The totals add up. The repository is the one that `/feed/spans?repo=<pick>` names for the batch, else empty (`repository_absent`). zerg names it from the service map of the owner. |
| `SpanBucket` | signature, `hour` | Every numeric field of the line, the histogram, the error kinds, the exemplars and the agents. A later line for the same key replaces the bucket as a new version. |

`resolve-frames` reads each `SpanSignature` with a `code` as a frame at
index 0 and writes `SPAN_RESOLVES_TO` edges. Both kinds have trust class
`runtime_observation`.

## Percentiles over many hours

Hourly percentiles do not merge. A lane that reports a percentile over
more than one hour (the 7-day p95 of `blast_radius`, a revision range of
`hot-paths`) adds the histogram counts of the buckets index by index and
reads the percentile from the sum. It reports the upper edge of the
histogram bucket that holds the percentile, so the answer is within a
factor of two, and it says so. `p50_us`, `p95_us` and `max_us` stay exact
for one hour, and `max_us` merges as a maximum.
