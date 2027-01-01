# `eg init`: one command from a repository to a store (issue #229)

```powershell
eg init . --data-dir .egregore
```

`eg init` makes a [store](../schema/store.md) and writes the repository to it: the commits
along the first parents of `HEAD`, the oldest first, and then what the working tree has
besides them. It is [`eg refresh`](refresh.md) for a store that can be missing, with a
report for a first start. After it, each `eg query` lane, [`eg mcp`](mcp.md) and
[`eg serve`](serve.md) can read the store.

It reads Git and never writes to it. `HEAD`, the index and the working tree stay as they
are. It needs no network.

**A directory of the old layout.** `init` refuses a store that an earlier `eg` made, with exit
code 2 and `not_a_new_store`: name a new directory. The code comes from Git again, and
[store-upgrade.md](store-upgrade.md) says how the reports come over.

**An encrypted store.** `--encrypted --key-file <file>` makes one, with a key of
[`eg keygen`](encrypted-store.md). Later commands find the key by themselves.

## Search by meaning

A new store has no vectors. A search by meaning makes them itself
([lanes.md](../schema/lanes.md#search-by-meaning)), and [`eg embed`](embed.md) keeps them in the
store. Once it has some, a later `init` gives new code its vectors. `--no-embed` has no
effect. `semantics.present` says whether this `eg` can search by meaning. It is `false` for a build without the
`embeddings` feature.

## A shorter history

Without a flag, `init` reads the whole history, so each deleted symbol stays findable.
Three flags let it begin later:

```powershell
eg init . --data-dir .egregore --max-commits 50
eg init . --data-dir .egregore --since 2026-01-01T00:00:00Z
eg init . --data-dir .egregore --from v1.0 --to HEAD
```

- They count commits of the main line, and what a merge brought in comes with its merge.
- The store goes up to `HEAD`. A `--to` that names another commit is refused with
  `window_ends_before_head`.
- A window that does not parse, conflicts, names an unknown revision or has no commits is
  refused before anything is written, with the codes of `eg scan-history`:
  `invalid_window`, `conflicting_window`, `unresolvable_rev`, `empty_window`.
- The window counts for the first call only. A later one goes on after the last commit that
  the store has.
- Code that was deleted before the window is not in the store.

A directory without Git, or without a commit, has no history. `init` then writes the files
and says `partial_history`.

## A second call

A second `eg init` writes what changed since the first one, as `eg refresh` does. When
nothing changed, it says `already_current` and ends with code **3**.

## Exit codes

| Code | Meaning |
| ---- | ------- |
| `0`  | The store has the repository. `status` is `rebuilt`, or `partial` when there is no Git history. |
| `1`  | It failed. The commits before the failure are in the store, and the next call goes on after them. |
| `2`  | The window or the directory was refused, and nothing was written. |
| `3`  | Nothing changed: `status` is `already_current`. |

## The report

`--format json` (the default) prints it as JSON, and `--format text` as lines.

- `status`: `rebuilt`, `partial` or `already_current`
- `repository`: `id`, `identity_source`, `path`
- `data_dir`
- `stages`: `history`, with the number of commits that this call wrote, and `tree`, with the
  number of files in the store. `status` is `completed` or `skipped`, and `detail` says why.
  Empty when nothing changed.
- `records`: `total`, and `per_domain` for the nodes
- `semantics`: `present`, and `skipped_reason` when it is `false`.
- `snapshot`: `head`, which is a commit, `no_git` or `unborn_head`, and `dirty`
- `store_state`: `complete`, `partial_history`, or `structural_only` without the
  `embeddings` feature

```json
{
  "command": "init",
  "status": "rebuilt",
  "repository": {
    "id": "codegraph:v7:a1b2c3…",
    "identity_source": "local",
    "path": "."
  },
  "data_dir": ".egregore",
  "stages": [
    { "name": "history", "status": "completed", "records": 176 },
    { "name": "tree", "status": "completed", "records": 412 }
  ],
  "records": { "total": 1801, "per_domain": { "code": 1201 } },
  "semantics": { "present": true, "skipped_reason": null },
  "snapshot": { "head": "a1b2c3d4…", "dirty": false },
  "store_state": "complete"
}
```

## Lines of the storage engine

Each open of a store prints lines such as `Index restoration completed successfully` on
stderr. They come from `AletheiaDB` and are no problem. `eg` leaves them in, because the same
channel has the real warnings of the engine.
