#![allow(missing_docs)]

use aletheia_egregore::{
    GraphRecord, NodeKind,
    redaction::{
        RedactionMemo, detect_secret_span, redact_code_graph, redact_code_graph_memoized,
        redact_code_text, redact_value,
    },
};
use assert_cmd::Command as CargoCommand;
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

#[test]
fn test_detect_secret_span_api_token() {
    let text = "pub const KEY: &str = \"sk-live-123456789012345678901234567890\";";
    let res = detect_secret_span(text);
    assert!(res.is_some());
    let (class, start, len) = res.unwrap();
    assert_eq!(class.as_str(), "api_token");
    assert_eq!(
        &text[start..start + len],
        "sk-live-123456789012345678901234567890"
    );
}

// Regression (issue #321, Codex P1 "preserve v1 redaction coverage for quoted
// env secrets"): `redact_value` already redacts a quoted `.env`-style secret, but
// the byte-span capture path relies only on `detect_secret_span`, whose EnvSecret
// span matcher treated the opening `"` as a value delimiter and returned no span.
// The two detectors must AGREE: the span matcher must return a span covering the
// secret value bytes (excluding the wrapping quotes, matching the quote-as-
// delimiter convention of the database-url/session-cookie span matchers).
#[test]
fn test_detect_secret_span_quoted_env_secret_double_quote() {
    let text = "API_KEY=\"hunterSECRETtokenValueLong\"";
    let res = detect_secret_span(text);
    assert!(
        res.is_some(),
        "quoted env secret must produce a span (parity with redact_value)"
    );
    let (class, start, len) = res.unwrap();
    assert_eq!(class.as_str(), "env_secret");
    assert_eq!(&text[start..start + len], "hunterSECRETtokenValueLong");
    // `redact_value` redacts the same input — the two detectors agree.
    assert!(redact_value(text).contains("<REDACTED:env_secret:"));
}

#[test]
fn test_detect_secret_span_quoted_env_secret_single_quote() {
    let text = "API_KEY='hunterSECRETtokenValueLong'";
    let res = detect_secret_span(text);
    assert!(
        res.is_some(),
        "single-quoted env secret must produce a span (parity with redact_value)"
    );
    let (class, start, len) = res.unwrap();
    assert_eq!(class.as_str(), "env_secret");
    assert_eq!(&text[start..start + len], "hunterSECRETtokenValueLong");
    assert!(redact_value(text).contains("<REDACTED:env_secret:"));
}

#[test]
fn test_redact_code_text_replaces_secrets() {
    let text = "const KEY: &str = \"sk-live-123456789012345678901234567890\";\nconst PAT: &str = \"ghp_1234567890123456789012345678901234567890\";";
    let (redacted, counts) = redact_code_text(text.to_owned(), "«redacted:secret»");
    assert_eq!(
        redacted,
        "const KEY: &str = \"«redacted:secret»\";\nconst PAT: &str = \"«redacted:secret»\";"
    );
    assert_eq!(
        *counts
            .get(&aletheia_egregore::redaction::SecretClass::ApiToken)
            .unwrap_or(&0),
        2
    );
}

#[test]
fn test_redact_code_graph_appends_diagnostic() {
    let mut records = vec![GraphRecord::syntax_symbol(
        "node:symbol:1".to_owned(),
        "const",
        "src/lib.rs".to_owned(),
        aletheia_egregore::ir::SourceSpan {
            start_byte: 0,
            end_byte: 10,
            start_line: 1,
            end_line: 1,
            start_column: None,
            end_column: None,
        },
        "MY_KEY".to_owned(),
        "rust",
        0,
        "const MY_KEY: &str = \"sk-live-123456789012345678901234567890\";".to_owned(),
    )];

    redact_code_graph(&mut records, false, "repo-123");

    // The symbol summary should be redacted
    let GraphRecord::Node { summary, .. } = &records[0] else {
        panic!("not a node")
    };
    assert_eq!(summary, "const MY_KEY: &str = \"«redacted:secret»\";");

    // There should be a diagnostic node appended to records
    assert_eq!(records.len(), 2);
    let GraphRecord::Node {
        kind,
        name,
        summary: diag_summary,
        ..
    } = &records[1]
    else {
        panic!("not a node")
    };
    assert_eq!(*kind, NodeKind::Diagnostic);
    assert_eq!(name.as_deref(), Some("redaction_evidence"));
    assert!(diag_summary.contains("Redacted 1 literals across 1 nodes"));
    assert!(diag_summary.contains("api_token: 1"));
}

