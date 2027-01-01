# `eg serve`

Serves the `eg mcp` tools over streamable HTTP, for a fleet of agents on
other machines (ADR 0008), and takes feeds of code and reports. `eg mcp` stays the
stdio path for one local agent.

```sh
export EGREGORE_SERVE_TOKEN="$(openssl rand -hex 32)"
eg serve --embed --data-dir /data/index --listen 127.0.0.1:8080 \
  --repo-path /data/checkout --allowed-host eg.example.com
```

It has the [store](../schema/store.md) open in its own process (ADR
[`the-database-is-the-engine`](../adr/the-database-is-the-engine.md)). The feeds write to the
store and the tools ask it.

- `--data-dir` names a store, such as that of [`eg init`](init.md), or a directory that is new
  or empty. A store that an older `eg` made is refused, and stays as it is
  ([store-upgrade.md](store-upgrade.md)).
- While it runs, other `eg` commands can read the store and not write to it.
- `--embed` makes a vector for each function and type, in the background and in memory only
  ([`vectors-beside-the-store`](../adr/vectors-beside-the-store.md)). Without it `search_code`
  answers `embeddings_unavailable`.
- `--engine` has no effect. Older scripts pass it.

On start it prints one line, `{"listening":"127.0.0.1:8080"}`. With
`--listen 127.0.0.1:0` the line names the port the OS chose.

## Routes

