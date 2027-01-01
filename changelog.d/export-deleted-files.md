### Fixed

- `eg export` no longer lists deleted files as current code
  ([#894](https://github.com/autumn-foundation/egregore/issues/894)). A deleted file is there for
  `churn`, `coupling` and `ownership`, with the stamp of the last commit that had it, and with a
  tombstone when the deletion is not committed. `load-bearing`, `stability`, `blind-spots`,
  `blast-radius` and the other lanes about the code of now leave it out, as they do over the store.
  Export again to correct an older file.
- `eg export scip` no longer writes a document for a deleted file, or the definitions of deleted
  code from a file of `eg scan-history`.
- `eg validate` no longer reports `tombstone_strands_live_edge` for the edges of a commit to a node
  that also has a version of a commit.
