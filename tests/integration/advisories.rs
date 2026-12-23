//! Tests for `eg query advisories`: locked dependency versions joined with a
//! local RustSec advisory database and ranked by how close the code comes to
//! the affected functions.
//!
//! The fixture workspace is scanned with the real extractor:
//!
//! - member `app` calls `zstd`'s affected `Decoder::with_context` through a
//!   group import alias (`affected_function_called`), imports the affected
//!   `ring::aead::Key` type and only calls a method on a value
//!   (`affected_path_imported`), and calls `serde_json::to_string`, whose
//!   advisory names no function (`crate_referenced`);
//! - member `app` declares `quiet` and never names it (`no_reference_seen`);
//! - member `app` locks `fixed` at a patched version (no row);
//! - member `lib2` declares `ring` but never imports it: the sibling's import
//!   must not expose it (`no_reference_seen`);
//! - the database holds one withdrawn advisory and one malformed file.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        ADVISORIES_DISCLAIMER, AdvisoryCatalog, AdvisoryReport, RepositoryIndex, advisory_exposure,
    },
};
use assert_cmd::Command;

const APP_LIB: &str = r"use zstd::stream::raw::{Decoder as Dec, Encoder};
use ring::aead::Key;

pub fn decode(b: &[u8]) -> usize {
    let d = Dec::with_context(b);
    d.len()
}

pub fn seal(k: &Key) -> usize {
    k.open()
}

pub fn encode(x: u8) -> String {
    serde_json::to_string(&x).unwrap_or_default()
}
";

const LIB2_LIB: &str = "pub fn nothing() {}\n";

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

fn lock_entry(name: &str, version: &str) -> String {
    format!(
        "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
    )
}

fn fixture() -> (tempfile::TempDir, tempfile::TempDir) {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\", \"lib2\"]\nresolver = \"2\"\n",
    );
    write(
        root,
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nzstd = \"0.13\"\nring = \"0.17\"\nserde_json = \"1\"\nquiet = \"1\"\nfixed = \"2\"\n",
    );
    write(
        root,
        "lib2/Cargo.toml",
        "[package]\nname = \"lib2\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nring = \"0.17\"\n",
    );
    write(root, "app/src/lib.rs", APP_LIB);
    write(root, "lib2/src/lib.rs", LIB2_LIB);
    let mut lock = String::from(
        "version = 3\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"fixed\", \"quiet\", \"ring\", \"serde_json\", \"zstd\"]\n\n[[package]]\nname = \"lib2\"\nversion = \"0.1.0\"\ndependencies = [\"ring\"]\n",
    );
    for (name, version) in [
        ("fixed", "2.5.0"),
        ("quiet", "1.0.0"),
        ("ring", "0.17.3"),
        ("serde_json", "1.0.149"),
        ("zstd", "0.13.3"),
    ] {
        lock.push_str(&lock_entry(name, version));
    }
    write(root, "Cargo.lock", &lock);

    let db = tempfile::tempdir().expect("tempdir");
    let d = db.path();
    write(
        d,
        "crates/zstd/RUSTSEC-2026-0391.md",
        &advisory(
            "RUSTSEC-2026-0391",
            "zstd",
            "aliases = [\"CVE-2026-0001\"]\n[affected.functions]\n\"zstd::stream::raw::Decoder::with_context\" = [\">= 0.13.2, < 0.13.4\"]",
            "patched = [\">= 0.13.4\"]",
        ),
    );
    write(
        d,
        "crates/ring/RUSTSEC-2026-0100.md",
        &advisory(
            "RUSTSEC-2026-0100",
            "ring",
            "[affected.functions]\n\"ring::aead::Key::open\" = []",
            "patched = [\">= 0.17.5\"]",
        ),
    );
    write(
        d,
        "crates/serde_json/RUSTSEC-2026-0650.md",
        &advisory(
            "RUSTSEC-2026-0650",
            "serde_json",
            "",
            "patched = [\">= 1.0.157\"]\nunaffected = [\"< 1.0.29\"]",
        ),
    );
    write(
        d,
        "crates/quiet/RUSTSEC-2026-0200.md",
        &advisory(
            "RUSTSEC-2026-0200",
            "quiet",
            "informational = \"unmaintained\"",
            "patched = []",
        ),
    );
    write(
        d,
        "crates/quiet/RUSTSEC-2026-0201.md",
        &advisory(
            "RUSTSEC-2026-0201",
            "quiet",
            "withdrawn = \"2026-11-01\"",
            "patched = []",
        ),
    );
    write(
        d,
        "crates/fixed/RUSTSEC-2026-0300.md",
        &advisory("RUSTSEC-2026-0300", "fixed", "", "patched = [\">= 2.1.0\"]"),
    );
    write(d, "crates/fixed/broken.md", "no front matter here\n");
    // An advisory for a crate nobody declares is never read.
    write(d, "crates/unused/broken.md", "no front matter here\n");
    (repo, db)
}

