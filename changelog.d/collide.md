### Added

- `eg collide` says what breaks when branches that each work are merged, although Git sees no
  conflict: a new field and a new literal without it, a new parameter and a new call, a new enum
  variant and a new `match`, and a version number or file number that both take. It merges every
  two of the named revisions in a private folder and builds nothing. See
  [docs/cli/collide.md](docs/cli/collide.md).
