# Changelog entries

Each pull request that changes something a user can see adds one file here. Do not edit
`CHANGELOG.md`: when every pull request adds lines at the same place in one file, each merge puts
the others in conflict.

Name the file after the change, such as `freshness-repositories.md`. The name only has to be
unique. The content is one or more headings of
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), each with a list:

```markdown
### Added

- `eg query example` answers a question. Indent the next lines
  of an entry by two spaces.

### Fixed

- `eg scan` no longer stops at an empty file.
```

The headings are `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed` and `Security`. A link starts
at the root of the repository, because the text moves to `CHANGELOG.md`.

`cargo xtask changelog` prints the entries as one section, and names a file that it cannot read.
CI checks the same. [releasing.md](../docs/ci/releasing.md) says how a release moves them.
