//! The cargo argument lists behind each CI task, as plain data.

use smop::cli::{ValueEnum, clap};

/// Test threads per test binary, in CI and locally: one per vCPU of CI's
/// `ubuntu-latest` runner (4 for a public repository).
///
/// This was 2 from July 2026. Much of the suite drives real embedded
/// `AletheiaDB` stores, in-process and through spawned `eg` subprocesses, and
/// on `AletheiaDB` 0.2/0.3 four-way parallelism put enough concurrent fsync
/// pressure on a shared runner to surface as spurious store corruption on
/// reopen (interner-index and version-chain mismatches). On 0.4.0 the rerun
/// protocol (`cargo xtask rerun --test-threads 4`; the numbers are in
/// `docs/ci/test-health.md`) shows no store failure at 4 threads. The only
/// failure it found was a wall-clock budget asserted inside the suite
/// (`symbol_latency`), now gated alone in `cargo xtask query-budget`. The
/// integration binary takes ~300 s at 4 threads against ~440 s at 2.
///
/// The in-crate store gate (`embedded_store_gate` in
/// `src/adapters/aletheiadb.rs`) still caps concurrently open in-process
/// stores in the lib tests at two, whatever this number is.
pub const DEFAULT_TEST_THREADS: u32 = 4;

/// One cell of CI's test matrix: a set of Cargo feature flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TestConfig {
    /// The default features.
    Default,
    /// `--no-default-features`.
    NoDefaultFeatures,
    /// `--features nova`.
    Nova,
    /// `--all-features`.
    AllFeatures,
}

impl TestConfig {
    /// Every config, in CI's matrix order.
    pub const ALL: [Self; 4] = [
        Self::Default,
        Self::NoDefaultFeatures,
        Self::Nova,
        Self::AllFeatures,
    ];

    /// The name CI shows for this config, `test (<name>)`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::NoDefaultFeatures => "no-default-features",
            Self::Nova => "nova",
            Self::AllFeatures => "all-features",
        }
    }

    /// The cargo feature flags for this config.
    pub const fn flags(self) -> &'static [&'static str] {
        match self {
            Self::Default => &[],
            Self::NoDefaultFeatures => &["--no-default-features"],
            Self::Nova => &["--features", "nova"],
            Self::AllFeatures => &["--all-features"],
        }
    }
}

/// The flag every dependency-resolving cargo call passes: fail, rather than
/// rewrite `Cargo.lock`, when the lockfile is out of step with the manifests.
///
/// Without it a manifest edit committed without its lockfile still builds
/// green: cargo re-resolves silently and CI tests a dependency graph nobody
/// committed. `release::BUILD_ARGS` has carried it since the release job
/// existed; the CI tasks now match.
pub const LOCKED: &str = "--locked";

/// Owned copies of `args`.
pub fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// The configs asked for, or every config when none was.
pub fn configs_or_all(configs: &[TestConfig]) -> Vec<TestConfig> {
    if configs.is_empty() {
        TestConfig::ALL.to_vec()
    } else {
        configs.to_vec()
    }
}

/// `cargo fmt` over every workspace member, checking unless `fix`.
pub fn fmt_args(fix: bool) -> Vec<String> {
    let mut args = strings(&["fmt", "--all"]);
    if !fix {
        args.push("--check".to_owned());
    }
    args
}

/// Clippy over every workspace member, target and feature, warnings denied.
pub fn clippy_args() -> Vec<String> {
    strings(&[
        "clippy",
        "--workspace",
        "--all-targets",
        "--all-features",
        LOCKED,
        "--",
        "-D",
        "warnings",
    ])
}

/// The xtask's own unit tests.
pub fn xtask_self_test_args() -> Vec<String> {
    strings(&["test", "--package", "xtask", LOCKED])
}

/// The tests of the new store, its extractor and its tools (ADR
/// `the-database-is-the-engine`). They are not default members, so the test
/// matrix does not run them.
pub fn store_test_args() -> Vec<String> {
    strings(&[
        "test",
        "--package",
        "egregore-store",
        "--package",
        "egregore-extract",
        "--package",
        "egregore-tools",
        LOCKED,
    ])
}

/// The memory and open-time budget of the new store on a scan of this
/// repository, in release mode: a debug build would gate the compiler settings.
pub fn store_budget_args() -> Vec<String> {
    example_args("egregore-extract", "budget", &[])
}

/// Compares what the new store has of this repository with `eg scan`.
pub fn store_parity_args() -> Vec<String> {
    example_args("egregore-extract", "parity", &["--", "."])
}

/// The memory and the time of the answers of the new tools on this repository.
pub fn store_tools_args() -> Vec<String> {
    example_args("egregore-tools", "tools_budget", &[])
}

