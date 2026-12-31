//! Data directories of the old layout, for the tests of the code that still
//! serves such a store.

use std::path::{Path, PathBuf};

/// Makes `dir` a data directory of the old layout with nothing in it. A
/// directory without a file is a new store since step 7 of the redesign.
pub fn begin(dir: &Path) {
    std::fs::create_dir_all(dir.join("wal")).expect("a data directory");
}

/// A data directory of the old layout that no daemon serves.
pub fn unserved() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("unserved-old-store");
    begin(&dir);
    dir
}

fn eg(args: &[&str]) {
    assert_cmd::Command::cargo_bin("egregore")
        .expect("binary builds")
        .args(args)
        .assert()
        .success();
}

/// Makes a store of the old layout with the tree of `repo`, and its history
/// when it has one.
/// `window` holds the flags of `eg scan-history` that bound the history.
pub fn fill(repo: &Path, store: &Path, window: &[&str]) {
    let graphs = tempfile::tempdir().expect("temp dir");
    let text = |path: &Path| path.to_str().expect("utf-8").to_owned();
    let (repo, store) = (text(repo), text(store));
    for (scan, flags) in [("scan-history", window), ("scan", &[][..])] {
        if scan == "scan-history" && !Path::new(&repo).join(".git").exists() {
            continue;
        }
        let graph = text(&graphs.path().join(scan));
        let options = ["--no-index", "--out", &graph];
        eg(&[&[scan, &repo], &options[..], flags].concat());
        let ingest = ["ingest", &graph, "--adapter", "embedded", "--no-index"];
        eg(&[&ingest[..], &["--data-dir", &store]].concat());
    }
}
