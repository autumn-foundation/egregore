//! The memory and open-time budget of the new store, on a scan of this
//! repository.
//!
//! `cargo xtask store` runs this in release mode. One process reads the
//! repository into a new store, once more with a new extractor, which must add
//! no version, and saves. Then another process opens the store, waits until
//! the allocator has given memory back, and reports.
//!
//! The repository grows, and so do these numbers. When one passes its limit,
//! compare it with the count of nodes and edges first.

use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::{Store, ValidTime};

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// Memory of a process that only has the store open. It was 369 MB on
/// 2026-12-27 with 180,290 edges, and 449 MB on 2026-12-30 with 204,980. The old
/// layout takes 1,593 MB for a scan of the first size.
const MEMORY_MB: u64 = 520;
/// The most memory of the process that scans, with the store open. It was
/// 982 MB on 2026-12-27. `eg scan` takes 3.4 GB, with no store.
const SCAN_MEMORY_MB: u64 = 1_300;
/// Time to open the store. It was 1.6 s on 2026-12-27, on 4 cores. The rest is
/// room for a slow CI runner. The old layout takes 17.3 s.
const OPEN: Duration = Duration::from_secs(5);
/// `eg` is quiet for this long before the ADR reads its memory.
const SETTLE: Duration = Duration::from_secs(12);

/// A line of `/proc/self/status` in MB, where Linux tells it. `VmRSS` is the
/// memory of this process now, `VmHWM` the most that it had.
fn memory_mb(line: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix(line))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

fn within(what: &str, memory: Option<u64>, limit: u64) -> bool {
    let Some(memory) = memory else {
        return true;
    };
    println!("{what}: {memory} MB, budget {limit} MB");
    memory <= limit
}

/// Opens the store in this process, and fails past the budget.
fn open(dir: &Path) -> Outcome<()> {
    let start = Instant::now();
    let store = Store::open(dir)?;
    let time = start.elapsed();
    std::thread::sleep(SETTLE);
    println!(
        "open: {} ms, budget {} ms",
        time.as_millis(),
        OPEN.as_millis()
    );
    let fits = within("memory at rest", memory_mb("VmRSS"), MEMORY_MB);
    let totals = store.totals();
    println!("{} nodes, {} edges", totals.nodes, totals.edges);
    if time > OPEN || !fits {
        return Err("the store is over its budget".into());
    }
    Ok(())
}

fn load(dir: &Path) -> Outcome<()> {
    let store = Store::open(dir)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repository = Repository::of(root, None);
    let start = Instant::now();
    let mut extractor = Extractor::new(&store, repository.clone());
    let first = extractor.scan(root, ValidTime::now())?;
    println!(
        "scan: {} files in {} ms",
        first.files,
        start.elapsed().as_millis()
    );
    let fits = within(
        "most memory of the scan",
        memory_mb("VmHWM"),
        SCAN_MEMORY_MB,
    );
    let start = Instant::now();
    extractor.scan(root, ValidTime::now())?;
    println!("same scan again: {} ms", start.elapsed().as_millis());
    drop(extractor);
    let start = Instant::now();
    let second = Extractor::new(&store, repository).scan(root, ValidTime::now())?;
    println!(
        "and with a new extractor: {} ms",
        start.elapsed().as_millis()
    );
    if second.at.is_some() {
        return Err(format!("the same scan again added versions: {second:?}").into());
    }
    store.save()?;
    if fits {
        Ok(())
    } else {
        Err("the scan is over its budget".into())
    }
}

fn run() -> Outcome<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let [mode, dir] = arguments.as_slice()
        && mode == "open"
    {
        return open(Path::new(dir));
    }
    let dir = tempfile::tempdir()?;
    load(dir.path())?;
    // Another process, so the memory of the scan does not count.
    let status = Command::new(std::env::current_exe()?)
        .arg("open")
        .arg(dir.path())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err("the open failed".into())
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
