### Fixed

- Code that nobody has committed no longer answers with the `git_commit` of `HEAD`. After
  `eg refresh` of a tree with edits, the rows of an edited or new file name no commit in
  `eg query` and in the tools of `eg mcp`, and a link names one only when both of its ends do. Files
  that are the same as in `HEAD` still name it. See [lanes.md](docs/schema/lanes.md).
- `eg query ownership` and `eg export` no longer say that `HEAD` has a file that nobody has
  committed.
- `eg query blast-radius --range` over a tree with edits no longer starts from edited code that
  the commits of the range did not change.
