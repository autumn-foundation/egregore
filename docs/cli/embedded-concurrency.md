# One writer, many readers

One process at a time has a store open to write. Readers never wait for it.

| You want to | What happens |
|---|---|
| Write while no other process has the store: `init`, `refresh`, `ingest`, `watch`, `decide`, `forget`, `retire` | It writes. |
| Write while another process has it | Refused with `store_contended`. Nothing was written, so a second try is safe. |
| Write for many agents at the same time | Run [`eg serve`](serve.md). It has the store open and takes the claims and feeds of all of them, one after another. |
| Read while somebody writes | It reads a private copy. |

## The lock

`AletheiaDB` takes a lock of the operating system on `writer.lock` in the store. It lasts as
long as the process, so a crash never leaves a store locked, and there is nothing to repair:
the next open reads the log of the last writer.

## `store_contended`

A refused `eg ingest` prints this on stdout and exits 1. The other commands say the code on
stderr.

```json
{
  "ok": false,
  "error": {
    "code": "store_contended",
    "message": "…",
    "data_dir": ".egregore",
    "remedy": "send the records to the `eg serve` that has this store open, or stop it and try again"
  }
}
```

[`eg mcp`](mcp.md) opens the store only for the moment of each write, so several of them can
share one store.

## Reads use a copy

An open of a store reads its log again and writes index files, so a read of the live directory
would change it. Each read with `--data-dir` opens a private copy, and leaves every byte of the
store as it was (`tests/integration/read_snapshot.rs`).

Copies live in `<temp>/egregore-read-copies-<uid>` on Unix, with mode 0700. A link there or a
directory of another user is refused. On Windows it is `<temp>/egregore-read-copies`. A read
takes the lowest free slot by a lock, and removes its copy when it ends. A read that ended
early leaves its copy, and the next read removes it.

`tests/integration/store_contention.rs` runs eight writers at the same time: each report is
either in the store as a whole or refused with `store_contended`.
