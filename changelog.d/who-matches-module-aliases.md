### Fixed

- `eg query who-matches` follows a module alias (`use actual as alias;`) when it looks up a
  lowercase name in a pattern. An alias in a block no longer gives way to another module of
  that name, which could hide that a `match` stops compiling (#881).