fn commit_batch(commit: &str, summaries: &[&str]) -> Vec<GraphRecord> {
    summaries
        .iter()
        .enumerate()
        .map(|(index, summary)| {
            GraphRecord::syntax_symbol(
                format!("node:symbol:{commit}:{index}"),
                "const",
                "src/lib.rs".to_owned(),
                aletheia_egregore::ir::SourceSpan {
                    start_byte: 0,
                    end_byte: 10,
                    start_line: 1,
                    end_line: 1,
                    start_column: None,
                    end_column: None,
                },
                format!("ITEM_{index}"),
                "rust",
                0,
                (*summary).to_owned(),
            )
            .with_temporal(aletheia_egregore::ir::TemporalMetadata {
                git_commit: commit.to_owned(),
                git_parent_commits: vec![],
                valid_time: "2026-01-01T00:00:00Z".to_owned(),
                author_time: None,
                observed_at: "2026-01-01T00:00:00Z".to_owned(),
                valid_time_source: Some("git_commit_committer_date".to_owned()),
            })
        })
        .collect()
}

// The scan-history redaction memo must never change an answer: every batch it
// redacts, including texts it answers from an earlier batch, a text that left
// and came back after a batch dropped it, and repeats inside one batch, must equal
// the plain `redact_code_graph` records and diagnostic byte for byte.
#[test]
fn memoized_code_graph_redaction_matches_plain_redaction() {
    let secret = "const KEY: &str = \"sk-live-123456789012345678901234567890\";";
    let other_secret = "const PAT: &str = \"ghp_1234567890123456789012345678901234567890\";";
    let batches: [(&str, Vec<&str>); 4] = [
        ("c1", vec![secret, "fn clean() {}", secret, "fn other() {}"]),
        ("c2", vec![secret, "fn clean() {}", other_secret]),
        ("c3", vec!["fn clean() {}", other_secret, other_secret]),
        // `secret` was dropped from the memo after c3; it must still
        // be redacted and counted.
        ("c4", vec![secret, "fn clean() {}", "fn brand_new() {}"]),
    ];
    let mut memo = RedactionMemo::default();
    for (commit, summaries) in batches {
        let mut plain = commit_batch(commit, &summaries);
        redact_code_graph(&mut plain, false, "repo-123");
        let mut memoized = commit_batch(commit, &summaries);
        redact_code_graph_memoized(&mut memoized, false, "repo-123", &mut memo);
        let plain_json = serde_json::to_string(&plain).expect("serialize plain");
        let memo_json = serde_json::to_string(&memoized).expect("serialize memoized");
        assert_eq!(memo_json, plain_json, "commit {commit} diverged");
        assert!(!memo_json.contains("sk-live-"), "commit {commit} leaked");
        assert!(!memo_json.contains("ghp_"), "commit {commit} leaked");
    }
}

