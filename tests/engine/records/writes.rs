//! Each command that writes reports does to the new store what it does to one
//! of the old layout.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output};

use aletheia_egregore::engine::extract::{Extractor, Repository, find};
use aletheia_egregore::engine::store::{Store, ValidTime};
use aletheia_egregore::ir::{GraphRecord, NodeKind};
use serde_json::Value;

use super::Pair;
use super::lanes::{Both, history, main_line, without_merges};
use super::reports::{CODE, HASH, Made, claims, feed, id_of, lines_of, symbol, work};

const AT: &str = "2026-12-20T10:00:00Z";

/// A store of each kind with the same records.
pub struct Stores {
    old: tempfile::TempDir,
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
            old: tempfile::tempdir().unwrap(),
            new: Both::of(pair),
            made,
        };
        let all = stores.file("scan.jsonl", &stores.new.scan);
        assert!(Self::ingest(&all, stores.old.path()).status.success());
        for (number, batch) in stores.made.batches.iter().enumerate() {
            let file = stores.file(&format!("{number}.jsonl"), batch);
            for store in [stores.old.path(), &stores.new.store] {
                let done = Self::ingest(&file, store);
                assert!(done.status.success(), "{number}: {done:?}");
            }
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

    /// Runs a command on both, and gives its one answer.
    #[track_caller]
    fn both(&self, words: &[&str]) -> (Option<i32>, String) {
        let ask = |store: &Path| Both::ask("--data-dir", store, words);
        let (old, new) = (ask(self.old.path()), ask(&self.new.store));
        assert_eq!(old, new, "{words:?}");
        (old.0, old.1.concat())
    }

    fn records(&self, wanted: NodeKind) -> String {
        id_of(&self.made.batches.concat(), wanted)
    }
}

#[test]
fn a_report_retires_and_comes_back_as_in_the_old_store() {
    let stores = Stores::new();
    let seen = stores.records(NodeKind::Observation);
    let memory = ["memory", &seen];
    let before = stores.both(&memory);
    let retire = [
        "eg",
        "retire",
        &seen,
        "--reason",
        "operator-decision",
        "--transaction-time",
        AT,
    ];
    assert!(stores.both(&retire).1.contains("\"retired\""));
    // The same again changes nothing.
    assert!(stores.both(&retire).1.contains("already_retired"));
    let (_, said) = stores.both(&["retirement", &seen]);
    assert!(said.contains(AT), "{said}");
    let back = ["eg", "reinstate", &seen, "--reason", "it was right"];
    let back = [&back[..], &["--transaction-time", "2026-12-21T10:00:00Z"]].concat();
    assert!(stores.both(&back).1.contains("\"reinstated\""));
    stores.both(&["retirement", &seen]);
    assert_eq!(stores.both(&memory).0, before.0);
    let nothing = ["eg", "retire", "agent_memory:v1:none", "--reason"];
    let nothing = [&nothing[..], &["operator-decision"]].concat();
    assert_eq!(stores.both(&nothing).0, Some(2));
}

#[test]
fn a_forgotten_report_is_gone_as_in_the_old_store() {
    let stores = Stores::new();
    let failure = stores.records(NodeKind::Failure);
    let forget = ["eg", "forget", &failure, "--reason", "a secret"];
    let forget = [&forget[..], &["--transaction-time", AT]].concat();
    assert!(stores.both(&forget).1.contains("\"retracted\""));
    assert!(stores.both(&forget).1.contains("already_retracted"));
    let (_, said) = stores.both(&["failures", "--symbol", "open"]);
    assert!(!said.contains(&failure), "{said}");
    let code = symbol(&stores.new.scan, "open");
    let (status, _) = stores.both(&["eg", "forget", &code, "--reason", "no"]);
    assert_eq!(status, Some(1));
}

/// The IDs in the export of a store.
fn exported(stores: &Stores, store: &Path) -> BTreeSet<String> {
    let out = stores.made.dir.path().join("export.jsonl");
    let done = eg(&["export", "--out", out.to_str().unwrap()], store);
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
    let both = [stores.old.path(), &stores.new.store];
    for store in both {
        assert!(exported(&stores, store).contains(&failure));
    }
    let forget = ["eg", "forget", &failure, "--reason", "a secret"];
    stores.both(&[&forget[..], &["--transaction-time", AT]].concat());
    for (number, batch) in stores.made.batches.iter().enumerate() {
        let file = stores.file(&format!("again{number}.jsonl"), batch);
        for store in both {
            assert!(Stores::ingest(&file, store).status.success());
        }
    }
    let kept = stores.records(NodeKind::Observation);
    for store in both {
        let there = exported(&stores, store);
        assert!(!there.contains(&failure) && there.contains(&kept));
    }
}

