# `eg serve`

Serves the `eg mcp` tools over streamable HTTP, for a fleet of agents on
other machines (ADR 0008). `eg mcp` stays the stdio path for one local
agent. Both are clients of the local daemon, so start `eg daemon` for the
store first.

```sh
export EGREGORE_SERVE_TOKEN="$(openssl rand -hex 32)"
eg daemon start --data-dir /data/.egregore
eg serve --data-dir /data/.egregore --listen 127.0.0.1:8080 \
  --repo-path /data/checkout --allowed-host eg-mark.sprites.app
```

On start it prints one line, `{"listening":"127.0.0.1:8080"}`. With
`--listen 127.0.0.1:0` the line names the port the OS chose.

## Routes

| Path | Token | Answer |
|---|---|---|
| `/mcp` | required | MCP over streamable HTTP. Stateless, JSON responses, no session |
| `/health` | none | `{"ok":true}`. Reads nothing from the store |
| anything else | n/a | 404 `not_found` |

## The serve token

- Every `/mcp` request needs the token, as `Authorization: Bearer <token>`
  or as `Egregore-Token: <token>`. A missing or wrong token answers 401
  `unauthorized` before any tool runs.
- Use `Egregore-Token` when a proxy in front of `eg serve` takes
  `Authorization` for itself. A Sprite URL does: zerg sends its org token
  there. When both headers are present, `Egregore-Token` decides, and a
  wrong one does not fall back to the bearer.
- The token comes from `EGREGORE_SERVE_TOKEN` only, never a flag or a
  file. `eg serve` refuses to start when it is unset or shorter than 32
  characters.
- The comparison hashes both sides with BLAKE3 and compares the digests in
  constant time.

## What a caller cannot choose

- The store: every tool reads and writes `--data-dir`. A `data_dir`
  argument is ignored.
- The working tree for freshness verdicts: every tool uses `--repo-path`
  (default: the working directory). A `repo_path` argument is ignored.
- The `Host`: rmcp refuses a request whose `Host` is not loopback or an
  `--allowed-host` value (403), which blocks DNS rebinding.

## Who wrote it: `Egregore-Author`

A write tool (`record_observation`, `record_failure`, `record_decision`)
needs the header
`Egregore-Author: agent=<name>; session=<id>`. Each value is 1 to 128
characters of ASCII letters, digits, `-`, `_`, `.`, `:` and `/`; both keys
appear once, and no other key is allowed. Under `eg serve` the header
replaces the `agent_id` and `session_id` arguments of the call, so an
agent cannot write as another agent.

- No header: `author_required`. Nothing is written.
- A malformed header: `author_malformed`. Nothing is written.

The header is trusted only because the caller holds the serve token. zerg
holds the token, sets the header from the calling agent's own MCP token,
and drops any header the agent sent. Read tools ignore it.

## Protocol versions

rmcp 1.7 serves the MCP protocol versions up to `2025-11-25`. A client
that speaks only the 2026-07-28 era must fall back to one of those. The
zerg gateway probes each upstream and does so.

## Exit codes

`eg serve` runs until it is stopped. It exits 1 when the token is missing
or short, or the address cannot be bound.

## The code feed: `/feed/code` and `/feed/status`

zerg feeds the index of an owner (zerg ADR `a-shared-index`). It sends
data, never records. For code it names a repository and a git remote, and
`eg serve` does the rest on its own host. Both paths need the serve token.
Agents never reach them: zerg forwards only MCP calls to an index.

```text
POST /feed/code
Authorization: Bearer $EGREGORE_SERVE_TOKEN
{"repo": "acme/widget",
 "remote": "https://zerg.example/git/acme/widget.git",
 "git_authorization": "Bearer <short-lived token>"}
```

- `202 {"ok":true,"state":"running"}`: the run started.
- `409 feed_busy`: another run is busy. Try again later.
- `400 invalid_repo` (not `owner/name` of letters, digits, `-`, `_`, `.`),
  `invalid_remote` (not `https`, or carries a user), `invalid_git_authorization`
  (holds a line break), `invalid_feed` (the body does not parse).

A run:

1. Clones the repository into `--feeds-dir` (default `<data-dir>.feeds`,
   beside the store, never in it), or fetches it and resets to the newest
   commit of its default branch. Each run points `origin` at the remote it
   names and fetches the remote `HEAD`, so a moved repository or a renamed
   default branch feeds from where it is now.
