# `eg query effects`

List the Rust functions that touch the world outside the process: they start a
child process, open a socket, write or read files, use the environment, read a
clock, or exit. With `--from`, list what **one** function can reach, with the
call chain that gets there.

```bash
eg scan . --out graph.jsonl
eg query effects --graph graph.jsonl --format text
eg query effects --graph graph.jsonl --kind process,network
eg query effects --graph graph.jsonl --from scan_repository --format text
eg query effects --graph graph.jsonl --kind clock --also clock=chrono::Utc::now
eg query effects --data-dir .egregore --repo my-repo --under src/daemon
```

```text
eg query effects (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--kind KIND[,KIND...]] [--also KIND=PATH]... [--under <PREFIX>]
    [--from <SYMBOL> [--max-depth N] [--include-ambiguous]]
    [--include-tests] [--limit N] [--format json|text]
```

## Why

Some of the most useful rules of a codebase are about effects: "every `git`
process goes through one constructor", "core extraction only reads files",
"no clock unless a flag pins it". Checking one of them with `grep` finds
`clap::Command::new` next to `std::process::Command::new`, misses
`use std::process::Command as Proc`, mixes in test code, and cannot say which
public function gets there.

The graph already has the parts. A call into `std` has no definition in the
repository, so the scan stores it as an unresolved call to a marker named as
written (`Proc::new`). The file's `use` declarations say what `Proc` is. This
lane joins the two and classifies the result.

Over this repository, `--from scan_repository` reaches 219 functions and
exactly one process start, `git_command::git`, at hop 5, and no file write:
two rules from `CLAUDE.md`, read off the call graph.

## Kinds

A closed catalog of `std` entry points, in answer order:

| Kind | Calls |
| --- | --- |
| `process` | `process::Command::new` |
| `network` | `TcpStream::connect` / `connect_timeout`, `TcpListener::bind`, `UdpSocket::bind`, and the Unix-socket forms |
| `fs_write` | `fs::write`, `create_dir(_all)`, `remove_*`, `rename`, `copy`, links, `set_permissions`, `File::create(_new)`, `DirBuilder::new`, `OpenOptions::new` / `File::options`, `os::unix::fs::{chown, symlink, ...}` |
| `fs_read` | `fs::read`, `read_to_string`, `read_dir`, `read_link`, `metadata`, `symlink_metadata`, `canonicalize`, `exists`, `File::open` |
| `env` | `env::var(s)(_os)`, `set_var`, `remove_var`, `current_dir`, `set_current_dir`, `home_dir`, `temp_dir` |
| `clock` | `time::SystemTime::now`, `time::Instant::now` |
| `exit` | `process::exit`, `process::abort` |

`tokio` and `async_std` paths in `fs`, `net` and `process` count like their
`std` twins. `OpenOptions` is always `fs_write`: later calls set its mode, and
the lane does not follow them.

`--also KIND=PATH` treats every call at or below `PATH` as `KIND`, for a
dependency: `--also network=ureq --also clock=chrono::Utc::now`. Those rows say
`matched_by: "also"`. The catalog wins when both match.

## What counts as proven

`path_basis` says how each row's API path is known:

| `path_basis` | Meaning |
| --- | --- |
| `full_path` | written out at the call: `std::fs::write(..)` |
| `file_import` | a `use` in the same file binds the first segment, through groups, renames and `{self}` |
| `super_glob` | the file's own module has `use super::*`, and a parent module's file binds it |

An import can start with a name that another import binds
(`use std::fs as disk; use disk::read;`). The lane follows such a chain to its
end, and the row says `super_glob` if any step needed the glob. A path that
starts with `::` names a crate and is not followed.

Import facts are per file, not per module. When two `use` declarations in one
file bind the name to different paths, or none binds it, the lane does not
guess: the call is left out and counted in `unproven_call_count` if the catalog
has an entry it could be. A conflict at any step of a chain counts the same way.
A call that needs more than 256 imports read, because conflicts multiply, is
always counted. The same goes for a bare imported name (`read(..)`
after `use std::fs::read`) when the function uses that name for anything but the
call, such as a parameter or a local that shadows it, and for `Command::new`
when `Command` is a type parameter or an item of the function itself. A large count means the answer has holes. One common
cause is a parent module that `eg scan` could not parse (`eg query diagnostics`
lists those).

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.
The result has `kind_counts`, `function_count`, `total_row_count`,
`test_row_count`, `unproven_call_count`, `truncated` and `rows`, and with
`--from` the resolved function under `from`. Counts are taken before `--limit`.

One row is one (function, written callee) pair:

- `kind`, `api`, `matched_by`, `path_basis`, `written_callee`;
- the function: `record_id`, `symbol_name`, `role`, `repo_relative_path`,
  `span`, `repository_id`;
- the citations: `call_edge_record_id`, `callee_record_id`;
- `call_span`: the call itself. The graph keeps one marker per file and
  spelling, placed at the first call, so only the function that holds that
  first call has a `call_span`. The others carry
  `call_span_absent_reason: "first_call_site_is_in_another_function"`, and text
  output cites the function's first line, marked `(function start)`;
- `reach` (with `--from`): `hop`, `path_resolution` and the `witness` chain.

Rows are ordered by kind (table order), hop, path, function start, name, API,
written callee and edge ID. The answer is byte-identical across runs and
independent of record order.

## `--from`

Takes an exact qualified name or a record ID, and walks outbound `CALLS` edges
up to `--max-depth` hops (default 12, max 32; 0 reads only the function's own
body). Only resolved edges are followed unless `--include-ambiguous`, which also
follows every same-named candidate and labels those rows
`path_resolution: "ambiguous"`. `from.depth_capped` is true when the bound cut
callees off.

## Test code

Functions with `role: test` (see
[test-production-roles.md](test-production-roles.md)) are left out and counted
in `test_row_count`; `--include-tests` reports them. A module gated with
something other than exactly `#[cfg(test)]`, such as `#[cfg(all(test, unix))]`,
is production under that rule.

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's
`HEAD` state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=5000, `--max-depth` 0..=32), `invalid_also`, `ambiguous_symbol` (with `candidates`; pass one as `--from`), a bad `--repo` |
| 2 | `no_rust_functions`, `scope_not_found` (`--under` matches none), `no_match` (`--from` names none; close names are suggested), `no_effects` (with `unproven_call_count`, `test_row_count`, `depth_capped`) |

## Limits

Rows are leads, not proof that a call runs. A function without a row is **not**
proven free of effects. The lane does not see:

- methods on a handle that already exists (`file.write_all`, `child.kill`,
  `path.exists()`): the graph has no receiver types for them;
- calls that a macro's expansion adds: calls written in its arguments
  (`assert!(fs::write(..).is_ok())`) are seen, its body is not;
- an import that reaches `std` through a module path (`use self::disk::read`,
  `use super::disk::read`, `use crate::io::read` over a re-export): the lane
  follows imported names, not modules, so the call is not counted as unproven
  either;
- functions passed as values (`map(fs::read_to_string)`);
- trait-object and generic dispatch, FFI, and anything a dependency does, unless
  `--also` names its entry points;
- languages other than Rust.
