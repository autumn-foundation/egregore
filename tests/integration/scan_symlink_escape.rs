//! `eg scan` never reads a file outside the repository it scans.
//!
//! Threat model: an attacker who controls the content of a repository can make
//! an operator who runs `eg scan` (or `eg refresh` / `eg init`, which share the
//! same walk) copy facts from a file OUTSIDE that repository into the graph,
//! and from there into a store, an export or a served index. Two shapes reach
//! it:
//!
//! - A committed symlink. `git clone` checks a symlink out as a symlink, so a
//!   tracked `Cargo.lock -> ../<elsewhere>/Cargo.lock` is an ordinary clone.
//!   Source discovery already skips a symlinked source file, but the manifest
//!   reader opened `Cargo.lock` by name and followed the link, so the outside
//!   lockfile's pinned versions became `resolved_version` facts.
//! - A shipped `.git` (a tarball, a zip, a copied workspace) whose index lists
//!   `vendor/lib.rs` while the working tree has `vendor` as a symlink to a
//!   directory outside. `git ls-files` lists the index entry, and the scan read
//!   `vendor/lib.rs` through the linked directory, so the outside file's
//!   symbols and TODO notes entered the graph under a repo-relative path.
//!
//! Every case drives the real `egregore` binary and asserts a sentinel that
//! lives only outside the repository never reaches the graph.
#![cfg(unix)]

