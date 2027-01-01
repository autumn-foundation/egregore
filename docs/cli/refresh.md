# `eg refresh`: bring a store up to date

```sh
eg refresh <repo_path> [--data-dir <dir>] [--format json|text] [--no-history]
           [--watch [--poll-interval-ms N] [--settle-polls N] [--max-refreshes N]]
```

`eg refresh` makes a [store](../schema/store.md) say what the repository says (issue #98). It
writes the commits that the store does not have, and then what the working tree has more. It
compares each file with the store and writes only what is different. Reports, such as
observations and tasks, stay as they are.

```sh
eg init . --data-dir .egregore      # the first time
# … edit …
eg refresh . --data-dir .egregore
eg query symbol my_function --data-dir .egregore
```

An empty directory becomes a new store. A directory that does not exist is refused with
`no_prior_scan`, so that a typing error makes no store. [`eg init`](init.md) makes the directory
too, and prints a report for a first start.

[`eg freshness`](freshness.md) only says whether a store is behind. [`eg serve`](serve.md) has its
store open all the time, so its code feed does this work there.

## The report

```json
{
  "rebuilt_files": ["src/foo.rs"],
  "rebuilt_count": 1,
  "reused_files": ["src/bar.rs", "src/baz.rs"],
  "reused_count": 2,
  "tombstoned_files": [],
  "tombstoned_count": 0,
  "ingest_attempted": 15,
  "ingest_succeeded": 15,
  "ingest_failed": 0,
  "embed_status": "not_requested",
  "freshness_after_refresh": "fresh",
  "history": {
    "status": "advanced",
    "tip": "<HEAD sha>",
    "processed_commits": 2,
    "records_written": 29
  }
}
```

- `moved_from` is there only when the repository got another identity: the names that it had in
  the store before ([below](#a-repository-with-a-new-identity)).
- `rebuilt_files` are new or changed, `reused_files` are as they were, `tombstoned_files` are
  gone.
- `ingest_attempted` is the count of versions that the run wrote. A run without a change writes
  none.
- `embed_status` is `not_requested` for a store without vectors. With some ([embed.md](embed.md)),
  the run also gives new code its vectors and says `current`. When the model does not work it says
  `failed`, with a warning: the code is right, and the vectors are behind. A model behind an API
  gets the new code.

Two runs on the same store and tree give the same lists.

## The history

`history.status` says what the run did with the commits. The `--format text` line is `history:`.

| Status | Meaning |
|---|---|
| `advanced` | The new commits are in the store. |
| `bootstrapped` | The store was empty, and has the whole history of first parents now. |
| `current` | The store had `HEAD` already. |
| `no_history` | The directory is no Git repository, or has no commit. |
| `not_requested` | `--no-history` was given. Only the tree was read. |
| `head_unchanged` | With `--watch`: `HEAD` did not move since the last run. |

The history goes on from the commits that the store has, also after a change of the branch or a
force push. A store that began with the newest commits only does not get older ones later: make
a new store for those. The run reads Git objects and the working tree, and changes neither.

## A repository with a new identity

A repository without a remote is known by its first commit, and before that by its path
([repository-identity.md](../schema/repository-identity.md)). After `git remote add` or the
first commit, each of its records has another ID. The next refresh then moves the repository:

1. It writes the code and the commits under the new identity, as far back as the store had them.
   It does that also with `--no-history`, because the old commits go. A store that was filled with
   `--no-history` gets the commits since the first one that a refresh read, so code that one of
   them deleted is still found.
2. Claims and other reports about the code are about the same code in the new one. The logs and
   spans come too.
3. The old copy is removed. Its code is no longer live, and no name matches twice.

It says so on stderr, and in `moved_from`. A move that stops half way goes on with the next
refresh. A store that has both copies from an earlier `eg` gets one again in the same way.

- A claim about code that no commit of `HEAD` and no file has, such as an edit that was never
  committed, stays in the store and keeps its old record ID.
- An error whose text is longer than the 200 characters that its record shows gets an ID of its
  own. The same error in a later log is then a second signature.
- When the store has the earlier identity and its commit is not in this clone, it can be another
  repository with the same first commit. Then nothing moves, and a note on stderr names it.
  `eg forget-repo` removes it.
- When the store has both, and the new one began later in the history, both stay, because nothing
  adds older commits to a history that is there. A note says how many commits only the old one has.
- When the old one has commits that `HEAD` does not come from, as after an amend or on another
  branch, it stays, because the new one gets only the history of `HEAD`. A note says how many.
- A changed or removed remote moves nothing.

## Uncommitted edits

A tree with an uncommitted edit is read after the commits, so the store has both. The query
lanes answer for the tree, and `--at`, `--as-of` and `--all-history` read the commits. Rows from a
file with an edit have no `git_commit`. Code that the edit removed is `status: deleted` in `eg query symbol`.

## Secrets

A store never keeps a secret of the source. So `--raw-literals`, and `raw_literals = true` in
`egregore.toml`, are refused.

## Auto-refresh (`--watch`)

```sh
eg refresh . --data-dir .egregore --watch
```

`--watch` keeps the store current until stopped. Every `--poll-interval-ms`
(default 2000, at least 50) it reads a cheap signature of the repository:
`HEAD`, plus the status, size and modification time of every changed
tracked file. When the signature changes and then stays the same for
`--settle-polls` polls (default 1), it runs one ordinary refresh. So a burst
of saves, a checkout or a rebase refreshes once, at the end, and an edit
reverted before it settles refreshes nothing.

- **What counts.** Tracked files only, as the scanner reads them. Untracked
  and ignored files, the data directory never trigger a
  refresh. The probe runs `git status` read-only (`GIT_OPTIONAL_LOCKS=0`),
  and also stats `assume-unchanged` / `skip-worktree` source files, whose
  edits `git status` does not report.
- **History.** A refresh whose settled `HEAD` moved catches history up (see
  [History catch-up](#the-history)); one whose `HEAD` did not reports
  `head_unchanged`.
- **Output.** One line per refresh on stdout: the compact JSON report with
  `--format json`, or a one-line summary with `--format text`. A failed
  probe or refresh prints `{"event":"probe_failed"|"refresh_failed","message":"…"}`
  on the same stream, and the loop goes on.
- **One writer.** Each refresh has the store open for that refresh only. When
  another writer has it, the refresh fails with `store_contended` and is retried
  after 1, 2, 4, … polls, at most 32. A failed history catch-up is retried
  the same way. A failed refresh may have written part of its work, so the
  loop forgets what it last refreshed: whatever state settles next refreshes,
  even one it had refreshed before.
- **Stopping.** Ctrl-C (or SIGTERM on Unix) stops the loop after the
  refresh in progress, never in the middle of a write. `--max-refreshes N`
  exits 0 after N refreshes, for scripts and tests.
- **Exit 2** before the loop starts, as one JSON line on stderr:
  `no_prior_scan`, `not_a_git_repository` (`--watch` needs a Git working tree) and
  `watch_requires_repository_root`: a subdirectory scan walks untracked and
  ignored files the probe cannot see, so `--watch` takes the repository root
  only.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | The store is up to date. |
| 1 | The repository or the store could not be read or written. stderr says why. |
| 2 | `no_prior_scan`: the directory does not exist. One JSON line on stderr. |
