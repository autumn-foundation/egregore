//! Tests for `eg query advisory-paths`: transitive `Cargo.lock` packages
//! joined with a local RustSec advisory database, walked back to the direct
//! dependencies that pull them in.
//!
//! The fixture workspace is scanned with the real extractor:
//!
//! - member `app` calls `ureq::get` (a referenced head) and declares `quiet`
//!   without naming it (an unreferenced head) and `tester` as a
//!   dev-dependency;
//! - `ureq → rustls → webpki 0.103.0` (affected) and `ureq → zeta → webpki`
//!   tie on length: the chain goes through `rustls`;
//! - `vuln` is locked twice: `quiet → vuln 1.0.0` (affected) and
//!   `ureq → vuln 2.0.0` (patched), so only the `quiet` path is a row;
//! - `zstd` is a direct dependency with an advisory: `query advisories`'
//!   row, never this lane's;
//! - `old 0.1.0` (affected) is reached through the dev-dependency `tester`
//!   (unreferenced) and through `ureq` (referenced): the strongest head wins.

#![allow(missing_docs, clippy::doc_markdown)]

use std::fmt::Write as _;
use std::path::Path;

use assert_cmd::Command;

const APP_LIB: &str = r#"pub fn fetch() -> u8 {
    ureq::get("x");
    0
}
"#;

fn advisory(id: &str, package: &str, extra: &str, versions: &str) -> String {
    format!(
        "```toml\n[advisory]\nid = \"{id}\"\npackage = \"{package}\"\ndate = \"2026-10-16\"\n{extra}\n[versions]\n{versions}\n```\n\n# {id} title\n\nBody.\n"
    )
}

fn write(root: &Path, path: &str, body: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, body).unwrap();
}

const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

fn lock(packages: &[(&str, &str, bool, &[&str])]) -> String {
    let mut text = String::from("version = 3\n");
    for (name, version, registry, deps) in packages {
        let _ = write!(
            text,
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"
        );
        if *registry {
            let _ = writeln!(text, "source = \"{REGISTRY}\"");
        }
        if !deps.is_empty() {
            let list: Vec<String> = deps.iter().map(|d| format!("\"{d}\"")).collect();
            let _ = writeln!(text, "dependencies = [{}]", list.join(", "));
        }
    }
    text
}

fn lock_packages(ureq_version: &str) -> String {
    let ureq_entry = format!("ureq {ureq_version}");
    lock(&[
        (
            "app",
            "0.1.0",
            false,
            &["quiet", "tester", &ureq_entry, "zstd"],
        ),
        (
            "ureq",
            ureq_version,
            true,
            &["old", "rustls", "vuln 2.0.0", "zeta"],
        ),
        ("quiet", "1.0.0", true, &["vuln 1.0.0"]),
        ("tester", "1.0.0", true, &["old"]),
        ("old", "0.1.0", true, &[]),
        ("rustls", "0.23.0", true, &["webpki"]),
        ("zeta", "1.0.0", true, &["webpki"]),
        ("webpki", "0.103.0", true, &[]),
        ("vuln", "1.0.0", true, &[]),
        ("vuln", "2.0.0", true, &[]),
        ("zstd", "0.13.3", true, &[]),
    ])
}

fn fixture() -> (tempfile::TempDir, tempfile::TempDir) {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nureq = \"2\"\nquiet = \"1\"\nzstd = \"0.13\"\n\n[dev-dependencies]\ntester = \"1\"\n",
    );
    write(root, "src/lib.rs", APP_LIB);
    write(root, "Cargo.lock", &lock_packages("2.0.0"));

    let db = tempfile::tempdir().expect("tempdir");
    let d = db.path();
    write(
        d,
        "crates/webpki/RUSTSEC-2026-0001.md",
        &advisory(
            "RUSTSEC-2026-0001",
            "webpki",
            "",
            "patched = [\">= 0.103.10\"]",
        ),
    );
    write(
        d,
        "crates/vuln/RUSTSEC-2026-0002.md",
        &advisory("RUSTSEC-2026-0002", "vuln", "", "patched = [\">= 2.0.0\"]"),
    );
    write(
        d,
        "crates/old/RUSTSEC-2026-0003.md",
        &advisory(
            "RUSTSEC-2026-0003",
            "old",
            "informational = \"unmaintained\"",
            "patched = []",
        ),
    );
    write(
        d,
        "crates/zstd/RUSTSEC-2026-0004.md",
        &advisory("RUSTSEC-2026-0004", "zstd", "", "patched = [\">= 0.13.4\"]"),
    );
    (repo, db)
}