/// A session has no node of its own: each of its reports keeps it.
#[test]
fn a_forgotten_part_of_a_report_is_gone_as_in_the_old_store() {
    let stores = Stores::new();
    let session = stores.records(NodeKind::AgentSession);
    let (_, before) = stores.both(&["sessions", "demo"]);
    assert!(before.contains(&session), "{before}");
    let forget = ["eg", "forget", &session, "--reason", "a secret"];
    let forget = [&forget[..], &["--transaction-time", AT]].concat();
    assert!(stores.both(&forget).1.contains("\"retracted\""));
    let (_, said) = stores.both(&["sessions", "demo"]);
    assert!(!said.contains(&session), "{said}");
    assert!(stores.both(&forget).1.contains("already_retracted"));
    // The reports of the session stay.
    let first = stores.records(NodeKind::Observation);
    assert_eq!(stores.both(&["memory", &first]).0, Some(0));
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
    for store in [stores.old.path(), &stores.new.store] {
        assert!(Stores::ingest(&file, store).status.success());
    }
    let decide = ["eg", "decide", &id, "--outcome", "rejected"];
    let decide = [&decide[..], &["--rationale", "not a rule"]].concat();
    let done = stores.both(&decide);
    assert_eq!(done.0, Some(0), "{}", done.1);
    let (_, said) = Both::ask("--data-dir", &stores.new.store, &["candidates"]);
    assert!(!said.concat().contains(&id), "{said:?}");
    // The decision left the claims that it copied alone.
    let first = stores.records(NodeKind::Observation);
    for lane in [
        &["conflicts"][..],
        &["memory", &first],
        &["belief-timeline", "open"],
    ] {
        stores.both(lane);
    }
    // From a file, into the store.
    let from = ["eg", "decide", &id, "--outcome", "approved", "--graph"];
    let from = [&from[..], &[&file]].concat();
    assert_eq!(stores.both(&from).0, stores.both(&from).0);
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
    for target in [seen.as_str(), open.as_str(), "agent_memory:v1:none"] {
        let old = write(target, stores.old.path());
        assert_eq!(old, write(target, &stores.new.store), "{target}");
    }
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
        let ask = |store: &Path| {
            let output = eg(&[command, "--out", out], store);
            assert!(output.status.success(), "{command}: {output:?}");
            let said = String::from_utf8(output.stdout).unwrap();
            (said, std::fs::read_to_string(out).unwrap())
        };
        let (old, new) = (ask(stores.old.path()), ask(&stores.new.store));
        assert_eq!(old.0, new.0, "{command}");
        // The new store counts an error over every log, and the old one has the
        // count of the last log.
        let is_count = |line: &&str| {
            line.contains("\"kind\":\"ErrorSignature\"")
                || line.contains("\"kind\":\"SpanSignature\"")
        };
        let lines = |file: &str| -> Vec<String> {
            let lines = file.lines().filter(|line| !is_count(line));
            lines.map(str::to_owned).collect()
        };
        assert_eq!(lines(&old.1), lines(&new.1), "{command}");
        assert_eq!(old.1.lines().count(), new.1.lines().count(), "{command}");
        assert!(lines(&new.1).len() > 3, "{command}");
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
    let (old, new) = (json(stores.old.path()), json(&stores.new.store));
    let fields = |value: &Value| -> Vec<String> {
        let fields = value.as_object().unwrap().keys();
        let fields = fields.filter(|field| *field != "semantic_index");
        fields.cloned().collect()
    };
    assert_eq!(fields(&old), fields(&new));
    assert_eq!(old["repositories"], new["repositories"]);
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
    let forget = |store: &Path, more: &[&str]| {
        let words = ["forget-repo", "demo", "--reason", "done with it"];
        let words = [&words[..], &["--transaction-time", AT], more].concat();
        let output = eg(&words, store);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let both = |more: &[&str]| {
        let (old, new) = (
            forget(stores.old.path(), more),
            forget(&stores.new.store, more),
        );
        for field in ["action", "repository", "reason", "shared_cross_repo"] {
            assert_eq!(old[field], new[field], "{field}");
        }
        (old, new)
    };
    let (old, new) = both(&[]);
    assert_eq!(new["action"], "dry_run");
    let planned = |value: &Value| value["planned"]["by_domain"].clone();
    assert_eq!(planned(&old)["agent_memory"], planned(&new)["agent_memory"]);
    let (_, new) = both(&["--confirm"]);
    assert_eq!(new["action"], "evicted");
    assert_eq!(both(&["--confirm"]).1["action"], "already_evicted");
    assert_eq!(both(&[]).1["action"], "already_evicted");
    for lane in [
        &["symbol", "open"][..],
        &["symbols", "*"],
        &["failures", "--symbol", "open"],
        &["conflicts"],
        &["task-list"],
    ] {
        stores.both(lane);
    }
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
    let scan = stores.file("scan.jsonl", &stores.new.scan);
    for store in [stores.old.path(), &stores.new.store] {
        assert!(exported(&stores, store).contains(&failure));
        assert!(eg(&words, store).status.success());
        if store == stores.old.path() {
            assert!(Stores::ingest(&scan, store).status.success());
        } else {
            let store = Store::open(store).unwrap();
            let demo = Repository::of(root.path(), Some("demo"));
            let mut extractor = Extractor::new(&store, demo);
            extractor.scan(root.path(), ValidTime::now()).unwrap();
            store.save().unwrap();
        }
        for (number, batch) in stores.made.batches.iter().enumerate() {
            let file = stores.file(&format!("again{number}.jsonl"), batch);
            assert!(Stores::ingest(&file, store).status.success());
        }
        assert!(!exported(&stores, store).contains(&failure), "{store:?}");
    }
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
    let old = tempfile::tempdir().unwrap();
    let stores = Stores {
        old,
        new: Both::of(pair),
        made: Stores::new().made,
    };
    let scan = stores.file("scan.jsonl", &stores.new.scan);
    assert!(Stores::ingest(&scan, stores.old.path()).status.success());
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
        for store in [stores.old.path(), &stores.new.store] {
            let done = eg(words, store);
            let said = String::from_utf8_lossy(&done.stderr).into_owned();
            assert!(!done.status.success(), "{said}");
            assert!(said.contains("unresolved_evidence_commit"), "{said}");
        }
        assert!(!has("early"));
        assert_eq!(has("right"), kept);
    }
}
