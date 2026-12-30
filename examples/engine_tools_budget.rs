//! The memory and the time of the answers, on a scan of this repository.
//!
//! `cargo xtask store` runs this in release mode. One process reads the
//! repository into a store. Another one opens it and asks every tool, as `eg
//! serve` will do. Then it reports its memory: the stop rule of the ADR is that
//! it stays under half of what the old layout takes.
//!
//! The model of `search_code` and its vectors are not in here, because the
//! model is a download. They take as much as they do today.

use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use aletheia_egregore::engine::extract::{Dangling, Extractor, Repository, feeds, write_reports};
use aletheia_egregore::engine::store::{NodeLabel, Store, ValidTime};
use aletheia_egregore::engine::tools::{
    Asked, AtQuestion, BrowseQuery, Cursors, HotPathsArgs, RadiusQuestion, blast_radius,
    browse_nodes, failure_history, hot_paths, inspect_store, node_neighbors, questions, symbol_at,
    symbol_context, task_evidence,
};
use aletheia_egregore::evidence::{
    EvidenceProvenance, FailureRequest, ObservationRequest, build_failure_records,
    build_observation_records,
};
use aletheia_egregore::ir::{EvidenceLink, GraphRecord};
use serde_json::{Value, json};

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// Memory after the questions. It was 544 MB on 2026-12-28, of which 388 MB for
/// the code. It is 602 MB since each report keeps its records, of which these
/// are 28 MB. The old layout takes 1,593 MB for the code alone, before the first
/// question, and the stop rule is half of that.
const MEMORY_MB: u64 = 650;
/// The slowest answer. It was 0.1 s on 2026-12-28, on 4 cores. Today `blast_radius` takes 5 to 6 s here.
const SLOWEST: Duration = Duration::from_secs(2);
/// Symbols asked about, spread over the code.
const SYMBOLS: usize = 200;
/// Tasks, and claims of agents on them. Each claim is about one symbol. One
/// claim of ten is about the same one, which is the worst case.
const TASKS: usize = 2_000;
const CLAIMS: usize = 6_000;
/// Kinds of error and of span, and the hours that each kind of span ran. A
/// radius reads a week.
const KINDS: usize = 500;
const HOURS: usize = 168;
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
    // The first one is the symbol that many claims are about.
    let step = symbols.len().div_ceil(SYMBOLS).max(1);
    Ok(symbols.into_iter().step_by(step).collect())
}

fn provenance(number: usize) -> EvidenceProvenance {
    EvidenceProvenance {
        agent_id: "scout".to_owned(),
        agent_kind: "other".to_owned(),
        session_id: format!("s-{}", number / 20),
        observed_at: format!(
            "2026-12-{:02}T{:02}:{:02}:00Z",
            number / 1440 + 1,
            number / 60 % 24,
            number % 60
        ),
        source_handle: Some(format!("runs/{number}.jsonl")),
    }
}

/// A record ID with 64 digits. The store takes the first 32 as the key.
fn record_id(domain: &str, key: &str) -> String {
    format!("{domain}:v1:{key}{key}")
}

