//! MCP tool I/O contract freeze — issue #194.
//!
//! RED phase: these tests pin the frozen contract. They fail (compile-time,
//! missing `mcp_contract` module) until the contract module publishes the
//! per-tool JSON Schemas and the server advertises `mcp_contract_version`.
//!
//! Conformance rule: 100% of `eg mcp` tool success responses validate against
//! their published per-tool schema, and `mcp_contract_version` changes only
//! when a documented breaking-change class is introduced (see
//! `docs/schema/mcp.md`).

#![allow(missing_docs)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::too_many_lines)]
#![cfg(feature = "embedded-aletheiadb")]

use std::path::Path;
use std::process::Command;

use aletheia_egregore::{
    ir::{GraphRecord, NodeKind},
    mcp::EgregoreMcpServer,
    mcp_contract::{MCP_CONTRACT_TOOLS, MCP_CONTRACT_VERSION, error_schema, response_schema},
};
use rmcp::ServerHandler as _;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::Extensions;
use serde_json::{Value, json};
use tempfile::TempDir;

// ── Fixtures ──────────────────────────────────────────────────────────────────

const LIB: &str = "pub fn build() {}\npub fn alpha() {\n    beta();\n}\npub fn beta() {}\n";

/// A repository, and its store with a claim, a failure, a task and spans.
struct Fixture {
    repo: TempDir,
    store: TempDir,
}

fn run(program: &str, at: &Path, args: &[&str]) {
    let done = Command::new(program).current_dir(at).args(args).output();
    let done = done.expect("the program starts");
    assert!(done.status.success(), "{args:?}: {done:?}");
}

/// Two hours of one span signature, as `span-rollup/1` lines.
fn spans() -> String {
    let hours = [("2026-12-13T22:00:00Z", 1), ("2026-12-13T23:00:00Z", 0)];
    let line = |(hour, errors)| {
        json!({
            "format": "span-rollup/1", "service": "app", "name": "work",
            "code": {"path": "src/lib.rs", "line": 4}, "hour": hour,
            "count": 10, "errors": errors, "p50_us": 4, "p95_us": 900, "max_us": 900,
            "histogram": {"base_us": 1, "counts": [[2, 9], [9, 1]]},
        })
        .to_string()
    };
    hours.map(line).join("\n")
}

const TASKS: &str = r#"{"kind":"header","schema_version":1,"project_slug":"demo","created_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"fix","title":"Freeze the contract","status":"open","priority":"normal","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}
"#;

/// Calls a tool with JSON arguments. A write also takes the `extensions` of
/// its request.
macro_rules! call {
    ($server:expr, $tool:ident, $args:tt) => {
        call!($server, $tool, $args,)
    };
    ($server:expr, $tool:ident, $args:tt, $($more:expr)?) => {{
        let args = serde_json::from_value(json!($args)).expect("arguments of the tool");
        let answer = $server.$tool(Parameters(args) $(, $more)?);
        serde_json::from_str::<Value>(&answer).expect("a JSON answer")
    }};
}

impl Fixture {
    fn new() -> Self {
        let (repo, store) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let root = repo.path();
        let files = [
            ("src/lib.rs", LIB),
            ("src/main.rs", "pub fn build() {}\nfn main() {}\n"),
            (".egregore/tasks/demo.jsonl", TASKS),
            ("spans.jsonl", &spans()),
        ];
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        run("git", root, &["init", "-q"]);
        run("git", root, &["add", "src"]);
        let me = ["-c", "user.name=t", "-c", "user.email=t@t"];
        run("git", root, &[&me[..], &["commit", "-qm", "one"]].concat());
        let eg = env!("CARGO_BIN_EXE_eg");
        let dir = store.path().to_str().unwrap();
        run(eg, root, &["init", ".", "--data-dir", dir]);
        let tasks = ["import-local-tasks", ".egregore/tasks/demo.jsonl"];
        run(eg, root, &[&tasks[..], &["--out", "tasks.graph"]].concat());
        run(
            eg,
            root,
            &[
                "import",
                "span-rollups",
                "spans.jsonl",
                "--out",
                "spans.graph",
            ],
        );
        for graph in ["tasks.graph", "spans.graph"] {
            let to = ["--adapter", "embedded", "--data-dir", dir];
            run(eg, root, &[&["ingest", graph][..], &to].concat());
        }
        Self { repo, store }
    }

    fn server(&self) -> EgregoreMcpServer {
        EgregoreMcpServer::new(self.store.path().to_owned())
            .with_repo_path(self.repo.path().to_owned())
    }
}

/// The arguments of a claim about a record.
fn claim(about: &Value) -> Value {
    json!({
        "agent_id": "ann", "agent_kind": "claude-code", "session_id": "s1",
        "observed_at": "2026-12-30T10:00:00Z", "source_handle": "chat:1",
        "text": "alpha is slow", "confidence": 0.9,
        "evidence": [{ "target_record_id": about, "target_domain": "codegraph" }],
    })
}

