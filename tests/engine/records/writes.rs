//! What each command that writes reports does to a store.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output};

use aletheia_egregore::engine::extract::{
    Dangling, Extractor, Repository, feeds, find, remove_repository, write_reports,
};
use aletheia_egregore::engine::store::read::{Entry, Way};
use aletheia_egregore::engine::store::{self, Batch, NodeLabel, Store, ValidTime};
use aletheia_egregore::engine::tools::questions::every;
use aletheia_egregore::engine::tools::{
    Author, Evidence, Failure, Observation, record_failure, record_observation,
};
use aletheia_egregore::ir::{EdgeLabel, GraphRecord, NodeKind};
use serde_json::Value;

use super::Pair;
use super::lanes::{Both, history, main_line, without_merges};
use super::reports::{CODE, HASH, Made, claims, feed, id_of, lines_of, symbol, work};

const AT: &str = "2026-12-20T10:00:00Z";

/// A store with the code and the reports of one repository.
pub struct Stores {
    new: Both,
    made: Made,
}

pub fn eg(words: &[&str], store: &Path) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_eg"));
    command.args(words).arg("--data-dir").arg(store);
    command.output().unwrap()
}

impl Stores {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/lib.rs"), CODE).unwrap();
        let pair = Pair::of(&[(root.path(), "demo")]);
        let mut made = Made {
            dir: tempfile::tempdir().unwrap(),
            batches: Vec::new(),
        };
        let task = feed(&mut made, root.path(), &pair.scan);
        claims(&mut made, &pair.scan, &task);
        work(&mut made);
        let stores = Self {
            new: Both::of(pair),
            made,
        };
        for (number, batch) in stores.made.batches.iter().enumerate() {
            let file = stores.file(&format!("{number}.jsonl"), batch);
            let done = Self::ingest(&file, &stores.new.store);
            assert!(done.status.success(), "{number}: {done:?}");
        }
        stores
    }

    #[cfg(feature = "embeddings")]
    pub fn new_store(&self) -> &Path {
        &self.new.store
    }

    fn file(&self, name: &str, records: &[GraphRecord]) -> String {
        let file = self.made.dir.path().join(name);
        std::fs::write(&file, lines_of(records.iter())).unwrap();
        file.to_str().unwrap().to_owned()
    }

    fn ingest(file: &str, store: &Path) -> Output {
        eg(&["ingest", file, "--adapter", "embedded"], store)
    }

    /// Runs a command on the store: its status and what it says.
    fn run(&self, words: &[&str]) -> (Option<i32>, String) {
        let (status, said) = Both::ask("--data-dir", &self.new.store, words);
        (status, said.concat())
    }

    fn records(&self, wanted: NodeKind) -> String {
        id_of(&self.made.batches.concat(), wanted)
    }
}

#[test]
fn a_report_retires_and_comes_back() {
    let stores = Stores::new();
    let seen = stores.records(NodeKind::Observation);
    let memory = ["memory", &seen];
    let before = stores.run(&memory);
    let retire = [
        "eg",
        "retire",
        &seen,
        "--reason",
        "operator-decision",
        "--transaction-time",
        AT,
    ];
    assert!(stores.run(&retire).1.contains("\"retired\""));
    // The same again changes nothing.
    assert!(stores.run(&retire).1.contains("already_retired"));
    let (_, said) = stores.run(&["retirement", &seen]);
    assert!(said.contains(AT), "{said}");
    let back = ["eg", "reinstate", &seen, "--reason", "it was right"];
    let back = [&back[..], &["--transaction-time", "2026-12-21T10:00:00Z"]].concat();
    assert!(stores.run(&back).1.contains("\"reinstated\""));
    stores.run(&["retirement", &seen]);
    assert_eq!(stores.run(&memory).0, before.0);
    let nothing = ["eg", "retire", "agent_memory:v1:none", "--reason"];
    let nothing = [&nothing[..], &["operator-decision"]].concat();
    assert_eq!(stores.run(&nothing).0, Some(2));
}

#[test]
fn a_forgotten_report_is_gone() {
    let stores = Stores::new();
    let failure = stores.records(NodeKind::Failure);
    let forget = ["eg", "forget", &failure, "--reason", "a secret"];
    let forget = [&forget[..], &["--transaction-time", AT]].concat();
    assert!(stores.run(&forget).1.contains("\"retracted\""));
    assert!(stores.run(&forget).1.contains("already_retracted"));
    let (_, said) = stores.run(&["failures", "--symbol", "open"]);
    assert!(!said.contains(&failure), "{said}");
    let code = symbol(&stores.new.scan, "open");
    let (status, _) = stores.run(&["eg", "forget", &code, "--reason", "no"]);
    assert_eq!(status, Some(1));
}

/// The IDs in the export of a store.
fn exported(stores: &Stores) -> BTreeSet<String> {
    let out = stores.made.dir.path().join("export.jsonl");
    let done = eg(
        &["export", "--out", out.to_str().unwrap()],
        &stores.new.store,
    );
    assert!(done.status.success(), "{done:?}");
    let text = std::fs::read_to_string(out).unwrap();
    let records = text.lines().map(serde_json::from_str::<GraphRecord>);
    records
        .map(|record| record.unwrap().id().to_owned())
        .collect()
}

