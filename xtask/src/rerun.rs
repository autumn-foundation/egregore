//! The same-commit rerun protocol behind `cargo xtask rerun`.
//!
//! A green CI run says a test passed once. Whether it passes *every* time is
//! a number: run the identical commit N times and count the runs in which
//! each test failed. Every run shuffles the test order with a different,
//! printed seed, so the same protocol is also the shuffle canary for order
//! dependence, and any failing run replays exactly with
//! `RUSTC_BOOTSTRAP=1 <test binary> -Z unstable-options --shuffle-seed=<s>`.
//!
//! The test binaries are built once with `cargo test --no-run` and then run
//! directly. They cannot be run through `cargo test`, because the
//! `RUSTC_BOOTSTRAP=1` that unlocks `--shuffle-seed` on a stable libtest is
//! part of cargo's build fingerprint: setting it for `cargo` rebuilds the
//! crate, and the next plain `cargo test` rebuilds it back.
//!
//! Everything here is pure: argument lists, cargo and libtest output parsing
//! and the tally. `main.rs` only runs the commands.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::plan::TestConfig;

/// Runs per protocol when `--runs` is not given: the floor below which a
/// zero-failure result does not count as a measurement.
pub const DEFAULT_RUNS: u32 = 20;

/// The environment variable that lets a stable-built libtest accept the
/// `-Z unstable-options` it needs for `--shuffle-seed`. It is set only for
/// the test binaries' run, never for a build.
pub const UNSTABLE_LIBTEST_ENV: &str = "RUSTC_BOOTSTRAP";

/// `cargo test --no-run` for one config: builds every test binary once, so
/// the timed runs that follow measure tests, not compilation.
///
/// `--color never` because [`executables`] reads cargo's stderr, and under
/// `CARGO_TERM_COLOR=always` (CI's setting) cargo wraps `Executable` in ANSI
/// escapes even when stderr is a pipe.
pub fn build_args(config: TestConfig) -> Vec<String> {
    let mut args = vec![
        "test".to_owned(),
        "--all-targets".to_owned(),
        "--no-run".to_owned(),
        crate::plan::LOCKED.to_owned(),
        "--color".to_owned(),
        "never".to_owned(),
    ];
    args.extend(config.flags().iter().map(|flag| (*flag).to_owned()));
    args
}

/// The test binaries `cargo test --no-run` reports on stderr, in its order:
/// the path in each `Executable <target> (<path>)` line.
pub fn executables(cargo_stderr: &str) -> Vec<String> {
    cargo_stderr
        .lines()
        .filter_map(|line| {
            let rest = line.trim_start().strip_prefix("Executable ")?;
            let (_, path) = rest.split_once(" (")?;
            Some(path.strip_suffix(')')?.to_owned())
        })
        .collect()
}

/// The libtest arguments of one protocol run: CI's thread count, the test
/// order shuffled by `seed`, then any extra arguments (a filter, say).
pub fn libtest_args(threads: u32, seed: u64, extra: &[String]) -> Vec<String> {
    let mut args = vec![
        format!("--test-threads={threads}"),
        "-Z".to_owned(),
        "unstable-options".to_owned(),
        format!("--shuffle-seed={seed}"),
    ];
    args.extend(extra.iter().cloned());
    args
}

/// One test's outcome in one run, as libtest's default output reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// `test <name> ... ok`
    Passed,
    /// `test <name> ... FAILED`
    Failed,
}

/// Every `test <name> ... ok|FAILED` line in libtest's default output.
///
/// Ignored tests and every other line (benches, doctest headers, captured
/// output, `cargo` progress) are skipped. A test binary's output is
/// line-buffered per verdict, so concurrent threads never split a verdict
/// line.
pub fn parse_verdicts(output: &str) -> Vec<(String, Verdict)> {
    output
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("test ")?;
            let (name, outcome) = rest.rsplit_once(" ... ")?;
            let verdict = match outcome.trim_end() {
                "ok" => Verdict::Passed,
                "FAILED" => Verdict::Failed,
                _ => return None,
            };
            Some((name.to_owned(), verdict))
        })
        .collect()
}

