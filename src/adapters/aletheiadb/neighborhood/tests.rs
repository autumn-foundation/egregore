//! The partial read against the full read: the answer has to be the same text.

use rand::{
    Rng, SeedableRng,
    rngs::StdRng,
    seq::{IteratorRandom, SliceRandom},
};
use serde_json::{Value, json};

use super::*;
use crate::{
    adapters::{aletheiadb::versions::tests as versions, ingest_records},
    cli::blast_radius::{parse_range, range_anchors},
    current_view::current_view,
    explore::{BrowseQuery, Explorer, ListedPage},
    feed_formats::import_span_rollups,
    history_delta::DeltaEncoder,
    mcp,
    repo_evict::eviction_tombstone_id,
};

const FILES: usize = 6;
const SYMBOLS: usize = 26;
const COMMITS: usize = 5;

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
    // Markers that no edge anchors: a file of the same path owns each.
    for number in 0..4 {
        let path = format!("src/f{}.rs", rng.gen_range(0..FILES + 1));
        let extra = json!({ "name": "macro", "repo_relative_path": path });
        code.push(node(&code_id("marker", number), "Diagnostic", &extra));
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
        if rng.gen_bool(0.6) {
            records[0]["source_snapshot"] = json!({
                "head": { "state": "commit", "sha": sha(COMMITS - 1) }, "dirty": false,
                "repository_id": repos[0], "scanned_at": "2026-01-09T00:00:00Z",
            });
        }
        let mut chain = (owners == 1 && rng.gen_bool(0.75)).then(DeltaEncoder::new);
        let mut bodies: BTreeMap<String, usize> = BTreeMap::new();
        for commit in 0..COMMITS {
            let mut batch = Vec::new();
            for (number, repo) in repos.iter().take(owners).enumerate() {
                let id = code_id("commit", commit * 2 + number);
                let named = json!({ "name": sha(commit) });
                batch.push(at_commit(node(&id, "Commit", &named), commit));
                batch.push(at_commit(edge("CONTAINS", repo, &id), commit));
                if commit > 0 {
                    let parent = code_id("commit", (commit - 1) * 2 + number);
                    batch.push(at_commit(edge("PARENT_OF", &parent, &id), commit));
                }
            }
            let gone: BTreeSet<&String> = symbols.iter().filter(|_| rng.gen_bool(0.1)).collect();
            for record in &code {
                let mut record = record.clone();
                // An edge needs both of its ends.
                let is_gone = |key: &str| {
                    gone.iter()
                        .any(|gone| record[key].as_str() == Some(gone.as_str()))
                };
                if is_gone("id") || is_gone("source") || is_gone("target") {
                    continue;
                }
                if record["record_type"] == "node" {
                    let id = record["id"].as_str().expect("an id").to_owned();
                    if rng.gen_bool(0.15) {
                        bodies.insert(id.clone(), commit);
                    }
                    if let Some(body) = bodies.get(&id) {
                        record["summary"] = json!(format!("{id} body {body}"));
                    }
                } else if rng.gen_bool(0.2) {
                    continue;
                }
                batch.push(at_commit(record, commit));
            }
            if let Some(chain) = &mut chain {
                let batch = batch
                    .into_iter()
                    .map(|record| serde_json::from_value(record).expect("a record"))
                    .collect();
                records.extend(
                    chain
                        .encode_commit(&sha(commit), batch)
                        .iter()
                        .map(|record| json!(record)),
                );
            } else {
                records.extend(batch);
            }
        }
    }
    if !stamped || rng.gen_bool(0.3) {
        records.extend(code.iter().cloned());
    }

    let all_code: Vec<&String> = files.iter().chain(&symbols).chain(&modules).collect();
    records.extend(random_claims(rng, &all_code));
    records.extend(random_spans(rng, &repos));
    // An embedded store has a vector node for each symbol.
    for number in 0..SYMBOLS {
        let id = other_id("semantic:v1", number);
        records.push(node(&id, "EmbeddingVector", &json!({})));
    }
    for number in 0..3 {
        records.extend(random_drift(rng, number, &symbols));
    }
    // Deletions, and some records that come back.
    let commits: BTreeSet<String> = (0..COMMITS * 2).map(|c| code_id("commit", c)).collect();
    for number in 0..rng.gen_range(0..6) {
        let victim = records
            .iter()
            .filter(|record| {
                // Only an evicted repository loses its commits.
                let commit = record["kind"] == "Commit"
                    || record["target"]
                        .as_str()
                        .is_some_and(|id| commits.contains(id));
                !commit && record["kind"] != "Repository" && record["record_type"] != "tombstone"
            })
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
    // Records of a repository that `eg forget-repo` evicted.
    if rng.gen_bool(0.5) {
        for victim in symbols.choose_multiple(rng, 3) {
            let (id, schema_version) = eviction_tombstone_id(victim);
            records.push(json!({
                "record_type": "tombstone", "id": id, "schema_version": schema_version,
                "deleted_id": victim, "summary": "evicted",
            }));
        }
    }
    records
        .into_iter()
        .map(|record| serde_json::from_value(record).expect("a record"))
        .collect()
}

