//! Warden: agent prose and log text never leave the store inside a shared
//! evidence bundle or evidence pack.
//!
//! Threat model: a person who receives an evidence bundle (`eg bundle export`)
//! or an evidence pack (`eg audit evidence-pack assemble`), the two artifacts
//! made to be handed to someone without access to the store, can read another
//! agent's decision, rationale, observation and failure text, a transcript's
//! command lines, and the application's log lines, straight from the JSON. No
//! operator did anything the docs told them not to do: `docs/cli/bundle.md`
//! says bundles do not contain prose transcripts or inline tool inputs, and
//! `docs/cli/evidence-pack.md` says no raw template text rides a section row.
//! `bundle verify` and `evidence-pack verify` then certify the artifact with
//! `Safety: PASS`.
//!
//! Each test drives the real binary from the producer to the exported file.
//! Every sentinel is ordinary words, never a secret shape, so secret redaction
//! cannot be what hides it.

#![allow(missing_docs)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use assert_cmd::Command;
use serde_json::{Value, json};

const TX: &str = "2026-03-05T00:00:00Z";

fn eg() -> Command {
    Command::cargo_bin("eg").expect("eg binary should build")
}

fn rows(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .expect("jsonl reads")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("every line is JSON"))
        .collect()
}

fn id_of_kind(path: &Path, kind: &str) -> String {
    rows(path)
        .iter()
        .find(|row| row["kind"] == kind)
        .and_then(|row| row["id"].as_str())
        .unwrap_or_else(|| panic!("{} holds a {kind}", path.display()))
        .to_owned()
}

/// Scans a one-file repository and returns the graph and its symbol ID.
fn scan_repo(dir: &Path) -> (PathBuf, PathBuf, String) {
    let repo = dir.join("alpha");
    fs::create_dir_all(repo.join("src")).expect("repo dir");
    fs::write(repo.join("src/lib.rs"), "pub fn alpha_fn() -> u32 { 1 }\n").expect("source");
    let graph = dir.join("code.jsonl");
    eg().arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let symbol = id_of_kind(&graph, "Symbol");
    (repo, graph, symbol)
}

/// Joins record files into one graph file.
fn concat(dir: &Path, parts: &[&Path]) -> PathBuf {
    let graph = dir.join("all.jsonl");
    let text: String = parts
        .iter()
        .map(|part| fs::read_to_string(part).expect("part reads"))
        .collect();
    fs::write(&graph, text).expect("graph writes");
    graph
}

/// Exports the closure of `id`, checks that `bundle verify` passes, and
/// returns the exported text.
fn export(dir: &Path, graph: &Path, id: &str) -> String {
    let out = dir.join("bundle.json");
    eg().args(["bundle", "export", "--root-selector", &format!("id:{id}")])
        .arg("--graph")
        .arg(graph)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();
    eg().args(["bundle", "verify"]).arg(&out).assert().success();
    let text = fs::read_to_string(&out).expect("bundle reads");
    assert!(text.contains(id), "the bundle holds its root {id}");
    text
}

/// Each place where `text` holds a sentinel, with the text around it.
fn leaks(text: &str, sentinels: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for sentinel in sentinels {
        for (at, _) in text.match_indices(sentinel) {
            let before: Vec<char> = text[..at].chars().rev().take(70).collect();
            let before: String = before.into_iter().rev().collect();
            let after: String = text[at..].chars().take(60).collect();
            found.push(format!("{before}{after}"));
        }
    }
    found
}

fn write_record(verb: &str, out: &Path, extra: &[&str]) {
    eg().args([
        "write",
        verb,
        "--agent-id",
        "alice",
        "--session-id",
        "alice-1",
        "--observed-at",
        TX,
        "--source-handle",
        "alice.log",
    ])
    .args(extra)
    .arg("--out")
    .arg(out)
    .assert()
    .success();
}

