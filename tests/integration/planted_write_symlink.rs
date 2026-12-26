//! `eg` never writes its own bookkeeping files through a symlink.
//!
//! Threat model: an attacker who can commit to a repository can make an
//! operator who scans or refreshes a clone of it overwrite a file outside the
//! clone, through a committed symlink at a name `eg` writes by itself: the
//! sidecar index's staging file next to `--out`, and the refresh cache in the
//! data directory. The operator named neither file, and only followed the
//! documented workflow.
//!
//! Every case drives the real `egregore` binary over a repository that holds
//! the link, and asserts that the file outside keeps its content.
#![cfg(unix)]

use std::{
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const OUTSIDE: &str = "a file of the operator\n";

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    outside: PathBuf,
}

/// A repository with one source file, and a file of the operator beside it.
fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).expect("mkdir src");
    std::fs::write(repo.join("src/lib.rs"), "pub fn alpha() {}\n").expect("write lib");
    let init = Command::new("git")
        .args(["init", "-q"])
        .arg(&repo)
        .stdin(Stdio::null())
        .status()
        .expect("git should execute");
    assert!(init.success());
    let outside = temp.path().join("outside.txt");
    std::fs::write(&outside, OUTSIDE).expect("write outside file");
    Fixture {
        _temp: temp,
        repo,
        outside,
    }
}

/// Runs `egregore` inside `repo`, as the documented workflow does.
fn egregore(repo: &Path, args: &[&str]) {
    let output = Command::new(env!("CARGO_BIN_EXE_egregore"))
        .current_dir(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("egregore should execute");
    assert!(
        output.status.success(),
        "egregore {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_regular_file(path: &Path) {
    let metadata = std::fs::symlink_metadata(path).expect("the file should exist");
    assert!(metadata.is_file(), "{} is not a file", path.display());
}

#[test]
fn scan_never_writes_its_index_through_a_committed_symlink() {
    let fixture = fixture();
    symlink(&fixture.outside, fixture.repo.join("graph.jsonl.idx.tmp")).expect("plant link");

    egregore(&fixture.repo, &["scan", ".", "--out", "graph.jsonl"]);

    let after = std::fs::read(&fixture.outside).expect("outside file");
    assert_eq!(
        String::from_utf8_lossy(&after),
        OUTSIDE,
        "eg scan overwrote a file outside the repository"
    );
    assert_regular_file(&fixture.repo.join("graph.jsonl.idx"));
}

#[cfg(feature = "embedded-aletheiadb")]
mod refresh_cache {
    use super::{OUTSIDE, assert_regular_file, egregore, fixture, symlink};

    /// Builds the store with the documented scan + ingest steps.
    fn ingest(fixture: &super::Fixture) {
        egregore(&fixture.repo, &["scan", ".", "--out", "graph.jsonl"]);
        egregore(
            &fixture.repo,
            &[
                "ingest",
                "graph.jsonl",
                "--adapter",
                "embedded",
                "--data-dir",
                ".egregore",
            ],
        );
    }

    #[test]
    fn refresh_never_creates_a_file_through_a_committed_cache_symlink() {
        let fixture = fixture();
        let absent = fixture.outside.with_file_name("absent.txt");
        let cache = fixture.repo.join(".egregore/codegraph-cache.json");
        std::fs::create_dir_all(cache.parent().expect("parent")).expect("mkdir data dir");
        symlink(&absent, &cache).expect("plant link");
        ingest(&fixture);

        egregore(&fixture.repo, &["refresh", ".", "--data-dir", ".egregore"]);

        assert!(
            !absent.exists(),
            "eg refresh created a file outside the repository"
        );
        assert_regular_file(&cache);
    }

    /// A link counts as "no cache": its target is neither read nor written,
    /// and the refresh rebuilds every file.
    #[test]
    fn refresh_neither_reads_nor_writes_a_file_behind_a_cache_symlink() {
        let fixture = fixture();
        let cache = fixture.repo.join(".egregore/codegraph-cache.json");
        std::fs::create_dir_all(cache.parent().expect("parent")).expect("mkdir data dir");
        symlink(&fixture.outside, &cache).expect("plant link");
        ingest(&fixture);

        egregore(&fixture.repo, &["refresh", ".", "--data-dir", ".egregore"]);

        let after = std::fs::read_to_string(&fixture.outside).expect("outside file");
        assert_eq!(after, OUTSIDE);
        assert_regular_file(&cache);
    }
}

/// The GitHub importer keeps its state at a default name beside `--out`.
#[test]
fn github_state_replaces_a_symlink_and_leaves_its_target() {
    use aletheia_egregore::github::state::State;

    let fixture = fixture();
    let path = fixture.repo.join(".github-import-state.json");
    symlink(&fixture.outside, &path).expect("plant link");

    State::fresh("acme/alpha", "https://api.github.com")
        .save(&path)
        .expect("save state");

    let after = std::fs::read_to_string(&fixture.outside).expect("outside file");
    assert_eq!(after, OUTSIDE);
    assert_regular_file(&path);
}

mod replace_file {
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

    use aletheia_egregore::fs::replace_file;

    #[test]
    fn it_replaces_the_content_and_leaves_no_staging_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file");
        std::fs::write(&path, "a longer old content").expect("write");

        replace_file(&path, b"new").expect("replace");

        assert_eq!(std::fs::read(&path).expect("read"), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 1);
    }

    #[test]
    fn a_new_file_has_the_mode_of_an_ordinary_new_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (ordinary, replaced) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&ordinary, "x").expect("write");
        replace_file(&replaced, b"x").expect("replace");
        let mode = |path| std::fs::metadata(path).expect("stat").permissions().mode();
        assert_eq!(mode(&ordinary), mode(&replaced));
    }

    /// The operator made the file private, so its replacement is private too.
    #[test]
    fn an_existing_file_keeps_its_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file");
        for wanted in [0o600, 0o666] {
            std::fs::write(&path, "old").expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(wanted))
                .expect("chmod");
            replace_file(&path, b"new").expect("replace");
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, wanted);
        }
    }

    #[test]
    fn it_fails_on_a_directory_and_leaves_no_staging_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("taken");
        std::fs::create_dir(&path).expect("mkdir");
        replace_file(&path, b"x").expect_err("a directory is not replaced");
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 1);
    }

    /// A pipe stands in for `/dev/null`, so a failure cannot damage the host.
    #[test]
    fn it_writes_to_a_pipe_and_does_not_replace_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo should execute");
        assert!(made.success());
        let reader = std::thread::spawn({
            let path = path.clone();
            move || std::fs::read(path).expect("read pipe")
        });

        replace_file(&path, b"state").expect("write to the pipe");

        assert_eq!(reader.join().expect("reader"), b"state");
        let kind = std::fs::symlink_metadata(&path).expect("stat").file_type();
        assert!(kind.is_fifo());
    }
}
