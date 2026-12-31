#![allow(missing_docs)]

use aletheia_egregore::{
    GraphRecord,
    bundle::{export_bundle, verify_bundle},
};

#[test]
fn test_basic_bundle_module_exists() {
    let records: Vec<GraphRecord> = vec![];
    let result = export_bundle(&records, "id:test", "0.1.0");
    assert!(result.is_err());
}

#[test]
fn test_bfs_traversal_and_selectors() {
    use aletheia_egregore::ir::{EdgeLabel, GraphRecord, NodeKind, SourceSpan};

    let repo_node = GraphRecord::node(
        "repo-1".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("my-repo".to_owned()),
        "Repository node".to_owned(),
    );

    let file_node = GraphRecord::node(
        "file-1".to_owned(),
        NodeKind::File,
        Some("src/main.rs".to_owned()),
        None,
        Some("src/main.rs".to_owned()),
        "File node".to_owned(),
    );

    let span = SourceSpan {
        start_line: 1,
        end_line: 10,
        start_byte: 0,
        end_byte: 0,
        start_column: None,
        end_column: None,
    };
    let sym_node = GraphRecord::node(
        "sym-1".to_owned(),
        NodeKind::Symbol,
        Some("src/main.rs".to_owned()),
        Some(span),
        Some("my_func".to_owned()),
        "Symbol node".to_owned(),
    );

    let edge_repo_file = GraphRecord::edge(
        EdgeLabel::Contains,
        "repo-1".to_owned(),
        "file-1".to_owned(),
        None,
        "repo contains file".to_owned(),
    );

    let edge_file_sym = GraphRecord::edge(
        EdgeLabel::Defines,
        "file-1".to_owned(),
        "sym-1".to_owned(),
        None,
        "file defines sym".to_owned(),
    );

    let records = vec![
        repo_node,
        file_node,
        sym_node,
        edge_repo_file.clone(),
        edge_file_sym.clone(),
    ];

    let bundle = export_bundle(&records, "symbol:my_func", "0.1.0").expect("export should succeed");

    let ids: std::collections::HashSet<&str> =
        bundle.records.iter().map(|br| br.record.id()).collect();
    assert!(ids.contains("sym-1"));
    assert!(ids.contains("file-1"));
    assert!(ids.contains("repo-1"));
    assert!(ids.contains(edge_file_sym.id()));
    assert!(ids.contains(edge_repo_file.id()));
}

#[test]
fn test_record_scrubbing_and_hashing() {
    use aletheia_egregore::ir::{GraphRecord, NodeKind, OutputHandle};

    let repo_node = GraphRecord::node(
        "repo-1".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("my-repo".to_owned()),
        "Repository node".to_owned(),
    );

    // Let's create an observation node with sensitive text and stdout inline content
    let mut obs_node = GraphRecord::node(
        "obs-1".to_owned(),
        NodeKind::Observation,
        None,
        None,
        None,
        "Observation node".to_owned(),
    );

    if let GraphRecord::Node {
        text,
        stdout_handle,
        source_handle,
        ..
    } = &mut obs_node
    {
        *text = Some("This is a sensitive transcript text".into());
        *stdout_handle = Some(Box::new(OutputHandle {
            inline: Some("sensitive stdout output".to_owned()),
            hash: "blake3-stdout-hash-val".to_owned(),
            bytes: 24,
        }));
        // Provide a valid source handle so it doesn't fail citation checks yet
        *source_handle = Some("src/observation.txt".into());
    }

    let records = vec![repo_node, obs_node];

    let bundle = export_bundle(&records, "id:obs-1", "0.1.0").expect("export should succeed");

    // The exported bundle should contain obs-1, but scrubbed
    let obs_record = bundle
        .records
        .iter()
        .find(|br| br.record.id() == "obs-1")
        .expect("should find obs-1");

    if let GraphRecord::Node {
        text,
        stdout_handle,
        ..
    } = &obs_record.record
    {
        // Assert that sensitive text is removed
        assert!(text.is_none());
        // Assert that stdout handle inline content is removed, but hash and bytes are preserved
        let handle = stdout_handle
            .as_ref()
            .expect("stdout handle should be present");
        assert!(handle.inline.is_none());
        assert_eq!(handle.hash, "blake3-stdout-hash-val");
        assert_eq!(handle.bytes, 24);
    } else {
        panic!("obs-1 should be a Node");
    }

    // Verify hash of the scrubbed record is correct
    let expected_hash = blake3::hash(
        serde_json::to_string(&obs_record.record)
            .unwrap()
            .as_bytes(),
    )
    .to_hex()
    .to_string();
    assert_eq!(obs_record.hash, expected_hash);
}