fn scan(root: &Path) -> Vec<GraphRecord> {
    aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-17T00:00:00Z",
        Some("advisory-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn catalog_from(db: &Path) -> AdvisoryCatalog {
    let mut catalog = AdvisoryCatalog::new();
    let mut crates: Vec<_> = std::fs::read_dir(db.join("crates"))
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    crates.sort_by_key(std::fs::DirEntry::file_name);
    for dir in crates {
        let name = dir.file_name().into_string().unwrap();
        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        files.sort_by_key(std::fs::DirEntry::file_name);
        for file in files {
            let file_name = file.file_name().into_string().unwrap();
            let text = std::fs::read_to_string(file.path()).unwrap();
            catalog.add_file(&name, &format!("crates/{name}/{file_name}"), &text);
        }
    }
    catalog
}

fn summary(report: &AdvisoryReport<'_>) -> Vec<(String, String, String, &'static str)> {
    report
        .findings
        .iter()
        .map(|f| {
            (
                f.advisory.id.clone(),
                f.declaration.name.to_owned(),
                f.declaration.declaring_package.to_owned(),
                f.exposure.as_str(),
            )
        })
        .collect()
}

#[test]
fn ranks_findings_by_exposure_and_scopes_to_the_declaring_package() {
    let (repo, db) = fixture();
    let records = scan(repo.path());
    let index = RepositoryIndex::build(&records);
    let catalog = catalog_from(db.path());
    let report = advisory_exposure(&records, &index, &catalog, None, None);

    let rows = summary(&report);
    let expect = |id: &str, name: &str, pkg: &str, exposure: &'static str| {
        (id.to_owned(), name.to_owned(), pkg.to_owned(), exposure)
    };
    assert_eq!(
        rows,
        [
            expect(
                "RUSTSEC-2026-0391",
                "zstd",
                "app",
                "affected_function_called"
            ),
            expect("RUSTSEC-2026-0100", "ring", "app", "affected_path_imported"),
            expect("RUSTSEC-2026-0650", "serde_json", "app", "crate_referenced"),
            expect("RUSTSEC-2026-0100", "ring", "lib2", "no_reference_seen"),
            expect("RUSTSEC-2026-0200", "quiet", "app", "no_reference_seen"),
        ],
        "{report:#?}"
    );

    let zstd = &report.findings[0];
    assert_eq!(zstd.resolved_version, "0.13.3");
    assert_eq!(
        zstd.affected_functions,
        ["zstd::stream::raw::Decoder::with_context"]
    );
    assert_eq!(zstd.advisory.aliases, ["CVE-2026-0001"]);
    assert_eq!(
        zstd.advisory.title.as_deref(),
        Some("RUSTSEC-2026-0391 title")
    );
    assert_eq!(zstd.sites.len(), 1);
    let call = &zstd.sites[0];
    assert_eq!(call.site_kind, "call");
    assert_eq!(call.repo_relative_path, "app/src/lib.rs");
    assert_eq!(call.line, Some(5));
    assert_eq!(call.written, "Dec::with_context");
    assert_eq!(
        call.resolved.as_deref(),
        Some("zstd::stream::raw::Decoder::with_context"),
        "the group alias resolves to the advisory's path"
    );

    let ring = &report.findings[1];
    assert_eq!(ring.sites.len(), 1);
    assert_eq!(ring.sites[0].site_kind, "import");
    assert_eq!(ring.sites[0].written, "ring::aead::Key");

    let serde = &report.findings[2];
    assert!(serde.affected_functions.is_empty());
    assert_eq!(serde.crate_reference_count, 1);
    assert_eq!(serde.sites[0].written, "serde_json::to_string");

    let ring_lib2 = &report.findings[3];
    assert_eq!(ring_lib2.crate_reference_count, 0);
    assert!(ring_lib2.sites.is_empty());

    assert_eq!(report.declarations_checked, 6);
    assert_eq!(report.crates_checked, 5);
    assert_eq!(report.withdrawn_ignored, 1);
    let codes: Vec<(&str, Option<&str>)> = report
        .diagnostics
        .iter()
        .map(|d| (d.code, d.detail.as_deref()))
        .collect();
    assert!(
        codes.contains(&(
            "skipped_advisory",
            Some("crates/fixed/broken.md: missing_front_matter")
        )),
        "{codes:?}"
    );
}

