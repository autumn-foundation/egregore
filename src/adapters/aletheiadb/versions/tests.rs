//! The version layout must answer like the layout that stores a copy per
//! commit, on histories with branches, merges, deletions and odd dates.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

use super::super::EmbeddedAletheiaSink;
use super::*;
use crate::{
    adapters::{AdapterResult, GraphSink as _, IngestReport, ingest_records, records_from_jsonl},
    history::{HistoryWalk, HistoryWindow as ScanWindow, write_repository_history_jsonl},
    history_delta::{
        CommitFilter, HistoryView, HistoryWindow, RecordClasses, materialize_in_store_order_with,
        planned_emission, window_coverage,
    },
};
use ::aletheiadb::Timestamp;

pub(in crate::adapters::aletheiadb) struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn new() -> Self {
        let repo = Self {
            dir: tempfile::tempdir().expect("temp dir"),
        };
        fs::create_dir_all(repo.path()).expect("repo dir");
        repo.git(&["init", "-q", "-b", "one"], "");
        repo.git(&["config", "user.email", "codegraph@example.invalid"], "");
        repo.git(&["config", "user.name", "Codegraph"], "");
        repo.git(&["config", "commit.gpgsign", "false"], "");
        repo
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    pub(in crate::adapters::aletheiadb) fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn git(&self, args: &[&str], date: &str) {
        let output = crate::git_command::git()
            .arg("-C")
            .arg(self.path())
            .args(args)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .stdin(Stdio::null())
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path().join(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    fn commit(&self, message: &str, date: &str) {
        self.git(&["add", "-A"], date);
        self.git(&["commit", "-q", "--allow-empty", "-m", message], date);
    }

    /// The whole history as a graph file.
    fn scan(&self, name: &str, window: &ScanWindow, walk: HistoryWalk) -> PathBuf {
        let out = self.file(name);
        write_repository_history_jsonl(self.path(), None, window, walk, false, &out, 1 << 24)
            .expect("the history scans");
        out
    }

    pub(in crate::adapters::aletheiadb) fn scan_all(&self, name: &str) -> PathBuf {
        self.scan(name, &ScanWindow::Full, HistoryWalk::Topo)
    }

    /// The history up to `back` commits before `HEAD`, as another repository
    /// with the ID `name`, and the code at its own `HEAD`.
    pub(in crate::adapters::aletheiadb) fn fork(
        &self,
        name: &str,
        back: usize,
    ) -> (PathBuf, Vec<GraphRecord>) {
        self.git(&["checkout", "-q", "--detach", &format!("HEAD~{back}")], "");
        let out = self.file(name);
        let window = ScanWindow::Full;
        let walk = HistoryWalk::Topo;
        write_repository_history_jsonl(
            self.path(),
            Some(name),
            &window,
            walk,
            false,
            &out,
            1 << 24,
        )
        .expect("the history scans");
        let head = crate::scan_repository_with_override(self.path(), Some(name));
        (out, head.expect("the code scans").records().to_vec())
    }

    /// The code at `HEAD`, scanned with no history.
    pub(in crate::adapters::aletheiadb) fn scan_head(&self) -> Vec<GraphRecord> {
        let graph = crate::scan_repository(self.path()).expect("the code scans");
        graph.records().to_vec()
    }
}

/// Branches from an old commit, a merge of newer code into a branch, a merge
/// back, a deletion, a file that comes back, two edges with one ID, dates
/// that go back and one in the far future.
pub(in crate::adapters::aletheiadb) fn branched() -> Repo {
    let repo = Repo::new();
    repo.write("src/lib.rs", "pub mod a;\npub fn root() { a::new(); }\n");
    repo.write("src/a.rs", "pub fn new() -> u32 { 1 }\n");
    repo.commit("start", "2026-04-01T00:00:00Z");
    repo.write("src/b.rs", "pub fn b() -> u32 { new(); new() }\n");
    repo.write("tool.py", "def helper():\n    return 1\n");
    repo.commit("add b", "2026-04-02T00:00:00Z");
    repo.git(&["checkout", "-q", "-b", "two", "HEAD~1"], "");
    repo.write("src/side.rs", "pub fn side() -> u32 { 9 }\n");
    repo.commit("side", "2026-03-01T00:00:00Z");
    repo.git(&["checkout", "-q", "one"], "");
    repo.write(
        "src/a.rs",
        "\n\npub fn new() -> u32 { 2 }\npub fn more() {}\n",
    );
    repo.commit("change a", "2099-01-01T00:00:00Z");
    fs::remove_file(repo.path().join("src/b.rs")).expect("remove");
    repo.commit("drop b", "2026-04-04T00:00:00Z");
    repo.git(&["checkout", "-q", "two"], "");
    repo.git(
        &["merge", "-q", "--no-ff", "-m", "catch up", "one"],
        "2026-04-05T00:00:00Z",
    );
    repo.write("src/side.rs", "pub fn side() -> u32 { new() }\n");
    repo.commit("change side", "2026-04-06T00:00:00Z");
    repo.git(&["checkout", "-q", "one"], "");
    repo.write("src/b.rs", "pub fn b() -> u32 { new(); new() }\n");
    repo.commit("b comes back", "2026-04-07T00:00:00Z");
    repo.git(
        &["merge", "-q", "--no-ff", "-m", "merge side", "two"],
        "2026-04-08T00:00:00Z",
    );
    repo
}

/// A history from a seed: commits, new branches, switches and merges.
pub(in crate::adapters::aletheiadb) fn random(seed: u64) -> Repo {
    let repo = Repo::new();
    let mut state = seed;
    let mut next = move |below: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % below
    };
    repo.write("src/f0.rs", "pub fn f0() {}\n");
    repo.commit("start", "2026-01-01T00:00:00Z");
    let mut branches = vec!["one".to_owned()];
    for step in 0..24 {
        // Dates wander, as committer clocks do.
        let date = format!("2026-02-{:02}T{:02}:00:00Z", 1 + next(27), next(24));
        match next(6) {
            0 => {
                let name = format!("b{step}");
                repo.git(&["checkout", "-q", "-b", &name], &date);
                branches.push(name);
            }
            1 => {
                let at = usize::try_from(next(branches.len() as u64)).expect("small");
                repo.git(&["checkout", "-q", &branches[at]], &date);
            }
            2 => {
                let at = usize::try_from(next(branches.len() as u64)).expect("small");
                repo.git(
                    &[
                        "merge",
                        "-q",
                        "--no-ff",
                        "-X",
                        "ours",
                        "-m",
                        "merge",
                        &branches[at],
                    ],
                    &date,
                );
            }
            _ => {
                let file = next(4);
                let path = repo.path().join(format!("src/f{file}.rs"));
                if next(4) == 0 && path.exists() && file != 0 {
                    // Same-named files never conflict on delete here: the
                    // merge strategy keeps the current branch's side.
                    repo.write(&format!("src/f{file}.rs"), "");
                } else {
                    let lines = "\n".repeat(usize::try_from(next(3)).expect("small"));
                    repo.write(
                        &format!("src/f{file}.rs"),
                        &format!(
                            "{lines}pub fn f{file}() {{ f{}(); }}\npub fn g{}() {{}}\n",
                            next(4),
                            next(3)
                        ),
                    );
                }
                repo.commit(&format!("step {step}"), &date);
            }
        }
    }
    repo
}

pub(in crate::adapters::aletheiadb) fn open(dir: &Path) -> EmbeddedAletheiaSink {
    EmbeddedAletheiaSink::open(dir).expect("the store opens")
}

pub(in crate::adapters::aletheiadb) fn records(graph: &Path) -> Vec<GraphRecord> {
    records_from_jsonl(&fs::read_to_string(graph).expect("graph")).expect("records")
}

pub(in crate::adapters::aletheiadb) fn ingest(
    sink: &mut EmbeddedAletheiaSink,
    graph: &Path,
) -> IngestReport {
    let report = ingest_records(&records(graph), sink);
    assert!(report.is_success(), "{:?}", report.failures);
    report
}

pub(in crate::adapters::aletheiadb) fn place(
    sink: &mut EmbeddedAletheiaSink,
    graph: &Path,
) -> IngestReport {
    sink.place_history(graph).expect("the history is placed");
    ingest(sink, graph)
}

fn sorted(records: &[GraphRecord]) -> Vec<String> {
    let mut lines: Vec<String> = records
        .iter()
        .map(|record| serde_json::to_string(record).expect("json"))
        .collect();
    lines.sort_unstable();
    lines
}

/// Both stores give the same records, for every view a reader can ask for.
fn assert_same(copies: &EmbeddedAletheiaSink, versions: &EmbeddedAletheiaSink) {
    let (a, b) = (
        copies.read_all_records_physical().expect("copies"),
        versions.read_all_records_physical().expect("versions"),
    );
    let (a_lines, b_lines) = (sorted(&a), sorted(&b));
    let missing: Vec<_> = a_lines
        .iter()
        .filter(|l| !b_lines.contains(l))
        .take(2)
        .collect();
    let extra: Vec<_> = b_lines
        .iter()
        .filter(|l| !a_lines.contains(l))
        .take(2)
        .collect();
    assert!(
        a_lines == b_lines,
        "{} records as copies, {} as versions\nmissing {missing:#?}\nextra {extra:#?}",
        a_lines.len(),
        b_lines.len()
    );
    for view in [HistoryView::Head, HistoryView::EveryCommit] {
        assert_eq!(
            sorted(&copies.read_all_records_with_view(&view).expect("copies")),
            sorted(
                &versions
                    .read_all_records_with_view(&view)
                    .expect("versions")
            ),
        );
    }
    assert_eq!(sorted(&visited(versions)), a_lines);
    assert_eq!(
        versions
            .inspect_all_records()
            .expect("inspect")
            .records
            .len(),
        copies.inspect_all_records().expect("inspect").records.len(),
    );
    let live = live_nodes(
        &copies
            .read_all_records_with_view(&HistoryView::EveryCommit)
            .expect("copies"),
    );
    let commits: BTreeSet<&str> = live.iter().map(|(_, commit)| commit.as_str()).collect();
    let ids: BTreeMap<&str, &GraphRecord> = a.iter().map(|record| (record.id(), record)).collect();
    for (&id, record) in &ids {
        // A claim may be pinned where the node is live, changed there or not
        // (issue #808).
        if matches!(record, GraphRecord::Node { .. }) {
            for &commit in &commits {
                let expected = live.contains(&(id.to_owned(), commit.to_owned()));
                for (layout, sink) in [("copies", copies), ("versions", versions)] {
                    assert_eq!(
                        sink.has_observation_at_commit(id, commit),
                        expected,
                        "{layout}: {id} at {commit}, {record:?}"
                    );
                }
            }
        }
        if matches!(
            record,
            GraphRecord::Edge {
                label: EdgeLabel::ChangedIn,
                ..
            }
        ) {
            assert!(versions.read_back_changed_in(id).is_some());
            continue;
        }
        assert_eq!(
            copies.read_back(id).expect("copies"),
            versions.read_back(id).expect("versions"),
            "{id}"
        );
        assert_eq!(
            copies.has_commit_observation(id),
            versions.has_commit_observation(id) && matches!(record, GraphRecord::Node { .. })
        );
        if matches!(record, GraphRecord::Node { .. }) {
            assert_eq!(
                copies.temporal_observation_count(id),
                versions.temporal_observation_count(id)
            );
        }
    }
}

/// The ID and commit of every node that carries a commit.
fn live_nodes(records: &[GraphRecord]) -> BTreeSet<(String, String)> {
    records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                id,
                temporal: Some(temporal),
                ..
            } => Some((id.clone(), temporal.git_commit.clone())),
            _ => None,
        })
        .collect()
}

