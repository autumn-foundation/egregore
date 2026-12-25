//! The partial read against the full read: the answer has to be the same text.

use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use serde_json::{Value, json};

use super::*;
use crate::{adapters::ingest_records, current_view::current_view};

const FILES: usize = 6;
const SYMBOLS: usize = 26;
const COMMITS: usize = 3;

fn code_id(kind: &str, number: usize) -> String {
    let kind = kind
        .bytes()
        .fold(0_usize, |sum, byte| sum * 31 + usize::from(byte));
    format!("{CODE_PREFIX}v1:{kind:032x}{number:032x}")
}

fn node(id: &str, kind: &str, extra: &Value) -> Value {
    let mut node = json!({
        "record_type": "node", "id": id, "kind": kind, "schema_version": 1,
        "summary": format!("{kind} {id}"),
    });
    for (key, value) in extra.as_object().expect("an object") {
        node[key] = value.clone();
    }
    node
}

fn edge(label: &str, source: &str, target: &str) -> Value {
    json!({
        "record_type": "edge", "id": format!("{CODE_PREFIX}v1:e:{label}:{source}:{target}"),
        "schema_version": 1, "label": label, "source": source, "target": target,
        "summary": label,
    })
}

fn at_commit(mut record: Value, commit: usize) -> Value {
    let day = commit + 1;
    record["temporal"] = json!({
        "valid_time": format!("2026-01-0{day}T00:00:00Z"),
        "observed_at": format!("2026-01-0{day}T00:00:00Z"),
        "git_commit": sha(commit),
        "git_parent_commits": if commit == 0 { vec![] } else { vec![sha(commit - 1)] },
    });
    record
}

/// The ID of a record outside the code graph.
fn other_id(prefix: &str, number: usize) -> String {
    format!("{prefix}:{number:064x}")
}

fn sha(commit: usize) -> String {
    format!("{:040x}", commit + 0xabc)
}

fn symbol_name(number: usize) -> String {
    // Some names repeat, and some are the tail of a longer one.
    match number % 5 {
        0 => format!("m{}::shared", number % 2),
        1 => format!("f{number}"),
        _ => format!("m{}::f{number}", number % 3),
    }
}

