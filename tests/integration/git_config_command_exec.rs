//! A repository's own `.git/config` never makes an `eg` read command run a
//! program.
//!
//! Threat model: an attacker who ships a repository WITH its `.git` directory
//! (a tarball, a zip attached to a bug report, a copied workspace) controls
//! `.git/config`. Git runs `core.fsmonitor` as a program for every command that
//! consults the index (`ls-files`, `check-ignore`, `diff`, `status`, `grep`),
//! and runs a `diff.<driver>.textconv` program for every file a tracked
//! `.gitattributes` assigns that driver when it renders a patch. So an operator
//! who only runs `eg scan`, `eg scan-history` or `eg brief` on that checkout,
//! which the docs describe as strictly read-only, would execute the attacker's
//! program with the operator's privileges. Git's own `safe.directory` check
//! does not apply: the operator owns the extracted files.
//!
//! Every command below is driven through the real `egregore` binary over a
//! crafted fixture whose hooks append to a sentinel file. A program that ran
//! leaves a line in it.
#![cfg(unix)]

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Writes an executable hook that records its run in `sentinel` and, for a
/// textconv driver, passes the file through so Git still gets valid output.
fn hook(path: &Path, sentinel: &Path) {
    std::fs::write(
        path,
        format!(
            "#!/bin/sh\necho ran >> '{}'\n[ -f \"$1\" ] && cat \"$1\"\nexit 0\n",
            sentinel.display()
        ),
    )
    .expect("write hook");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod hook");
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    fsmonitor_sentinel: PathBuf,
    textconv_sentinel: PathBuf,
}

/// A committed Rust crate whose `.git/config` names a `core.fsmonitor` hook and
/// a `diff.evil.textconv` driver that its tracked `.gitattributes` applies to
/// every `.rs` file, with one uncommitted edit so a working-tree diff renders.
fn hostile_repo() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join("src")).expect("mkdir");
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "warden@example.invalid"]);
    git(&repo, &["config", "user.name", "Warden"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"hostile\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write manifest");
    std::fs::write(repo.join("src/lib.rs"), "pub fn helper() -> u32 { 1 }\n").expect("write lib");
    std::fs::write(repo.join(".gitattributes"), "*.rs diff=evil\n").expect("write attrs");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);

    let fsmonitor_sentinel = root.join("fsmonitor-ran");
    let textconv_sentinel = root.join("textconv-ran");
    let fsmonitor_hook = root.join("fsmonitor.sh");
    let textconv_hook = root.join("textconv.sh");
    hook(&fsmonitor_hook, &fsmonitor_sentinel);
    hook(&textconv_hook, &textconv_sentinel);
    // The hooks go in only after the fixture is built, so the setup commands
    // above never trip them.
    git(
        &repo,
        &[
            "config",
            "core.fsmonitor",
            &fsmonitor_hook.to_string_lossy(),
        ],
    );
    git(
        &repo,
        &[
            "config",
            "diff.evil.textconv",
            &textconv_hook.to_string_lossy(),
        ],
    );
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn helper() -> u32 { 1 }\npub fn added() -> u32 { 2 }\n",
    )
    .expect("edit lib");
    Fixture {
        _dir: dir,
        root,
        repo,
        fsmonitor_sentinel,
        textconv_sentinel,
    }
}

fn eg(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_egregore"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("egregore should execute")
}

fn assert_no_hook_ran(fixture: &Fixture, command: &str) {
    for sentinel in [&fixture.fsmonitor_sentinel, &fixture.textconv_sentinel] {
        let runs = std::fs::read_to_string(sentinel).unwrap_or_default();
        assert!(
            runs.is_empty(),
            "`eg {command}` ran a program named by the repository's .git/config \
             ({}: {} run(s))",
            sentinel.file_name().unwrap_or_default().to_string_lossy(),
            runs.lines().count()
        );
    }
}

#[test]
fn eg_scan_never_runs_a_repository_configured_program() {
    let fixture = hostile_repo();
    let out = fixture.root.join("graph.jsonl");
    let output = eg(&[
        "scan",
        &fixture.repo.to_string_lossy(),
        "--out",
        &out.to_string_lossy(),
    ]);
    assert!(
        output.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_hook_ran(&fixture, "scan");
}

#[test]
fn eg_scan_history_never_runs_a_repository_configured_program() {
    let fixture = hostile_repo();
    let out = fixture.root.join("history.graph.jsonl");
    let output = eg(&[
        "scan-history",
        &fixture.repo.to_string_lossy(),
        "--out",
        &out.to_string_lossy(),
    ]);
    assert!(
        output.status.success(),
        "scan-history failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_hook_ran(&fixture, "scan-history");
}

#[test]
fn eg_brief_never_runs_a_repository_configured_program() {
    let fixture = hostile_repo();
    // An empty graph is enough: the working-tree diff is computed before the
    // store is consulted.
    let graph = fixture.root.join("empty.graph.jsonl");
    std::fs::write(&graph, "").expect("write graph");
    let output = eg(&[
        "brief",
        &fixture.repo.to_string_lossy(),
        "--graph",
        &graph.to_string_lossy(),
    ]);
    assert!(
        output.status.success(),
        "brief failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("src/lib.rs"),
        "brief should still see the working-tree edit: {stdout}"
    );
    assert_no_hook_ran(&fixture, "brief");
}