#[test]
fn test_coverage_threshold_fails() {
    use aletheia_egregore::ir::{GraphRecord, NodeKind};

    let repo_node = GraphRecord::node(
        "repo-1".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("my-repo".to_owned()),
        "Repository node".to_owned(),
    );

    // 1. Code record below threshold: we have a Symbol node with NO span
    let sym_node_no_span = GraphRecord::node(
        "sym-no-span".to_owned(),
        NodeKind::Symbol,
        Some("src/main.rs".to_owned()),
        None, // missing span!
        Some("my_func".to_owned()),
        "Symbol node".to_owned(),
    );

    let records = vec![repo_node.clone(), sym_node_no_span];
    let result = export_bundle(&records, "symbol:my_func", "0.1.0");
    assert!(
        result.is_err(),
        "should fail because code record is missing span and total records is 2, giving < 95% coverage"
    );

    // 2. Non-code record below 100% threshold: Observation node with no source_handle, evidence_links, or protected handle
    let obs_node_uncited = GraphRecord::node(
        "obs-1".to_owned(),
        NodeKind::Observation,
        None,
        None,
        None,
        "Observation node".to_owned(),
    );

    let records = vec![repo_node, obs_node_uncited];
    let result = export_bundle(&records, "id:obs-1", "0.1.0");
    assert!(
        result.is_err(),
        "should fail because non-code record Observation lacks any citable source or evidence link"
    );
}

#[test]
fn test_bundle_verification() {
    use aletheia_egregore::ir::{EdgeLabel, GraphRecord, NodeKind, OutputHandle};

    let repo_node = GraphRecord::node(
        "repo-1".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("my-repo".to_owned()),
        "Repository node".to_owned(),
    );

    let mut obs_node = GraphRecord::node(
        "obs-1".to_owned(),
        NodeKind::Observation,
        None,
        None,
        None,
        "Observation node".to_owned(),
    );

    if let GraphRecord::Node { source_handle, .. } = &mut obs_node {
        *source_handle = Some("src/obs.txt".into());
    }

    let edge = GraphRecord::edge(
        EdgeLabel::Contains,
        "repo-1".to_owned(),
        "obs-1".to_owned(),
        None,
        "repo contains obs".to_owned(),
    );

    let records = vec![repo_node, obs_node, edge];
    let mut bundle = export_bundle(&records, "id:obs-1", "0.1.0").expect("export should succeed");

    // 1. Positive case: valid bundle should verify successfully
    let report = verify_bundle(&bundle);
    assert!(report.ok);
    assert!(report.integrity.passed);
    assert!(report.coverage.passed);
    assert!(report.safety.passed);

    // 2. Integrity failure: tamper with a record hash
    let original_hash = bundle.records[0].hash.clone();
    bundle.records[0].hash = "wrong_hash".to_owned();
    let report = verify_bundle(&bundle);
    assert!(!report.ok);
    assert!(!report.integrity.passed);
    bundle.records[0].hash = original_hash; // restore

    // 3. Integrity failure: wrong ordering
    bundle.records.swap(0, 1);
    let report = verify_bundle(&bundle);
    assert!(!report.ok);
    assert!(!report.integrity.passed);
    bundle.records.swap(0, 1); // restore

    // 4. Safety failure: unredacted secret API token in text field
    let obs_rec = bundle
        .records
        .iter_mut()
        .find(|r| r.record.id() == "obs-1")
        .unwrap();
    if let GraphRecord::Node { text, .. } = &mut obs_rec.record {
        *text = Some("unredacted API token: sk_live_12345abcdef".into());
    }
    let report = verify_bundle(&bundle);
    assert!(!report.ok);
    assert!(!report.safety.passed);

    // restore
    let obs_rec = bundle
        .records
        .iter_mut()
        .find(|r| r.record.id() == "obs-1")
        .unwrap();
    if let GraphRecord::Node { text, .. } = &mut obs_rec.record {
        *text = None;
    }

    // 5. Safety failure: inline payload present in stdout_handle
    let obs_rec = bundle
        .records
        .iter_mut()
        .find(|r| r.record.id() == "obs-1")
        .unwrap();
    if let GraphRecord::Node { stdout_handle, .. } = &mut obs_rec.record {
        *stdout_handle = Some(Box::new(OutputHandle {
            inline: Some("unredacted payload".to_owned()),
            hash: "abc".to_owned(),
            bytes: 18,
        }));
    }
    let report = verify_bundle(&bundle);
    assert!(!report.ok);
    assert!(!report.safety.passed);
}

