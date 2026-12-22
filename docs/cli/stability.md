# `eg query stability`

Robert C. Martin's package metrics for every file of a repository, and the
dependencies that point the wrong way: instability, abstractness, distance
from the main sequence, a zone, and Stable Dependencies Principle (SDP)
violations.

```bash
eg query stability --graph graph.jsonl
eg query stability --graph graph.jsonl --by sdp-violations --format text
eg query stability --data-dir .egregore --repo my-repo --zone-distance 700
```

```text
eg query stability (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--by distance|instability|fan-in|fan-out|sdp-violations] [--limit N]
    [--violations-limit N] [--zone-distance PERMILLE] [--include-tests]
    [--at-head | --all-history] [--format json|text]
```

## Why

`eg query load-bearing` says how much rests on a file. It cannot say whether
that is a problem. A file everything depends on is healthy when it is
abstract (traits, interfaces: callers depend on a contract) and painful when
it is concrete (every edit ripples into every dependent). And a stable file
that leans on a volatile one inherits that churn. Martin's metrics name both
situations, and every input is already in the code graph: the cross-file
dependency edges `load-bearing` counts and each symbol's `symbol_kind`.

## Measures (all source-derived code facts)

Per live, non-test `File` node in scope:

| Field | Meaning |
| --- | --- |
| `fan_in_files` | Ca (afferent coupling): distinct **other** files of the same repository holding the source of a counted edge into this file. |
| `fan_out_files` | Ce (efferent coupling): distinct other files this file's counted edges point into. |
| `instability_permille` | `I = Ce / (Ca + Ce)`, per-mille. 0 = only depended upon (stable), 1000 = only depends (unstable). Absent for an `isolated` file. |
| `abstract_types` / `concrete_types` | Live type symbols in the file: `trait`, `interface` are abstract; `struct`, `enum`, `union`, `class` concrete. |
| `abstractness_permille` | `A = abstract / (abstract + concrete)`, per-mille; 0 when the file defines no type. |
| `abstractness_basis` | `types`, or `no_types` when the file defines no type (free functions count as concrete code). |
| `distance_permille` | `D = |A + I - 1000|`, distance from the main sequence. Absent for an `isolated` file. |
| `zone` | `pain` (D >= threshold, A + I < 1000: stable and concrete), `uselessness` (D >= threshold, A + I > 1000: abstract and unused), `main_sequence`, or `isolated` (no counted edge in or out). |
| `sdp_violation_count` | Distinct files this file depends on whose instability is strictly greater than its own. |
| `role` | The file's `production` / `test` role when the extractor stamped one. |

Every ratio is integer per-mille, rounded half up, so the answer never
carries a float. `zone_counts` tallies every measured file, not only the
returned rows.

**Counted edges** are exactly `load-bearing`'s: `CALLS`, `REFERENCES`,
`IMPLEMENTS`, `CONSTRUCTS`, `REGISTERS_ROUTE`, `IMPORTS` and `MENTIONS`
(an exhaustive `EdgeLabel` match), between two different files of the same
repository. An edge whose `resolution` is `ambiguous`, `unresolved` or
`unresolved_dispatch` never counts and is tallied in
`skipped_unresolved_edges`.

**Test code is left out by default**: a test-role `File` is counted in
`excluded_test_files` and is neither a row nor an edge endpoint, and a
test-role node (a `#[cfg(test)]` function or type inside a production file)
is neither an edge source nor a counted type. A unit test that calls a module
must not make that module look stable. `--include-tests` counts all of it.

