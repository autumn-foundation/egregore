//! Egregore's CI and release tasks, written with [smop](https://docs.rs/smop).
//!
//! Every GitHub Actions job runs one of these tasks, so a contributor runs
//! exactly what CI runs: `cargo xtask lint`, `cargo xtask test --config nova`,
//! and so on. `cargo xtask --help` lists the tasks; ADR 0010 records why.
//!
//! The argument lists are built by plain functions in [`plan`] and
//! [`release`], which carry the unit tests. The functions here only run them.

mod changelog;
mod merge_trial;
mod plan;
mod release;
mod rerun;
mod verus;

use std::path::{Path, PathBuf};
use std::time::Instant;

use smop::cli::{Parser, Subcommand, clap};
use smop::{Context, Result, fs, path, script, sh};

use crate::plan::TestConfig;

/// `cargo xtask`: Egregore's CI and release tasks.
#[derive(Debug, Parser)]
#[command(
    name = "cargo xtask",
    bin_name = "cargo xtask",
    about = "Egregore's CI and release tasks. Each CI job runs one of these."
)]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Check formatting of every workspace member (`--fix` rewrites instead).
    Fmt {
        /// Rewrite files instead of checking them.
        #[arg(long)]
        fix: bool,
    },
    /// Clippy over every target and feature, warnings denied.
    Clippy,
    /// CI's `fmt + clippy` job: fmt check, clippy, and xtask's own tests.
    Lint,
    /// CI's `test` job: `cargo test --all-targets` for each feature config.
    ///
    /// With no `--config`, runs all four configs in CI's matrix order.
    /// Arguments after `--` go to the test binaries (a filter, say).
    Test {
        /// A feature config to test; repeat for several.
        #[arg(long = "config", value_enum)]
        configs: Vec<TestConfig>,
        /// Test threads per binary. CI uses 4; see `plan::DEFAULT_TEST_THREADS`.
        #[arg(long, default_value_t = plan::DEFAULT_TEST_THREADS)]
        test_threads: u32,
        /// Extra arguments for the test binaries.
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// Same-commit rerun protocol: run one config's tests N times, each in a
    /// different shuffled order, and report every test whose verdict ever
    /// failed, with its fail rate and the seeds that replay it.
    ///
    /// Fails if any run failed. See `docs/ci/test-health.md`.
    Rerun {
        /// The feature config to rerun.
        #[arg(long = "config", value_enum, default_value_t = TestConfig::Default)]
        config: TestConfig,
        /// Number of runs.
        #[arg(long, default_value_t = rerun::DEFAULT_RUNS)]
        runs: u32,
        /// Test threads per binary. CI uses 4; see `plan::DEFAULT_TEST_THREADS`.
        #[arg(long, default_value_t = plan::DEFAULT_TEST_THREADS)]
        test_threads: u32,
        /// The shuffle seed of the first run; run i uses `first_seed + i`.
        #[arg(long, default_value_t = 1)]
        first_seed: u64,
        /// Extra arguments for the test binaries (a filter, say).
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// CI's cold query-latency budget gate (issue #255), on a release build.
    QueryLatency,
    /// CI's structural query budget + scaling gate (issue #120), then the
    /// time-to-first-citable-answer gate (issue #57) on its own.
    QueryBudget,
    /// CI's `store` job, on release builds: the memory and open-time budget of
    /// `src/engine/store` on a scan of this repository, the comparison of that
    /// scan with `eg scan`, and the memory and time of the tools. The tests of
    /// `src/engine` are in the `test` task.
    Store,
    /// CI's `proofs` job: verify the Verus proofs in `formal/verus`.
    ///
    /// Downloads the pinned Verus release (about 500 MB, Linux x86-64). Set
    /// `VERUS` to a local `verus` binary to skip that.
    Verus,
    /// Everything the CI workflow runs on a pull request, one job after another.
    Ci,
    /// Orient in this repository with eg: scan it and print the orientation map.
    ///
    /// Builds the release `eg` (unless `--eg` names one), scans the repository
    /// root into `target/egregore/self.graph.jsonl` (honoring `egregore.toml`),
    /// and prints `eg query orient --depth 2`. Query the graph afterwards with
    /// `--graph target/egregore/self.graph.jsonl`; see CLAUDE.md.
    Orient {
        /// An `eg` binary to use instead of building one (an `edge` release,
        /// say).
        #[arg(long)]
        eg: Option<PathBuf>,
    },
    /// Say whether a pull request would merge by itself on green, and stamp it.
    ///
    /// littleguy and zerg run this for each pull request. It never merges:
    /// ADR `low-risk-prs-merge-themselves` describes the trial. With
    /// `--range` it judges a local change and only prints the answer.
    MergeTrial(merge_trial::Args),
    /// Build the release `eg` into `dist/` with its SHA-256 file.
    Dist {
        /// The asset name. Defaults to `eg-<host triple>`.
        #[arg(long)]
        asset: Option<String>,
    },
    /// Print the entries in `changelog.d/` as one section of the changelog.
    ///
    /// With `--release-on`, move them to `CHANGELOG.md` as the section of the
    /// version in `Cargo.toml`. See `docs/ci/releasing.md`.
    Changelog {
        /// The date of the release, as `YYYY-MM-DD`.
        #[arg(long, value_name = "DATE")]
        release_on: Option<String>,
    },
    /// Check that a `v*` tag is the version in `Cargo.toml` and has notes in
    /// `CHANGELOG.md`, and print the notes.
    ReleaseNotes {
        /// The tag. Defaults to `$GITHUB_REF_NAME`.
        #[arg(long)]
        tag: Option<String>,
    },
    /// Publish `dist/` as a GitHub release with `gh` (needs `GH_TOKEN`).
    Publish {
        #[command(subcommand)]
        target: PublishTarget,
    },
}

#[derive(Debug, Subcommand)]
enum PublishTarget {
    /// Replace the `edge` prerelease with this build of trunk.
    Edge {
        /// The commit the release points at. Defaults to `$GITHUB_SHA`.
        #[arg(long)]
        sha: Option<String>,
    },
    /// Publish the release for a `v*` tag that already exists.
    Version {
        /// The tag. Defaults to `$GITHUB_REF_NAME`.
        #[arg(long)]
        tag: Option<String>,
    },
}

fn main() {
    script::main(|| {
        let _interrupt = script::guard()?;
        let cli = Cli::parse();
        let root = path::workspace_root()?;
        run(cli.task, &root)
    })
}

fn run(task: Task, root: &Path) -> Result<()> {
    match task {
        Task::Fmt { fix } => fmt(root, fix),
        Task::Clippy => clippy(root),
        Task::Lint => lint(root),
        Task::Test {
            configs,
            test_threads,
            extra,
        } => test(root, &configs, test_threads, &extra),
        Task::Rerun {
            config,
            runs,
            test_threads,
            first_seed,
            extra,
        } => rerun_protocol(root, config, runs, test_threads, first_seed, &extra),
        Task::QueryLatency => query_latency(root),
        Task::QueryBudget => query_budget(root),
        Task::Store => store(root),
        Task::Verus => verus::check(root),
        Task::Ci => {
            lint(root)?;
            test(root, &[], plan::DEFAULT_TEST_THREADS, &[])?;
            store(root)?;
            verus::check(root)?;
            query_latency(root)?;
            query_budget(root)
        }
        Task::Orient { eg } => orient(root, eg),
        Task::MergeTrial(args) => merge_trial::run(&args),
        Task::Dist { asset } => dist(root, asset),
        Task::Changelog { release_on: None } => {
            println!("{}", changelog::unreleased(root)?);
            Ok(())
        }
        Task::Changelog {
            release_on: Some(date),
        } => changelog::release(root, &crate_version(root)?, &date),
        Task::ReleaseNotes { tag } => {
            let tag = arg_or_env(tag, "GITHUB_REF_NAME")?;
            println!("{}", release_notes(root, &tag)?);
            Ok(())
        }
        Task::Publish { target } => publish(root, target),
    }
}

fn cargo(root: &Path, args: &[String]) -> Result<()> {
    sh::cargo().args(args).dir(root).echo().run()
}

fn fmt(root: &Path, fix: bool) -> Result<()> {
    cargo(root, &plan::fmt_args(fix))
}

fn clippy(root: &Path) -> Result<()> {
    cargo(root, &plan::clippy_args())
}

fn lint(root: &Path) -> Result<()> {
    fmt(root, false)?;
    clippy(root)?;
    cargo(root, &plan::xtask_self_test_args())
}

fn test(root: &Path, configs: &[TestConfig], threads: u32, extra: &[String]) -> Result<()> {
    for config in plan::configs_or_all(configs) {
        script::timed(&format!("test ({})", config.name()), || {
            cargo(root, &plan::test_args(config, threads, extra))
        })?;
    }
    Ok(())
}

fn rerun_protocol(
    root: &Path,
    config: TestConfig,
    runs: u32,
    threads: u32,
    first_seed: u64,
    extra: &[String],
) -> Result<()> {
    let built = sh::cargo()
        .args(rerun::build_args(config))
        .dir(root)
        .echo()
        .capture()?;
    let binaries = rerun::executables(built.stderr());
    if binaries.is_empty() {
        smop::anyhow::bail!("`cargo test --no-run` reported no test binary");
    }
    let mut tally = rerun::Tally::default();
    for run in 0..runs {
        let seed = first_seed + u64::from(run);
        let start = Instant::now();
        let mut succeeded = true;
        let mut stdout = String::new();
        for binary in &binaries {
            let output = sh::cmd(root.join(binary))
                .args(rerun::libtest_args(threads, seed, extra))
                .env(rerun::UNSTABLE_LIBTEST_ENV, "1")
                .env("CARGO_MANIFEST_DIR", root)
                .dir(root)
                .output_raw()?;
            succeeded &= output.status.success();
            stdout.push_str(&String::from_utf8_lossy(&output.stdout));
        }
        tally.record(seed, &stdout, succeeded);
        eprintln!(
            "rerun {}/{runs} ({}) seed={seed}: {} in {:.0}s",
            run + 1,
            config.name(),
            if succeeded { "ok" } else { "FAILED" },
            start.elapsed().as_secs_f64()
        );
    }
    print!("{}", tally.report());
    if tally.any_failure() {
        smop::anyhow::bail!("the rerun protocol saw failures; see the report above");
    }
    Ok(())
}

fn target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from)
}

