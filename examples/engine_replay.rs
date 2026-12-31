//! Reads the commits of a repository into a new store, and reports.
//!
//! `cargo run --release --example engine_replay -- DIR [NEWEST]`
//!
//! `--digest` after `NEWEST` prints one hash of what the store holds after each
//! commit instead. Two builds that print the same hash wrote the same history.

use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::{NodeLabel, Store, StoreError, Value};

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// `eg` is quiet for this long before the ADR reads its memory.
const SETTLE: Duration = Duration::from_secs(12);

/// `VmRSS` is the memory of this process now, `VmHWM` the most that it had.
fn memory_mb(line: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix(line))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

fn run(root: &Path, newest: Option<usize>) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let start = Instant::now();
    let mut extractor = Extractor::new(&store, Repository::of(root, None));
    let mut first = Duration::ZERO;
    let done = extractor.replay(root, newest, |_| {
        if first.is_zero() {
            first = start.elapsed();
        }
        true
    })?;
    let all = start.elapsed();
    println!(
        "{} commits in {all:?}, the first in {first:?}",
        done.written
    );
    println!("most memory: {:?} MB", memory_mb("VmHWM"));
    drop(extractor);
    store.save()?;
    drop(store);
    let start = Instant::now();
    let store = Store::open(dir.path())?;
    println!("open: {:?}, {:?}", start.elapsed(), store.totals());
    std::thread::sleep(SETTLE);
    println!("memory after the open: {:?} MB", memory_mb("VmRSS"));
    let start = Instant::now();
    store.save()?;
    println!("save with nothing new: {:?}", start.elapsed());
    Ok(())
}

/// Feeds all that the store holds of `repository` now, with the past of each
/// node, into `hash`.
fn feed(
    store: &Store,
    repository: &Repository,
    hash: &mut blake3::Hasher,
) -> Result<(), StoreError> {
    let root = repository.node();
    let repo = Value::from(root.key.as_str());
    let mut seen = std::collections::BTreeSet::from([root]);
    for label in [
        NodeLabel::Candidates,
        NodeLabel::Outside,
        NodeLabel::Import,
        NodeLabel::Ingest,
        NodeLabel::Commit,
    ] {
        seen.extend(store.with(label, "repo", &repo)?);
    }
    let mut open: Vec<_> = seen.iter().cloned().collect();
    while let Some(node) = open.pop() {
        let mut links = store.links(&node)?;
        links.sort();
        for link in links {
            hash.update(format!("{link:?} {:?}\n", store.edge(&link)?).as_bytes());
            if seen.insert(link.target.clone()) {
                open.push(link.target);
            }
        }
        hash.update(format!("{node:?} {:?}\n", store.history(&node)?).as_bytes());
    }
    hash.update(format!("{:?}\n", store.totals()).as_bytes());
    Ok(())
}

fn digest(root: &Path, newest: Option<usize>) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let repository = Repository::of(root, None);
    let mut hash = blake3::Hasher::new();
    let mut fed = Ok(());
    let done = Extractor::new(&store, repository.clone()).replay(root, newest, |_| {
        fed = feed(&store, &repository, &mut hash);
        fed.is_ok()
    })?;
    fed?;
    feed(&store, &repository, &mut hash)?;
    println!("{} commits, digest {}", done.written, hash.finalize());
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(root) = args.next() else {
        eprintln!("usage: replay DIR [NEWEST] [--digest]");
        return ExitCode::FAILURE;
    };
    let newest = args.next().and_then(|newest| newest.parse().ok());
    let run = if args.next().as_deref() == Some("--digest") {
        digest
    } else {
        run
    };
    match run(Path::new(&root), newest) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
