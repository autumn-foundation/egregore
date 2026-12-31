//! `cargo xtask merge-trial`: stamp a pull request with whether it would
//! merge by itself on green. It never merges anything.
//!
//! littleguy and zerg run this task from their own workflow, on
//! `pull_request_target`, so one implementation judges each repository. That
//! trigger takes the workflow and this tool from trusted branches. The pull
//! request itself is only read, as Git objects. ADR
//! `low-risk-prs-merge-themselves` records why.

mod config;
mod patch;
mod rule;

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use smop::anyhow::{bail, ensure};
use smop::cli::clap;
use smop::{Context, Result, fs, sh};

use config::Config;
use patch::Patch;
use rule::{Facts, mostly_deletes, would_merge};

/// The name of the commit status.
const STATUS: &str = "eg risk (trial)";
/// The release with the newest `eg`. A numbered release replaces it when one
/// exists; until then each stamp names the checksum of its `eg`.
const RELEASE: &str = "edge";
const RELEASE_REPO: &str = "autumn-foundation/egregore";
const ASSET: &str = "eg-x86_64-unknown-linux-gnu";
/// Tries to download `eg`. A push to trunk deletes the edge release and makes
/// it again, so one try can meet the gap.
const TRIES: u32 = 4;
/// GitHub refuses a longer description of a status.
const MAX_DESCRIPTION: usize = 140;

/// The arguments of `cargo xtask merge-trial`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The repository with the change.
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    /// Judge `BASE..HEAD` of a local clone, and only print the answer.
    #[arg(long, conflicts_with = "event", required_unless_present = "event")]
    range: Option<String>,
    /// The payload of a `pull_request_target` event. Stamps that pull request.
    #[arg(long)]
    event: Option<PathBuf>,
    /// An `eg` to use instead of the edge release.
    #[arg(long)]
    eg: Option<PathBuf>,
    /// Rules to use instead of `.github/merge-trial.toml` at the base.
    #[arg(long, conflicts_with = "event")]
    rules: Option<PathBuf>,
}

/// The parts of the event that the task reads.
#[derive(Debug, Deserialize)]
struct Event {
    pull_request: PullRequest,
    repository: Repository,
}

#[derive(Debug, Deserialize)]
struct PullRequest {
    number: u64,
    base: Side,
    head: Side,
}

#[derive(Debug, Deserialize)]
struct Side {
    sha: String,
    #[serde(rename = "ref")]
    branch: String,
    /// `null` when the fork is gone.
    repo: Option<Repository>,
}

#[derive(Debug, Deserialize)]
struct Repository {
    full_name: String,
    default_branch: String,
}

impl Event {
    /// Why the pull request is not an ordinary one of this repository.
    fn outside(&self) -> Option<String> {
        let pr = &self.pull_request;
        let from = pr.head.repo.as_ref().map(|repo| repo.full_name.as_str());
        if from != Some(self.repository.full_name.as_str()) {
            return Some("comes from a fork".to_owned());
        }
        (pr.base.branch != self.repository.default_branch)
            .then(|| format!("goes to the branch {}", pr.base.branch))
    }
}

/// The answer of `eg risk --format json`, as far as the rule needs it.
#[derive(Debug, Deserialize)]
struct Envelope {
    result: Risk,
}

#[derive(Debug, Deserialize)]
struct Risk {
    level: String,
    score: Option<u8>,
    size: Size,
}

#[derive(Debug, Deserialize)]
struct Size {
    production_lines_added: u64,
}

/// What the task says about one change.
#[derive(Debug, PartialEq, Eq)]
struct Verdict {
    merge: bool,
    level: String,
    score: Option<u8>,
    lines: u64,
    /// Why the change waits for the owner, in short.
    holds: Vec<String>,
}