fn scan_to(root: &Path, out: &Path) {
    Command::cargo_bin("eg")
        .unwrap()
        .args(["scan"])
        .arg(root)
        .arg("--out")
        .arg(out)
        .assert()
        .success();
}

fn run(graph: &Path, lockfile: &Path, db: &Path, extra: &[&str]) -> (bool, String, String) {
    let output = Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "advisory-paths", "--graph"])
        .arg(graph)
        .arg("--lockfile")
        .arg(lockfile)
        .arg("--advisory-db")
        .arg(db)
        .args(extra)
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn json(stdout: &str) -> serde_json::Value {
    serde_json::from_str(stdout).expect("json")
}

/// `(exposure, advisory, package version, [root -> chain…  head_exposure])`
fn rows(value: &serde_json::Value) -> Vec<String> {
    value["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let heads: Vec<String> = f["heads"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| {
                    let chain: Vec<String> = h["chain"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| p["name"].as_str().unwrap().to_owned())
                        .collect();
                    format!(
                        "{}>{} {}",
                        h["root"]["name"].as_str().unwrap(),
                        chain.join(">"),
                        h["head_exposure"].as_str().unwrap()
                    )
                })
                .collect();
            format!(
                "{} {} {} {} [{}]",
                f["exposure"].as_str().unwrap(),
                f["advisory_id"].as_str().unwrap(),
                f["package"].as_str().unwrap(),
                f["version"].as_str().unwrap(),
                heads.join("; ")
            )
        })
        .collect()
}

