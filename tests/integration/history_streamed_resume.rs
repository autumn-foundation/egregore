#![allow(missing_docs)]

//! Streamed `scan-history --resume-from` (issue #651).
//!
//! The in-memory resume parsed every frontier record: 1.29 GB of littleguy
//! frontier took 6,986 MiB. The streamed resume reads the frontier three
//! times as a stream and holds a few fields per record. These tests pin that
//! it runs (not the in-memory fallback) and writes the bytes of a fresh
//! replay, and that it gives way to the in-memory resume where it must.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use aletheia_egregore::history::{
    HistoryWalk, HistoryWindow, InMemoryResumeReason, StreamedResume, write_extended_window_jsonl,
    write_repository_history_jsonl, write_resumed_history_jsonl,
};

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-04-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-04-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn write(repo: &Path, relative: &str, contents: &str) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, contents).expect("write");
}

fn dated(repo: &Path, args: &[&str], day: u32) {
    let date = format!("2026-04-{day:02}T00:00:00Z");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .stdin(Stdio::null())
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(repo: &Path, message: &str, day: u32) {
    git(repo, &["add", "-A"]);
    dated(repo, &["commit", "-q", "-m", message], day);
}

/// The first part: several languages, a cross-file call and a committed
/// secret, so the frontier holds redacted records and their evidence.
fn seed_first_part(repo: &Path) {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q", "-b", "trunk"]);
    git(repo, &["config", "user.email", "codegraph@example.invalid"]);
    git(repo, &["config", "user.name", "Codegraph"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    write(
        repo,
        "Cargo.toml",
        "[package]\nname = \"resume\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo,
        "src/lib.rs",
        "pub mod a;\npub mod b;\npub fn root() -> u32 { a::new() + b::new() }\n",
    );
    write(repo, "src/a.rs", "pub fn new() -> u32 { 1 }\n");
    write(repo, "src/b.rs", "pub fn new() -> u32 { 2 }\n");
    commit(repo, "seed", 1);
    write(
        repo,
        "src/c.rs",
        "pub fn caller() -> u32 { new() }\npub const TOKEN: &str = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789\";\n",
    );
    write(repo, "tool.py", "def helper():\n    return 1\n");
    commit(repo, "add c and python", 2);
    git(repo, &["checkout", "-q", "-b", "side", "HEAD~1"]);
    write(repo, "src/side.rs", "pub fn side() -> u32 { 9 }\n");
    commit(repo, "side branch", 3);
    git(repo, &["checkout", "-q", "trunk"]);
}

/// The new commits: a change, a deletion, a late merge of the side branch,
/// and a second secret.
fn seed_second_part(repo: &Path) {
    write(
        repo,
        "src/a.rs",
        "pub fn new() -> u32 { 10 }\npub fn other() -> u32 { new() }\n",
    );
    commit(repo, "modify a", 4);
    fs::remove_file(repo.join("src/b.rs")).expect("rm");
    write(
        repo,
        "src/lib.rs",
        "pub mod a;\npub fn root() -> u32 { a::new() }\n",
    );
    commit(repo, "delete b", 5);
    dated(
        repo,
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
        6,
    );
    write(
        repo,
        "web/app.ts",
        "export function boot(): number { return 1; }\n// API_KEY=\"hunterSECRETtokenValueLong123\"\n",
    );
    commit(repo, "add ts", 7);
}

fn fresh(repo: &Path, walk: HistoryWalk, out: &Path) -> String {
    write_repository_history_jsonl(
        repo,
        None,
        &HistoryWindow::Full,
        walk,
        false,
        out,
        usize::MAX,
    )
    .expect("fresh replay");
    fs::read_to_string(out).expect("read fresh")
}

fn resume(repo: &Path, frontier: &Path, walk: HistoryWalk, out: &Path) -> StreamedResume {
    // A small sort budget forces spilled runs in the merge.
    write_resumed_history_jsonl(repo, None, frontier, walk, false, out, 4096)
        .expect("streamed resume")
}

#[test]
fn a_streamed_resume_writes_the_bytes_of_a_fresh_replay_for_both_walks() {
    for walk in [HistoryWalk::Topo, HistoryWalk::FirstParent] {
        let temp = tempfile::tempdir().expect("temp");
        let repo = temp.path().join("repo");
        seed_first_part(&repo);
        let frontier = temp.path().join("frontier.jsonl");
        fresh(&repo, walk, &frontier);
        seed_second_part(&repo);

        let resumed = temp.path().join("resumed.jsonl");
        let outcome = resume(&repo, &frontier, walk, &resumed);
        let processed = match walk {
            // modify a, delete b, the side commit, the merge, add ts.
            HistoryWalk::Topo => 5,
            // The side commit is not on the trunk.
            HistoryWalk::FirstParent => 4,
        };
        assert_eq!(
            outcome,
            StreamedResume::Resumed {
                processed,
                skipped: 2
            },
            "{walk:?}"
        );
        let text = fs::read_to_string(&resumed).expect("resumed");
        assert_eq!(
            text,
            fresh(&repo, walk, &temp.path().join("fresh.jsonl")),
            "{walk:?}"
        );
        assert!(!text.contains("hunterSECRETtokenValueLong123"));
        assert!(!text.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
        // The spill directory is gone.
        let leftovers: Vec<String> = fs::read_dir(temp.path())
            .expect("ls")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.starts_with(".egregore"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}

#[test]
fn a_streamed_resume_may_write_over_its_own_frontier() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    let frontier = temp.path().join("frontier.jsonl");
    fresh(&repo, HistoryWalk::FirstParent, &frontier);
    seed_second_part(&repo);
    let outcome = resume(&repo, &frontier, HistoryWalk::FirstParent, &frontier);
    assert!(matches!(
        outcome,
        StreamedResume::Resumed { processed: 4, .. }
    ));
    assert_eq!(
        fs::read_to_string(&frontier).expect("frontier"),
        fresh(
            &repo,
            HistoryWalk::FirstParent,
            &temp.path().join("fresh.jsonl")
        )
    );
}

#[test]
fn a_streamed_resume_with_no_new_commit_writes_nothing() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    let frontier = temp.path().join("frontier.jsonl");
    fresh(&repo, HistoryWalk::Topo, &frontier);
    let out = temp.path().join("out.jsonl");
    assert_eq!(
        resume(&repo, &frontier, HistoryWalk::Topo, &out),
        StreamedResume::Resumed {
            processed: 0,
            skipped: 2
        }
    );
    assert!(!out.exists());
}

#[test]
fn a_streamed_resume_refuses_the_other_walk_and_a_foreign_or_missing_tip() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    let frontier = temp.path().join("frontier.jsonl");
    fresh(&repo, HistoryWalk::Topo, &frontier);
    let out = temp.path().join("out.jsonl");
    let code = |result: aletheia_egregore::Result<StreamedResume>| match result {
        Err(aletheia_egregore::CodegraphError::HistoryResume { code, .. }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert_eq!(
        code(write_resumed_history_jsonl(
            &repo,
            None,
            &frontier,
            HistoryWalk::FirstParent,
            false,
            &out,
            4096
        )),
        "history_walk_mismatch"
    );
    assert_eq!(
        code(write_resumed_history_jsonl(
            &repo,
            Some("someone/else"),
            &frontier,
            HistoryWalk::Topo,
            false,
            &out,
            4096
        )),
        "repository_identity_mismatch"
    );
    // A tree scan is no frontier.
    let tree = temp.path().join("tree.jsonl");
    fs::write(&tree, "").expect("empty");
    assert_eq!(
        code(write_resumed_history_jsonl(
            &repo,
            None,
            &tree,
            HistoryWalk::Topo,
            false,
            &out,
            4096
        )),
        "no_resume_point"
    );
    fs::write(&tree, "not json\n").expect("garbage");
    assert_eq!(
        code(write_resumed_history_jsonl(
            &repo,
            None,
            &tree,
            HistoryWalk::Topo,
            false,
            &out,
            4096
        )),
        "invalid_frontier"
    );
    assert!(!out.exists(), "a refusal writes nothing");
}

#[test]
fn a_first_parent_tip_off_the_trunk_is_refused() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    git(&repo, &["checkout", "-q", "side"]);
    let frontier = temp.path().join("frontier.jsonl");
    fresh(&repo, HistoryWalk::FirstParent, &frontier);
    git(&repo, &["checkout", "-q", "trunk"]);
    seed_second_part(&repo);
    let out = temp.path().join("out.jsonl");
    match write_resumed_history_jsonl(
        &repo,
        None,
        &frontier,
        HistoryWalk::FirstParent,
        false,
        &out,
        4096,
    ) {
        Err(aletheia_egregore::CodegraphError::HistoryResume { code, .. }) => {
            assert_eq!(code, "history_tip_off_trunk");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(!out.exists());
}

#[test]
fn a_raw_frontier_that_this_resume_redacts_resumes_in_memory() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    let frontier = temp.path().join("frontier.jsonl");
    write_repository_history_jsonl(
        &repo,
        None,
        &HistoryWindow::Full,
        HistoryWalk::Topo,
        true,
        &frontier,
        usize::MAX,
    )
    .expect("raw replay");
    seed_second_part(&repo);
    let out = temp.path().join("out.jsonl");
    assert_eq!(
        resume(&repo, &frontier, HistoryWalk::Topo, &out),
        StreamedResume::InMemory(InMemoryResumeReason::UnredactedRecords)
    );
    assert!(!out.exists());
}

#[test]
fn a_frontier_of_two_repositories_resumes_in_memory() {
    let temp = tempfile::tempdir().expect("temp");
    let one = temp.path().join("one");
    let two = temp.path().join("two");
    seed_first_part(&one);
    seed_first_part(&two);
    write(&two, "src/two.rs", "pub fn two() {}\n");
    commit(&two, "two", 9);
    let frontier_one = temp.path().join("one.jsonl");
    let frontier_two = temp.path().join("two.jsonl");
    write_repository_history_jsonl(
        &one,
        Some("acme/one"),
        &HistoryWindow::Full,
        HistoryWalk::Topo,
        false,
        &frontier_one,
        usize::MAX,
    )
    .expect("one");
    write_repository_history_jsonl(
        &two,
        Some("acme/two"),
        &HistoryWindow::Full,
        HistoryWalk::Topo,
        false,
        &frontier_two,
        usize::MAX,
    )
    .expect("two");
    let shared = temp.path().join("shared.jsonl");
    let mut lines: Vec<String> = [&frontier_one, &frontier_two]
        .iter()
        .flat_map(|path| {
            fs::read_to_string(path)
                .expect("read")
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    lines.sort();
    fs::write(&shared, lines.join("\n") + "\n").expect("shared");
    seed_second_part(&one);
    let out = temp.path().join("out.jsonl");
    assert_eq!(
        write_resumed_history_jsonl(
            &one,
            Some("acme/one"),
            &shared,
            HistoryWalk::Topo,
            false,
            &out,
            4096
        )
        .expect("resume"),
        StreamedResume::InMemory(InMemoryResumeReason::SeveralRepositories)
    );
    assert!(!out.exists());
}

/// A first-parent replay of the newest `max_commits` commits.
fn window(repo: &Path, max_commits: usize, walk: HistoryWalk, out: &Path) -> String {
    write_repository_history_jsonl(
        repo,
        None,
        &HistoryWindow::Count { max_commits },
        walk,
        false,
        out,
        usize::MAX,
    )
    .expect("windowed replay");
    fs::read_to_string(out).expect("read window")
}

#[test]
fn an_extended_window_writes_the_bytes_of_a_fresh_longer_window() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    let frontier = temp.path().join("frontier.jsonl");
    window(&repo, 1, HistoryWalk::FirstParent, &frontier);
    seed_second_part(&repo);

    // Twice, so a frontier that already grew goes on too.
    let head = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "HEAD~2"]);
    for (processed, skipped) in [(2, 1), (2, 3)] {
        let outcome = write_extended_window_jsonl(&repo, None, &frontier, false, &frontier, 4096)
            .expect("extended window");
        assert_eq!(outcome, StreamedResume::Resumed { processed, skipped });
        assert_eq!(
            fs::read_to_string(&frontier).expect("frontier"),
            window(
                &repo,
                processed + skipped,
                HistoryWalk::FirstParent,
                &temp.path().join("fresh.jsonl")
            )
        );
        git(&repo, &["checkout", "-q", &head]);
    }
}

#[test]
fn only_an_extended_resume_takes_a_window_and_only_a_first_parent_one() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    let frontier = temp.path().join("frontier.jsonl");
    let out = temp.path().join("out.jsonl");
    let code = |result: aletheia_egregore::Result<StreamedResume>| match result {
        Err(aletheia_egregore::CodegraphError::HistoryResume { code, .. }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    };
    window(&repo, 1, HistoryWalk::FirstParent, &frontier);
    assert_eq!(
        code(write_resumed_history_jsonl(
            &repo,
            None,
            &frontier,
            HistoryWalk::FirstParent,
            false,
            &out,
            4096
        )),
        "no_resume_point"
    );
    assert_eq!(
        code(write_extended_window_jsonl(
            &repo,
            Some("someone/else"),
            &frontier,
            false,
            &out,
            4096
        )),
        "repository_identity_mismatch"
    );
    window(&repo, 1, HistoryWalk::Topo, &frontier);
    assert_eq!(
        code(write_extended_window_jsonl(
            &repo, None, &frontier, false, &out, 4096
        )),
        "no_resume_point"
    );
    assert!(!out.exists(), "a refusal writes nothing");
}