#[test]
#[allow(clippy::too_many_lines)]
fn test_bundle_cli_workflow() {
    use aletheia_egregore::ir::{GraphRecord, NodeKind};
    use assert_cmd::Command;
    use predicates::prelude::*;
    use std::fs;

    let temp = tempfile::tempdir().expect("temp dir should be created");
    let graph_path = temp.path().join("graph.jsonl");
    let bundle_path = temp.path().join("bundle.json");

    // Seed a valid graph
    let repo_node = GraphRecord::node(
        "repo-1".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("my-repo".to_owned()),
        "Repository node".to_owned(),
    );

    let mut obs_node = GraphRecord::node(
        "obs-1".to_owned(),
        NodeKind::Observation,
        None,
        None,
        None,
        "Observation node".to_owned(),
    );

    if let GraphRecord::Node {
        source_handle,
        text,
        schema_version,
        ..
    } = &mut obs_node
    {
        *source_handle = Some("src/obs.txt".into());
        *text = Some("This contains sensitive text".into());
        *schema_version = 1;
    }

    let records = vec![repo_node, obs_node];
    let mut graph_content = String::new();
    for r in records {
        graph_content.push_str(&serde_json::to_string(&r).unwrap());
        graph_content.push('\n');
    }
    fs::write(&graph_path, graph_content).unwrap();

    // 1. Export the bundle
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("export")
        .arg("--root-selector")
        .arg("id:obs-1")
        .arg("--graph")
        .arg(&graph_path)
        .arg("--out")
        .arg(&bundle_path)
        .assert()
        .success();

    // Verify bundle file content is redacted
    let bundle_content = fs::read_to_string(&bundle_path).expect("bundle file should exist");
    assert!(bundle_content.contains(r#""root_selector": "id:obs-1""#));
    assert!(
        !bundle_content.contains("This contains sensitive text"),
        "prose should be redacted"
    );

    // 2. Inspect the bundle
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("inspect")
        .arg(&bundle_path)
        .assert()
        .success()
        .stdout(predicate::str::contains("Root Selector: id:obs-1"))
        .stdout(predicate::str::contains("Repository Identity: repo-1"))
        .stdout(predicate::str::contains("agent_authored: 1"));

    // 3. Verify the bundle (text format)
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("verify")
        .arg(&bundle_path)
        .arg("--format")
        .arg("text")
        .assert()
        .success()
        .stdout(predicate::str::contains("Verification Verdict: PASS"))
        .stdout(predicate::str::contains("- Integrity: PASS"))
        .stdout(predicate::str::contains("- Coverage: PASS"))
        .stdout(predicate::str::contains("- Safety: PASS"));

    // 4. Verify the bundle (json format)
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("verify")
        .arg(&bundle_path)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""ok": true"#));

    // 5. Tamper with the bundle and run verify
    let mut bundle: serde_json::Value = serde_json::from_str(&bundle_content).unwrap();
    if let Some(first_rec) = bundle
        .get_mut("records")
        .and_then(|r| r.as_array_mut())
        .and_then(|a| a.get_mut(0))
    {
        first_rec["hash"] = serde_json::Value::String("tampered_hash_value".to_owned());
    }
    let tampered_content = serde_json::to_string_pretty(&bundle).unwrap();
    fs::write(&bundle_path, tampered_content).unwrap();

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("verify")
        .arg(&bundle_path)
        .assert()
        .failure()
        .code(predicate::eq(1))
        .stdout(predicate::str::contains(r#""ok": false"#));

    // Test short alias `eg` binary for verify
    Command::cargo_bin("eg")
        .expect("binary should run")
        .arg("bundle")
        .arg("verify")
        .arg(&bundle_path)
        .assert()
        .failure()
        .code(predicate::eq(1));

    // 6. Test export failure due to coverage
    let mut uncited_obs = GraphRecord::node(
        "obs-uncited".to_owned(),
        NodeKind::Observation,
        None,
        None,
        None,
        "Uncited Observation".to_owned(),
    );
    if let GraphRecord::Node {
        text,
        schema_version,
        ..
    } = &mut uncited_obs
    {
        *text = Some("Uncited text".into());
        *schema_version = 1;
    }

    let records2 = vec![uncited_obs];
    let mut graph_content2 = String::new();
    for r in records2 {
        graph_content2.push_str(&serde_json::to_string(&r).unwrap());
        graph_content2.push('\n');
    }
    let graph_path2 = temp.path().join("graph2.jsonl");
    fs::write(&graph_path2, graph_content2).unwrap();

    let bundle_path2 = temp.path().join("bundle2.json");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("export")
        .arg("--root-selector")
        .arg("id:obs-uncited")
        .arg("--graph")
        .arg(&graph_path2)
        .arg("--out")
        .arg(&bundle_path2)
        .assert()
        .failure()
        .code(predicate::eq(1))
        .stderr(predicate::str::contains(r#""code":"export_failed""#));

    // 7. Verify invalid selector format exits with code 2 and outputs invalid_argument
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("export")
        .arg("--root-selector")
        .arg("invalid_format_no_colon")
        .arg("--graph")
        .arg(&graph_path)
        .arg("--out")
        .arg(&bundle_path)
        .assert()
        .failure()
        .code(predicate::eq(2))
        .stderr(predicate::str::contains(r#""code":"invalid_argument""#));

    // 8. Verify missing input graph exits with code 2
    let non_existent_graph = temp.path().join("missing.jsonl");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("export")
        .arg("--root-selector")
        .arg("id:obs-1")
        .arg("--graph")
        .arg(&non_existent_graph)
        .arg("--out")
        .arg(&bundle_path)
        .assert()
        .failure()
        .code(predicate::eq(2))
        .stderr(predicate::str::contains(r#""code":"load_failed""#));

    // 9. Verify bundle verify on non-existent file exits with code 2
    let non_existent_bundle = temp.path().join("missing_bundle.json");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("verify")
        .arg(&non_existent_bundle)
        .arg("--format")
        .arg("json")
        .assert()
        .failure()
        .code(predicate::eq(2))
        .stderr(predicate::str::contains(r#""code":"file_read_failed""#));

    // 10. Verify bundle verify on malformed JSON exits with code 2
    let malformed_bundle = temp.path().join("malformed_bundle.json");
    fs::write(&malformed_bundle, "{ malformed json }").unwrap();
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("verify")
        .arg(&malformed_bundle)
        .arg("--format")
        .arg("json")
        .assert()
        .failure()
        .code(predicate::eq(2))
        .stderr(predicate::str::contains(r#""code":"parse_failed""#));

    // 11. Test Stripe live key detection on non-scrubbed field (name)
    let repo_node_with_secret = GraphRecord::node(
        "repo-1".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("Repository node containing secret key sk_live_12345abcdef012345678".to_owned()),
        "Repository node".to_owned(),
    );
    let mut obs_node_ok = GraphRecord::node(
        "obs-1".to_owned(),
        NodeKind::Observation,
        None,
        None,
        None,
        "Observation node".to_owned(),
    );
    if let GraphRecord::Node {
        source_handle,
        schema_version,
        ..
    } = &mut obs_node_ok
    {
        *source_handle = Some("src/obs.txt".into());
        *schema_version = 1;
    }
    let records3 = vec![repo_node_with_secret, obs_node_ok];
    let mut graph_content3 = String::new();
    for r in records3 {
        graph_content3.push_str(&serde_json::to_string(&r).unwrap());
        graph_content3.push('\n');
    }
    let graph_path3 = temp.path().join("graph3.jsonl");
    fs::write(&graph_path3, graph_content3).unwrap();

    let bundle_path3 = temp.path().join("bundle3.json");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("export")
        .arg("--root-selector")
        .arg("id:repo-1")
        .arg("--graph")
        .arg(&graph_path3)
        .arg("--out")
        .arg(&bundle_path3)
        .assert()
        .success();

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("bundle")
        .arg("verify")
        .arg(&bundle_path3)
        .arg("--format")
        .arg("json")
        .assert()
        .failure()
        .code(predicate::eq(1))
        .stdout(predicate::str::contains(r#""passed": false"#))
        .stdout(predicate::str::contains(
            "contains unredacted secret class: api_token",
        ));
}

#[test]
fn test_author_email_scrubbing_on_export() {
    use aletheia_egregore::ir::{GraphRecord, NodeKind};

    let repo_node = GraphRecord::node(
        "repo-1".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("my-repo".to_owned()),
        "Repository node".to_owned(),
    );

    let mut commit_node = GraphRecord::node(
        "commit-1".to_owned(),
        NodeKind::Commit,
        None,
        None,
        Some("commit_sha_123".to_owned()),
        "Commit node".to_owned(),
    );

    if let GraphRecord::Node {
        author_name,
        author_email,
        ..
    } = &mut commit_node
    {
        *author_name = Some("Alice".into());
        *author_email = Some("alice@example.com".into());
    }

    let records = vec![repo_node, commit_node];

    let bundle = export_bundle(&records, "id:commit-1", "0.1.0").expect("export should succeed");

    let scrubbed_commit = bundle
        .records
        .iter()
        .find(|br| br.record.id() == "commit-1")
        .expect("should find commit-1");

    if let GraphRecord::Node {
        author_name,
        author_email,
        ..
    } = &scrubbed_commit.record
    {
        assert_eq!(author_name.as_deref(), Some("Alice"));
        let email = author_email
            .as_ref()
            .expect("author email should be present");
        assert!(email.starts_with("<REDACTED:email:"));
        assert!(!email.contains("alice@example.com"));
    } else {
        panic!("not a node record");
    }

    // Verify the bundle passes safety checks
    let report = verify_bundle(&bundle);
    assert!(
        report.safety.passed,
        "safety check should pass: {}",
        report.safety.detail
    );
}

#[test]
fn test_verify_bundle_fails_on_unredacted_email() {
    use aletheia_egregore::bundle::{BundleManifest, BundleRecord, EvidenceBundle};
    use aletheia_egregore::ir::{GraphRecord, NodeKind};

    let mut commit_node = GraphRecord::node(
        "commit-1".to_owned(),
        NodeKind::Commit,
        None,
        None,
        Some("commit_sha_123".to_owned()),
        "Commit node".to_owned(),
    );

    if let GraphRecord::Node {
        author_name,
        author_email,
        ..
    } = &mut commit_node
    {
        *author_name = Some("Alice".into());
        *author_email = Some("alice@example.com".into());
    }

    // Directly put the unredacted node into a bundle record
    let json = serde_json::to_string(&commit_node).unwrap();
    let hash = blake3::hash(json.as_bytes()).to_string();
    let br = BundleRecord {
        record: commit_node,
        hash,
    };

    let manifest = BundleManifest {
        root_selector: "id:commit-1".to_owned(),
        source_query: "id".to_owned(),
        snapshot: None,
        repository_identity: "repo-1".to_owned(),
        egregore_version: "0.1.0".to_owned(),
        included_record_counts: std::collections::BTreeMap::new(),
        omitted_record_counts: 0,
        root_record_ids: vec!["commit-1".to_owned()],
    };

    let bundle = EvidenceBundle {
        manifest,
        records: vec![br],
        unresolved_links: vec![],
    };

    let report = verify_bundle(&bundle);
    assert!(!report.safety.passed);
    assert!(
        report
            .safety
            .detail
            .contains("unredacted secret class: email")
    );
}

#[test]
fn test_verify_bundle_fails_on_unredacted_email_in_edge_summary() {
    use aletheia_egregore::bundle::{BundleManifest, BundleRecord, EvidenceBundle};
    use aletheia_egregore::ir::GraphRecord;

    let edge_node = GraphRecord::edge(
        aletheia_egregore::ir::EdgeLabel::Contains,
        "repo-1".to_owned(),
        "file-1".to_owned(),
        None,
        "Edge summary containing secret email: alice@example.com".to_owned(),
    );

    let json = serde_json::to_string(&edge_node).unwrap();
    let hash = blake3::hash(json.as_bytes()).to_string();
    let br = BundleRecord {
        record: edge_node,
        hash,
    };

    let manifest = BundleManifest {
        root_selector: "id:repo-1".to_owned(),
        source_query: "id".to_owned(),
        snapshot: None,
        repository_identity: "repo-1".to_owned(),
        egregore_version: "0.1.0".to_owned(),
        included_record_counts: std::collections::BTreeMap::new(),
        omitted_record_counts: 0,
        root_record_ids: vec!["repo-1".to_owned()],
    };

    let bundle = EvidenceBundle {
        manifest,
        records: vec![br],
        unresolved_links: vec![],
    };

    let report = verify_bundle(&bundle);
    assert!(!report.safety.passed);
    assert!(
        report
            .safety
            .detail
            .contains("unredacted secret class: email")
    );
}

/// #834: eg masks `os.environ["GITHUB_TOKEN"]` as `GITHUB_TOKEN=«redacted:secret»`.
/// Safety read that value past the end of its JSON string and refused the
/// bundle that eg itself had just written.
#[test]
fn verify_accepts_the_mask_that_scan_wrote() {
    use assert_cmd::Command;

    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("app");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(
        app.join("settings.py"),
        "import os\n\nGITHUB_TOKEN = os.environ[\"GITHUB_TOKEN\"]\n\ndef run():\n    return GITHUB_TOKEN\n",
    )
    .unwrap();
    let eg = |args: &[&str]| {
        let out = Command::cargo_bin("egregore")
            .unwrap()
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        (out.status.code(), stdout)
    };
    assert_eq!(eg(&["scan", ".", "--out", "g.jsonl"]).0, Some(0));
    let export = "bundle export --root-selector file:app/settings.py --graph g.jsonl --out b.json";
    assert_eq!(eg(&export.split(' ').collect::<Vec<_>>()).0, Some(0));

    let path = temp.path().join("b.json");
    let bundle = std::fs::read_to_string(&path).unwrap();
    let masked = "GITHUB_TOKEN=«redacted:secret»";
    assert!(bundle.contains(masked), "{bundle}");
    let (code, report) = eg(&["bundle", "verify", "b.json"]);
    assert_eq!(code, Some(0), "{report}");

    // A tail after the mask can be the rest of a secret.
    std::fs::write(&path, bundle.replace(masked, &format!("{masked}!tail"))).unwrap();
    let (code, report) = eg(&["bundle", "verify", "b.json"]);
    assert_eq!(code, Some(1), "{report}");
    assert!(report.contains("secret class: env_secret"), "{report}");
}
