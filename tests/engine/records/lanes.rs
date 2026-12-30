//! Each lane of `eg query` that reads the new store gives the answer that it
//! gives from a scan.

use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use aletheia_egregore::ir::{GraphRecord, NodeKind};
use serde_json::Value;

use super::Pair;

/// A scan in a file, and a closed store of the same code.
struct Both {
    graph: PathBuf,
    store: PathBuf,
    scan: Vec<GraphRecord>,
    _dirs: [tempfile::TempDir; 2],
}

/// The status and the lines of an answer.
type Answer = (Option<i32>, Vec<String>);

impl Both {
    fn of(pair: Pair) -> Self {
        let Pair { store, scan, data } = pair;
        store.save().unwrap();
        drop(store);
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join("scan.jsonl");
        let mut file = std::fs::File::create(&graph).unwrap();
        // A scan writes some edges twice, and a count then counts them twice.
        let mut seen = HashSet::new();
        for record in scan.iter().filter(|record| seen.insert(record.id())) {
            writeln!(file, "{}", serde_json::to_string(record).unwrap()).unwrap();
        }
        Self {
            graph,
            store: data.path().to_owned(),
            scan,
            _dirs: [dir, data],
        }
    }

    fn ask(from: &str, path: &Path, lane: &[&str]) -> Answer {
        let output = Command::new(env!("CARGO_BIN_EXE_eg"))
            .arg("query")
            .args(lane)
            .arg(from)
            .arg(path)
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        // One JSON document, or one in each line, or plain text.
        let pretty = |text: &str| {
            let value = serde_json::from_str::<Value>(text).ok()?;
            serde_json::to_string_pretty(&told(value)).ok()
        };
        let lines = pretty(&text).unwrap_or_else(|| {
            let lines = text.lines();
            let lines = lines.map(|line| pretty(line).unwrap_or_else(|| line.to_owned()));
            lines.collect::<Vec<_>>().join("\n")
        });
        let mut lines: Vec<String> = lines.lines().map(str::to_owned).collect();
        if !output.status.success() {
            let said = String::from_utf8(output.stderr).unwrap();
            // The database says on stderr what it loaded.
            let own = said
                .lines()
                .filter(|line| !line.contains(" index") && !line.contains("Index "));
            lines.extend(own.map(str::to_owned));
        }
        (output.status.code(), lines)
    }

    /// Both answers of a lane, where they differ.
    fn differs(&self, lane: &[&str]) -> Option<String> {
        let scan = Self::ask("--graph", &self.graph, lane);
        let store = Self::ask("--data-dir", &self.store, lane);
        if scan == store {
            return None;
        }
        let only = |a: &[String], b: &[String], sign: &str| {
            let lines = a.iter().filter(|line| !b.contains(line)).take(12);
            let lines: Vec<String> = lines.map(|line| format!("\n  {sign} {line}")).collect();
            lines.concat()
        };
        Some(format!(
            "{lane:?}: status {:?} and {:?}, {} and {} lines{}{}",
            scan.0,
            store.0,
            scan.1.len(),
            store.1.len(),
            only(&scan.1, &store.1, "-"),
            only(&store.1, &scan.1, "+"),
        ))
    }
}

/// What `docs/schema/lanes.md` lists as different: the time from which
/// code is as it is, where a scan gives its own time, and the count of guessed
/// calls, where a scan overlooks some inside a file.
const DIFFERENT: [&str; 3] = [
    "valid_time",
    "valid_time_source",
    "calls_ambiguous_excluded",
];

/// An answer without what is different.
fn told(mut value: Value) -> Value {
    match &mut value {
        Value::Object(fields) => {
            fields.retain(|name, _| !DIFFERENT.contains(&name.as_str()));
            if let Some(detail) = fields.get("detail").and_then(Value::as_str)
                && detail.contains("ambiguous CALLS edge(s)")
            {
                fields.remove("detail");
            }
            for field in fields.values_mut() {
                *field = told(field.take());
            }
        }
        Value::Array(items) => {
            for item in items {
                *item = told(item.take());
            }
        }
        _ => {}
    }
    value
}

/// Some symbols of each kind and language: their name, ID, file and line.
fn sample(scan: &[GraphRecord]) -> Vec<(String, String, String, usize)> {
    let mut seen = BTreeMap::<_, usize>::new();
    let mut found = Vec::new();
    for record in scan {
        let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            name: Some(name),
            repo_relative_path: Some(path),
            span: Some(place),
            symbol_kind,
            language,
            ..
        } = record
        else {
            continue;
        };
        let count = seen.entry((symbol_kind, language)).or_default();
        *count += 1;
        if *count == 1 {
            found.push((name.clone(), id.clone(), path.clone(), place.start_line));
        }
    }
    found
}

