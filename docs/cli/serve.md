# `eg serve`

Serves the `eg mcp` tools over streamable HTTP, for a fleet of agents on
other machines (ADR 0008). `eg mcp` stays the stdio path for one local
agent.

```sh
export EGREGORE_SERVE_TOKEN="$(openssl rand -hex 32)"
eg serve --embed --data-dir /data/.egregore --listen 127.0.0.1:8080 \
  --repo-path /data/checkout --allowed-host eg.example.com
```

In a new directory, or over a [store of the new layout](../schema/store.md), it opens the store
itself and needs no daemon. `--engine` says so in words, and makes a store of the old layout an
error ([One service](#one-service---engine)). Over a store of the old layout without `--engine`
it is a client of the local daemon, so start `eg daemon` for that store first.

On start it prints one line, `{"listening":"127.0.0.1:8080"}`. With
`--listen 127.0.0.1:0` the line names the port the OS chose.

## Routes

| Path | Token | Answer |
|---|---|---|
| `/mcp` | required | MCP over streamable HTTP. Stateless, JSON responses, no session |
| `/health` | none | `{"ok":true}`. Reads nothing from the store |
| anything else | n/a | 404 `not_found` |

## One service: `--engine`

```sh
eg serve --engine --embed --data-dir /data/index --listen 127.0.0.1:8080
```

`eg serve --engine` has the store open in its own process, in
[the new layout](../schema/store.md), and no daemon runs. The feeds write to it
and the tools ask it. This is step 5 of ADR
[`the-database-is-the-engine`](../adr/the-database-is-the-engine.md). The rest
of this page is about both ways, unless a section names the daemon. These are
the differences:

- **The directory.** `--data-dir` names a new directory, or a store of the new layout, such as
  that of [`eg init`](init.md). A store of the daemon is refused, and stays as it is. While it is
  served, other `eg` commands can read it and not write to it.
- **The tools.** They answer as [tools.md](../schema/tools.md) says. A fifteenth
  tool, `query`, takes a question in Cypher or AQL. A server without `--engine`
  does not list it, and answers `query_unavailable` to a call.
- **Search by meaning.** `--embed` makes a vector for each function and type, in
  the background and in memory only. Without it `search_code` answers
  `embeddings_unavailable`. `search_code` with `tx_as_of` answers
  `unsupported_combination`.
- **The code feed.** It reads the commits from Git and writes each one as it goes,
  with no child process and no files of records. A run that stops early keeps
  its commits, and the next one goes on after the last. `max_commits` and
  `--feed-max-commits` cut only the start of a history that the store does not
  have yet. `--feed-max-rss-mib` counts for the whole process. After the commit
  that passes it, or that leaves the host with too little memory, the run fails
  with `feed_memory_exceeded` and keeps what it wrote. `--feed-timeout-secs` is
  the time of a run.
- **The GitHub feed.** The token of the request stays in this process.
- **The data feeds.** There is no queue, so there is no `429 queue_full`, `503`
  or `504`. A line that breaks its format still stops the batch before any
  write. When the store refuses a write, the reports before it stay, and the same
  batch sent again adds the rest. A log text that is no log answers
  `400 invalid_log`. An error whose line has no time, such as a panic, gets the
  time when its log came first ([reports.md](../schema/reports.md#errors-without-a-time)).
- **`records_sent`** counts the new versions of nodes and links.
- **The indexes** are saved after a code feed, after 20,000 new versions and at
  the stop. A process that is killed loses no write: the next start reads the
  log after the last save, which takes longer.

### The reports of an old store: `--copy-from`

```sh
eg serve --engine --data-dir /data/index --copy-from /data/.egregore
```

No feed can send again what an agent recorded with `record_decision`,
`record_failure` or `record_observation`. With `--copy-from` the first start
copies it from a store of the old layout, with every other record that is not
code. The code feed reads the code again from Git.

- The old store is only read, through `eg export`, and stays where it is. Stop its
  daemon first, or a report that it takes later is not copied.
- The copy runs beside the server. `GET /feed/status` has it under `old-store`.
  The code and GitHub feeds answer `feed_busy` until it ends.
- An ID of an old record still finds its report, and the ID of an old symbol finds
  the symbol.
- A report whose code is not in the new store yet gets its link after a code
  feed that brings the code, for 14 days.
- A report that a feed has already given a newer state stays as it is.
- Kinds that have no place in the new store yet, such as an `Artifact`, are not
  copied. The log names them with their counts. Keep the old store until step 6 of
  the ADR brings them.
- A copy that failed is tried again at the next start. One that is done never runs
  again, so the flag can stay. A path that is not there copies nothing.

## Slow calls and `/health`

Every tool is sync code that waits on the daemon, and a read can take
seconds on a large store. `eg serve` runs each tool call on the blocking
thread pool, never on an async worker thread, so a slow call holds only its
own thread. `/health`, the feeds and other calls still answer.

At most four tool calls run at once (`MAX_CONCURRENT_TOOL_CALLS`). A read
tool works over the whole store, so the bound keeps the CPU and memory of
`eg serve` fixed. A call past the bound waits for a slot. A call whose
caller goes away holds its slot until the tool ends.

## Reads between writes

Most read tools are answered in the daemon, from the part of the store that
the question reaches, and `eg serve` keeps nothing for them (ADR 0024). Those
are `symbol_context`, `task_evidence`, `failure_history`, `store_freshness`,
`search_code`, `inspect_store`, `symbol_at`, `hot_paths`, `blast_radius`, and
the two tools of the explorer, `browse_nodes` and `node_neighbors`.

A daemon from before one of these verbs sends the whole store, and so does any
daemon for `symbol_at` with `tx_as_of`: over a store of 185,000 records on a
Sprite, one read took 18 seconds. For those, `eg serve` keeps the records of its last read under the `store_generation`
that the daemon reported just before it (`GET /v1/status`). The daemon
moves that count after each write is visible. A call that sees the same
count reuses the records; a call after a write reads again. One read runs
at a time, so a burst of calls after a write costs one read. A daemon that
reports no `store_generation` gets a fresh read for every call
(`src/records_cache.rs`).

Two minutes after the last tool call ends, `eg serve` drops the kept records,
and the daemon drops its own kept reads. The next call reads the store again.
See "Memory at rest" below and ADR 0022.

Before this, a tool ran on an async worker. A Sprite has few cores, so a
few slow calls stopped every worker, and zerg saw `/health` and
`search_code` time out at 120 seconds while the index was up.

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

zerg runs `eg serve` and `eg daemon run` on a Sprite per owner. A Sprite
pauses soon after its last inbound request, and a pause freezes every
process on it. A code feed answers `POST /feed/code` at once and then runs
for minutes, so the Sprite would pause in the middle of the replay.

So both processes hold a Sprite task while they work (`src/sprite_task.rs`).
When `/.sprite/api.sock` exists, each one keeps its own task: `eg-serve`
for `eg serve` and `egd` for the daemon. The task is put while work runs,
refreshed each minute with an expiry of five minutes, and deleted when the
work ends. A crash costs at most five minutes of compute.

- A feed run (code or GitHub) holds from its start until it ends.
- A served call (`/mcp`, a feed start, a data feed) holds once it runs
  past a second. `/health` and a refused token hold nothing. A tool call
  holds on its own thread too, so one that outlives its caller still holds
  until it ends.
- In the daemon, a call or a write holds once it runs past a second, and
  an ingest job holds until it ends.
- A host with no socket, such as a laptop or CI, holds nothing.

The test `every_detached_start_on_the_index_sprite_holds_it` lists each
detached start in the serving code. A new spawn fails it until the spawn
holds the Sprite and is listed there.

## Exit codes

`eg serve` runs until it is stopped, and then exits 0. It exits 1 when the
token is missing or short, or the address cannot be bound. A second stop
signal during the drain exits 130.

## Stops and starts in the log

SIGTERM or Ctrl-C stops `eg serve` and `eg daemon run` cleanly. A Sprite
sends SIGTERM and kills what still runs some seconds later.

- `eg serve` takes no new connection and gives the requests in flight 5
  seconds to end. A feed run that it cut off goes on from its last step at
  the next feed.
- The daemon does what `eg daemon stop` does: it drains the accepted
  writes, persists the indexes, folds the receipts, and writes
  `state: "stopped"`.

Each one writes a JSON line to stderr when it starts, when it begins to
stop, and when it stopped (`src/run_log.rs`). `service` is `eg-serve` or
`egd`:

```text
{"egregore_event":"service_start","service":"egd","last_run":"clean","last_reason":"sigterm",...}
{"egregore_event":"service_stopping","service":"egd","reason":"sigterm",...}
{"egregore_event":"service_stop","service":"egd","reason":"sigterm",...}
```

`reason` is `sigterm`, `interrupt`, `shutdown_request` (`eg daemon stop`)
or `failed`. `last_run` in the start line says how the run before it ended:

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

The record is `eg-serve.run.json` in `--feeds-dir` for `eg serve`, and
`egregored.run.json` in the runtime directory for the daemon. It is a
diagnostic: a record that cannot be written never stops a service.

## Memory of a large store

The daemon holds the graph. `eg serve` holds a copy only over a daemon that
does not answer a tool itself (ADR 0024). Over a daemon without the verbs of
the explorer, `browse_nodes` and `node_neighbors` read the store on each call
and keep nothing, because they count and mark what the copy leaves out. Restart
the daemon after an upgrade to avoid that.
The daemon sends the records one at a time from a compressed copy, so an
answer never exists as one text or one tree. A data feed reads the store
only for a citation that a commit narrows.

`symbol_at` with `tx_as_of` makes the daemon rebuild every commit. It can need
more memory than such a host has, so keep it off a large history store. A host
for such a store needs 8 GiB. The mix matters more than the count: a node takes
the daemon about 7.5 KiB and an edge about 4.5 KiB. The same number of records with 408,000 nodes comes to about 4.4 GiB
after the start. With the whole records that is an estimated peak of 7.5 GiB,
which leaves an 8 GiB host little room.

## Memory at rest

A burst of calls does not leave memory behind (ADR 0022). On x86-64 Linux
the binaries use jemalloc, which returns freed memory while the process is
idle. Kept copies of the store go two minutes after their last use.

On a plain scan of 533,000 records (89,000 nodes, 444,000 edges; Linux, 4
cores, AletheiaDB 0.5.0), both processes together, in MB:

| Step | Before | Now |
|---|---|---|
| After the start | 2,738 | 2,274 |
| Peak of one `blast_radius` | 4,941 | 3,463 |
| Peak of four `blast_radius` calls at once | 8,449 | 3,929 |
| At rest after those calls | 5,268, until the next write | 2,233 |

## Memory of a tool call

The daemon reads what a question reaches, and `eg serve` holds no copy for it
(ADR 0024). On a `scan-history` store of 840,000 records, the peaks of both
processes together:

| Step | Whole copy | From the store |
|---|---|---|
| First call (`store_freshness`) | 25.2 s, 7,223 MB | 0.2 s, 4,482 MB |
| `symbol_context`, `failure_history` | 0.3 to 1.3 s, 6,065 MB | 0.1 to 0.3 s, 4,510 MB |
| Held by `eg serve` after those calls | 1,550 MB | 31 MB |
| `blast_radius` of a file with few callers | 5.8 s, 6,108 MB | 0.4 s, 4,863 MB |
| Of a file with 400,000 call edges in reach | 37.1 s, 6,195 MB | 13.7 s, 6,056 MB |
| Four files at once | 28.1 s, 6,727 MB | 29.0 s, 6,167 MB |
| `inspect_store` | 22.4 s, 6,416 MB | 11.7 s, 4,654 MB |
| `inspect_store` again, with no write between | 8.1 s, 6,412 MB | 0.1 s, 4,558 MB |
| `symbol_at` a commit or an instant | 18.6 s, 6,494 MB | 0.2 s, 4,562 MB |
| `hot_paths`, on a store without spans | 17.4 s, 7,347 MB | 0.1 s, 4,562 MB |
| `blast_radius` of a small range | 38.0 s, 8,131 MB | 30.8 s, 5,875 MB |
| Of a wide range | 74.3 s, 9,437 MB | 73.6 s, 7,600 MB |
| Held by `eg serve` after those calls | 1,761 MB | 41 MB |

The explorer, on a plain scan of 960,000 records (164,000 nodes, 796,000 edges;
the same machine):

| Step | Whole copy | From the store |
|---|---|---|
| `browse_nodes` after a write | 19 to 21 s | 0.35 s |
| `browse_nodes` of one repository | 0.9 s, after such a read | 1.4 s |
| `node_neighbors` | 1.2 to 1.4 s, after such a read | 0.1 s |
| Held by `eg serve` | 330 MB | 31 MB |
| Two readers and four log feeds for 40 s: median `browse_nodes` | 19.2 s | 0.4 s |
| The slowest log feed meanwhile | 23.9 s | 0.4 s |
| Resident memory after it | 5,469 MB | 4,023 MB |

The slowest feed waited for an index persist. The daemon now runs one after a
share of the store has changed (`persist_indexes` in
`docs/schema/daemon-api.md`).

A read of more than 50,000 records waits for the one before it, so the peaks do
not add up. A call that waits past 60 seconds answers `query_timeout`.

The daemon keeps the counts of `inspect_store` and what the freshness stamp
reads until the next write, or until no call has used a kept copy for two
minutes. A burst of `search_code` calls reads the files of the store once.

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

`max_commits` is optional. It narrows the history window of this run: at
least 1, and at most `--feed-max-commits` when the operator set one. It
never widens the operator's window.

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
2. Runs `eg scan-history --repo-id-override <repo> --first-parent`: only
   the trunk replays, and a merge costs what it brought in (issue #651, see
   [`scan-history.md`](scan-history.md#the-first-parent-walk---first-parent-issue-651)).
   Every commit count of the feed (steps, `max_commits`, `total_commits`,
   `replayed_commits`) counts first-parent commits. A frontier that an
   older `eg serve` left from a topo-order replay cannot resume
   (`history_walk_mismatch`), so its next step is a full first-parent
   replay, and step 3 still sends only the lines that are new. By default the whole
   history replays, as `eg init` does, in steps of about
   `--feed-step-commits` commits along the first-parent chain. Each step
   replays the history at one commit, resumes from the step before, sends
   its new lines (step 3), and keeps its output as the frontier with its
   tip in `<repo>.history.tip`; a step whose resume fails replays in full
   (see [Limits](#limits-issue-533)). A run takes no new step once it has run for
   `--feed-timeout-secs`, and the next run goes on from the last step. One
   that cannot resume (a force push) starts the steps again from the root.
   With a window
   (`--feed-max-commits` or the request's `max_commits`), a longer history
   replays only its newest commits (`--max-commits`). The next run goes on
   from that window (`--resume-from … --extend-window`): the window keeps its
   oldest commit and grows by the new commits. A window that slides would
   start at another commit in each run, and its first commit is a full copy
   of the tree; on `littleguy` one new commit sent 290,000 of 815,000 records
   again. A new window replays when more than `N` commits came since the last
   run, when the bound grew, or when the history was rewritten. Its first
   commit is one more full copy in the store. The end of the window and its
   bound are in `<repo>.history.window`.
3. Sends only the lines that are new since the last output to the daemon,
   with `eg ingest --adapter daemon` as agent `zerg-feed`. Lines are sorted
   and deterministic, so the set difference is exactly the new records.
   The difference streams from disk: the run keeps a 32-byte digest of each
   line of the last output, never the text, and writes the new lines to a
   delta file. The ingest sends that file in bounded batches (see
   [`ingest.md`](ingest.md)), so the memory of a step grows with its line
   count, not with the size of the history. When a force push restarts the
   steps, the last output is kept as `<repo>.history.old.jsonl` until the
   first new step has used it as its base, so that step sends only lines
   that are new.

`git_authorization` reaches git through `GIT_CONFIG_*` environment
variables only. It is never on a command line, in a file, or in a status
answer.

### Limits (issue #533)

A served host has a fixed amount of memory and often no swap. A replay of a
long history, or of commits whose call fan-out is large (#519), can grow
until the host stops answering. So each `eg` child of a code feed run is
capped in memory and time, and the operator can also bound the history:

| Flag | Default | Bounds |
|---|---|---|
| `--feed-max-commits N` | none: the full history, as `eg init` | The newest commits a run replays. |
| `--feed-max-rss-mib N` | 4096 | The resident memory of each `eg` child (`scan-history`, `ingest`). |
| `--feed-timeout-secs N` | 1800 | The run time of each `eg` child. A run takes no new replay step after this long. |
| `--feed-step-commits N` | 100 | The commits of one clone step and one replay step. |

A watch checks each `eg` child every 100 ms. A child over a limit is killed,
the last output stays the frontier, so the next run sends the same new
lines again (the daemon answers a repeated batch once), and the run
fails with `error_code`:

- `feed_memory_exceeded`: the child passed `--feed-max-rss-mib`, or the
  host cannot hold what the step would add to the store.
- `feed_timed_out`: the child ran past `--feed-timeout-secs`.
- `feed_failed`: anything else, such as a failed clone.

A resume streams its frontier, and a first-parent full replay holds one
tree at a time, so neither grows with the history (issue #651). On
`littleguy` a resume of 3 trunk commits from a 1.29 GB frontier peaked at
2,753 MiB in 147 s; a full replay of its 240 trunk commits peaked at
2,527 MiB in 453 s (dev build). A resume that fails for any reason, a
limit included, falls back to the full replay.

The host also has to keep room for the daemon. A child is stopped with
`feed_memory_exceeded` when the host has less than 512 MiB available and
the child holds more than that remainder. `eg serve` drops the records of
its last read before a child runs. The daemon itself is not capped. At its
peak an ingest takes about six bytes of memory in the daemon for each byte
of new lines (4.9 to 6.6 on three steps of `littleguy`), so a step whose new
lines need more than the host has available is not sent: the run fails with
`feed_memory_exceeded`, and the daemon goes on. Without this check a long
history took an 8 GB host down in each run. The way out is an empty store
with fewer commits of history. The memory cap reads `VmRSS` from
`/proc/<pid>/status`, so it applies on Linux only; elsewhere only the time
limit applies. A child that grows past the cap and ends between two checks
is not caught.

`GET /feed/status` answers the last run of each repository:

```json
{"ok": true, "repos": {"acme/widget": {"state": "done",
  "started_at": "...", "finished_at": "...",
  "head": "<sha>", "records_sent": 42}}}
```

A run that replayed only the newest commits of a longer history carries
`"history_window": {"max_commits": 100, "total_commits": 418}`. A run that
stopped at its time budget before the head is `done` and carries
`"history_progress": {"replayed_commits": 300, "total_commits": 2100}`.
Its `head` is the commit that it replayed up to, and the next run goes on
from there. A failed
run carries `error_code` (above) and `error`, one line of at most 400
characters, which names the step that failed. The
status lives in memory, so a restart forgets it, and the next run rebuilds
it.

A daemon ingest writes no vectors into the store. Start the daemon with
`--embed` to have `search_code` on a fed store: it then keeps the vectors in
its own memory and embeds the question itself (ADR
[`vectors-beside-the-store`](../adr/vectors-beside-the-store.md)). Without the
flag, `search_code` answers `missing_semantic_index`, and loads no model.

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

A run calls `eg import github <repo> --api-base <api_base>` with the token
in `GH_TOKEN` only (`GITHUB_TOKEN` of the host is removed), keeps the state
file under `--feeds-dir`, and sends the records to the daemon. The import
moves its checkpoint forward in a copy of the state file. The copy
replaces the state only after the daemon took the records, so a run that
fails to send imports the same records again next time. zerg names
its own `/sm` proxy as the API base, so the GitHub token of the owner never
leaves zerg. `api_base` must be `https` (`invalid_api_base` otherwise), and
the token must be one non-empty line (`invalid_git_authorization`).

## The data feeds: runs, board posts, projects, logs and spans

Each data feed takes one batch in the body of a `POST`, at most 4 MiB, and
answers when the batch is written:

| Path | Body | Records |
|---|---|---|
| `/feed/runs` | `littleguy-run/1` JSONL (`docs/schema/littleguy-run.md`) | `AgentSession`, `AgentRun`, `AgentTurn`, `ToolCall` |
| `/feed/board` | `board-post/1` JSONL (`docs/schema/board-post.md`) | An `Observation` of the author per post, with the post as an `Artifact` |
| `/feed/project` | One local project JSONL file (`docs/schema/local-project-jsonl.md`) | `Task`, `AcceptanceCriterion`, `ExternalLink` |
| `/feed/logs?agent=<name>` | Log text of one agent | `scan-logs` records under the repository `littleguy/<agent>` |
| `/feed/spans?repo=<owner>/<name>` | `span-rollup/1` JSONL (`docs/schema/span-rollup.md`) | `SpanSignature` and `SpanBucket` under the repository of that pick; `repo` is optional |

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
- `409 feed_busy`: another batch is being written. Send it again later.
- `429 queue_full` with `retry_after_ms` and a `Retry-After` header: the
  daemon write queue stayed full for 30 seconds, and the daemon wrote
  nothing of the request it did not admit. `eg serve` first sends the same
  request again itself, waiting `retry_after_ms` and longer each time, so a
  queue that is full for a moment never reaches the caller. Wait at least
  `retry_after_ms`, then send the batch again (issue #639). Back off
  further while the answer repeats.
- `503 shutdown_in_progress` with `retry_after_ms` and a `Retry-After`
  header: the daemon is stopping. Send the batch again once it is back.
- `504 daemon_timeout` with a one-line `detail`: the daemon did not answer
  in time. A write that it admitted may still commit; when the daemon knows
  that it is still running, the detail says so. A batch sent again writes
  the same records, whether or not the first send committed.
- `502 feed_failed` with a one-line `detail`: a reader or the daemon failed
  in any other way. A daemon that is down says `daemon health validation
  failed before ingest: <cause>`.

A reader is a child of `eg serve` that runs the same file. On Linux it
still starts after an install replaced or removed that file, and it is the
version of the running `eg serve`, not the new one.

`Retry-After` counts whole seconds, rounded up from `retry_after_ms`.
Before issue #639 every daemon answer that was not a success came back as
`502 feed_failed`, so a caller could not tell backpressure from a failure.

A batch goes to the daemon one domain at a time, in a fixed order, under
agent `zerg-feed`. Every record of the batch is sent, project edges
included. The daemon makes the `EXTERNAL_HANDLE`, `OWNED_BY_TASK` and
`CLOSES_ACCEPTANCE_CRITERION` edges of project records itself from node
fields, and takes a submitted copy of one of those edges as a restatement
of it (issue #578). Before issue #578 the feed left those edges out, which
lost the `EXTERNAL_HANDLE` of a criterion's external link and any task link
other than the task's source link: no node field makes those.

A domain goes in one daemon request when it can. It is split into several
requests (issue #515) when it passes 20,000 records or 8 MiB of JSONL
(the daemon refuses a request over 32 MiB), or when it holds two records
with one key, such as two revisions of one task in a project file
(`docs/schema/local-project-jsonl.md`). The split keeps the outcome of one
whole request:

- Every revision of a record goes in its own request, in file order, so the
  store keeps each revision at its `valid_time` and the last one is current.
- Every record that a record names (an edge endpoint, an evidence-link
  target, the task of a criterion: any field that holds the ID of another
  record of the domain) goes in the same or an earlier request.
- A tombstone goes after every write of the record it deletes.
- A single record over 8 MiB goes alone.

One request keeps the key `<key>:<domain>`; split requests take
`<key>:<domain>:batch:<n>` from 0, defer their index persist, and the feed
asks the daemon for one checkpoint after the last. The same split covers
`POST /feed/github`, whose import has no size bound of its own. A refused
request ends the batch with `502 feed_failed` (`... in request <n> of <m>`),
and a request the daemon does not admit ends it with `429 queue_full`;
the requests before it stay written, as earlier domains of a batch always
did, and a batch sent again writes the same records.

A run line and a post line make the same records each time, so a batch
sent twice writes nothing new. The same holds for a log batch, a span batch
and a project file: a batch sent again gets a new idempotency key, and the
store finds every record of it unchanged (issue #639). The exception is a
project file with several revisions of one task: sent again, it stores those
revisions again, and the last one stays current. Lines of one batch that
share a record, such as two runs of one agent or two posts of one author, write it once.
A session of two runs spans the first start and the last end of the
batch. Each log batch is its own log source, named
by the hash of its text, so two batches of one hour add up.
