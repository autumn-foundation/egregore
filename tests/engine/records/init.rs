//! `eg init` makes a new store.

use std::path::Path;
use std::process::Command;

use aletheia_egregore::engine::store::Store;
use serde_json::{Value, json};

use super::lanes::commit_as;
use super::writes::eg;

fn save(root: &Path, seconds: i64, text: &str) {
    std::fs::write(root.join("lib.rs"), text).unwrap();
    commit_as(root, "ann", seconds, &["add", "-A"]);
    commit_as(root, "ann", seconds, &["commit", "-q", "-m", "more"]);
}

/// A repository with three commits.
fn repository() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    commit_as(root.path(), "ann", 100, &["init", "-q", "-b", "trunk"]);
    save(root.path(), 100, "pub fn one() {}\n");
    save(root.path(), 200, "pub fn one() {}\npub fn two() {}\n");
    save(root.path(), 300, "pub fn two() {}\npub fn three() {}\n");
    root
}

/// The exit code and the report.
#[track_caller]
fn init(root: &Path, store: &Path, more: &[&str]) -> (Option<i32>, Value) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_eg"));
    // The project file of this repository does not count.
    command.current_dir(root).arg("init").arg(root);
    command.args(["--format", "json", "--data-dir"]).arg(store);
    let output = command.args(more).output().unwrap();
    let report = serde_json::from_slice(&output.stdout);
    let report = report.unwrap_or_else(|_| Value::from(format!("{output:?}")));
    (output.status.code(), report)
}

fn commits(store: &Path) -> usize {
    let out = store.with_extension("jsonl");
    let done = eg(&["export", "--out", out.to_str().unwrap()], store);
    assert!(done.status.success(), "{done:?}");
    let text = std::fs::read_to_string(out).unwrap();
    text.matches("\"kind\":\"Commit\"").count()
}

#[test]
fn init_makes_a_new_store_and_then_finds_it_current() {
    let (root, dir) = (repository(), tempfile::tempdir().unwrap());
    let store = dir.path().join("store");
    let (code, first) = init(root.path(), &store, &[]);
    assert_eq!((code, &first["status"]), (Some(0), &json!("rebuilt")));
    assert!(Store::is_in(&store));
    assert_eq!(commits(&store), 3);
    assert_eq!(first["stages"][0]["records"], 3, "{first}");
    assert!(first["records"]["per_domain"]["code"].as_u64() > Some(3));
    assert_eq!(first["snapshot"]["dirty"], false);
    let found = |symbol: &str| {
        let answer = eg(&["query", "symbol", symbol], &store);
        answer.status.success() && !String::from_utf8_lossy(&answer.stdout).contains("\"deleted\"")
    };
    assert!(found("three") && !found("one"));

    let (code, again) = init(root.path(), &store, &[]);
    assert_eq!(
        (code, &again["status"]),
        (Some(3), &json!("already_current"))
    );
    assert_eq!(again["records"], first["records"]);
    assert_eq!(again["stages"], json!([]));

    std::fs::write(root.path().join("lib.rs"), "pub fn four() {}\n").unwrap();
    let (code, edited) = init(root.path(), &store, &[]);
    assert_eq!((code, &edited["status"]), (Some(0), &json!("rebuilt")));
    assert_eq!(edited["snapshot"]["dirty"], true);
    assert!(found("four") && !found("three"));
}

#[test]
fn a_window_begins_the_history_later() {
    let root = repository();
    let dir = tempfile::tempdir().unwrap();
    for (name, window, kept) in [
        ("most", &["--max-commits", "2"][..], 2),
        ("since", &["--since", "1970-01-01T00:03:00Z"], 2),
        ("range", &["--from", "HEAD~1", "--to", "HEAD"], 1),
    ] {
        let store = dir.path().join(name);
        let (code, report) = init(root.path(), &store, window);
        assert_eq!(code, Some(0), "{name}: {report}");
        assert_eq!(commits(&store), kept, "{name}");
    }
    // The store goes up to HEAD, so this window has no place in it.
    let store = dir.path().join("refused");
    let (code, _) = init(root.path(), &store, &["--from", "HEAD~2", "--to", "HEAD~1"]);
    assert_eq!(code, Some(2));
    assert!(!store.exists());
}

#[test]
fn a_directory_without_git_is_a_part_of_a_store() {
    let (root, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(root.path().join("lib.rs"), "pub fn one() {}\n").unwrap();
    let (code, report) = init(root.path(), dir.path(), &[]);
    assert_eq!((code, &report["status"]), (Some(0), &json!("partial")));
    assert_eq!(report["store_state"], "partial_history");
    let stages = &report["stages"];
    assert_eq!(stages[0]["status"], "skipped", "{report}");
    assert!(eg(&["query", "symbol", "one"], dir.path()).status.success());
}