/// Judges one change. `outside` says why it is not an ordinary one.
fn judge(risk: Risk, patch: &Patch, config: &Config, outside: Option<String>) -> Result<Verdict> {
    let lines = risk.size.production_lines_added;
    let cap = config.max_production_lines;
    let categories = config.matches(patch)?;
    let tests_lost = tests_lost(patch);
    let removed = removed_code(patch);
    let facts = Facts {
        low: risk.level == "low",
        lines,
        cap,
        category: !categories.is_empty(),
        tests_lost: tests_lost > 0,
        mostly_deletes: mostly_deletes(removed, lines),
        outside: outside.is_some(),
    };
    let mut holds: Vec<String> = categories
        .into_iter()
        .map(|found| format!("{} ({})", found.name, found.place))
        .collect();
    if facts.tests_lost {
        holds.push(format!("removes {tests_lost} more tests than it adds"));
    }
    if facts.mostly_deletes {
        holds.push(format!("mostly deletes code ({removed} lines)"));
    }
    if !facts.low {
        holds.push(format!("eg risk says {}", risk.level));
    }
    if lines > cap {
        holds.push(format!("adds more than {cap} production lines"));
    }
    holds.extend(outside);
    Ok(Verdict {
        merge: would_merge(facts),
        level: risk.level,
        score: risk.score,
        lines,
        holds,
    })
}

/// The tests that the change removes beyond those that it adds.
fn tests_lost(patch: &Patch) -> u64 {
    let count = |added| {
        let tests = patch
            .lines
            .iter()
            .filter(|line| line.added == added && is_test_attribute(&line.path, &line.text));
        u64::try_from(tests.count()).unwrap_or(u64::MAX)
    };
    count(false).saturating_sub(count(true))
}

/// `#[test]`, `#[tokio::test(...)]` and the like in a Rust file.
fn is_test_attribute(path: &str, text: &str) -> bool {
    let Some(attribute) = text.trim_start().strip_prefix("#[") else {
        return false;
    };
    let name = attribute.split(['(', ']']).next().unwrap_or_default();
    path.rsplit('.').next() == Some("rs") && name.rsplit("::").next() == Some("test")
}

/// Lines of shipped code that the change removes.
fn removed_code(patch: &Patch) -> u64 {
    let removed = patch
        .lines
        .iter()
        .filter(|line| !line.added && config::is_code(&line.path) && !config::is_test(&line.path));
    u64::try_from(removed.count()).unwrap_or(u64::MAX)
}

impl Verdict {
    /// The one line that GitHub shows beside the checks.
    fn description(&self) -> String {
        let text = if self.merge {
            format!("Would merge on green: low, {} lines", self.lines)
        } else {
            format!("Would hold: {}", self.holds.join("; "))
        };
        shorten(&text)
    }

    /// The page behind the status.
    fn summary(&self, eg: &str) -> String {
        let mut text = String::from(if self.merge {
            "## This pull request would merge by itself\n\nIt would still need a clean review of its last commit and every check green.\n\n"
        } else {
            "## This pull request would wait for its owner\n\n"
        });
        for hold in &self.holds {
            let _ = writeln!(text, "- `{}`", plain(hold));
        }
        let score = self
            .score
            .map_or_else(|| "no score".to_owned(), |score| format!("score {score}"));
        let _ = writeln!(
            text,
            "\n`eg risk`: {}, {score}, {} production lines added. `eg` {}.\n\nThis is a trial. Nothing merges by itself.",
            self.level,
            self.lines,
            plain(eg)
        );
        text
    }
}

/// Cuts `text` to what a status holds. The text comes from a pull request.
fn shorten(text: &str) -> String {
    let text = plain(text);
    if text.chars().count() <= MAX_DESCRIPTION {
        return text;
    }
    let mut short: String = text.chars().take(MAX_DESCRIPTION - 1).collect();
    short.push('…');
    short
}

/// `text` with nothing that Markdown or a terminal acts on inside a code span.
fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() || c == '`' { ' ' } else { c })
        .collect()
}

/// Runs the task.
pub fn run(args: &Args) -> Result<()> {
    if let Some(event) = &args.event {
        return stamp(args, event);
    }
    let range = args.range.as_deref().context("pass --range or --event")?;
    let (base, head) = range
        .split_once("..")
        .context("write the range as BASE..HEAD")?;
    let work = fs::temp_dir()?;
    let (eg, name) = find_eg(args, work.path())?;
    let verdict = assess(args, &eg, base, head, None)?;
    println!("{}", verdict.description());
    print!("{}", verdict.summary(&name));
    Ok(())
}

