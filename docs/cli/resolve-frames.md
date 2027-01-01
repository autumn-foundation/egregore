# eg resolve-frames

Resolve **runtime backtrace stack frames** on `ErrorSignature` records to
code-graph `Symbol` nodes, emitting `FRAME_RESOLVES_TO` edges (issue #322).

Given a log graph (from [`scan-logs`](scan-logs.md)) whose `ErrorSignature`
records carry structured backtrace frames, plus a code graph (from
[`scan`](scan.md)), this command binds each frame to a code-graph target
and mints one `FRAME_RESOLVES_TO` edge per bound frame — each labeled with a
closed-set `frame_resolution` and a zero-based `frame_index`, and mirrored by an
`EvidenceLink` on the `ErrorSignature`.

> **A binding proves the frame NAMES the symbol — never that the symbol is at
> fault.** Resolution is deterministic span/name matching over already-extracted
> facts. It is not proof that the symbol caused the error, that it must change,
> or that it is buggy. A frame handle is never silently bound to an invented
> target.

## Synopsis

```text
eg resolve-frames <LOG_GRAPH> --graph <CODE_GRAPH> --out <OUT.jsonl> [--at <SHA> | --as-of <RFC3339>]
eg resolve-frames --data-dir <DIR> --out <OUT.jsonl> [--at <SHA> | --as-of <RFC3339>]
```

- `<LOG_GRAPH>` — the log graph JSONL (positional). Omit with `--data-dir`.
- `--graph <CODE_GRAPH>` — the code graph JSONL. Required with the positional
  log graph; mutually exclusive with `--data-dir`.
- `--data-dir <DIR>` — an embedded store holding both graphs.
- `--out <OUT.jsonl>` — output JSONL for the enriched records.
- `--at <SHA>` / `--as-of <RFC3339>` — resolve against the code-graph state at a
  commit or valid-time instant (requires a history graph). Mutually exclusive;
  passing both prints an `unsupported_combination` diagnostic and exits 1.

## Resolution ladder

Applied per frame, in order. Mirrors the `CallResolution` precedent
(issues #152/#134): ambiguity enumerates **all** candidates and never silently
picks one; an absent target becomes a `Diagnostic` marker, never an invented
symbol.

1. **Frame `file:line`** → the smallest enclosing `Symbol` (the #151
   span-containment resolver). A hit is **`resolved`** (edge → that symbol). A
   file that exists with no enclosing symbol (optimized-out / macro-generated
   frame) is **`path_only`** (edge → the `File` node).
2. **Module-path name only** (no usable `file:line`, as in a release build) →
   the `Symbol` with the whole path of the frame, in the crate that the frame
   names ([Names without a line](#names-without-a-line)). Exactly one match is
   **`resolved`**; two or more is **`ambiguous`**, and *every* candidate gets its
   own edge. No match is **`unresolved`**.
3. **A repo-relative path absent from the resolved view** (deleted / renamed
   since the log) is **`unresolved`** → the edge targets a `Diagnostic` node
   carrying the redacted frame text.
4. **A standard-library or dependency frame** (a name that shows no crate but
   `std`/`core`/`alloc`/`proc_macro`/`test`/`backtrace`/`__rustc`, or a file under `/rustc/`, `/registry/`,
   `.cargo/`, `.rustup/`) is **`external`**: counted in a per-signature tally and
   minting **no** edge.

`frame_resolution` is a **closed, stable** on-edge set:
`{resolved, ambiguous, path_only, unresolved}`. `external` is a tally class, not
an edge label.

## Names without a line

A release build has no debug information by default, so its frames have a name
and no `at file:line` (issue #839). The name is matched as a whole:

| In the frame | Rule |
| --- | --- |
| `app::store::load` | The function `load` in the module `store` of the crate `app`. Never a `load` somewhere else. |
| The crate | The package name, with `_` for `-`. A file in `src/bin`, `tests`, `examples` or `benches` is a crate of its own. |
| `rg::main`, `rg::flags::load` | The name and the first file that `[lib]`, `[[bin]]`, `[[test]]`, `[[example]]`, `[[bench]]` or `package.build` gives to a target (issue #872). With `path = "crates/core/main.rs"`, `rg::flags` is `crates/core/flags/mod.rs`. |
| `<app::Pool as app::Job>::run`, `app::a::<impl app::Job for app::Pool>::run` | The method in the `impl` block for that type and trait. Generic arguments tell `From<A>` from `From<B>`. |
| `<fn(app::a::P) -> u8 as app::Job>::go`, `<dyn core::ops::function::Fn<(app::a::P,), Output = u8> as app::Job>::go` | The method in the block for `fn(a::P) -> u8`, or for `dyn Fn(a::P) -> u8`. Each input, the output, `unsafe`, the ABI, each trait and each associated type must fit. |
| `app::Job::stop`, `<app::Pool as app::Job>::stop` | The default method of the trait, when no block of the type has the method. |
| `app::load::{closure#0}` | A closure counts as the function that it is in. |
| `app::outer::inner` | A function in a function. |
| `0x5589… - app[75c4…]::load`, `app::load::h8d27…` | `RUST_BACKTRACE=full`: the address and the hashes are left out. |
| `exported` | A name without a path is the whole name of a symbol. `main` with an address is the C function that starts the program, so it is `external`. |

- **An unknown crate is `unresolved`, not `external`.** The code graph does not
  say that a crate is a dependency, only that no package here has the name.
- **The crate of a module comes from where its file is, not from `mod`.** A file
  next to `src/lib.rs` and `src/main.rs` can be in both, so it matches the names
  of both. A file that `#[path]` puts elsewhere is not found.
- The frames of a renamed target are `unresolved` in a graph or a store from
  before issue #872. Scan the graph again. A store is right after the next
  `eg refresh` that finds a change; one that finds none writes nothing. They are
  `unresolved` too when a package
  of edition 2015 leaves out the `path` of its `[[bin]]`.
- A crate is not checked for a symbol without a package, as in a graph from
  before issue #117.
- **What cannot be told apart is not guessed.** When an `impl` block writes a
  type by an imported name, and the crate has several types with that name, the
  frame is `unresolved`. So is a function that a macro or a `derive` makes, a
  function in a submodule of a test target that the manifest does not rename or
  move, and a name that is cut off at 200
  characters.
- A trait that the source writes without a path (`impl Write for Pool`) is taken
  for the one in the frame. The scan does not follow the import to its crate.

To get lines in a release build, set `debug = "line-tables-only"` in
`[profile.release]`.

## Span signatures

A `SpanSignature` with a code location takes the same ladder as one frame at
`frame_index` 0 (ADR `spans-in-the-index`), and gets a `FRAME_RESOLVES_TO`
edge and a mirrored evidence link like an error signature.

- The ladder stays inside the repository that the span names: a path or a
  name in another repository of the store is no match.
- A span with a `revision` that the store holds for that repository resolves
  at that commit (`basis: pinned`), so a span of an older release finds the
  symbol it ran. Its evidence link carries that commit as `as_of_commit`.
- A span with no revision, or with one the store does not hold, resolves
  HEAD-anchored (`basis: revision_unpinned`).
- A span of a repository the store does not hold, or of none, is
  `unresolved` (`basis: repository_absent`). Its `Diagnostic` says
  `repository_absent`, so it never reads as a deleted path.
- A span with no code location is `no_location` and mints nothing.
- `--at` / `--as-of` pin the error frames only. A span keeps its own
  revision.

The envelope adds `span_totals` (`signatures_with_code`, `resolved`,
`ambiguous`, `path_only`, `unresolved`, `external`, `revision_unpinned`,
`repository_absent`) and `spans` (one row per span signature:
`signature_id`, `basis`, `resolution`).

## Output

`--out` receives the enriched **log-domain** records only (updated
`ErrorSignature` nodes, the original log records, new `Diagnostic` markers, and
new `FRAME_RESOLVES_TO` edges) — the code graph is never re-emitted. Records are
canonically ordered and byte-identical across runs. The enriched
`ErrorSignature` re-emits its log payload unchanged except for the added
evidence links, so the schema-v3 `repository_id` field (issue #362) is
**preserved** through enrichment; frame resolution mints no new attribution and
changes no log record ID.

stdout carries a deterministic summary envelope:

```json
{"ok":true,"command":"resolve-frames","at_commit":null,"as_of":null,
 "totals":{"signatures_with_frames":1,"resolved":1,"ambiguous":1,"path_only":1,"unresolved":1,"external":1},
 "signatures":[{"signature_id":"log:v3:…","resolved":1,"ambiguous":1,"path_only":1,"unresolved":1,"external":1}],
 "disclaimer":"A frame binding proves that the backtrace frame NAMES the symbol; …"}
```

## Determinism & redaction-safety

Output is byte-identical across runs on unchanged inputs: nodes sort by record
ID, edges by `(source, frame_index, target, id)`, and per-signature tallies by
signature ID. Raw log payload text never enters the output — frame text is the
scan-time redaction-normalized form, and the `unresolved` `Diagnostic` carries
only that redaction-safe text.

## Writing the output back

`eg ingest <OUT.jsonl> --adapter embedded --data-dir <DIR>` puts the bindings
into a store, also into the `scan-history` store they were resolved in
(issue #766). An edge has no commit: it names the symbol or the file, not one
version of it. So it stays in the answers when HEAD moves on, and the store
links it to the newest version it holds. The commit that the frame was
resolved at is `target_git_commit` on the evidence link of the signature.

## Exit codes

- `0` — resolution completed (including an all-external or empty-frame run).
- `1` — `--at` combined with `--as-of` (`unsupported_combination`), or a
  malformed temporal selector.
- `2` — a temporal pin (`--at`/`--as-of`) names no resolvable commit.

## Honest limits

- Resolution proves the frame **names** the symbol, never that the symbol is at
  fault or caused the error.
- `external` is a coarse toolchain classification, not proof the fault lies
  outside your code.
- A frame's file/line is the runtime's own claim; matching it to a span is not
  verification of the runtime behavior.