#[test]
fn answer_is_independent_of_record_order() {
    let (repo, db) = fixture();
    let records = scan(repo.path());
    let mut reversed = records.clone();
    reversed.reverse();
    let catalog = catalog_from(db.path());
    let forward_index = RepositoryIndex::build(&records);
    let reverse_index = RepositoryIndex::build(&reversed);
    let forward = advisory_exposure(&records, &forward_index, &catalog, None, None);
    let backward = advisory_exposure(&reversed, &reverse_index, &catalog, None, None);
    assert_eq!(summary(&forward), summary(&backward));
}

#[test]
fn name_filter_and_clean_answers_carry_typed_diagnostics() {
    let (repo, db) = fixture();
    let records = scan(repo.path());
    let index = RepositoryIndex::build(&records);
    let catalog = catalog_from(db.path());

    let only = advisory_exposure(&records, &index, &catalog, None, Some("zstd"));
    assert_eq!(summary(&only).len(), 1);

    let miss = advisory_exposure(&records, &index, &catalog, None, Some("nope"));
    assert!(miss.findings.is_empty());
    assert_eq!(miss.diagnostics[0].code, "no_match_for_name");

    let clean = advisory_exposure(&records, &index, &catalog, None, Some("fixed"));
    assert!(clean.findings.is_empty(), "a patched lock is not affected");
    assert_eq!(clean.diagnostics[0].code, "no_affected_dependencies");

    let empty_catalog = AdvisoryCatalog::new();
    let none = advisory_exposure(&records, &index, &empty_catalog, None, None);
    assert!(none.findings.is_empty());
    assert_eq!(none.diagnostics[0].code, "no_affected_dependencies");
}

fn eg_scan(root: &Path, graph: &Path) {
    Command::cargo_bin("eg")
        .unwrap()
        .args(["scan"])
        .arg(root)
        .arg("--out")
        .arg(graph)
        .assert()
        .success();
}

fn eg_advisories(graph: &Path, db: &Path, extra: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "advisories", "--graph"])
        .arg(graph)
        .arg("--advisory-db")
        .arg(db)
        .args(extra)
        .assert()
}

#[test]
fn cli_json_is_byte_identical_and_never_echoes_the_database_path() {
    let (repo, db) = fixture();
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    eg_scan(repo.path(), &graph);

    let first = eg_advisories(&graph, db.path(), &[])
        .success()
        .get_output()
        .stdout
        .clone();
    let second = eg_advisories(&graph, db.path(), &[])
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(first, second, "byte-identical across runs");

    let json: serde_json::Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["query"], "advisories");
    assert_eq!(json["disclaimer"], ADVISORIES_DISCLAIMER);
    assert_eq!(json["summary"]["findings"], 5);
    assert_eq!(
        json["summary"]["by_exposure"]["affected_function_called"],
        1
    );
    assert_eq!(json["summary"]["by_exposure"]["no_reference_seen"], 2);
    assert!(
        json.get("advisory_db_revision").is_none(),
        "a database that is not a git checkout reports no revision"
    );
    assert_eq!(json["findings"][0]["crate"], "zstd");
    assert_eq!(json["findings"][0]["patched"][0], ">=0.13.4");
    let text = String::from_utf8(first).unwrap();
    let db_path = db.path().to_string_lossy();
    assert!(!text.contains(db_path.as_ref()), "host path leaked");

    let text_out = eg_advisories(&graph, db.path(), &["--format", "text"])
        .success()
        .get_output()
        .stdout
        .clone();
    let text_out = String::from_utf8(text_out).unwrap();
    assert!(
        text_out.starts_with("5 advisory finding(s) across 6 declaration(s)"),
        "{text_out}"
    );
    assert!(
        text_out.contains("affected_function_called RUSTSEC-2026-0391 [vulnerability] zstd 0.13.3")
    );
    assert!(text_out.contains("  call app/src/lib.rs:5 Dec::with_context"));
    assert!(text_out.contains("  affected: zstd::stream::raw::Decoder::with_context"));
}