fn visited(sink: &EmbeddedAletheiaSink) -> Vec<GraphRecord> {
    let mut visited = Vec::new();
    sink.visit_current_records(|record| {
        visited.push(record);
        Ok(())
    })
    .expect("visit");
    visited
}

fn check(repo: &Repo) {
    let graph = repo.scan_all("history.jsonl");
    let mut copies = open(&repo.file("copies"));
    let mut versions = open(&repo.file("versions"));
    let as_copies = ingest(&mut copies, &graph);
    let as_versions = place(&mut versions, &graph);
    assert_eq!(as_copies.inserted, as_versions.inserted);
    assert_eq!(as_copies.unchanged, as_versions.unchanged);
    assert_same(&copies, &versions);
    drop(versions);
    let mut versions = open(&repo.file("versions"));
    assert_same(&copies, &versions);
    // The same file again writes nothing.
    let nodes = versions.stored_node_ids().len();
    assert_eq!(
        versions.place_history(&graph).expect("placed"),
        PlacedHistory::default()
    );
    let again = ingest(&mut versions, &graph);
    assert_eq!(again.inserted, 0);
    assert_eq!(versions.stored_node_ids().len(), nodes);
}

#[test]
fn versions_answer_like_copies_on_a_branched_history() {
    check(&branched());
}