#[test]
fn a_lane_answers_from_the_store_as_from_a_scan() {
    let both = Both::of(Pair::fixtures());
    let mut lanes: Vec<Vec<String>> = [
        &["cycles"][..],
        &["load-bearing"],
        &["stability"],
        &["orient"],
        &["symbols", "*run*"],
        &["symbol", "run"],
        &["symbol", "no_such_symbol"],
        &["deps", "no_such_symbol"],
        &["file", "no/such/file.rs"],
        &["who-imports", "std"],
        &["who-imports", "std::fmt"],
        &["uses", "std::fmt"],
    ]
    .iter()
    .map(|lane| lane.iter().map(ToString::to_string).collect())
    .collect();
    let sample = sample(&both.scan);
    assert!(sample.len() > 10);
    for (at, (name, id, path, line)) in sample.iter().enumerate() {
        let (other, ..) = &sample[(at + 1) % sample.len()];
        let place = format!("{path}:{line}");
        // Each process opens a store, so a symbol asks a third of the lanes.
        let some = match at % 3 {
            0 => [
                &["symbol", name][..],
                &["transitive-callers", name],
                &["change-impact", name],
                &["path", name, other],
            ],
            1 => [
                &["deps", name][..],
                &["transitive-callees", id],
                &["file", path],
                &["who-constructs", name],
            ],
            _ => [
                &["tests", name][..],
                &["at", &place],
                &["implementors", name],
                &["diagram", id],
            ],
        };
        for lane in some {
            lanes.push(lane.iter().map(ToString::to_string).collect());
        }
    }
    let ask = |lanes: &[Vec<String>]| {
        let mut found = Vec::new();
        for lane in lanes {
            let lane: Vec<&str> = lane.iter().map(String::as_str).collect();
            found.extend(both.differs(&lane));
        }
        found
    };
    let found: Vec<String> = std::thread::scope(|scope| {
        let parts = lanes.chunks(lanes.len().div_ceil(4));
        let mut asked = Vec::new();
        for part in parts {
            asked.push(scope.spawn(|| ask(part)));
        }
        let answers = asked.into_iter().map(|part| part.join().unwrap());
        answers.flatten().collect()
    });
    assert!(
        found.is_empty(),
        "{} answers differ:\n{}",
        found.len(),
        found.join("\n")
    );
}

#[test]
fn a_lane_keeps_to_one_repository() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let (one, other) = (root.join("rust_basic"), root.join("rust_basic_shifted"));
    let both = Both::of(Pair::of(&[(&one, "one"), (&other, "other")]));
    let mut found = Vec::new();
    for lane in [
        &["symbol", "answer"][..],
        &["symbol", "answer", "--repo", "one"],
        &["deps", "nested::Widget"],
        &["deps", "nested::Widget", "--repo", "one"],
        &["transitive-callers", "nested::Widget", "--repo", "other"],
        &["file", "src/lib.rs"],
        &["file", "src/lib.rs", "--repo", "other"],
        &["at", "src/lib.rs:3", "--repo", "one"],
        &["who-imports", "std", "--repo", "one"],
        &["load-bearing", "--repo", "one"],
        &["symbol", "answer", "--repo", "no-such-repository"],
    ] {
        found.extend(both.differs(lane));
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// A symbol that the code no longer has stays in the answer, as deleted.
#[test]
fn a_lane_names_deleted_code() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(&file, "pub fn stays() {}\n\npub fn goes() {}\n").unwrap();
    let pair = Pair::of(&[(dir.path(), "demo")]);
    std::fs::write(&file, "pub fn stays() {}\n").unwrap();
    pair.write(dir.path(), "demo", 5);
    let both = Both::of(pair);
    for lane in [
        &["symbol", "goes"][..],
        &["symbol", "goes", "--repo", "demo"],
        &["symbols", "go*"],
    ] {
        let (status, lines) = Both::ask("--data-dir", &both.store, lane);
        let said = lines.join("\n");
        assert_eq!(status, Some(0), "{lane:?}: {said}");
        assert!(said.contains("\"status\": \"deleted\""), "{lane:?}: {said}");
        assert!(said.contains("\"start_line\": 3"), "{lane:?}: {said}");
    }
    let (_, lines) = Both::ask("--data-dir", &both.store, &["symbol", "stays"]);
    assert!(!lines.join("\n").contains("deleted"));
}

/// A lane that needs more than the code of now says so. An empty answer would
/// read as "no such thing".
#[test]
fn a_lane_that_cannot_read_the_store_says_so() {
    let both = Both::of(Pair::fixtures());
    for lane in [
        &["task-list"][..],
        &["symbol", "run", "--at", "abc1234"],
        &["symbol", "run", "--all-history"],
        &["context", "run"],
        &["deps", "#12"],
    ] {
        let (status, lines) = Both::ask("--data-dir", &both.store, lane);
        assert_ne!(status, Some(0), "{lane:?}");
        let said = lines.join("\n");
        assert!(said.contains("docs/schema/lanes.md"), "{lane:?}: {said}");
    }
}
