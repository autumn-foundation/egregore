//! Each lane of `eg query` that reads the new store gives the answer that it
//! gives from a scan.

use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::Store;
use aletheia_egregore::git_command::git;
use aletheia_egregore::ir::{GraphRecord, NodeKind};
use aletheia_egregore::redaction::redact_secret_spans;
use aletheia_egregore::scan_repository_history_with_override;
use serde_json::Value;

use super::Pair;

/// A scan in a file, and a closed store of the same code.
pub struct Both {
    pub graph: PathBuf,
    pub store: PathBuf,
    pub scan: Vec<GraphRecord>,
    _dirs: [tempfile::TempDir; 2],
}

/// The status and the lines of an answer.
pub type Answer = (Option<i32>, Vec<String>);

impl Both {
    pub fn of(pair: Pair) -> Self {
        let Pair { store, scan, data } = pair;
        store.save().unwrap();
        drop(store);
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join("scan.jsonl");
        let mut file = std::fs::File::create(&graph).unwrap();
        // A scan writes some edges twice, and a count then counts them twice.
        // The history has a record once for each commit.
        let mut seen = HashSet::new();
        for record in &scan {
            let value = serde_json::to_value(record).unwrap();
            let commit = value["temporal"]["git_commit"].to_string();
            // Each log says how often it has an error.
            let log = value["log"].to_string();
            if seen.insert((record.id(), commit, log)) {
                writeln!(file, "{value}").unwrap();
            }
        }
        Self {
            graph,
            store: data.path().to_owned(),
            scan,
            _dirs: [dir, data],
        }
    }

    /// Asks a lane of `eg query`, or another command when the first word is `eg`.
    pub fn ask(from: &str, path: &Path, lane: &[&str]) -> Answer {
        let words = match lane {
            ["eg", command @ ..] => command.to_vec(),
            lane => [&["query"], lane].concat(),
        };
        let output = Command::new(env!("CARGO_BIN_EXE_eg"))
            .args(words)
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
                .filter(|line| !line.contains(" index") && !line.contains("Index "))
                .filter(|line| !line.contains("persisted adjacency entries"));
            lines.extend(own.map(str::to_owned));
        }
        (output.status.code(), lines)
    }

    /// Both answers of a lane, where they differ.
    pub fn differs(&self, lane: &[&str]) -> Option<String> {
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
        let at = scan.1.iter().zip(&store.1).position(|(a, b)| a != b);
        let at = at.unwrap_or_default();
        Some(format!(
            "{lane:?}: status {:?} and {:?}, {} and {} lines{}{}\n  at {at}: {:?}",
            scan.0,
            store.0,
            scan.1.len(),
            store.1.len(),
            only(&scan.1, &store.1, "-"),
            only(&store.1, &scan.1, "+"),
            [&scan.1, &store.1].map(|lines| &lines[at.min(lines.len())..lines.len().min(at + 4)]),
        ))
    }
}