// ── Schema validation helper ────────────────────────────────────────────────

pub fn assert_valid(schema: &Value, instance: &Value, what: &str) {
    let validator =
        jsonschema::validator_for(schema).expect("published schema must be a valid JSON Schema");
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|e| e.to_string())
        .collect();
    assert!(
        errors.is_empty(),
        "{what} failed schema validation:\n  - {}\ninstance: {instance}",
        errors.join("\n  - ")
    );
}

fn assert_invalid(schema: &Value, instance: &Value, what: &str) {
    let validator =
        jsonschema::validator_for(schema).expect("published schema must be a valid JSON Schema");
    assert!(
        !validator.is_valid(instance),
        "{what}: schema unexpectedly accepted {instance}"
    );
}

// ── AC: contract version advertisement ──────────────────────────────────────

/// The server must advertise `mcp_contract_version` in its server info so a
/// connected agent can read it without inspecting source (no tool call and no
/// store needed — it rides on MCP `initialize`).
#[test]
fn contract_version_is_advertised_in_server_info() {
    let server = EgregoreMcpServer::new(Path::new(".").to_path_buf());
    let info = server.get_info();
    let instructions = info.instructions.as_deref().unwrap_or_default();
    let marker = format!("mcp_contract_version={MCP_CONTRACT_VERSION}");
    assert!(
        instructions.contains(&marker),
        "server instructions must advertise `{marker}`; got: {instructions}"
    );
}

/// `mcp_contract_version` is its own counter: distinct from the rmcp protocol
/// version negotiated in `initialize` and from record `schema_version`.
#[test]
fn contract_version_is_distinct_from_protocol_and_record_versions() {
    // It is a plain integer counter, not a semver triple like the crate /
    // protocol version — a bump means exactly one thing: a breaking-change
    // class landed in a tool payload.
    assert_ne!(
        MCP_CONTRACT_VERSION.to_string(),
        env!("CARGO_PKG_VERSION"),
        "mcp_contract_version must not track the crate/protocol version"
    );
    assert_eq!(
        MCP_CONTRACT_VERSION, 1,
        "contract starts at 1; a bump requires a documented breaking-change class"
    );
}

// ── AC: published schemas ───────────────────────────────────────────────────

/// Every shipped tool has a published success-response schema, and unknown
/// tool names resolve to nothing (no silent default schema).
#[test]
fn every_shipped_tool_has_a_published_schema() {
    assert_eq!(
        MCP_CONTRACT_TOOLS,
        [
            "inspect_store",
            "symbol_context",
            "task_evidence",
            "store_freshness",
            "failure_history",
            "record_observation",
            "search_code",
            "symbol_at",
            "blast_radius",
            "browse_nodes",
            "node_neighbors",
            "hot_paths",
            "query",
            "record_failure",
            "record_decision"
        ],
        "contract covers exactly the shipped tools in registration order"
    );
    for tool in MCP_CONTRACT_TOOLS {
        assert!(
            response_schema(tool).is_some(),
            "shipped tool `{tool}` must have a published success-response schema"
        );
    }
    assert!(
        response_schema("no_such_tool").is_none(),
        "unknown tool names must not resolve to a schema"
    );
}

/// The error envelope has a published schema of its own.
#[test]
fn error_envelope_has_a_published_schema() {
    let schema = error_schema();
    assert_eq!(schema["type"], Value::from("object"));
    assert!(schema["properties"]["error"].is_object());
}

// ── AC: conformance — success payloads ──────────────────────────────────────

/// The validator is not vacuous: it must reject a payload that violates the
/// schema, so a green conformance run means something.
#[test]
fn schema_validator_rejects_malformed_payloads() {
    let schema = response_schema("inspect_store").expect("schema must exist");
    assert_invalid(
        &schema,
        &serde_json::json!({"ok": "yes", "records": "many"}),
        "inspect_store schema",
    );
    assert_invalid(
        &schema,
        &serde_json::json!({"ok": true}),
        "inspect_store schema (missing required fields)",
    );
}