/// It was forgotten for what it says, so no file gets it again.
#[test]
fn a_forgotten_report_that_comes_back_stays_out_of_the_export() {
    let stores = Stores::new();
    let failure = stores.records(NodeKind::Failure);
    assert!(exported(&stores).contains(&failure));
    let forget = ["eg", "forget", &failure, "--reason", "a secret"];
    stores.run(&[&forget[..], &["--transaction-time", AT]].concat());
    for (number, batch) in stores.made.batches.iter().enumerate() {
        let file = stores.file(&format!("again{number}.jsonl"), batch);
        assert!(Stores::ingest(&file, &stores.new.store).status.success());
    }
    let kept = stores.records(NodeKind::Observation);
    let there = exported(&stores);
    assert!(!there.contains(&failure) && there.contains(&kept));
}

/// A session has no node of its own: each of its reports keeps it.
/// The nodes that are deleted and still say something, and the places of errors
/// that no error names.
fn content_left(stores: &Stores) -> Vec<String> {
    let store = Store::open(&stores.new.store).unwrap();
    let mut left = Vec::new();
    for label in NodeLabel::ALL {
        let look = |entry: Entry| {
            let is_lone = label == NodeLabel::Frame
                && store.degree(entry.id(), Way::In, store::EdgeLabel::Mentions) == 0;
            if !entry.is_erased() && (!entry.live || is_lone) {
                left.push(entry.node().to_string());
            }
        };
        store.visit(every(label).text, &[], look).unwrap();
    }
    left
}

/// An `eg` before this one kept the content of what it removed. The same command
/// again takes it away.
#[test]
fn forgetting_again_erases_what_an_older_eg_kept() {
    let stores = Stores::new();
    let failure = stores.records(NodeKind::Failure);
    let forget = ["eg", "forget", &failure, "--reason", "a secret"];
    let forget = [&forget[..], &["--transaction-time", AT]].concat();
    assert!(stores.run(&forget).1.contains("\"retracted\""));
    assert_eq!(content_left(&stores), Vec::<String>::new());

    let store = Store::open(&stores.new.store).unwrap();
    let node = find(&store, &failure).unwrap().unwrap();
    let past = store.history(&node).unwrap();
    let said = past[0].clone().live().unwrap().properties;
    let mut batch = Batch::new(ValidTime::now());
    batch.put(node.clone(), said).unwrap();
    store.apply(&batch).unwrap();
    let mut batch = Batch::new(ValidTime::now());
    batch.remove(node).unwrap();
    store.apply(&batch).unwrap();
    store.save().unwrap();
    drop(store);
    assert_eq!(content_left(&stores).len(), 1);
    assert!(stores.run(&forget).1.contains("already_retracted"));
    assert_eq!(content_left(&stores), Vec::<String>::new());
}