#[test]
fn versions_answer_like_copies_on_random_histories() {
    for seed in 1..=4 {
        check(&random(seed));
    }
}

/// One node per record and branch, however often the record changed.
#[test]
fn a_changed_record_keeps_its_node() {
    let repo = Repo::new();
    for step in 0..6 {
        repo.write("a.rs", &format!("{}pub fn a() {{}}\n", "\n".repeat(step)));
        repo.commit("step", &format!("2026-04-{:02}T00:00:00Z", step + 1));
    }
    let graph = repo.scan_all("history.jsonl");
    let mut sink = open(&repo.file("store"));
    place(&mut sink, &graph);
    let symbols: Vec<NodeId> = sink.db.scan_nodes_by_label("Symbol").collect();
    assert_eq!(symbols.len(), 1);
    let history = sink.db.get_node_history(symbols[0]).expect("history");
    assert_eq!(history.versions.len(), 6);
    // The engine answers a question about the past on its own.
    let time = |day| {
        let text = format!("2026-04-{day:02}T12:00:00Z");
        Timestamp::from(
            DateTime::parse_from_rfc3339(&text)
                .expect("time")
                .timestamp_micros(),
        )
    };
    for day in 1..=6 {
        let node = sink
            .db
            .get_node_at_time(symbols[0], time(day), ::aletheiadb::time::now())
            .expect("the symbol is there");
        assert_eq!(
            node.get_property("start_line")
                .and_then(PropertyValue::as_int),
            Some(day)
        );
    }
}

#[test]
fn a_store_grows_with_the_history() {
    let repo = branched();
    let early = repo.scan("early.jsonl", &ScanWindow::Full, HistoryWalk::FirstParent);
    let mut copies = open(&repo.file("copies"));
    let mut versions = open(&repo.file("versions"));
    ingest(&mut copies, &early);
    place(&mut versions, &early);
    assert_same(&copies, &versions);

    // New commits on the line, and a branch from an old commit.
    repo.write("src/late.rs", "pub fn late() { root(); }\n");
    repo.commit("late", "2026-04-09T00:00:00Z");
    repo.git(&["checkout", "-q", "-b", "old", "HEAD~3"], "");
    repo.write("src/old.rs", "pub fn old() {}\n");
    repo.commit("old", "2026-04-10T00:00:00Z");
    repo.git(&["checkout", "-q", "one"], "");
    repo.git(
        &["merge", "-q", "--no-ff", "-m", "merge old", "old"],
        "2026-04-11T00:00:00Z",
    );
    let resumed = repo.file("resumed.jsonl");
    crate::history::write_resumed_history_jsonl(
        repo.path(),
        None,
        &early,
        HistoryWalk::FirstParent,
        false,
        &resumed,
        1 << 24,
    )
    .expect("the resume writes");
    drop(versions);
    let mut versions = open(&repo.file("versions"));
    ingest(&mut copies, &resumed);
    place(&mut versions, &resumed);
    assert_same(&copies, &versions);
}