/// Tasks, failures, observations and log signatures that name `all_code`.
fn random_claims(rng: &mut StdRng, all_code: &[&String]) -> Vec<Value> {
    let mut records = Vec::new();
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
    records
}

/// A replay of the history and the daemon give drift nodes different prefixes.
fn drift_id(number: usize) -> String {
    if number.is_multiple_of(2) {
        code_id("drift", number)
    } else {
        other_id("semantic:v1", number + 1000)
    }
}

/// A drift node about two symbols, with or without its edge.
fn random_drift(rng: &mut StdRng, number: usize, symbols: &[String]) -> Vec<Value> {
    let id = drift_id(number);
    let target = symbols.choose(rng).expect("symbols");
    let prior = symbols.choose(rng).expect("symbols");
    let mut drift = node(&id, "SemanticDrift", &json!({}));
    drift["semantic_drift"] = json!({
        "embedding_model": {
            "provider": "test", "name": "m", "version": "1", "dim": 2, "content_hash": "h",
        },
        "target_record_id": target, "prior_record_id": prior,
        "before_git_commit": sha(0), "after_git_commit": sha(1),
        "before_valid_time": "2026-01-01T00:00:00Z", "after_valid_time": "2026-01-02T00:00:00Z",
        "metric_kind": "cosine_distance", "score": 0.5, "selection_threshold": 0.1,
        "selection_basis": "threshold_only",
    });
    let mut records = vec![drift];
    if rng.gen_bool(0.5) {
        records.push(edge("DRIFTS_FROM", &id, target));
    }
    records
}

/// Span signatures of both repositories, some at a commit, with buckets.
fn random_spans(rng: &mut StdRng, repos: &[String; 2]) -> Vec<Value> {
    let mut spans = Vec::new();
    for repo in repos {
        let mut lines = String::new();
        for number in 0..5 {
            let mut line = json!({
                "format": "span-rollup/1", "service": "app", "name": format!("work {number}"),
                "hour": format!("2026-12-13T{:02}:00:00Z", rng.gen_range(0..24)),
                "count": number + 1, "p50_us": 10, "p95_us": 10, "max_us": 10,
                "histogram": { "base_us": 1, "counts": [[3, number + 1]] },
            });
            if rng.gen_bool(0.6) {
                line["revision"] = json!(sha(rng.gen_range(0..COMMITS)));
            }
            line["code"] = if rng.gen_bool(0.6) {
                let file = rng.gen_range(0..FILES);
                json!({ "path": format!("src/f{file}.rs"), "line": rng.gen_range(1..SYMBOLS) })
            } else {
                // A span finds a symbol by a whole name without a module.
                json!({ "function": symbol_name(rng.gen_range(0..SYMBOLS / 5) * 5 + 1) })
            };
            lines.push_str(&line.to_string());
            lines.push('\n');
        }
        let graph = import_span_rollups(&lines, repo).expect("spans");
        spans.extend(graph.records().iter().map(|record| json!(record)));
    }
    spans
}

/// One call of a tool.
#[derive(Debug, Clone)]
struct Call {
    tool: &'static str,
    handle: String,
    depth: usize,
    repo: Option<String>,
}

const TOOLS: [&str; 11] = [
    "blast_radius",
    "range",
    "symbol_context",
    "candidate",
    "task_evidence",
    "failure_history",
    "commit",
    "instant",
    "hot_paths",
    "browse_nodes",
    "node_neighbors",
];

fn read(sink: &EmbeddedAletheiaSink, question: Question<'_>) -> Vec<GraphRecord> {
    sink.reach(question)
        .and_then(|reach| sink.read_reach(&reach))
        .expect("a partial read")
}

impl Call {
    /// The part of the store that the daemon reads for the call.
    fn part(&self, sink: &EmbeddedAletheiaSink) -> Vec<GraphRecord> {
        let (handle, depth) = (self.handle.as_str(), self.depth);
        match self.tool {
            "blast_radius" => read(sink, Question::BlastRadius { handle, depth }),
            "range" => {
                let (base, head) = parse_range(handle).expect("a range");
                let changes = read(sink, Question::Changes { base, head });
                let changes = mcp::range_records(changes, base, head).expect("in the budget");
                let anchors = &range_anchors(&changes, base, head, self.repo.as_deref());
                read(
                    sink,
                    Question::RangeRadius {
                        base,
                        head,
                        anchors,
                        depth,
                    },
                )
            }
            "commit" | "instant" => {
                let name = handle.split_once(' ').expect("a name and a time").0;
                read(sink, Question::SymbolAt { name })
            }
            "hot_paths" => read(sink, Question::HotPaths),
            "node_neighbors" => read(sink, Question::Neighbors { id: handle }),
            _ => read(sink, Question::Evidence { handle }),
        }
    }

