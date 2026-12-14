//! Regression tests for issue #591: an imported Claude Code transcript must not
//! let an agent certify its own claim with its own shell command.
//!
//! Before the fix `eg import-claude-code` minted a `verification:v1:`
//! `CommandRun` for every `Bash` call, so `echo hello` (exit 0) made the
//! session `verified` and backed an agent `Observation` through
//! `eg query memory --verified-only`. The importer now mints that `CommandRun`
//! under `agent_memory:v1:`, which the trust gate never counts as evidence.

#![allow(missing_docs)]

use std::{fs, path::Path};

use aletheia_egregore::claude_code::{ImportOptions, import_claude_code};
use aletheia_egregore::ir::{GraphRecord, NodeKind};
use assert_cmd::Command;

fn egregore() -> Command {
    Command::cargo_bin("egregore").expect("binary should run")
}

/// One `Bash` call, `echo hello`, that succeeded.
const ECHO_TRANSCRIPT: &str = concat!(
    r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"say hello"}]},"timestamp":"2025-01-01T00:00:00Z","session_id":"sess_591"}"#,
    "\n",
    r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_b1","name":"Bash","input":{"command":"echo hello"}}]},"timestamp":"2025-01-01T00:00:01Z","session_id":"sess_591"}"#,
    "\n",
    r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_b1","content":[{"type":"text","text":"hello"}],"is_error":false}]},"timestamp":"2025-01-01T00:00:02Z","session_id":"sess_591"}"#,
    "\n",
);

fn write_transcript(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("t.jsonl");
    fs::write(&path, ECHO_TRANSCRIPT).expect("write transcript");
    path
}

fn node_ids_of_kind(records: &[GraphRecord], target: NodeKind) -> Vec<String> {
    records
        .iter()
        .filter_map(|r| match r {
            GraphRecord::Node { id, kind, .. } if *kind == target => Some(id.clone()),
            _ => None,
        })
        .collect()
}

fn run(args: &[&str]) -> (i32, String, String) {
    let output = egregore().args(args).output().expect("egregore runs");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8(output.stdout).expect("utf8"),
        String::from_utf8(output.stderr).expect("utf8"),
    )
}

#[test]
fn transcript_command_run_is_minted_in_agent_memory() {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = write_transcript(temp.path());
    let graph = import_claude_code(&path, &ImportOptions::passthrough()).expect("import");
    let records = graph.records();

    let runs = node_ids_of_kind(records, NodeKind::CommandRun);
    assert_eq!(runs.len(), 1, "one CommandRun for one Bash call");
    let run_id = &runs[0];
    assert!(
        run_id.starts_with("agent_memory:v1:"),
        "transcript CommandRun must not be verification-domain: {run_id}"
    );
    let GraphRecord::Node {
        domain,
        schema_version,
        ..
    } = records
        .iter()
        .find(|r| r.id() == run_id)
        .expect("CommandRun record")
    else {
        unreachable!("CommandRun is a node");
    };
    assert_eq!(domain.as_deref(), Some("agent_memory"));
    assert_eq!(
        *schema_version,
        aletheia_egregore::ir::AGENT_MEMORY_SCHEMA_VERSION
    );

    // The ToolCall still points at it, by field and by PRODUCED_EVIDENCE edge.
    let tool_call = records
        .iter()
        .find(|r| {
            matches!(
                r,
                GraphRecord::Node {
                    kind: NodeKind::ToolCall,
                    ..
                }
            )
        })
        .expect("ToolCall");
    let GraphRecord::Node {
        produced_evidence_id,
        ..
    } = tool_call
    else {
        unreachable!("ToolCall is a node");
    };
    assert_eq!(produced_evidence_id.as_deref(), Some(run_id.as_str()));
    assert!(records.iter().any(|r| matches!(
        r,
        GraphRecord::Edge { label, target, .. }
            if label.as_str() == "PRODUCED_EVIDENCE" && target == run_id
    )));

    // `echo` is not a test command, so nothing verification-domain is minted.
    assert!(
        !records.iter().any(|r| r.id().starts_with("verification:")),
        "a non-test transcript command must mint no verification-domain record"
    );
}

/// The full reproduction from issue #591, end to end through the CLI.
#[test]
fn echo_in_a_transcript_cannot_certify_the_agents_claim() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path();
    let transcript = write_transcript(dir);
    let g = dir.join("g.jsonl");
    let (code, _out, err) = run(&[
        "import-claude-code",
        transcript.to_str().expect("utf8 path"),
        "--out",
        g.to_str().expect("utf8 path"),
    ]);
    assert_eq!(code, 0, "import failed: {err}");

    let text = fs::read_to_string(&g).expect("read graph");
    let records: Vec<GraphRecord> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("record"))
        .collect();
    let session_id = node_ids_of_kind(&records, NodeKind::AgentSession)
        .pop()
        .expect("AgentSession");
    let run_id = node_ids_of_kind(&records, NodeKind::CommandRun)
        .pop()
        .expect("CommandRun");

    // The session is not `verified` on the strength of `echo hello`.
    let (code, out, err) = run(&[
        "query",
        "session",
        &session_id,
        "--graph",
        g.to_str().expect("utf8 path"),
    ]);
    assert_eq!(code, 0, "query session failed: {err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).expect("session JSON");
    assert_eq!(v["verification_status"], "unverified", "{out}");
    assert!(
        !out.contains("\"outcome\":\"passing\""),
        "no passing verification evidence expected: {out}"
    );

    // The agent's claim citing its own `echo` run never survives --verified-only,
    // whichever evidence domain the claim names.
    for evidence_domain in ["verification", "agent_memory"] {
        let o = dir.join(format!("o-{evidence_domain}.jsonl"));
        let (code, _out, _err) = run(&[
            "write",
            "observation",
            "--agent-id",
            "a1",
            "--session-id",
            "s",
            "--observed-at",
            "2025-01-01T00:00:03Z",
            "--source-handle",
            "t.jsonl",
            "--text",
            "All tests pass",
            "--evidence-target",
            &run_id,
            "--evidence-domain",
            evidence_domain,
            "--out",
            o.to_str().expect("utf8 path"),
        ]);
        if code != 0 {
            // Refusing to write the self-citation at all also closes the hole.
            continue;
        }
        let written = fs::read_to_string(&o).expect("read observation");
        let claim_id = written
            .lines()
            .filter_map(|l| serde_json::from_str::<GraphRecord>(l).ok())
            .find(|r| {
                matches!(
                    r,
                    GraphRecord::Node {
                        kind: NodeKind::Observation,
                        ..
                    }
                )
            })
            .map(|r| r.id().to_owned())
            .expect("Observation written");
        let all = dir.join(format!("all-{evidence_domain}.jsonl"));
        fs::write(&all, format!("{text}{written}")).expect("write combined graph");

        let (code, out, _err) = run(&[
            "query",
            "memory",
            &claim_id,
            "--graph",
            all.to_str().expect("utf8 path"),
            "--verified-only",
        ]);
        assert!(
            !out.contains("\"agent_verified\""),
            "claim must not be agent_verified (domain {evidence_domain}, exit {code}): {out}"
        );
        assert!(
            !out.contains("\"verification_evidence\":[{"),
            "the echo run must not back the claim (domain {evidence_domain}): {out}"
        );
    }
}
