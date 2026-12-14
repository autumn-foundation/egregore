//! The cargo argument lists behind each CI task, as plain data.

use smop::cli::{ValueEnum, clap};

/// Test threads per test binary, in CI and locally.
///
/// Two threads, not four. Much of the suite drives real embedded `AletheiaDB`
/// stores, in-process and through spawned `eg` subprocesses, and each store
/// runs a background group-commit flush thread whose acknowledgement path
/// gives up after ~10s. Four-way parallelism put enough concurrent fsync
/// pressure on a shared runner to surface as spurious store corruption on
/// reopen (interner-index and version-chain mismatches) in tests that pass
/// reliably in isolation. The in-crate store gate already caps concurrent
/// in-process stores at two; this matches the subprocess-driven tests to the
/// same bound.
pub const DEFAULT_TEST_THREADS: u32 = 2;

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
        "--",
        "-D",
        "warnings",
    ])
}

/// The xtask's own unit tests.
pub fn xtask_self_test_args() -> Vec<String> {
    strings(&["test", "--package", "xtask"])
}

/// `cargo test` for one config of the matrix.
pub fn test_args(config: TestConfig, threads: u32, extra: &[String]) -> Vec<String> {
    let mut args = strings(&["test", "--all-targets"]);
    args.extend(strings(config.flags()));
    args.push("--".to_owned());
    args.push(format!("--test-threads={threads}"));
    args.extend(extra.iter().cloned());
    args
}

/// Where `cargo xtask orient` writes this repository's code graph, relative
/// to the target directory. Under `target/` so it is never committed.
pub const ORIENT_GRAPH: &str = "egregore/self.graph.jsonl";

/// `cargo build` for the optimised `eg` the orientation step runs: a debug
/// scan of this repository is several times slower.
pub fn orient_build_args() -> Vec<String> {
    strings(&["build", "--release", "--bin", "eg"])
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orient_builds_release_eg_scans_the_root_and_prints_a_two_level_map() {
        assert_eq!(orient_build_args().join(" "), "build --release --bin eg");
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
            "test --all-targets --features nova -- --test-threads=2"
        );
        assert_eq!(
            test_args(TestConfig::Default, 2, &[]).join(" "),
            "test --all-targets -- --test-threads=2"
        );
    }

    #[test]
    fn test_args_pass_extra_arguments_to_the_test_binaries() {
        let extra = strings(&["init::", "--nocapture"]);
        assert_eq!(
            test_args(TestConfig::AllFeatures, 1, &extra).join(" "),
            "test --all-targets --all-features -- --test-threads=1 init:: --nocapture"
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
    fn clippy_covers_the_workspace_and_denies_warnings() {
        assert_eq!(
            clippy_args().join(" "),
            "clippy --workspace --all-targets --all-features -- -D warnings"
        );
    }
}