    /// The answer of the tool over `stored`.
    fn answer(&self, stored: Vec<GraphRecord>) -> Value {
        let handle = self.handle.as_str();
        let depth = Some(u64::try_from(self.depth).expect("small"));
        let repo = self.repo.as_deref();
        match self.tool {
            "range" => {
                let (base, head) = parse_range(handle).expect("a range");
                let records = mcp::range_records(stored, base, head).expect("in the budget");
                mcp::tool_blast_radius_from_records(&records, None, Some(handle), depth, repo)
            }
            "commit" | "instant" => {
                let (name, time) = handle.split_once(' ').expect("a name and a time");
                let selector = if self.tool == "commit" {
                    mcp::SymbolAtSelector::Commit(time)
                } else {
                    mcp::SymbolAtSelector::AsOf(time)
                };
                mcp::tool_symbol_at_from_stored(stored, name, selector, None).0
            }
            "node_neighbors" => Explorer::new(stored).neighbors(handle, depth),
            tool => {
                let records = &current_view(stored);
                match tool {
                    "blast_radius" => mcp::tool_blast_radius_from_records(
                        records,
                        Some(handle),
                        None,
                        depth,
                        repo,
                    ),
                    "symbol_context" => {
                        mcp::tool_symbol_context_from_records_with_candidate(records, handle, None)
                    }
                    "candidate" => mcp::tool_symbol_context_from_records_with_candidate(
                        records,
                        "",
                        Some(handle),
                    ),
                    "task_evidence" => mcp::tool_task_evidence_from_records(records, handle),
                    "failure_history" => mcp::tool_failure_history_from_records(records, handle),
                    "hot_paths" => mcp::tool_hot_paths_from_records(
                        records,
                        &mcp::HotPathsArgs {
                            repo: self.repo.clone(),
                            range: (!handle.is_empty()).then(|| handle.to_owned()),
                            ..Default::default()
                        },
                    ),
                    other => panic!("{other} is not a tool"),
                }
            }
        }
    }
}

