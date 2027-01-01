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

#[test]
fn eg_risk_never_runs_a_repository_configured_program() {
    let fixture = hostile_repo();
    let output = eg(&["risk", &fixture.repo.to_string_lossy(), "--format", "json"]);
    assert!(
        output.status.success(),
        "risk failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"files_changed\":1"),
        "risk should still see the working-tree edit: {stdout}"
    );
    assert_no_hook_ran(&fixture, "risk");
}

#[test]
fn eg_mutants_never_runs_a_repository_configured_program() {
    let fixture = hostile_repo();
    let output = eg(&[
        "mutants",
        &fixture.repo.to_string_lossy(),
        "--format",
        "json",
    ]);
    assert!(
        output.status.success(),
        "mutants failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"ok\":true"),
        "mutants should still answer: {stdout}"
    );
    assert_no_hook_ran(&fixture, "mutants");
}

/// Runs git and returns its trimmed stdout.
fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout)
        .expect("utf-8 git output")
        .trim()
        .to_owned()
}

/// A two-commit Rust crate with a clean working tree and no hostile
/// configuration yet.
fn plain_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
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
    std::fs::write(repo.join("src/lib.rs"), "pub fn first() -> u32 { 1 }\n").expect("write lib");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("src/lib.rs"), "pub fn second() -> u32 { 2 }\n").expect("edit lib");
    git(&repo, &["commit", "-qam", "two"]);
    (dir, repo)
}

/// Rewrites `HEAD` as a commit that carries a (bogus) PGP signature, and makes
/// `.git/config` verify signatures with a program of the attacker's choice.
/// Git runs `gpg.program` whenever `log.showSignature` is on and `git log` or
/// `git show` meets a signed commit, also with output that nobody reads.
fn sign_head_and_name_a_verifier(root: &Path, repo: &Path) -> PathBuf {
    let commit = git_stdout(repo, &["cat-file", "commit", "HEAD"]);
    let (headers, message) = commit.split_once("\n\n").expect("a commit has a message");
    let object = root.join("signed-commit");
    std::fs::write(
        &object,
        format!(
            "{headers}\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n iQ==\n \
             -----END PGP SIGNATURE-----\n\n{message}\n"
        ),
    )
    .expect("write commit object");
    let sha = git_stdout(
        repo,
        &[
            "hash-object",
            "-t",
            "commit",
            "-w",
            &object.to_string_lossy(),
        ],
    );
    git(repo, &["update-ref", "HEAD", &sha]);

    let sentinel = root.join("gpg-ran");
    let program = root.join("gpg.sh");
    hook(&program, &sentinel);
    git(repo, &["config", "log.showSignature", "true"]);
    git(repo, &["config", "gpg.format", "openpgp"]);
    git(repo, &["config", "gpg.program", &program.to_string_lossy()]);
    sentinel
}

fn runs(sentinel: &Path) -> usize {
    std::fs::read_to_string(sentinel)
        .unwrap_or_default()
        .lines()
        .count()
}

#[test]
fn eg_scan_history_never_runs_the_repository_signature_verifier() {
    let (dir, repo) = plain_repo();
    let sentinel = sign_head_and_name_a_verifier(dir.path(), &repo);
    let out = dir.path().join("history.graph.jsonl");
    let output = eg(&[
        "scan-history",
        &repo.to_string_lossy(),
        "--out",
        &out.to_string_lossy(),
    ]);
    assert_eq!(
        runs(&sentinel),
        0,
        "`eg scan-history` ran the gpg.program named by the repository's .git/config"
    );
    assert!(
        output.status.success(),
        "scan-history failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let graph = std::fs::read_to_string(&out).expect("read graph");
    let head = git_stdout(&repo, &["rev-parse", "HEAD"]);
    assert!(graph.contains(&head), "the signed commit is still replayed");
}

#[test]
fn eg_doctor_never_runs_the_repository_signature_verifier() {
    let (dir, repo) = plain_repo();
    let sentinel = sign_head_and_name_a_verifier(dir.path(), &repo);
    // The verdict does not matter here: `doctor` also reports on the model
    // cache, which a test host may lack.
    let _ = eg(&[
        "doctor",
        &repo.to_string_lossy(),
        "--data-dir",
        &dir.path().join("store").to_string_lossy(),
        "--out",
        &dir.path().join("graph.jsonl").to_string_lossy(),
    ]);
    assert_eq!(
        runs(&sentinel),
        0,
        "`eg doctor` ran the gpg.program named by the repository's .git/config"
    );
}

/// Marks `repo` as a partial clone and deletes the object `rev` names, so Git
/// fetches it from the remote of `.git/config` when a command reads it.
fn drop_object_of_a_partial_clone(repo: &Path, rev: &str) {
    let oid = git_stdout(repo, &["rev-parse", rev]);
    std::fs::remove_file(repo.join(".git/objects").join(&oid[..2]).join(&oid[2..]))
        .expect("the object is loose");
    git(repo, &["config", "core.repositoryformatversion", "1"]);
    git(repo, &["config", "extensions.partialClone", "origin"]);
    git(repo, &["config", "remote.origin.promisor", "true"]);
}

/// `eg <command>` over a partial clone whose remote is reached with a program
/// that `.git/config` names (`core.sshCommand`).
fn assert_no_transport_program_runs(command: &str, missing: &str) {
    let (dir, repo) = plain_repo();
    drop_object_of_a_partial_clone(&repo, missing);
    let sentinel = dir.path().join("ssh-ran");
    let program = dir.path().join("ssh.sh");
    hook(&program, &sentinel);
    git(
        &repo,
        &["config", "remote.origin.url", "ssh://example.invalid/x"],
    );
    git(
        &repo,
        &["config", "core.sshCommand", &program.to_string_lossy()],
    );
    // A missing object may fail the command. Fetching it may not happen.
    let _ = eg(&[
        command,
        &repo.to_string_lossy(),
        "--out",
        &dir.path().join("graph.jsonl").to_string_lossy(),
    ]);
    assert_eq!(
        runs(&sentinel),
        0,
        "`eg {command}` ran the core.sshCommand named by the repository's .git/config \
         to fetch the missing {missing}"
    );
}

#[test]
fn eg_scan_never_fetches_a_missing_object_with_a_repository_program() {
    assert_no_transport_program_runs("scan", "HEAD^{tree}");
}

#[test]
fn eg_scan_history_never_fetches_a_missing_object_with_a_repository_program() {
    assert_no_transport_program_runs("scan-history", "HEAD~1:src/lib.rs");
}

/// No program is needed for the network half: a `git://` remote alone made
/// `eg scan-history` connect to a host the repository chose.
#[test]
fn eg_scan_history_never_connects_to_the_remote_of_a_partial_clone() {
    let (dir, repo) = plain_repo();
    drop_object_of_a_partial_clone(&repo, "HEAD~1:src/lib.rs");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("local address");
    git(
        &repo,
        &["config", "remote.origin.url", &format!("git://{address}/x")],
    );
    let (sender, connections) = std::sync::mpsc::channel();
    // Accepting and hanging up at once ends Git's fetch. The thread ends with
    // the test process.
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            drop(stream);
            if sender.send(()).is_err() {
                break;
            }
        }
    });
    let output = eg(&[
        "scan-history",
        &repo.to_string_lossy(),
        "--out",
        &dir.path().join("graph.jsonl").to_string_lossy(),
    ]);
    assert!(
        connections.try_recv().is_err(),
        "`eg scan-history` connected to the remote of the repository's .git/config"
    );
    assert!(
        !output.status.success(),
        "a history with a missing blob is refused, never read as complete"
    );
}
