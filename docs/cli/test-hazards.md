# `eg query test-hazards`

List the Rust tests that can reach something that changes between two runs of
the same commit: a clock, a sleep, a random value, a socket, the process
environment or a child process. The call may be in the test or any number of
calls below it, and every row shows the call chain. The same answer is given the
other way round: `sources` ranks those calls by how many tests reach them.

```bash
eg scan . --out graph.jsonl
eg query test-hazards --graph graph.jsonl --format text
eg query test-hazards --graph graph.jsonl --hazard clock,sleep
eg query test-hazards --graph graph.jsonl --test store::tests::expires --format text
eg query test-hazards --graph graph.jsonl --also random=fastrand
eg query test-hazards --data-dir .egregore --repo my-repo --under tests/integration
```

```text
eg query test-hazards (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--hazard HAZARD[,HAZARD...]] [--also HAZARD=PATH]... [--under <PREFIX>]
    [--test <NAME>] [--max-depth N] [--include-ambiguous]
    [--limit N] [--format json|text]
```

## Why

A test fails on CI, passes on the rerun, and nothing in it looks random. The
usual cause is a line in production code: a record builder that stamps the
current second, a default port, a retry that sleeps. Finding it takes a rerun
loop, or somebody who remembers that line.

The graph already holds both halves. [`effects`](effects.md) proves which
functions call the clock, the network or the environment, and the call graph
knows what each test runs. This lane joins them, starting from every test.

Two questions it answers:

- **This test is flaky. What could make it so?** `--test <name>`, with the name
  copied from the CI log.
- **Which one change settles the most tests?** `sources`, first row. Passing a
  clock into that function takes every test above it off the list.

## Hazards

A closed set, in answer order:

| Hazard | Calls | Why it flakes |
| --- | --- | --- |
| `env_write` | `env::set_var`, `remove_var`, `set_current_dir` | every test in the process shares them |
| `network` | the sockets `effects` lists | the port is taken, the peer is slow |
| `sleep` | `thread::sleep`, `thread::park_timeout`, `tokio::time::sleep` / `sleep_until`, `async_std::task::sleep` | the wait is too short under load |
| `random` | `rand::random`, `rand::rng`, `rand::thread_rng`, `uuid::Uuid::new_v4` | a new value on each run |
| `clock` | `SystemTime::now`, `Instant::now`, `chrono::Utc::now` / `Local::now`, `tokio::time::Instant::now` | two reads straddle a second, a deadline passes |
| `env_read` | `env::var(s)(_os)`, `current_dir`, `home_dir`, `temp_dir` | another machine, or a test that writes them |
| `process` | `process::Command::new` (and `tokio` / `async_std` twins), `assert_cmd::Command::cargo_bin` / `new` | timing under load; what the child does is not visible here |

`--also HAZARD=PATH` treats every call at or below `PATH` as `HAZARD`. The
built-in entries win when both match. Those rows say `matched_by: "also"`.

Files are not a hazard: most tests write to a temporary directory of their own.
`eg query effects --from <test> --include-tests` lists them.

How a call is proven to be one of these APIs, through imports, renames and
globs, is described in [effects.md](effects.md#what-counts-as-proven).

## What a test is

A Rust function with a test attribute: `#[test]`, any `#[...::test]` such as
`#[tokio::test]`, and `#[bench]`. Helpers in test code are walked through and can
be a source, but are never listed as tests.

`--test` takes a record ID, the qualified name, or the name the test harness
prints. A test in `tests/integration/store.rs` has no module in its graph name,
so `store::expires` is matched against the file as well. A name that fits
several tests is refused with their record IDs; an exact name wins over the end
of a longer one.

## Output

`--format json` (default) prints one envelope, `{"ok": true, "result": {...}}`.

- `test_count`, `exposed_test_count`, `hazard_test_counts` (tests per hazard),
  `source_count`: taken before `--limit`.
- `depth_capped_test_count`: tests whose walk `--max-depth` cut off (default 12,
  max 32; 0 reads only the test's own body). Their rows carry
  `depth_capped: true`, and their counts are lower bounds.
- `unproven_call_count`: calls `effects` could not prove, file calls included.
- `sources`: one row per (function, API), with `test_count`, `hazard`, `api`,
  `matched_by`, the function (`record_id`, `symbol_name`, `role`,
  `repo_relative_path`, `span`), `call_span` or `call_span_absent_reason`, and
  `call_edge_record_id`.
- `tests`: one row per exposed test. `hazards` has one entry per hazard:
  `nearest` (the same fields as a source), `source_count`, `hop`,
  `path_resolution` and the `witness` chain.

`--limit` (default 50, max 5000) applies to each list; `tests_truncated` and
`sources_truncated` say whether it cut.

Tests are ordered by distinct hazards (most first), nearest hop, path, position,
name and record ID. Sources are ordered by `test_count` (most first), hazard,
path, position, name, API and record ID. The answer is byte-identical across
runs and independent of record order.

Only resolved calls are followed unless `--include-ambiguous`, which also
follows every same-named candidate and labels those rows
`path_resolution: "ambiguous"`. When `--test` finds nothing for a test you know is
flaky, ask again with it.

### Checked against known flakes

[test-health.md](../ci/test-health.md) records three tests of this repository
that failed on CI at about one run in a hundred, or were found by a ticking
clock. On the commit before their fix:

| Test | Answer |
| --- | --- |
| `supersede_write::five_identical_…`, `evidence_write::repeated_observation_…` (a record stamped with the current second) | `clock` at hop 3, `build_observation_records -> evidence_producer -> now_rfc3339`, with `--include-ambiguous`; `no_hazards` without, because the scan calls the last step ambiguous (two other modules have a `now_rfc3339`, issue #716) |
| `repair::successful_repair_leaves_daemon_start_working` (default port in use) | `process` at hop 0, not `network`: the child opens the port |

## History

HEAD-anchored: over a `scan-history` graph the lane reads each repository's
`HEAD` state only.

## Exit codes

| Code | When |
| --- | --- |
| 0 | answer |
| 1 | `invalid_limit` (`--limit` 1..=5000, `--max-depth` 0..=32), `invalid_also`, `ambiguous_symbol` (with `candidates`; pass one as `--test`), a bad `--repo` |
| 2 | `no_tests`, `scope_not_found` (`--under` matches no test), `no_match` (`--test` names none; close names are suggested), `no_hazards` (with `test_count`, `unproven_call_count`, `depth_capped_test_count`, `ambiguous_calls_followed`) |

## Limits

A row is a lead, not a verdict: the test may pin the value, or never assert on
it. A test without a row is **not** proven deterministic. The lane does not see:

- calls written inside macro arguments, which tests are full of:
  `assert_eq!(load(), 1)` hides `load`, `let got = load();` does not;
- method calls whose receiver the scan could not resolve, trait-object and
  generic dispatch, function values, FFI, and dependencies without an `--also`;
- what a child process does. A test that drives a binary shows `process` and
  nothing behind it;
- hash iteration order, shared files, thread scheduling and test order;
- `cfg`: a call compiled for another platform only still counts;
- languages other than Rust.