/// Calls of every tool, about handles that the store has and one that it
/// lacks.
fn random_calls(rng: &mut StdRng) -> Vec<Call> {
    let mut handles: Vec<String> = (0..FILES).map(|f| format!("src/f{f}.rs")).collect();
    handles.extend((0..SYMBOLS).map(symbol_name));
    handles.extend((0..SYMBOLS).step_by(4).map(|s| code_id("symbol", s)));
    handles.extend(["shared", "f7", "nothing"].map(str::to_owned));
    handles.push(code_id("module", 2));
    handles.push(code_id("repo", 0));
    let mut asked: Vec<(&'static str, String)> = Vec::new();
    for tool in [
        "blast_radius",
        "symbol_context",
        "candidate",
        "task_evidence",
        "failure_history",
    ] {
        for handle in handles.choose_multiple(rng, 10) {
            asked.push((tool, handle.clone()));
        }
        asked.push((tool, symbol_name(1)));
    }
    for number in 0..14 {
        asked.push(("task_evidence", other_id("project:v1", number)));
        asked.push(("failure_history", other_id("project:v1", number)));
    }
    for number in (0..SYMBOLS).step_by(2) {
        let line = format!("src/f{}.rs:{number}-{number}", rng.gen_range(0..FILES));
        asked.push(("candidate", line));
        asked.push(("candidate", code_id("symbol", number)));
        let commit = rng.gen_range(0..COMMITS);
        let name = symbol_name(number);
        asked.push(("commit", format!("{name} {}", sha(commit))));
        asked.push((
            "instant",
            format!("{name} 2026-01-0{}T12:00:00Z", commit + 1),
        ));
    }
    // A prefix that every commit has, and a commit that none is.
    asked.push(("commit", format!("{} 000", symbol_name(1))));
    asked.push(("commit", format!("{} fff", symbol_name(1))));
    asked.push(("range", "000..000".to_owned()));
    asked.push(("range", format!("fff..{}", sha(1))));
    for base in 0..COMMITS {
        for head in 0..COMMITS {
            // Ranges that go back or stand still are one refusal each.
            if base < head || rng.gen_bool(0.1) {
                asked.push(("range", format!("{}..{}", sha(base), sha(head))));
            }
        }
        asked.push(("hot_paths", format!("{}..{}", sha(base), sha(COMMITS - 1))));
    }
    asked.extend([("hot_paths", String::new()), ("hot_paths", String::new())]);
    for kind in [
        "repo", "file", "module", "symbol", "import", "commit", "marker",
    ] {
        for number in 0..3 {
            asked.push(("node_neighbors", code_id(kind, number)));
        }
    }
    for number in 0..3 {
        asked.push(("node_neighbors", drift_id(number)));
    }
    for number in 0..14 {
        asked.push(("node_neighbors", other_id("project:v1", number)));
        asked.push(("node_neighbors", other_id("agent:v1", number)));
    }
    asked
        .into_iter()
        .map(|(tool, handle)| Call {
            tool,
            handle,
            depth: rng.gen_range(1..=5),
            repo: rng
                .gen_bool(0.2)
                .then(|| code_id("repo", rng.gen_range(0..2))),
        })
        .collect()
}

/// Compares pages of the store, each counted by the pass and read in part,
/// with the same pages over the full read. Returns the number of rows.
fn compare_pages(rng: &mut StdRng, sink: &EmbeddedAletheiaSink, full: &[GraphRecord]) -> usize {
    let texts = ["", "f1", "SRC/F2.RS", "symbol", "a task", " shared ", "zzz"];
    let kinds = [
        "",
        "Symbol",
        "File",
        "Diagnostic",
        "SemanticDrift",
        "Task",
        "Nope",
    ];
    let domains = ["", "codegraph", "project", "log", "semantic"];
    let repos = [
        String::new(),
        code_id("repo", 0),
        code_id("repo", 1),
        "nothing".to_owned(),
    ];
    let explorer = Explorer::new(full.to_vec());
    let mut rows = 0;
    for _ in 0..60 {
        let mut asked = |of: &[&'static str]| {
            of.choose_weighted(rng, |text| if text.is_empty() { 4 } else { 1 })
                .ok()
                .copied()
                .filter(|text| !text.is_empty())
        };
        let (text, kind, domain) = (asked(&texts), asked(&kinds), asked(&domains));
        let repo = repos.choose(rng).map(String::as_str);
        let limit = Some(rng.gen_range(1..40));
        let mut after: Option<String> = None;
        loop {
            let query = BrowseQuery {
                text,
                kind,
                domain,
                repo,
                after: after.as_deref(),
                limit,
            };
            let expected = explorer.browse(&query);
            let got = match ListedPage::of(sink, &query, || Ok(())).expect("a pass") {
                Ok(listed) => {
                    let part = read(sink, Question::Nodes { ids: listed.ids() });
                    listed.answer(&Explorer::new(part))
                }
                Err(refusal) => refusal,
            };
            if let Some(difference) = difference("", &got, &expected) {
                panic!("{query:?}: {difference}");
            }
            rows += expected["nodes"].as_array().map_or(0, Vec::len);
            after = expected["next_after"].as_str().map(str::to_owned);
            if after.is_none() {
                break;
            }
        }
    }
    rows
}

fn lines(records: &[GraphRecord]) -> BTreeSet<String> {
    records
        .iter()
        .map(|record| json!(record).to_string())
        .collect()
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

/// [`Walk::every_hop`] against its reference, [`Walk::hops`] asked for every
/// label. Returns the number of hops.
fn compare_hops(sink: &EmbeddedAletheiaSink, records: &[GraphRecord]) -> usize {
    let walk = Walk {
        sink,
        picked: Selection::default(),
        climbed: BTreeSet::new(),
    };
    let rows = |hops: AdapterResult<Vec<Hop>>| -> Vec<(String, EdgeLabel, String)> {
        hops.expect("the store reads")
            .into_iter()
            .map(|hop| (hop.edge, hop.label, hop.far))
            .collect()
    };
    let ids: BTreeSet<&str> = records.iter().map(GraphRecord::id).collect();
    let mut met = 0;
    for id in ids {
        for direction in [Direction::In, Direction::Out] {
            let expected = rows(walk.hops(id, &EdgeLabel::ALL, direction));
            assert_eq!(rows(walk.every_hop(id, direction)), expected, "{id}");
            met += expected.len();
        }
    }
    met
}

/// [`EmbeddedAletheiaSink::links_and_log`] against the decoded record. Returns
/// the number of links and logs.
fn compare_claims(sink: &EmbeddedAletheiaSink) -> usize {
    let mut found = 0;
    for id in sink.node_lookup.record_ids() {
        for node in sink.node_lookup.nodes_of(id) {
            let record = sink.read_node_record(id, node).expect("the store reads");
            let (links, log) = sink.links_and_log(id, node).expect("the store reads");
            assert_eq!(links.as_deref(), record.evidence_links(), "{id}");
            assert_eq!(log.as_ref(), record.log_payload(), "{id}");
            found += usize::from(links.is_some()) + usize::from(log.is_some());
        }
    }
    found
}

/// The first value at which two answers differ.
fn difference(at: &str, got: &Value, expected: &Value) -> Option<String> {
    match (got, expected) {
        (Value::Object(got), Value::Object(expected)) => {
            let keys: BTreeSet<&String> = got.keys().chain(expected.keys()).collect();
            keys.into_iter().find_map(|key| {
                let value = |map: &serde_json::Map<String, Value>| {
                    map.get(key).cloned().unwrap_or(Value::Null)
                };
                difference(&format!("{at}/{key}"), &value(got), &value(expected))
            })
        }
        (Value::Array(got), Value::Array(expected)) if got.len() == expected.len() => got
            .iter()
            .zip(expected)
            .enumerate()
            .find_map(|(n, (got, expected))| difference(&format!("{at}/{n}"), got, expected)),
        _ => (got != expected).then(|| format!("{at}: {got} instead of {expected}")),
    }
}

/// Compares the calls over the store of `seed`. Returns the tools that had an
/// answer, once for each, and the number of reads that were partial.
fn compare(seed: u64) -> (Vec<&'static str>, usize) {
    let mut answered = Vec::new();
    let mut smaller = 0;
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
    // What a client may see, in the order that it was written.
    let full = sink.read_reach(&Reach(None)).expect("a full read");
    let served = sink.inspect_current_records().expect("a full read").records;
    assert_eq!(lines(&full), lines(&served), "seed {seed}");
    assert!(compare_hops(&sink, &full) > 100, "seed {seed}");
    assert!(compare_claims(&sink) > 10, "seed {seed}");
    if compare_pages(&mut rng, &sink, &full) > 100 {
        answered.push("browse_nodes");
    }
    for call in random_calls(&mut rng) {
        let part = call.part(&sink);
        if part.len() < full.len() {
            smaller += 1;
            assert!(!part.iter().any(is_vector), "a vector node is read");
        }
        let expected = call.answer(full.clone());
        if let Some(difference) = difference("", &call.answer(part), &expected) {
            panic!("seed {seed}, {call:?}: {difference}");
        }
        if expected["ok"] == true {
            answered.push(call.tool);
        }
    }
    (answered, smaller)
}

#[test]
fn a_partial_read_answers_as_a_full_read_does() {
    let mut answered: BTreeMap<&str, usize> = BTreeMap::new();
    let mut smaller = 0;
    let results: Vec<_> = std::thread::scope(|scope| {
        // Every thread starts before the first is joined.
        #[allow(clippy::needless_collect)]
        let seeds: Vec<_> = (0..8)
            .map(|seed| scope.spawn(move || compare(seed)))
            .collect();
        seeds
            .into_iter()
            .map(|seed| seed.join().expect("no difference"))
            .collect()
    });
    for (tools, partial) in results {
        smaller += partial;
        for tool in tools {
            *answered.entry(tool).or_insert(0) += 1;
        }
    }
    for tool in TOOLS {
        let count = answered.get(tool).copied().unwrap_or(0);
        // A store counts once for all of its pages.
        let least = if tool == "browse_nodes" { 7 } else { 15 };
        assert!(count > least, "only {count} calls of {tool} had an answer");
    }
    assert!(smaller > 300, "only {smaller} reads were partial");
}

/// The questions of every tool about the code of a scanned history.
fn calls_about(rng: &mut StdRng, graph: &[GraphRecord]) -> Vec<Call> {
    let mut handles: BTreeSet<String> = BTreeSet::new();
    let mut names: BTreeSet<&str> = BTreeSet::new();
    let mut commits: BTreeSet<&str> = BTreeSet::new();
    let mut linked: BTreeSet<&String> = BTreeSet::new();
    for record in graph {
        let GraphRecord::Node {
            id,
            kind,
            name,
            repo_relative_path,
            ..
        } = record
        else {
            continue;
        };
        if matches!(
            kind,
            NodeKind::Repository | NodeKind::Commit | NodeKind::Change
        ) {
            linked.insert(id);
        }
        match kind {
            NodeKind::Commit => {
                commits.extend(record.temporal().map(|temporal| &*temporal.git_commit));
            }
            NodeKind::File => handles.extend(repo_relative_path.clone()),
            NodeKind::Symbol => {
                let name = name.as_deref().expect("a name");
                names.insert(name);
                linked.insert(id);
                handles.extend([name.to_owned(), id.clone()]);
                handles.extend(repo_relative_path.iter().map(|path| format!("{path}:1-1")));
            }
            _ => {}
        }
    }
    let commits: Vec<&str> = commits.into_iter().collect();
    let mut asked: Vec<(&'static str, String)> = vec![("hot_paths", String::new())];
    for tool in ["blast_radius", "symbol_context", "candidate"] {
        let some = handles.iter().choose_multiple(rng, 12);
        asked.extend(some.into_iter().map(|handle| (tool, handle.clone())));
    }
    let some = linked.into_iter().choose_multiple(rng, 30);
    asked.extend(some.into_iter().map(|id| ("node_neighbors", id.clone())));
    for number in 0..14 {
        asked.push(("task_evidence", other_id("project:v1", number)));
        asked.push(("failure_history", other_id("project:v1", number)));
    }
    for name in names {
        for commit in commits.choose_multiple(rng, 2) {
            asked.push(("commit", format!("{name} {commit}")));
        }
        for day in [3, 14, 25] {
            asked.push(("instant", format!("{name} 2026-02-{day:02}T12:00:00Z")));
        }
    }
    for _ in 0..12 {
        let pair: Vec<&&str> = commits.choose_multiple(rng, 2).collect();
        asked.push(("range", format!("{}..{}", pair[0], pair[1])));
        asked.push(("hot_paths", format!("{}..{}", pair[0], pair[1])));
    }
    asked
        .into_iter()
        .map(|(tool, handle)| Call {
            tool,
            handle,
            depth: rng.gen_range(1..=3),
            repo: None,
        })
        .collect()
}

/// The explorer over a history against a plain scan of the code at `HEAD`: a
/// row is live when the scan has the record, and shows the line of the scan.
/// Returns the number of deleted rows.
fn compare_with_head(repo: &versions::Repo, stored: Vec<GraphRecord>) -> usize {
    let head = repo.scan_head();
    let mut lines_at_head: BTreeMap<&str, Option<usize>> = BTreeMap::new();
    let mut edges_at_head: BTreeSet<&str> = BTreeSet::new();
    for record in &head {
        match record {
            GraphRecord::Node { id, span, .. } => {
                lines_at_head.insert(id, span.as_ref().map(|span| span.start_line));
            }
            GraphRecord::Edge { id, .. } => {
                edges_at_head.insert(id);
            }
            GraphRecord::Tombstone { .. } => {}
        }
    }
    let explorer = Explorer::new(stored);
    let mut deleted = 0;
    for kind in ["File", "Symbol", "Import"] {
        let answer = explorer.browse(&BrowseQuery {
            kind: Some(kind),
            limit: Some(200),
            ..BrowseQuery::default()
        });
        assert!(answer["next_after"].is_null(), "one page");
        let of_kind =
            |record: &&GraphRecord| record.node_kind_ref().is_some_and(|k| k.as_str() == kind);
        let mut live = 0;
        for row in answer["nodes"].as_array().expect("rows") {
            let id = row["id"].as_str().expect("an id");
            if row["status"] == "live" {
                live += 1;
                let scanned = lines_at_head.get(id).expect("live code is at HEAD");
                assert_eq!(
                    row["span"]["start_line"].as_u64(),
                    scanned.map(|line| line as u64)
                );
            } else {
                deleted += 1;
                assert!(!lines_at_head.contains_key(id), "{row} is at HEAD");
            }
            let node = explorer.neighbors(id, Some(500));
            for edge in ["incoming", "outgoing"]
                .iter()
                .flat_map(|way| node[*way].as_array().expect("rows"))
            {
                let kind = edge["node"]["kind"].as_str().expect("a kind");
                if matches!(kind, "Commit" | "Change") {
                    assert_eq!(edge["status"], "live", "{edge}");
                } else {
                    let id = edge["edge_id"].as_str().expect("an id");
                    let there = edges_at_head.contains(id);
                    assert_eq!(edge["status"] == "live", there, "{edge}");
                }
            }
        }
        assert_eq!(live, head.iter().filter(of_kind).count(), "{kind}");
    }
    deleted
}

#[test]
fn the_explorer_over_a_history_agrees_with_a_scan_of_head() {
    let compared = |seed: u64| {
        let repo = if seed == 0 {
            versions::branched()
        } else {
            versions::random(seed)
        };
        let graph = repo.scan_all("history.jsonl");
        if seed < 2 {
            let mut copies = versions::open(&repo.file("copies"));
            let mut sink = versions::open(&repo.file("versions"));
            versions::ingest(&mut copies, &graph);
            versions::place(&mut sink, &graph);
            for store in [copies, sink] {
                let stored = store.read_reach(&Reach(None)).expect("a full read");
                compare_with_head(&repo, stored);
            }
        }
        compare_with_head(&repo, versions::records(&graph))
    };
    let deleted: usize = std::thread::scope(|scope| {
        // Every thread starts before the first is joined.
        #[allow(clippy::needless_collect)]
        let seeds: Vec<_> = (0..6)
            .map(|seed| scope.spawn(move || compared(seed)))
            .collect();
        seeds
            .into_iter()
            .map(|seed| seed.join().expect("no difference"))
            .sum()
    });
    assert!(deleted > 5, "only {deleted} rows are deleted code");
}

/// Two repositories of one store share commits, and one is behind. The
/// explorer reads a part of the store, and each node follows its own `HEAD`.
#[test]
fn the_explorer_reads_each_fork_at_its_own_head() {
    let repo = versions::branched();
    let (ahead, head) = repo.fork("ahead", 0);
    let (behind, older) = repo.fork("behind", 2);
    let mut sink = versions::open(&repo.file("store"));
    versions::ingest(&mut sink, &ahead);
    versions::ingest(&mut sink, &behind);
    let at_head: BTreeSet<&str> = head.iter().chain(&older).map(GraphRecord::id).collect();
    let mut stored = versions::records(&ahead);
    stored.extend(versions::records(&behind));
    let ids: BTreeSet<&str> = stored
        .iter()
        .filter(|r| matches!(r.node_kind_ref(), Some(NodeKind::File | NodeKind::Symbol)))
        .map(GraphRecord::id)
        .collect();
    let mut deleted = 0;
    for id in ids {
        let part = read(&sink, Question::Neighbors { id });
        let answer = Explorer::new(part).neighbors(id, None);
        let there = at_head.contains(id);
        assert_eq!(answer["node"]["status"] == "live", there, "{answer}");
        deleted += usize::from(!there);
    }
    assert!(deleted > 0, "no code is deleted");
}

/// A history kept as versions is walked to the same records as one that is
/// kept as a copy for each commit.
fn compare_layouts(seed: u64) -> (Vec<&'static str>, usize) {
    let mut rng = StdRng::seed_from_u64(seed);
    let repo = if seed == 0 {
        versions::branched()
    } else {
        versions::random(seed)
    };
    let graph = repo.scan_all("history.jsonl");
    let written = versions::records(&graph);
    let code: Vec<&String> = written
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                id,
                kind: NodeKind::File | NodeKind::Symbol,
                ..
            } => Some(id),
            _ => None,
        })
        .collect();
    let repos = [code_id("repo", 0), code_id("repo", 1)];
    let mut later = random_claims(&mut rng, &code);
    later.extend(random_spans(&mut rng, &repos));
    // Code that is deleted after the replay, and some that comes back.
    for (number, victim) in code.choose_multiple(&mut rng, 3).enumerate() {
        later.push(json!({
            "record_type": "tombstone", "id": format!("{CODE_PREFIX}v1:t:{number}"),
            "schema_version": 1, "deleted_id": victim, "summary": "gone",
        }));
    }
    let mut later: Vec<GraphRecord> = later
        .into_iter()
        .map(|record| serde_json::from_value(record).expect("a record"))
        .collect();

    let mut copies = versions::open(&repo.file("copies"));
    let mut sink = versions::open(&repo.file("versions"));
    versions::ingest(&mut copies, &graph);
    versions::place(&mut sink, &graph);
    // Copies refuse a link that names no commit when its target has several.
    // One node for all of them takes it.
    let refused = ingest_records(&later, &mut copies).failures;
    later.retain(|record| !refused.iter().any(|row| row.record_id == record.id()));
    assert_eq!(ingest_records(&later, &mut sink).failed, 0);
    let full = sink.read_reach(&Reach(None)).expect("a full read");
    assert_eq!(
        lines(&full),
        lines(&copies.read_reach(&Reach(None)).expect("a full read")),
        "seed {seed}"
    );

    let mut answered = Vec::new();
    let mut smaller = 0;
    assert!(compare_hops(&sink, &full) > 100, "seed {seed}");
    assert!(compare_claims(&sink) > 10, "seed {seed}");
    if compare_pages(&mut rng, &sink, &full) > 100 {
        answered.push("browse_nodes");
    }
    for call in calls_about(&mut rng, &written) {
        let part = call.part(&sink);
        assert_eq!(
            lines(&part),
            lines(&call.part(&copies)),
            "seed {seed}, {call:?}"
        );
        smaller += usize::from(part.len() < full.len());
        let expected = call.answer(full.clone());
        if let Some(difference) = difference("", &call.answer(part), &expected) {
            panic!("seed {seed}, {call:?}: {difference}");
        }
        if expected["ok"] == true {
            answered.push(call.tool);
        }
    }
    (answered, smaller)
}

