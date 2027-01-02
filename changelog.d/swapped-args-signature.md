### Fixed

- `eg query swapped-args` no longer stops with a panic when a function calls two functions of one
  name and the stored signature of one of them cannot be read. The call is counted in
  `unproven_call_count`. With `--include-ambiguous`, a candidate without a readable signature no
  longer counts as agreeing with the others.
