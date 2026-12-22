# Test-suite health: rerun protocol, flake census, quarantine ledger

A green CI run says each test passed once. Whether a test passes every time
is a number, the disagreement rate across same-commit reruns, and this page
is where that number lives. Measure before you call a test flaky, and
measure again before you call it fixed.

## The verdict path

A pull request waits on the seven jobs of `.github/workflows/ci.yml`, all on
`ubuntu-latest` (4 vCPU, 16 GB for this public repository), all in parallel.
The slowest job is the critical path. Means over the last 15 successful CI
runs (2026-12-11 to 2026-12-14), from the GitHub Actions job and step
timestamps:

| Job | Job wall time (mean / max) | Main step (mean) |
| --- | --- | --- |
| `test (default)` | 852 s / 1025 s | 811 s |
| `test (all-features)` | 846 s / 953 s | 806 s |
| `test (nova)` | 844 s / 1041 s | 803 s |
| `test (no-default-features)` | 309 s / 384 s | 284 s |
| `cold query-latency budget` | 261 s / 454 s | 234 s |
| `structural query latency budget + scaling gate` | 138 s / 199 s | 92 s |
| `fmt + clippy` | 113 s / 188 s | 87 s |

The three embeddings-enabled test cells own the critical path, and inside
them the `tests/integration` binary owns ~710 s of the ~810 s step (its
`finished in` line in the job log). The lib unit tests take ~28 s.

## The rerun protocol: `cargo xtask rerun`

```bash
cargo xtask rerun                                # default config, 20 runs, CI's 2 threads
cargo xtask rerun --config nova --runs 50        # a low-rate flake needs >= 50
cargo xtask rerun --test-threads 4 -- init::     # a filter, at another parallelism
cargo xtask rerun --first-seed 1001 --runs 1     # replay one run's exact order
```

