# `eg query stale-mentions`

List the documentation and comments that still name deleted code. A compiler
finds a call to a function you removed. Nothing finds the sentence that sends a
reader to it.

```bash
eg scan-history . --out history.jsonl
eg query stale-mentions --graph history.jsonl --format text
eg query stale-mentions --graph history.jsonl --exclude docs/plans --exclude CHANGELOG.md
eg query stale-mentions --data-dir .egregore --under docs/cli
```

```text
eg query stale-mentions (--graph <PATH> | --data-dir <DIR>) [--repo-path <DIR>]
    [--repo <SELECTOR>] [--under <PREFIX>] [--exclude <PREFIX>]...
    [--limit N] [--format json|text]
```

`--repo-path` (default `.`) is the working tree whose prose is read. Use the
commit the graph was scanned from.

## What a mention is

A code span (text between backticks on one line) that is, as a whole, one of:

- a source file path: `src/old.rs`, `./src/old.rs:12`, `src/old.rs:12-40`,
  relative to the repository root or to the file that names it;
- a symbol name: `old_name`, `name()`, `module::name`, `Type.method`,
  `crate::a::b`, `my_crate::a::b`.

It is read in Markdown files, outside fenced code blocks, and in the comments of
Rust, Python, TypeScript and Go files, which Tree-sitter finds. Files are those
Git tracks inside the scan scope of [`egregore.toml`](config.md).

## When a mention is stale

A name that resolves to nothing can be an example, a dependency's item or a
typo. This lane does not guess among those. A row needs a **deletion on
record**: the graph holds a symbol whose name ends with the written one, or a
file at that path, and the current code has none the text could mean.

| Verdict | Meaning |
| --- | --- |
| `gone` | The file is absent, or the name occurs nowhere in the code outside comments |
| `name_reused` | The qualified name (`store::helper`) is absent, while its last part still occurs in the code: the item moved, or something else has the name |

Two groups are counted, not listed:

- `still_used_name_count`: an unqualified name of a deleted symbol that the
  code still uses, for example as a field or in a string;
- `plain_word_count`: a deleted symbol's name that is also a plain lowercase
  word (`config`), written without `()`.

A written path may skip modules (`query::Row` for `query::rows::Row`), because a
re-export does.

## Answer

Each row has the line to fix (`repo_relative_path`, `line`, `written`) and:

- `deleted`: the last recorded version (`record_id`, `name`, path, `span`,
  `last_recorded_commit`). A symbol also has `deletion`, as in
  [`query symbol`](query.md): the `basis` and, for `commit`, the removing
  commit. When several deleted symbols match, the one recorded last is cited and
  `deleted_match_count` gives their number.
- `current_leads`: at most 3 current symbols with the same last name part, or
  files with the same file name. `current_lead_count` gives their number.

`written` holds identifiers or a path only. Call arguments and the text around
the span are never printed.

Order: `gone` first, then comments before Markdown, path, line, name. The answer
is byte-identical across runs, record orders, and `--graph` / `--data-dir`.

## Exit codes

| Code | When |
| --- | --- |
| `0` | An answer, also when nothing is stale |
| `1` | `invalid_limit`, `invalid_repo_path`, a bad `--repo`, or a store with several repositories and no `--repo` (`repository_required`) |
| `2` | `no_deletions_on_record`: a plain `eg scan` graph knows only the current code. `scope_not_found`: `--under` and `--exclude` leave no file |

A store from `eg init`, or one kept up with `eg refresh`, has deletions on
record. A windowed scan or read knows the deletions inside its window only.

## Limits

Rows are leads, not proof.

- Text about the past names deleted code on purpose: a changelog, a decision
  record, "this replaced `old_name`". Leave such files out with `--exclude`.
- Text without backticks, code spans that cross a line, fenced blocks, Python
  docstrings and link targets are not read.
- Enum variants, fields and constants the extractor does not store as symbols
  have no deletion on record, so a mention of a removed one is not found.
- An item that moved and is re-exported from its old module is listed as
  `name_reused` when the re-export's path differs from its new one. The
  `current_leads` show the new place.
- A deleted file has no `deletion`: the graph does not record its removing
  commit, only the last one that had it.
- The graph and the tree must be the same commit. A graph that is behind the
  tree misses the newest deletions.