#[test]
fn test_scan_and_scan_history_redact_secrets() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir");

    // Initialize git repo
    git(&repo, ["init"]);
    git(&repo, ["config", "user.email", "test@example.invalid"]);
    git(&repo, ["config", "user.name", "Test User"]);
    git(&repo, ["config", "core.autocrlf", "false"]);
    git(&repo, ["config", "commit.gpgsign", "false"]);

    // Write file with secrets (copy from corpus/fixtures/secrets_fixture)
    let fixture_src =
        fs::read_to_string("corpus/fixtures/secrets_fixture/src/lib.rs").expect("read fixture");
    write(&repo, "src/lib.rs", &fixture_src);

    // Commit secrets
    commit(&repo, "introduce secrets", "2026-06-30T12:00:00Z");

    // Let's run scan
    let scan_out = temp.path().join("scan.graph.jsonl");
    CargoCommand::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&scan_out)
        .assert()
        .success();

    let scan_jsonl = fs::read_to_string(&scan_out).expect("read scan output");
    assert!(
        !scan_jsonl.contains("sk-live-55555"),
        "must not contain raw API key"
    );
    assert!(
        !scan_jsonl.contains("ghp_1234567"),
        "must not contain raw GitHub PAT"
    );
    assert!(
        !scan_jsonl.contains("BEGIN PRIVATE KEY"),
        "must not contain raw private key"
    );
    assert!(
        scan_jsonl.contains("«redacted:secret»"),
        "must contain redacted placeholder"
    );
    assert!(
        scan_jsonl.contains(r#""name":"redaction_evidence""#),
        "must contain redaction evidence record"
    );

    // Let's run scan with escape hatch --raw-literals
    let scan_raw_out = temp.path().join("scan_raw.graph.jsonl");
    CargoCommand::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&scan_raw_out)
        .arg("--raw-literals")
        .assert()
        .success();

    let scan_raw_jsonl = fs::read_to_string(&scan_raw_out).expect("read scan raw output");
    assert!(
        scan_raw_jsonl.contains("sk-live-55555"),
        "must contain raw API key when escape hatch is used"
    );
    assert!(
        scan_raw_jsonl.contains("ghp_1234567"),
        "must contain raw GitHub PAT when escape hatch is used"
    );
    assert!(
        scan_raw_jsonl.contains("BEGIN PRIVATE KEY"),
        "must contain raw private key when escape hatch is used"
    );
    assert!(
        !scan_raw_jsonl.contains("«redacted:secret»"),
        "must not contain redacted placeholder"
    );

    // Let's run scan-history
    let history_out = temp.path().join("history.graph.jsonl");
    CargoCommand::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan-history")
        .arg(&repo)
        .arg("--out")
        .arg(&history_out)
        .assert()
        .success();

    let history_jsonl = fs::read_to_string(&history_out).expect("read history output");
    assert!(
        !history_jsonl.contains("sk-live-55555"),
        "history must not contain raw API key"
    );
    assert!(
        !history_jsonl.contains("ghp_1234567"),
        "history must not contain raw GitHub PAT"
    );
    assert!(
        !history_jsonl.contains("BEGIN PRIVATE KEY"),
        "history must not contain raw private key"
    );
    assert!(
        history_jsonl.contains("«redacted:secret»"),
        "history must contain redacted placeholder"
    );
    assert!(
        history_jsonl.contains(r#""name":"redaction_evidence""#),
        "history must contain redaction evidence record"
    );
}

#[test]
fn test_api_token_scan_continues_after_short_prefix() {
    let text = "const DECOY: &str = \"sk-test\";\nconst REAL: &str = \"sk-live-123456789012345678901234567890\";";
    let (redacted, counts) = redact_code_text(text.to_owned(), "«redacted:secret»");
    assert_eq!(
        redacted,
        "const DECOY: &str = \"sk-test\";\nconst REAL: &str = \"«redacted:secret»\";"
    );
    assert_eq!(
        *counts
            .get(&aletheia_egregore::redaction::SecretClass::ApiToken)
            .unwrap_or(&0),
        1
    );
}

#[test]
fn test_detect_secret_span_private_key_missing_footer() {
    let text = "-----BEGIN RSA PRIVATE KEY-----\nMIIEvgIBADANBgkqhkiG9w0\n";
    let (redacted, counts) = redact_code_text(text.to_owned(), "«redacted:secret»");
    assert_eq!(redacted, "«redacted:secret»");
    assert_eq!(
        *counts
            .get(&aletheia_egregore::redaction::SecretClass::SshPrivateKey)
            .unwrap_or(&0),
        1
    );
}

fn write(repo: &Path, relative: &str, contents: &str) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
    fs::write(path, contents).expect("write file");
}

fn git<const N: usize>(repo: &Path, args: [&str; N]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git command failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(repo: &Path, message: &str, date: &str) {
    git(repo, ["add", "."]);
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["commit", "-m", message])
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .stdin(Stdio::null())
        .output()
        .expect("git commit should execute");
    assert!(status.status.success());
}

#[test]
fn test_detect_secret_span_ignores_already_redacted_env_var() {
    let text = "const PASSWORD: &str = \"«redacted:secret»\";";
    let (redacted, counts) = redact_code_text(text.to_owned(), "«redacted:secret»");
    assert_eq!(redacted, text);
    assert!(
        counts.is_empty(),
        "should not redact already redacted env var"
    );
}