/// The name of one repository can be the start of a path in another.
#[test]
fn a_repository_goes_without_the_deleted_code_of_another() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("store")).unwrap();
    let mut repositories = Vec::new();
    // Both files are at `demo/src/lib.rs` in the store.
    for (name, file) in [("demo", "src/lib.rs"), ("demo/src", "lib.rs")] {
        let root = dir.path().join(name.replace('/', "-"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let mark = name.replace('/', "_");
        let repository = Repository::of(&root, Some(name));
        let mut extractor = Extractor::new(&store, repository.clone());
        for text in [format!("pub fn {mark}_old() {{}}\n"), String::new()] {
            std::fs::write(root.join(file), text).unwrap();
            extractor.scan(&root, ValidTime::now()).unwrap();
        }
        repositories.push(repository);
    }
    let deleted = || {
        let mut deleted = Vec::new();
        let look = |entry: Entry| {
            deleted.extend(entry.stored.text("name").map(str::to_owned));
        };
        store
            .visit(every(NodeLabel::Symbol).text, &[], look)
            .unwrap();
        deleted.sort();
        deleted
    };
    assert_eq!(deleted(), ["demo_old", "demo_src_old"]);
    let gone = store.entry(&repositories[0].node()).unwrap().unwrap();
    let id = gone.stored.text("record").unwrap().to_owned();
    remove_repository(&store, &id).unwrap();
    assert_eq!(deleted(), ["demo_src_old"]);
}

#[test]
fn a_forgotten_part_of_a_report_is_gone() {
    let stores = Stores::new();
    let session = stores.records(NodeKind::AgentSession);
    let (_, before) = stores.run(&["sessions", "demo"]);
    assert!(before.contains(&session), "{before}");
    let forget = ["eg", "forget", &session, "--reason", "a secret"];
    let forget = [&forget[..], &["--transaction-time", AT]].concat();
    assert!(stores.run(&forget).1.contains("\"retracted\""));
    let (_, said) = stores.run(&["sessions", "demo"]);
    assert!(!said.contains(&session), "{said}");
    assert!(stores.run(&forget).1.contains("already_retracted"));
    // The reports of the session stay.
    let first = stores.records(NodeKind::Observation);
    assert_eq!(stores.run(&["memory", &first]).0, Some(0));
}

/// A candidate that an owner can decide on.
fn candidate(stores: &Stores, own: &str) -> GraphRecord {
    let known = format!("user_context:v1:{HASH}");
    let batches = stores.made.batches.iter().flatten();
    let mut found = batches.filter(|record| record.id() == known);
    let mut candidate = found.next().unwrap().clone();
    if let GraphRecord::Node {
        id,
        domain,
        valid_time,
        valid_time_source,
        ..
    } = &mut candidate
    {
        own.clone_into(id);
        *domain = Some("user_context".into());
        *valid_time = Some(AT.into());
        *valid_time_source = Some("observed_at".into());
    }
    candidate
}

#[test]
fn an_owner_decides_in_the_store() {
    let stores = Stores::new();
    let id = format!("user_context:v1:{}", HASH.replace('0', "f"));
    let file = stores.file("other.jsonl", &[candidate(&stores, &id)]);
    assert!(Stores::ingest(&file, &stores.new.store).status.success());
    let decide = ["eg", "decide", &id, "--outcome", "rejected"];
    let decide = [&decide[..], &["--rationale", "not a rule"]].concat();
    let done = stores.run(&decide);
    assert_eq!(done.0, Some(0), "{}", done.1);
    let (_, said) = Both::ask("--data-dir", &stores.new.store, &["candidates"]);
    assert!(!said.concat().contains(&id), "{said:?}");
    // The decision left the claims that it copied alone.
    let first = stores.records(NodeKind::Observation);
    for lane in [
        &["conflicts", "open"][..],
        &["memory", &first],
        &["belief-timeline", "open"],
    ] {
        let (status, said) = stores.run(lane);
        assert_eq!(status, Some(0), "{lane:?}: {said}");
    }
    // From a file, into the store.
    let from = ["eg", "decide", &id, "--outcome", "approved", "--graph"];
    let from = [&from[..], &[&file]].concat();
    assert_eq!(stores.run(&from).0, stores.run(&from).0);
}

#[test]
fn a_write_checks_what_it_replaces_in_the_store() {
    let stores = Stores::new();
    let (seen, open) = (
        stores.records(NodeKind::Observation),
        symbol(&stores.new.scan, "open"),
    );
    let out = stores.made.dir.path().join("write.jsonl");
    let write = |target: &str, store: &Path| {
        let words = [
            "write",
            "observation",
            "--agent-id",
            "ann",
            "--agent-kind",
            "claude-code",
            "--session-id",
            "s-2",
            "--observed-at",
            AT,
            "--source-handle",
            "notes",
            "--text",
            "open does not read",
            "--confidence",
            "0.9",
            "--evidence-target",
            &open,
            "--evidence-domain",
            "codegraph",
            "--supersedes",
            target,
            "--out",
            out.to_str().unwrap(),
        ];
        eg(&words, store).status.code()
    };
    assert_eq!(write(&seen, &stores.new.store), Some(0));
    // Code is no report, and nothing is there under the other ID.
    assert_eq!(write(&open, &stores.new.store), Some(1));
    assert_eq!(write("agent_memory:v1:none", &stores.new.store), Some(2));
}

#[test]
fn the_new_store_says_what_it_does_not_take() {
    let stores = Stores::new();
    let code = stores.file("code.jsonl", &stores.new.scan);
    let done = Stores::ingest(&code, &stores.new.store);
    let said = String::from_utf8_lossy(&done.stderr).into_owned();
    assert!(
        !done.status.success() && said.contains("eg refresh"),
        "{said}"
    );
    // So is a part of a scan without a symbol.
    let mut part = stores.new.scan.clone();
    part.retain(|record| {
        let coverage = NodeKind::ScanCoverage;
        matches!(record, GraphRecord::Node { kind, .. } if *kind == coverage)
    });
    assert!(!part.is_empty());
    let part = stores.file("part.jsonl", &part);
    let done = Stores::ingest(&part, &stores.new.store);
    assert!(!done.status.success(), "{done:?}");
    // A link to nothing: the report without it, or nothing at all.
    let mut lone = stores.made.batches.concat();
    let seen = stores.records(NodeKind::Decision);
    lone.retain(|record| record.id() == seen);
    if let Some(GraphRecord::Node {
        id, evidence_links, ..
    }) = lone.first_mut()
    {
        *id = "agent_memory:v1:lone".to_owned();
        for link in evidence_links.iter_mut().flatten() {
            link.target_record_id = Some("codegraph:v7:gone".to_owned());
        }
    }
    let file = stores.file("lone.jsonl", &lone[..1]);
    let refuse = ["ingest", &file, "--adapter", "embedded"];
    let refuse = [&refuse[..], &["--dangling-citation-policy", "reject-batch"]].concat();
    assert!(!eg(&refuse, &stores.new.store).status.success());
    let done = Stores::ingest(&file, &stores.new.store);
    let said = String::from_utf8_lossy(&done.stderr).into_owned();
    assert!(
        done.status.success() && said.contains("codegraph:v7:gone"),
        "{said}"
    );
    // The record still says what it cites, and an audit says that this is gone.
    let audit = ["audit", "evidence-links", "--data-dir"];
    let mut command = Command::new(env!("CARGO_BIN_EXE_eg"));
    let audit = command.args(audit).arg(&stores.new.store).output().unwrap();
    let said = String::from_utf8_lossy(&audit.stdout).into_owned();
    assert_eq!(audit.status.code(), Some(1), "{said}");
    assert!(
        said.contains("agent_memory:v1:lone") && said.contains("codegraph:v7:gone"),
        "{said}"
    );
    // One process at a time has it open.
    let open = Store::open(&stores.new.store).unwrap();
    let done = Stores::ingest(&file, &stores.new.store);
    let said = String::from_utf8_lossy(&done.stdout).into_owned();
    assert!(
        !done.status.success() && said.contains("store_contended"),
        "{said}"
    );
    drop(open);
}

#[test]
fn a_command_that_joins_logs_and_code_writes_the_same_file() {
    let stores = Stores::new();
    let out = stores.made.dir.path().join("out.jsonl");
    let out = out.to_str().unwrap();
    for command in ["resolve-frames", "link-logs"] {
        let output = eg(&[command, "--out", out], &stores.new.store);
        assert!(output.status.success(), "{command}: {output:?}");
        let written = std::fs::read_to_string(out).unwrap();
        // The same command over the records of the store in a file.
        let graph = stores.made.dir.path().join("graph.jsonl");
        let done = eg(
            &["export", "--out", graph.to_str().unwrap()],
            &stores.new.store,
        );
        assert!(done.status.success(), "{done:?}");
        let mut again = Command::new(env!("CARGO_BIN_EXE_eg"));
        again.args([command, "--out", out]);
        // `resolve-frames` takes the log graph by position. This one has the code too.
        if command == "link-logs" {
            again.arg("--graph");
        }
        let again = again.arg(&graph).output().unwrap();
        assert!(again.status.success(), "{command}: {again:?}");
        assert_eq!(output.stdout, again.stdout, "{command}");
        assert_eq!(written, std::fs::read_to_string(out).unwrap(), "{command}");
        assert!(written.lines().count() > 3, "{command}");
    }
}

#[test]
fn inspect_counts_what_the_store_has() {
    let stores = Stores::new();
    let inspect = |store: &Path, more: &[&str]| {
        let output = eg(&[&["inspect"], more].concat(), store);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let json = |store: &Path| serde_json::from_str::<Value>(&inspect(store, &[])).unwrap();
    let new = json(&stores.new.store);
    let repositories = new["repositories"].as_array().unwrap();
    assert_eq!(repositories.len(), 1, "{new}");
    assert_eq!(new["schema_versions"]["codegraph:Symbol:1"], 2, "{new}");
    let text = inspect(&stores.new.store, &["--format", "text"]);
    assert!(
        text.contains("Deterministic Source Facts") && text.contains("repository: "),
        "{text}"
    );
    let empty = tempfile::tempdir().unwrap();
    drop(Store::open(empty.path()).unwrap());
    let output = eg(&["inspect"], empty.path());
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(
        !output.status.success() && said.contains("eg refresh"),
        "{said}"
    );
}

#[test]
fn a_forgotten_repository_is_gone_with_its_reports() {
    let stores = Stores::new();
    let forget = |more: &[&str]| {
        let words = ["forget-repo", "demo", "--reason", "done with it"];
        let words = [&words[..], &["--transaction-time", AT], more].concat();
        let output = eg(&words, &stores.new.store);
        assert!(output.status.success(), "{output:?}");
        let answer = serde_json::from_slice::<Value>(&output.stdout).unwrap();
        assert_eq!(answer["reason"], "done with it", "{answer}");
        answer
    };
    let planned = forget(&[]);
    assert_eq!(planned["action"], "dry_run");
    let reports = &planned["planned"]["by_domain"]["agent_memory"];
    assert!(reports.as_u64() > Some(0), "{planned}");
    assert_eq!(forget(&["--confirm"])["action"], "evicted");
    assert_eq!(forget(&["--confirm"])["action"], "already_evicted");
    assert_eq!(forget(&[])["action"], "already_evicted");
    for lane in [
        &["symbol", "open"][..],
        &["symbols", "*"],
        &["failures", "--symbol", "open"],
        &["conflicts", "open"],
        &["task-list"],
    ] {
        let (_, said) = stores.run(lane);
        let failure = stores.records(NodeKind::Failure);
        assert!(!said.contains(&failure), "{lane:?}: {said}");
        assert!(!said.contains("src/lib.rs"), "{lane:?}: {said}");
    }
    assert_eq!(content_left(&stores), Vec::<String>::new());
    // No code and no log of it stays.
    let left = eg(&["inspect"], &stores.new.store);
    let left: Value = serde_json::from_slice(&left.stdout).unwrap();
    assert_eq!(left["repositories"], serde_json::json!([]));
    for gone in ["Runtime Observations", "Deterministic Source Facts"] {
        assert!(left["domain_counts"][gone].is_null(), "{left}");
    }
    let words = ["forget-repo", "nobody", "--reason", "x"];
    assert_eq!(eg(&words, &stores.new.store).status.code(), Some(2));
}

/// The repository is back, but its export says no more than before.
#[test]
fn a_forgotten_repository_that_comes_back_stays_out_of_the_export() {
    let stores = Stores::new();
    let words = ["forget-repo", "demo", "--reason", "done", "--confirm"];
    let failure = stores.records(NodeKind::Failure);
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/lib.rs"), CODE).unwrap();
    assert!(exported(&stores).contains(&failure));
    assert!(eg(&words, &stores.new.store).status.success());
    let store = Store::open(&stores.new.store).unwrap();
    let demo = Repository::of(root.path(), Some("demo"));
    let mut extractor = Extractor::new(&store, demo);
    extractor.scan(root.path(), ValidTime::now()).unwrap();
    store.save().unwrap();
    drop(extractor);
    drop(store);
    for (number, batch) in stores.made.batches.iter().enumerate() {
        let file = stores.file(&format!("again{number}.jsonl"), batch);
        assert!(Stores::ingest(&file, &stores.new.store).status.success());
    }
    assert!(!exported(&stores).contains(&failure));
}

/// A decision with another ID and links to one target.
fn about(stores: &Stores, name: &str, target: &str, commit: Option<&str>) -> GraphRecord {
    let decision = stores.records(NodeKind::Decision);
    let made = stores.made.batches.concat();
    let mut record = made.into_iter().find(|r| r.id() == decision).unwrap();
    if let GraphRecord::Node {
        id, evidence_links, ..
    } = &mut record
    {
        *id = format!("agent_memory:v1:{name}");
        for link in evidence_links.iter_mut().flatten() {
            link.target_record_id = Some(target.to_owned());
            link.as_of_commit = commit.map(str::to_owned);
        }
    }
    record
}

/// More reports than one transaction takes, and the last one has a link to
/// nothing.
#[test]
fn a_refused_batch_writes_none_of_its_reports() {
    let stores = Stores::new();
    let open = symbol(&stores.new.scan, "open");
    let good = about(&stores, "good", &open, None);
    let mut many: Vec<GraphRecord> = (0..4_100)
        .map(|n| {
            let mut one = good.clone();
            if let GraphRecord::Node { id, .. } = &mut one {
                *id = format!("agent_memory:v1:good{n}");
            }
            one
        })
        .collect();
    many.push(about(&stores, "lone", "codegraph:v7:gone", None));
    let file = stores.file("many.jsonl", &many);
    let words = ["ingest", &file, "--adapter", "embedded"];
    let words = [&words[..], &["--dangling-citation-policy", "reject-batch"]].concat();
    let done = eg(&words, &stores.new.store);
    assert!(!done.status.success(), "{done:?}");
    let store = Store::open(&stores.new.store).unwrap();
    assert!(find(&store, many[0].id()).unwrap().is_none());
}

/// A claim about code at a commit that did not have the code is no evidence.
#[test]
fn a_report_about_a_commit_without_the_code_is_refused() {
    let root = tempfile::tempdir().unwrap();
    without_merges(root.path());
    let pair = history(root.path());
    let line = main_line(root.path());
    let more = symbol(&pair.scan, "more");
    let stores = Stores {
        new: Both::of(pair),
        made: Stores::new().made,
    };
    // `more` came with the third commit.
    let early = about(&stores, "early", &more, Some(&line[1]));
    let right = about(&stores, "right", &more, Some(&line[2]));
    let file = stores.file("pins.jsonl", &[early, right]);
    let words = ["ingest", &file, "--adapter", "embedded"];
    let refuse = [&words[..], &["--dangling-citation-policy", "reject-batch"]].concat();
    let has = |name: &str| {
        let store = Store::open(&stores.new.store).unwrap();
        let id = format!("agent_memory:v1:{name}");
        find(&store, &id).unwrap().is_some()
    };
    for (words, kept) in [(&refuse[..], false), (&words, true)] {
        let done = eg(words, &stores.new.store);
        let said = String::from_utf8_lossy(&done.stderr).into_owned();
        assert!(!done.status.success(), "{said}");
        assert!(said.contains("unresolved_evidence_commit"), "{said}");
        assert!(!has("early"));
        assert_eq!(has("right"), kept);
    }
}

/// What the tools of `eg mcp` write joins its code in the lanes, as what
/// `eg ingest` writes does. The two name one symbol differently.
#[test]
fn a_claim_of_a_tool_joins_its_code_in_the_lanes() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    let file = root.path().join("src/lib.rs");
    std::fs::write(&file, "pub fn helper() {}\npub fn other() {}\n").unwrap();
    let pair = Pair::of(&[(root.path(), "demo")]);
    let helper = symbol(&pair.scan, "helper");
    let author = Author {
        agent: "vesper",
        kind: "other",
        session: "s-1",
        observed_at: AT,
        source: "notes",
    };
    let about = [Evidence {
        id: &helper,
        domain: "codegraph",
        commit: None,
    }];
    let said = Observation {
        author,
        text: "helper does nothing",
        confidence: Some(0.9),
        evidence: &about,
    };
    let said = record_observation(&pair.store, &said).unwrap();
    assert_eq!(said["ok"], true, "{said}");
    let tasks = r#"{"kind":"header","schema_version":1,"project_slug":"demo","created_at":"2026-12-20T10:00:00Z"}
{"kind":"task","local_id":"fix","title":"Fix it","body":"Now.","status":"open","priority":"high","assignees":[],"labels":[],"created_at":"2026-12-20T10:00:00Z","updated_at":"2026-12-20T10:00:00Z"}"#;
    feeds::project(&pair.store, tasks).unwrap();
    let reports = aletheia_egregore::engine::records::reports(&pair.store).unwrap();
    let task = id_of(&reports.records, NodeKind::Task);
    let (on, tasks) = ([helper.as_str()], [task.as_str()]);
    let failed = Failure {
        author,
        kind: "assumption_rejected",
        text: "helper is not pure",
        failed_on: &on,
        tasks: &tasks,
        ..Failure::default()
    };
    let failed = record_failure(&pair.store, &failed).unwrap();
    assert_eq!(failed["ok"], true, "{failed}");

    let both = Both::of(pair);
    let ask = |lane: &[&str]| -> Value {
        let (status, said) = Both::ask("--data-dir", &both.store, lane);
        assert_eq!(status, Some(0), "{lane:?}: {said:?}");
        serde_json::from_str(&said.concat()).unwrap()
    };
    let count = |answer: &Value, section: &str| answer[section].as_array().unwrap().len();
    for lane in [&["context", "helper"][..], &["subsystem", "src"]] {
        let answer = ask(lane);
        assert_eq!(count(&answer, "observations"), 2, "{lane:?}: {answer}");
        assert_eq!(
            answer["project_state"][0]["record_id"], *task,
            "{lane:?}: {answer}"
        );
        let link = &answer["observations"][0]["evidence_links"][0];
        assert_eq!(link["target_record_id"], *helper, "{lane:?}: {answer}");
        assert_eq!(answer.get("unjoined_claims"), None, "{lane:?}: {answer}");
    }
    let failures = ask(&["failures", "helper"]);
    assert_eq!(count(&failures, "agent_failures"), 1, "{failures}");
    assert_eq!(ask(&["eg", "audit", "evidence-links"])["ok"], true);
    // Nobody wrote about this one, and nothing is missing.
    let other = ask(&["context", "other"]);
    assert_eq!(count(&other, "observations"), 0, "{other}");
    assert_eq!(other.get("unjoined_claims"), None, "{other}");

    // The symbol gets another name. Its claims stay with the old one.
    std::fs::write(&file, "pub fn renamed() {}\npub fn other() {}\n").unwrap();
    let store = Store::open(&both.store).unwrap();
    Extractor::new(&store, Repository::of(root.path(), Some("demo")))
        .scan(root.path(), ValidTime::from_seconds(9))
        .unwrap();
    store.save().unwrap();
    drop(store);
    for lane in [
        &["context", "renamed"][..],
        &["context", "renamed", "--max-tokens", "4000"],
        &["subsystem", "src"],
    ] {
        let answer = ask(lane);
        assert_eq!(count(&answer, "observations"), 0, "{lane:?}: {answer}");
        assert_eq!(answer["unjoined_claims"]["count"], 2, "{lane:?}: {answer}");
    }
}

/// The store keeps the evidence of a claim as a field. A lane that walks edges
/// needs the edge, and so does a file that `eg export` writes (issue #907).
#[test]
fn a_cited_symbol_is_joined_to_its_claim_by_an_edge() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("lib.rs");
    std::fs::write(&file, "pub fn seen() {}\npub fn spare() {}\n").unwrap();
    let pair = Pair::of(&[(root.path(), "demo")]);
    let mut made = Made {
        dir: tempfile::tempdir().unwrap(),
        batches: Vec::new(),
    };
    let seen = symbol(&pair.scan, "seen");
    let about = format!("--confidence|0.9|--evidence-target|{seen}|--evidence-domain|codegraph");
    let claims = [
        ("observation", "OBSERVES", "--text|it is hot".to_owned()),
        (
            "decision",
            "HAS_EVIDENCE",
            "--decision|keep it|--rationale|it works|--scope|lib.rs".to_owned(),
        ),
        (
            "failure",
            "FAILED_ON",
            format!("--failure-kind|assumption_rejected|--text|it broke|--failed-on|{seen}"),
        ),
    ]
    .map(|(what, label, said)| {
        let args = if what == "failure" {
            said
        } else {
            format!("{said}|{about}")
        };
        let kind = match what {
            "observation" => NodeKind::Observation,
            "decision" => NodeKind::Decision,
            _ => NodeKind::Failure,
        };
        (id_of(&made.write(what, AT, &args), kind), label)
    });
    for batch in &made.batches {
        write_reports(&pair.store, batch, None, Dangling::Refuse).unwrap();
    }
    let both = Both::of(pair);
    let ask = |lane: &[&str]| Both::ask("--data-dir", &both.store, lane);
    for (claim, label) in &claims {
        let (status, said) = ask(&["evidence-path", claim, &seen]);
        assert_eq!(status, Some(0), "{label}: {said:?}");
        assert!(said.concat().contains(label), "{label}: {said:?}");
    }
    let (_, blind) = ask(&["blind-spots", "--kind", "symbol"]);
    let blind: Value = serde_json::from_str(&blind.concat()).unwrap();
    let blind = blind["blind_spots"].as_array().unwrap();
    assert_eq!(blind.len(), 1, "{blind:?}");
    assert_ne!(blind[0]["record_id"], *seen, "{blind:?}");
    let (status, health) = ask(&["eg", "audit", "memory-evidence-health"]);
    assert_eq!(status, Some(0), "{health:?}");
    assert!(
        !health.concat().contains("array_without_edge"),
        "{health:?}"
    );

    // Each link is one edge, and a new store takes the file.
    let out = made.dir.path().join("export.jsonl");
    let export = |out: &Path| -> Vec<(String, String)> {
        let done = eg(&["export", "--out", out.to_str().unwrap()], &both.store);
        assert!(done.status.success(), "{done:?}");
        let text = std::fs::read_to_string(out).unwrap();
        let records = text
            .lines()
            .map(|line| GraphRecord::from_json_str(line).unwrap());
        let edges = records.filter_map(|record| match record {
            GraphRecord::Edge {
                id, label, target, ..
            } if target == seen => Some((label.as_str().to_owned(), id)),
            _ => None,
        });
        let labels = claims.iter().map(|(_, label)| *label).collect::<Vec<_>>();
        edges
            .filter(|(label, _)| labels.contains(&label.as_str()))
            .collect()
    };
    let edges = export(&out);
    assert_eq!(edges.len(), 3, "{edges:?}");

    // An edge that somebody forgot does not come back.
    let (_, forgotten) = edges
        .iter()
        .find(|(label, _)| label == "OBSERVES")
        .unwrap()
        .clone();
    let done = eg(&["forget", &forgotten, "--reason", "wrong"], &both.store);
    assert!(done.status.success(), "{done:?}");
    assert!(!export(&out).iter().any(|(_, id)| *id == forgotten));
    let (status, _) = ask(&["evidence-path", &claims[0].0, &seen]);
    assert_eq!(status, Some(1));
}

