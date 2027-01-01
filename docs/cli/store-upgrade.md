# Stores of another version of `eg`

## A store of an older layout

Before the redesign ([ADR](../adr/the-database-is-the-engine.md)), `eg` kept each record of a
scan as its own node, and a daemon had the store open. This version does not read such a
store. A command that gets one answers `old_store_layout`, changes nothing in it, and names the
way out:

```powershell
eg init . --data-dir .egregore-new
```

The code and its history come from Git again. For the reports, such as observations, decisions
and tasks:

1. With the last `eg` before this change, write them to a file:
   `eg export --data-dir .egregore --out old.graph.jsonl`.
2. Keep the lines whose ID begins with `agent_memory:`, `project:`, `verification:`,
   `artifact:`, `log:` or `user_context:`. The rest is code, which `eg ingest` refuses.
3. Write them: `eg ingest reports.jsonl --adapter embedded --data-dir .egregore-new`.

A claim that cites code by the ID of an older extractor is skipped when the new store does not
have that ID ([ingest.md](ingest.md#dangling-evidence-citations-issue-241)).

## A newer extractor

Each file in the store says which version of the extractor read it. After an update of `eg`
that changes what it reads, the next `eg refresh` reads those files again. Reports stay.

## `AletheiaDB`

`eg` links `AletheiaDB` **0.7.0**. A store that 0.6.0 wrote opens in place.

**There is no way back.** After the first open, an `eg` with 0.6.0 refuses the store with
`Unsupported WAL version` and changes nothing in it. A copy of the store from before is the
only way back, so make one if you cannot build the store again from Git and your reports.
Read commands open a private copy, so they change nothing in the store itself.

At the first save, old versions move to the files of the cold tier
([store.md](../schema/store.md#old-versions-are-on-disk)). A copy of a store needs the whole
directory.

## A smaller log

A store that this version makes has a smaller log, so each query copies less
([store.md](../schema/store.md#the-log)). An older store works as before and keeps its log. To get
the small one, make a new store:

```powershell
eg export --data-dir .egregore --out old.graph.jsonl
eg init . --data-dir .egregore-new
```

Then bring the reports over with steps 2 and 3 of
[A store of an older layout](#a-store-of-an-older-layout).