fn codes(value: &serde_json::Value) -> Vec<String> {
    value["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn transitive_advisories_are_walked_back_to_the_heads_that_pull_them_in() {
    let (repo, db) = fixture();
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    scan_to(repo.path(), &graph);
    let (ok, stdout, stderr) = run(&graph, &repo.path().join("Cargo.lock"), db.path(), &[]);
    assert!(ok, "{stderr}");
    let value = json(&stdout);
    assert_eq!(
        rows(&value),
        [
            "via_referenced_dependency RUSTSEC-2026-0001 webpki 0.103.0 [app>ureq>rustls>webpki crate_referenced]",
            "via_referenced_dependency RUSTSEC-2026-0003 old 0.1.0 [app>tester>old no_reference_seen; app>ureq>old crate_referenced]",
            "via_unreferenced_dependency RUSTSEC-2026-0002 vuln 1.0.0 [app>quiet>vuln no_reference_seen]",
        ]
    );
    let webpki = &value["findings"][0];
    assert_eq!(webpki["hops"], 2);
    let head = &webpki["heads"][0];
    assert_eq!(head["crate_reference_count"], 1);
    assert_eq!(head["sites"][0]["repo_relative_path"], "src/lib.rs");
    assert_eq!(head["declaration"]["dependency_kind"], "normal");
    assert_eq!(
        value["findings"][1]["heads"][0]["declaration"]["dependency_kind"],
        "dev"
    );
    assert_eq!(value["findings"][1]["hops"], 1);
    assert_eq!(value["summary"]["lock_packages"], 11);
    assert_eq!(value["summary"]["roots"], 1);
    // rustls, zeta, webpki, vuln x2, old: never the heads or zstd.
    assert_eq!(value["summary"]["transitive_checked"], 6);
    assert_eq!(
        value["summary"]["by_exposure"]["via_referenced_dependency"],
        2
    );
    assert!(codes(&value).is_empty(), "{:?}", codes(&value));
    assert!(
        !stdout.contains(&*db.path().to_string_lossy()),
        "host paths are never echoed"
    );
}

#[test]
fn output_is_byte_identical_and_independent_of_lockfile_order() {
    let (repo, db) = fixture();
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    scan_to(repo.path(), &graph);
    let lockfile = repo.path().join("Cargo.lock");
    let first = run(&graph, &lockfile, db.path(), &[]);
    let second = run(&graph, &lockfile, db.path(), &[]);
    assert_eq!(first, second);

    // Reverse the [[package]] tables: same answer.
    let text = std::fs::read_to_string(&lockfile).unwrap();
    let mut blocks: Vec<&str> = text.split("\n[[package]]").collect();
    let header = blocks.remove(0);
    blocks.reverse();
    let mut reversed = header.to_owned();
    for block in blocks {
        reversed.push_str("\n[[package]]");
        reversed.push_str(block.trim_end());
        reversed.push('\n');
    }
    let other = repo.path().join("reversed.lock");
    std::fs::write(&other, reversed).unwrap();
    assert_eq!(run(&graph, &other, db.path(), &[]), first);

    let (ok, text_a, _) = run(&graph, &lockfile, db.path(), &["--format", "text"]);
    assert!(ok);
    assert!(
        text_a.contains("via app 0.1.0 -> ureq 2.0.0 -> rustls 0.23.0 -> webpki 0.103.0"),
        "{text_a}"
    );
    assert_eq!(
        run(&graph, &lockfile, db.path(), &["--format", "text"]).1,
        text_a
    );
}

#[test]
fn name_filter_and_typed_absence() {
    let (repo, db) = fixture();
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    scan_to(repo.path(), &graph);
    let lockfile = repo.path().join("Cargo.lock");

    let (ok, stdout, _) = run(&graph, &lockfile, db.path(), &["--name", "vuln"]);
    assert!(ok);
    let value = json(&stdout);
    assert_eq!(rows(&value).len(), 1);
    assert_eq!(value["summary"]["transitive_checked"], 2);

    // A direct dependency is never a transitive match.
    let (ok, stdout, _) = run(&graph, &lockfile, db.path(), &["--name", "zstd"]);
    assert!(ok);
    let value = json(&stdout);
    assert!(rows(&value).is_empty());
    assert_eq!(codes(&value), ["no_match_for_name"]);

    // A patched-only package: clean answer with a typed diagnostic.
    let (ok, stdout, _) = run(&graph, &lockfile, db.path(), &["--name", "zeta"]);
    assert!(ok);
    assert_eq!(codes(&json(&stdout)), ["no_affected_transitive_packages"]);
}

#[test]
fn stale_or_foreign_lockfiles_are_disclosed() {
    let (repo, db) = fixture();
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    scan_to(repo.path(), &graph);

    // The graph locked ureq 2.0.0; this lockfile says 2.1.0.
    let drifted = repo.path().join("drifted.lock");
    std::fs::write(&drifted, lock_packages("2.1.0")).unwrap();
    let (ok, stdout, _) = run(&graph, &drifted, db.path(), &[]);
    assert!(ok);
    let value = json(&stdout);
    let drift: Vec<&serde_json::Value> = value["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "lockfile_version_drift")
        .collect();
    assert_eq!(drift.len(), 1, "{stdout}");
    assert_eq!(drift[0]["detail"], "ureq: graph 2.0.0, lockfile 2.1.0");
    assert!(drift[0]["record_id"].as_str().is_some());

    // A lockfile for another workspace: every head is undeclared.
    let foreign = repo.path().join("foreign.lock");
    std::fs::write(
        &foreign,
        lock(&[
            ("other", "0.1.0", false, &["quiet"]),
            ("quiet", "1.0.0", true, &["vuln"]),
            ("vuln", "1.0.0", true, &[]),
        ]),
    )
    .unwrap();
    let (ok, stdout, _) = run(&graph, &foreign, db.path(), &[]);
    assert!(ok);
    let value = json(&stdout);
    assert_eq!(
        rows(&value),
        ["via_undeclared_dependency RUSTSEC-2026-0002 vuln 1.0.0 [other>quiet>vuln undeclared]"]
    );
    assert_eq!(codes(&value), ["lockfile_roots_not_in_graph"]);
}

#[test]
fn unreadable_inputs_fail_with_stable_codes() {
    let (repo, db) = fixture();
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    scan_to(repo.path(), &graph);

    let (ok, _, stderr) = run(&graph, &repo.path().join("missing.lock"), db.path(), &[]);
    assert!(!ok);
    assert!(stderr.contains("lockfile_unreadable"), "{stderr}");

    let (ok, _, stderr) = run(&graph, repo.path(), db.path(), &[]);
    assert!(!ok, "a directory is not a lockfile");
    assert!(stderr.contains("lockfile_unreadable"), "{stderr}");

    let junk = repo.path().join("junk.lock");
    std::fs::write(&junk, "version = 3\n").unwrap();
    let (ok, _, stderr) = run(&graph, &junk, db.path(), &[]);
    assert!(!ok);
    assert!(stderr.contains("lockfile_unrecognized"), "{stderr}");

    let (ok, _, stderr) = run(
        &graph,
        &repo.path().join("Cargo.lock"),
        &repo.path().join("no-db"),
        &[],
    );
    assert!(!ok);
    assert!(stderr.contains("advisory_db_unreadable"), "{stderr}");
}

#[test]
fn two_versions_of_one_head_match_their_own_declarations() {
    // `foo_old` locks foo 1.0.0 and `foo_new` foo 2.0.0; only `foo_new` is
    // called. An advisory reached only through foo 1.0.0 must not borrow
    // `foo_new`'s sites, and agreeing versions are never drift.
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nfoo_old = { package = \"foo\", version = \"1\" }\nfoo_new = { package = \"foo\", version = \"2\" }\n",
    );
    write(
        root,
        "src/lib.rs",
        "pub fn go() {\n    foo_new::run();\n}\n",
    );
    write(
        root,
        "Cargo.lock",
        &lock(&[
            ("app", "0.1.0", false, &["foo 1.0.0", "foo 2.0.0"]),
            ("foo", "1.0.0", true, &["bad"]),
            ("foo", "2.0.0", true, &[]),
            ("bad", "1.0.0", true, &[]),
        ]),
    );
    let db = tempfile::tempdir().unwrap();
    write(
        db.path(),
        "crates/bad/RUSTSEC-2026-0009.md",
        &advisory("RUSTSEC-2026-0009", "bad", "", "patched = [\">= 2.0.0\"]"),
    );
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    scan_to(root, &graph);
    let (ok, stdout, stderr) = run(&graph, &root.join("Cargo.lock"), db.path(), &[]);
    assert!(ok, "{stderr}");
    let value = json(&stdout);
    assert_eq!(
        rows(&value),
        ["via_unreferenced_dependency RUSTSEC-2026-0009 bad 1.0.0 [app>foo>bad no_reference_seen]"]
    );
    assert_eq!(
        value["findings"][0]["heads"][0]["declaration"]["declared_as"],
        "foo_old"
    );
    assert!(codes(&value).is_empty(), "{:?}", codes(&value));
}

#[test]
fn text_cites_each_declarations_own_sites() {
    // A head declared as both a normal and a build dependency: the build
    // declaration owns build.rs, the normal one src/. Text must cite both.
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nureq = \"2\"\n\n[build-dependencies]\nureq = \"2\"\n",
    );
    write(root, "src/lib.rs", APP_LIB);
    write(root, "build.rs", "fn main() {\n    ureq::post(\"y\");\n}\n");
    write(
        root,
        "Cargo.lock",
        &lock(&[
            ("app", "0.1.0", false, &["ureq"]),
            ("ureq", "2.0.0", true, &["bad"]),
            ("bad", "1.0.0", true, &[]),
        ]),
    );
    let db = tempfile::tempdir().unwrap();
    write(
        db.path(),
        "crates/bad/RUSTSEC-2026-0009.md",
        &advisory("RUSTSEC-2026-0009", "bad", "", "patched = [\">= 2.0.0\"]"),
    );
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    scan_to(root, &graph);
    let (ok, stdout, stderr) = run(
        &graph,
        &root.join("Cargo.lock"),
        db.path(),
        &["--format", "text"],
    );
    assert!(ok, "{stderr}");
    assert!(stdout.contains("build.rs:2 ureq::post"), "{stdout}");
    assert!(stdout.contains("src/lib.rs:2 ureq::get"), "{stdout}");
}

/// Two packages may share a name and version when their sources differ. Cargo
/// then writes the source into the dependency entry, without the `#<commit>`
/// the package's own git `source` carries, and writes no source at all for a
/// path package. Lock shapes as `cargo generate-lockfile` 1.97 emits them.
#[test]
fn same_version_twins_from_git_and_path_sources_resolve() {
    let (repo, db) = fixture();
    let root = repo.path();
    let out = tempfile::tempdir().expect("tempdir");
    let graph = out.path().join("g.jsonl");
    let lockfile = out.path().join("Cargo.lock");
    let package = |name: &str, version: &str, source: &str, deps: &str| {
        format!(
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{source}dependencies = [{deps}]\n"
        )
    };
    let registry = format!("source = \"{REGISTRY}\"\n");
    let fork = "source = \"git+https://example.com/fork?branch=fix#1d0402526d1de9e5ed9a5c7503bd0d53415a299f\"\n";
    let upstream =
        "source = \"git+https://example.com/ureq#2870bc791663a24a0d638dfa7c26148b50d5cbf0\"\n";
    // `app` uses a fork of ureq that pulls in the affected webpki; `tester`
    // uses upstream ureq at the same version, which does not. `quiet` is a
    // path package with a registry twin.
    let text = format!(
        "version = 4\n{}{}{}{}{}{}{}",
        package(
            "app",
            "0.1.0",
            "",
            "\"quiet 1.0.0\", \"tester\", \"ureq 2.0.0 (git+https://example.com/fork?branch=fix)\""
        ),
        package("quiet", "1.0.0", "", ""),
        package("quiet", "1.0.0", &registry, ""),
        package(
            "tester",
            "1.0.0",
            &registry,
            &format!("\"quiet 1.0.0 ({REGISTRY})\", \"ureq 2.0.0 (git+https://example.com/ureq)\"")
        ),
        package("ureq", "2.0.0", fork, "\"webpki\""),
        package("ureq", "2.0.0", upstream, ""),
        package("webpki", "0.103.0", &registry, ""),
    );
    std::fs::write(&lockfile, text).expect("write");
    scan_to(root, &graph);

    let (ok, stdout, stderr) = run(&graph, &lockfile, db.path(), &[]);
    assert!(ok, "{stderr}");
    let value = json(&stdout);
    assert_eq!(codes(&value), Vec::<String>::new(), "{stdout}");
    let findings = value["findings"].as_array().expect("findings");
    assert_eq!(findings.len(), 1, "{stdout}");
    assert_eq!(findings[0]["package"], "webpki");
    let heads = findings[0]["heads"].as_array().expect("heads");
    assert_eq!(heads.len(), 1, "only the fork reaches webpki: {stdout}");
    assert_eq!(heads[0]["chain"][0]["name"], "ureq");
    assert_eq!(heads[0]["head_exposure"], "crate_referenced");
}