/// Tasks, and what agents claim on them, as much as a fleet gives.
fn claims(store: &Store) -> Outcome<()> {
    let at = "2026-12-01T00:00:00Z";
    let mut tasks = vec![
        json!({ "kind": "header", "schema_version": 1, "project_slug": "budget", "created_at": at })
            .to_string(),
    ];
    for number in 0..TASKS {
        let status = if number % 4 == 0 {
            "open"
        } else {
            "closed_completed"
        };
        let task = json!({
            "kind": "task", "local_id": number.to_string(), "title": format!("Task {number}"),
            "body": "A text that says what to do.", "status": status, "priority": "low",
            "assignees": [], "labels": [], "created_at": at, "updated_at": at,
        });
        tasks.push(task.to_string());
    }
    feeds::project(store, &tasks.join("\n"))?;

    let mut symbols = Vec::new();
    store.visit(questions::every(NodeLabel::Symbol).text, &[], |symbol| {
        symbols.push(symbol.key().to_owned());
    })?;
    symbols.sort_unstable();
    let mut tasks = Vec::new();
    store.visit(questions::every(NodeLabel::Task).text, &[], |task| {
        tasks.push(task.key().to_owned());
    })?;
    let mut records: Vec<GraphRecord> = Vec::new();
    for number in 0..CLAIMS {
        let pick = if number % 10 == 0 { 0 } else { number * 7 };
        let symbol = record_id("codegraph", &symbols[pick % symbols.len()]);
        let task = record_id("project", &tasks[number % tasks.len()]);
        let provenance = provenance(number);
        let text = format!("What number {number} found in the code.");
        let written = if number % 3 == 0 {
            build_failure_records(&FailureRequest {
                provenance,
                failure_kind: "assumption_rejected".to_owned(),
                text,
                exit_code: None,
                failed_on: vec![symbol],
                references_task: vec![task],
            })
        } else {
            let link = |target: String, domain: &str, relation: &str| EvidenceLink {
                target_record_id: Some(target),
                target_domain: domain.to_owned(),
                relation: relation.to_owned(),
                confidence: "1.0".to_owned(),
                as_of_commit: None,
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            };
            build_observation_records(&ObservationRequest {
                provenance,
                text,
                confidence: 0.8,
                supersession: None,
                evidence_links: vec![
                    link(symbol, "codegraph", "MENTIONS_SYMBOL"),
                    link(task, "project", "REFERENCES_TASK"),
                ],
            })
        };
        records.extend(written.map_err(|error| format!("{error:?}"))?.records);
    }
    let done = write_reports(store, &records, None, Dangling::LeaveOut)?;
    println!(
        "claims: {:?}, left out {}",
        done.receipt,
        done.unlinked.len()
    );
    Ok(())
}

/// Errors and spans, as much as a fleet gives.
fn signals(store: &Store) -> Outcome<()> {
    let mut log = String::new();
    let mut spans = Vec::new();
    for kind in 0..KINDS {
        let line = kind * 3 % 900 + 1;
        let file = ["src/mcp.rs", "src/ir.rs", "src/query/context.rs"][kind % 3];
        let word: String = kind
            .to_string()
            .bytes()
            .map(|digit| char::from(digit - b'0' + b'a'))
            .collect();
        writeln!(
            log,
            "2026-12-07T10:00:00Z ERROR {word} went wrong\nstack backtrace:"
        )?;
        for frame in 0..10 {
            let line = line + frame;
            writeln!(
                log,
                "   {frame}: eg::run{frame}\n             at ./{file}:{line}"
            )?;
        }
        for hour in 0..HOURS {
            let hour = format!("2026-12-{:02}T{:02}:00:00Z", 10 + hour / 24, hour % 24);
            spans.push(json!({
                "format": "span-rollup/1", "service": "eg", "name": format!("run {word}"),
                "hour": hour, "count": 9, "errors": 1, "error_kinds": ["timeout"],
                "p50_us": 1200, "p95_us": 48_000, "max_us": 91_000,
                "histogram": { "base_us": 1, "counts": [[10, 9]] }, "exemplars": [],
                "agents": ["scout"], "code": { "path": file, "line": line },
            }));
        }
    }
    let done = feeds::logs(store, "scout", &log)?;
    println!("errors: {:?}", done.receipt);
    for part in spans.chunks(5_000) {
        let lines: Vec<String> = part.iter().map(Value::to_string).collect();
        feeds::spans(store, Some("autumn-foundation/egregore"), &lines.join("\n"))?;
    }
    Ok(())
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
    let mut tasks = Vec::new();
    store.visit(questions::every(NodeLabel::Task).text, &[], |task| {
        tasks.push(format!("Task:{}", task.key()));
    })?;
    tasks.truncate(SYMBOLS);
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
        slowest("failure_history", &symbols, |(id, _)| {
            Ok(failure_history(&store, id)?)
        })?,
        slowest("task_evidence", &tasks, |id| Ok(task_evidence(&store, id)?))?,
        slowest("hot_paths", &[None, Some("src/mcp.rs")], |under| {
            let asked = HotPathsArgs {
                under: under.map(str::to_owned),
                ..HotPathsArgs::default()
            };
            Ok(hot_paths(&store, &asked)?)
        })?,
        slowest("inspect_store", &[()], |()| Ok(inspect_store(&store)?))?,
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
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let store = Store::open(dir.path())?;
    Extractor::new(&store, Repository::of(root, None)).scan(root, ValidTime::now())?;
    claims(&store)?;
    signals(&store)?;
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
