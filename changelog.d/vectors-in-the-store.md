### Added

- `eg embed` makes the vectors of a store and keeps them in it, with the history of each symbol.
  `--embed-model` changes the model: any text model of the Hugging Face Hub, `openai:<model>`, or
  a server of your own with the same API (`--embed-url`). `eg serve` takes the same flags. See
  [embed.md](docs/cli/embed.md).
- `eg query drift` and `eg query drift-reach` answer from a store. The temporal vector index of
  AletheiaDB finds the symbols that changed their meaning, and the answer names the commits.
  `--threshold` says how far is far enough. `context`, `subsystem`, `deltas`, `changes`,
  `lifeline` and the tool `symbol_context` show the same changes.

### Changed

- `eg serve --embed` keeps its vectors in the store and not only in memory, so a restart does not
  make them again. They also cover the decisions, failures and observations of agents.
- `eg init` and `eg refresh` give new code its vectors when the store has some. `embed_status`
  says `current`, `failed` or `not_requested`.
- The verdict of a search by meaning can be `uncalibrated`, for a model whose scores nobody has
  measured. `selection_threshold` is then `null`.

### Fixed

- The published schema of `search_code` no longer asks for `coverage.waiting`, which the server
  never gave, and the one of `symbol_context` says that `embedding_model` is an object.