#[test]
fn test_detect_secret_span_cookie_with_multibyte_chars() {
    let text = "const COOKIE: &str = \"session=ééééééééa\";";
    let (redacted, counts) = redact_code_text(text.to_owned(), "«redacted:secret»");
    assert_eq!(redacted, "const COOKIE: &str = \"«redacted:secret»\";");
    assert_eq!(
        *counts
            .get(&aletheia_egregore::redaction::SecretClass::SessionCookie)
            .unwrap_or(&0),
        1
    );
}

#[test]
fn test_detect_secret_span_bearer_with_multibyte_chars() {
    let text = "const BEARER: &str = \"Bearer éééééééééééééééééééé\";";
    let (redacted, counts) = redact_code_text(text.to_owned(), "«redacted:secret»");
    assert_eq!(redacted, "const BEARER: &str = \"«redacted:secret»\";");
    assert_eq!(
        *counts
            .get(&aletheia_egregore::redaction::SecretClass::ApiToken)
            .unwrap_or(&0),
        1
    );
}

#[test]
fn test_redact_code_graph_appends_diagnostic_with_valid_time() {
    use aletheia_egregore::ir::NodeKind;

    let mut records = vec![
        GraphRecord::node(
            "node:1".to_owned(),
            NodeKind::File,
            Some("src/lib.rs".to_owned()),
            None,
            None,
            "openai API key: sk-live-5555566666777778888899999000001111122222".to_owned(),
        )
        .with_valid_time_inferred("2026-01-01T00:00:00Z"),
    ];

    redact_code_graph(&mut records, false, "repo-123");

    let mut found_diag = false;
    for record in &records {
        if let GraphRecord::Node {
            name,
            valid_time,
            valid_time_source,
            ..
        } = record
            && name.as_deref() == Some("redaction_evidence")
        {
            found_diag = true;
            assert_eq!(valid_time.as_deref(), Some("2026-01-01T00:00:00Z"));
            assert_eq!(
                valid_time_source.as_deref(),
                Some("inferred_from_transaction_time")
            );
        }
    }
    assert!(
        found_diag,
        "redaction_evidence diagnostic node must be appended"
    );
}

/// The bytes of each file under `dir`.
#[cfg(feature = "embedded-aletheiadb")]
fn bytes_under(dir: &Path) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).expect("directory") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.extend(bytes_under(&path));
        } else {
            found.push(fs::read(&path).expect("file"));
        }
    }
    found
}

/// A secret in the code reaches a store neither through `init` nor through `refresh`.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn a_store_never_holds_a_secret_of_the_code() {
    const AT_INIT: &str = "sk-live-5555566666777778888899999000001111122222";
    const AT_REFRESH: &str = "sk-live-1111122222333334444455555666667777788888";
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    let store = temp.path().join("store");
    let run = |args: &[&str]| {
        let output = CargoCommand::cargo_bin("egregore")
            .expect("binary")
            .args(args)
            .arg("--data-dir")
            .arg(&store)
            .output()
            .expect("run");
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let checked = |after: &str| {
        let out = temp.path().join("export.jsonl");
        run(&["export", "--out", out.to_str().expect("path")]);
        let export = fs::read_to_string(&out).expect("export");
        assert!(
            export.contains("OPENAI_KEY"),
            "{after}: the constant is there"
        );
        for secret in [AT_INIT, AT_REFRESH] {
            assert!(!export.contains(secret), "{after}: the export has a secret");
            for bytes in bytes_under(&store) {
                assert!(
                    !bytes
                        .windows(secret.len())
                        .any(|window| window == secret.as_bytes()),
                    "{after}: a file of the store has a secret"
                );
            }
        }
    };
    let code = |secret: &str| format!("pub const OPENAI_KEY: &str = \"{secret}\";\n");

    fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, ["init"]);
    git(&repo, ["config", "user.email", "test@example.invalid"]);
    git(&repo, ["config", "user.name", "Test User"]);
    git(&repo, ["config", "commit.gpgsign", "false"]);
    write(&repo, "src/lib.rs", &code(AT_INIT));
    commit(&repo, "initial commit", "2026-06-30T12:00:00Z");
    let root = repo.to_str().expect("path");
    run(&["init", root]);
    checked("init");

    write(&repo, "src/lib.rs", &code(AT_REFRESH));
    run(&["refresh", root]);
    checked("refresh");
}