#[test]
fn a_partial_read_of_versions_is_a_partial_read_of_copies() {
    let mut answered: BTreeMap<&str, usize> = BTreeMap::new();
    let mut smaller = 0;
    let results: Vec<_> = std::thread::scope(|scope| {
        // Every thread starts before the first is joined.
        #[allow(clippy::needless_collect)]
        let seeds: Vec<_> = (0..4)
            .map(|seed| scope.spawn(move || compare_layouts(seed)))
            .collect();
        seeds
            .into_iter()
            .map(|seed| seed.join().expect("no difference"))
            .collect()
    });
    for (tools, partial) in results {
        smaller += partial;
        for tool in tools {
            *answered.entry(tool).or_insert(0) += 1;
        }
    }
    for tool in TOOLS {
        let count = answered.get(tool).copied().unwrap_or(0);
        // A store counts once for all of its pages.
        assert!(
            count > 3 || (tool == "browse_nodes" && count > 0),
            "only {count} calls of {tool} had an answer"
        );
    }
    assert!(smaller > 300, "only {smaller} reads were partial");
}

#[test]
fn a_stamp_without_its_commit_makes_symbol_at_read_the_whole_store() {
    let stamped = at_commit(
        node(&code_id("symbol", 1), "Symbol", &json!({ "name": "f1" })),
        0,
    );
    let records: Vec<GraphRecord> = [node(&code_id("repo", 0), "Repository", &json!({})), stamped]
        .into_iter()
        .map(|record| serde_json::from_value(record).expect("a record"))
        .collect();
    let dir = tempfile::tempdir().expect("temp dir");
    let mut sink = EmbeddedAletheiaSink::open_unleased(dir.path()).expect("the store opens");
    assert_eq!(ingest_records(&records, &mut sink).failed, 0);
    let whole = |sink: &EmbeddedAletheiaSink| {
        let reach = sink.reach(Question::SymbolAt { name: "f1" });
        reach.expect("a reach").record_ids().is_none()
    };
    assert!(whole(&sink));

    let commit = at_commit(node(&code_id("commit", 0), "Commit", &json!({})), 0);
    let commit = serde_json::from_value(commit).expect("a record");
    assert_eq!(ingest_records(&[commit], &mut sink).failed, 0);
    assert!(!whole(&sink));
}