/// Whatever write is the last one, the same ingest goes on from there.
#[test]
fn an_ingest_that_was_cut_off_goes_on() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let mut copies = open(&repo.file("copies"));
    ingest(&mut copies, &graph);
    let store = repo.file("versions");
    for writes in [0, 1, 2, 3, 1, 1, 4, 5] {
        let mut sink = open(&store);
        sink.history.fail_after = Some(writes);
        if sink.place_history(&graph).is_ok() {
            break;
        }
        drop(sink);
        // What the store holds stays readable.
        open(&store).read_all_records().expect("readable");
    }
    let mut sink = open(&store);
    place(&mut sink, &graph);
    assert_same(&copies, &sink);
    drop(sink);
    assert_same(&copies, &open(&store));
}

/// Placed, but the ordinary records were never written.
#[test]
fn an_ingest_that_stopped_after_the_versions_goes_on() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let mut copies = open(&repo.file("copies"));
    ingest(&mut copies, &graph);
    let store = repo.file("versions");
    open(&store).place_history(&graph).expect("placed");
    let mut sink = open(&store);
    place(&mut sink, &graph);
    drop(sink);
    assert_same(&copies, &open(&store));
}

#[test]
fn what_the_layout_does_not_take_is_refused_before_a_write() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let code = |result: AdapterResult<PlacedHistory>| {
        let message = result.expect_err("refused").to_string();
        assert!(message.contains(HISTORY_VERSIONS_REFUSED_CODE), "{message}");
        message
    };

    // The store holds the history as copies.
    let mut copies = open(&repo.file("copies"));
    ingest(&mut copies, &graph);
    let count = copies.stored_node_ids().len();
    assert!(code(copies.place_history(&graph)).contains("as copies"));
    assert_eq!(copies.stored_node_ids().len(), count);

    // Full states instead of deltas.
    let full = repo.file("full.jsonl");
    let lines: Vec<String> = crate::history_delta::materialize(records(&graph))
        .into_iter()
        .map(|mut record| {
            if let GraphRecord::Node { history_delta, .. } = &mut record {
                *history_delta = None;
            }
            serde_json::to_string(&record).expect("json")
        })
        .collect();
    fs::write(&full, lines.join("\n")).expect("write");
    let mut sink = open(&repo.file("versions"));
    assert!(code(sink.place_history(&full)).contains("not delta-encoded"));
    assert!(!sink.has_versioned_history());

    // A delta that says a record changed when it did not.
    let mut wrong = records(&graph);
    let bases: std::collections::HashMap<String, String> = wrong
        .iter()
        .filter_map(|record| {
            let marker = record.history_delta()?;
            Some((
                record.temporal()?.git_commit.clone(),
                marker.base_commit.clone()?,
            ))
        })
        .collect();
    let (from, to) = bases
        .iter()
        .find(|(_, base)| !bases.contains_key(*base))
        .map(|(sha, base)| (base.clone(), sha.clone()))
        .expect("a first delta");
    let stamp = |sha: &str| {
        let of = wrong
            .iter()
            .find(|r| r.temporal().is_some_and(|t| t.git_commit == sha));
        of.and_then(GraphRecord::temporal).cloned().expect("stamp")
    };
    let (_, later) = (stamp(&from), stamp(&to));
    let changed: Vec<&str> = wrong
        .iter()
        .filter(|r| r.temporal().is_some_and(|t| t.git_commit == to))
        .map(GraphRecord::id)
        .collect();
    let mut copy = wrong
        .iter()
        .find(|r| {
            matches!(
                r,
                GraphRecord::Node {
                    kind: NodeKind::Symbol,
                    ..
                }
            ) && r.temporal().is_some_and(|t| t.git_commit == from)
                && !changed.contains(&r.id())
        })
        .cloned()
        .expect("an unchanged symbol");
    copy.set_temporal(later);
    wrong.push(copy);
    let odd = repo.file("odd.jsonl");
    fs::write(&odd, sorted(&wrong).join("\n")).expect("write");
    let mut other = open(&repo.file("odd"));
    assert!(code(other.place_history(&odd)).contains("does not change"));

    // A replayed record of a commit that the store has no place for.
    let window = ScanWindow::Full;
    let first = repo.scan("first.jsonl", &window, HistoryWalk::FirstParent);
    place(&mut sink, &first);
    let stray = ingest_records(&records(&graph), &mut sink);
    assert!(stray.failed > 0);
    assert!(
        stray.failures[0]
            .message
            .contains(HISTORY_VERSIONS_REFUSED_CODE),
        "{:?}",
        stray.failures[0]
    );
}