/// A store's records in write order: code of two repositories, some of it
/// stamped with commits, some written again, some deleted; and tasks,
/// failures, observations and log signatures that name it.
#[allow(clippy::too_many_lines)]
fn random_records(rng: &mut StdRng) -> Vec<GraphRecord> {
    let mut code = Vec::new();
    let repos = [code_id("repo", 0), code_id("repo", 1)];
    let modules: Vec<String> = (0..FILES).map(|m| code_id("module", m)).collect();
    let files: Vec<String> = (0..FILES).map(|f| code_id("file", f)).collect();
    let symbols: Vec<String> = (0..SYMBOLS).map(|s| code_id("symbol", s)).collect();
    let imports: Vec<String> = (0..FILES * 2).map(|i| code_id("import", i)).collect();
    let stamped = rng.gen_bool(0.5);
    for (number, file) in files.iter().enumerate() {
        let path = format!("src/f{number}.rs");
        code.push(node(file, "File", &json!({ "repo_relative_path": path })));
        code.push(edge("CONTAINS", &repos[number % 2], file));
        code.push(node(
            &modules[number],
            "Module",
            &json!({ "name": format!("m{number}"), "repo_relative_path": path }),
        ));
        code.push(edge("CONTAINS", file, &modules[number]));
    }
    for (number, import) in imports.iter().enumerate() {
        let file = number % FILES;
        let name = format!("crate::{}", symbol_name(rng.gen_range(0..SYMBOLS)));
        code.push(node(
            import,
            "Import",
            &json!({ "name": name, "repo_relative_path": format!("src/f{file}.rs") }),
        ));
        code.push(edge("IMPORTS", &files[file], import));
    }
    for (number, symbol) in symbols.iter().enumerate() {
        let file = rng.gen_range(0..FILES);
        let role = if number % 6 == 0 {
            "test"
        } else {
            "production"
        };
        code.push(node(
            symbol,
            "Symbol",
            &json!({
                "name": symbol_name(number), "role": role,
                "repo_relative_path": format!("src/f{file}.rs"),
                "span": { "start_byte": 0, "end_byte": 9, "start_line": number, "end_line": number },
            }),
        ));
        let parent = [&files[file], &modules[file]]
            .choose(rng)
            .copied()
            .expect("two");
        code.push(edge("DEFINES", parent, symbol));
    }
    for _ in 0..SYMBOLS {
        let label = [
            "CALLS",
            "CALLS",
            "CALLS",
            "REFERENCES",
            "IMPLEMENTS",
            "CONSTRUCTS",
            "IMPORTS",
        ]
        .choose(rng)
        .copied()
        .expect("labels");
        let source = symbols.choose(rng).expect("symbols");
        let target = symbols.choose(rng).expect("symbols");
        let mut edge = edge(label, source, target);
        if label == "CALLS" {
            edge["resolution"] = json!(["resolved", "ambiguous"].choose(rng).expect("two"));
        }
        code.push(edge);
    }
    // A chain of calls up to a test: longer than most walks from its foot.
    for number in 1..6 {
        let mut call = edge("CALLS", &symbols[number + 1], &symbols[number]);
        call["resolution"] = json!("resolved");
        code.push(call);
    }

    let mut records: Vec<Value> = repos
        .iter()
        .map(|repo| node(repo, "Repository", &json!({ "name": repo })))
        .collect();
    if stamped {
        // The commits are of one repository, or of both.
        let owners = rng.gen_range(1..=2);
        for commit in 0..COMMITS {
            for (number, repo) in repos.iter().take(owners).enumerate() {
                let id = code_id("commit", commit * 2 + number);
                records.push(at_commit(node(&id, "Commit", &json!({})), commit));
                records.push(at_commit(edge("CONTAINS", repo, &id), commit));
            }
            for record in &code {
                // An edge needs both of its ends, so nodes are always there.
                if record["record_type"] == "node" || rng.gen_bool(0.8) {
                    records.push(at_commit(record.clone(), commit));
                }
            }
        }
    }
    if !stamped || rng.gen_bool(0.3) {
        records.extend(code.iter().cloned());
    }

    let all_code: Vec<&String> = files.iter().chain(&symbols).chain(&modules).collect();
    let mut tasks: Vec<String> = Vec::new();
    for number in 0..14 {
        let (kind, extra) = [
            ("Task", json!({ "title": "a task", "status": "open", "transaction_time": "2026-12-07T00:00:00Z" })),
            ("Failure", json!({ "observed_at": "2026-12-07T00:00:00Z" })),
            ("Observation", json!({ "observed_at": "2026-12-08T00:00:00Z" })),
            ("ErrorSignature", json!({ "schema_version": 3 })),
        ]
        .choose(rng)
        .cloned()
        .expect("kinds");
        let prefix = if kind == "Task" {
            "project:v1"
        } else {
            "agent:v1"
        };
        let id = other_id(prefix, number);
        let mut extra = extra;
        // An evidence link that no edge repeats, and one to code that is gone.
        if prefix == "agent:v1" && kind != "ErrorSignature" && rng.gen_bool(0.5) {
            let known = all_code.choose(rng).copied().expect("code").clone();
            let target = [known, code_id("symbol", 999)]
                .choose_weighted(rng, |id| if id.ends_with('7') { 1 } else { 4 })
                .expect("two")
                .clone();
            extra["evidence_links"] = json!([{
                "target_record_id": target, "target_domain": "codegraph",
                "relation": "MENTIONS_SYMBOL", "confidence": "high",
            }]);
        }
        records.push(node(&id, kind, &extra));
        for _ in 0..rng.gen_range(0..3) {
            let label = match kind {
                "ErrorSignature" => "FRAME_RESOLVES_TO",
                "Failure" => "FAILED_ON",
                _ => "MENTIONS_SYMBOL",
            };
            let mut link = edge(label, &id, all_code.choose(rng).expect("code"));
            link["id"] = json!(format!(
                "{prefix}:e:{number}:{}",
                rng.gen_range(0..u32::MAX)
            ));
            if label == "FRAME_RESOLVES_TO" {
                link["frame_resolution"] = json!("resolved");
                link["frame_index"] = json!(0);
                link["schema_version"] = json!(3);
            }
            records.push(link);
        }
        if kind == "Task" {
            tasks.push(id);
        } else if kind != "ErrorSignature"
            && let Some(task) = tasks.choose(rng)
        {
            let mut link = edge("REFERENCES_TASK", &id, task);
            link["id"] = json!(format!("{prefix}:e:{number}:task"));
            records.push(link);
        }
    }
    // An embedded store has a vector node for each symbol.
    for number in 0..SYMBOLS {
        let id = other_id("semantic:v1", number);
        records.push(node(&id, "EmbeddingVector", &json!({})));
    }
    // Deletions, and some records that come back.
    for number in 0..rng.gen_range(0..6) {
        let victim = records
            .iter()
            .filter(|record| record["kind"] != "Repository" && record["record_type"] != "tombstone")
            .collect::<Vec<_>>()
            .choose(rng)
            .copied()
            .expect("records")
            .clone();
        records.push(json!({
            "record_type": "tombstone", "id": format!("{CODE_PREFIX}v1:t:{number}"),
            "schema_version": 1, "deleted_id": victim["id"], "summary": "gone",
        }));
        if rng.gen_bool(0.4) {
            records.push(victim);
        }
    }
    records
        .into_iter()
        .map(|record| serde_json::from_value(record).expect("a record"))
        .collect()
}