2. Runs `eg scan-history --repo-id-override <repo>`, resuming from the last
   output. A history that cannot resume (a force push) replays in full.
3. Sends only the lines that are new since the last output to the daemon,
   with `eg ingest --adapter daemon` as agent `zerg-feed`. Lines are sorted
   and deterministic, so the set difference is exactly the new records.

`git_authorization` reaches git through `GIT_CONFIG_*` environment
variables only. It is never on a command line, in a file, or in a status
answer.

`GET /feed/status` answers the last run of each repository:

```json
{"ok": true, "repos": {"acme/widget": {"state": "done",
  "started_at": "...", "finished_at": "...",
  "head": "<sha>", "records_sent": 42}}}
```

A failed run carries `error`, one line of at most 400 characters. The
status lives in memory, so a restart forgets it, and the next run rebuilds
it.

Not in this slice: embeddings. A daemon ingest writes no vectors, so
`search_code` on a fed store reports that the store has no semantic index.
Agent branches (`lg/<agent>/*`) are not fed yet either.

## The GitHub feed: `/feed/github`

```text
POST /feed/github
{"repo": "acme/widget", "api_base": "https://zerg.example/sm/github",
 "token": "<token for the api base>"}
```

It answers `202 {"ok":true,"state":"running"}`, and its run shows in
`GET /feed/status` under `github:acme/widget`. It shares the one running
slot with the code feed, so a busy feed answers `409 feed_busy`.

A run calls `eg import github <repo> --api-base <api_base>` with the token
in `GH_TOKEN` only (`GITHUB_TOKEN` of the host is removed), keeps the state
file under `--feeds-dir`, and sends the records to the daemon. The import
moves its checkpoint forward in a copy of the state file. The copy
replaces the state only after the daemon took the records, so a run that
fails to send imports the same records again next time. zerg names
its own `/sm` proxy as the API base, so the GitHub token of the owner never
leaves zerg. `api_base` must be `https` (`invalid_api_base` otherwise), and
the token must be one non-empty line (`invalid_git_authorization`).

## The data feeds: runs, board posts, projects and logs

Each data feed takes one batch in the body of a `POST`, at most 4 MiB, and
answers when the batch is written:

| Path | Body | Records |
|---|---|---|
| `/feed/runs` | `littleguy-run/1` JSONL (`docs/schema/littleguy-run.md`) | `AgentSession`, `AgentRun`, `AgentTurn`, `ToolCall` |
| `/feed/board` | `board-post/1` JSONL (`docs/schema/board-post.md`) | An `Observation` of the author per post, with the post as an `Artifact` |
| `/feed/project` | One local project JSONL file (`docs/schema/local-project-jsonl.md`) | `Task`, `AcceptanceCriterion`, `ExternalLink` |
| `/feed/logs?agent=<name>` | Log text of one agent | `scan-logs` records under the repository `littleguy/<agent>` |

```json
{"ok": true, "records_sent": 7}
```

- `400 invalid_batch` with `line`, `field` and `problem`: a line breaks a
  rule of its format. Nothing of the batch is written. The answer names
  the field, never a value. A project batch answers `line` 0: the
  importer names no line, only that one breaks the format.
- `400 invalid_project`: the project file has no header with a slug of
  `a-z`, `0-9`, `-`, `_` and `.`.
- `400 invalid_agent`: the log feed names no agent, or a name that is not
  1 to 64 of `a-z`, `0-9`, `-`, `_` and `.`.
- `409 feed_busy`: another batch is being written. Send it again later.
- `502 feed_failed` with a one-line `detail`: a reader or the daemon failed.

A batch goes to the daemon one domain at a time, in a fixed order, under
agent `zerg-feed`. The daemon makes the `EXTERNAL_HANDLE`, `OWNED_BY_TASK`
and `CLOSES_ACCEPTANCE_CRITERION` edges of project records itself, so the
feed leaves those edges out of the batch.

A run line and a post line make the same records each time, so a batch
sent twice writes nothing new. Lines of one batch that share a record,
such as two runs of one agent or two posts of one author, write it once.
A session of two runs spans the first start and the last end of the
batch. Each log batch is its own log source, named
by the hash of its text, so two batches of one hour add up.