fn egregore_bin(root: &Path, profile: &str) -> PathBuf {
    target_dir(root)
        .join(profile)
        .join(format!("egregore{}", std::env::consts::EXE_SUFFIX))
}

fn store(root: &Path) -> Result<()> {
    cargo(root, &plan::store_budget_args())?;
    cargo(root, &plan::store_parity_args())?;
    cargo(root, &plan::store_tools_args())
}

fn query_latency(root: &Path) -> Result<()> {
    // The budget is a product-latency promise, so it is measured on the
    // optimised binary: an unoptimised build runs the embedded engine's index
    // load and WAL replay several times slower and would gate compiler
    // settings rather than the code.
    cargo(root, &plan::release_build_args())?;
    // Full two-source gate (issue #255): 11 cold samples each of
    // `eg query symbol` against --graph <JSONL> and --data-dir <embedded
    // store> on the pinned reference corpus (corpus/query_latency_corpus.json,
    // ~10k records). Fails when any source p50 exceeds the 2s budget.
    sh::cmd(egregore_bin(root, "release"))
        .args(["audit", "query-latency"])
        .dir(root)
        .echo()
        .run()
}

fn query_budget(root: &Path) -> Result<()> {
    // The benchmark records a ripgrep baseline for the equivalent symbol
    // lookup; without rg on PATH the baseline is an explicit skip, but the
    // reference run should measure it. CI installs rg before this task.
    if path::which("rg").is_err() {
        eprintln!("warning: rg is not on PATH; the ripgrep baseline will be skipped");
    }
    cargo(root, &plan::debug_build_args())?;
    // Full gate (issue #120): cold+warm `eg query symbol` / `eg query file` /
    // `eg query drift` against 1x and 10x fixture stores
    // (corpus/query_budget_corpus.json, ~10k / ~100k records), plus the
    // ripgrep baseline. Fails when the cold symbol 10x/1x p50 ratio exceeds
    // 2.0x (the scaling assertion); the absolute p95 budget is advisory.
    sh::cmd(egregore_bin(root, "debug"))
        .args(["audit", "query-budget"])
        .dir(root)
        .echo()
        .run()?;
    // The time-to-first-citable-answer gate (issue #57) on the same debug
    // binary: the manifest's 2s warm-p95 budget, measured with nothing else
    // running. See `plan::symbol_latency_args`.
    sh::cmd(egregore_bin(root, "debug"))
        .args(plan::symbol_latency_args())
        .dir(root)
        .echo()
        .run()
}