| Path | Token | Answer |
|---|---|---|
| `/mcp` | required | MCP over streamable HTTP. Stateless, JSON responses, no session |
| `/feed/code`, `/feed/github`, `/feed/status` | required | [The code feed](#the-code-feed-feedcode-and-feedstatus) and [the GitHub feed](#the-github-feed-feedgithub) |
| `/feed/runs`, `/feed/board`, `/feed/project`, `/feed/logs`, `/feed/spans` | required | [The data feeds](#the-data-feeds-runs-board-posts-projects-logs-and-spans) |
| `/health` | none | `{"ok":true}`. Reads nothing from the store. [The connection closes after it](#connections-without-the-token) |
| anything else | n/a | 404 `not_found` |

The tools answer as [tools.md](../schema/tools.md) says.

## Slow calls and `/health`

Every tool is sync code. `eg serve` runs each tool call on the blocking
thread pool, never on an async worker thread, so a slow call holds only its
own thread. `/health`, the feeds and other calls still answer. A Sprite has few
cores, so without this a few slow calls would stop every worker.

At most four tool calls run at once (`MAX_CONCURRENT_TOOL_CALLS`), so the
bound keeps the CPU and memory of `eg serve` fixed. A call past the bound waits
for a slot. A call whose caller goes away holds its slot until the tool ends.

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

## Connections without the token

Anybody who reaches the port can open a connection, and each one takes an open file of the
process. So a connection that has brought no token is short (`src/serve_door.rs`):

- It ends 10 seconds after it came.
- At most 128 of them are open at once. One more ends the oldest, so a caller with the token
  still gets in.
- After `/health` the server closes it, and the next probe takes a new one.

The first request with the right token admits its connection. From then on none of this holds
for it, and it stays open until the caller closes it.

When the process has no open files left, `eg serve` writes one `accept failed` line to the log
and tries again every 100 ms. Each open connection of a caller with the token takes a file too.

## What a caller cannot choose

- The store: every tool reads and writes `--data-dir`. A `data_dir`
  argument is ignored.
- The working tree for freshness verdicts: every tool uses `--repo-path`
  (default: the working directory). A `repo_path` argument is ignored.
- The `Host`: rmcp refuses a request whose `Host` is not loopback or an
  `--allowed-host` value (403), which blocks DNS rebinding.
- `--any-host` turns that check off, for a proxy that rewrites `Host`. A
  Sprite URL does: its proxy does not send the URL host, so every
  `/mcp` call answered 403 `Forbidden: Host header is not allowed`. zerg
  starts the index with `--any-host`. The serve token still gates every
  route but `/health`, and a rebound name cannot present it. The two
  flags conflict.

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

## Keeping the Sprite awake

zerg runs `eg serve` on a Sprite per owner. A Sprite
pauses soon after its last inbound request, and a pause freezes every
process on it. A code feed answers `POST /feed/code` at once and then runs
for minutes, so the Sprite would pause in the middle of it.

So `eg serve` holds the Sprite task `eg-serve` while it works (`src/sprite_task.rs`),
when `/.sprite/api.sock` exists. The task is put while work runs,
refreshed each minute with an expiry of five minutes, and deleted when the
work ends. A crash costs at most five minutes of compute.

- A feed run (code or GitHub) holds from its start until it ends.
- A served call (`/mcp`, a feed start, a data feed) holds once it runs
  past a second. `/health` and a refused token hold nothing. A tool call
  holds on its own thread too, so one that outlives its caller still holds
  until it ends.
- A host with no socket, such as a laptop or CI, holds nothing.

The test `every_detached_start_on_the_index_sprite_holds_it` lists each
detached start in the serving code. A new spawn fails it until the spawn
holds the Sprite and is listed there.

## Exit codes

`eg serve` runs until it is stopped, and then exits 0. It exits 1 when the
token is missing or short, the store cannot be opened, or the address cannot be bound. A
second stop signal during the drain exits 130.

## Stops and starts in the log

SIGTERM or Ctrl-C stops `eg serve` cleanly. A Sprite sends SIGTERM and kills what
still runs some seconds later. `eg serve` takes no new connection and gives the
requests in flight 5 seconds to end. A feed run that it cut off goes on after its last
commit at the next feed.

It writes a JSON line to stderr when it starts, when it begins to
stop, and when it stopped (`src/run_log.rs`):

```text
{"egregore_event":"service_start","service":"eg-serve","last_run":"clean","last_reason":"sigterm",...}
{"egregore_event":"service_stopping","service":"eg-serve","reason":"sigterm",...}
{"egregore_event":"service_stop","service":"eg-serve","reason":"sigterm",...}
```

`reason` is `sigterm`, `interrupt` or `failed`. `last_run` in the start line says how the run
before it ended:

| `last_run` | Meaning |
|---|---|
| `clean` | It stopped for `last_reason`. |
| `failed` | It returned a failure, which its log names. |
| `unclean` | It ended with no word. `last_phase` is `starting` or `serving`. |
| `none` | No run left a record. |
| `unknown` | The record cannot be read, or another live process holds it. |

An unclean end is a lead, not proof of a crash. With `same_boot: true` the
machine kept running and lost this process, as an out-of-memory kill, a
crash or a restart of the container does. With `same_boot: false` the
machine booted since, as when a host drops a suspended Sprite and wakes it
later. `null` means that the host names no boot (only Linux does).

A `service_stopping` line with no `service_stop` after it means that the
drain took longer than the host allowed.

The record is `eg-serve.run.json` in `--feeds-dir`. It is a
diagnostic: a record that cannot be written never stops the service.

The indexes are saved after a code feed, after 2,000 new versions and at
the stop. A process that is killed loses no write: the next start reads the
log after the last save, which takes longer.

## Memory

[The budget of the store](../schema/store.md#the-budget) has the numbers for this repository.
The tools read what a question reaches, and no copy of the store is kept.

A burst of calls does not leave memory behind (ADR 0022). On x86-64 Linux
the binaries use jemalloc, which returns freed memory while the process is
idle.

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
 "git_authorization": "Bearer <short-lived token>",
 "max_commits": 100}
```

- `202 {"ok":true,"state":"running"}`: the run started.
- `409 feed_busy`: another run is busy. Try again later.
- `400 invalid_repo` (not `owner/name` of letters, digits, `-`, `_`, `.`),
  `invalid_remote` (not `https`, or carries a user), `invalid_git_authorization`
  (holds a line break), `invalid_max_commits` (zero, or wider than a
  `--feed-max-commits` the operator set), `invalid_feed` (the body does not parse).

A run:

1. Clones the repository into `--feeds-dir` (default `<data-dir>.feeds`,
   beside the store, never in it), or fetches it and resets to the newest
   commit of its default branch. Each run points `origin` at the remote it
   names and fetches the remote `HEAD`, so a moved repository or a renamed
   default branch feeds from where it is now. A new clone takes the newest
   `--feed-step-commits` commits, then deepens by the same count until the
   history is whole. Each clone and fetch step is tried three times. A
   step that still fails ends the run, and the next run deepens on from
   the commits that the clone holds. So a link that drops a long transfer
   (`curl 56 Connection reset by peer`) still makes progress.
2. Reads the commits along the first parents from Git and writes each one to the store as
   it goes ([extractor.md](../schema/extractor.md)). There is no child process but git, and no
   file of records. A run that stops early keeps its commits, and the next one goes on
   after the last.

`git_authorization` reaches git through `GIT_CONFIG_*` environment
variables only. It is never on a command line, in a file, or in a status
answer.

### The first commit of the history

`max_commits` is optional: at least 1, and at most `--feed-max-commits` when the operator
set one. It bounds **the first run of a repository** only. That run begins with the newest
`max_commits` commits. Each later run adds what came since, so the history grows. A
larger number later does not bring the older commits: for that, start an empty store and send
the code again.

### Limits (issue #533)

A served host has a fixed amount of memory and often no swap. So a run is bounded:

| Flag | Default | Bounds |
|---|---|---|
| `--feed-max-commits N` | none: the full history, as `eg init` | The newest commits that the first run reads. |
| `--feed-max-rss-mib N` | 4096 | The resident memory of `eg serve` during a feed. |
| `--feed-timeout-secs N` | 1800 | A run reads no new commit after this long. |
| `--feed-step-commits N` | 100 | The commits of one clone step. |

After the commit that passes the memory limit, or that leaves the host less than
512 MiB, the run fails with `feed_memory_exceeded` and keeps what it wrote. The resident memory
comes from `/proc`, so this limit applies on Linux only. Any other failure, such as a failed
clone, is `feed_failed`. A run that reaches its time ends as `done`, and says how far it got.

`GET /feed/status` answers the last run of each repository:

```json
{"ok": true, "repos": {"acme/widget": {"state": "done",
  "started_at": "...", "finished_at": "...",
  "head": "<sha>", "records_sent": 42}}}
```

`records_sent` counts the new versions of nodes and links.

A run that read only the newest commits of a longer history carries
`"history_window": {"max_commits": 100, "total_commits": 418}`. A run that
stopped at its time before the head carries
`"history_progress": {"replayed_commits": 300, "total_commits": 2100}`.
Its `head` is the last commit that it read, and the next run goes on
from there. A failed
run carries `error_code` (above) and `error`, one line of at most 400
characters, which names the step that failed. The
status lives in memory, so a restart forgets it, and the next run rebuilds
it.

Agent branches (`lg/<agent>/*`) are not fed yet.

## The GitHub feed: `/feed/github`

```text
POST /feed/github
{"repo": "acme/widget", "api_base": "https://zerg.example/sm/github",
 "token": "<token for the api base>"}
```

It answers `202 {"ok":true,"state":"running"}`, and its run shows in
`GET /feed/status` under `github:acme/widget`. It shares the one running
slot with the code feed, so a busy feed answers `409 feed_busy`.

A run imports the issues, pull requests and reviews as
[`eg import github`](github-import.md) does, and writes them to the store. It keeps the state
file of the import under `--feeds-dir`, and moves it forward only after the store took the
records. So a run that fails imports the same records again next time. zerg names
its own `/sm` proxy as the API base, so the GitHub token of the owner never
leaves zerg. `api_base` must be `https` (`invalid_api_base` otherwise), and
the token must be one non-empty line (`invalid_git_authorization`). It stays in this process.

## The data feeds: runs, board posts, projects, logs and spans

Each data feed takes one batch in the body of a `POST`, at most 4 MiB, and
answers when the batch is written:

| Path | Body | Nodes |
|---|---|---|
| `/feed/runs` | `littleguy-run/1` JSONL ([littleguy-run.md](../schema/littleguy-run.md)) | `Run`, with its tool calls |
| `/feed/board` | `board-post/1` JSONL ([board-post.md](../schema/board-post.md)) | `Post` |
| `/feed/project` | One local project JSONL file ([local-project-jsonl.md](../schema/local-project-jsonl.md)) | `Task`, `Criterion` |
| `/feed/logs?agent=<name>` | Log text of one agent | `ErrorSignature` and its hours, under the repository `littleguy/<agent>` |
| `/feed/spans?repo=<owner>/<name>` | `span-rollup/1` JSONL ([span-rollup.md](../schema/span-rollup.md)) | The span signatures and their hours. `repo` is optional |

```json
{"ok": true, "records_sent": 7}
```

- `400 invalid_batch` with `line`, `field` and `problem`: a line breaks a
  rule of its format. Nothing of the batch is written. The answer names
  the field, never a value. A project batch answers `line` 0: the
  importer names no line, only that one breaks the format.
- `400 invalid_project`: the project file has no header with a slug of
  `a-z`, `0-9`, `-`, `_` and `.`.
- `400 invalid_repo`: the span feed names a `repo` that is not one
  `<owner>/<name>` pick (the slash may come as `%2F`).
- `400 invalid_agent`: the log feed names no agent, or a name that is not
  1 to 64 of `a-z`, `0-9`, `-`, `_` and `.`.
- `400 invalid_log`: the text is no log.
- `409 feed_busy`: another batch is being written. Send it again later.
- `413 body_too_large`: the body is over 4 MiB.
- `502 feed_failed` with a one-line `detail`: the store refused a write. The reports before it
  stay, and the same batch sent again adds the rest.

A batch sent again writes nothing new. [reports.md](../schema/reports.md) says what each
line becomes. An error whose line has no time, such as a panic, gets the time when its log
came first ([reports.md](../schema/reports.md#errors-without-a-time)).
