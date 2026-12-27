# `eg daemon start`: start the local daemon

`eg daemon start` spawns a detached `daemon run` process for one data directory,
waits until it answers `GET /v1/health`, and prints its address:

```bash
eg daemon start --data-dir .egregore
# daemon started at 127.0.0.1:37383
```

Clients find the daemon through `egregored.json` in the runtime directory
([`daemon-runtime.md`](../schema/daemon-runtime.md)), so they need no port.

## When the daemon does not start (issue #668)

The command exits 1 and writes one of these to stderr. Each message starts with
its stable code.

| Code | Meaning | What to do |
| --- | --- | --- |
| `daemon_start_failed` | The daemon process exited during startup. The message carries its exit status and its own error, the same text `eg daemon run` prints. | Fix the named cause and start again. |
| `daemon_start_timed_out` | The daemon process is still running but did not answer within 10 s, for example while it opens a large store. The start does not kill it; the message names its process ID. | Check `eg daemon status`. |

```text
daemon_start_failed: daemon for /tmp/dstore exited during startup (exit status: 1): failed to bind 127.0.0.1:37383: Address already in use (os error 98); another process holds the port, so pass `--port 0` to let the OS choose a free one
```

- A failure is reported as soon as the process exits, with one exception: while
  another process holds the store lease, the start waits up to the 10 s for it
  to answer. Two concurrent starts for one data directory therefore settle on
  the daemon that won.
- A daemon that panics or is killed reports no error text. The message then
  gives the exit status and points at `eg daemon run`.
- Refusals made before anything is spawned (a daemon already running, a lease
  already held) keep their existing messages and carry no code.

## Search by meaning: `--embed`

With `--embed`, the daemon keeps a small vector for each function and type of
the store in memory, so `search_code` finds code by meaning. It makes them in
the background, first for what the store already holds and then after each
write. The first start downloads an 18 MB model into the Hugging Face cache.
`GET /v1/status` shows the progress as `code_search`. Costs and limits:
[ADR `vectors-beside-the-store`](../adr/vectors-beside-the-store.md).

If the model does not load, the daemon runs on without the search and tries
again after 15 seconds, then less often, up to every 15 minutes.

## The default port can be taken

The default port, 37383, is inside Linux's ephemeral range (32768-60999), so an
unrelated outbound connection on a busy host can hold it. Pass `--port 0` to let
the OS choose a free port, or a fixed port below 32768.