#[test]
fn cli_rejects_a_directory_that_is_not_an_advisory_database() {
    let (repo, _db) = fixture();
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    eg_scan(repo.path(), &graph);
    let not_db = tempfile::tempdir().unwrap();
    let assert = eg_advisories(&graph, not_db.path(), &[]).failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("advisory_db_unrecognized"), "{stderr}");

    let missing = not_db.path().join("absent");
    let assert = eg_advisories(&graph, &missing, &[]).failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("advisory_db_unreadable"), "{stderr}");
}

#[test]
fn cli_skips_symlinked_advisory_files() {
    #[cfg(unix)]
    {
        let (repo, db) = fixture();
        let out = tempfile::tempdir().unwrap();
        let graph = out.path().join("graph.jsonl");
        eg_scan(repo.path(), &graph);
        let target = out.path().join("outside.md");
        std::fs::write(&target, "outside").unwrap();
        std::os::unix::fs::symlink(&target, db.path().join("crates/zstd/link.md")).unwrap();
        let stdout = eg_advisories(&graph, db.path(), &["--name", "zstd"])
            .success()
            .get_output()
            .stdout
            .clone();
        let json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        let diagnostics = json["diagnostics"].as_array().unwrap();
        assert!(
            diagnostics.iter().any(|d| d["code"] == "skipped_advisory"
                && d["detail"] == "crates/zstd/link.md: not_regular_file"),
            "{diagnostics:?}"
        );
    }
}

#[test]
fn a_nested_member_never_exposes_the_root_package() {
    // A root package with a nested member: the root's directory encloses the
    // member, but the member's call belongs to the member's declaration only.
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"rootpkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\nmembers = [\"inner\"]\n\n[dependencies]\nzstd = \"0.13\"\n",
    );
    write(root, "src/lib.rs", "pub fn nothing() {}\n");
    write(
        root,
        "inner/Cargo.toml",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nzstd = \"0.13\"\n",
    );
    write(root, "inner/src/lib.rs", APP_LIB);
    let mut lock = String::from(
        "version = 3\n\n[[package]]\nname = \"inner\"\nversion = \"0.1.0\"\ndependencies = [\"zstd\"]\n\n[[package]]\nname = \"rootpkg\"\nversion = \"0.1.0\"\ndependencies = [\"zstd\"]\n",
    );
    lock.push_str(&lock_entry("zstd", "0.13.3"));
    write(root, "Cargo.lock", &lock);

    let (_repo, db) = fixture();
    let records = scan(root);
    let index = RepositoryIndex::build(&records);
    let catalog = catalog_from(db.path());
    let report = advisory_exposure(&records, &index, &catalog, None, Some("zstd"));
    let expect = |pkg: &str, exposure: &'static str| {
        (
            "RUSTSEC-2026-0391".to_owned(),
            "zstd".to_owned(),
            pkg.to_owned(),
            exposure,
        )
    };
    assert_eq!(
        summary(&report),
        [
            expect("inner", "affected_function_called"),
            expect("rootpkg", "no_reference_seen"),
        ],
        "{report:#?}"
    );
}

/// Issue #681: how a crate groups its `use` declarations never changes how
/// exposed it is.
#[test]
fn nested_import_groups_rank_as_high_as_flat_ones() {
    let exposure = |lib: &str| {
        let (repo, db) = fixture();
        write(repo.path(), "app/src/lib.rs", lib);
        let records = scan(repo.path());
        let index = RepositoryIndex::build(&records);
        let catalog = catalog_from(db.path());
        let report = advisory_exposure(&records, &index, &catalog, None, Some("zstd"));
        summary(&report)
            .into_iter()
            .find(|(id, _, pkg, _)| id == "RUSTSEC-2026-0391" && pkg == "app")
            .map(|(_, _, _, exposure)| exposure)
    };
    assert_eq!(
        exposure(
            "use zstd::{stream::{raw::{Decoder, Encoder}}};\npub fn f() { let _ = Decoder::with_context(1); }\n"
        ),
        Some("affected_function_called")
    );
    assert_eq!(
        exposure(
            "use zstd::stream::{raw::{self, Encoder}};\npub fn f() { let _ = raw::Decoder::with_context(1); }\n"
        ),
        Some("affected_function_called")
    );
    assert_eq!(
        exposure("use zstd::{stream::{raw::{Decoder}}};\npub fn f() {}\n"),
        Some("affected_path_imported")
    );
}