/// Every read and write tool, over a real store.
#[test]
fn each_success_conforms_to_its_published_schema() {
    let fixture = Fixture::new();
    let server = fixture.server();
    let context = call!(server, symbol_context, {"symbol_name": "alpha"});
    let id = context["source_facts"][0]["record_id"].clone();
    assert!(id.is_string(), "{context}");
    let git = Command::new("git")
        .current_dir(fixture.repo.path())
        .args(["rev-parse", "HEAD"])
        .output();
    let head = String::from_utf8(git.expect("git runs").stdout).expect("a SHA");
    let head = head.trim();
    let mut failure = claim(&id);
    failure["failure_kind"] = json!("command_failure");
    failure["failed_on"] = json!([id]);
    let mut decision = claim(&id);
    decision["decision_text"] = json!("keep beta");
    decision["rationale_summary"] = json!("beta is enough");
    decision["scope"] = json!("repository");
    let records = crate::stored::records(fixture.store.path());
    let is_task = |record: &&GraphRecord| {
        matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::Task,
                ..
            }
        )
    };
    let handle = records.iter().find(is_task).expect("a task").id();
    let answers = [
        (
            "record_observation",
            call!(server, record_observation, (claim(&id)), Extensions::new()),
        ),
        (
            "record_failure",
            call!(server, record_failure, failure, Extensions::new()),
        ),
        (
            "record_decision",
            call!(server, record_decision, decision, Extensions::new()),
        ),
        ("inspect_store", call!(server, inspect_store, {})),
        (
            "symbol_context",
            call!(server, symbol_context, {"symbol_name": "alpha"}),
        ),
        (
            "task_evidence",
            call!(server, task_evidence, {"id_or_handle": handle}),
        ),
        ("store_freshness", call!(server, store_freshness, {})),
        (
            "failure_history",
            call!(server, failure_history, {"handle": "alpha"}),
        ),
        (
            "failure_history",
            call!(server, failure_history, {"handle": "beta"}),
        ),
        (
            "symbol_at",
            call!(server, symbol_at, {"symbol_name": "alpha", "commit": head}),
        ),
        (
            "blast_radius",
            call!(server, blast_radius, {"handle": "beta"}),
        ),
        ("browse_nodes", call!(server, browse_nodes, {})),
        ("node_neighbors", call!(server, node_neighbors, {"id": id})),
        ("hot_paths", call!(server, hot_paths, {})),
        ("query", call!(server, query, {})),
    ];
    for (tool, answer) in answers {
        assert_eq!(answer["ok"], json!(true), "{tool}: {answer}");
        let schema = response_schema(tool).expect("schema must exist");
        assert_valid(&schema, &answer, tool);
    }
}

// ── AC: conformance — error and empty results ───────────────────────────────

/// An agent tells "nothing has that name" (`no_match`) from a missing store and
/// from its own mistake. All of them share one stable envelope.
#[test]
fn each_error_conforms_to_the_published_error_schema() {
    let fixture = Fixture::new();
    let server = fixture.server();
    let nobody = "project:v1:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
    let nowhere = EgregoreMcpServer::new(fixture.repo.path().join("no-store"));
    let answers = [
        (
            "no_match",
            call!(server, symbol_context, {"symbol_name": "nothing"}),
        ),
        (
            "ambiguous_symbol",
            call!(server, symbol_context, {"symbol_name": "build"}),
        ),
        (
            "missing_argument",
            call!(server, symbol_context, {"symbol_name": ""}),
        ),
        (
            "no_match",
            call!(server, task_evidence, {"id_or_handle": nobody}),
        ),
        (
            "no_match",
            call!(server, failure_history, {"handle": "nothing"}),
        ),
        (
            "no_match",
            call!(server, node_neighbors, {"id": "no-such-id"}),
        ),
        (
            "invalid_sort",
            call!(server, hot_paths, {"sort": "slowest"}),
        ),
        (
            "malformed_range",
            call!(server, hot_paths, {"range": "abc"}),
        ),
        ("invalid_limit", call!(server, hot_paths, {"limit": 0})),
        (
            "invalid_hours",
            call!(server, hot_paths, {"hours": u64::MAX}),
        ),
        (
            "store_not_found",
            call!(nowhere, symbol_context, {"symbol_name": "alpha"}),
        ),
    ];
    for (code, answer) in answers {
        assert_eq!(answer["ok"], json!(false), "{answer}");
        assert_eq!(answer["error"]["code"], json!(code), "{answer}");
        assert_valid(&error_schema(), &answer, code);
    }
}

// ── AC: published schema files ──────────────────────────────────────────────

/// The schemas are published as checked-in files under `docs/schema/mcp/`
/// (generated by `cargo run --example gen_mcp_schemas`) so agent clients that
/// cannot call into Rust still get the machine-readable contract. These files
/// must never drift from the registered schemas: the Rust functions in
/// `mcp_contract` are the single source of truth.
#[test]
fn published_schema_files_match_registered_schemas() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/schema/mcp");
    for tool in MCP_CONTRACT_TOOLS {
        let path = dir.join(format!("{tool}.schema.json"));
        let file_contents = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("published schema file missing: {}: {e}", path.display()));
        let from_file: Value = serde_json::from_str(&file_contents)
            .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()));
        let registered = response_schema(tool).expect("shipped tool must have a schema");
        assert_eq!(
            from_file, registered,
            "checked-in {tool}.schema.json drifted from mcp_contract::response_schema"
        );
    }
    let path = dir.join("error.schema.json");
    let file_contents = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("published schema file missing: {}: {e}", path.display()));
    let from_file: Value = serde_json::from_str(&file_contents)
        .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()));
    assert_eq!(
        from_file,
        error_schema(),
        "checked-in error.schema.json drifted from mcp_contract::error_schema"
    );
}
