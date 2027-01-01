### Fixed

- A call through a renamed module (`use a::b as c; c::f()`) is an edge to the
  function that the import names. It was a `resolved` edge to a module that is
  really called `c`. A call of a renamed function of the same file has its edge
  too, and so do calls through a renamed type.
- A call with type arguments (`load::<u8>()`) to a function of the same file is
  a `CALLS` edge, not `REFERENCES`, so `eg query tests` finds the test that
  makes it. This also holds for TypeScript (`load<number>()`).
- `x.go()` has an edge when the type of `x` is a type alias. It is `resolved`
  when the alias stands for one type of the repository, else `ambiguous`.
- A path call in `tests/`, `benches/` or `examples/` through an imported module
  of the library (`use my_crate::sync; sync::f()`) reaches the library's
  function. It was `unresolved`.
- `x.is_null()` on a raw pointer (`x: *const Buffer`) is no longer a `resolved`
  edge to a method `is_null` of `Buffer`: a method call does not dereference a
  raw pointer.
