### Fixed

- After `git remote add`, or the first commit, `eg refresh` and `eg init` no longer leave a second
  copy of the repository in the store, whose deleted code stayed live. They move the repository to
  its new identity, with the claims, logs and history, and report `moved_from`
  ([docs](docs/cli/refresh.md#a-repository-with-a-new-identity)). A store that has both copies gets
  one again, unless only the old one has some of the commits. A store filled with `--no-history`
  keeps its deleted code too.
- After `eg forget-repo`, a repository with the same name as the removed one no longer fails with
  "came from an older eg".