#[test]
fn a_build_script_call_never_exposes_the_normal_dependency() {
    // The normal dependency is locked at the affected version, the build
    // dependency at the patched one; only `build.rs` calls the function.
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nzstd = \"=0.13.3\"\n\n[build-dependencies]\nzstd = \"=0.13.4\"\n",
    );
    write(root, "src/lib.rs", "pub fn nothing() {}\n");
    write(
        root,
        "build.rs",
        "use zstd::stream::raw::Decoder;\n\nfn main() {\n    let _ = Decoder::with_context(&[]);\n}\n",
    );
    let mut lock = String::from(
        "version = 3\n\n[[package]]\nname = \"pkg\"\nversion = \"0.1.0\"\ndependencies = [\"zstd 0.13.3\", \"zstd 0.13.4\"]\n",
    );
    lock.push_str(&lock_entry("zstd", "0.13.3"));
    lock.push_str(&lock_entry("zstd", "0.13.4"));
    write(root, "Cargo.lock", &lock);

    let (_repo, db) = fixture();
    let records = scan(root);
    let index = RepositoryIndex::build(&records);
    let catalog = catalog_from(db.path());
    let report = advisory_exposure(&records, &index, &catalog, None, Some("zstd"));
    assert_eq!(report.declarations_checked, 2, "{report:#?}");
    assert_eq!(
        summary(&report),
        [(
            "RUSTSEC-2026-0391".to_owned(),
            "zstd".to_owned(),
            "pkg".to_owned(),
            "no_reference_seen"
        )],
        "the patched build dependency's call must not expose the normal one: {report:#?}"
    );
    assert_eq!(report.findings[0].declaration.dependency_kind, "normal");
}

#[test]
fn cli_reports_an_advisory_directory_it_cannot_enumerate() {
    let (repo, db) = fixture();
    let out = tempfile::tempdir().unwrap();
    let graph = out.path().join("graph.jsonl");
    eg_scan(repo.path(), &graph);
    // A crate entry that exists but is not a readable directory is a
    // coverage hole, never "no advisories".
    let zstd = db.path().join("crates/zstd");
    std::fs::remove_dir_all(&zstd).unwrap();
    std::fs::write(&zstd, "not a directory").unwrap();
    let stdout = eg_advisories(&graph, db.path(), &["--name", "zstd"])
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    let diagnostics = json["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics
            .iter()
            .any(|d| d["code"] == "skipped_advisory" && d["detail"] == "crates/zstd/: unreadable"),
        "{diagnostics:?}"
    );
}

#[test]
fn a_lib_name_override_is_matched_through_the_advisory_path_root() {
    // Package `engine-core` ships `[lib] name = "engine"`: code writes
    // `engine::…`, never `engine_core::…`, and the advisory path says so.
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nengine-core = \"1\"\n",
    );
    write(
        root,
        "src/lib.rs",
        "pub fn go() -> usize {\n    engine::stream::open()\n}\n",
    );
    let mut lock = String::from(
        "version = 3\n\n[[package]]\nname = \"pkg\"\nversion = \"0.1.0\"\ndependencies = [\"engine-core\"]\n",
    );
    lock.push_str(&lock_entry("engine-core", "1.0.0"));
    write(root, "Cargo.lock", &lock);

    let db = tempfile::tempdir().expect("tempdir");
    write(
        db.path(),
        "crates/engine-core/RUSTSEC-2026-0900.md",
        &advisory(
            "RUSTSEC-2026-0900",
            "engine-core",
            "[affected.functions]\n\"engine::stream::open\" = []",
            "patched = [\">= 1.0.1\"]",
        ),
    );
    let records = scan(root);
    let index = RepositoryIndex::build(&records);
    let catalog = catalog_from(db.path());
    let report = advisory_exposure(&records, &index, &catalog, None, None);
    assert_eq!(report.findings.len(), 1, "{report:#?}");
    let finding = &report.findings[0];
    assert_eq!(finding.exposure.as_str(), "affected_function_called");
    assert_eq!(finding.sites[0].written, "engine::stream::open");
    assert_eq!(finding.crate_reference_count, 1);
}
