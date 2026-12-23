//! Issue #623: an import repeated in one file, or one module declared under two
//! `cfg` gates, used to give two records under one record ID, so a store kept
//! only the last. Each occurrence now has its own ID; the first keeps the ID
//! it always had.
#![allow(missing_docs)]

use std::{collections::BTreeMap, fs, path::Path, process::Command as StdCommand};

use aletheia_egregore::{
    EdgeLabel, GraphRecord, NodeKind, scan_repository_at_with_override,
    scan_repository_history_with_override, stable_id,
};

const FIXED_TIME: &str = "2026-05-19T00:00:00Z";
const RUST: &str = "\
#[cfg(feature = \"camel\")]
mod camel;
#[cfg(not(feature = \"camel\"))]
mod camel;

fn a() {
    use std::sync::atomic::Ordering;
    let _ = Ordering::SeqCst;
}

fn b() {
    use std::sync::atomic::Ordering;
    let _ = Ordering::SeqCst;
}
";

fn scan(files: &[(&str, &str)]) -> Vec<GraphRecord> {
    let dir = tempfile::tempdir().expect("temp dir");
    write_files(dir.path(), files);
    scan_repository_at_with_override(dir.path(), FIXED_TIME, Some("repeats"))
        .expect("scan")
        .records()
        .to_vec()
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (path, body) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        fs::write(path, body).expect("write source");
    }
}

fn assert_unique_ids(records: &[GraphRecord]) {
    let mut seen = BTreeMap::new();
    for record in records {
        if let Some(previous) = seen.insert(record.id(), record) {
            panic!("two records share one ID:\n{previous:?}\n{record:?}");
        }
    }
}

/// `(id, start line, disambiguator, cfg)`.
type Site = (String, usize, Option<u64>, Option<Vec<String>>);

/// The site of each node of `wanted`, by line.
fn nodes(records: &[GraphRecord], wanted: NodeKind) -> Vec<Site> {
    let mut found: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                id,
                kind,
                span: Some(span),
                disambiguator,
                cfg,
                ..
            } if *kind == wanted => {
                Some((id.clone(), span.start_line, *disambiguator, cfg.clone()))
            }
            _ => None,
        })
        .collect();
    found.sort_by_key(|node| node.1);
    found
}

fn repository_id(records: &[GraphRecord]) -> &str {
    records
        .iter()
        .find_map(|record| match record {
            GraphRecord::Node {
                id,
                kind: NodeKind::Repository,
                ..
            } => Some(id.as_str()),
            _ => None,
        })
        .expect("repository node")
}

fn has_edge(records: &[GraphRecord], wanted: EdgeLabel, wanted_target: &str) -> bool {
    records.iter().any(|record| {
        matches!(record, GraphRecord::Edge { label, target, .. }
            if *label == wanted && target == wanted_target)
    })
}

#[test]
fn repeated_rust_use_and_cfg_gated_mod_keep_every_site() {
    let records = scan(&[("src/lib.rs", RUST), ("src/camel.rs", "pub fn hump() {}\n")]);
    assert_unique_ids(&records);
    let repo = repository_id(&records);

    let imports = nodes(&records, NodeKind::Import);
    assert_eq!(
        imports.iter().map(|n| (n.1, n.2)).collect::<Vec<_>>(),
        [(7, None), (12, Some(1))]
    );
    assert_eq!(
        imports[0].0,
        stable_id(&[
            "node",
            "import",
            repo,
            "src/lib.rs",
            "std::sync::atomic::Ordering"
        ]),
        "the first occurrence keeps the ID it had before #623"
    );

    let modules = nodes(&records, NodeKind::Module);
    assert_eq!(
        modules
            .iter()
            .map(|n| (n.1, n.2, n.3.clone().unwrap_or_default().join(" ")))
            .collect::<Vec<_>>(),
        [
            (2, None, "feature = \"camel\"".to_owned()),
            (4, Some(1), "not(feature = \"camel\")".to_owned()),
        ]
    );
    assert_eq!(
        modules[0].0,
        stable_id(&["node", "module", repo, "src/lib.rs", "camel"])
    );

    for import in &imports {
        assert!(has_edge(&records, EdgeLabel::Imports, &import.0));
    }
    for module in &modules {
        assert!(has_edge(&records, EdgeLabel::Contains, &module.0));
    }
}

#[test]
fn repeated_imports_keep_every_site_in_the_other_languages() {
    for (path, body, lines) in [
        (
            "a.py",
            "def a():\n    import os\n\n\ndef b():\n    import os\n",
            [2, 6],
        ),
        (
            "a.go",
            "package p\n\nimport \"fmt\"\nimport \"fmt\"\n",
            [3, 4],
        ),
        (
            "a.ts",
            "import x from \"y\";\nimport x from \"y\";\n",
            [1, 2],
        ),
    ] {
        let records = scan(&[(path, body)]);
        assert_unique_ids(&records);
        let imports = nodes(&records, NodeKind::Import);
        assert_eq!(
            imports.iter().map(|n| (n.1, n.2)).collect::<Vec<_>>(),
            [(lines[0], None), (lines[1], Some(1))],
            "{path}"
        );
        for import in &imports {
            assert!(has_edge(&records, EdgeLabel::Imports, &import.0), "{path}");
        }
    }
}

#[test]
fn history_replay_gives_each_repeat_its_own_id() {
    let dir = tempfile::tempdir().expect("temp dir");
    write_files(dir.path(), &[("src/lib.rs", RUST)]);
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=A",
            "-c",
            "user.email=a@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "c1",
        ],
    ] {
        let status = StdCommand::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }
    let graph =
        scan_repository_history_with_override(dir.path(), Some("repeats")).expect("history scan");
    assert_unique_ids(graph.records());
    assert_eq!(nodes(graph.records(), NodeKind::Import).len(), 2);
    assert_eq!(nodes(graph.records(), NodeKind::Module).len(), 2);
}

/// The embedded adapter exists only in builds with the `embedded-aletheiadb` feature.
#[cfg(feature = "embedded-aletheiadb")]
mod embedded {
    use std::path::Path;

    use assert_cmd::Command;
    use serde_json::Value;

    use super::{RUST, write_files};

    #[test]
    fn an_embedded_store_returns_both_import_sites() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        write_files(&repo, &[("src/lib.rs", RUST)]);
        let graph = dir.path().join("graph.jsonl");
        let store = dir.path().join("store");
        eg(&["scan", text(&repo), "--out", text(&graph)]);
        eg(&[
            "ingest",
            text(&graph),
            "--adapter",
            "embedded",
            "--data-dir",
            text(&store),
        ]);

        let query = ["query", "who-imports", "std::sync::atomic"];
        let from_graph = eg(&[&query[..], &["--graph", text(&graph)]].concat());
        let from_store = eg(&[&query[..], &["--data-dir", text(&store)]].concat());
        for output in [&from_graph, &from_store] {
            let lines: Vec<u64> = output
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).expect("json row"))
                .filter_map(|row| row.pointer("/span/start_line").and_then(Value::as_u64))
                .collect();
            assert_eq!(lines, [7, 12], "{output}");
        }
    }

    fn text(path: &Path) -> &str {
        path.to_str().expect("utf-8 path")
    }

    fn eg(args: &[&str]) -> String {
        let output = Command::cargo_bin("egregore")
            .expect("binary should run")
            .args(args)
            .output()
            .expect("eg runs");
        assert!(
            output.status.success(),
            "eg {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("utf-8")
    }
}
