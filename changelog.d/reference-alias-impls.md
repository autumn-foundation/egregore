### Fixed

- A method of a trait that is implemented for an alias of a reference
  (`type Held<'a> = &'a Buffer; impl Show for Held<'_>`) is no longer a
  `resolved` edge from a call on a `Buffer` that cannot reach it.
