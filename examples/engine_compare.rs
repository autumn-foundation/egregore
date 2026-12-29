//! Compares the answers of the tools with those of a scan of the same
//! repository, for a sample of its code.
//!
//! `cargo run --release --example engine_compare -- COUNT DIR...`
//!
//! With `ranges` before the count, it reads the newest COUNT commits instead,
//! and compares what changed between two of them with what `eg scan-history`
//! says.

#[path = "../tests/engine/tools/compare/mod.rs"]
mod compare;

use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use aletheia_egregore::GraphRecord;
use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::{Store, ValidTime};
use aletheia_egregore::engine::tools::{RadiusQuestion, blast_radius};
use aletheia_egregore::history::{
    HistoryWalk, HistoryWindow, ReplayMode, write_repository_history_jsonl_with_mode,
};
use aletheia_egregore::history_delta::materialize;
use aletheia_egregore::redaction::redact_code_graph_nodes;
use aletheia_egregore::scan_repository;
use compare::{Old, Outcome, others};

fn differences(root: &Path, count: usize) -> Outcome<usize> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    Extractor::new(&store, Repository::of(root, None)).scan(root, ValidTime::now())?;
    let mut records = scan_repository(root)?.records().to_vec();
    redact_code_graph_nodes(&mut records);
    let old = Old::new(&records, &store)?;
    let since = Instant::now();
    let found = [
        others::symbols(&records, &store, count)?,
        others::browsing(&records, &store)?,
        others::neighbors(&records, &store, old.sample(count.min(40)))?,
        others::searched_texts(&records, &store)?,
    ];
    let mut wrong = 0;
    for difference in found.iter().flatten() {
        println!("{difference}");
        wrong += 1;
    }
    println!("the other tools took {:?}", since.elapsed());
    let mut slowest = Duration::ZERO;
    let mut asked = 0;
    for handle in old.sample(count) {
        let start = Instant::now();
        let question = RadiusQuestion {
            handle,
            depth: None,
            repo: None,
        };
        blast_radius(&store, &question)?;
        slowest = slowest.max(start.elapsed());
        asked += 1;
        for difference in old.differences(&store, handle, 2)? {
            println!("{difference}");
            wrong += 1;
        }
    }
    println!(
        "{}: {asked} of {} asked, {wrong} different, slowest answer {slowest:?}",
        root.display(),
        old.handles.len()
    );
    Ok(wrong)
}

/// The memory that the old replay sorts in.
const RUN_BYTES: usize = 64 << 20;

/// What `eg scan-history --first-parent` writes.
fn old_history(root: &Path, newest: usize) -> Outcome<Vec<GraphRecord>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("history.jsonl");
    write_repository_history_jsonl_with_mode(
        root,
        None,
        &HistoryWindow::Count {
            max_commits: newest,
        },
        HistoryWalk::FirstParent,
        false,
        &file,
        RUN_BYTES,
        ReplayMode::UnitCached,
    )?;
    let mut records = Vec::new();
    for line in std::fs::read_to_string(file)?.lines() {
        records.push(serde_json::from_str(line)?);
    }
    Ok(materialize(records))
}

fn range_differences(root: &Path, newest: usize) -> Outcome<usize> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let start = Instant::now();
    Extractor::new(&store, Repository::of(root, None)).replay(root, Some(newest), |_| true)?;
    println!("{}: replayed in {:?}", root.display(), start.elapsed());
    let mut commits = Vec::new();
    store.visit("MATCH (c:Commit) RETURN c", &[], |commit| {
        let sha = commit.stored.text("sha").unwrap_or_default().to_owned();
        commits.push((commit.stored.integer("time"), sha));
    })?;
    commits.sort_unstable();
    let shas: Vec<String> = commits.into_iter().map(|(_, sha)| sha).collect();
    // Each commit, and a range from each one to the end.
    let steps = shas.windows(2).map(|two| (two[0].clone(), two[1].clone()));
    let last = shas.last().cloned().unwrap_or_default();
    let to_last = shas.iter().rev().skip(1).step_by(4);
    let to_last = to_last.map(|sha| (sha.clone(), last.clone()));
    let mut ranges: Vec<(String, String)> = steps.chain(to_last).collect();
    ranges.sort_unstable();
    ranges.dedup();
    let records = old_history(root, newest)?;
    let wrong = others::ranges(&records, &store, &ranges)?;
    for difference in &wrong {
        println!("{difference}");
    }
    let (asked, wrong) = (ranges.len(), wrong.len());
    println!("{}: {asked} ranges, {wrong} different", root.display());
    Ok(wrong)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).peekable();
    let ranges = args.next_if(|arg| arg == "ranges").is_some();
    let count = args.next().and_then(|count| count.parse().ok());
    let mut good = true;
    for root in args {
        let root = Path::new(&root);
        let found = if ranges {
            range_differences(root, count.unwrap_or(20))
        } else {
            differences(root, count.unwrap_or(50))
        };
        match found {
            Ok(wrong) => good &= wrong == 0,
            Err(error) => {
                eprintln!("error: {}: {error}", root.display());
                good = false;
            }
        }
    }
    if good {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
