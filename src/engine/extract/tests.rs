//! What a write leaves behind when it stops half way.

use std::collections::BTreeMap;

use crate::crate_attribution::{ManifestPackageFact, ManifestParseOutcome};
use crate::engine::store::{
    Batch, EdgeLabel, Found, NodeLabel, NodeRef, Properties, Receipt, Store, ValidTime, Value,
};
use crate::git_command::git;

use crate::engine::extract::git::{Commit, commits};
use crate::engine::extract::history::Point;
use crate::engine::extract::write::{Plan, Step, apply, parts};
use crate::engine::extract::{Extractor, Repository, Snapshot};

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

/// Three commits, each with another function in the file.
fn three_commits(root: &std::path::Path) -> Vec<Commit> {
    let git = |args: &[&str]| {
        let output = git()
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-q", "-b", "trunk"]);
    std::fs::create_dir(root.join("src")).unwrap();
    for number in 0..3 {
        let code = format!("{CODE}fn number_{number}() {{}}\n");
        std::fs::write(root.join("src/lib.rs"), code).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "a change"]);
    }
    commits(root, None).unwrap()
}

/// Stops the first commit of a replay after each part. The next replay has
/// every commit, and not only the newest.
#[test]
fn a_first_commit_that_stops_half_way_is_not_a_scan() {
    let root = tempfile::tempdir().unwrap();
    let shas = three_commits(root.path());
    let mut stops = 1;
    loop {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut first = Extractor::new(&store, repository(&dir));
        first.read("src/lib.rs", Some(CODE.as_bytes())).unwrap();
        let snapshot = Snapshot {
            commit: Some(shas[0].sha.clone()),
            ..Snapshot::default()
        };
        let time = ValidTime::from_seconds(shas[0].time);
        let point = Point {
            node: repository(&dir).commit(&shas[0].sha),
            parent: None,
            time,
            properties: Properties::from([
                ("sha", shas[0].sha.as_str().into()),
                ("repo", repository(&dir).node().key.as_str().into()),
            ]),
        };
        let (plan, _) = first.plan(&snapshot, time, Some(point)).unwrap();
        let parts = parts(&plan.steps, 8);
        if stops == parts.len() {
            break;
        }
        for part in &parts[..stops] {
            apply(&store, part, plan.time, &mut Receipt::default()).unwrap();
        }
        // The window does not reach back to the commit that stopped.
        let mut next = Extractor::new(&store, repository(&dir));
        next.replay(root.path(), Some(1), |_| true).unwrap();
        for commit in &shas {
            let node = repository(&dir).commit(&commit.sha);
            let found = store.get(&node).unwrap().and_then(Found::live);
            assert!(found.is_some(), "after {stops} parts: {}", commit.sha);
        }
        stops += 1;
    }
    assert!(stops > 3);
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

fn package(name: &str) -> Vec<ManifestPackageFact> {
    vec![ManifestPackageFact {
        manifest_repo_relative_path: "Cargo.toml".to_owned(),
        outcome: ManifestParseOutcome::Package {
            name: name.to_owned(),
            targets: Vec::new(),
        },
    }]
}

enum Edit {
    Nothing,
    Read(&'static str, String),
    Unreadable(&'static str),
    Gone(&'static str),
}

/// An extractor does not work out the same tree again. After each write, a new
/// one, which works out all of it, must find nothing to add.
#[test]
fn a_write_of_the_same_code_leaves_what_a_new_extractor_would() {
    const PET: &str = "use crate::Dog;\npub fn pet(dog: &Dog) { dog.name(); }\n";
    let code = || Edit::Read("src/lib.rs", CODE.to_owned());
    let edited = CODE.replace("other()", "another()");
    // Whether it is the same code, and the name of the package.
    let writes = [
        (false, "one", code()),
        (true, "one", Edit::Nothing),
        (true, "one", code()),
        (true, "one", Edit::Gone("src/never.rs")),
        (false, "two", Edit::Nothing),
        (false, "two", Edit::Read("src/pet.rs", PET.to_owned())),
        (false, "two", Edit::Read("src/lib.rs", edited)),
        (false, "two", Edit::Unreadable("src/pet.rs")),
        (false, "two", Edit::Gone("src/pet.rs")),
    ];
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut kept = Extractor::new(&store, repository(&dir));
    let mut tree: BTreeMap<&str, Option<String>> = BTreeMap::new();
    for (number, (same, name, edit)) in (1..).zip(writes) {
        match edit {
            Edit::Nothing => {}
            Edit::Read(path, text) => {
                kept.read(path, Some(text.as_bytes())).unwrap();
                tree.insert(path, Some(text));
            }
            Edit::Unreadable(path) => {
                kept.read(path, None).unwrap();
                tree.insert(path, None);
            }
            Edit::Gone(path) => {
                kept.forget(path);
                tree.remove(path);
            }
        }
        let snapshot = Snapshot {
            commit: Some(format!("c{number}")),
            manifests: package(name),
            ..Snapshot::default()
        };
        let knows = kept.written.manifests.as_ref() == Some(&snapshot.manifests);
        assert_eq!(knows, same, "write {number}");
        let at = ValidTime::from_seconds(number);
        let done = kept.write(&snapshot, at).unwrap();
        assert_eq!(done.at, Some(at), "write {number}");

        let mut new = Extractor::new(&store, repository(&dir));
        for (path, text) in &tree {
            new.read(path, text.as_ref().map(String::as_bytes)).unwrap();
        }
        let found = new.write(&snapshot, at).unwrap();
        assert_eq!(found.at, None, "write {number}: {found:?}");
    }
}

/// A new extractor reads the whole tree again at each feed. It must plan writes
/// only for what changed: a plan for all files of a large repository takes
/// hundreds of megabytes.
#[test]
fn a_new_extractor_plans_no_step_for_a_file_that_the_store_has() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let read = |more: &str| {
        let mut extractor = Extractor::new(&store, repository(&dir));
        for file in 0..5 {
            let code = if file == 3 {
                format!("{CODE}{more}")
            } else {
                CODE.to_owned()
            };
            let path = format!("src/file_{file}.rs");
            extractor.read(&path, Some(code.as_bytes())).unwrap();
        }
        extractor
    };
    let scan = Snapshot::default();
    let first = read("").write(&scan, ValidTime::from_seconds(1)).unwrap();
    assert!(first.receipt.nodes.created > 50, "{first:?}");

    let about_a_file = |steps: &[Step]| -> Vec<String> {
        let of = |step: &Step| match step {
            Step::Put(node, _) | Step::Remove(node) | Step::Erase(node) => node.clone(),
            Step::Link(edge, _) | Step::Unlink(edge) => edge.source.clone(),
        };
        let is_code = |node: &NodeRef| matches!(node.label, NodeLabel::File | NodeLabel::Symbol);
        let nodes = steps.iter().map(of).filter(is_code);
        let found = nodes.filter_map(|node| store.get(&node).unwrap().and_then(Found::live));
        let mut paths: Vec<String> = found
            .filter_map(|version| match version.properties.get("path") {
                Some(Value::Text(path)) => Some(path.clone()),
                _ => None,
            })
            .collect();
        paths.sort();
        paths.dedup();
        paths
    };
    let time = ValidTime::from_seconds(2);
    let (same, _) = read("").plan(&scan, time, None).unwrap();
    assert_eq!(about_a_file(&same.steps), Vec::<String>::new());
    let (one, _) = read("pub fn more() {}\n").plan(&scan, time, None).unwrap();
    assert_eq!(about_a_file(&one.steps), ["demo/src/file_3.rs"]);

    // Something that the store lost is no reason to trust the rest of a file.
    let is_call = |step: &&Step| matches!(step, Step::Link(e, _) if e.label == EdgeLabel::Calls);
    let (fresh, _) = {
        let other = tempfile::tempdir().unwrap();
        let empty = Store::open(other.path()).unwrap();
        let mut extractor = Extractor::new(&empty, repository(&dir));
        extractor
            .read("src/file_1.rs", Some(CODE.as_bytes()))
            .unwrap();
        extractor.plan(&scan, time, None).unwrap()
    };
    let Some(Step::Link(call, _)) = fresh.steps.iter().find(is_call) else {
        panic!("the code has a call");
    };
    let mut batch = Batch::new(time);
    batch.unlink(call.clone()).unwrap();
    store.apply(&batch).unwrap();
    let (repair, _) = read("").plan(&scan, time, None).unwrap();
    assert_eq!(about_a_file(&repair.steps), ["demo/src/file_1.rs"]);
}
