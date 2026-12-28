//! Compares the answers of the tools with those of a scan of the same
//! repository, for a sample of its code.
//!
//! `cargo run --release -p egregore-tools --example compare -- COUNT DIR...`

#[path = "../tests/compare/mod.rs"]
mod compare;

use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use aletheia_egregore::scan_repository;
use compare::{Old, Outcome, others};
use egregore_extract::{Extractor, Repository};
use egregore_store::{Store, ValidTime};
use egregore_tools::{RadiusQuestion, blast_radius};

fn differences(root: &Path, count: usize) -> Outcome<usize> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    Extractor::new(&store, Repository::of(root, None)).scan(root, ValidTime::now())?;
    let graph = scan_repository(root)?;
    let old = Old::new(graph.records(), &store)?;
    let mut wrong = 0;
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
    let sample = old.sample(count.min(40));
    let found = [
        others::symbols(graph.records(), &store, count)?,
        others::browsing(graph.records(), &store)?,
        others::neighbors(graph.records(), &store, sample)?,
        others::searched_texts(graph.records(), &store)?,
    ];
    for difference in found.iter().flatten() {
        println!("{difference}");
        wrong += 1;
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