/// A pinned view holds the commits placed before the pin.
#[test]
fn a_view_of_the_past_has_the_history_of_then() {
    let repo = branched();
    let early = repo.scan("early.jsonl", &ScanWindow::Full, HistoryWalk::FirstParent);
    let store = repo.file("versions");
    let mut sink = open(&store);
    place(&mut sink, &early);
    let then = sorted(&sink.read_all_records_physical().expect("read"));
    std::thread::sleep(std::time::Duration::from_millis(5));
    let pin = chrono::Utc::now();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let all = repo.scan_all("all.jsonl");
    let more = sink.place_history(&all);
    drop(sink);
    let view = EmbeddedAletheiaSink::open_unleased_as_of(&store, pin).expect("view");
    assert_eq!(
        sorted(&view.read_all_records_physical().expect("read")),
        then
    );
    drop(more);
}

/// Another run of the scan gives the records another producer stamp. A
/// commit's facts are the same, so nothing is written.
#[test]
fn another_scan_of_the_same_commits_writes_nothing() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let mut sink = open(&repo.file("versions"));
    place(&mut sink, &graph);
    let nodes = sink.stored_node_ids().len();
    let mut again = records(&graph);
    for record in &mut again {
        if let (Some(_), Some(producer)) = (record.temporal(), record.producer()) {
            let mut producer = producer.clone();
            producer.egregore_version = "99.0.0".to_owned();
            *record = record.clone().with_producer(producer);
        }
    }
    let later = repo.file("later.jsonl");
    fs::write(&later, sorted(&again).join("\n")).expect("write");
    let report = place(&mut sink, &later);
    assert_eq!(report.inserted, 0);
    assert_eq!(sink.stored_node_ids().len(), nodes);
}

/// The store keeps an ordinary edge that starts at a placed symbol once,
/// however often a batch brings it.
#[test]
fn an_edge_from_a_placed_symbol_is_written_once() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let mut sink = open(&repo.file("versions"));
    place(&mut sink, &graph);
    let placed = records(&graph)
        .into_iter()
        .find(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::Symbol,
                    ..
                }
            ) && sink.history.node_at(record.id(), None).is_some()
        })
        .expect("a placed symbol");
    let mut claim = GraphRecord::node(
        "agent_memory:v1:claim".to_owned(),
        NodeKind::Observation,
        None,
        None,
        None,
        "claim".to_owned(),
    );
    if let GraphRecord::Node { schema_version, .. } = &mut claim {
        *schema_version = crate::ir::AGENT_MEMORY_SCHEMA_VERSION;
    }
    let edge = GraphRecord::agent_memory_edge(
        EdgeLabel::Observes,
        placed.id().to_owned(),
        claim.id().to_owned(),
        None,
        "claimed by".to_owned(),
    );
    let batch = [claim, edge];
    let first = ingest_records(&batch, &mut sink);
    assert!(first.is_success(), "{:?}", first.failures);
    let again = ingest_records(&batch, &mut sink);
    assert_eq!((again.inserted, again.unchanged), (0, 2));
}

/// A reader that keeps the last record of an ID gets the newest observation,
/// whether a scan of the tree went in before the history or after it.
#[test]
fn records_come_in_the_order_they_were_written() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let tree = crate::scan_repository(repo.path()).expect("the tree scans");
    let is_shared = |record: &&GraphRecord| {
        matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::File | NodeKind::Symbol,
                ..
            } | GraphRecord::Edge {
                label: EdgeLabel::Defines,
                ..
            }
        )
    };
    let history: BTreeSet<String> = records(&graph)
        .iter()
        .map(|record| record.id().to_owned())
        .collect();
    let shared: BTreeSet<&str> = tree
        .records()
        .iter()
        .filter(is_shared)
        .map(GraphRecord::id)
        .filter(|&id| history.contains(id))
        .collect();
    assert!(shared.len() > 6, "{shared:?}");
    for tree_first in [true, false] {
        let mut sink = open(&repo.file(&format!("store-{tree_first}")));
        if tree_first {
            assert!(ingest_records(tree.records(), &mut sink).is_success());
        }
        place(&mut sink, &graph);
        if !tree_first {
            assert!(ingest_records(tree.records(), &mut sink).is_success());
        }
        for read in [
            sink.read_all_records_physical().expect("read"),
            visited(&sink),
        ] {
            let last: BTreeMap<&str, bool> = read
                .iter()
                .map(|record| (record.id(), record.temporal().is_some()))
                .collect();
            for &id in &shared {
                assert_eq!(last[id], tree_first, "{id}");
            }
        }
    }
}

/// A later scan of fewer files must not continue the history of all files.
#[test]
fn a_history_that_leaves_records_out_is_refused() {
    let repo = branched();
    let store = repo.file("versions");
    let graph = repo.scan_all("early.jsonl");
    place(&mut open(&store), &graph);
    repo.write("src/late.rs", "pub fn late() {}\n");
    repo.commit("late", "2026-04-09T00:00:00Z");
    let all = repo.scan_all("all.jsonl");
    // The same history without the Python file and what is in it.
    let mut left_out: BTreeSet<String> = BTreeSet::new();
    let mut narrow = records(&all);
    for record in &narrow {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::File | NodeKind::Symbol,
            repo_relative_path: Some(path),
            ..
        } = record
            && path == "tool.py"
        {
            left_out.insert(id.clone());
        }
    }
    assert!(!left_out.is_empty());
    narrow.retain(|record| match record {
        GraphRecord::Edge { source, target, .. } => {
            !left_out.contains(source) && !left_out.contains(target)
        }
        _ => !left_out.contains(record.id()),
    });
    let file = repo.file("narrow.jsonl");
    fs::write(&file, sorted(&narrow).join("\n")).expect("write");
    let mut sink = open(&store);
    let nodes = sink.stored_node_ids().len();
    let refusal = sink.place_history(&file).expect_err("refused").to_string();
    assert!(
        refusal.contains(HISTORY_VERSIONS_REFUSED_CODE) && refusal.contains("other files"),
        "{refusal}"
    );
    assert_eq!(sink.stored_node_ids().len(), nodes);
    // All files still go on.
    place(&mut sink, &all);
}