fn example_args(package: &str, example: &str, extra: &[&str]) -> Vec<String> {
    let mut args = strings(&["run", "--release", "--package", package]);
    args.extend(strings(&["--example", example, LOCKED]));
    args.extend(strings(extra));
    args
}

/// `cargo test` for one config of the matrix.
pub fn test_args(config: TestConfig, threads: u32, extra: &[String]) -> Vec<String> {
    let mut args = strings(&["test", "--all-targets", LOCKED]);
    args.extend(strings(config.flags()));
    args.push("--".to_owned());
    args.push(format!("--test-threads={threads}"));
    args.extend(extra.iter().cloned());
    args
}

/// `cargo build --release` for the cold query-latency gate.
pub fn release_build_args() -> Vec<String> {
    strings(&["build", "--release", LOCKED])
}

/// `cargo build` (debug) for the query-budget and symbol-latency gates.
pub fn debug_build_args() -> Vec<String> {
    strings(&["build", LOCKED])
}

/// Where `cargo xtask orient` writes this repository's code graph, relative
/// to the target directory. Under `target/` so it is never committed.
pub const ORIENT_GRAPH: &str = "egregore/self.graph.jsonl";

/// `cargo build` for the optimised `eg` the orientation step runs: a debug
/// scan of this repository is several times slower.
pub fn orient_build_args() -> Vec<String> {
    strings(&["build", "--release", LOCKED, "--bin", "eg"])
}

/// `eg scan` of the repository root into `graph` (also writes `<graph>.idx`).
/// Run from the root so `egregore.toml`'s `[scan] exclude` applies.
pub fn orient_scan_args(graph: &str) -> Vec<String> {
    strings(&["scan", ".", "--out", graph])
}

/// The orientation map an agent reads first: two directory levels, the 15
/// most-referenced symbols, as text (about 17 KB on this repository).
pub fn orient_map_args(graph: &str) -> Vec<String> {
    strings(&[
        "query", "orient", "--graph", graph, "--depth", "2", "--limit", "15", "--format", "text",
    ])
}

