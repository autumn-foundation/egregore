### Changed

- `eg query symbols`, `complexity`, `unwrap-expect`, `debt-markers`, `public-api` and the other lanes
  that list code no longer read calls and references from a store (`--data-dir`), because they
  never show them. Over a store with this repository, they need 1.3 GB of memory and not 3.5 GB.
  The answers are the same. With `--all-history`, the edges they leave out do not count against
  `--history-budget`.