/// A graph file with an index is read in part. The claims about code that is not
/// there are still counted over all of it.
#[test]
fn an_indexed_graph_counts_the_claims_without_code() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("lib.rs"), "pub fn a() {}\npub fn b() {}\n").unwrap();
    let pair = Pair::of(&[(root.path(), "demo")]);
    let mut made = Made {
        dir: tempfile::tempdir().unwrap(),
        batches: Vec::new(),
    };
    let gone = format!("codegraph:v12:{HASH}");
    for target in [&symbol(&pair.scan, "b"), &gone] {
        made.write(
            "observation",
            AT,
            &format!("--text|seen|--confidence|0.9|--evidence-target|{target}"),
        );
    }
    // This one cites nothing that is there, and an edge joins it to `b`.
    let args = format!("--text|linked|--confidence|0.9|--evidence-target|{gone}");
    let linked = id_of(&made.write("observation", AT, &args), NodeKind::Observation);
    let edge = GraphRecord::project_edge(
        EdgeLabel::MentionsSymbol,
        linked,
        symbol(&pair.scan, "b"),
        None,
        "by link-evidence".to_owned(),
    );
    // Two claims that a later write changed: both cited `b`, and now cite
    // nothing that is there. An edge joins the second one to `b`.
    let live = symbol(&pair.scan, "b");
    let mut changed = Vec::new();
    for text in ["changed", "changed and linked"] {
        let args = format!("--text|{text}|--confidence|0.9|--evidence-target|{live}");
        let batch = made.write("observation", AT, &args);
        let id = id_of(&batch, NodeKind::Observation);
        let mut claim = batch.into_iter().find(|record| record.id() == id).unwrap();
        if let GraphRecord::Node {
            evidence_links: Some(links),
            ..
        } = &mut claim
        {
            links[0].target_record_id = Some(gone.clone());
        }
        changed.push(claim);
    }
    changed.push(GraphRecord::project_edge(
        EdgeLabel::MentionsSymbol,
        changed[1].id().to_owned(),
        live,
        None,
        "by link-evidence".to_owned(),
    ));
    let graph = made.dir.path().join("graph.jsonl");
    let all = pair.scan.iter().chain(made.batches.iter().flatten());
    let all = all.chain([&edge]).chain(&changed);
    std::fs::write(&graph, lines_of(all)).unwrap();
    let ask = || Both::ask("--graph", &graph, &["context", "a"]);
    let whole = ask();
    let graph_file = graph.to_str().unwrap();
    let index = Command::new(env!("CARGO_BIN_EXE_eg"))
        .args(["index", graph_file])
        .output()
        .unwrap();
    assert!(index.status.success(), "{index:?}");
    assert_eq!(ask(), whole);
    let answer: Value = serde_json::from_str(&whole.1.concat()).unwrap();
    assert_eq!(answer["unjoined_claims"]["count"], 2, "{answer}");
}

