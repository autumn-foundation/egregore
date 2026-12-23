#![allow(missing_docs)]

//! Unit-cached history replay (ADR 0013) writes exactly what the full
//! pipeline writes.
//!
//! Each test builds a history that exercises one family of per-commit inputs
//! (cross-file calls and trait dispatch, out-of-line test modules, crate
//! attribution from manifests, redaction, skipped blobs, merges and deletions)
//! and replays it in both [`ReplayMode`]s; the two JSONL outputs must be
//! byte-identical. A seeded random walk over file variants covers
//! combinations the hand-written histories miss.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use aletheia_egregore::history::{
    HistoryWalk, HistoryWindow, ReplayMode, write_repository_history_jsonl_with_mode,
};

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-03-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-03-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(repo: &Path, relative: &str, contents: &[u8]) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, contents).expect("write");
}

fn remove(repo: &Path, relative: &str) {
    let path = repo.join(relative);
    if path.is_dir() {
        fs::remove_dir_all(path).expect("rmdir");
    } else if path.exists() {
        fs::remove_file(path).expect("rm");
    }
}

fn commit(repo: &Path, message: &str) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", message]);
}

fn init_repo(repo: &Path) {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "codegraph@example.invalid"]);
    git(repo, &["config", "user.name", "Codegraph"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
}

/// Replays `repo` in both modes (with and without redaction) and asserts the
/// outputs are byte-identical.
fn assert_modes_agree(repo: &Path) {
    let out_dir = tempfile::tempdir().expect("out dir");
    for raw_literals in [false, true] {
        let mut outputs = Vec::new();
        for mode in [ReplayMode::Full, ReplayMode::UnitCached] {
            let out = out_dir
                .path()
                .join(format!("{mode:?}-{raw_literals}.jsonl"));
            write_repository_history_jsonl_with_mode(
                repo,
                None,
                &HistoryWindow::Full,
                HistoryWalk::Topo,
                raw_literals,
                &out,
                64 * 1024 * 1024,
                mode,
            )
            .expect("replay");
            outputs.push(fs::read_to_string(&out).expect("read output"));
        }
        if outputs[0] != outputs[1] {
            let full: std::collections::BTreeSet<&str> = outputs[0].lines().collect();
            let cached: std::collections::BTreeSet<&str> = outputs[1].lines().collect();
            let only_full: Vec<&&str> = full.difference(&cached).take(5).collect();
            let only_cached: Vec<&&str> = cached.difference(&full).take(5).collect();
            panic!(
                "unit-cached replay diverged (raw_literals={raw_literals}):\n\
                 only in full: {only_full:#?}\nonly in unit-cached: {only_cached:#?}"
            );
        }
    }
}

const MANIFEST: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

/// Cross-file calls, trait dispatch, `self` calls, macros, struct literals and
/// imports, edited one file at a time so most files stay cached.
#[test]
fn calls_dispatch_macros_and_imports_agree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    init_repo(repo);
    write(repo, "Cargo.toml", MANIFEST.as_bytes());
    write(
        repo,
        "src/lib.rs",
        b"pub mod device;\npub mod widget;\nuse crate::widget::Widget;\n\
          macro_rules! twice { ($e:expr) => { $e; $e } }\n\
          pub fn entry(d: &dyn device::Device) -> u32 { twice!(helper()); let w = Widget { n: 1 }; d.read() + w.size() }\n\
          pub fn helper() -> u32 { 1 }\n",
    );
    write(
        repo,
        "src/device.rs",
        b"pub trait Device { fn read(&self) -> u32; fn twice(&self) -> u32 { self.read() * 2 } }\n",
    );
    write(
        repo,
        "src/widget.rs",
        b"use crate::device::Device;\npub struct Widget { pub n: u32 }\n\
          impl Widget { pub fn size(&self) -> u32 { self.n + crate::helper() } }\n\
          impl Device for Widget { fn read(&self) -> u32 { self.size() } }\n",
    );
    commit(repo, "initial");

    write(repo, "README.md", b"docs only\n");
    commit(repo, "docs only: no source changes");

    write(
        repo,
        "src/gadget.rs",
        b"use crate::device::Device;\npub struct Gadget;\n\
          impl Device for Gadget { fn read(&self) -> u32 { 7 } }\n\
          pub fn size() -> u32 { crate::helper() }\n",
    );
    write(
        repo,
        "src/lib.rs",
        b"pub mod device;\npub mod widget;\npub mod gadget;\nuse crate::widget::Widget;\n\
          macro_rules! twice { ($e:expr) => { $e; $e } }\n\
          pub fn entry(d: &dyn device::Device) -> u32 { twice!(helper()); let w = Widget { n: 1 }; d.read() + w.size() }\n\
          pub fn helper() -> u32 { 1 }\n",
    );
    commit(repo, "a new implementor and a new same-named fn elsewhere");

    write(
        repo,
        "src/widget.rs",
        b"use crate::device::Device;\npub struct Widget { pub n: u32 }\n\
          impl Widget { pub fn size(&self) -> u32 { self.n } }\n\
          impl Device for Widget { fn read(&self) -> u32 { self.size() + 1 } }\n",
    );
    commit(repo, "edit one file");

    remove(repo, "src/gadget.rs");
    write(
        repo,
        "src/lib.rs",
        b"pub mod device;\npub mod widget;\nuse crate::widget::Widget;\n\
          pub fn entry(d: &dyn device::Device) -> u32 { let w = Widget { n: 1 }; d.read() + w.size() }\n\
          pub fn helper() -> u32 { 2 }\n",
    );
    commit(repo, "delete a module, drop the macro");

    assert_modes_agree(repo);
}