/// The questions that the tools ask about a handle, and their answers.
const TOOLS: [&str; 5] = [
    "blast_radius",
    "symbol_context",
    "candidate",
    "task_evidence",
    "failure_history",
];

fn question<'q>(tool: &str, handle: &'q str, depth: usize) -> Question<'q> {
    match tool {
        "blast_radius" => Question::BlastRadius { handle, depth },
        _ => Question::Evidence { handle },
    }
}

fn answer(
    tool: &str,
    records: Vec<GraphRecord>,
    handle: &str,
    depth: usize,
    repo: Option<&str>,
) -> String {
    use crate::mcp;
    let records = current_view(records);
    match tool {
        "blast_radius" => mcp::tool_blast_radius_from_records(
            &records,
            Some(handle),
            None,
            Some(u64::try_from(depth).expect("small")),
            repo,
        ),
        "symbol_context" => {
            mcp::tool_symbol_context_from_records_with_candidate(&records, handle, None)
        }
        "candidate" => {
            mcp::tool_symbol_context_from_records_with_candidate(&records, "", Some(handle))
        }
        "task_evidence" => mcp::tool_task_evidence_from_records(&records, handle),
        "failure_history" => mcp::tool_failure_history_from_records(&records, handle),
        other => panic!("{other} is not a tool"),
    }
    .to_string()
}

const fn is_vector(record: &GraphRecord) -> bool {
    matches!(
        record,
        GraphRecord::Node {
            kind: NodeKind::EmbeddingVector,
            ..
        }
    )
}

#[test]
fn a_partial_read_answers_as_a_full_read_does() {
    let mut answered: BTreeMap<&str, usize> = BTreeMap::new();
    let mut smaller = 0;
    let rounds = 8;
    for seed in 0..rounds {
        let mut rng = StdRng::seed_from_u64(seed);
        let written = random_records(&mut rng);
        let dir = tempfile::tempdir().expect("temp dir");
        let mut sink = EmbeddedAletheiaSink::open_unleased(dir.path()).expect("the store opens");
        let report = ingest_records(&written, &mut sink);
        // The store refuses a link that names no commit when its target has
        // versions at several. Everything else is written.
        assert!(
            report.failed < written.len() / 10,
            "seed {seed}: {report:?}"
        );
        let full = sink.read_all_records_physical().expect("a full read");

        let mut handles: Vec<String> = (0..FILES).map(|f| format!("src/f{f}.rs")).collect();
        handles.extend((0..SYMBOLS).map(symbol_name));
        handles.extend((0..SYMBOLS).step_by(4).map(|s| code_id("symbol", s)));
        handles.extend(["shared", "f7", "nothing"].map(str::to_owned));
        handles.push(code_id("module", 2));
        handles.push(code_id("repo", 0));
        let mut asked: Vec<(&str, String)> = Vec::new();
        for tool in TOOLS {
            for handle in handles.choose_multiple(&mut rng, 10) {
                asked.push((tool, handle.clone()));
            }
            asked.push((tool, symbol_name(1)));
        }
        for number in 0..14 {
            asked.push(("task_evidence", other_id("project:v1", number)));
            asked.push(("failure_history", other_id("project:v1", number)));
        }
        for number in 0..SYMBOLS {
            let line = format!("src/f{}.rs:{number}-{number}", rng.gen_range(0..FILES));
            asked.push(("candidate", line));
            asked.push(("candidate", code_id("symbol", number)));
        }
        for (tool, handle) in &asked {
            let depth = rng.gen_range(1..=5);
            let part = sink
                .reach(question(tool, handle, depth))
                .and_then(|reach| sink.read_reach(&reach))
                .expect("a partial read");
            if part.len() < full.len() {
                smaller += 1;
                assert!(!part.iter().any(is_vector), "a vector node is read");
            }
            let repo = rng.gen_bool(0.2).then(|| code_id("repo", 1));
            let expected = answer(tool, full.clone(), handle, depth, repo.as_deref());
            assert_eq!(
                answer(tool, part, handle, depth, repo.as_deref()),
                expected,
                "seed {seed}, {tool} of {handle}, depth {depth}"
            );
            if expected.contains("\"ok\":true") {
                *answered.entry(*tool).or_insert(0) += 1;
            }
        }
    }
    for tool in TOOLS {
        let count = answered.get(tool).copied().unwrap_or(0);
        assert!(count > 20, "only {count} handles of {tool} had an answer");
    }
    assert!(smaller > 200, "only {smaller} reads were partial");
}
