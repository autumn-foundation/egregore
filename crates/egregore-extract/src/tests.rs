//! What a write leaves behind when it stops half way.

use egregore_store::{EdgeLabel, Found, NodeLabel, Properties, Receipt, Store, ValidTime};

use crate::history::Point;
use crate::write::{Plan, Step, apply, parts};
use crate::{Extractor, Repository, Snapshot};

const CODE: &str = "\
use std::fmt::Debug;

pub mod inner {
    pub mod deep {
        pub struct Cat;
        impl Cat {
            pub fn name(&self) {}
        }
    }
    pub fn call(cats: &[deep::Cat]) {
        cats[0].name();
        other();
    }
    fn other() {}
}
pub struct Dog;
impl Dog {
    pub fn name(&self) {}
}
";

fn repository(dir: &tempfile::TempDir) -> Repository {
    Repository::of(dir.path(), Some("demo"))
}

fn is_live(store: &Store, step: &Step) -> bool {
    let (Step::Put(node, _) | Step::Remove(node)) = step else {
        return false;
    };
    let about_the_scan = matches!(node.label, NodeLabel::Repo | NodeLabel::Ingest);
    !about_the_scan && store.get(node).unwrap().and_then(Found::live).is_some()
}

/// Stops the first scan after each part, and then the file is gone.
#[test]
fn a_scan_that_stops_half_way_leaves_nothing_that_the_next_one_misses() {
    let mut stops = 0;
    loop {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut first = Extractor::new(&store, repository(&dir));
        first.read("src/lib.rs", Some(CODE.as_bytes())).unwrap();
        let (plan, _) = first
            .plan(&Snapshot::default(), ValidTime::from_seconds(1), None)
            .unwrap();
        // As small as parts get. A node and its link stay together.
        let parts = parts(&plan.steps, 2);
        for part in &parts[..stops] {
            apply(&store, part, plan.time, &mut Receipt::default()).unwrap();
        }
        let mut next = Extractor::new(&store, repository(&dir));
        next.write(&Snapshot::default(), ValidTime::from_seconds(2))
            .unwrap();
        for step in &plan.steps {
            assert!(!is_live(&store, step), "after {stops} parts: {step:?}");
        }
        if stops == parts.len() {
            break;
        }
        stops += 1;
    }
    assert!(stops > 10);
}

/// A replay skips a commit that the store has, so its link must be there too.
#[test]
fn a_commit_never_comes_without_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let repository = repository(&dir);
    let point = Point {
        node: repository.commit("b"),
        parent: Some(repository.commit("a")),
        time: ValidTime::from_seconds(1),
        properties: Properties::new(),
    };
    let mut extractor = Extractor::new(&store, repository);
    extractor.read("src/lib.rs", Some(CODE.as_bytes())).unwrap();
    let (plan, _) = extractor
        .plan(&Snapshot::default(), point.time, Some(point))
        .unwrap();
    for most in 2..plan.steps.len() {
        let with_link = parts(&plan.steps, most).into_iter().filter(|part| {
            let put = |step: &Step| matches!(step, Step::Put(n, _) if n.label == NodeLabel::Commit);
            let link =
                |step: &Step| matches!(step, Step::Link(e, _) if e.label == EdgeLabel::ParentOf);
            part.iter().any(put) && part.iter().any(link)
        });
        assert_eq!(with_link.count(), 1, "parts of {most}");
    }
}

/// Stops the removal of a file after each part. The next scan completes it.
#[test]
fn a_removal_that_stops_half_way_is_completed() {
    let mut stops = 0;
    loop {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut extractor = Extractor::new(&store, repository(&dir));
        extractor.read("src/lib.rs", Some(CODE.as_bytes())).unwrap();
        extractor
            .write(&Snapshot::default(), ValidTime::from_seconds(1))
            .unwrap();
        extractor.forget("src/lib.rs");
        let (plan, _) = extractor
            .plan(&Snapshot::default(), ValidTime::from_seconds(2), None)
            .unwrap();
        let parts = parts(&plan.steps, 1);
        for part in &parts[..stops] {
            let mut receipt = Receipt::default();
            apply(&store, part, plan.time, &mut receipt).unwrap();
            // A removed node has at most the link that holds it.
            assert!(receipt.edges.deleted <= 1, "{part:?}");
        }
        let mut next = Extractor::new(&store, repository(&dir));
        next.write(&Snapshot::default(), ValidTime::from_seconds(3))
            .unwrap();
        for step in &plan.steps {
            assert!(!is_live(&store, step), "after {stops} parts: {step:?}");
        }
        assert_eq!(store.totals().edges, 0);
        if stops == parts.len() {
            break;
        }
        stops += 1;
    }
    assert!(stops > 20);
}

fn write(store: &Store, dir: &tempfile::TempDir, code: &str, sha: &str, seconds: i64) -> Plan {
    let mut extractor = Extractor::new(store, repository(dir));
    extractor.read("src/lib.rs", Some(code.as_bytes())).unwrap();
    let snapshot = Snapshot {
        commit: Some(sha.to_owned()),
        ..Snapshot::default()
    };
    let at = ValidTime::from_seconds(seconds);
    extractor.plan(&snapshot, at, None).unwrap().0
}

/// The times of the versions of `Dog`, which each text says otherwise.
fn times(store: &Store) -> Vec<ValidTime> {
    let dog = store
        .with(NodeLabel::Symbol, "name", &"Dog".into())
        .unwrap();
    let history = store.history(&dog[0]).unwrap().into_iter();
    history.filter_map(Found::live).map(|v| v.since).collect()
}

/// Stops the second write after each part. Then the next process writes the
/// same again. A correction stays one, and a commit never becomes one.
#[test]
fn a_write_that_stops_half_way_is_completed_as_what_it_was() {
    let changed = CODE.replace("pub struct Dog", "/// Barks.\npub struct Dog");
    let at = ValidTime::from_seconds;
    for (sha, wanted) in [("c1", 1), ("c2", 2)] {
        let mut stops = 0;
        loop {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path()).unwrap();
            let mut receipt = Receipt::default();
            let all = |plan: &Plan, receipt: &mut Receipt| {
                apply(&store, &plan.steps, plan.time, receipt).unwrap();
            };
            all(&write(&store, &dir, CODE, "c1", 1), &mut receipt);
            let plan = write(&store, &dir, &changed, sha, 2);
            assert_eq!(plan.time.corrects, sha == "c1");
            let parts = parts(&plan.steps, 2);
            for part in &parts[..stops] {
                apply(&store, part, plan.time, &mut receipt).unwrap();
            }
            all(&write(&store, &dir, &changed, sha, 3), &mut receipt);
            let times = times(&store);
            if wanted == 1 {
                assert_eq!(times, [at(1)], "after {stops} parts");
            } else {
                assert_eq!(times.len(), 2, "after {stops} parts");
                assert!(times[1] >= at(2), "after {stops} parts: {times:?}");
            }
            if stops == parts.len() {
                break;
            }
            stops += 1;
        }
        assert!(stops > 5);
    }
}