/// Out-of-line `#[cfg(test)]` modules (test scope and roles), aux-helper test
/// modules, and a workspace member whose manifest changes package name, so
/// attribution changes for files whose blobs do not.
#[test]
fn test_scope_and_attribution_changes_agree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    init_repo(repo);
    write(
        repo,
        "Cargo.toml",
        b"[workspace]\nmembers = [\"crates/dep\"]\n\n[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo,
        "crates/dep/Cargo.toml",
        b"[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo,
        "crates/dep/src/lib.rs",
        b"pub fn dep_fn() -> u32 { 3 }\n",
    );
    write(
        repo,
        "src/lib.rs",
        b"pub fn run() -> u32 { dep::dep_fn() }\nmod checks;\n",
    );
    write(
        repo,
        "src/checks.rs",
        b"pub fn check() { let v: Option<u32> = None; v.unwrap(); }\n",
    );
    write(
        repo,
        "tests/it.rs",
        b"mod common;\n#[test]\nfn t() { common::setup(); }\n",
    );
    write(
        repo,
        "tests/common/mod.rs",
        b"pub fn setup() { crate::helper_in_entry(); }\n",
    );
    commit(repo, "initial");

    write(
        repo,
        "src/lib.rs",
        b"pub fn run() -> u32 { dep::dep_fn() }\n#[cfg(test)]\nmod checks;\n",
    );
    commit(repo, "gate the checks module behind cfg(test)");

    write(
        repo,
        "crates/dep/Cargo.toml",
        b"[package]\nname = \"dep-renamed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    commit(
        repo,
        "rename the dep package: attribution changes, blobs do not",
    );

    write(repo, "tests/it.rs", b"#[test]\nfn t() {}\n");
    commit(repo, "stop including the aux helper");

    remove(repo, "crates/dep");
    commit(repo, "remove the whole member crate");

    assert_modes_agree(repo);
}

/// Secrets in doc comments (redaction evidence), a non-UTF-8 source, a
/// branch merged back, and a file deleted on the branch.
#[test]
fn redaction_skipped_blobs_and_merges_agree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    init_repo(repo);
    write(repo, "Cargo.toml", MANIFEST.as_bytes());
    write(
        repo,
        "src/lib.rs",
        b"/// token: sk-abcdefghijklmnopqrstuvwxyz0123456789\npub fn secret() -> u32 { 1 }\npub mod other;\n",
    );
    write(
        repo,
        "src/other.rs",
        b"pub fn other() -> u32 { crate::secret() }\n",
    );
    write(repo, "src/bad.rs", b"pub fn bad() { \xff\xfe }\n");
    commit(repo, "initial");

    git(repo, &["checkout", "-q", "-b", "side"]);
    remove(repo, "src/other.rs");
    write(
        repo,
        "src/lib.rs",
        b"/// token: sk-abcdefghijklmnopqrstuvwxyz0123456789\npub fn secret() -> u32 { 2 }\n",
    );
    commit(repo, "side: delete other");

    git(repo, &["checkout", "-q", "main"]);
    write(
        repo,
        "src/third.rs",
        b"pub fn third() -> u32 { crate::secret() }\n",
    );
    write(repo, "src/bad.rs", b"pub fn bad() -> u32 { 4 }\n");
    commit(repo, "main: add third, fix bad");

    git(repo, &["merge", "-q", "--no-edit", "-X", "theirs", "side"]);
    commit(repo, "after merge");

    assert_modes_agree(repo);
}