/// The ID that a tool shows for a record of the store.
fn shown(store: &Store, id: &str) -> String {
    let node = find(store, id).unwrap().unwrap();
    format!("{}:{}", node.label.name(), node.key)
}

/// An agent gives the ID that a tool gave it, and every command knows it.
#[test]
fn a_command_takes_the_id_of_a_tool() {
    let stores = Stores::new();
    let code = symbol(&stores.new.scan, "open");
    let repository = id_of(&stores.new.scan, NodeKind::Repository);
    let seen = stores.records(NodeKind::Observation);
    let store = Store::open(&stores.new.store).unwrap();
    let [code_shown, seen_shown, repo_shown] =
        [&code, &seen, &repository].map(|id| shown(&store, id));
    drop(store);
    assert!(code_shown.starts_with("Symbol:"), "{code_shown}");

    for (lane, shown, id) in [
        (&["memory"][..], &seen_shown, &seen),
        (&["retirement"], &seen_shown, &seen),
        (&["deps"], &code_shown, &code),
        (&["resolve"], &code_shown, &code),
        (&["failures"], &code_shown, &code),
        (&["belief-timeline"], &code_shown, &code),
        (&["transitive-callees"], &code_shown, &code),
        (&["context", "open", "--candidate"], &code_shown, &code),
        (&["sessions"], &repo_shown, &repository),
    ] {
        let asked = stores.run(&[lane, &[shown.as_str()]].concat());
        assert_eq!(asked.0, Some(0), "{lane:?}: {}", asked.1);
        assert_eq!(asked, stores.run(&[lane, &[id.as_str()]].concat()));
    }
    // A lane also finds the store that `egregore.toml` pins.
    let pinned = tempfile::tempdir().unwrap();
    let config = format!("data_dir = {:?}\n", stores.new.store.to_str().unwrap());
    std::fs::write(pinned.path().join("egregore.toml"), config).unwrap();
    let mut lane = Command::new(env!("CARGO_BIN_EXE_eg"));
    lane.args(["query", "deps", &code_shown]);
    let output = lane.current_dir(pinned.path()).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    // One that the store does not have is not taken for another.
    let (status, said) = stores.run(&["memory", "Observation:none"]);
    assert_eq!(status, Some(2), "{said}");
    assert!(said.contains("Observation:none"), "{said}");

    let retire = ["eg", "retire", &seen_shown, "--reason", "operator-decision"];
    let (status, said) = stores.run(&retire);
    assert_eq!(status, Some(0), "{said}");
    assert!(said.contains(&seen), "{said}");
    // A reason is free text, and stays.
    let forget = ["eg", "forget", &seen_shown, "--reason", &seen_shown];
    let (status, said) = stores.run(&forget);
    assert_eq!(status, Some(0), "{said}");
    assert!(
        said.contains("\"retracted\"") && said.contains(&seen) && said.contains(&seen_shown),
        "{said}"
    );
    // What is forgotten still has its ID.
    assert!(stores.run(&forget).1.contains("already_retracted"));
}

