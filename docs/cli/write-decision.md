# Recording a decision: `eg write decision`

`eg write decision` records a decision live as a typed, citable `Decision`
node in the agent-memory domain (ADR 0008). Agents that share one index read
each other's decisions, so a later agent sees why a choice was made before it
makes the opposite one.

```bash
eg write decision \
  --agent-id vesper \
  --session-id run-42 \
  --observed-at 2026-12-07T10:00:00Z \
  --source-handle "src/parser.rs:sha256:abc" \
  --decision "Keep the parser single pass" \
  --rationale "A second pass doubles the scan time on large repos" \
  --scope src/parser \
  --confidence 0.9 \
  --evidence-target codegraph:v9:deadbeef... \
  --out decision.jsonl
```

## Fields

| Flag | Meaning |
|------|---------|
| `--agent-id`, `--session-id`, `--observed-at`, `--source-handle` | The provenance contract of `eg write observation`. All required. |
| `--agent-kind` | Published enum; defaults to `other`. |
| `--decision` | The decision. Required. |
| `--rationale` | Why. Required. |
| `--scope` | Repository, module or task the decision covers. Required. |
| `--confidence` | In `[0.0, 1.0]`; defaults to 0.9. |
| `--evidence-target` | One or more record IDs. At least one. |
| `--evidence-domain` | `codegraph` (cited via `OBSERVES`, the default) or `verification` (`VALIDATED_BY`). |
| `--out` | The JSONL file to write. |

A missing field prints `{"code":"missing_field","field":...}` on stderr,
exits nonzero and writes no file. A malformed value prints `invalid_field`
plus an `expected` field naming the accepted shape (for `--confidence 2`:
`{"code":"invalid_field", "field":"confidence", "expected":"a number in [0.0, 1.0]"}`).
Messages never echo the decision text or the rejected value.

## The record

The batch holds the `Agent`, `AgentSession` and `Decision` nodes plus the
`SESSION_OF` and `AUTHORED_BY` edges. The `Decision` carries
`decision_text`, `rationale_summary` and the evidence links. Text is
redacted before storage. The record ID is content-addressed over the
provenance, confidence, scope, decision, rationale, evidence and source
handle, so the same inputs write byte-identical output, and a different
scope makes a different record.

A decision is an agent claim. It is never evidence for itself, and its
trust class is `agent_unverified` until a passing verification record backs
it (see `docs/cli/query.md`).

Ingest the file with `eg ingest decision.jsonl --adapter embedded`, or write
through the MCP `record_decision` tool, which builds the same batch.

A `Decision` may carry `OBSERVES` (code), `EXPLAINS_CHANGE` (a commit or
change) and `VALIDATED_BY` (verification) links: `docs/schema/agent-memory.md`
§6a lists it as a source for all three. The daemon's write gate and
`eg validate` read that one table, so the batch the CLI writes and the batch
`record_decision` sends are accepted by both (issue #549; before it, the
daemon refused every code-cited decision while embedded ingest kept it).