/// `eg audit symbol-latency` for CI's query-budget job (issue #57): the
/// suite's cheap profile (2 warm samples, 2 history commits, the first
/// commit) under the manifest's own 2s warm-p95 budget, so no budget flag.
///
/// It runs here, alone on the runner, and not only in the test suite: in the
/// suite the gate shares the CPU with the tests running beside it, and a
/// wall-clock budget there measures those neighbours (see
/// `docs/ci/test-health.md`). The full 25-commit manifest default still
/// misses the budget on `symbol-at-commit`, so it is not the profile gated.
pub fn symbol_latency_args() -> Vec<String> {
    strings(&[
        "audit",
        "symbol-latency",
        "--corpus",
        "corpus/symbol_latency_corpus.json",
        "--warm-samples",
        "2",
        "--history-commits",
        "2",
        "--at-commit-index",
        "0",
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How every workflow step starts. `cargo xtask` is an alias for `cargo run
    /// --package xtask`, and that build resolves the workspace before any task
    /// runs, so the outer `--locked` is what stops it from repairing a stale
    /// `Cargo.lock` first. `cargo --locked xtask lint` locally is the same check.
    const WORKFLOW_CARGO: &str = "cargo --locked xtask ";

    #[test]
    fn orient_builds_release_eg_scans_the_root_and_prints_a_two_level_map() {
        assert_eq!(
            orient_build_args().join(" "),
            "build --release --locked --bin eg"
        );
        assert_eq!(
            orient_scan_args("g.jsonl").join(" "),
            "scan . --out g.jsonl"
        );
        assert_eq!(
            orient_map_args("g.jsonl").join(" "),
            "query orient --graph g.jsonl --depth 2 --limit 15 --format text"
        );
        assert_eq!(ORIENT_GRAPH, "egregore/self.graph.jsonl");
    }

    #[test]
    fn matrix_matches_ci_order_and_flags() {
        let cells: Vec<_> = TestConfig::ALL
            .iter()
            .map(|c| (c.name(), c.flags().join(" ")))
            .collect();
        assert_eq!(
            cells,
            [
                ("default", String::new()),
                ("no-default-features", "--no-default-features".to_owned()),
                ("nova", "--features nova".to_owned()),
                ("all-features", "--all-features".to_owned()),
            ]
        );
    }

    #[test]
    fn config_names_parse_back_from_the_cli() {
        for config in TestConfig::ALL {
            assert_eq!(TestConfig::from_str(config.name(), false), Ok(config));
        }
    }

    #[test]
    fn test_args_put_threads_after_the_separator() {
        assert_eq!(
            test_args(TestConfig::Nova, 2, &[]).join(" "),
            "test --all-targets --locked --features nova -- --test-threads=2"
        );
        assert_eq!(
            test_args(TestConfig::Default, 2, &[]).join(" "),
            "test --all-targets --locked -- --test-threads=2"
        );
    }

    #[test]
    fn test_args_pass_extra_arguments_to_the_test_binaries() {
        let extra = strings(&["init::", "--nocapture"]);
        assert_eq!(
            test_args(TestConfig::AllFeatures, 1, &extra).join(" "),
            "test --all-targets --locked --all-features -- --test-threads=1 init:: --nocapture"
        );
    }

    #[test]
    fn no_config_means_the_whole_matrix() {
        assert_eq!(configs_or_all(&[]), TestConfig::ALL.to_vec());
        assert_eq!(configs_or_all(&[TestConfig::Nova]), [TestConfig::Nova]);
    }

    #[test]
    fn fmt_checks_unless_fixing() {
        assert_eq!(fmt_args(false).join(" "), "fmt --all --check");
        assert_eq!(fmt_args(true).join(" "), "fmt --all");
    }

    #[test]
    fn symbol_latency_gate_uses_the_manifest_budget_on_the_cheap_profile() {
        let args = symbol_latency_args();
        assert!(
            !args.iter().any(|arg| arg.starts_with("--budget")),
            "the gate must enforce the manifest's budget, not override it: {args:?}"
        );
        assert_eq!(
            args.join(" "),
            "audit symbol-latency --corpus corpus/symbol_latency_corpus.json \
             --warm-samples 2 --history-commits 2 --at-commit-index 0"
        );
    }

    #[test]
    fn every_resolving_cargo_call_refuses_to_rewrite_the_lockfile() {
        let calls = [
            clippy_args(),
            xtask_self_test_args(),
            store_test_args(),
            store_budget_args(),
            store_parity_args(),
            store_tools_args(),
            test_args(TestConfig::Default, 4, &[]),
            test_args(TestConfig::AllFeatures, 4, &strings(&["init::"])),
            orient_build_args(),
            release_build_args(),
            debug_build_args(),
            crate::rerun::build_args(TestConfig::Nova),
            strings(&crate::release::BUILD_ARGS),
        ];
        for call in calls {
            let before_separator = call.iter().take_while(|arg| *arg != "--");
            assert!(
                before_separator.into_iter().any(|arg| arg == LOCKED),
                "every dependency-resolving cargo call must pass {LOCKED}: {call:?}"
            );
        }
    }

    #[test]
    fn every_workflow_cargo_step_is_locked() {
        let workflows = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(".github")
            .join("workflows");
        let mut cargo_lines = 0;
        for name in ["ci.yml", "release.yml"] {
            let text = std::fs::read_to_string(workflows.join(name))
                .unwrap_or_else(|error| panic!("read {name}: {error}"));
            for line in text.lines() {
                let step = line.trim_start().trim_start_matches("run:").trim_start();
                if step.starts_with("cargo ") {
                    cargo_lines += 1;
                    assert!(
                        step.starts_with(WORKFLOW_CARGO),
                        "{name}: a CI cargo step must start `{WORKFLOW_CARGO}` so the \
                         alias's own build cannot rewrite Cargo.lock first: {line:?}"
                    );
                }
            }
        }
        assert!(cargo_lines >= 7, "found only {cargo_lines} cargo steps");
    }

    /// A cache that a pull request saves can be read by that pull request
    /// only, and it still counts against the repository's 10 GiB. One set of
    /// CI's caches is over 7 GB, so such copies evict trunk's set, which every
    /// other pull request restores from (`docs/ci/test-health.md`).
    #[test]
    fn only_trunk_saves_a_ci_build_cache() {
        let ci = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(".github")
            .join("workflows")
            .join("ci.yml");
        let text = std::fs::read_to_string(&ci)
            .unwrap_or_else(|error| panic!("read {}: {error}", ci.display()));
        let mut caches = 0;
        for step in text.split("\n      - ") {
            if !step.contains("uses: Swatinem/rust-cache@") {
                continue;
            }
            caches += 1;
            assert!(
                step.lines().any(|line| {
                    line.trim() == "save-if: ${{ github.ref == 'refs/heads/trunk' }}"
                }),
                "ci.yml: a rust-cache step must save on trunk only:\n{step}"
            );
        }
        assert!(caches >= 6, "found only {caches} rust-cache steps");
    }

    #[test]
    fn clippy_covers_the_workspace_and_denies_warnings() {
        assert_eq!(
            clippy_args().join(" "),
            "clippy --workspace --all-targets --all-features --locked -- -D warnings"
        );
    }
}