It builds the config's test binaries once (`cargo test --all-targets
--no-run`), then runs every binary N times. Run *i* shuffles the test order
with seed `first_seed + i`, so the same protocol is the **shuffle canary**:
an order-dependent test shows up as a failure whose seed replays it. The
report lists every test that failed at least once, flaky (mixed verdicts)
before failing-every-run, with its fail rate and seeds, and the task exits
non-zero if any run failed. A run that fails with no `FAILED` test line (a
crash or an abort) is reported separately and still counts.

The binaries run directly, not through `cargo test`, because a stable
libtest needs `RUSTC_BOOTSTRAP=1` to accept `-Z unstable-options
--shuffle-seed`, and that variable is part of cargo's build fingerprint:
passing it to `cargo` would rebuild the crate, and the next plain `cargo
test` would rebuild it back.

Rules for using the numbers:

- 0 failures in 20 runs is the floor for "not flaky"; use 50 for a flake
  first seen at a low rate. One green run after a fix is not a measurement.
- A rerun that "goes green" is not a fix. A flake is a bug in the test or in
  the product until a mechanism is named.
- No retries: neither CI nor this task retries a failed test.

## Flake census

Every test failure on a `CI` workflow run from 2026-12-07 (the start of this
repository's Actions history) to 2026-12-14: 10 failed runs out of 105
completed (63 more were cancelled by newer pushes), plus one run that went
green only on its second attempt.

| Test | Failures seen | Signature | Mechanism | Fixed by |
| --- | --- | --- | --- | --- |
| `crate_attribution::package_scoped_query_does_not_mutate_the_store` | 3 (one hidden by a rerun) | set of rewritten `indexes/` files differs between two reads | time dependence: since AletheiaDB 0.4.0 a close no longer waits for the background persistence worker, so which index files an open rewrites varies | `df6b9ce` (#519 merge): compares only files outside `indexes/` |
| `decision_write::cli_write_decision_is_byte_identical_on_rerun` | 2 (one on trunk) | `producer_started_at` differs by one second | wall clock: two runs straddle a second boundary | `e13c125` masks the process-start field |
| `supersede_write::cli_identical_rerun_returns_identical_batch` | 2 (one on trunk) | same as above | wall clock | `c57a259` |
| `sprite_task::tests::long_work_under_a_soon_guard_holds_once_due` | 1 (trunk) | `Broken pipe (os error 32)`, request body missing | test race: the fake server answered before reading the whole request | `c03e6e1` reads whole fake requests |
| `reembed::reembed_vectors_are_deterministic` | 1 | Hugging Face `Authentication required` for a local model id | unpinned external service: a cached local model resolved against the Hub | `53f1e05` pins cached hub models to the resolved snapshot |
| `log_resolve::spans::tests::a_span_without_a_held_revision_resolves_at_head_and_says_so` | 2 runs, all 4 cells each | deterministic wrong order | not a flake: a real failure on the #568 branch, fixed there | (branch) |

No signature has recurred on `trunk` since its fix landed.

### Census 2026-12-14 to 2026-12-21

255 `CI` runs: 132 green, 112 cancelled by newer pushes, 11 failed, none
re-run. Four failed runs were red in fmt/clippy or in every test cell (real
branch failures). The seven single-cell failures, by signature:

| Test | Failures seen | Signature | Mechanism | Status |
| --- | --- | --- | --- | --- |
| `semantic_index_unreadable::unreadable_refusal_is_byte_identical_across_runs` | 2 (one on trunk, `0463701`) | stderr path differs in the read-copy slot, `...-0/store` vs `...-1/store` | resource contention: another store's reclaim probe held a just-freed slot lock, so the second read took slot 1 | fixed by `7940c25` (claims serialized under `.claim.lock`) |
| `adapters::read_copy::tests::another_stores_reclaim_never_bumps_a_sequential_read_off_its_slot` | 1 (that fix's own branch) | slot bumped by a concurrent probe inside the test process | the fix's regression test shared the process with other lock users | fixed by `940936c` (runs in an isolated child) |
| `capture_proof::version_probe_reads_stub_version` | 1 | `SpawnFailed` | ETXTBSY: a parallel test's fork inherited the stub's write fd | fixed by `bbebece` (spawn retried while `ExecutableFileBusy`); the failing commit predates it |
| `supersede_write::five_identical_supersede_writes_are_byte_identical` | 1 (trunk, `45ee9d8`) | `producer_started_at` `16:06:32Z` vs `16:06:33Z` inside one test | wall clock: `build_observation_records` stamps the CLI writer's producer from `now` per call; five builds straddled a second | clock pinned in the test (this PR) |
| `evidence_write::repeated_observation_writes_produce_identical_session_nodes` | 0 on CI | (found by the ticking-clock run below) | same wall-clock stamp on the compared `AgentSession` node | clock pinned; the unpinned builder is checked through `convergence_form` (this PR) |
| `repair::successful_repair_leaves_daemon_start_working` | 1 (PR #657) | `daemon start failed`, ~10 s | resource contention: `daemon start` used the default port 37383, inside Linux's ephemeral range (32768-60999), so any loopback socket in the parallel suite could hold it | `--port 0` (this PR); `daemon start` now names the cause at once (#668) |

Controlled-variable runs that locate the last two mechanisms (they replay
the defect deterministically instead of waiting for a 1-in-100 run):

- **Held port.** Bind `127.0.0.1:37383` in another process, then run the
  repair test. Before `--port 0`: red 1/1 with exactly the CI signature
  (`daemon failed to start`, 10.0 s). After: green.
- **Ticking clock.** Temporarily make `evidence::evidence_producer` return a
  different second on every call and run the whole integration binary. Before:
  exactly two tests red (the two above), 4540 passed. After: green.

## Local measurements (2026-12-14, trunk `deb46ea`)

Taken on a 4-core, 15 GB container, the same shape as the CI runner.

| Binary | Threads | Runs | Failures | Wall time per run |
| --- | --- | --- | --- | --- |
| lib unit tests (`--lib`) | 2 | 20, shuffled | 0 | 21 to 28 s |
| lib unit tests (`--lib`) | 8 | 10, shuffled | 0 | 14 to 22 s |
| `tests/integration` | 2 | 1, shuffled | 0 | 443 s |
| `tests/integration` | 4 | 4, shuffled, before the `symbol_latency` fix | 2 (both `symbol_latency`, below) | 287 to 346 s |
| every binary of the config (`cargo xtask rerun --test-threads 4 --first-seed 2001`) | 4 | 20, shuffled, after the fix | 0 of 6807 tests | 285 to 326 s, median 300 s |

The `symbol_latency` failures were a wall-clock budget asserted inside the
parallel suite: `eg audit symbol-latency` answers `symbol-at-commit` in
572 to 765 ms alone (10 runs, debug build) but took 2064 ms and 3247 ms with
three other tests beside it, over the 2000 ms budget. One failure also
poisoned the gate tests' shared mutex and failed the other two gate tests
with `PoisonError`. The suite now checks gate mechanics only, and the 2 s
budget is enforced alone on the CI runner by `cargo xtask query-budget`
(see `docs/cli/symbol-latency.md`). With that fixed, CI runs every test
binary with 4 threads (`DEFAULT_TEST_THREADS` in `xtask/src/plan.rs`).

Five integration tests need the Hugging Face Hub and fail in any container
that blocks it (`init::init_bootstraps_git_repo_with_real_embeddings`,
`init::init_preserves_dirty_tree_snapshot`,
`init::init_rebuilds_when_previous_run_skipped_history`,
`init::init_refuses_conflicting_embedding_model_before_writing`,
`semantic_drift_calibration::eval_drift_calibrates_successfully_and_is_deterministic_across_five_runs`).
They pass on CI, which reaches the Hub and caches the model. Skip them with
`--skip <name>` when measuring offline; never count them as flakes.

## Quarantine ledger

A test leaves CI's verdict only through this ledger: an owner, a diagnosis,
and a date by which it is either fixed and back in the suite, or routed as a
product bug. `#[ignore]` without an entry here is a test nobody is running.

| Test | Ignored since | Reason in code | Owner | Diagnose by | Status |
| --- | --- | --- | --- | --- | --- |
| `semantic_index_identity::compatible_query_is_byte_identical_across_five_runs` | 2026-07-30 (`e412036`) | needs a local embedding model | Semaphore | 2027-01-04 | reviewed 2026-12-21: not a flake, an offline-convention ignore (the model is fetched from the Hugging Face Hub). CI already caches the model and runs five other Hub tests unignored, so the open question is policy, not diagnosis: run these three on CI (unignore, or an `--ignored` step) or keep them manual. Needs a maintainer decision |
| `trust_class::semantic_context_labels_the_match_anchor_and_every_section` | 2026-08-11 (`8a77ebd`) | needs a local embedding model | Semaphore | 2027-01-04 | same |
| `citation_audit::semantic_workflow_enabled_over_embedded_store` | 2026-07-30 (`40df5a5`, repo import) | needs a local embedding model | Semaphore | 2027-01-04 | same |

Not quarantine (opt-in by design, never part of the verdict):
`graph_index::perf_deps_cold_vs_indexed` (a perf benchmark) and
`memory_recall_corpus::generate_seed_and_corpus` (rewrites a checked-in
corpus).
