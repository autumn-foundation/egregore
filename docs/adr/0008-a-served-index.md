# ADR 0008: A Served Index for a Fleet of Agents

## Status

Proposed, 2026-12-07. Nothing here is built. zerg ADR `a-shared-index`
(wheelhorsedev/zerg) is the fleet half; littleguy ADR `the-shared-index`
(autumn-foundation/littleguy) is the agent half.

## Context

Mark wants one shared Egregore index per owner of a littleguy fleet, so
every coding agent of that owner gets code, agent, log and project
intelligence from the same store. zerg, the control plane of the fleet,
runs the index on a dedicated Sprite (a small cloud VM) per owner and
feeds it. Agents reach it only through zerg's MCP gateway.

Egregore today is local first:

- `egregored` owns one data directory, binds `127.0.0.1`, and serves
  HTTP/1.1 with a bearer token from `egregored.json` (ADR 0003,
  `docs/schema/daemon-api.md`).
- `eg mcp` is a stdio MCP server with seven read-only tools over that
  daemon (`docs/cli/mcp.md`).
- Writes come from the CLI (`eg write observation|failure|...`,
  `eg ingest --adapter daemon`, the importers).

A remote caller cannot spawn a stdio process, and must not open the
daemon port to the network. Agents also need the write side, under an
author they cannot forge, and they need the most useful answer, the
blast radius of a change, as one call rather than six lanes.

An earlier benchmark compared a team of agents with Egregore against a
team without it, scored on "did they build it". Both built it. Shared
memory does not change that outcome. It changes cost, repetition and
collisions, so the fleet measures those (zerg ADR `a-shared-index`).
This ADR adds the surfaces that the measurement needs.

## Decision

### `eg serve`: MCP over streamable HTTP

- `eg serve --data-dir <dir> --listen <addr>` serves MCP over streamable
  HTTP (rmcp's `transport-streamable-http-server`), both the 2026-07-28
  and the legacy protocol eras. It is a client of the local daemon, as
  `eg mcp` is. The daemon still binds loopback only. `eg serve` is the
  one process that listens beyond it.
- Every request needs `Authorization: Bearer <serve token>`. The token
  comes from the environment (`EGREGORE_SERVE_TOKEN`), never a file in
  the repository. A missing or wrong token answers 401 before any tool
  runs.
- `eg serve` exposes the `eg mcp` tools unchanged, plus the tools below.
  The seven existing tool contracts do not change (issue #194).

### Who wrote it: a trusted author header

- A write tool takes no author argument. The author comes from the
  header `Egregore-Author: agent=<name>; session=<id>`, which `eg serve`
  trusts only because the caller holds the serve token. zerg sets it from
  the MCP token of the calling agent and drops any header the agent sent.
- A write with no author header answers `author_required`. So nothing in
  the store is an anonymous claim.
- The author becomes the `Agent` and `AgentSession` provenance of the
  record, as the transcript importers record it today. The standing
  rule holds: an agent claim is never evidence for itself.

### Write tools

Each tool wraps the existing writer, with its validation, redaction and
evidence-link rules:

| Tool | Wraps | Notes |
|---|---|---|
| `record_observation` | `eg write observation` | At least one evidence link, as today. `supersedes` and `contradicts` map to `--supersedes`/`--contradicts` |
| `record_failure` | `eg write failure` | Failure kind from the closed set |
| `record_decision` | New `eg write decision`, the `Decision` shape of `docs/schema/agent-memory.md` | Cites what it decides about. `eg decide` is the promotion verb, not this |

There is no tool for a code fact, a verification record, or a project
record. Those come only from feeds and importers, so an agent cannot
mint a `verification:` record over MCP (the gap that issue #115
documents for `eg write verification`).

### `blast_radius`: one call, every domain

`blast_radius` takes a handle (symbol, file, record ID, or a list of
changed paths) or a commit range `base..head`. For a range it reuses
`range_deltas` (#118) to find the changed symbols, then answers one
envelope with one section per domain:

| Section | Reuses |
|---|---|
| `code` | `change-impact` (#76) at `--depth 2`, `transitive-callers` (#139), `who-imports` (#444), `who-constructs` (#471) with `e0063_risk`, `public-api-deltas` (#157) for a range |
| `tests` | `tests_for_symbol`, `verification-coverage` (#109) |
| `branches` | Other open agent branches whose changed symbols meet this set |
| `project` | `task-overlap` (#150), `criteria-coverage` (#115) |
| `history` | `failures`, `coupling` (#153) |
| `runtime` | `error-context` (#324) over signatures whose frames resolve into the set |

It is a composition: no new node kind, edge label, or trust class. Each
row keeps the trust class and citation handle of its lane, and the
envelope carries the `change-impact` disclaimer: rows are leads, never
proof of breakage. The answer is deterministic and byte-identical
across runs on an unchanged store, like every lane. `eg query
blast-radius` is the CLI form.

### Branches as snapshots

The `branches` section needs each open agent branch in the store. The
code feed runs `scan-history` over the default branch and each
`lg/<agent>/*` ref. A branch commit is an ordinary commit snapshot, so
no schema changes. A ref that disappears (merged or deleted) drops out
of `branches` by the corpus rules of `docs/cli/corpus-modes.md`.

### Feed formats

zerg sends data, not records. Egregore owns every record shape.

| Feed | Format | Egregore side |
|---|---|---|
| GitHub | Existing `eg import github --api-base <zerg proxy>` | No change |
| Inbox proposals | Existing local project JSONL | No change |
| Runtime logs | A log text batch per agent and hour | Existing `scan-logs`, then `link-logs` |
| Agent runs | New `littleguy-run` JSONL: agent, session, run id, start, end, outcome, tool names, error kinds. No prompt, no tool input or output | New importer, `eg import littleguy-runs`, into `AgentSession`, `AgentRun`, `ToolCall` |
| Board posts | New `board-post` JSONL: board, thread, post id, author, time, redacted text | New importer, `eg import board`, into `Observation` with the post as provenance |

Both new formats get a schema document under `docs/schema/` before code.

## Alternatives Considered

### Open the daemon port

Rejected. ADR 0003 binds loopback on purpose, and the daemon API is
not an agent surface.

### Let zerg write records

Rejected. zerg would copy Egregore's schema, redaction and idempotency
rules, and drift from them.

### Author as a tool argument

Rejected. Any agent could write as any other, and `track-record` and
`conflicts` would lose their meaning.

## Consequences

- Egregore gains one listening process with its own token. Tests cover
  the 401 path, the author header, and that a header from the agent is
  never trusted without the serve token.
- `blast_radius` is the main reason an agent calls the index. Its
  answer is only as complete as the lanes it reuses, so the zerg
  experiment scores its recall and precision on real merges.
- Two importers and two input schemas are new. Everything else reuses
  shipped lanes.