/// What `docs/schema/lanes.md` lists as different: the time from which
/// code is as it is, where a scan gives its own time, and the count of guessed
/// calls, where a scan overlooks some inside a file.
const DIFFERENT: [&str; 9] = [
    "valid_time",
    // Why there is no search by meaning.
    "disabled_reason",
    "valid_time_source",
    "calls_ambiguous_excluded",
    // About `--data-dir` as such.
    "embedded_log_retention_caveat",
    // A file has each version of a record, and the code in the store does not
    // say what produced it.
    "legacy_records_skipped",
    "nodes_scanned",
    "records_scanned",
    "fields_scanned",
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
            // The store has a marker for each address, and one address always
            // has the same one.
            if let Some(Value::String(email)) = fields.get_mut("author_email") {
                *email = redact_secret_spans(email).0;
            }
            // The store does not say which `eg` replayed a commit.
            let is_replay = |by: &Value| by["producer_kind"] == "history_replay";
            if fields.get("producer").is_some_and(is_replay) {
                fields.remove("producer");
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

/// A lane about records that the store does not have says so. An empty answer would
/// read as "no such thing".
#[test]
fn a_drift_lane_without_vectors_says_how_to_get_them() {
    let both = Both::of(Pair::fixtures());
    for lane in [&["drift"][..], &["drift-reach"]] {
        let (status, lines) = Both::ask("--data-dir", &both.store, lane);
        assert_eq!(status, Some(2), "{lane:?}");
        let said = lines.join("\n");
        assert!(said.contains("no_vectors"), "{lane:?}: {said}");
        assert!(said.contains("eg embed"), "{lane:?}: {said}");
    }
}

/// Runs Git in a directory as an author, at a time.
pub fn commit_as(root: &Path, author: &str, seconds: i64, args: &[&str]) {
    let date = format!("@{seconds} +0000");
    let output = git()
        .arg("-C")
        .arg(root)
        .args(["-c", &format!("user.name={author}")])
        .args(["-c", &format!("user.email={author}@example.com")])
        .args(args)
        .env("GIT_COMMITTER_DATE", &date)
        .env("GIT_AUTHOR_DATE", &date)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

/// A repository in which one person writes and another one merges.
fn with_merges(root: &Path) {
    let put = |name: &str, n: usize| {
        let text = format!("pub fn {name}() -> usize {{ {n} }}\n");
        std::fs::write(root.join(format!("{name}.rs")), text).unwrap();
    };
    let save = |author: &str, seconds, subject: &str| {
        commit_as(root, author, seconds, &["add", "-A"]);
        commit_as(root, author, seconds, &["commit", "-q", "-m", subject]);
    };
    commit_as(root, "mia", 100, &["init", "-q", "-b", "trunk"]);
    put("one", 0);
    put("two", 0);
    put("gone", 0);
    std::fs::write(root.join("README.md"), "hello\n").unwrap();
    let manifest = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n";
    std::fs::write(root.join("Cargo.toml"), manifest).unwrap();
    save("mia", 100, "start");
    for branch in 1..4 {
        let at = 1_000 * i64::try_from(branch).unwrap();
        let name = format!("work-{branch}");
        commit_as(root, "ann", at, &["checkout", "-q", "-b", &name]);
        put("one", branch * 10);
        put("two", branch * 10);
        save("ann", at + 1, "both");
        put("one", branch * 10 + 1);
        if branch == 2 {
            std::fs::remove_file(root.join("gone.rs")).unwrap();
        }
        save("ann", at + 2, "one more");
        commit_as(root, "mia", at + 3, &["checkout", "-q", "trunk"]);
        let merge = ["merge", "-q", "--no-ff", "-m", "bring it in", &name];
        commit_as(root, "mia", at + 4, &merge);
    }
}

/// Both a scan of the history and a store of it.
pub fn replayed(root: &Path) -> Both {
    Both::of(history(root))
}

/// A scan of the history, and an open store of it.
pub fn history(root: &Path) -> Pair {
    let data = tempfile::tempdir().unwrap();
    let store = Store::open(data.path()).unwrap();
    let repository = Repository::of(root, Some("demo"));
    Extractor::new(&store, repository)
        .replay(root, None, |_| true)
        .unwrap();
    let scan = scan_repository_history_with_override(root, Some("demo")).unwrap();
    let scan = scan.records().to_vec();
    Pair { store, scan, data }
}

/// The SHAs of the first parents of `HEAD`, the oldest first.
pub fn main_line(root: &Path) -> Vec<String> {
    let output = git()
        .arg("-C")
        .arg(root)
        .args(["rev-list", "--first-parent", "--reverse", "HEAD"])
        .output()
        .unwrap();
    let shas = String::from_utf8(output.stdout).unwrap();
    shas.lines().map(str::to_owned).collect()
}

/// A repository without merges, in which code changes, moves, goes and comes
/// back.
pub fn without_merges(root: &Path) {
    let twin = |name: &str, extra: &str| {
        let lines = (0..12).map(|n| format!("    let v{n} = input.step({n}) + {n};\n"));
        let body = lines.collect::<Vec<_>>().concat();
        format!("pub fn {name}(input: &Input) -> usize {{\n{body}{extra}    v0 + v11\n}}\n")
    };
    let nested = "pub mod inner {\n    pub struct Kept;\n    impl Kept {\n        \
                  pub fn go(&self) -> usize { super::helper() }\n    }\n}\n";
    let versions: [&[(&str, Option<String>)]; 8] = [
        &[
            (
                "lib.rs",
                Some("pub fn helper() -> usize { 1 }\n".to_owned() + nested),
            ),
            (
                "twins.rs",
                Some(twin("left", "") + &twin("right", "    // same\n")),
            ),
            ("note.txt", Some("no code".to_owned())),
        ],
        // Only the place of the code changes.
        &[(
            "lib.rs",
            Some("\n\npub fn helper() -> usize { 1 }\n".to_owned() + nested),
        )],
        &[
            (
                "lib.rs",
                Some("pub fn helper() -> usize { 2 }\n".to_owned() + nested),
            ),
            (
                "more.rs",
                Some("pub fn more(n: u8) -> u8 { if n > 1 { n } else { 1 } }\n".to_owned()),
            ),
        ],
        // Only one twin changes.
        &[(
            "twins.rs",
            Some(twin("left", "    let v0 = v0 * 7;\n") + &twin("right", "    // same\n")),
        )],
        &[("more.rs", None)],
        &[("note.txt", Some("still no code".to_owned()))],
        &[(
            "more.rs",
            Some("pub fn more(n: u16) -> u16 { n }\n".to_owned()),
        )],
        &[(
            "lib.rs",
            Some("fn helper() -> usize { 3 }\npub fn new_one() -> usize { helper() }\n".to_owned()),
        )],
    ];
    commit_as(root, "mia", 100, &["init", "-q", "-b", "trunk"]);
    for (day, files) in (1..).zip(versions) {
        for (path, text) in files {
            match text {
                Some(text) => std::fs::write(root.join(path), text).unwrap(),
                None => std::fs::remove_file(root.join(path)).unwrap(),
            }
        }
        let author = if day % 2 == 0 { "ann" } else { "mia" };
        commit_as(root, author, 86_400 * day, &["add", "-A"]);
        let commit = ["commit", "-q", "-m", "a change"];
        commit_as(root, author, 86_400 * day, &commit);
    }
}

#[test]
fn a_lane_about_the_past_answers_from_the_store_as_from_a_scan() {
    let root = tempfile::tempdir().unwrap();
    without_merges(root.path());
    let both = replayed(root.path());
    let shas = main_line(root.path());
    let mut lanes: Vec<Vec<&str>> = vec![
        vec!["recency"],
        vec!["recency", "--limit", "2"],
        vec!["recency", "--repo", "demo"],
        vec!["hotspots"],
        vec!["hotspots", "--repo", "demo"],
        vec!["clone-divergence"],
        vec![
            "clone-divergence",
            "--min-similarity",
            "50",
            "--min-tokens",
            "5",
        ],
        vec!["clone-divergence", "--under", "no-such-directory"],
        vec!["deltas", &shas[0], &shas[0]],
        vec!["deltas", &shas[3], &shas[1]],
        vec!["deltas", "0123abc", &shas[1]],
        vec!["who", "helper", "--at", "0123abc"],
    ];
    for name in [
        "helper",
        "more",
        "left",
        "inner::Kept::go",
        "new_one",
        "inner",
        "no_such",
    ] {
        lanes.push(vec!["lifeline", name]);
        lanes.push(vec!["who", name]);
        lanes.push(vec!["who", name, "--at", &shas[2]]);
        lanes.push(vec!["who", name, "--as-of", "1970-01-05T12:00:00Z"]);
    }
    for (base, head) in [(0, 1), (0, 7), (2, 4), (3, 6), (4, 5), (5, 7)] {
        let (base, head) = (shas[base].as_str(), shas[head].as_str());
        lanes.push(vec!["deltas", base, &head[..10]]);
        lanes.push(vec!["public-api-deltas", base, head]);
        let all = ["--callers", "--include-internal"];
        lanes.push([&["public-api-deltas", base, head][..], &all].concat());
    }
    let found: Vec<String> = lanes.iter().filter_map(|lane| both.differs(lane)).collect();
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn a_lane_about_the_code_at_a_commit_answers_from_the_store_as_from_a_scan() {
    let root = tempfile::tempdir().unwrap();
    without_merges(root.path());
    let both = replayed(root.path());
    let shas = main_line(root.path());
    let mut lanes: Vec<Vec<&str>> = vec![
        vec!["symbol", "helper", "--at", "0123abc"],
        vec!["symbol", "helper", "--at", "no commit"],
        vec!["symbol", "helper", "--as-of", "1969-01-05T12:00:00Z"],
        vec!["symbol", "more", "--as-of", "1970-01-06T12:00:00Z"],
        vec!["file", "more.rs", "--as-of", "1970-01-06T12:00:00Z"],
        vec!["symbol", "more", "--at", &shas[4]],
        vec!["file", "more.rs", "--at", &shas[4]],
        vec!["file", "no/such/file.rs", "--at", &shas[2]],
        vec!["symbols", "*o*", "--all-history"],
        vec!["cycles", "--all-history"],
        vec!["load-bearing", "--all-history"],
        vec!["stability", "--all-history"],
        vec!["change-impact", "helper", "--all-history"],
        vec!["who-imports", "std", "--all-history"],
        vec!["symbol", "helper", "--at", &shas[2], "--at-head"],
    ];
    let (first, third, last) = (shas[0].as_str(), &shas[2][..10], shas[7].as_str());
    let time = "1970-01-05T12:00:00Z";
    for when in [
        &["--at", first][..],
        &["--at", third],
        &["--at", last],
        &["--as-of", time],
        &["--all-history"],
        // The code of now names its commit too.
        &[],
    ] {
        for lane in [
            &["symbol", "helper"][..],
            &["symbol", "more"],
            &["symbol", "no_such"],
            &["file", "lib.rs"],
            &["file", "more.rs"],
            &["deps", "inner::Kept::go"],
            &["transitive-callers", "helper"],
            &["transitive-callees", "new_one"],
            &["uses", "std::fmt"],
            &["path", "new_one", "helper"],
            &["who-constructs", "inner::Kept"],
            &["tests", "helper"],
            &["diagram", "helper"],
            &["implementors", "helper"],
            &["at", "lib.rs:3"],
        ] {
            let has = match (lane[0], when.first().copied().unwrap_or_default()) {
                // From a scan of the history `diagram` also draws what is gone.
                ("tests" | "diagram" | "implementors" | "at", "--all-history")
                | ("at", "--as-of")
                | ("diagram", "") => false,
                _ => true,
            };
            if has {
                lanes.push([lane, when].concat());
            }
        }
    }
    let ask = |lanes: &[Vec<&str>]| {
        let found = lanes.iter().filter_map(|lane| both.differs(lane));
        found.collect::<Vec<String>>()
    };
    let found: Vec<String> = std::thread::scope(|scope| {
        let mut asked = Vec::new();
        for part in lanes.chunks(lanes.len().div_ceil(4)) {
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

/// A window makes the history begin later, in the store as in a scan.
#[test]
fn a_window_answers_from_the_store_as_from_a_scan() {
    let root = tempfile::tempdir().unwrap();
    without_merges(root.path());
    let mut both = replayed(root.path());
    // A window cuts only a history that has each record once.
    both.graph = root.path().join("history.jsonl");
    let done = Command::new(env!("CARGO_BIN_EXE_eg"))
        .arg("scan-history")
        .arg(root.path())
        .args(["--repo-id-override", "demo", "--out"])
        .arg(&both.graph)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    let shas = main_line(root.path());
    let (third, seventh) = (shas[2].as_str(), shas[6].as_str());
    let mut wrong = Vec::new();
    for window in [
        ["--max-commits", "3"],
        ["--max-commits", "50"],
        ["--commits-since", "1970-01-04T12:00:00Z"],
        ["--commits-since", "1990-01-01T00:00:00Z"],
        ["--max-commits", "none"],
    ] {
        for lane in [
            &["recency"][..],
            &["hotspots"],
            &["churn"],
            &["hidden-coupling"],
            &["ownership"],
            &["lifeline", "helper"],
            &["lifeline", "more"],
            &["who", "left"],
            &["who", "helper", "--at", third],
            &["deltas", third, seventh],
            &["symbol", "helper", "--at", third],
            &["cycles"],
        ] {
            wrong.extend(both.differs(&[lane, &window].concat()));
        }
        // The order of the versions is that of the file, and so is the commit
        // that speaks for a record.
        for lane in [
            &["symbol", "helper", "--all-history"][..],
            &["symbols", "*o*", "--all-history"],
            &["context", "helper", "--all-history"],
        ] {
            let lane = [lane, &window].concat();
            let ask = |from, path| {
                let (status, mut lines) = Both::ask(from, path, &lane);
                lines.retain(|line| !line.contains("\"git_commit\""));
                lines.sort_unstable();
                (status, lines)
            };
            let scan = ask("--graph", &both.graph);
            assert_eq!(ask("--data-dir", &both.store), scan, "{lane:?}");
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let lane = ["recency", "--max-commits", "3"];
    let (_, said) = Both::ask("--data-dir", &both.store, &lane);
    let said = said.concat();
    assert!(said.contains("windowed_union"), "{said}");
}

/// What a merge brought in is one change of the main line, and `who` still
/// names the one who wrote it.
#[test]
fn a_merge_is_one_change_of_a_symbol() {
    let root = tempfile::tempdir().unwrap();
    with_merges(root.path());
    let both = replayed(root.path());
    let shas = main_line(root.path());
    let ask = |lane: &[&str]| {
        let (status, lines) = Both::ask("--data-dir", &both.store, lane);
        assert_eq!(status, Some(0), "{lane:?}: {lines:?}");
        lines.join("\n")
    };
    let life = ask(&["lifeline", "one"]);
    for sha in &shas {
        assert!(life.contains(sha), "{sha} is not in {life}");
    }
    assert_eq!(life.matches("\"modified\"").count(), 3, "{life}");
    let gone = ask(&["lifeline", "gone"]);
    assert!(
        gone.contains("removed") && gone.contains(&shas[2]),
        "{gone}"
    );
    let spots = ask(&["hotspots"]);
    assert!(spots.contains("\"change_count\": 3"), "{spots}");
    let recent = ask(&["recency"]);
    assert!(recent.contains(&shas[3]), "{recent}");
    let deltas = ask(&["deltas", &shas[1], &shas[3]]);
    assert!(
        deltas.contains(&shas[2]) && deltas.contains(&shas[3]),
        "{deltas}"
    );
    for lane in [
        &["who", "one"][..],
        &["who", "one", "--at", &shas[1]],
        &["who", "one", "--as-of", "1970-01-01T00:40:00Z"],
    ] {
        let (_, mut lines) = Both::ask("--data-dir", &both.store, lane);
        // Two commits of the branch changed the file.
        let basis = |line: &String| line.contains("last_in_merge");
        assert_eq!(lines.iter().filter(|line| basis(line)).count(), 1);
        lines.retain(|line| !basis(line));
        assert!(lines.concat().contains("ann"), "{lane:?}");
        assert_eq!(Both::ask("--graph", &both.graph, lane).1, lines);
    }
    // A branch that takes in the main line did not write what that brings.
    commit_as(root.path(), "ann", 9_000, &["checkout", "-q", "-b", "late"]);
    std::fs::write(root.path().join("two.rs"), "pub fn two() -> usize { 7 }\n").unwrap();
    commit_as(root.path(), "ann", 9_001, &["commit", "-qam", "seven"]);
    commit_as(root.path(), "mia", 9_002, &["checkout", "-q", "trunk"]);
    let text = "pub fn one() -> usize { 32 }\n\npub fn three() {}\n";
    std::fs::write(root.path().join("one.rs"), text).unwrap();
    commit_as(root.path(), "mia", 9_003, &["commit", "-qam", "other"]);
    commit_as(root.path(), "bob", 9_004, &["checkout", "-q", "late"]);
    let merge = ["merge", "-q", "--no-ff", "-m", "take it in", "trunk"];
    commit_as(root.path(), "bob", 9_005, &merge);
    let more = "pub fn two() -> usize { 7 }\n\npub fn four() {}\n";
    std::fs::write(root.path().join("two.rs"), more).unwrap();
    commit_as(
        root.path(),
        "bob",
        9_006,
        &["commit", "-qa", "--amend", "--no-edit"],
    );
    commit_as(root.path(), "mia", 9_007, &["checkout", "-q", "trunk"]);
    let merge = ["merge", "-q", "--no-ff", "-m", "bring it in", "late"];
    commit_as(root.path(), "mia", 9_008, &merge);
    let late = replayed(root.path());
    let (_, said) = Both::ask("--data-dir", &late.store, &["who", "two", "--repo", "demo"]);
    assert!(said.concat().contains("ann"), "{said:?}");
    // A commit that a merge brought in has no code in the store.
    let is_commit = |record: &GraphRecord| match record {
        GraphRecord::Node {
            kind: NodeKind::Commit,
            name: Some(sha),
            ..
        } => Some(sha.clone()).filter(|sha| !shas.contains(sha)),
        _ => None,
    };
    let inner = both.scan.iter().find_map(is_commit).unwrap();
    for lane in [
        &["who", "one", "--at", &inner][..],
        &["symbol", "one", "--at", &inner],
        &["deltas", &shas[0], &inner],
    ] {
        let (status, lines) = Both::ask("--data-dir", &both.store, lane);
        assert_ne!(status, Some(0), "{lane:?}");
        let said = lines.join("\n");
        assert!(said.contains("commit of the main line"), "{lane:?}: {said}");
    }
}

#[test]
fn a_change_lane_counts_the_commits_that_a_merge_brought_in() {
    let root = tempfile::tempdir().unwrap();
    with_merges(root.path());
    let both = replayed(root.path());
    let lanes: [&[&str]; 9] = [
        &["churn"],
        &["ownership"],
        &["ownership", "one.rs"],
        &["ownership", "--as-of", "1970-01-01T00:20:00Z"],
        &["coupling", "one.rs"],
        &["coupling", "one.rs", "--min-support", "1"],
        &["coupling", "gone.rs", "--min-support", "1"],
        &["hidden-coupling", "--min-support", "1"],
        &["hidden-coupling", "--repo", "demo"],
    ];
    let mut found: Vec<String> = lanes.iter().filter_map(|lane| both.differs(lane)).collect();
    // The files at each commit, also at one that a merge brought in.
    for record in &both.scan {
        if let GraphRecord::Node {
            kind: NodeKind::Commit,
            name: Some(sha),
            ..
        } = record
        {
            found.extend(both.differs(&["ownership", "--at", &sha[..10]]));
        }
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
    let (_, said) = Both::ask("--data-dir", &both.store, &["ownership"]);
    assert!(said.iter().any(|line| line.contains("\"ann\"")), "{said:?}");
}