#[test]
fn of_two_edges_with_one_id_the_hop_is_the_first_by_label() {
    let symbols = [1, 2, 3].map(|number| code_id("symbol", number));
    let mut records = symbols
        .each_ref()
        .map(|id| node(id, "Symbol", &json!({ "name": "f" })))
        .to_vec();
    // Written last, but `CONTAINS` comes before `CALLS`.
    for (label, target) in [("CALLS", &symbols[1]), ("CONTAINS", &symbols[2])] {
        let mut edge = edge(label, &symbols[0], target);
        edge["id"] = json!(format!("{CODE_PREFIX}v1:e:one"));
        records.push(edge);
    }
    let records: Vec<GraphRecord> = records
        .into_iter()
        .map(|record| serde_json::from_value(record).expect("a record"))
        .collect();
    let dir = tempfile::tempdir().expect("temp dir");
    let mut sink = EmbeddedAletheiaSink::open_unleased(dir.path()).expect("the store opens");
    assert_eq!(ingest_records(&records, &mut sink).failed, 0);
    // One hop, seen from the source and from the target of each edge.
    assert_eq!(compare_hops(&sink, &records), 3);
}

#[test]
fn a_question_about_evidence_reads_the_code_that_a_span_ran() {
    let mut rng = StdRng::seed_from_u64(1);
    let repo = code_id("repo", 0);
    let mut records = vec![node(&repo, "Repository", &json!({}))];
    for number in 0..SYMBOLS {
        let extra = json!({ "name": symbol_name(number), "repo_relative_path": "src/f0.rs" });
        records.push(node(&code_id("symbol", number), "Symbol", &extra));
    }
    records.extend(random_spans(&mut rng, &[repo.clone(), repo]));
    let records: Vec<GraphRecord> = records
        .into_iter()
        .map(|record| serde_json::from_value(record).expect("a record"))
        .collect();
    let dir = tempfile::tempdir().expect("temp dir");
    let mut sink = EmbeddedAletheiaSink::open_unleased(dir.path()).expect("the store opens");
    assert_eq!(ingest_records(&records, &mut sink).failed, 0);
    let symbols = |question| -> usize {
        let part = read(&sink, question);
        let is_symbol = |record: &&GraphRecord| record.node_kind_ref() == Some(NodeKind::Symbol);
        part.iter().filter(is_symbol).count()
    };
    let ran = symbols(Question::HotPaths);
    assert!(ran > 0);
    // The handle names nothing, so the spans alone lead to code.
    assert_eq!(symbols(Question::Evidence { handle: "nothing" }), ran);
}