/// A store of the newest commits takes the older ones later. The oldest one
/// that it has then continues from a commit that is new.
#[test]
fn older_commits_can_come_later() {
    let repo = branched();
    let newest = repo.scan(
        "newest.jsonl",
        &ScanWindow::Count { max_commits: 3 },
        HistoryWalk::Topo,
    );
    let all = repo.scan_all("all.jsonl");
    let mut sink = open(&repo.file("versions"));
    place(&mut sink, &newest);
    place(&mut sink, &all);
    let states = |records: Vec<GraphRecord>| {
        let mut states: Vec<GraphRecord> = crate::history_delta::materialize(records)
            .into_iter()
            .filter(|record| record.temporal().is_some() && record.history_delta().is_none())
            .collect();
        for record in &mut states {
            if let GraphRecord::Node { producer, .. } | GraphRecord::Edge { producer, .. } = record
            {
                *producer = None;
            }
        }
        sorted(&states)
    };
    let read = states(sink.read_all_records_physical().expect("read"));
    assert!(read == states(records(&all)), "the states differ");
}

/// Every kind of view, over the commits of `repo`.
fn views(repo: &Repo) -> Vec<HistoryView> {
    let output = crate::git_command::git()
        .arg("-C")
        .arg(repo.path())
        .args(["rev-list", "--all", "--topo-order"])
        .output()
        .expect("git runs");
    let shas: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    let filters = [
        CommitFilter::All,
        CommitFilter::Latest(2),
        CommitFilter::Since(1_775_300_000),
        CommitFilter::AsOf(1_775_300_000),
        CommitFilter::Pinned(vec![shas[shas.len() / 2][..10].to_owned()]),
        CommitFilter::Range {
            base: shas[shas.len() - 2].clone(),
            head: shas[1].clone(),
        },
    ];
    let mut views = vec![HistoryView::Head, HistoryView::EveryCommit];
    for commits in filters {
        for classes in [
            None,
            Some(crate::current_view::SNAPSHOT_CLASSES),
            Some(RecordClasses {
                nodes: &[NodeKind::File, NodeKind::Commit, NodeKind::Change],
                edges: &[EdgeLabel::Contains, EdgeLabel::ChangedIn],
            }),
        ] {
            views.push(HistoryView::Window(HistoryWindow {
                commits: commits.clone(),
                classes,
            }));
        }
    }
    views
}

/// A planned read gives what a rebuild of the whole store gives, record for
/// record and in the same order.
fn assert_planned(sink: &EmbeddedAletheiaSink, views: &[HistoryView]) {
    let physical = sink.read_all_records_physical().expect("read");
    for view in views {
        let whole = materialize_in_store_order_with(physical.clone(), view);
        let planned = sink
            .plan_read(view)
            .expect("read")
            .expect("versions")
            .plan()
            .expect("a plan");
        assert_eq!(
            planned.emitted(),
            planned_emission(&physical, view),
            "{view:?}"
        );
        assert_eq!(
            planned.window_coverage().map(<[_]>::to_vec),
            window_coverage(&physical, view),
            "{view:?}"
        );
        let planned = planned.read().expect("read");
        let differs = whole.iter().zip(&planned).position(|(a, b)| a != b);
        assert!(
            whole.len() == planned.len() && differs.is_none(),
            "{view:?}: {} and {} records, first difference {:#?}",
            whole.len(),
            planned.len(),
            differs.map(|at| (&whole[at], &planned[at]))
        );
        let is_file = |record: &GraphRecord| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::File,
                    ..
                }
            )
        };
        let files = sink
            .plan_read(view)
            .expect("read")
            .and_then(PlannedRead::plan)
            .expect("a plan")
            .read_wanted(is_file)
            .expect("read");
        // Room for the whole view would be gigabytes on a large history.
        assert!(files.capacity() <= 4.max(files.len() * 2), "{view:?}");
        assert_eq!(
            files,
            whole.into_iter().filter(is_file).collect::<Vec<_>>(),
            "{view:?}"
        );
    }
}

#[test]
fn a_planned_read_is_a_rebuild_of_the_whole_store() {
    for (place_in, repo) in [branched(), random(5), random(6)].iter().enumerate() {
        let graph = repo.scan_all("history.jsonl");
        let mut sink = open(&repo.file("versions"));
        place(&mut sink, &graph);
        let views = views(repo);
        assert_planned(&sink, &views);
        // A scan of the tree splits the order of the store in runs, and a
        // later ingest starts another one.
        let tree = crate::scan_repository(repo.path()).expect("the tree scans");
        assert!(ingest_records(tree.records(), &mut sink).is_success());
        assert_planned(&sink, &views);
        if place_in == 0 {
            repo.write("src/late.rs", "pub fn late() { root(); }\n");
            repo.commit("late", "2026-04-09T00:00:00Z");
            place(&mut sink, &repo.scan_all("later.jsonl"));
            assert_planned(&sink, &views);
        }
    }
}

