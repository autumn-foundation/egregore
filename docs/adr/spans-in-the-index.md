# ADR: Spans in the Index

## Status

Accepted, 2026-12-13. Built from 2026-12-14; see "As built" at the end.
Mark asked: "what if we collected it in egregore?"
"It" is the OpenTelemetry of the littleguy fleet. zerg ADR
`runtime-in-the-index` (wheelhorsedev/zerg) is the fleet half. The new
feed format is [`docs/schema/span-rollup.md`](../schema/span-rollup.md).

Amended 2026-12-14 by [ADR 0014](0011-an-ephemeral-sidecar-store.md):
raw spans are kept for a rolling window in an unversioned Parquet
sidecar store beside the graph, read with DuckDB, not only in an OTLP
backend. The rollup design below is
unchanged; the statements here that raw traces stay outside the index are
superseded by ADR 0014.

## Context

zerg is the one OTLP collector of the fleet. Each agent sends its
traces, metrics and logs to zerg. zerg keeps the newest 300 traces in
memory for its Telemetry page and sends each batch to the backend of
the owner. That backend is OpenObserve on Fly by plan, and nothing by
default.

The index already takes part of this stream (ADR 0008):

- `/feed/runs` takes one `littleguy-run/1` line per run: agent,
  session, outcome, tool call counts and error kinds. It becomes
  `AgentRun` and `ToolCall` records.
- `/feed/logs` takes the warnings and errors of an agent. `scan-logs`
  makes `ErrorSignature` records with structured frames,
  `resolve-frames` binds a frame to a `Symbol`, and `link-logs` binds a
  signature to the runs around it.

So the index already turns runtime evidence into code-linked facts. It
has no view of the spans themselves: which instrumented function is
slow, which one fails, and whether that changed at a commit.

### Why the index cannot hold raw spans

The store is a bi-temporal graph. Every record is a versioned node
with provenance, and every query lane is deterministic over an
unchanged store. A fleet of ten agents sends on the order of a hundred
thousand spans a day. As nodes they cost about 2 KiB each with their
indexes, so about 6 GiB a month, and each one is a fact that no lane
reads twice. A trace search (all spans of trace X, the slowest call
this morning) is a time-series question. The graph answers it badly,
and an OTLP backend answers it well.

The log domain solved the same problem. It keeps deduplicated
signatures, hourly occurrence buckets and a few bounded exemplars,
never the raw lines. Spans take the same shape.

## Decision

### A span signature, not a span

zerg rolls spans up before they reach the index (zerg ADR
`runtime-in-the-index`). The feed sends one `span-rollup/1` line per
signature and hour. A signature is the tuple:

| Part | From the span |
|---|---|
| `service` | Resource `service.name` |
| `revision` | Resource `vcs.ref.head.revision`, else absent |
| `name` | Span name, with ids and numbers templated out |
| `code` | `code.file.path` and `code.line.number` (or the older `code.filepath` and `code.lineno`), else `code.function.name` |

A line carries the count, the error count, the error kinds, a latency
sketch (p50, p95, max) and at most three exemplar trace ids. No
attribute value, prompt, model output or tool text enters it.

### Records

`eg import span-rollups` and `POST /feed/spans` read the format. They
write two node kinds in a new runtime domain, `span:v1:`:

| Kind | Identity | Payload |
|---|---|---|
| `SpanSignature` | repository, service, revision, name, code location | first and last seen, total count, total errors |
| `SpanBucket` | signature, hour | count, errors, error kinds, p50/p95/max in microseconds, the histogram, exemplar trace ids |

Both have trust class `runtime_observation`, like a log signature. A
slow span is the program's claim about its own run. It is never
evidence for a claim, and never verification.

### Spans resolve to code with the frame ladder

`resolve-frames` gains the span signature as a second input. The code
location of a signature is a frame with `frame_index` 0, and it takes
the same ladder: `resolved`, `ambiguous`, `path_only`, `unresolved`,
`external`. The edge is `SPAN_RESOLVES_TO`, with the same closed
`frame_resolution` set.

With a `revision`, the ladder runs against that commit, so a span of an
older release still finds the symbol it ran. With none, it runs
HEAD-anchored and the edge carries `revision_unpinned`. A span of a
service whose repository is not in the store is `unresolved` with the
basis `repository_absent`. That is honest: the index of an owner holds
the repositories that the owner picked, and a span of code outside them
has no symbol to find.