use std::{
    path::Path,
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

fn init_repo(repo: &Path) {
    std::fs::create_dir_all(repo).expect("mkdir repo");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "warden@example.invalid"]);
    git(repo, &["config", "user.name", "Warden"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    git(repo, &["config", "core.symlinks", "true"]);
}

/// Runs `eg scan <repo> --out <graph>` and returns the graph text.
fn scan(repo: &Path, graph: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_egregore"))
        .arg("scan")
        .arg(repo)
        .arg("--out")
        .arg(graph)
        .arg("--no-index")
        .stdin(Stdio::null())
        .output()
        .expect("egregore should execute");
    assert!(
        output.status.success(),
        "eg scan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read_to_string(graph).expect("read graph")
}

/// The version only the outside lockfile pins.
const OUTSIDE_VERSION: &str = "1.0.987654";

const LOCKFILE: &str = "version = 3\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.987654\"\n\
                        source = \"registry+https://github.com/rust-lang/crates.io-index\"\n";

const MANIFEST: &str = "[package]\nname = \"hostile\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                        [dependencies]\nserde = \"*\"\n";

#[test]
fn a_committed_lockfile_symlink_never_reads_outside_the_repository() {
    let temp = tempfile::tempdir().expect("tempdir");
    // A lockfile the operator has elsewhere on the machine.
    let outside = temp.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    std::fs::write(outside.join("Cargo.lock"), LOCKFILE).expect("write outside lock");

    // The attacker's repository commits `Cargo.lock` as a relative symlink.
    let origin = temp.path().join("origin");
    init_repo(&origin);
    std::fs::create_dir_all(origin.join("src")).expect("mkdir src");
    std::fs::write(origin.join("Cargo.toml"), MANIFEST).expect("write manifest");
    std::fs::write(origin.join("src/lib.rs"), "pub fn a() {}\n").expect("write lib");
    std::os::unix::fs::symlink("../elsewhere/Cargo.lock", origin.join("Cargo.lock"))
        .expect("symlink lockfile");
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-qm", "one"]);

    // The operator clones it next to the outside directory and scans it.
    let clone = temp.path().join("clone");
    let output = Command::new("git")
        .args(["-c", "core.symlinks=true", "clone", "-q"])
        .arg(&origin)
        .arg(&clone)
        .stdin(Stdio::null())
        .output()
        .expect("git clone");
    assert!(output.status.success(), "git clone failed");
    assert!(
        std::fs::symlink_metadata(clone.join("Cargo.lock"))
            .expect("lockfile")
            .file_type()
            .is_symlink(),
        "the clone checks the lockfile out as a symlink"
    );

    let graph = scan(&clone, &temp.path().join("graph.jsonl"));
    assert!(
        !graph.contains(OUTSIDE_VERSION),
        "a version pinned only by a lockfile outside the repository reached the graph"
    );
    assert!(
        !graph.contains("\"resolution\":\"locked\""),
        "a dependency resolved against a lockfile outside the repository"
    );
    assert!(
        graph.contains("\"resolution\":\"lockfile_unreadable\""),
        "a lockfile that resolves outside the repository reads as unreadable"
    );
}

#[test]
fn a_workspace_manifest_symlink_never_reads_outside_the_repository() {
    let temp = tempfile::tempdir().expect("tempdir");
    // A workspace root the operator has elsewhere, pinning a dependency.
    let outside = temp.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    std::fs::write(
        outside.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.dependencies]\n\
         serde = \"=1.0.987654\"\n",
    )
    .expect("write outside manifest");

    // The attacker's repository commits its root manifest as a symlink and a
    // member that inherits the workspace pin.
    let origin = temp.path().join("origin");
    init_repo(&origin);
    std::fs::create_dir_all(origin.join("crates/a/src")).expect("mkdir member");
    std::fs::write(
        origin.join("crates/a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nserde = { workspace = true }\n",
    )
    .expect("write member");
    std::fs::write(origin.join("crates/a/src/lib.rs"), "pub fn a() {}\n").expect("write lib");
    std::os::unix::fs::symlink("../elsewhere/Cargo.toml", origin.join("Cargo.toml"))
        .expect("symlink manifest");
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-qm", "one"]);
    let clone = temp.path().join("clone");
    let output = Command::new("git")
        .args(["-c", "core.symlinks=true", "clone", "-q"])
        .arg(&origin)
        .arg(&clone)
        .stdin(Stdio::null())
        .output()
        .expect("git clone");
    assert!(output.status.success(), "git clone failed");

    let graph = scan(&clone, &temp.path().join("graph.jsonl"));
    assert!(
        !graph.contains("987654"),
        "a requirement pinned only by a manifest outside the repository reached the graph"
    );
}

#[test]
fn a_tracked_path_under_a_symlinked_directory_is_never_read() {
    let temp = tempfile::tempdir().expect("tempdir");
    let outside = temp.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    std::fs::write(
        outside.join("lib.rs"),
        "pub fn outside_sentinel_fn() {}\n// TODO: OUTSIDE_SENTINEL_NOTE\n",
    )
    .expect("write outside source");

    // A shipped checkout: the index lists `vendor/lib.rs`, but the working
    // tree's `vendor` is a symlink to the outside directory.
    let repo = temp.path().join("repo");
    init_repo(&repo);
    std::fs::create_dir_all(repo.join("vendor")).expect("mkdir vendor");
    std::fs::write(repo.join("lib.rs"), "pub fn inside() {}\n").expect("write lib");
    std::fs::write(repo.join("vendor/lib.rs"), "pub fn vendored() {}\n").expect("write vendor");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    std::fs::remove_dir_all(repo.join("vendor")).expect("rm vendor");
    std::os::unix::fs::symlink("../elsewhere", repo.join("vendor")).expect("symlink vendor");

    let graph = scan(&repo, &temp.path().join("graph.jsonl"));
    assert!(
        !graph.contains("outside_sentinel_fn"),
        "a symbol of a file outside the repository reached the graph"
    );
    assert!(
        !graph.contains("OUTSIDE_SENTINEL_NOTE"),
        "a note of a file outside the repository reached the graph"
    );
    assert!(
        graph.contains("\"name\":\"inside\""),
        "the repository's own file is still scanned"
    );
}

#[test]
fn brief_never_reads_an_untracked_symlink_out_of_the_repository() {
    // `eg brief` counts the lines of every untracked file. A shipped checkout
    // can carry an untracked `zero.txt -> /dev/zero`: reading it through the
    // link never ends and grows one line buffer until the allocation aborts.
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    std::fs::write(repo.join("lib.rs"), "pub fn inside() {}\n").expect("write lib");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    let graph = temp.path().join("graph.jsonl");
    scan(&repo, &graph);
    std::os::unix::fs::symlink("/dev/zero", repo.join("zero.txt")).expect("symlink zero");

    // A 3 GB address-space cap turns the unbounded read into a fast abort
    // instead of exhausting the test host.
    let script = format!(
        "ulimit -v 3000000; cd '{}' && exec '{}' brief --graph '{}'",
        repo.display(),
        env!("CARGO_BIN_EXE_egregore"),
        graph.display()
    );
    let output = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .output()
        .expect("sh should execute");
    assert!(
        output.status.success(),
        "eg brief did not survive an untracked symlink to /dev/zero: status {:?}, stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("zero.txt"),
        "the untracked path is still listed"
    );
}

#[test]
fn risk_never_reads_a_symlink_out_of_the_repository() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    init_repo(&repo);
    std::fs::write(repo.join("lib.rs"), "pub fn inside() {}\n").expect("write lib");
    std::os::unix::fs::symlink("/dev/zero", repo.join("committed.rs")).expect("symlink");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    // A tracked file turned into a link, and an untracked link.
    std::fs::remove_file(repo.join("lib.rs")).expect("remove");
    std::os::unix::fs::symlink("/dev/zero", repo.join("lib.rs")).expect("symlink");
    std::os::unix::fs::symlink("/dev/zero", repo.join("new.rs")).expect("symlink");

    let output = Command::new("sh")
        .arg("-c")
        .arg("ulimit -v 3000000; exec \"$0\" risk \"$1\" --format json")
        .arg(env!("CARGO_BIN_EXE_egregore"))
        .arg(&repo)
        .stdin(Stdio::null())
        .output()
        .expect("sh should execute");
    assert!(
        output.status.success(),
        "status {:?}, stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(answer["result"]["level"], "unknown");
    let unread = answer["result"]["unknowns"]
        .as_array()
        .expect("unknowns")
        .iter()
        .find(|unknown| unknown["code"] == "changed_code_not_parsed")
        .expect("the links could not be read as code");
    assert_eq!(
        unread["paths"]["rows"],
        serde_json::json!(["lib.rs", "new.rs"])
    );
}

#[test]
fn a_committed_doc_root_symlink_never_imports_docs_from_outside() {
    // `eg import docs` already skips a symlinked entry INSIDE a doc root, but
    // the root itself (`docs/adr`) was followed: a committed
    // `docs/adr -> ../../elsewhere` imported every outside `.md` title under a
    // repo-relative path.
    let temp = tempfile::tempdir().expect("tempdir");
    let outside = temp.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    std::fs::write(
        outside.join("0001-private.md"),
        "# OUTSIDE_SENTINEL_TITLE\n\nStatus: Accepted\n\nSee `src/lib.rs`.\n",
    )
    .expect("write outside doc");

    let origin = temp.path().join("origin");
    init_repo(&origin);
    std::fs::create_dir_all(origin.join("docs")).expect("mkdir docs");
    std::fs::create_dir_all(origin.join("src")).expect("mkdir src");
    std::fs::write(origin.join("src/lib.rs"), "pub fn a() {}\n").expect("write lib");
    std::os::unix::fs::symlink("../../elsewhere", origin.join("docs/adr")).expect("symlink adr");
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-qm", "one"]);
    let clone = temp.path().join("clone");
    let output = Command::new("git")
        .args(["-c", "core.symlinks=true", "clone", "-q"])
        .arg(&origin)
        .arg(&clone)
        .stdin(Stdio::null())
        .output()
        .expect("git clone");
    assert!(output.status.success(), "git clone failed");

    let code_graph = temp.path().join("graph.jsonl");
    scan(&clone, &code_graph);
    let out = temp.path().join("docs.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_egregore"))
        .args(["import", "docs", "--repo-root"])
        .arg(&clone)
        .arg("--code-graph")
        .arg(&code_graph)
        .arg("--out")
        .arg(&out)
        .stdin(Stdio::null())
        .output()
        .expect("egregore should execute");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let written = std::fs::read_to_string(&out).unwrap_or_default();
    assert!(
        !written.contains("OUTSIDE_SENTINEL_TITLE") && !stdout.contains("OUTSIDE_SENTINEL_TITLE"),
        "a document outside the repository was imported"
    );
}
