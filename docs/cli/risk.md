# `eg risk`

Says how closely to review a change, why, and what to check. The design and the
backtest behind it are in [ADR 0021](../adr/0021-size-ranked-change-risk.md).

## Usage

```sh
eg risk                                  # uncommitted work against HEAD
eg risk --range trunk..my-branch         # what a branch adds, as its PR shows it
eg risk path/to/repo --format json
eg risk --graph base.graph.jsonl         # reuse a graph of the base commit
```

`--range BASE..HEAD` compares `HEAD` with the commit where it left `BASE`. Later
work on `BASE` is not part of the change. A range ignores uncommitted work.
Without a range, untracked files that `.gitignore` does not name count as added.

The command writes nothing to the repository and checks nothing out. It scans the
base commit from Git objects in a private temporary directory. That scan is most
of the running time, and it is skipped when the change touches no existing code.

## The level

The first line that applies gives the level.

| Level | When | What to do |
| --- | --- | --- |
| `high` | The score is 90 or more, or a `high` rule matched | Split it, or get a second reviewer |
| `unknown` | An input is missing; `unknowns` names it | Find the missing input, or review it as `high` |
| `elevated` | The score is 70 to 89, there is a reason, or an `elevated` rule matched | Check each reason and run the listed tests |
| `low` | Everything else | Review as usual |

The exit code is 0 for every level.

## The score

The score is the percentage of past changes that added fewer production lines
than this one. Past changes are the first-parent commits behind the base, up to
1,000. **It is not the probability of a bug.** Fewer than 20 past changes give no
score, and the level is then `unknown` unless a `high` rule matched.

- *Production lines* are lines added to files in a language `eg scan` reads.
- *Test lines* are counted apart: files under `tests`, `test`, `benches`,
  `examples` or `__tests__`, and names such as `tests.rs`, `test_x.py`,
  `x_test.go` and `x.spec.ts`. A test module inside a production file counts as
  production.
- *Other lines* are in documents, data, configuration, files outside the
  `[scan]` scope, and code that cannot be read. `not_scored` lists the files that
  are not code or are out of scope.

## Reasons

| Code | Meaning |
| --- | --- |
| `public_item_removed` | An item of the library's public API is gone or can no longer be reached, because of its declaration, its re-export or a module above it |
| `public_item_changed` | Its declaration changed, or it lost or changed a public field, an enum variant or a trait item |
| `widely_called` | A changed function has 20 or more production callers |
| `risk_rules_changed` | The change edits the `[risk]` rules |

Each reason from code carries the record ID and the `path:line` of the item at the
base. Public items are those of `eg query public-api`: the Rust library at the
repository root and at `src/lib.rs` of each workspace member. A row for a member
names its package, because item paths are relative to their crate. Items behind a glob re-export (`pub use inner::*`) are not compared one
by one. A removed module is one reason, without a row for each item in it. Callers count resolved calls only: a call that could reach several
same-named methods is not counted, so the real number can be higher.

`tests_to_run` lists tests that reach a changed function within three resolved
calls, nearest first. A test that is not listed can still cover the change, for
example one that runs the built binary.

`usually_changed_together` lists files that were in at least 70% of the past
changes to a patched file (and in at least 5), but are not in this one. It never
affects the level.

## Rules

A repository names the kinds of change it always wants read, in `egregore.toml`:

```toml
[[risk.rule]]
name = "stored format version"
paths = ["src/**"]
contains = ["const SCHEMA_VERSION"]
level = "high"
```

A rule matches a changed file under `paths`, by its old or its new path. With
`contains`, an added or removed line must also hold one of the texts, exactly as
written. The output gives the rule and the places, never the text of the line.

Keep rules narrow. A rule that matches most changes tells the reader nothing.

Rules are read from the base commit, so a change cannot remove the rule that
catches it. A new rule takes effect once it is on the base branch.

## Unknowns

| Code | Meaning |
| --- | --- |
| `history_too_short` | Fewer than 20 past changes; a shallow clone often causes this |
| `changed_code_not_parsed` | A changed file may be code but could not be read as code, such as a shell script. Fixtures under a test directory do not count |
| `public_api_not_checked` | A changed Rust file belongs to a package whose public API was not compared: its library is not at `src/lib.rs` (`[lib] path`), the package sits below another package's `src/`, or its `Cargo.toml` cannot be used |
| `stale_graph` | The `--graph` file was not scanned from a clean checkout of the base |
| `base_config_unreadable` | This `eg` cannot read `egregore.toml` at the base, so its rules were not applied |

## Refusals

A refusal prints `{"ok":false,"error":{"code":…,"message":…}}`.

| Exit | Code |
| --- | --- |
| 1 | `malformed_range` |
| 2 | `not_a_git_repo`, `unborn_head`, `missing_commit`, `no_merge_base` |

## Limits

- The answer is a set of leads from static analysis, never proof that a change is
  safe.
- The same commits, configuration and `eg` version give the same bytes.
- In a working tree, Git may run a `filter.<driver>.clean` program that the
  repository's own `.git/config` defines, as with `eg brief`. Use `--range` on a
  repository whose `.git/config` you have not read.