### What the lanes gain

No new lane is needed for the first cut. Three lanes read the new
records:

- `blast_radius` gains rows in its `runtime` section: for each symbol
  in the set, the span signatures that resolve to it, with the count,
  the error rate and p95 of the last 7 days. A percentile over many
  hours comes from the merged histograms, never from hourly
  percentiles. A change to a hot or
  failing path says so in the one call an agent makes.
- `query error-context` lists the span signatures of a symbol beside
  its log signatures.
- A new lane, `query hot-paths`, lists signatures by error rate or p95
  for a repository or a path prefix, with `--since` and a revision
  range. It answers "what got slower at this commit" by comparing the
  buckets on each side of the range. It follows every invariant: a
  deterministic order, citations, typed absence (`no_spans`,
  `no_resolved_spans`) and the `runtime_observation` disclaimer.

### Retention

A bucket is an hour of one signature. A release of littleguy has about
40 span names, so a busy fleet writes about 1,000 buckets a day, about
30,000 a month, about 60 MiB a month. `eg forget --runtime-before
<date>` drops buckets past the retention of the owner (30 days by
default, as `zerg-otel`). Signatures stay, so a lane can still say a
path once ran.

## Alternatives Considered

### Every span as a node

Rejected. About 100 times the storage, and no lane reads a single span.
Raw traces belong in an OTLP backend.

### An OTLP receiver in `eg serve`

Rejected. zerg already authenticates each agent, stamps the owner and
fans batches out. A second receiver would copy that, and would put
prompt-bearing attributes one parse away from the store. zerg sends
data, not records, and egregore owns each record shape (ADR 0008).

### Egregore as the whole backend

Rejected. It would need trace search, a waterfall, retention by bytes
and dashboards. OpenObserve has them. The index adds the one thing that
no backend has: the link from a span to a symbol, its callers, its
tests and its history.

## Consequences

- The runtime domain gains two node kinds and one edge label. The domain
  `SCHEMA_VERSION` of the new domain starts at 1. No existing domain
  bumps.
- `blast_radius` answers are only as good as the code locations of the
  spans. A span with no location signature resolves nothing, so the
  littleguy span layer must keep its location attributes on, and its
  builds must stamp the commit (zerg ADR `runtime-in-the-index`).
- The raw traces of the fleet stay outside the index: in zerg memory for
  the newest 300, and in the backend of the owner.

## As built

Two choices of the build differ from the text above. Both keep fewer moving
parts, and neither changes what a lane answers.

- **The log domain, not a new `span:v1:` domain.** `SpanSignature` and
  `SpanBucket` live in the `log` domain at `LOG_SCHEMA_VERSION`, with `log:v3:`
  ids and their payload in the `log` field (`log_kind` `span_signature` and
  `span_bucket`). A new domain would have needed its own feed slot, daemon
  ingest domain, version gates and forget path. The log domain already has
  them, and it already holds runtime observations of the same trust class.
- **`FRAME_RESOLVES_TO`, not a new `SPAN_RESOLVES_TO`.** The code location of
  a span is frame 0, so the edge is the frame edge, with its closed
  `frame_resolution` set. The validator accepts a `SpanSignature` as its
  source. `revision_unpinned` and `repository_absent` are the `basis` of a
  span in the `resolve-frames` envelope and in `blast_radius` rows; a
  `repository_absent` span points at a `Diagnostic` that says so.
- **Signature totals come from buckets.** A `SpanSignature` holds identity
  only. Its first hour is its valid time. Counts and percentiles are read
  from its buckets, so a resent hour never double-counts.
- **`hot-paths` matches releases by symbol.** A range pairs a HEAD
  signature with the BASE one that resolved to the same symbol, so a
  function that moved still meets itself. A span that does not resolve
  matches by location. The typed absences are `no_spans` and
  `unknown_revision` (errors) and `no_resolved_spans` (a diagnostic).
- **`blast_radius` resolves spans when it runs.** The feed writes no edge.
  The lane runs the same ladder over the store it reads, so a fed store needs
  no resolution pass, and a span follows the code when it moves.
