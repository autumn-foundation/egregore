//! The memory and open-time budget of the store, on one fixed scan.
//!
//! `cargo xtask store` runs this in release mode. It writes a generated scan
//! with the counts that ADR `the-database-is-the-engine` measured on this
//! repository: 23,517 symbols, 39,248 proven calls, 1,073 candidate sets and
//! about 190,000 edges. The scan is always the same. Then a new process opens
//! the store, waits until the allocator has given memory back, and reports.
//!
//! It also checks that the same scan again adds no version.

use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use egregore_store::{
    Batch, EdgeLabel, EdgeRef, NodeLabel, NodeRef, Properties, Receipt, Store, ValidTime, Value,
};

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// Memory of a process that only has the store open. It was 372 MB on
/// 2026-12-27. The old layout takes 1,593 MB for a scan of this size.
const MEMORY_MB: u64 = 450;
/// Time to open the store. It was 1.7 s on 2026-12-27, on 4 cores. The rest is
/// room for a slow CI runner. The old layout takes 17.3 s.
const OPEN: Duration = Duration::from_secs(5);
/// `eg` is quiet for this long before the ADR reads its memory.
const SETTLE: Duration = Duration::from_secs(12);

const FILES: u64 = 1_300;
const SYMBOLS: u64 = 23_517;
const OUTSIDE: u64 = 4_000;
const SETS: u64 = 1_073;

/// The links of the scan: how many, and what they join.
const LINKS: [(EdgeLabel, u64); 6] = [
    (EdgeLabel::Calls, 39_248),
    (EdgeLabel::MayCall, 38_000),
    (EdgeLabel::Candidate, 10_210),
    (EdgeLabel::UsesOutside, 40_000),
    (EdgeLabel::References, 25_000),
    (EdgeLabel::Mentions, 10_000),
];