/// `eg write` has no store, so the claim keeps the ID that it got. The lanes
/// join it all the same.
#[test]
fn a_claim_about_the_id_of_a_tool_joins_its_target() {
    let mut stores = Stores::new();
    let store = Store::open(&stores.new.store).unwrap();
    let code = symbol(&stores.new.scan, "open");
    let check = stores.records(NodeKind::Verification);
    let [code_shown, check_shown] = [&code, &check].map(|id| shown(&store, id));
    drop(store);
    let count = |stores: &Stores| {
        let (status, said) = stores.run(&["context", "open"]);
        assert_eq!(status, Some(0), "{said}");
        let answer: Value = serde_json::from_str(&said).unwrap();
        answer["observations"].as_array().unwrap().len()
    };
    let before = count(&stores);
    let broken = |stores: &Stores| {
        let (_, said) = stores.run(&["eg", "audit", "evidence-links"]);
        let answer: Value = serde_json::from_str(&said).unwrap();
        answer["broken_edge_count"].clone()
    };
    let broken_before = broken(&stores);

    for (target, domain, text) in [
        (&code_shown, "codegraph", "open is cold"),
        (&check_shown, "verification", "the check is right"),
    ] {
        let args = format!(
            "--text|{text}|--confidence|0.9|--evidence-target|{target}|--evidence-domain|{domain}"
        );
        let records = stores.made.write("observation", AT, &args);
        let file = stores.file("claim.jsonl", &records);
        let done = Stores::ingest(&file, &stores.new.store);
        assert!(done.status.success(), "{done:?}");
    }
    assert_eq!(count(&stores), before + 1);
    assert_eq!(broken(&stores), broken_before);

    let store = Store::open(&stores.new.store).unwrap();
    let reports = aletheia_egregore::engine::records::reports(&store).unwrap();
    let targets: BTreeSet<&str> = reports
        .records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node { evidence_links, .. } => evidence_links.as_ref(),
            _ => None,
        })
        .flatten()
        .filter_map(|link| link.target_record_id.as_deref())
        .collect();
    assert!(targets.contains(&*code) && targets.contains(&*check));
    assert!(!targets.contains(&*code_shown) && !targets.contains(&*check_shown));
}

/// A record of each kind that a tool can show has its ID back.
#[test]
fn every_node_of_a_record_has_its_record_id() {
    let stores = Stores::new();
    let store = Store::open(&stores.new.store).unwrap();
    let all = stores
        .new
        .scan
        .iter()
        .chain(stores.made.batches.iter().flatten());
    let mut labels = BTreeSet::new();
    for record in all {
        let GraphRecord::Node { id, .. } = record else {
            continue;
        };
        let Some(node) = find(&store, id).unwrap() else {
            continue;
        };
        let shown = format!("{}:{}", node.label.name(), node.key);
        let found = aletheia_egregore::engine::records::id_of(&store, &shown).unwrap();
        assert_eq!(found.as_deref(), Some(id.as_str()), "{shown}");
        labels.insert(node.label.name());
    }
    for label in [
        "Symbol",
        "File",
        "Repo",
        "Task",
        "Observation",
        "Check",
        "Run",
        "Post",
    ] {
        assert!(labels.contains(label), "{label}: {labels:?}");
    }
}