/// The checked-out commit is not the last one of any branch (issue #779).
#[test]
fn a_planned_read_is_a_rebuild_when_head_is_behind_a_branch() {
    let repo = branched();
    let mut sink = open(&repo.file("versions"));
    place(&mut sink, &repo.scan_all("history.jsonl"));
    repo.git(&["checkout", "-q", "one~1"], "");
    place(&mut sink, &repo.scan_all("behind.jsonl"));
    assert_planned(&sink, &views(&repo));
}

/// An ingest that was cut off between the versions and the `Commit` nodes.
#[test]
fn a_planned_read_of_a_half_written_history_is_the_same() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let mut sink = open(&repo.file("versions"));
    sink.place_history(&graph).expect("placed");
    // Then some of the `Commit` nodes are there.
    let some: Vec<GraphRecord> = records(&graph)
        .into_iter()
        .filter(|record| record.history_delta().is_some())
        .take(4)
        .collect();
    for step in 0..2 {
        assert!(sink.plan_read(&HistoryView::Head).expect("read").is_none());
        let whole = materialize_in_store_order_with(
            sink.read_all_records_physical().expect("read"),
            &HistoryView::Head,
        );
        assert_eq!(
            sink.read_all_records_with_view(&HistoryView::Head)
                .expect("read"),
            whole
        );
        if step == 0 {
            assert!(ingest_records(&some, &mut sink).is_success());
        }
    }
}

/// The versions of the past are not read to show the current code.
#[test]
fn a_view_of_the_current_code_reads_only_that() {
    let repo = Repo::new();
    for step in 0..12 {
        repo.write("a.rs", &format!("{}pub fn a() {{}}\n", "\n".repeat(step)));
        repo.commit("step", &format!("2026-04-{:02}T00:00:00Z", step + 1));
    }
    let mut sink = open(&repo.file("store"));
    place(&mut sink, &repo.scan_all("history.jsonl"));
    let reads = |view: &HistoryView| {
        sink.plan_read(view)
            .expect("read")
            .and_then(PlannedRead::plan)
            .expect("a plan")
            .versions_read()
    };
    let (head, all) = (reads(&HistoryView::Head), reads(&HistoryView::EveryCommit));
    assert!(head * 5 < all, "{head} of {all}");
}

/// The texts that the code vectors of a daemon are made from.
#[cfg(feature = "embeddings")]
fn code_texts(sink: &EmbeddedAletheiaSink) -> Vec<String> {
    let (mut cursor, mut found) = (None, BTreeMap::new());
    loop {
        let (texts, next) = sink.code_texts_after(cursor.as_ref(), 3).expect("texts");
        // A write that names a symbol again reads the same text.
        let ids: Vec<_> = texts.iter().map(|(id, _)| Arc::clone(id)).collect();
        assert_eq!(sink.code_texts(&ids).expect("texts"), texts);
        for (id, text) in texts {
            assert!(found.insert(id, text).is_none(), "each symbol comes once");
        }
        cursor = next;
        if cursor.is_none() {
            return found.into_values().flatten().collect();
        }
    }
}

/// The code vectors of a daemon stand for the symbols that are there now,
/// also when the older commits came later.
#[cfg(feature = "embeddings")]
#[test]
fn the_code_texts_are_those_of_the_newest_commit() {
    let repo = branched();
    fs::remove_file(repo.path().join("src/side.rs")).expect("removed");
    repo.write("src/a.rs", "pub fn new() -> u32 { 3 }\npub fn more() {}\n");
    repo.commit("drop side", "2026-05-01T00:00:00Z");
    let all = repo.scan_all("all.jsonl");
    let newest = repo.scan(
        "newest.jsonl",
        &ScanWindow::Count { max_commits: 1 },
        HistoryWalk::Topo,
    );
    for (store, graphs) in [("once", &[&all][..]), ("older later", &[&newest, &all])] {
        let mut sink = open(&repo.file(store));
        for graph in graphs {
            place(&mut sink, graph);
        }
        let texts = code_texts(&sink);
        let has = |part: &str| texts.iter().any(|text| text.contains(part));
        assert!(has("fn root") && has("fn more") && has("fn b"), "{texts:?}");
        assert!(has("u32{3}") && !has("u32{2}"), "{store}: {texts:?}");
        assert!(!has("fn side"), "{store}, a deleted symbol: {texts:?}");
    }
}

