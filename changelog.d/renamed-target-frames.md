### Fixed

- `eg resolve-frames` and `eg serve` find the code of a backtrace without lines when `[lib]`,
  `[[bin]]` or another target has another name than its package, or its first file in another
  place, such as the program `rg` of the package `ripgrep`. All such frames were `unresolved`. A
  graph needs a new scan. A store is right after the next `eg refresh` that finds a change.
