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

`eg` links `AletheiaDB` **0.6.0**. A store that 0.5.0 wrote opens in place, and 0.5.0 can open
it again afterwards. A step back to 0.4.0 is not possible: copy a store that you cannot make
again before you try another version on it.
