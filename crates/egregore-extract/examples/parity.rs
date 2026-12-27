//! Compares the extractor with a scan of the same repository.
//!
//! `cargo run --release -p egregore-extract --example parity -- DIR...`

#[path = "../tests/parity/mod.rs"]
mod parity;

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use aletheia_egregore::scan_repository;
use egregore_extract::{Extractor, Repository};
use egregore_store::{Store, ValidTime};

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

fn compare(root: &Path) -> Outcome<bool> {
    let repository = Repository::of(root, None);
    let node = repository.node();
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let start = Instant::now();
    let report = Extractor::new(&store, repository).scan(root, ValidTime::now())?;
    println!("extractor: {:?}, {report:?}", start.elapsed());
    let start = Instant::now();
    let graph = scan_repository(root)?;
    println!("scan: {:?}", start.elapsed());
    println!("{}", root.display());
    println!(
        "{:<18} {:>8} {:>8} {:>8} {:>8}",
        "", "same", "beyond", "missing", "extra"
    );
    let mut equal = true;
    for topic in parity::compare(&graph, &store, &node)? {
        println!("{topic}");
        equal &= topic.agrees();
    }
    Ok(equal)
}

fn main() -> ExitCode {
    let mut equal = true;
    for root in std::env::args().skip(1) {
        match compare(Path::new(&root)) {
            Ok(same) => equal &= same,
            Err(error) => {
                eprintln!("error: {root}: {error}");
                equal = false;
            }
        }
    }
    if equal {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