/// Judges the pull request of `event` and stamps its head commit.
///
/// A fault of the trial never fails the job: a red check would wake the agent
/// that wrote the change, and it could do nothing about it. The stamp says
/// that there is no answer instead.
fn stamp(args: &Args, event: &Path) -> Result<()> {
    let text = std::fs::read_to_string(event).with_context(|| format!("{}", event.display()))?;
    let event: Event = serde_json::from_str(&text).context("read the event")?;
    let head = &event.pull_request.head.sha;
    ensure!(is_sha(head), "bad commit id");
    let answer = judge_event(args, &event);
    let (description, summary) = match &answer {
        Ok((verdict, eg)) => (verdict.description(), verdict.summary(eg)),
        Err(error) => {
            println!("::warning::no verdict: {}", plain(&format!("{error:#}")));
            (
                "No verdict: the trial failed on this commit".to_owned(),
                format!("## No verdict\n\n`{}`\n", plain(&format!("{error:#}"))),
            )
        }
    };
    println!("{description}");
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(summary.as_bytes())?;
    }
    sh::cmd("gh")
        .args(["api", "--silent", "--method", "POST"])
        .arg(format!(
            "repos/{}/statuses/{head}",
            event.repository.full_name
        ))
        .args(["-f", "state=success", "-f", &format!("context={STATUS}")])
        .args(["-f", &format!("description={description}")])
        .args(["-f", &format!("target_url={}", run_url(&event.repository))])
        .run()
}

fn judge_event(args: &Args, event: &Event) -> Result<(Verdict, String)> {
    let pr = &event.pull_request;
    // The head of a pull request is not in a clone of the base.
    patch::git(
        &args.repo,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "origin",
            &format!("+refs/pull/{}/head:refs/merge-trial/head", pr.number),
        ],
    )?;
    let work = fs::temp_dir()?;
    let (eg, name) = find_eg(args, work.path())?;
    // The clone has the tip of the default branch checked out. The event names
    // an older base when the branch moved on after the last push.
    let verdict = assess(args, &eg, "HEAD", &pr.head.sha, event.outside())?;
    Ok((verdict, name))
}

fn assess(
    args: &Args,
    eg: &Path,
    base: &str,
    head: &str,
    outside: Option<String>,
) -> Result<Verdict> {
    let rules = match &args.rules {
        Some(path) => {
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?
        }
        None => patch::git(&args.repo, &["show", &format!("{base}:{}", config::PATH)])?,
    };
    let config = Config::parse(&rules)?;
    let patch = patch::read(&args.repo, base, head)?;
    let output = sh::cmd(eg)
        .arg("risk")
        .arg(&args.repo)
        .args(["--range", &format!("{base}..{head}"), "--format", "json"])
        .env_remove("GH_TOKEN")
        .output_raw()?;
    let text = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        bail!("eg risk: {}", text.trim());
    }
    let answer: Envelope = serde_json::from_str(&text).context("read the answer of eg risk")?;
    judge(answer.result, &patch, &config, outside)
}

/// The `eg` to run, and how to name it in a stamp.
fn find_eg(args: &Args, work: &Path) -> Result<(PathBuf, String)> {
    if let Some(eg) = &args.eg {
        return Ok((eg.clone(), "of this machine".to_owned()));
    }
    let mut tries = 1;
    while !download(work)? {
        ensure!(tries < TRIES, "could not download {ASSET} of {RELEASE}");
        tries += 1;
        std::thread::sleep(Duration::from_secs(30));
    }
    let eg = work.join(ASSET);
    let sum = smop::hash::sha256_file(&eg)?;
    let wanted = std::fs::read_to_string(work.join(format!("{ASSET}.sha256")))?;
    ensure!(
        wanted.split_whitespace().next() == Some(sum.as_str()),
        "{ASSET} does not have its published SHA-256"
    );
    sh::cmd("chmod").arg("+x").arg(&eg).run()?;
    Ok((eg, format!("{RELEASE}, SHA-256 {sum}")))
}

fn download(work: &Path) -> Result<bool> {
    sh::cmd("gh")
        .args(["release", "download", RELEASE, "--clobber"])
        .args(["--repo", RELEASE_REPO, "--pattern", &format!("{ASSET}*")])
        .arg("--dir")
        .arg(work)
        .success()
}

/// `true` for a full commit id, the only revision an event may name.
fn is_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The page of this run, which shows the summary.
fn run_url(repository: &Repository) -> String {
    let run = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
    format!(
        "https://github.com/{}/actions/runs/{run}",
        repository.full_name
    )
}

#[cfg(test)]
mod tests;
