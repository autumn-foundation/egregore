//! Reads the commits of a repository into a new store, and reports.
//!
//! `cargo run --release --example engine_replay -- DIR [NEWEST]`

use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::Store;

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
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(root) = args.next() else {
        eprintln!("usage: replay DIR [NEWEST]");
        return ExitCode::FAILURE;
    };
    let newest = args.next().and_then(|newest| newest.parse().ok());
    match run(Path::new(&root), newest) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
