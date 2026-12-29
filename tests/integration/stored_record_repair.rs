//! Issue #613: a process killed during the first index persist after a restart
//! left a store whose records resolved to unrelated strings, and one such
//! record blocked every later write. `AletheiaDB` keeps the order of its string
//! table since 0.5.0, and the kill tests here hold it to that. Also covers
//! `eg repair run --records`.
//!
//! The string interner is shared by a whole process, so every step here that
//! needs a restart runs the binary.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use assert_cmd::Command;
use serde_json::{Value, json};

fn egregore(args: &[&str]) -> Command {
    let mut command = Command::cargo_bin("egregore").expect("binary builds");
    command.args(args);
    command
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

fn write_graph(dir: &Path, name: &str, records: &[Value]) -> PathBuf {
    let path = dir.join(name);
    let lines: Vec<String> = records.iter().map(Value::to_string).collect();
    fs::write(&path, lines.join("\n") + "\n").expect("write graph");
    path
}

fn file_node(name: &str) -> Value {
    json!({
        "record_type": "node",
        "id": format!("codegraph:v12:{name}"),
        "kind": "File",
        "schema_version": 12,
        "name": format!("{name}.rs"),
        "repo_relative_path": format!("src/{name}.rs"),
        "summary": format!("File {name}"),
        "producer": producer(),
    })
}

fn imports(from: &str, to: &str) -> Value {
    json!({
        "record_type": "edge",
        "id": format!("codegraph:v12:{from}-{to}"),
        "schema_version": 12,
        "label": "IMPORTS",
        "source": format!("codegraph:v12:{from}"),
        "target": format!("codegraph:v12:{to}"),
        "summary": format!("{from} imports {to}"),
        "producer": producer(),
    })
}

fn producer() -> Value {
    json!({
        "egregore_version": "0.0.0-fixture",
        "producer_kind": "code_graph_extractor",
        "producer_components": {"tree_sitter": "1", "tree_sitter_rust": "1"},
        "producer_started_at": "2026-12-14T00:00:00Z",
    })
}

fn ingest(graph: &Path, store: &Path, extra: &[&str]) {
    egregore(&[
        "ingest",
        path_str(graph),
        "--adapter",
        "embedded",
        "--data-dir",
        path_str(store),
    ])
    .args(extra)
    .assert()
    .success();
}

/// The store's records as sorted canonical lines.
fn export(store: &Path) -> Vec<String> {
    let out = store.with_extension("export.jsonl");
    egregore(&[
        "export",
        "--data-dir",
        path_str(store),
        "--out",
        path_str(&out),
    ])
    .assert()
    .success();
    let mut lines: Vec<String> = fs::read_to_string(&out)
        .expect("read export")
        .lines()
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create dir");
    for entry in fs::read_dir(from).expect("read dir") {
        let entry = entry.expect("dir entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy file");
        }
    }
}

fn find(root: &Path, suffix: &str) -> PathBuf {
    fn walk(dir: &Path, suffix: &str) -> Option<PathBuf> {
        fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, suffix)
            } else {
                path.ends_with(suffix).then_some(path)
            }
        })
    }
    walk(root, suffix).unwrap_or_else(|| panic!("no {suffix} under {}", root.display()))
}

/// AletheiaDB renames the new string table into place first, and the graph and
/// temporal files that hold its IDs after it. This builds the disk of a process
/// killed in between, during the first persist after a restart.
fn assert_a_kill_after_the_string_table_loses_nothing(temp: &Path, ingest_args: &[&str]) {
    let store = temp.join("store");
    let first: Vec<Value> = ["a", "b", "c"]
        .iter()
        .map(|name| file_node(name))
        .chain([imports("a", "b"), imports("b", "c")])
        .collect();
    let first = write_graph(temp, "first.jsonl", &first);
    ingest(&first, &store, ingest_args);
    let killed = temp.join("killed");
    copy_tree(&store, &killed);

    let second = [file_node("d"), file_node("e"), imports("d", "e")];
    let second = write_graph(temp, "second.jsonl", &second);
    ingest(&second, &store, ingest_args);
    let before_kill = export(&killed);
    let table = "strings/interner.idx";
    fs::copy(find(&store, table), find(&killed, table)).expect("new string table");

    assert_eq!(export(&killed), before_kill);
}