#[test]
fn a_bundle_never_carries_live_written_agent_prose() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path();
    let (_repo, code, symbol) = scan_repo(dir);

    let decision = dir.join("decision.jsonl");
    write_record(
        "decision",
        &decision,
        &[
            "--evidence-target",
            &symbol,
            "--decision",
            "WardenDecisionSentinel lay off the parser team",
            "--rationale",
            "WardenRationaleSentinel the merger closes in March",
            "--scope",
            "src",
        ],
    );
    let observation = dir.join("observation.jsonl");
    write_record(
        "observation",
        &observation,
        &[
            "--evidence-target",
            &symbol,
            "--text",
            "WardenObservationSentinel customer Initech is affected",
            "--confidence",
            "0.9",
        ],
    );
    let failure = dir.join("failure.jsonl");
    write_record(
        "failure",
        &failure,
        &[
            "--agent-kind",
            "other",
            "--failure-kind",
            "workflow_blocked",
            "--failed-on",
            &symbol,
            "--text",
            "WardenFailureSentinel blocked on the Initech contract",
        ],
    );

    let graph = concat(dir, &[&code, &decision, &observation, &failure]);
    let text = export(dir, &graph, &id_of_kind(&decision, "Decision"));
    for (file, kind) in [(&observation, "Observation"), (&failure, "Failure")] {
        assert!(
            text.contains(&id_of_kind(file, kind)),
            "the closure reaches the {kind}"
        );
    }
    let found = leaks(
        &text,
        &[
            "WardenDecisionSentinel",
            "WardenRationaleSentinel",
            "WardenObservationSentinel",
            "WardenFailureSentinel",
        ],
    );
    assert!(found.is_empty(), "agent prose in the bundle: {found:#?}");
}

fn scan_logs(dir: &Path, repo: &Path) -> PathBuf {
    let log = repo.join("app.log");
    fs::write(
        &log,
        "2026-03-05T10:00:00Z ERROR WardenLogSentinel refund denied for customer Initech\n",
    )
    .expect("log writes");
    let out = dir.join("log.jsonl");
    eg().arg("scan-logs")
        .arg(&log)
        .arg("--repo-path")
        .arg(repo)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();
    out
}

#[test]
fn a_bundle_never_carries_log_line_text() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path();
    let (repo, _code, _symbol) = scan_repo(dir);
    let log = scan_logs(dir, &repo);
    let text = export(dir, &log, &id_of_kind(&log, "ErrorSignature"));
    assert!(
        text.contains(&id_of_kind(&log, "LogEvent")),
        "the closure reaches the exemplar"
    );
    let found = leaks(&text, &["WardenLogSentinel"]);
    assert!(found.is_empty(), "log text in the bundle: {found:#?}");
}

#[test]
fn an_evidence_pack_never_carries_log_line_text() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path();
    let (repo, _code, _symbol) = scan_repo(dir);
    let log = scan_logs(dir, &repo);
    // The control gate may fail (this store has no PRs); the pack is printed
    // either way.
    let out = eg()
        .args([
            "audit",
            "evidence-pack",
            "assemble",
            "--control",
            "CC7.3",
            "--from",
            "2026-03-01T00:00:00Z",
            "--to",
            "2026-04-01T00:00:00Z",
        ])
        .arg("--graph")
        .arg(&log)
        .output()
        .expect("eg runs");
    let text = String::from_utf8(out.stdout).expect("the pack is UTF-8");
    assert!(
        text.contains(&id_of_kind(&log, "ErrorSignature")),
        "the pack holds the signature: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let found = leaks(&text, &["WardenLogSentinel"]);
    assert!(found.is_empty(), "log text in the pack: {found:#?}");
}

#[test]
fn a_bundle_never_carries_a_transcript_command_line() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path();
    let transcript = dir.join("transcript.jsonl");
    let lines = [
        json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-03-05T10:00:00Z","content":"<USER_REQUEST>\nWardenPromptSentinel\n</USER_REQUEST>"}),
        json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-03-05T10:00:01Z","content":"WardenReplySentinel","tool_calls":[{"name":"run_command","args":{"CommandLine":"cargo test WardenCommandSentinel","Cwd":"."}}]}),
        json!({"step_index":2,"source":"MODEL","type":"RUN_COMMAND","status":"DONE","created_at":"2026-03-05T10:00:02Z","content":"test result: ok. 3 passed; 0 failed WardenOutputSentinel"}),
    ];
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(&transcript, body).expect("transcript writes");
    let graph = dir.join("session.jsonl");
    eg().arg("import-antigravity")
        .arg(&transcript)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let text = export(dir, &graph, &id_of_kind(&graph, "CommandRun"));
    assert!(
        text.contains(&id_of_kind(&graph, "Verification")),
        "the closure reaches the verification"
    );
    let found = leaks(
        &text,
        &[
            "WardenPromptSentinel",
            "WardenReplySentinel",
            "WardenCommandSentinel",
            "WardenOutputSentinel",
        ],
    );
    assert!(
        found.is_empty(),
        "transcript text in the bundle: {found:#?}"
    );
}