/// A fixed number for `n` that looks random (`SplitMix64`).
const fn mix(n: u64) -> u64 {
    let n = n.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let n = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let n = (n ^ (n >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    n ^ (n >> 31)
}

fn key(kind: u64, n: u64) -> String {
    format!("{:016x}{:016x}", mix(n * 16 + kind), mix(n))
}

fn file(n: u64) -> NodeRef {
    NodeRef::new(NodeLabel::File, key(1, n))
}

fn symbol(n: u64) -> NodeRef {
    NodeRef::new(NodeLabel::Symbol, key(2, n))
}

fn outside(n: u64) -> NodeRef {
    NodeRef::new(NodeLabel::Outside, key(3, n))
}

fn set(n: u64) -> NodeRef {
    NodeRef::new(NodeLabel::Candidates, key(4, n))
}

fn path(file: u64) -> String {
    format!("egregore/src/area_{}/module_{file}.rs", file % 40)
}

fn symbol_content(n: u64) -> Properties {
    let short = format!("resolve_part_{n}");
    let mut properties = Properties::from([
        (
            "name",
            Value::from(format!("crate::area::module::Type::{short}")),
        ),
        (
            "signature",
            Value::from(format!(
                "pub fn {short}(&self, input: &Input_{}, limit: usize) -> Result<Output>",
                mix(n) % 500
            )),
        ),
        ("short_name", Value::from(short)),
        ("path", Value::from(path(n % FILES))),
        ("kind", Value::from("function")),
        ("visibility", Value::from("public")),
        ("body_hash", Value::from(key(5, n))),
        (
            "complexity",
            Value::from(i64::try_from(mix(n) % 40).unwrap_or(0)),
        ),
    ]);
    if n.is_multiple_of(2) {
        let doc = format!("Resolves part {n} of the input, up to the limit. ").repeat(3);
        properties.insert("doc", Value::from(doc));
    }
    properties
}

/// Writes the scan: each file with its symbols, then the links.
fn write(store: &Store) -> Outcome<Receipt> {
    let at = ValidTime::from_seconds(1_760_000_000);
    let mut total = Receipt::default();
    let mut apply = |batch: &Batch| -> Outcome<()> {
        let receipt = store.apply(batch)?;
        for (sum, part) in [
            (&mut total.nodes, receipt.nodes),
            (&mut total.edges, receipt.edges),
        ] {
            sum.created += part.created;
            sum.updated += part.updated;
            sum.deleted += part.deleted;
            sum.unchanged += part.unchanged;
        }
        Ok(())
    };

    let mut names = Batch::new(at);
    for n in 0..OUTSIDE {
        let name = Value::from(format!("std::outside::name_{n}"));
        names.put(outside(n), Properties::from([("name", name)]))?;
    }
    for n in 0..SETS {
        let name = Value::from(format!("method_{n}"));
        names.put(set(n), Properties::from([("name", name)]))?;
    }
    apply(&names)?;

    for f in 0..FILES {
        let mut batch = Batch::new(at);
        let symbols: Vec<u64> = (f..SYMBOLS).step_by(usize::try_from(FILES)?).collect();
        batch.put(
            file(f),
            Properties::from([
                ("path", Value::from(path(f))),
                ("language", Value::from("rust")),
                ("content_hash", Value::from(key(6, f))),
                ("lines", Value::from(vec![7_u8; symbols.len() * 8])),
            ]),
        )?;
        for n in symbols {
            batch.put(symbol(n), symbol_content(n))?;
            let edge = EdgeRef::new(file(f), EdgeLabel::Contains, symbol(n));
            batch.link(edge, Properties::new())?;
        }
        apply(&batch)?;
    }

    for (salt, (label, count)) in (1_u64..).zip(LINKS) {
        let mut edges = std::collections::BTreeSet::new();
        for n in 0..count {
            let (from, to) = (mix(n * 8 + salt), mix(n * 8 + salt + 1_000_003));
            let (source, target) = match label {
                EdgeLabel::MayCall => (symbol(from % SYMBOLS), set(to % SETS)),
                EdgeLabel::Candidate => (set(from % SETS), symbol(to % SYMBOLS)),
                EdgeLabel::UsesOutside => (file(from % FILES), outside(to % OUTSIDE)),
                _ => (symbol(from % SYMBOLS), symbol(to % SYMBOLS)),
            };
            edges.insert(EdgeRef::new(source, label, target));
        }
        let edges: Vec<EdgeRef> = edges.into_iter().collect();
        for part in edges.chunks(1_000) {
            let mut batch = Batch::new(at);
            for edge in part {
                let mut properties = Properties::new();
                if !label.properties().is_empty() {
                    properties.insert("sites", Value::from(vec![3_u8, 0]));
                }
                batch.link(edge.clone(), properties)?;
            }
            apply(&batch)?;
        }
    }
    Ok(total)
}

/// The resident memory of this process, where Linux tells it.
fn memory_mb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

/// Opens the store in this process, and fails past the budget.
fn open(dir: &Path) -> Outcome<()> {
    let start = Instant::now();
    let store = Store::open(dir)?;
    let time = start.elapsed();
    std::thread::sleep(SETTLE);
    let totals = store.totals();
    println!(
        "open: {} ms, budget {} ms",
        time.as_millis(),
        OPEN.as_millis()
    );
    let memory = memory_mb();
    if let Some(memory) = memory {
        println!("memory at rest: {memory} MB, budget {MEMORY_MB} MB");
    }
    if time > OPEN || memory.is_some_and(|memory| memory > MEMORY_MB) {
        return Err("the store is over its budget".into());
    }
    println!("{} nodes, {} edges", totals.nodes, totals.edges);
    Ok(())
}

fn load(dir: &Path) -> Outcome<()> {
    let store = Store::open(dir)?;
    let start = Instant::now();
    let first = write(&store)?;
    println!("write: {} ms", start.elapsed().as_millis());
    let start = Instant::now();
    let second = write(&store)?;
    println!("same write again: {} ms", start.elapsed().as_millis());
    if first.nodes.created != store.totals().nodes || first.edges.created != store.totals().edges {
        return Err(format!("{:?} after {first:?}", store.totals()).into());
    }
    if second.nodes.versions() + second.edges.versions() > 0 {
        return Err(format!("the same scan again added versions: {second:?}").into());
    }
    Ok(store.save()?)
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
    // Another process, so the memory of the load does not count.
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