fn orient(root: &Path, eg: Option<PathBuf>) -> Result<()> {
    let eg = if let Some(eg) = eg {
        eg
    } else {
        cargo(root, &plan::orient_build_args())?;
        target_dir(root)
            .join("release")
            .join(format!("eg{}", std::env::consts::EXE_SUFFIX))
    };
    let graph = target_dir(root).join(plan::ORIENT_GRAPH);
    if let Some(parent) = graph.parent() {
        fs::create_dir_all(parent)?;
    }
    let graph = graph
        .to_str()
        .context("the target directory path is not UTF-8")?
        .to_owned();
    script::timed("eg scan", || {
        sh::cmd(&eg)
            .args(plan::orient_scan_args(&graph))
            .dir(root)
            .echo()
            .run()
    })?;
    sh::cmd(&eg)
        .args(plan::orient_map_args(&graph))
        .dir(root)
        .run()?;
    println!("\ngraph: {graph}");
    println!(
        "next: eg query <lane> ... --graph {graph} (lanes: eg query --help; CLAUDE.md lists the common ones)"
    );
    Ok(())
}

fn dist(root: &Path, asset: Option<String>) -> Result<()> {
    let asset = if let Some(asset) = asset {
        asset
    } else {
        let rustc = sh::cmd("rustc").args(["-vV"]).dir(root).output()?;
        let host = release::host_triple(&rustc).context("`rustc -vV` printed no host")?;
        release::default_asset(host, std::env::consts::EXE_SUFFIX)
    };
    cargo(root, &plan::strings(&release::BUILD_ARGS))?;

    let built = target_dir(root)
        .join("release")
        .join(format!("eg{}", std::env::consts::EXE_SUFFIX));
    let dist = root.join(release::DIST_DIR);
    fs::create_dir_all(&dist)?;
    let shipped = dist.join(&asset);
    fs::remove_if_exists(&shipped)?;
    fs::copy(&built, &shipped)?;
    let checksum = release::write_checksum(&dist, &asset)?;
    println!("{}", checksum.trim_end());

    sh::cmd(&shipped).arg("--version").dir(root).echo().run()
}

