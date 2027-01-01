//! `eg export --data-dir <dir> --out <file>` — full embedded-store export
//! (issue #155).
//!
//! These fixtures prove the acceptance criteria: the inverse of `eg ingest`
//! reads the same physical inventory `eg inspect --data-dir` uses and writes
//! every persisted record as canonical newline-delimited JSON. Coverage:
//! lossless round-trip, re-ingest → inspect count parity, byte-identical
//! output across runs, strict read-only behavior, the `eg forget`
//! body-suppression guarantee (with a `validate`-clean re-ingest), and stable path-naming diagnostics for
//! missing / empty / record-empty stores that write no output file.

#![allow(missing_docs)]

use assert_cmd::Command;
use predicates::prelude::*;

#[cfg(feature = "embedded-aletheiadb")]
use std::{fs, path::Path};

#[cfg(feature = "embedded-aletheiadb")]
use aletheia_egregore::{
    EdgeLabel, GraphRecord, NodeKind,
    adapters::records_from_jsonl,
    ir::{AGENT_MEMORY_SCHEMA_VERSION, EvidenceLink, PROJECT_SCHEMA_VERSION},
};

/// Sentinel body that `eg forget` must keep out of any export.
#[cfg(feature = "embedded-aletheiadb")]
const SECRET_BODY: &str = "SECRET-CUSTOMER-NAME-DO-NOT-EXPORT";

#[cfg(feature = "embedded-aletheiadb")]
fn node_with_version(
    id: &str,
    kind: NodeKind,
    schema_version: u32,
    name: &str,
    summary: &str,
) -> GraphRecord {
    let mut record = GraphRecord::node(
        id.to_owned(),
        kind,
        None,
        None,
        Some(name.to_owned()),
        summary.to_owned(),
    );
    if let GraphRecord::Node {
        schema_version: version,
        ..
    } = &mut record
    {
        *version = schema_version;
    }
    record
}

/// Two reports of two domains: an `agent_memory` Observation and a project Task.
#[cfg(feature = "embedded-aletheiadb")]
fn mixed_domain_jsonl() -> String {
    let records = vec![
        node_with_version(
            "agent_memory:v1:obs-1",
            NodeKind::Observation,
            AGENT_MEMORY_SCHEMA_VERSION,
            "obs1",
            "observation record",
        ),
        node_with_version(
            "project:v1:task-1",
            NodeKind::Task,
            PROJECT_SCHEMA_VERSION,
            "task1",
            "project task record",
        ),
    ];
    let mut jsonl = String::new();
    for record in &records {
        jsonl.push_str(&serde_json::to_string(record).expect("record should serialize"));
        jsonl.push('\n');
    }
    jsonl
}

/// A forgettable agent-memory Observation carrying a sensitive body, plus a
/// harmless one that must survive.
#[cfg(feature = "embedded-aletheiadb")]
fn forgettable_jsonl() -> String {
    let mut secret = node_with_version(
        "agent_memory:v1:obs-forget-me",
        NodeKind::Observation,
        AGENT_MEMORY_SCHEMA_VERSION,
        "secret",
        "Observation by agent:sess",
    );
    if let GraphRecord::Node { text, agent_id, .. } = &mut secret {
        *text = Some(SECRET_BODY.to_owned().into());
        *agent_id = Some("agent-1".into());
    }
    let keep = node_with_version(
        "agent_memory:v1:obs-keep-me",
        NodeKind::Observation,
        AGENT_MEMORY_SCHEMA_VERSION,
        "keep",
        "Observation by agent:sess",
    );
    let mut jsonl = String::new();
    for record in [&secret, &keep] {
        jsonl.push_str(&serde_json::to_string(record).expect("record should serialize"));
        jsonl.push('\n');
    }
    jsonl
}

#[cfg(feature = "embedded-aletheiadb")]
fn ingest_embedded(graph_path: &Path, data_dir: &Path) {
    crate::stored::ingest(graph_path, data_dir);
}

#[cfg(feature = "embedded-aletheiadb")]
fn export_to(data_dir: &Path, out: &Path) {
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("export")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--out")
        .arg(out)
        .assert()
        .success();
}

#[cfg(feature = "embedded-aletheiadb")]
fn inspect_json(data_dir: &Path) -> serde_json::Value {
    let out = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("inspect")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_str(String::from_utf8(out).expect("UTF-8").trim())
        .expect("inspect output must be JSON")
}

