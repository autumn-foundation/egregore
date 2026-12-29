//! A new extractor that reads a commit again corrects the store. It does not
//! make the code look changed.
//!
//! The tests give one commit two texts. To the store that is the same as one
//! text and two extractors.

use aletheia_egregore::engine::extract::{Extractor, Report, Repository, Snapshot};
use aletheia_egregore::engine::store::{
    EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Store, ValidTime, Value,
};

const CODE: &str = "\
/// Says hello.
pub fn greet() { describe() }
pub fn describe() {}
pub fn gone() {}
";

/// The same commit, read better.
const BETTER: &str = "\
/// Says hello, to a cat.
pub fn greet() { found() }
pub fn describe() {}
pub fn found() {}
";

const fn at(seconds: i64) -> ValidTime {
    ValidTime::from_seconds(seconds)
}

fn commit(sha: &str, dirty: bool) -> Snapshot {
    Snapshot {
        commit: Some(sha.to_owned()),
        dirty,
        ..Snapshot::default()
    }
}

/// Writes the code as a process does that has just started.
fn write(store: &Store, code: &str, snapshot: &Snapshot, seconds: i64) -> Report {
    let mut extractor = Extractor::new(store, repository());
    extractor.read("src/lib.rs", Some(code.as_bytes())).unwrap();
    extractor.write(snapshot, at(seconds)).unwrap()
}

fn repository() -> Repository {
    Repository::of(std::path::Path::new("/no/such/tree"), Some("demo"))
}

fn named(store: &Store, name: &str) -> NodeRef {
    let found = store
        .with(NodeLabel::Symbol, "name", &Value::from(name))
        .unwrap();
    assert_eq!(found.len(), 1, "{name}: {found:?}");
    found[0].clone()
}

/// The time and the doc of each version.
fn docs(store: &Store, node: &NodeRef) -> Vec<(ValidTime, Option<Value>)> {
    let history = store.history(node).unwrap().into_iter();
    let live = history.filter_map(Found::live);
    live.map(|v| (v.since, v.properties.get("doc").cloned()))
        .collect()
}

/// The time of each scan, and whether it was a correction.
fn scans(store: &Store) -> Vec<(Value, bool)> {
    let repo = repository().node().key.into();
    let mut scans: Vec<_> = store
        .with(NodeLabel::Ingest, "repo", &repo)
        .unwrap()
        .iter()
        .map(|node| {
            let ingest = store.get(node).unwrap().and_then(Found::live).unwrap();
            let corrects = ingest.properties.get("corrects") == Some(&Value::from(true));
            (ingest.properties["time"].clone(), corrects)
        })
        .collect();
    scans.sort_by_key(|(time, _)| format!("{time:?}"));
    scans
}

#[test]
fn a_better_reading_of_a_commit_is_not_a_change_of_the_code() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    write(&store, CODE, &commit("c1", false), 1);
    let (greet, gone) = (named(&store, "greet"), named(&store, "gone"));

    // The clock does not count: the next commit can be older than now.
    let report = write(&store, BETTER, &commit("c1", false), 1_000);
    let corrected = ValidTime::from_micros(at(1).micros() + 1);
    assert_eq!(report.at, Some(corrected));
    let better = Some(Value::from("Says hello, to a cat."));
    assert_eq!(docs(&store, &greet), [(at(1), better.clone())]);
    // What the old extractor missed or made up changes at one time, and the
    // scan of that time says what it is.
    let found = named(&store, "found");
    assert_eq!(docs(&store, &found), [(corrected, None)]);
    assert!(store.get(&gone).unwrap().and_then(Found::live).is_none());
    let call = EdgeRef::new(greet.clone(), EdgeLabel::Calls, found);
    assert!(store.edge(&call).unwrap().is_some());
    assert_eq!(store.edge_at(&call, at(1)).unwrap(), None);
    let time = |time: ValidTime| Value::from(time.micros());
    assert_eq!(
        scans(&store),
        [(time(at(1)), false), (time(corrected), true)]
    );

    // The same reading again says nothing new.
    assert_eq!(write(&store, BETTER, &commit("c1", false), 2_000).at, None);

    // The next commit has its own time.
    let next = BETTER.replace("a cat", "a dog");
    let report = write(&store, &next, &commit("c2", false), 2);
    assert_eq!(report.at, Some(at(2)));
    let dog = Some(Value::from("Says hello, to a dog."));
    assert_eq!(docs(&store, &greet), [(at(1), better), (at(2), dog)]);
}

#[test]
fn another_commit_or_a_dirty_tree_is_a_change() {
    let (clean, dirty) = (commit("c1", false), commit("c1", true));
    let no_commit = Snapshot::default();
    for (before, after) in [
        (&clean, &commit("c2", false)),
        (&clean, &dirty),
        (&dirty, &clean),
        (&dirty, &dirty),
        (&no_commit, &no_commit),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        write(&store, CODE, before, 1);
        write(&store, BETTER, after, 2);
        let docs = docs(&store, &named(&store, "greet"));
        let times: Vec<_> = docs.iter().map(|(since, _)| *since).collect();
        assert_eq!(times, [at(1), at(2)], "{before:?} then {after:?}");
        assert!(scans(&store).iter().all(|(_, corrects)| !corrects));
    }
}