One edge needs recovery: the extractor mints a resolved file-level `IMPORTS`
edge with the importing **File** as its source, so a `use` inside an inline
`#[cfg(test)] mod tests` reaches the edge with the production file's role.
The `Import` node keeps the scope: every scope that declares it (file,
module, function) has an `IMPORTS` edge into it. A file-level `IMPORTS` edge
from `F` into `G` is dropped, and counted in `test_only_import_edges`, when
at least one test-scoped `use crate::…` line of `F` definitely names `G`'s
module path (`src/a/b.rs` and `src/a/b/mod.rs` are `a::b`, `src/lib.rs` the
root) and no production `use` line definitely **or possibly** does. Paths
are reduced with the resolver's own `parse_import_segments` (visibility and
`use` prefixes, group leaves, globs and ` as ` renames stripped). A
production group or crate-root group that is a prefix of `G`'s module
(`crate::{api::Store}`), or any production `super::` / `self::` path, may
name `G` and keeps the edge. An import is test-scoped only when every scope
that declares it is test code (in a graph scanned
before issue #623 was fixed, one ID can stand for two `use` lines). A test import that cannot be resolved this way, a target without a `src/`
root, or a target under another crate root (`crate::` names the importer's
own crate; two workspace crates can both hold `src/api.rs`) never drops an
edge.

## SDP violations

For every pair `from -> to` of files with at least one counted edge, where
both have an instability and `I(to) > I(from)`, the answer lists
`from_path`, `to_path`, both instabilities, `gap_permille = I(to) - I(from)`
and the number of counted `edges`. Order: gap descending, then edges
descending, then the two paths and the repository ID ascending.
`--violations-limit` (0..=500, default 20) truncates the list after ordering;
`sdp_violation_total` and `sdp_violations_truncated` say so.

## Ranking

`--by` picks the key (default `distance`):

| `--by` | Order |
| --- | --- |
| `distance` | `distance_permille` descending (furthest from the main sequence first). |
| `instability` | `instability_permille` **ascending** (most stable first). |
| `fan-in` | `fan_in_files` descending. |
| `fan-out` | `fan_out_files` descending. |
| `sdp-violations` | `sdp_violation_count` descending. |

An isolated file has no distance or instability and sorts last under those
keys. Ties break on `fan_in_files` descending (the more depended-on file
first), then `repo_relative_path`, then file record ID. `ranking_order`
echoes the direction. `--limit` (1..=500, default 20) truncates after
ordering. `--zone-distance` (1..=1000 per-mille, default 500) sets the zone
threshold; a distance equal to it is in a zone.

## Corpus

Current-state lane. Over a `scan-history` store it is HEAD-anchored by
default (it reads the head view, ADR 0015) and discloses `corpus_mode`;
`--all-history` reads the union, `--at-head` forces the default and conflicts
with `--all-history` (`unsupported_combination`, exit 1). One version speaks
for each record ID, picked by `(valid_time, git_commit)` exactly as in
`load-bearing`; tombstoned records drop out. See
[corpus-modes.md](corpus-modes.md).

## Output

JSON (default) is one line:

```json
{"ok":true,"corpus_mode":"single_snapshot","corpus_mode_source":"default",
 "corpus_disclaimer":"...","ranking_basis":"distance","ranking_order":"descending",
 "tie_break":"fan_in_files descending, then repo_relative_path","limit":20,
 "total_file_count":7,"returned_file_count":7,"truncated":false,
 "zone_distance_permille":500,"zone_counts":{"pain":2,"uselessness":0,"main_sequence":4,"isolated":1},
 "include_tests":false,"excluded_test_files":1,"test_only_import_edges":0,"skipped_unresolved_edges":1,
 "counted_edge_labels":["CALLS","CONSTRUCTS","IMPLEMENTS","IMPORTS","MENTIONS","REFERENCES","REGISTERS_ROUTE"],
 "abstract_symbol_kinds":["interface","trait"],"concrete_symbol_kinds":["class","enum","struct","union"],
 "disclaimer":"...","files":[{"rank":1,"repo_relative_path":"src/model.rs",
 "file_record_id":"codegraph:v12:...","schema_version":12,"fan_in_files":3,"fan_out_files":1,
 "instability_permille":250,"abstract_types":0,"concrete_types":2,"abstractness_permille":0,
 "abstractness_basis":"types","distance_permille":750,"zone":"pain","sdp_violation_count":1}],
 "sdp_violation_total":1,"sdp_violations_truncated":false,
 "sdp_violations":[{"from_path":"src/model.rs","from_instability_permille":250,
 "to_path":"src/flaky.rs","to_instability_permille":667,"gap_permille":417,"edges":1}]}
```

`--format text` prints a summary line, one line per file
(`zone=… D=0.750 I=0.250 A=0.000 ca=3 ce=1 types=0a/2c sdp=1`), then the
violations. Path and record-ID text is control-sanitized before it reaches
the terminal.

## Exit codes and typed outcomes

| Exit | Code | When |
| --- | --- | --- |
| 0 | — | Metrics returned (possibly every file isolated, possibly no violation). |
| 1 | `invalid_limit` | `--limit` outside 1..=500, `--violations-limit` outside 0..=500, or `--zone-distance` outside 1..=1000. |
| 1 | `unsupported_combination` | `--at-head` with `--all-history`. |
| 1 | — | Load error, unknown or ambiguous `--repo`. |
| 2 | `no_match` | No live, counted `File` node in scope. |

## Honest limits

- Rows are **leads, never proof**. Martin's metrics were defined for
  packages; a Rust file is a module, so they apply per module here. A file in
  the zone of pain or an SDP violation is a place to look before a change,
  not a defect.
- Abstractness reads `symbol_kind` only. Python abstract base classes and
  TypeScript `abstract class` are stored as `class` and count as concrete;
  a Rust file of generic functions over trait bounds counts as concrete.
- The test-only `use` recovery matches `crate::` paths by module path only:
  a test import written as `super::…` or as a crate-root group still counts,
  and an out-of-line `#[cfg(test)] mod tests;` file counts unless the
  extractor stamped it `test`.
  It derives a target's module path from its filename, so a `#[path]`
  override that renames a module can mislead it (issue #659 proposes
  carrying the scope on the edge at extraction instead).
- Coupling sees only edges the extractors emit and resolve. Python,
  TypeScript and Go resolve fewer cross-file edges than Rust, so their files
  read more isolated. A wrongly resolved edge shows up as a coupling, and
  often as an SDP violation (issue #656 was found that way).
- Read-only: `--data-dir` reads go through a private snapshot, never the
  write lease. Output is byte-identical across runs on an unchanged input.
