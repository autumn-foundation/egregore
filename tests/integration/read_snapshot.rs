//! `--data-dir` reads never write into the operator's store.
//!
//! `AletheiaDB` has no read-only open: opening replays the write-ahead log and
//! its background persistence rewrites the index files. Query lanes used to
//! open the LIVE store that way, so a read running while a writer (an ingest,
//! a refresh, a daemon) worked in the same directory had both persisting the
//! same files at once — and a store left that way stayed permanently
//! unreadable. Every read now opens a private copy.

#![cfg(feature = "embedded-aletheiadb")]

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use assert_cmd::Command;

fn egregore() -> Command {
    Command::cargo_bin("egregore").expect("egregore binary should build")
}

/// Every file under `root` with its full contents, keyed by relative path.
fn fingerprint(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read store dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).expect("under root").to_path_buf();
                out.insert(rel, fs::read(&path).expect("read store file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn dir_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    })
}

/// A store whose writer was killed mid-ingest holds an un-replayed WAL tail —
/// the state a live writer's store is in while a read runs beside it. A query
/// over it must leave every byte of the store untouched (before the fix the
/// read replayed the tail and rewrote the index files in place).
#[test]
fn query_over_a_store_with_an_unreplayed_wal_leaves_it_untouched() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn anchor_fn() -> u8 { 1 }\n").expect("lib.rs");
    for file in 0..200 {
        let mut body = String::new();
        for f in 0..40 {
            writeln!(body, "pub fn f{file}_{f}(x: u32) -> u32 {{ x + {f} }}").expect("write fn");
        }
        fs::write(repo.join(format!("src/m{file}.rs")), body).expect("module");
    }
    let graph = temp.path().join("graph.jsonl");
    egregore()
        .args(["scan"])
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .arg("--no-index")
        .assert()
        .success();

    let store = temp.path().join("store");
    // Kill the writer once its WAL has grown, leaving an un-replayed tail.
    let mut writer = std::process::Command::new(assert_cmd::cargo::cargo_bin("egregore"))
        .arg("ingest")
        .arg(&graph)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&store)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn ingest");
    let deadline = Instant::now() + Duration::from_secs(300);
    while dir_bytes(&store.join("wal")) < 256 * 1024 {
        if writer.try_wait().expect("poll ingest").is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "ingest never grew its WAL");
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = writer.kill();
    let _ = writer.wait();
    assert!(store.join("wal").is_dir(), "the killed writer left a store");

    let before = fingerprint(&store);
    let output = egregore()
        .args(["query", "symbol", "anchor_fn", "--data-dir"])
        .arg(&store)
        .output()
        .expect("query runs");
    assert!(
        matches!(output.status.code(), Some(0 | 2)),
        "the read answers or reports no match: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = fingerprint(&store);
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(
        changed.is_empty(),
        "a read rewrote store files: {changed:?}"
    );
}

/// A read pointed at a store that does not exist answers as over an empty
/// store and does not create the directory as a side effect.
#[test]
fn query_over_a_missing_store_does_not_create_it() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("never-ingested");
    let output = egregore()
        .args(["query", "symbol", "anything", "--data-dir"])
        .arg(&store)
        .output()
        .expect("query runs");
    assert!(
        output.status.code().is_some(),
        "the read exits normally: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!store.exists(), "a read created the store directory");
}

/// Many CLI refusals end through `process::exit`, which runs no destructors,
/// so a read's private copy can outlive the read — the semantic lane's
/// `semantic_index_absent` refusal over an un-embedded store does exactly
/// that. Each later read reclaims every abandoned copy: however many reads
/// run, at most one copy (the last read's) is ever left in the temp dir.
#[cfg(feature = "embeddings")]
#[test]
fn repeated_refused_reads_never_accumulate_store_copies() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn anchor_fn() -> u8 { 1 }\n").expect("lib.rs");
    let graph = temp.path().join("graph.jsonl");
    egregore()
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .arg("--no-index")
        .assert()
        .success();
    let store = temp.path().join("store");
    egregore()
        .arg("ingest")
        .arg(&graph)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&store)
        .assert()
        .success();

    let tmpdir = temp.path().join("tmp");
    fs::create_dir(&tmpdir).expect("tmp dir");
    for query in ["first", "second", "third", "fourth"] {
        let output = egregore()
            .env("TMPDIR", &tmpdir)
            .args(["query", "semantic", query, "--data-dir"])
            .arg(&store)
            .output()
            .expect("query runs");
        assert_eq!(
            output.status.code(),
            Some(2),
            "an un-embedded store refuses: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    // Every directory a read left in the temp dir: the copy slots under the
    // private parent, plus anything else (a leaked `tempfile` dir).
    let mut copies: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(&tmpdir)
        .expect("tmp dir")
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("egregore-read-copies")
        {
            copies.extend(
                fs::read_dir(&path)
                    .expect("copies dir")
                    .filter_map(Result::ok)
                    .map(|slot| slot.path())
                    .filter(|slot| slot.is_dir()),
            );
        } else {
            copies.push(path);
        }
    }
    assert!(copies.len() <= 1, "store copies accumulated: {copies:?}");
}
