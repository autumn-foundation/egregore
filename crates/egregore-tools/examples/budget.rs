//! The memory and the time of the answers, on a scan of this repository.
//!
//! `cargo xtask store` runs this in release mode. One process reads the
//! repository into a store. Another one opens it and asks every tool, as `eg
//! serve` will do. Then it reports its memory: the stop rule of the ADR is that
//! it stays under half of what the old layout takes.
//!
//! The model of `search_code` and its vectors are not in here, because the
//! model is a download. They take as much as they do today.

use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use egregore_extract::{Extractor, Repository};
use egregore_store::{NodeLabel, Store, ValidTime};
use egregore_tools::{
    Asked, AtQuestion, BrowseQuery, Cursors, RadiusQuestion, blast_radius, browse_nodes,
    node_neighbors, questions, symbol_at, symbol_context,
};
use serde_json::Value;

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// Memory after the questions. It was 388 MB on 2026-12-28. The old layout takes
/// 1,593 MB before the first question.
const MEMORY_MB: u64 = 500;
/// The slowest answer. It was 0.1 s on 2026-12-28, on 4 cores. Today `blast_radius` takes 5 to 6 s here.
const SLOWEST: Duration = Duration::from_secs(2);
/// Symbols asked about, spread over the code.
const SYMBOLS: usize = 200;
/// `eg` is quiet for this long before the ADR reads its memory.
const SETTLE: Duration = Duration::from_secs(12);

fn memory_mb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

/// The key and the name of symbols from all over the code.
fn symbols(store: &Store) -> Outcome<Vec<(String, String)>> {
    let mut symbols = Vec::new();
    store.visit(questions::every(NodeLabel::Symbol).text, &[], |symbol| {
        if let Some(name) = symbol.stored.text("name") {
            symbols.push((format!("Symbol:{}", symbol.key()), name.to_owned()));
        }
    })?;
    symbols.sort_unstable();
    let step = symbols.len().div_ceil(SYMBOLS).max(1);
    Ok(symbols.into_iter().step_by(step).collect())
}

/// Asks `questions` and prints the slowest answer.
fn slowest<T>(
    tool: &str,
    questions: &[T],
    mut ask: impl FnMut(&T) -> Outcome<Value>,
) -> Outcome<Duration> {
    let mut slowest = Duration::ZERO;
    let start = Instant::now();
    for question in questions {
        let start = Instant::now();
        let answer = ask(question)?;
        slowest = slowest.max(start.elapsed());
        // A name that several symbols share is an answer too.
        if answer["ok"] != true && answer["error"]["code"] != "ambiguous_symbol" {
            return Err(format!("{tool}: {answer}").into());
        }
    }
    let mean = start.elapsed() / u32::try_from(questions.len().max(1))?;
    println!("{tool}: mean {mean:?}, slowest {slowest:?}");
    Ok(slowest)
}

fn ask(dir: &Path) -> Outcome<()> {
    let store = Store::open(dir)?;
    let symbols = symbols(&store)?;
    let cursors = Cursors::default();
    let texts = [
        "MATCH (s:Symbol)-[:CALLS]->(t:Symbol) WHERE t.short_name = 'new' RETURN s.name, t.name",
        "MATCH (s:Symbol) WHERE s.live = true AND s.kind = 'function' RETURN count(s)",
        "MATCH (s:Symbol) RETURN s.key",
    ];
    let times = [
        slowest("blast_radius", &symbols, |(handle, _)| {
            let question = RadiusQuestion {
                handle,
                depth: None,
                repo: None,
            };
            Ok(blast_radius(&store, &question)?)
        })?,
        slowest("symbol_context", &symbols, |(_, name)| {
            Ok(symbol_context(&store, name, None)?)
        })?,
        slowest("symbol_at", &symbols, |(_, name)| {
            let question = AtQuestion {
                name,
                as_of: Some("2200-01-01T00:00:00Z"),
                ..AtQuestion::default()
            };
            Ok(symbol_at(&store, &question)?)
        })?,
        slowest("node_neighbors", &symbols, |(id, _)| {
            Ok(node_neighbors(&store, id, None)?)
        })?,
        slowest(
            "browse_nodes",
            &[None, Some("parse"), Some("x::y::z")],
            |text| {
                let query = BrowseQuery {
                    text: *text,
                    ..BrowseQuery::default()
                };
                Ok(browse_nodes(&store, &query)?)
            },
        )?,
        slowest("query", &texts, |text| {
            let asked = Asked {
                text: Some(text),
                ..Asked::default()
            };
            Ok(cursors.query(&store, &asked)?)
        })?,
    ];
    std::thread::sleep(SETTLE);
    let memory = memory_mb();
    if let Some(memory) = memory {
        println!("memory after the questions: {memory} MB, budget {MEMORY_MB} MB");
    }
    if memory.is_some_and(|memory| memory > MEMORY_MB) || times.iter().any(|t| *t > SLOWEST) {
        return Err(format!("the tools are over their budget; an answer has {SLOWEST:?}").into());
    }
    Ok(())
}

fn run() -> Outcome<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let [mode, dir] = arguments.as_slice()
        && mode == "ask"
    {
        return ask(Path::new(dir));
    }
    let dir = tempfile::tempdir()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let store = Store::open(dir.path())?;
    Extractor::new(&store, Repository::of(&root, None)).scan(&root, ValidTime::now())?;
    store.save()?;
    drop(store);
    // Another process, so the memory of the scan does not count.
    let status = Command::new(std::env::current_exe()?)
        .arg("ask")
        .arg(dir.path())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err("the questions failed".into())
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