/// Deterministic LCG for the random walk.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap_or(0) % bound
    }
}

/// File variants the random walk picks from: each path has a few contents
/// (or absence) that change definitions other files' calls bind to.
const VARIANTS: &[(&str, &[&str])] = &[
    (
        "src/lib.rs",
        &[
            "pub mod a;\npub mod b;\npub fn top() -> u32 { a::run() + b::run() }\n",
            "pub mod a;\npub mod b;\n#[cfg(test)]\nmod t;\npub fn top() -> u32 { a::run() }\npub fn run() -> u32 { 0 }\n",
            "pub mod a;\npub mod b;\npub trait T { fn go(&self) -> u32; }\npub fn top(x: &dyn T) -> u32 { x.go() + a::run() }\n",
        ],
    ),
    (
        "src/a.rs",
        &[
            "pub fn run() -> u32 { crate::b::run() + helper() }\nfn helper() -> u32 { 1 }\n",
            "pub struct S;\nimpl S { pub fn go(&self) -> u32 { self.len() } pub fn len(&self) -> u32 { 2 } }\npub fn run() -> u32 { S.go() }\n",
            "pub struct S;\nimpl crate::T for S { fn go(&self) -> u32 { 3 } }\npub fn run() -> u32 { 3 }\n",
        ],
    ),
    (
        "src/b.rs",
        &[
            "pub fn run() -> u32 { 5 }\n",
            "pub fn run() -> u32 { crate::a::run() }\npub fn helper() -> u32 { 9 }\n",
            "/// key: sk-zyxwvutsrqponmlkjihgfedcba9876543210\npub fn run() -> u32 { 6 }\n",
        ],
    ),
    (
        "src/t.rs",
        &["pub fn t() { let v: Option<u8> = None; v.unwrap(); }\n", ""],
    ),
    (
        "Cargo.toml",
        &[
            "[package]\nname = \"walk\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            "[package]\nname = \"walk-two\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ],
    ),
    ("README.md", &["one\n", "two\n"]),
];

#[test]
fn random_walk_histories_agree() {
    let mut rng = Rng(0x5eed_cafe);
    for walk in 0..3 {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        init_repo(repo);
        for (path, contents) in VARIANTS {
            write(repo, path, contents[0].as_bytes());
        }
        commit(repo, "initial");
        for step in 0..12 {
            for _ in 0..=rng.below(2) {
                let (path, contents) = VARIANTS[rng.below(VARIANTS.len())];
                let pick = rng.below(contents.len() + 1);
                match contents.get(pick) {
                    Some(text) if !text.is_empty() => write(repo, path, text.as_bytes()),
                    _ => remove(repo, path),
                }
            }
            commit(repo, &format!("walk {walk} step {step}"));
        }
        assert_modes_agree(repo);
    }
}

/// Issue #659: an import edge's scope follows the `#[cfg(test)]` gate on the
/// importer's out-of-line declaration, in a file the commit did not touch.
#[test]
fn import_scope_follows_a_gate_in_another_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path();
    init_repo(repo);
    write(repo, "src/lib.rs", b"pub mod api;\nmod checks;\n");
    write(repo, "src/api.rs", b"pub struct Store;\n");
    write(repo, "src/checks.rs", b"use crate::api::Store;\n");
    commit(repo, "ungated");
    write(
        repo,
        "src/lib.rs",
        b"pub mod api;\n#[cfg(test)]\nmod checks;\n",
    );
    commit(repo, "gate the importer");
    write(
        repo,
        "src/checks.rs",
        b"use crate::api::Store;\n#[cfg(test)]\nmod tests { use crate::api::Store; }\n",
    );
    write(repo, "src/lib.rs", b"pub mod api;\nmod checks;\n");
    commit(repo, "both scopes");
    assert_modes_agree(repo);
}
