#![allow(missing_docs)]

//! Issue #130: what comes again changes nothing. `eg import-traj` and
//! `eg ingest` of one trajectory, twice, leave one `AgentSession`, `AgentRun`,
//! `Observation` and `Failure` for each, and a refresh of an unchanged tree
//! writes nothing.

use std::{
    fs,
    path::{Path, PathBuf},
};

use std::process::Command;

fn fixture_repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_basic")
}

fn traj_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/agent_memory/swe_agent_basic/trajectory.traj")
}

fn eg() -> Command {
    let bin = std::env::var("CARGO_BIN_EXE_egregore").map_or_else(
        |_| {
            let mut p = std::env::current_exe().expect("current exe");
            p.pop();
            if p.file_name().and_then(|n| n.to_str()) == Some("deps") {
                p.pop();
            }
            p.join("egregore")
        },
        std::path::PathBuf::from,
    );
    Command::new(bin)
}

/// Runs an `eg` command that succeeds, and returns its stdout.
fn run_eg(args: &[&str]) -> String {
    let done = eg().args(args).output().expect("eg runs");
    assert!(done.status.success(), "eg {args:?}: {done:?}");
    String::from_utf8(done.stdout).expect("UTF-8")
}

/// Runs `eg ingest --adapter embedded` and returns stdout on success.
///
/// Reopening an existing store prints index-restoration diagnostics to
/// stderr; that is normal and not asserted against here.
fn ingest_embedded(graph_path: &Path, data_dir: &Path, extra_args: &[&str]) -> String {
    let mut args: Vec<&str> = vec![
        "ingest",
        graph_path.to_str().expect("graph path is UTF-8"),
        "--adapter",
        "embedded",
        "--data-dir",
        data_dir.to_str().expect("data dir is UTF-8"),
    ];
    args.extend_from_slice(extra_args);
    run_eg(&args)
}

/// Deterministic single-line JSON census of an embedded store.
fn inspect_census_json(data_dir: &Path) -> String {
    run_eg(&[
        "inspect",
        "--data-dir",
        data_dir.to_str().expect("data dir is UTF-8"),
        "--format",
        "json",
    ])
}

fn query_stdout(args: &[&str], data_dir: &Path) -> String {
    let mut full: Vec<&str> = vec!["query"];
    full.extend_from_slice(args);
    full.push("--data-dir");
    full.push(data_dir.to_str().expect("data dir is UTF-8"));
    run_eg(&full)
}

/// Parses the `inserted:` / `unchanged:` / `attempted:` lines of ingest stdout.
fn upsert_summary(stdout: &str) -> (usize, usize, usize) {
    let mut attempted = None;
    let mut inserted = None;
    let mut unchanged = None;
    for line in stdout.lines() {
        let (key, value) = line.split_once(':').unwrap_or(("", ""));
        let value: usize = value.trim().parse().unwrap_or(usize::MAX);
        match key {
            "attempted" => attempted = Some(value),
            "inserted" => inserted = Some(value),
            "unchanged" => unchanged = Some(value),
            _ => {}
        }
    }
    (
        attempted.expect("ingest stdout reports attempted:"),
        inserted.expect("ingest stdout reports inserted: (issue #130)"),
        unchanged.expect("ingest stdout reports unchanged: (issue #130)"),
    )
}

