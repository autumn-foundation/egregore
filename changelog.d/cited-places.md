### Fixed

- `eg query evidence-freshness` cites the lines where code was when the claim saw it. Code that
  moved without a change got the lines of another commit: the first one with `--data-dir`, and
  any one with `--graph`.
- `eg query evidence-freshness --data-dir` finds the code of a claim that names a path and lines
  at a commit, where the answer was `unresolved`, and says `drifted` for a cited file that
  changed.