fn crate_version(root: &Path) -> Result<String> {
    let manifest = fs::read_string(root.join("Cargo.toml"))?;
    release::crate_version(&manifest)
        .map(str::to_owned)
        .context("Cargo.toml has no `[package]` version")
}

fn release_notes(root: &Path, tag: &str) -> Result<String> {
    let version = crate_version(root)?;
    let changelog = fs::read_string(root.join("CHANGELOG.md"))?;
    release::notes_for_tag(tag, &version, &changelog)
}

fn publish(root: &Path, target: PublishTarget) -> Result<()> {
    let assets = release::dist_assets(&root.join(release::DIST_DIR))?;
    match target {
        PublishTarget::Edge { sha } => {
            let sha = arg_or_env(sha, "GITHUB_SHA")?;
            // A first run has no edge release to delete; that is fine.
            let deleted = sh::cmd("gh")
                .args(release::edge_delete_args())
                .dir(root)
                .echo()
                .success()?;
            if !deleted {
                eprintln!("note: no edge release to delete");
            }
            sh::cmd("gh")
                .args(release::edge_create_args(&sha, &assets))
                .dir(root)
                .echo()
                .run()
        }
        PublishTarget::Version { tag } => {
            let tag = arg_or_env(tag, "GITHUB_REF_NAME")?;
            let notes = release_notes(root, &tag)?;
            sh::cmd("gh")
                .args(release::version_create_args(&tag, &notes, &assets))
                .dir(root)
                .echo()
                .run()
        }
    }
}

fn arg_or_env(value: Option<String>, var: &str) -> Result<String> {
    value.map_or_else(
        || std::env::var(var).with_context(|| format!("pass the value or set ${var}")),
        Ok,
    )
}
