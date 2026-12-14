# ADR 0012: Auto-Refresh Is a Polling `eg refresh --watch`

## Status

Proposed, 2026-12-14. (Numbered 0012 because PR #600 takes 0011 for the sidecar store.)

## Context

A local store went stale the moment the code moved on. `eg refresh` made the
current tree current, but only when someone ran it, and it never touched
history: a commit made after `eg init` reached the store's history only
through another `eg init`, which rebuilt everything. `eg freshness` and the
MCP `freshness` field could say the store was stale, but nothing fixed it.
`eg watch` already polled, but only agent transcripts. The served code feed
(ADR 0008) caught history up, but only when zerg posted to it.

Three triggers were considered:

- **A polling loop** (`eg refresh --watch`). Sees uncommitted edits and
  commits alike, needs no new dependency, and writes nothing into the
  repository.
- **Git hooks** (`post-commit`, `post-merge`, `post-checkout`). Fire only on
  Git operations, so they miss the edits an agent is in the middle of, and
  installing them writes into the user's `.git/hooks`.
- **Refresh on read** (the MCP server or a query refreshes first). Breaks
  the read-only-reads invariant: a read would take the write lease.

## Decision

- `eg refresh --watch` polls a cheap signature: `HEAD`, plus the porcelain
  status and the size and mtime of each changed tracked file
  (`git status --untracked-files=no`, read-only, through
  `git_command::git()`). Untracked and ignored files never count, because
  the scanner never reads them; the store directory and cache never count.
- A pure state machine (`src/refresh_watch.rs`) decides when to refresh: a
  signature must stay unchanged for `--settle-polls` polls, a settled
  signature equal to the last refreshed one is a no-op, and a failed refresh
  retries with a doubling backoff capped at 32 polls. The rules are model
  checked over every short observation sequence.
- Each refresh is the ordinary `eg refresh`, so it takes the write lease for
  that refresh only. Readers never wait; another writer makes one cycle fail
  with `store_contended`, and the backoff retries it.
- **History follows `HEAD`.** `eg refresh` (with or without `--watch`)
  appends the commits since the store's `HistoryReplayTip`: it resumes from a
  frontier kept at `<data-dir>/history-frontier.jsonl` and ingests only the
  lines the frontier lacks, the same set difference the served code feed
  uses. `eg init` keeps its full-history replay as that frontier. With no
  usable frontier the full history replays once. A tip that is no longer an
  ancestor of `HEAD` (branch switch, rebase, force push) is reported as
  `diverged` and nothing is replayed, so switching back resumes.
- Ctrl-C and SIGTERM stop the loop after the refresh in progress, never in
  the middle of a write.
- An encrypted store gets no plaintext frontier beside it, so its history is
  not caught up (`skipped_encrypted_store`).

## Consequences

- One command keeps a store current; agents can trust `fresh` again a poll
  interval after a change settles.
- The frontier costs disk: one more copy of the replayed history graph
  beside the store. It is the price of resuming without reading the whole
  store back.
- A branch switch leaves history at the old line until the operator deletes
  the frontier (one full replay) or switches back.
- Git hooks stay possible later as a thin trigger for the same refresh; they
  need no design change here.
- `eg refresh` without `--watch` now writes history when `HEAD` has moved;
  `--no-history` keeps the old tree-only behaviour.