#[test]
fn a_kill_between_the_string_table_and_the_graph_file_keeps_every_record() {
    let temp = tempfile::tempdir().expect("temp dir");
    assert_a_kill_after_the_string_table_loses_nothing(temp.path(), &[]);
}

#[test]
fn a_kill_between_index_files_of_an_encrypted_store_keeps_every_record() {
    let temp = tempfile::tempdir().expect("temp dir");
    let key = temp.path().join("key.bin");
    egregore(&["keygen", "--out", path_str(&key)])
        .assert()
        .success();
    assert_a_kill_after_the_string_table_loses_nothing(
        temp.path(),
        &["--encrypted", "--key-file", path_str(&key)],
    );
}

/// Gives the stored node `record_id` a producer that is not JSON, as in the
/// report of issue #613.
fn damage_producer(store: &Path, record_id: &str) {
    let config = aletheiadb::config::durable_config_for_data_dir(store);
    let db = aletheiadb::AletheiaDB::with_unified_config(config).expect("raw store opens");
    let node_id = db
        .get_all_node_ids()
        .into_iter()
        .find(|&id| {
            let node = db.get_node(id).expect("node reads");
            node.get_property("codegraph_id")
                .and_then(aletheiadb::PropertyValue::as_str)
                == Some(record_id)
        })
        .expect("record is stored");
    let properties = aletheiadb::PropertyMapBuilder::new()
        .insert("producer_json", "private stored text")
        .build();
    db.write(|tx| aletheiadb::api::transaction::WriteOps::update_node(tx, node_id, properties))
        .expect("damage the record");
}

fn repair_records(store: &Path, extra: &[&str]) -> String {
    let mut args = vec![
        "repair",
        "run",
        "--data-dir",
        path_str(store),
        "--records",
        "--transaction-time",
        "2026-12-22T00:00:00Z",
    ];
    args.extend_from_slice(extra);
    let stdout = egregore(&args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(stdout).expect("utf-8")
}

#[test]
fn a_store_blocked_by_one_record_is_repaired_and_takes_writes_again() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("store");
    let records = [file_node("a"), file_node("b"), imports("a", "b")];
    let graph = write_graph(temp.path(), "graph.jsonl", &records);
    ingest(&graph, &store, &[]);
    let healthy = export(&store);
    damage_producer(&store, "codegraph:v12:b");
    egregore(&["inspect", "--data-dir", path_str(&store)])
        .assert()
        .failure()
        .stderr(predicates::str::contains("eg repair run"));

    let listed = repair_records(&store, &[]);
    assert_eq!(listed, repair_records(&store, &[]), "the scan is stable");
    assert!(!listed.contains("private stored text"), "{listed}");
    let listed: Value = serde_json::from_str(&listed).expect("JSON report");
    assert_eq!(listed["result"], "dry_run");
    let row = &listed["stored_record_report"]["scan"]["undecodable"][0];
    assert_eq!(row["record_id"], "codegraph:v12:b");
    assert_eq!(row["domain"], "codegraph");
    assert_eq!(row["property"], "producer_json");
    assert_eq!(row["action"], "retire");

    let applied: Value =
        serde_json::from_str(&repair_records(&store, &["--confirm"])).expect("JSON report");
    assert_eq!(applied["result"], "success");
    assert_eq!(
        applied["stored_record_report"]["post_scan"]["undecodable"],
        json!([])
    );
    let clean = repair_records(&store, &["--format", "text"]);
    assert!(clean.contains("0 undecodable"), "{clean}");

    ingest(&graph, &store, &[]);
    assert_eq!(export(&store), healthy);
}