#[test]
fn a_bundle_never_carries_acceptance_criterion_text() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path();
    let tasks = dir.join("ops.jsonl");
    let lines = [
        json!({"kind":"header","schema_version":1,"project_slug":"ops","created_at":TX}),
        json!({"kind":"task","local_id":"t1","title":"Rotate keys","body":"WardenBodySentinel","status":"open","priority":"normal","assignees":[],"labels":[],"created_at":TX,"updated_at":TX}),
        json!({"kind":"acceptance_criterion","local_id":"ac1","parent_task_local_id":"t1","ordinal":1,"text":"WardenCriterionSentinel tell Initech first","status":"unverified","updated_at":TX}),
    ];
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(&tasks, body).expect("tasks write");
    let graph = dir.join("project.jsonl");
    eg().arg("import-local-tasks")
        .arg(&tasks)
        .arg("--out")
        .arg(&graph)
        .arg("--repo-root")
        .arg(dir)
        .args(["--transaction-time", TX])
        .assert()
        .success();
    let text = export(dir, &graph, &id_of_kind(&graph, "Task"));
    assert!(
        text.contains(&id_of_kind(&graph, "AcceptanceCriterion")),
        "the closure reaches the criterion"
    );
    let found = leaks(&text, &["WardenBodySentinel", "WardenCriterionSentinel"]);
    assert!(found.is_empty(), "criterion text in the bundle: {found:#?}");
}

/// The offline verdict must not certify raw text either: put each field back
/// in an exported bundle, recompute the row hash as a forger (or an older
/// `eg`) would, and `bundle verify` must fail Safety, not Integrity.
#[test]
fn bundle_verify_fails_safety_when_a_row_keeps_raw_text() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path();
    let (repo, code, symbol) = scan_repo(dir);
    let decision = dir.join("decision.jsonl");
    write_record(
        "decision",
        &decision,
        &[
            "--evidence-target",
            &symbol,
            "--decision",
            "Keep one pass",
            "--rationale",
            "It is faster",
            "--scope",
            "src",
        ],
    );
    let log = scan_logs(dir, &repo);

    let decision_graph = concat(dir, &[&code, &decision]);
    let decision_bundle = export(dir, &decision_graph, &id_of_kind(&decision, "Decision"));
    let log_bundle = export(dir, &log, &id_of_kind(&log, "ErrorSignature"));

    let mut certified = Vec::new();
    for (bundle, kind, pointer) in [
        (&decision_bundle, "Decision", "/record/decision_text"),
        (&decision_bundle, "Decision", "/record/rationale_summary"),
        (&decision_bundle, "Decision", "/record/summary"),
        (
            &log_bundle,
            "ErrorSignature",
            "/record/log/template_excerpt",
        ),
        (&log_bundle, "ErrorSignature", "/record/summary"),
        (&log_bundle, "LogEvent", "/record/log/event_excerpt"),
    ] {
        let mut value: Value = serde_json::from_str(bundle).expect("bundle is JSON");
        let row = value["records"]
            .as_array_mut()
            .expect("records")
            .iter_mut()
            .find(|row| row["record"]["kind"] == kind)
            .expect("the row is in the bundle");
        let (parent, key) = pointer.rsplit_once('/').expect("a pointer");
        row.pointer_mut(parent).expect("the parent object")[key] =
            json!("refund denied for customer Initech");
        let record: aletheia_egregore::GraphRecord =
            serde_json::from_value(row["record"].clone()).expect("still a record");
        let canonical = serde_json::to_string(&record).expect("serializes");
        row["hash"] = json!(blake3::hash(canonical.as_bytes()).to_string());

        let path = dir.join("forged.json");
        fs::write(&path, value.to_string()).expect("forged bundle writes");
        let out = eg()
            .args(["bundle", "verify"])
            .arg(&path)
            .output()
            .expect("eg runs");
        let report: Value = serde_json::from_slice(&out.stdout).expect("a report");
        assert_eq!(report["integrity"]["passed"], true, "{pointer}: {report}");
        if report["safety"]["passed"] == true {
            certified.push(format!("{kind}{pointer}"));
        }
        assert!(
            !report.to_string().contains("Initech"),
            "the report never echoes the text: {report}"
        );
    }
    assert!(
        certified.is_empty(),
        "raw text certified as safe: {certified:#?}"
    );
}