/// Counts exported JSONL lines whose node `kind` equals `kind`.
fn count_exported_kind(export_path: &Path, kind: &str) -> usize {
    let jsonl = fs::read_to_string(export_path).expect("export JSONL readable");
    let marker = format!("\"kind\":\"{kind}\"");
    jsonl
        .lines()
        .filter(|line| line.contains("\"record_type\":\"node\"") && line.contains(&marker))
        .count()
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn import_traj_ingest_twice_has_no_duplicate_agent_records() {
    let temp = tempfile::tempdir().expect("temp dir");
    let records_path = temp.path().join("records.jsonl");
    let data_dir = temp.path().join("store");

    run_eg(&[
        "import-traj",
        traj_fixture().to_str().expect("fixture path is UTF-8"),
        "--out",
        records_path.to_str().expect("records path is UTF-8"),
    ]);

    // Run 1.
    let first = ingest_embedded(&records_path, &data_dir, &[]);
    let (attempted, inserted, unchanged) = upsert_summary(&first);
    // A session, a run and its tool calls are one node, so the store writes
    // less than the file has.
    assert!(inserted > 0 && inserted + unchanged == attempted);
    let census1 = inspect_census_json(&data_dir);

    // AC 5: re-ingesting the same trajectory artifact must not duplicate
    // AgentSession / AgentRun / Observation / Failure records.
    let second = ingest_embedded(&records_path, &data_dir, &[]);
    let (_, inserted2, unchanged2) = upsert_summary(&second);
    assert_eq!(inserted2, 0, "trajectory re-ingest must be a no-op");
    assert_eq!(unchanged2, attempted);
    let census2 = inspect_census_json(&data_dir);
    assert_eq!(
        census1, census2,
        "census must be byte-identical after re-ingesting the same trajectory"
    );

    // Exactly one physical record per agent identity — no duplicates.
    // `eg export` emits every physical version (superseded ones included),
    // so a count of 1 here means no duplicate physical version exists.
    let export_path = temp.path().join("export.jsonl");
    run_eg(&[
        "export",
        "--data-dir",
        data_dir.to_str().expect("data dir is UTF-8"),
        "--out",
        export_path.to_str().expect("export path is UTF-8"),
    ]);
    assert_eq!(count_exported_kind(&export_path, "AgentSession"), 1);
    assert_eq!(count_exported_kind(&export_path, "AgentRun"), 1);
    for kind in ["Observation", "Failure"] {
        let count = count_exported_kind(&export_path, kind);
        let census_count = {
            let value: serde_json::Value =
                serde_json::from_str(&census2).expect("valid census JSON");
            // Census `schema_versions` keys are `domain:kind:version`
            // (src/cli/inspect.rs) and, like the export, count every physical
            // version — so agreement means no hidden duplicate physical
            // versions beyond what the export shows.
            value
                .get("schema_versions")
                .and_then(|versions| versions.as_object())
                .map_or(0, |versions| {
                    versions
                        .iter()
                        .filter(|(key, _)| {
                            let mut parts = key.split(':');
                            parts.next() == Some("agent_memory") && parts.next() == Some(kind)
                        })
                        .map(|(_, count)| count.as_u64().unwrap_or(0))
                        .sum::<u64>()
                })
        };
        assert_eq!(
            count as u64, census_count,
            "{kind}: exported physical records must match the census (no hidden duplicates)"
        );
    }
}

/// Copies the `rust_basic` fixture into `dest` so a refresh's cache and
/// snapshot probe never touch the checked-in fixture.
fn copy_fixture_repo(dest: &Path) {
    fn copy_dir(from: &Path, to: &Path) {
        fs::create_dir_all(to).expect("create fixture copy dir");
        for entry in fs::read_dir(from).expect("read fixture dir") {
            let entry = entry.expect("fixture dir entry");
            let target = to.join(entry.file_name());
            if entry.file_type().expect("fixture entry type").is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), &target).expect("copy fixture file");
            }
        }
    }
    copy_dir(&fixture_repo(), dest);
}

/// Issue #553: a refresh of an unchanged tree writes nothing.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn a_refresh_of_an_unchanged_tree_changes_nothing() {
    let temp = tempfile::tempdir().expect("temp dir");
    let (repo, data_dir) = (temp.path().join("repo"), temp.path().join("store"));
    copy_fixture_repo(&repo);
    super::stored::init(&repo, &data_dir, &[]);
    let before = inspect_census_json(&data_dir);
    let symbol = query_stdout(&["symbol", "answer"], &data_dir);
    let (repo, dir) = (repo.to_str().unwrap(), data_dir.to_str().unwrap());
    for _ in 0..2 {
        run_eg(&["refresh", repo, "--data-dir", dir]);
    }
    assert_eq!(inspect_census_json(&data_dir), before);
    assert_eq!(query_stdout(&["symbol", "answer"], &data_dir), symbol);
}
