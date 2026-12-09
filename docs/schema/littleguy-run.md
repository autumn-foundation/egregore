# littleguy-run JSONL, version 1

**Status:** Active. ADR 0008 names this format. zerg writes it from the
spans that its OTLP relay keeps for each agent. `eg import littleguy-runs`
and `POST /feed/runs` of `eg serve` read it.

The format carries what a run did, never what it said. It has no prompt,
no model output, no tool input and no tool output. Unknown keys are
refused, so a writer cannot add text by accident.

## Line shape

One JSON object per line. A blank line is skipped.

```json
{"format":"littleguy-run/1","agent":"vesper","session":"chat-42","run":"4bf92f3577b34da6a3ce929d0e0e4736","trigger":"chat","started_at":"2026-12-07T10:00:00Z","finished_at":"2026-12-07T10:01:30Z","outcome":"error","tools":[{"name":"board__post","calls":2,"errors":1},{"name":"run_code","calls":1,"errors":0}],"error_kinds":["tool_error"]}
```

| Field | Type | Required | Rule |
|---|---|---|---|
| `format` | string | yes | Always `littleguy-run/1`. |
| `agent` | string | yes | The agent name: 1 to 64 of `a-z`, `0-9`, `-`, `_`, `.`. |
| `session` | string | yes | 1 to 128 printable ASCII characters, no space. |
| `run` | string | yes | 1 to 128 printable ASCII characters, no space. Unique per agent. zerg uses the trace id. |
| `trigger` | string | no | `chat`, `tick`, `wake` or `other`. Absent means `other`. |
| `started_at` | RFC 3339 | yes | |
| `finished_at` | RFC 3339 | yes | Not before `started_at`. |
| `outcome` | string | yes | `ok`, `error` or `cancelled`. |
| `tools` | array | no | At most 64 entries, one per tool name, names unique. |
| `tools[].name` | string | yes | 1 to 64 printable ASCII characters, no space. |
| `tools[].calls` | integer | yes | 1 or more. |
| `tools[].errors` | integer | no | 0 to `calls`. Absent means 0. |
| `error_kinds` | array | no | At most 16 codes, each 1 to 64 of `a-z`, `0-9`, `_`, `.`, `-`. |

A line that breaks a rule fails the whole batch with its line number and
field, and nothing is written.

## Records

Each line becomes agent-memory records (`docs/schema/agent-memory.md`).
Every record has `agent_kind` `littleguy`, `observed_at` = `started_at` and
`ingested_at` = `finished_at`, so a batch sent twice writes the same
records. `source_artifact_path` is `littleguy-run:<agent>/<run>` and
`source_artifact_hash` is the BLAKE3 of the canonical line.

| Record | Key | Notes |
|---|---|---|
| `Agent` | `agent` | The same node that a write of the agent under `eg serve` uses, when that write names `agent_kind` `littleguy`. |
| `AgentSession` | `agent`, `session` | `SESSION_OF` the agent. |
| `AgentRun` | `agent`, `run` | Summary `AgentRun outcome=<outcome> exit_reason=<first error kind or none>`, which `eg query sessions` parses. `started_at` and `finished_at` set, so `link-logs` can correlate an error signature in its window. `SESSION_OF` the session. |
| `AgentTurn` | the run | One turn, index 0. `AUTHORED_BY` the run. A `ToolCall` needs a turn. |
| `ToolCall` | the run, the tool name | One per tool. `tool_kind` `other`, `arguments_summary` `<calls> calls, <errors> errors`, `status` `failed` when `errors` > 0, else `succeeded`. `AUTHORED_BY` the turn. |

The error kinds ride in the `text` of the `AgentRun`, sorted and joined by
commas. A run is a record of what happened. It is never evidence for an
agent claim, and it confers no verification.