/// An observation that cites `target` as of `commit`.
fn pinned_claim(name: &str, target: &str, commit: &str) -> GraphRecord {
    let mut claim = GraphRecord::node(
        format!("agent_memory:v1:{name}"),
        NodeKind::Observation,
        None,
        None,
        None,
        "claim".to_owned(),
    );
    if let GraphRecord::Node {
        evidence_links,
        schema_version,
        ..
    } = &mut claim
    {
        *schema_version = crate::ir::AGENT_MEMORY_SCHEMA_VERSION;
        *evidence_links = Some(vec![crate::ir::EvidenceLink {
            target_record_id: Some(target.to_owned()),
            target_domain: "codegraph".to_owned(),
            relation: "OBSERVES".to_owned(),
            confidence: "0.9".to_owned(),
            as_of_commit: Some(commit.to_owned()),
            target_repo_relative_path: None,
            target_span: None,
            target_git_commit: None,
        }]);
    }
    claim
}

fn without_commit(mut record: GraphRecord) -> GraphRecord {
    if let GraphRecord::Node { temporal, .. } = &mut record {
        *temporal = None;
    }
    record
}

/// A benchmark run captured at one commit is not there at the next one.
#[test]
fn a_captured_record_does_not_carry_over_to_the_next_commit() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let mut sink = open(&repo.file("store"));
    ingest(&mut sink, &graph);
    let records = sink.read_all_records_physical().expect("read");
    let (base, next) = records
        .iter()
        .find_map(|record| {
            let base = record.history_delta()?.base_commit.clone()?;
            Some((base, record.temporal()?.git_commit.clone()))
        })
        .expect("a commit with a base");
    let temporal = records
        .iter()
        .find_map(|record| record.temporal().filter(|t| t.git_commit == base))
        .expect("the base has records")
        .clone();
    let id = "verification:v1:bench";
    let mut run = GraphRecord::node(
        id.to_owned(),
        NodeKind::BenchmarkRun,
        None,
        None,
        None,
        "run".to_owned(),
    )
    .with_temporal(temporal);
    if let GraphRecord::Node {
        domain,
        schema_version,
        ..
    } = &mut run
    {
        *domain = Some("verification".into());
        *schema_version = crate::ir::VERIFICATION_SCHEMA_VERSION;
    }
    let report = ingest_records(&[run], &mut sink);
    assert!(report.is_success(), "{report:?}");
    assert!(sink.has_observation_at_commit(id, &base));
    assert!(!sink.has_observation_at_commit(id, &next));
}

/// Issue #808: a pinned claim is stored where its symbol is live, whether or
/// not the commit changed the symbol, and is linked to the version live there.
/// The history may be in the store or in one batch with the claims, as in an
/// `eg export`.
#[test]
fn a_pinned_claim_is_stored_exactly_where_its_symbol_is_live() {
    let repo = branched();
    let graph = repo.scan_all("history.jsonl");
    let mut history_first = open(&repo.file("history-first"));
    ingest(&mut history_first, &graph);
    let live: BTreeMap<(String, String), GraphRecord> = history_first
        .read_all_records_with_view(&HistoryView::EveryCommit)
        .expect("read")
        .into_iter()
        .filter(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::Symbol,
                    ..
                }
            )
        })
        .filter_map(|record| {
            let commit = record.temporal()?.git_commit.clone();
            Some(((record.id().to_owned(), commit), without_commit(record)))
        })
        .collect();
    let symbols: BTreeSet<&str> = live.keys().map(|(id, _)| id.as_str()).collect();
    let commits: BTreeSet<&str> = live.keys().map(|(_, commit)| commit.as_str()).collect();

    let (mut claims, mut wanted, mut inherited) = (Vec::new(), BTreeMap::new(), 0);
    for &symbol in &symbols {
        for &commit in &commits {
            let claim = pinned_claim(&claims.len().to_string(), symbol, commit);
            if let Some(version) = live.get(&(symbol.to_owned(), commit.to_owned())) {
                wanted.insert(claim.id().to_owned(), version.clone());
                let lookup = &history_first.node_lookup;
                inherited += usize::from(lookup.node_for_commit(symbol, commit).is_none());
            }
            claims.push(claim);
        }
    }
    assert!(inherited > 0, "some pins name a commit without a change");
    assert!(wanted.len() < claims.len(), "some symbols are not live");

    let mut one_batch = open(&repo.file("one-batch"));
    let history = records_from_jsonl(&fs::read_to_string(&graph).expect("graph")).expect("records");
    let batch: Vec<GraphRecord> = history.into_iter().chain(claims.clone()).collect();
    let reports = [
        ingest_records(&claims, &mut history_first),
        ingest_records(&batch, &mut one_batch),
    ];
    for (report, sink) in reports.iter().zip([&history_first, &one_batch]) {
        assert_eq!(report.failed, claims.len() - wanted.len(), "{report:?}");
        assert!(
            report
                .failures
                .iter()
                .all(|failure| failure.message.contains("unresolved_evidence_commit")),
            "{:?}",
            report.failures
        );
        let linked: BTreeMap<String, GraphRecord> = sink
            .read_all_records_physical()
            .expect("read")
            .into_iter()
            .filter_map(|record| match record {
                GraphRecord::Edge {
                    id,
                    label: EdgeLabel::Observes,
                    source,
                    target,
                    ..
                } => {
                    let edge = *sink.edge_ids_by_record.get(&id)?.first()?;
                    let node = sink.db.get_edge_target(edge).expect("target");
                    let version = sink.read_node_record(&target, node).expect("version");
                    Some((source, without_commit(version)))
                }
                _ => None,
            })
            .collect();
        assert_eq!(linked, wanted);
    }
}