/// Per-test counts across the runs of one protocol.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Counts {
    passed: u32,
    failed: u32,
    failing_seeds: Vec<u64>,
}

/// The protocol's result: every test's pass and fail counts, and the runs
/// whose exit code was non-zero without a single parsed `FAILED` line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tally {
    runs: u32,
    tests: BTreeMap<String, Counts>,
    unattributed_failures: Vec<u64>,
}

impl Tally {
    /// Records one run: its seed, its libtest output and whether `cargo test`
    /// exited 0.
    pub fn record(&mut self, seed: u64, output: &str, succeeded: bool) {
        self.runs += 1;
        let mut any_failed = false;
        for (name, verdict) in parse_verdicts(output) {
            let counts = self.tests.entry(name).or_default();
            match verdict {
                Verdict::Passed => counts.passed += 1,
                Verdict::Failed => {
                    counts.failed += 1;
                    counts.failing_seeds.push(seed);
                    any_failed = true;
                }
            }
        }
        if !succeeded && !any_failed {
            self.unattributed_failures.push(seed);
        }
    }

    /// Whether any run failed, by a test or otherwise.
    pub fn any_failure(&self) -> bool {
        !self.unattributed_failures.is_empty() || self.tests.values().any(|c| c.failed > 0)
    }

    /// The report: one line per test that failed at least once, flaky (mixed
    /// verdicts) before broken (failed every run it ran), each with its fail
    /// rate and the seeds that replay it. Byte-identical for identical runs.
    pub fn report(&self) -> String {
        let mut flaky = Vec::new();
        let mut broken = Vec::new();
        for (name, counts) in &self.tests {
            if counts.failed == 0 {
                continue;
            }
            let ran = counts.passed + counts.failed;
            let seeds = counts
                .failing_seeds
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let line = format!("{name}  {}/{ran}  seeds={seeds}", counts.failed);
            if counts.passed > 0 {
                flaky.push(line);
            } else {
                broken.push(line);
            }
        }
        let mut out = String::new();
        let _ = writeln!(
            out,
            "rerun protocol: {} runs, {} tests seen, {} flaky, {} failing every run",
            self.runs,
            self.tests.len(),
            flaky.len(),
            broken.len()
        );
        for (heading, lines) in [("flaky", &flaky), ("failing every run", &broken)] {
            if !lines.is_empty() {
                let _ = writeln!(out, "{heading}:");
                for line in lines {
                    let _ = writeln!(out, "  {line}");
                }
            }
        }
        if !self.unattributed_failures.is_empty() {
            let seeds = self
                .unattributed_failures
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let _ = writeln!(
                out,
                "runs that failed with no FAILED test line (build, crash or timeout): seeds={seeds}"
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN_OK: &str = "\nrunning 3 tests\n\
        test a::one ... ok\n\
        test a::two ... ok\n\
        test a::slow ... ignored, perf benchmark\n\
        \ntest result: ok. 2 passed; 0 failed; 1 ignored\n";
    const RUN_FAIL: &str = "\nrunning 3 tests\n\
        test a::two ... FAILED\n\
        test a::one ... ok\n\
        \nfailures:\n\n---- a::two stdout ----\ntest a::nested ... ok inside output\n\
        \nfailures:\n    a::two\n\ntest result: FAILED. 1 passed; 1 failed\n";

    #[test]
    fn libtest_args_shuffle_with_the_seed_and_keep_extra_filters_last() {
        assert_eq!(
            libtest_args(2, 7, &[]).join(" "),
            "--test-threads=2 -Z unstable-options --shuffle-seed=7"
        );
        let extra = vec!["init::".to_owned()];
        assert_eq!(
            libtest_args(4, 1, &extra).join(" "),
            "--test-threads=4 -Z unstable-options --shuffle-seed=1 init::"
        );
    }

    #[test]
    fn executables_are_read_from_cargo_no_run_stderr_in_order() {
        let stderr = "   Compiling aletheia-egregore v0.1.0 (/w)\n\
            \x20   Finished `test` profile [unoptimized + debuginfo] target(s) in 1s\n\
            \x20 Executable unittests src/lib.rs (target/debug/deps/aletheia_egregore-7e95)\n\
            \x20 Executable unittests src/bin/eg.rs (target/debug/deps/eg-cae8)\n\
            \x20 Executable tests/integration/main.rs (target/debug/deps/integration-8e7d)\n";
        assert_eq!(
            executables(stderr),
            [
                "target/debug/deps/aletheia_egregore-7e95",
                "target/debug/deps/eg-cae8",
                "target/debug/deps/integration-8e7d",
            ]
        );
    }

    #[test]
    fn executables_keep_a_path_that_contains_spaces_and_parentheses() {
        let stderr = "  Executable unittests src/lib.rs (/home/a (b)/target/debug/deps/x-1)\n";
        assert_eq!(executables(stderr), ["/home/a (b)/target/debug/deps/x-1"]);
    }

    #[test]
    fn build_args_compile_every_test_binary_without_running() {
        assert_eq!(
            build_args(TestConfig::AllFeatures).join(" "),
            "test --all-targets --no-run --locked --color never --all-features"
        );
        assert_eq!(
            build_args(TestConfig::Default).join(" "),
            "test --all-targets --no-run --locked --color never"
        );
    }

    #[test]
    fn parse_verdicts_reads_ok_and_failed_and_skips_ignored() {
        assert_eq!(
            parse_verdicts(RUN_OK),
            [
                ("a::one".to_owned(), Verdict::Passed),
                ("a::two".to_owned(), Verdict::Passed),
            ]
        );
    }

    #[test]
    fn parse_verdicts_ignores_captured_output_that_only_looks_like_a_verdict() {
        // "test a::nested ... ok inside output" is captured stdout, not a
        // verdict: the outcome must be exactly `ok` or `FAILED`.
        assert_eq!(
            parse_verdicts(RUN_FAIL),
            [
                ("a::two".to_owned(), Verdict::Failed),
                ("a::one".to_owned(), Verdict::Passed),
            ]
        );
    }

    #[test]
    fn a_test_with_mixed_verdicts_is_reported_flaky_with_its_rate_and_seeds() {
        let mut tally = Tally::default();
        tally.record(1, RUN_OK, true);
        tally.record(2, RUN_FAIL, false);
        tally.record(3, RUN_OK, true);
        assert!(tally.any_failure());
        assert_eq!(
            tally.report(),
            "rerun protocol: 3 runs, 2 tests seen, 1 flaky, 0 failing every run\n\
             flaky:\n  a::two  1/3  seeds=2\n"
        );
    }

    #[test]
    fn a_test_failing_every_run_is_reported_as_broken_not_flaky() {
        let mut tally = Tally::default();
        tally.record(5, RUN_FAIL, false);
        tally.record(6, RUN_FAIL, false);
        assert_eq!(
            tally.report(),
            "rerun protocol: 2 runs, 2 tests seen, 0 flaky, 1 failing every run\n\
             failing every run:\n  a::two  2/2  seeds=5,6\n"
        );
    }

    #[test]
    fn all_green_runs_report_no_failure() {
        let mut tally = Tally::default();
        for seed in 1..=20 {
            tally.record(seed, RUN_OK, true);
        }
        assert!(!tally.any_failure());
        assert_eq!(
            tally.report(),
            "rerun protocol: 20 runs, 2 tests seen, 0 flaky, 0 failing every run\n"
        );
    }

    #[test]
    fn a_failed_run_without_a_failed_test_is_still_a_failure() {
        // A crash, a build error or a timeout prints no FAILED line; the run
        // must not be counted as green.
        let mut tally = Tally::default();
        tally.record(9, RUN_OK, false);
        assert!(tally.any_failure());
        assert!(
            tally
                .report()
                .ends_with("(build, crash or timeout): seeds=9\n"),
            "{}",
            tally.report()
        );
    }
}