/// Canonical, byte-comparable line set: parse the JSONL to records and
/// re-serialize each via the same `serde_json::to_string` path `eg export`
/// and `Graph::to_jsonl` use, then sort.
#[cfg(feature = "embedded-aletheiadb")]
fn canonical_lines(jsonl: &str) -> Vec<String> {
    let mut lines: Vec<String> = records_from_jsonl(jsonl)
        .expect("records should parse")
        .iter()
        .map(|record| serde_json::to_string(record).expect("record should serialize"))
        .collect();
    lines.sort_unstable();
    lines
}

/// Sorted `(relative path, bytes)` fingerprint of every file under `root`
/// (copied from `tests/integration/log_deltas.rs`).
#[cfg(feature = "embedded-aletheiadb")]
fn dir_fingerprint(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(std::fs::DirEntry::path);
        for entry in entries {
            let ft = entry.file_type().unwrap();
            let path = entry.path();
            if ft.is_dir() {
                walk(&path, base, out);
            } else if ft.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_round_trips_a_known_graph_losslessly() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph_path = temp.path().join("graph.jsonl");
    let data_dir = temp.path().join("store");
    let out = temp.path().join("export.jsonl");
    let jsonl = mixed_domain_jsonl();
    fs::write(&graph_path, &jsonl).expect("fixture writes");
    ingest_embedded(&graph_path, &data_dir);
    export_to(&data_dir, &out);

    let exported = fs::read_to_string(&out).expect("export file readable");
    let ingested = records_from_jsonl(&jsonl).expect("records");
    let ingested = crate::stored::timed(ingested, "2026-06-01T00:00:00Z");
    let lines = ingested
        .iter()
        .map(|record| serde_json::to_string(record).expect("json") + "\n");
    assert_eq!(
        canonical_lines(&lines.collect::<String>()),
        canonical_lines(&exported),
        "export must reproduce the ingested record set, canonically"
    );
    assert!(exported.ends_with('\n'), "single trailing newline");
    assert!(
        !exported.trim_end_matches('\n').is_empty(),
        "export must not be empty"
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn re_ingest_reproduces_inspect_counts_with_full_parity() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph_path = temp.path().join("graph.jsonl");
    let store_a = temp.path().join("A");
    let store_b = temp.path().join("B");
    let export_a = temp.path().join("A.export.jsonl");
    fs::write(&graph_path, mixed_domain_jsonl()).expect("fixture writes");

    ingest_embedded(&graph_path, &store_a);
    export_to(&store_a, &export_a);
    ingest_embedded(&export_a, &store_b);

    let mut a = inspect_json(&store_a);
    let mut b = inspect_json(&store_b);
    // The `source.data_dir` descriptor legitimately differs between stores.
    a.as_object_mut().unwrap().remove("source");
    b.as_object_mut().unwrap().remove("source");
    assert_eq!(
        a, b,
        "re-ingesting an export must reproduce inspect --data-dir counts at full parity"
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_is_byte_identical_across_five_runs() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph_path = temp.path().join("graph.jsonl");
    let data_dir = temp.path().join("store");
    fs::write(&graph_path, mixed_domain_jsonl()).expect("fixture writes");
    ingest_embedded(&graph_path, &data_dir);

    let first = temp.path().join("run-0.jsonl");
    export_to(&data_dir, &first);
    let baseline = fs::read(&first).expect("read run 0");
    for run in 1..5 {
        let out = temp.path().join(format!("run-{run}.jsonl"));
        export_to(&data_dir, &out);
        assert_eq!(
            baseline,
            fs::read(&out).expect("read run"),
            "run {run} must be byte-identical to run 0"
        );
    }
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_is_strictly_read_only() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph_path = temp.path().join("graph.jsonl");
    let data_dir = temp.path().join("store");
    fs::write(&graph_path, mixed_domain_jsonl()).expect("fixture writes");
    ingest_embedded(&graph_path, &data_dir);

    let before = dir_fingerprint(&data_dir);
    export_to(&data_dir, &temp.path().join("export.jsonl"));
    let after = dir_fingerprint(&data_dir);
    assert_eq!(before, after, "export must not modify any store byte");
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_omits_forget_retracted_body_but_keeps_audit_trail() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph_path = temp.path().join("graph.jsonl");
    let data_dir = temp.path().join("store");
    let out = temp.path().join("export.jsonl");
    fs::write(&graph_path, forgettable_jsonl()).expect("fixture writes");
    ingest_embedded(&graph_path, &data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("forget")
        .arg("agent_memory:v1:obs-forget-me")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--reason")
        .arg("leaked customer name")
        .assert()
        .success();

    export_to(&data_dir, &out);
    let exported = fs::read_to_string(&out).expect("export readable");

    // The retracted body never resurfaces.
    assert!(
        !exported.contains(SECRET_BODY),
        "forget-retracted body must never appear in an export: {exported}"
    );
    // The original Observation record is gone (its ID survives only inside the
    // audit trail's `source_handle` / `deleted_id`, never as a live record).
    let records = records_from_jsonl(&exported).expect("export parses");
    assert!(
        records
            .iter()
            .all(|r| r.id() != "agent_memory:v1:obs-forget-me"),
        "the retracted original record must be absent"
    );
    // The harmless record survives.
    assert!(
        records
            .iter()
            .any(|r| r.id() == "agent_memory:v1:obs-keep-me"),
        "non-retracted records must survive"
    );
    // The audit trail — the Retraction event and its tombstone — is preserved.
    assert!(
        records.iter().any(|r| matches!(
            r,
            GraphRecord::Node {
                kind: NodeKind::Retraction,
                ..
            }
        )),
        "the retraction event must be preserved"
    );
    assert!(
        records.iter().any(|r| matches!(
            r,
            GraphRecord::Tombstone { deleted_id, .. } if deleted_id == "agent_memory:v1:obs-forget-me"
        )),
        "the retraction tombstone must be preserved"
    );

    // Re-ingesting the export is referentially clean: dropping the retracted
    // original while keeping its tombstone raises no dangling-reference defect.
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("validate")
        .arg(&out)
        .assert()
        .success();
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_missing_store_fails_naming_the_path_and_writes_no_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let missing = temp.path().join("does-not-exist");
    let out = temp.path().join("export.jsonl");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("export")
        .arg("--data-dir")
        .arg(&missing)
        .arg("--out")
        .arg(&out)
        .assert()
        .failure()
        .stderr(predicate::str::contains("embedded store not found"))
        .stderr(predicate::str::contains(missing.to_string_lossy().as_ref()));
    assert!(!out.exists(), "no output file on a missing store");
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_empty_dir_fails_and_writes_no_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let empty = temp.path().join("empty-store");
    fs::create_dir_all(&empty).expect("empty dir created");
    let out = temp.path().join("export.jsonl");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("export")
        .arg("--data-dir")
        .arg(&empty)
        .arg("--out")
        .arg(&out)
        .assert()
        .failure()
        .stderr(predicate::str::contains("is empty"))
        .stderr(predicate::str::contains(empty.to_string_lossy().as_ref()));
    assert!(!out.exists(), "no output file on an empty dir");
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_record_empty_store_fails_naming_the_path_and_writes_no_file() {
    // A non-empty store directory holding zero Egregore records (after an empty
    // ingest) is a wrong-store diagnostic, never a valid empty export.
    let temp = tempfile::tempdir().expect("temp dir");
    let graph_path = temp.path().join("empty.jsonl");
    let data_dir = temp.path().join("store");
    let out = temp.path().join("export.jsonl");
    fs::write(&graph_path, "").expect("empty fixture writes");
    ingest_embedded(&graph_path, &data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("export")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--out")
        .arg(&out)
        .assert()
        .failure()
        .stderr(predicate::str::contains("is empty"))
        .stderr(predicate::str::contains(
            data_dir.to_string_lossy().as_ref(),
        ));
    assert!(!out.exists(), "no output file on a record-empty store");
}

/// The exported file of a store with one repository and an observation about
/// its symbol, after `eg` ran `command` on it. It must be free of defects.
#[cfg(feature = "embedded-aletheiadb")]
fn export_after(command: &[&str]) -> Vec<GraphRecord> {
    let code = crate::stored::Code::new(&[("src/lib.rs", "pub fn widget() {}\n")]);
    let symbol = code.id("src/lib.rs", "widget");
    let mut observation = node_with_version(
        "agent_memory:v1:obs-forget-me",
        NodeKind::Observation,
        AGENT_MEMORY_SCHEMA_VERSION,
        "secret",
        "Observation by agent:sess",
    );
    let link = GraphRecord::edge(
        EdgeLabel::Observes,
        observation.id().to_owned(),
        symbol.clone(),
        Some("0.9".to_owned()),
        "observation observes symbol".to_owned(),
    );
    if let GraphRecord::Node { evidence_links, .. } = &mut observation {
        *evidence_links = Some(vec![EvidenceLink {
            target_record_id: Some(symbol.clone()),
            target_domain: "codegraph".to_owned(),
            relation: "OBSERVES".to_owned(),
            confidence: "0.9".to_owned(),
            as_of_commit: None,
            target_repo_relative_path: None,
            target_span: None,
            target_git_commit: None,
        }]);
    }
    let records = crate::stored::timed(vec![observation, link], "2026-06-01T00:00:00Z");
    crate::stored::write(&code.dir(), &records);
    let before = crate::stored::records(&code.dir());
    let observes = |record: &GraphRecord| matches!(record, GraphRecord::Edge { target, .. } if *target == symbol);
    assert!(before.iter().any(observes));

    let dir = code.dir();
    eg_ok(&[command, &["--reason", "leaked", "--data-dir", text(&dir)]].concat());
    let out = dir.with_file_name("export.jsonl");
    export_to(&dir, &out);
    eg_ok(&["validate", text(&out)]);
    crate::stored::records(&dir)
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_after_forget_drops_the_links_of_the_forgotten_record() {
    let left = export_after(&["forget", "agent_memory:v1:obs-forget-me"]);
    let is_link = |record: &GraphRecord| matches!(record, GraphRecord::Edge { label, .. } if *label == EdgeLabel::Observes);
    assert!(!left.iter().any(is_link));
    assert!(
        left.iter()
            .any(|record| record.node_kind_ref() == Some(NodeKind::Symbol))
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_after_forget_repo_has_none_of_its_code() {
    let left = export_after(&["forget-repo", "demo", "--confirm"]);
    for kind in [NodeKind::Repository, NodeKind::File, NodeKind::Symbol] {
        let found = left
            .iter()
            .find(|record| record.node_kind_ref() == Some(kind));
        assert!(found.is_none(), "{found:?}");
    }
    assert!(
        left.iter()
            .any(|record| record.node_kind_ref() == Some(NodeKind::Retraction))
    );
}

#[cfg(not(feature = "embedded-aletheiadb"))]
#[test]
fn export_requires_embedded_feature() {
    let temp = tempfile::tempdir().expect("temp dir");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("export")
        .arg("--data-dir")
        .arg(temp.path())
        .arg("--out")
        .arg(temp.path().join("export.jsonl"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("embedded-aletheiadb"));
}

// ---------------------------------------------------------------------------
// Write order survives the export (issue #713).
// ---------------------------------------------------------------------------

#[cfg(feature = "embedded-aletheiadb")]
fn eg(args: &[&str]) -> std::process::Output {
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .args(args)
        .output()
        .expect("command should run")
}

#[cfg(feature = "embedded-aletheiadb")]
fn eg_ok(args: &[&str]) {
    let output = eg(args);
    assert!(
        output.status.success(),
        "eg {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(feature = "embedded-aletheiadb")]
fn text(path: &Path) -> &str {
    path.to_str().expect("utf8 path")
}

/// The exit code and `result` of one query, read from `source`.
#[cfg(feature = "embedded-aletheiadb")]
fn answer(query: &[&str], source: &[&str]) -> (Option<i32>, String) {
    let mut args = vec!["query"];
    args.extend_from_slice(query);
    args.extend_from_slice(source);
    let output = eg(&args);
    (
        output.status.code(),
        String::from_utf8(output.stdout).expect("utf8 answer"),
    )
}

/// Exports `store`, and requires each of `queries` to answer the same over the
/// store and the file. Returns the export.
#[cfg(feature = "embedded-aletheiadb")]
fn assert_export_answers_like_the_store(work: &Path, store: &Path, queries: &[&[&str]]) -> String {
    fs::create_dir_all(work).expect("work dir");
    let file = work.join("export.jsonl");
    export_to(store, &file);
    for query in queries {
        let expected = answer(query, &["--data-dir", text(store)]);
        assert_eq!(
            answer(query, &["--graph", text(&file)]),
            expected,
            "{query:?} over the exported file"
        );
    }
    fs::read_to_string(&file).expect("export should be readable")
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_keeps_restored_code_live() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("r");
    let store = temp.path().join("store");
    fs::create_dir(&repo).expect("repo dir");
    fs::write(repo.join("a.rs"), "pub fn f() { g(); }\n").expect("a.rs");
    fs::write(repo.join("b.rs"), "pub fn g() {}\n").expect("b.rs");
    crate::stored::init(&repo, &store, &[]);
    fs::rename(repo.join("b.rs"), temp.path().join("b.rs")).expect("remove b.rs");
    eg_ok(&["refresh", text(&repo), "--data-dir", text(&store)]);
    fs::rename(temp.path().join("b.rs"), repo.join("b.rs")).expect("restore b.rs");
    eg_ok(&["refresh", text(&repo), "--data-dir", text(&store)]);

    let (_, live) = answer(&["symbol", "g"], &["--data-dir", text(&store)]);
    assert!(!live.contains("deleted"), "the store has g live: {live}");
    let export = assert_export_answers_like_the_store(
        temp.path(),
        &store,
        &[
            &["symbol", "g"],
            &["file", "b.rs"],
            &["deps", "f"],
            &["transitive-callers", "g"],
        ],
    );
    let symbol: serde_json::Value =
        serde_json::from_str(live.lines().next().expect("one row")).expect("row should parse");
    let deletion = format!(r#""deleted_id":{}"#, symbol["record_id"]);
    assert!(
        !export.contains(&deletion),
        "the restore superseded the tombstone of g"
    );
}

#[cfg(feature = "embedded-aletheiadb")]
fn git_commit_all(repo: &Path, message: &str) {
    for args in [&["add", "-A"][..], &["commit", "-q", "-m", message]] {
        let status = aletheia_egregore::git_command::git()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-C", text(repo)])
            .args(args)
            .status()
            .expect("git should run");
        assert!(status.success(), "git {args:?}");
    }
}

/// Runs an edit from `before` to `after` in a plain directory or in a Git
/// repository, whose history `eg init` replays into the store.
#[cfg(feature = "embedded-aletheiadb")]
fn assert_edit_exports_the_current_version(before: &str, after: &str, git: bool) {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("r");
    let store = temp.path().join("store");
    fs::create_dir(&repo).expect("repo dir");
    fs::write(repo.join("a.rs"), before).expect("a.rs");
    // Records that sort on both sides of the edited ones.
    for name in ["b", "c", "d", "e"] {
        let body = format!("pub fn {name}() {{ f(); }}\n");
        fs::write(repo.join(format!("{name}.rs")), body).expect("caller");
    }
    if git {
        let status = aletheia_egregore::git_command::git()
            .args(["init", "-q", "-b", "main", text(&repo)])
            .status()
            .expect("git should run");
        assert!(status.success(), "git init");
        git_commit_all(&repo, "one");
    }
    let queries: &[&[&str]] = &[
        &["symbol", "f"],
        &["symbols", "f*"],
        &["file", "a.rs"],
        &["context", "f"],
        &["at", "a.rs:1"],
        &["deps", "b"],
        &["transitive-callers", "f"],
    ];
    crate::stored::init(&repo, &store, &[]);
    fs::write(repo.join("a.rs"), after).expect("a.rs");
    eg_ok(&["refresh", text(&repo), "--data-dir", text(&store)]);
    assert_export_answers_like_the_store(&temp.path().join("edited"), &store, queries);
    if git {
        // The refresh catches the store up on the commit, so the commit is
        // written after the working-tree versions it holds. Then edit again.
        git_commit_all(&repo, "two");
        eg_ok(&["refresh", text(&repo), "--data-dir", text(&store)]);
        assert_export_answers_like_the_store(&temp.path().join("committed"), &store, queries);
        fs::write(repo.join("g.rs"), "pub fn g() { f(); }\n").expect("g.rs");
        git_commit_all(&repo, "three");
        eg_ok(&["refresh", text(&repo), "--data-dir", text(&store)]);
        assert_export_answers_like_the_store(&temp.path().join("unrelated"), &store, queries);
        fs::write(repo.join("a.rs"), before).expect("a.rs");
        eg_ok(&["refresh", text(&repo), "--data-dir", text(&store)]);
        assert_export_answers_like_the_store(&temp.path().join("reverted"), &store, queries);
    }
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_keeps_the_newest_version_of_an_edited_symbol_current() {
    let (low, high) = ("//\n//\npub fn f() {}\n", "pub fn f() {}\n");
    assert_edit_exports_the_current_version(low, high, false);
    assert_edit_exports_the_current_version(high, low, false);
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_of_a_store_with_history_keeps_the_newest_version_current() {
    let (low, high) = ("//\n//\npub fn f() {}\n", "pub fn f() {}\n");
    assert_edit_exports_the_current_version(low, high, true);
    assert_edit_exports_the_current_version(high, low, true);
}

/// The documents of a SCIP index of a store or a file.
#[cfg(feature = "embedded-aletheiadb")]
fn scip_documents(source: &[&str], out: &Path) -> Vec<String> {
    eg_ok(&[&["export", "scip", "--out", text(out)], source].concat());
    let index = aletheia_egregore::scip::decode_index(&fs::read(out).expect("index"));
    let documents = index.expect("index should parse").documents;
    documents.into_iter().map(|d| d.relative_path).collect()
}

/// A file that the code no longer has is not current in an export, whoever
/// deleted it: a commit, an edit, or a push that replaced its commit (#894).
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn export_has_no_deleted_file_as_current() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (repo, store) = (temp.path().join("r"), temp.path().join("store"));
    let git = |args: &[&str]| {
        let output = aletheia_egregore::git_command::git()
            .args(["-C", text(&repo)])
            .args(args)
            .output()
            .expect("git should run");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout)
            .expect("UTF-8")
            .trim()
            .to_owned()
    };
    let put = |name: &str, body: &str| fs::write(repo.join(name), body).expect("source file");
    fs::create_dir(&repo).expect("repo dir");
    git(&["init", "-q", "-b", "main"]);
    put("a.rs", "pub fn a() { b(); }\npub fn b() {}\n");
    put("committed.rs", "pub fn committed() {}\n");
    put("edited.rs", "pub fn edited() {}\n");
    git_commit_all(&repo, "one");
    let first = git(&["rev-parse", "HEAD"]);
    fs::remove_file(repo.join("committed.rs")).expect("remove");
    git_commit_all(&repo, "two");
    put("replaced.rs", "pub fn replaced() {}\n");
    git_commit_all(&repo, "three");
    let replaced = git(&["rev-parse", "HEAD"]);
    crate::stored::init(&repo, &store, &[]);
    git(&["reset", "-q", "--hard", "HEAD~1"]);
    put(
        "a.rs",
        "pub fn a() { b(); }\npub fn b() {}\npub fn c() {}\n",
    );
    git_commit_all(&repo, "other three");
    let head = git(&["rev-parse", "HEAD"]);
    fs::remove_file(repo.join("edited.rs")).expect("remove");
    eg_ok(&["refresh", text(&repo), "--data-dir", text(&store)]);

    let queries: &[&[&str]] = &[
        &["load-bearing"],
        &["stability"],
        &["orient"],
        &["cycles"],
        &["hidden-coupling", "a.rs"],
        &["coupling", "a.rs"],
        &["churn"],
        &["ownership", "a.rs"],
        &["ownership", "committed.rs"],
        &["blast-radius", "committed.rs"],
        &["blast-radius", "edited.rs"],
        &["blast-radius", "replaced.rs"],
    ];
    let export = assert_export_answers_like_the_store(temp.path(), &store, queries);
    let mut files = Vec::new();
    for line in export.lines() {
        let record: serde_json::Value = serde_json::from_str(line).expect("record");
        if record["kind"] == "File" {
            let said = |value: &serde_json::Value| value.as_str().map(str::to_owned);
            let path = said(&record["repo_relative_path"]).expect("path");
            files.push((path, said(&record["temporal"]["git_commit"])));
        }
    }
    files.sort();
    let expected = [
        ("a.rs", None),
        ("a.rs", Some(&head)),
        ("committed.rs", Some(&first)),
        ("edited.rs", Some(&head)),
        ("replaced.rs", Some(&replaced)),
    ];
    let expected = expected.map(|(path, sha)| (path.to_owned(), sha.cloned()));
    assert_eq!(files, expected);

    let file = temp.path().join("export.jsonl");
    fs::write(&file, &export).expect("export file");
    eg_ok(&["validate", text(&file)]);
    let (_, spots) = answer(&["blind-spots"], &["--graph", text(&file)]);
    for gone in ["committed.rs", "edited.rs", "replaced.rs"] {
        assert!(!spots.contains(gone), "{gone} in {spots}");
    }
    let history = temp.path().join("history.jsonl");
    eg_ok(&["scan-history", text(&repo), "--out", text(&history)]);
    for (source, expected) in [
        (["--data-dir", text(&store)], &["a.rs"][..]),
        (["--graph", text(&file)], &["a.rs"]),
        // It has the code of the commit.
        (["--graph", text(&history)], &["a.rs", "edited.rs"]),
    ] {
        let found = scip_documents(&source, &temp.path().join("i.scip"));
        assert_eq!(found, expected, "{source:?}");
    }
}
