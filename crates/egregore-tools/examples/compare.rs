//! Compares the answers of the tools with those of a scan of the same
//! repository, for a sample of its code.
//!
//! `cargo run --release -p egregore-tools --example compare -- COUNT DIR...`

#[path = "../tests/compare/mod.rs"]
mod compare;

use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use aletheia_egregore::redaction::redact_code_graph_nodes;
use aletheia_egregore::scan_repository;
use compare::{Old, Outcome, others};
use egregore_extract::{Extractor, Repository};
use egregore_store::{Store, ValidTime};
use egregore_tools::{RadiusQuestion, blast_radius};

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

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let count = args.next().and_then(|count| count.parse().ok());
    let mut good = true;
    for root in args {
        match differences(Path::new(&root), count.unwrap_or(50)) {
            Ok(wrong) => good &= wrong == 0,
            Err(error) => {
                eprintln!("error: {root}: {error}");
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
