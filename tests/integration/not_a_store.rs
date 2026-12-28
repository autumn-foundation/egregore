#![allow(missing_docs)]
//! A `--data-dir` that names a folder which is not an embedded store is
//! refused, never answered as a store without records.
//!
//! The usual slips are the repository root in place of its `.egregore`, and a
//! folder that holds only a graph JSONL. Both used to answer `no_match`, or an
//! empty success, for code that exists.

#![cfg(feature = "embedded-aletheiadb")]

use std::fs;
use std::path::Path;

use assert_cmd::Command;

/// At least one read per record loader, and the lanes of the critical flows.
const READS: &[&[&str]] = &[
    &["query", "symbol", "leaf"],
    &["query", "symbols", "lea*"],
    &["query", "file", "src/a.rs"],
    &["query", "who", "leaf"],
    &["query", "context", "leaf"],
    &["query", "at", "src/a.rs:1"],
    &["query", "locate", "src/a.rs:1"],
    &["query", "deps", "leaf"],
    &["query", "change-impact", "leaf"],
    &["query", "blast-radius", "leaf"],
    &["query", "transitive-callers", "leaf"],
    &["query", "tests", "leaf"],
    &["query", "orient"],
    &["query", "public-api"],
    &["query", "unreferenced"],
    &["query", "dead-code"],
    &["query", "cycles"],
    &["query", "producer-drift"],
    &["query", "evidence-freshness"],
    &["query", "verification-coverage"],
    &["query", "churn"],
    &["query", "sessions", "leaf"],
    &["query", "task-ready"],
    &["query", "memory", "leaf"],
    &["query", "failures", "leaf"],
    &["repos"],
    &["inspect"],
];

#[cfg(feature = "embeddings")]
const EMBEDDING_READS: &[&[&str]] = &[
    &["query", "similar", "leaf"],
    &["query", "semantic", "leaf"],
    &["query", "semantic-context", "leaf"],
    &["query", "semantic-memory", "leaf"],
];
#[cfg(not(feature = "embeddings"))]
const EMBEDDING_READS: &[&[&str]] = &[];

struct Answer {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn read(args: &[&str], data_dir: &Path) -> Answer {
    let output = Command::cargo_bin("egregore")
        .expect("binary should run")
        .args(args)
        .arg("--data-dir")
        .arg(data_dir)
        .output()
        .expect("command should run");
    Answer {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("stderr is UTF-8"),
    }
}

/// The reads that do not refuse `data_dir` with every one of `wanted` on
/// stderr, exit 1 and an empty stdout.
fn reads_without_refusal(data_dir: &Path, wanted: &[&str]) -> Vec<String> {
    READS
        .iter()
        .chain(EMBEDDING_READS)
        .filter_map(|args| {
            let answer = read(args, data_dir);
            let refused = answer.code == Some(1)
                && answer.stdout.is_empty()
                && wanted.iter().all(|text| answer.stderr.contains(text));
            (!refused).then(|| {
                format!(
                    "{}: exit {:?}, stdout {:.80}, stderr {:.160}",
                    args.join(" "),
                    answer.code,
                    answer.stdout,
                    answer.stderr
                )
            })
        })
        .collect()
}

fn ingest(graph: &Path, data_dir: &Path) {
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(graph)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(data_dir)
        .assert()
        .success();
}

/// A store that `eg ingest` made from an empty graph.
fn store_without_records(temp: &Path, data_dir: &Path) {
    let graph = temp.join("empty.jsonl");
    fs::write(&graph, "").expect("graph should write");
    ingest(&graph, data_dir);
}

#[test]
fn every_read_refuses_a_folder_that_is_not_a_store() {
    let temp = tempfile::tempdir().expect("temp dir");
    let folder = temp.path().join("project");
    fs::create_dir_all(folder.join("src")).expect("folder should be created");
    fs::write(folder.join("src/a.rs"), "pub fn leaf() {}\n").expect("source should write");
    let path = folder.display().to_string();

    let failures = reads_without_refusal(
        &folder,
        &[
            &path,
            "is not an embedded store",
            "run `eg ingest --adapter embedded --data-dir <path>` first",
        ],
    );

    assert!(
        failures.is_empty(),
        "{} reads: {failures:#?}",
        failures.len()
    );
    let left: Vec<_> = fs::read_dir(&folder)
        .expect("folder should be readable")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, ["src"], "a refused read writes nothing");
}

#[test]
fn the_repository_root_names_the_store_inside_it() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path().join("project");
    let store = root.join(".egregore");
    fs::create_dir_all(&root).expect("folder should be created");
    store_without_records(temp.path(), &store);

    let remedy = format!("pass `--data-dir {}`", store.display());
    let failures = reads_without_refusal(&root, &["is not an embedded store", &remedy]);

    assert!(
        failures.is_empty(),
        "{} reads: {failures:#?}",
        failures.len()
    );
}

#[test]
fn a_store_without_records_is_still_a_store() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("store");
    store_without_records(temp.path(), &store);

    let answer = read(&["query", "context", "leaf"], &store);

    assert_eq!(answer.code, Some(2), "{}", answer.stderr);
    assert!(answer.stdout.contains("no_match"), "{}", answer.stdout);
}

/// A store that lost its indexes or its log is damaged, not absent: the engine
/// decides about it.
#[test]
fn a_store_with_one_half_missing_is_left_to_the_engine() {
    for lost in ["wal", "indexes"] {
        let temp = tempfile::tempdir().expect("temp dir");
        let store = temp.path().join("store");
        store_without_records(temp.path(), &store);
        fs::remove_dir_all(store.join(lost)).expect("half of the store should go");

        let answer = read(&["query", "context", "leaf"], &store);

        assert!(
            !answer.stderr.contains("is not an embedded store"),
            "without {lost}: {}",
            answer.stderr
        );
    }
}

/// Issue #758: `similar` called a missing or empty folder a store that was
/// ingested without `--embed`.
#[cfg(feature = "embeddings")]
#[test]
fn similar_tells_a_missing_store_from_one_without_embeddings() {
    let temp = tempfile::tempdir().expect("temp dir");
    let empty = temp.path().join("empty");
    fs::create_dir_all(&empty).expect("folder should be created");
    let args = ["query", "similar", "leaf"];

    for (data_dir, cause) in [
        (temp.path().join("missing"), "embedded store not found"),
        (empty, "is empty"),
    ] {
        let answer = read(&args, &data_dir);
        assert_eq!(answer.code, Some(1));
        assert_eq!(answer.stdout, "");
        assert!(answer.stderr.contains(cause), "{}", answer.stderr);
    }

    let store = temp.path().join("store");
    store_without_records(temp.path(), &store);
    let answer = read(&args, &store);
    assert!(
        answer.stdout.contains("semantic_index_absent"),
        "{}",
        answer.stdout
    );
}
