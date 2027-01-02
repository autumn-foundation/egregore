//! Each lane of `eg query` about tasks, claims, checks and running programs
//! gives the answer from the new store that it gives from the same records in a
//! file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use aletheia_egregore::engine::extract::{Dangling, write_reports};
use aletheia_egregore::engine::records;
use aletheia_egregore::engine::store::Store;
use aletheia_egregore::feed_formats::{
    import_board_posts, import_littleguy_runs, import_span_rollups,
};
use aletheia_egregore::ir::{
    EdgeLabel, EvidenceLink, GraphRecord, NodeKind, SourceSpan, USER_CONTEXT_SCHEMA_VERSION,
    UserContextScope,
};
use aletheia_egregore::local_project::{self, import_local_tasks};
use aletheia_egregore::log_graph::scan_log_records;

use super::Pair;
use super::lanes::{Both, history, main_line, without_merges};

pub const CODE: &str =
    "//! A crate.\n\n/// Opens it.\npub fn open() -> u8 { read() }\n\nfn read() -> u8 { 1 }\n";
const RUNS: &str = r#"{"format":"littleguy-run/1","agent":"vesper","session":"chat-42","run":"4bf92f3577b34da6a3ce929d0e0e4736","trigger":"chat","started_at":"2026-12-07T10:00:00Z","finished_at":"2026-12-07T10:01:30Z","outcome":"error","tools":[{"name":"board__post","calls":2,"errors":1},{"name":"run_code","calls":1,"errors":0}],"error_kinds":["tool_error"]}
{"format":"littleguy-run/1","agent":"vesper","session":"chat-42","run":"5bf92f3577b34da6a3ce929d0e0e4736","trigger":"tick","started_at":"2026-12-07T11:00:00Z","finished_at":"2026-12-07T11:01:30Z","outcome":"ok","tools":[{"name":"run_code","calls":3,"errors":0}],"error_kinds":[]}"#;
const POST: &str = r#"{"format":"board-post/1","board":"widget","thread":"t-12","post":"p-40","author":"vesper","at":"2026-12-07T10:00:00Z","text":"The parser change broke the empty case."}"#;
const SPANS: [&str; 2] = [
    r#"{"format":"span-rollup/1","service":"demo","name":"open it","code":{"path":"src/lib.rs","line":4},"hour":"2026-12-13T21:00:00Z","count":7,"errors":0,"error_kinds":[],"p50_us":1000,"p95_us":2000,"max_us":3000,"histogram":{"base_us":1,"counts":[[10,7]]},"exemplars":[],"agents":["vesper"]}"#,
    r#"{"format":"span-rollup/1","service":"demo","name":"open it","code":{"path":"src/lib.rs","line":4},"hour":"2026-12-13T22:00:00Z","count":51,"errors":3,"error_kinds":["timeout"],"p50_us":1200,"p95_us":48000,"max_us":91000,"histogram":{"base_us":1,"counts":[[10,40],[16,8],[17,3]]},"exemplars":["4bf92f3577b34da6a3ce929d0e0e4736"],"agents":["scout","vesper"]}"#,
];
const LOGS: [&str; 2] = [
    "2026-12-07T10:00:00Z ERROR demo: could not open /home/x/a.db: locked\n2026-12-07T10:05:00Z ERROR demo: could not open /home/x/b.db: locked\n2026-12-07T11:05:00Z WARN demo: slow 12 ms\n",
    "2026-12-08T10:00:00Z ERROR demo: could not open /home/x/c.db: locked\n",
];
const PROJECT: &str = r#"{"kind":"header","schema_version":1,"project_slug":"demo","created_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"fix","title":"Fix the loop","body":"It never ends.","status":"open","priority":"high","assignees":["vesper"],"labels":["bug"],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"next","title":"Then this","body":"After it.","status":"in_progress","priority":"low","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-17T05:30:00Z"}
{"kind":"acceptance_criterion","local_id":"fix-1","parent_task_local_id":"fix","ordinal":1,"text":"It ends.","status":"unverified","updated_at":"2026-09-16T05:30:00Z"}
"#;

pub const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Batches of records, and the files that made them.
pub struct Made {
    pub dir: tempfile::TempDir,
    pub batches: Vec<Vec<GraphRecord>>,
}

impl Made {
    /// Runs a command of `eg` that writes records to a file.
    pub fn eg(&mut self, args: &[&str]) -> Vec<GraphRecord> {
        let out = self.dir.path().join("out.jsonl");
        let output = Command::new(env!("CARGO_BIN_EXE_eg"))
            .args(args)
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {said}");
        let text = std::fs::read_to_string(&out).unwrap();
        std::fs::remove_file(&out).unwrap();
        let lines = text.lines().filter(|line| !line.trim().is_empty());
        let records: Vec<GraphRecord> = lines
            .map(|line| GraphRecord::from_json_str(line).unwrap())
            .collect();
        self.batches.push(records.clone());
        records
    }

    /// A command that says who writes, and when.
    pub fn write(&mut self, what: &str, at: &str, args: &str) -> Vec<GraphRecord> {
        let args: Vec<&str> = args.split('|').collect();
        let who = [
            "write",
            what,
            "--agent-id",
            "ann",
            "--agent-kind",
            "claude-code",
            "--session-id",
            "s-1",
            "--observed-at",
            at,
            "--source-handle",
            "notes",
        ];
        let source = [
            "--source-artifact-path",
            "runs/a.json",
            "--source-artifact-hash",
            HASH,
        ];
        let from_file = matches!(what, "artifact" | "command-evidence" | "verification");
        let source = if from_file { &source[..] } else { &[] };
        self.eg(&[&who[..], source, &args].concat())
    }
}

pub fn lines_of<'r>(records: impl Iterator<Item = &'r GraphRecord>) -> String {
    let lines = records.map(|record| serde_json::to_string(record).unwrap());
    lines.collect::<Vec<_>>().join("\n")
}

pub fn id_of(records: &[GraphRecord], wanted: NodeKind) -> String {
    let found = records
        .iter()
        .find(|record| matches!(record, GraphRecord::Node { kind, .. } if *kind == wanted));
    found.unwrap().id().to_owned()
}

pub fn symbol(scan: &[GraphRecord], wanted: &str) -> String {
    let found = scan.iter().find(|record| {
        matches!(record, GraphRecord::Node { kind: NodeKind::Symbol, name: Some(name), .. } if name.ends_with(wanted))
    });
    found.unwrap().id().to_owned()
}

/// What the feeds send. It answers the ID of the first task.
pub fn feed(made: &mut Made, root: &Path, scan: &[GraphRecord]) -> String {
    let repository = id_of(scan, NodeKind::Repository);
    made.batches
        .push(import_littleguy_runs(RUNS).unwrap().records().to_vec());
    made.batches
        .push(import_board_posts(POST).unwrap().records().to_vec());
    for hour in SPANS {
        let graph = import_span_rollups(hour, &repository).unwrap();
        made.batches.push(graph.records().to_vec());
    }
    for (number, log) in LOGS.into_iter().enumerate() {
        let file = made.dir.path().join(format!("{number}.log"));
        std::fs::write(&file, log).unwrap();
        let time = "1970-01-01T00:00:00Z";
        let log = scan_log_records(&file, made.dir.path(), &repository, time, false).unwrap();
        made.batches.push(log.records);
    }
    let file = root.join(".egregore/tasks/demo.jsonl");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, PROJECT).unwrap();
    let options = local_project::ImportOptions::default();
    let read = import_local_tasks(&file, root, &options).unwrap();
    let task = id_of(read.graph.records(), NodeKind::Task);
    made.batches.push(read.graph.records().to_vec());
    task
}

/// What an agent writes about the code and the task.
pub fn claims(made: &mut Made, scan: &[GraphRecord], task: &str) {
    let open = symbol(scan, "open");
    let first = made.write("observation", "2026-12-01T10:00:00Z", &format!("--text|open reads twice|--confidence|0.9|--evidence-target|{open}|--evidence-domain|codegraph"));
    let first = id_of(&first, NodeKind::Observation);
    let batches = made.dir.path().join("all.jsonl");
    let known = made.batches.iter().flatten().chain(scan);
    std::fs::write(&batches, lines_of(known)).unwrap();
    let all = batches.to_str().unwrap().to_owned();
    made.write("observation", "2026-12-02T10:00:00Z", &format!("--text|open reads once|--confidence|0.9|--evidence-target|{open}|--evidence-domain|codegraph|--supersedes|{first}|--graph|{all}"));
    made.write("observation", "2026-12-02T11:00:00Z", &format!("--text|open never reads|--confidence|0.2|--evidence-target|{open}|--evidence-domain|codegraph|--contradicts|{first}|--graph|{all}"));
    made.write("decision", "2026-12-02T12:00:00Z", &format!("--decision|Keep read private|--rationale|Nothing else needs it|--scope|src/lib.rs|--confidence|0.9|--evidence-target|{open}|--evidence-domain|codegraph"));
    made.write("failure", "2026-12-02T13:00:00Z", &format!("--failure-kind|command_failure|--text|the build broke|--exit-code|1|--failed-on|{open}|--references-task|{task}"));
}

/// Links claims of earlier batches to the code. No record of these claims comes
/// with the links.
fn join(made: &mut Made, scan: &[GraphRecord]) {
    let file = |name: &str| made.dir.path().join(name).to_str().unwrap().to_owned();
    let (claims, code) = (file("claims.jsonl"), file("code.jsonl"));
    std::fs::write(&claims, lines_of(made.batches.iter().flatten())).unwrap();
    std::fs::write(&code, lines_of(scan.iter())).unwrap();
    made.eg(&[
        "link-evidence",
        "--code-graph",
        &code,
        "--evidence",
        &claims,
    ]);
}

/// What an agent did.
pub fn work(made: &mut Made) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agent_memory");
    let transcript = fixtures.join("claude_code_session/transcript.jsonl");
    made.eg(&["import-claude-code", transcript.to_str().unwrap()]);
    // A rule that somebody approved.
    let scope = UserContextScope::default();
    let seen = made.batches.iter().flatten().filter(|record| {
        matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::Observation,
                ..
            }
        )
    });
    let support = seen.map(|record| EvidenceLink {
        target_record_id: Some(record.id().to_owned()),
        target_domain: "agent_memory".to_owned(),
        relation: "PROPOSED_BY".to_owned(),
        confidence: "1.0".to_owned(),
        as_of_commit: None,
        target_repo_relative_path: None,
        target_span: None,
        target_git_commit: None,
    });
    let support = support.collect();
    let mut candidate = GraphRecord::node(
        format!("user_context:v1:{HASH}"),
        NodeKind::PromoteCandidate,
        None,
        None,
        None,
        "a candidate".to_owned(),
    );
    if let GraphRecord::Node {
        schema_version,
        confidence,
        evidence_quality,
        user_context,
        ..
    } = &mut candidate
    {
        *schema_version = USER_CONTEXT_SCHEMA_VERSION;
        *confidence = Some("0.9".into());
        *evidence_quality = Some("verbatim".into());
        user_context.proposed_rule_kind = Some("preference".to_owned());
        user_context.proposed_rule_text = Some("Run the tests first".to_owned());
        user_context.scope = Some(scope);
        user_context.supporting_evidence = Some(support);
        user_context.contradicting_evidence = Some(Vec::new());
    }
    let file = made.dir.path().join("candidate.jsonl");
    made.batches.push(vec![candidate.clone()]);
    std::fs::write(&file, lines_of(made.batches.iter().flatten())).unwrap();
    made.eg(&[
        "decide",
        candidate.id(),
        "--outcome",
        "approved",
        "--graph",
        file.to_str().unwrap(),
    ]);
    let patch = made.dir.path().join("a.patch");
    std::fs::write(
        &patch,
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-a\n+b\n",
    )
    .unwrap();
    made.write("artifact", "2026-12-02T14:00:00Z", &format!("--patch-file|{}|--target-file|src/lib.rs|--patch-status|applied_clean|--base-commit|0123456789012345678901234567890123456789|--validation-summary|it builds", patch.display()));
    let ran = made.write(
        "command-evidence",
        "2026-12-02T15:00:00Z",
        "--executed-at|2026-12-02T15:00:00Z|--exit-code|0|--stdout|ok",
    );
    let ran = id_of(&ran, NodeKind::CommandEvidence);
    made.write("verification", "2026-12-02T16:00:00Z", &format!("--executed-at|2026-12-02T16:00:00Z|--status|pass|--verification-kind|test|--linked-command-evidence-id|{ran}"));
}

/// Each record comes back as its last batch had it.
fn comes_back(made: &Made, store: &Store) {
    let found = records::reports(store).unwrap();
    assert_eq!(found.unkept, 0);
    let found: BTreeMap<&str, &GraphRecord> = found
        .records
        .iter()
        .map(|record| (record.id(), record))
        .collect();
    let sent = made.batches.iter().flatten();
    let sent: BTreeMap<&str, &GraphRecord> = sent.map(|record| (record.id(), record)).collect();
    let lost: Vec<String> = sent
        .iter()
        .filter(|(id, record)| {
            // Several reports can have an agent or a session, each with its own
            // time, and the hours of a signature say more than its last batch.
            let batches = made.batches.iter();
            let batches = batches.filter(|batch| batch.iter().any(|other| other.id() == **id));
            let several = batches.count() > 1
                || matches!(
                    record,
                    GraphRecord::Node {
                        kind: NodeKind::ErrorSignature | NodeKind::SpanSignature,
                        ..
                    }
                );
            let own = found.get(*id);
            own.is_none() || (!several && own != Some(*record))
        })
        .map(|(id, record)| format!("{record:?}\n  {:?}", found.get(id)))
        .collect();
    assert!(lost.is_empty(), "{}", lost.join("\n"));
}

/// The lanes with their arguments: some of each lane, and each lane that takes
/// an ID with one record of each kind.
fn questions(made: &Made, open: &str) -> Vec<Vec<String>> {
    let mut lanes: Vec<Vec<String>> = [
        "task-ready",
        "task-overlap",
        "task-list",
        "candidates",
        "track-record",
        "trust-audit",
        "redaction-audit",
        "failure-hotspots",
        "verification-coverage",
        "verification-freshness",
        "policy",
        "cost",
        "sessions demo",
        "conflicts open",
        "subsystem src",
        "context open",
        "failures open",
        "belief-timeline open",
        // No report names this code, and the lanes still have to find it.
        "belief-timeline spare/lib.rs",
        "conflicts spare/lib.rs",
        "blind-spots",
        "blast-radius open",
        "locate src/lib.rs:4",
    ]
    .map(|lane| lane.split(' ').map(str::to_owned).collect())
    .into();
    let mut kinds = BTreeSet::new();
    lanes.push(vec!["resolve".to_owned(), open.to_owned()]);
    let mut labels = BTreeSet::new();
    for record in made.batches.iter().flatten() {
        if let GraphRecord::Edge {
            label,
            source,
            target,
            ..
        } = record
            && labels.insert(label.as_str())
        {
            lanes.push(["evidence-path", source, target].map(str::to_owned).into());
        }
    }
    // The last of each kind: the first observation is a post.
    for record in made.batches.iter().flatten().rev() {
        let GraphRecord::Node { id, kind, .. } = record else {
            continue;
        };
        if !kinds.insert(kind.as_str()) {
            continue;
        }
        for lane in [
            "session",
            "task",
            "task-evidence-gate",
            "memory",
            "audit",
            "retirement",
            "error-context",
        ] {
            // It shows the record as it is. The store has the numbers of a
            // signature from every log, and the agent of the latest report.
            if lane == "retirement" && matches!(kind, NodeKind::ErrorSignature | NodeKind::Agent) {
                continue;
            }
            lanes.push(vec![lane.to_owned(), id.clone()]);
        }
        // These say that a task is no code, and not that there is no such thing.
        if matches!(kind, NodeKind::Task) {
            for lane in ["deps", "tests", "transitive-callers", "change-impact"] {
                lanes.push(vec![lane.to_owned(), id.clone()]);
                lanes.push(vec![lane.to_owned(), open.to_owned()]);
            }
        }
    }
    lanes
}

/// Gives a file the edge of each evidence link, as the store does.
fn add_links(scan: &mut Vec<GraphRecord>) {
    let mut known: BTreeSet<String> = scan.iter().map(|r| r.id().to_owned()).collect();
    let mut made = Vec::new();
    for record in &*scan {
        let GraphRecord::Node {
            id,
            evidence_links: Some(links),
            ..
        } = record
        else {
            continue;
        };
        for link in links {
            let Some(target) = link.target_record_id.clone() else {
                continue;
            };
            let label = EdgeLabel::from_relation(&link.relation).unwrap();
            let sure = Some(link.confidence.clone());
            let summary = format!("{id} {} (from evidence link)", label.as_str());
            let edge = GraphRecord::agent_memory_edge(label, id.clone(), target, sure, summary);
            if known.insert(edge.id().to_owned()) {
                made.push(edge);
            }
        }
    }
    assert!(!made.is_empty());
    scan.extend(made);
}

/// The audits and the other commands that read a whole store.
fn commands(both: &Both, made: &Made) {
    let year = [
        "--from",
        "2026-01-01T00:00:00Z",
        "--to",
        "2027-01-01T00:00:00Z",
    ];
    let review = [&["eg", "audit", "review-coverage"][..], &year].concat();
    let pack = [
        "eg",
        "audit",
        "evidence-pack",
        "assemble",
        "--control",
        "CC8.1",
    ];
    let pack = [&pack[..], &year].concat();
    let mut wrong = Vec::new();
    for command in [
        &["eg", "audit", "memory-health"][..],
        &["eg", "audit", "criteria-coverage"],
        &["eg", "audit", "evidence-links"],
        &["eg", "audit", "memory-evidence-health"],
        // A file has no vectors to check. See `records::meaning`.
        #[cfg(not(feature = "embeddings"))]
        &["eg", "audit", "citations"],
        &review,
        &pack,
    ] {
        assert_ne!(Both::ask("--data-dir", &both.store, command).0, Some(2));
        wrong.extend(both.differs(command));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let (status, said) = Both::ask("--data-dir", &both.store, &["eg", "repos"]);
    assert!(status == Some(0) && said.concat().contains("\"selector\": \"demo\""));
    // The store does not say when it learned of the code.
    let since = [
        "since",
        "--tx-after",
        "2020-01-01T00:00:00Z",
        "--limit",
        "1000",
    ];
    let written = |from, path| -> BTreeSet<String> {
        let (_, said) = Both::ask(from, path, &since);
        let ids = said.into_iter().filter(|line| line.contains("record_id"));
        ids.filter(|line| !line.contains("codegraph:")).collect()
    };
    let store = written("--data-dir", &both.store);
    assert!(store.len() > 20, "{store:?}");
    assert_eq!(written("--graph", &both.graph), store);
    let bundle = made.dir.path().join("bundle.json");
    let task = format!("id:{}", id_of(&both.scan, NodeKind::Task));
    let bundle = [
        "eg",
        "bundle",
        "export",
        "--root-selector",
        &task,
        "--out",
        bundle.to_str().unwrap(),
    ];
    let (status, said) = Both::ask("--data-dir", &both.store, &bundle);
    assert_eq!(status, Some(0), "{said:?}");
    let out = made.dir.path().join("export.jsonl");
    let done = std::process::Command::new(env!("CARGO_BIN_EXE_eg"))
        .args(["export", "--data-dir"])
        .arg(&both.store)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    let text = std::fs::read_to_string(&out).unwrap();
    let there: BTreeSet<String> = text
        .lines()
        .map(|line| {
            serde_json::from_str::<GraphRecord>(line)
                .unwrap()
                .id()
                .to_owned()
        })
        .collect();
    for record in made.batches.iter().flatten() {
        let is_problem = matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::Diagnostic,
                ..
            }
        );
        assert!(is_problem || there.contains(record.id()), "{record:?}");
    }
}

#[test]
fn a_lane_about_reports_answers_from_the_store_as_from_a_file() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/lib.rs"), CODE).unwrap();
    let spare = "pub fn spare() {}\n";
    std::fs::create_dir_all(root.path().join("spare")).unwrap();
    std::fs::write(root.path().join("spare/lib.rs"), spare).unwrap();
    let mut pair = Pair::of(&[(root.path(), "demo")]);
    let mut made = Made {
        dir: tempfile::tempdir().unwrap(),
        batches: Vec::new(),
    };
    let task = feed(&mut made, root.path(), &pair.scan);
    claims(&mut made, &pair.scan, &task);
    work(&mut made);
    join(&mut made, &pair.scan);
    for batch in &made.batches {
        let done = write_reports(&pair.store, batch, None, Dangling::LeaveOut).unwrap();
        assert_eq!(done.no_place.len(), 0, "{:?}", done.no_place);
        // The same again says nothing new.
        let again = write_reports(&pair.store, batch, None, Dangling::LeaveOut).unwrap();
        let nodes = again.receipt.nodes;
        assert_eq!((nodes.created, nodes.updated), (0, 0), "{batch:?}");
        pair.scan.extend_from_slice(batch);
    }
    comes_back(&made, &pair.store);
    add_links(&mut pair.scan);
    // The new store has no summary of what a scan read.
    let coverage = id_of(&pair.scan, NodeKind::ScanCoverage);
    let is_coverage = |record: &GraphRecord| matches!(record, GraphRecord::Edge { target, .. } if *target == coverage);
    pair.scan.retain(|record| !is_coverage(record));
    let both = Both::of(pair);
    let lanes = questions(&made, &symbol(&both.scan, "open"));
    commands(&both, &made);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let wrong = std::sync::Mutex::new(Vec::new());
    let answered = std::sync::Mutex::new(BTreeSet::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(lane) =
                    lanes.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    let lane: Vec<&str> = lane.iter().map(String::as_str).collect();
                    let known = answered.lock().unwrap().contains(lane[0]);
                    if !known && Both::ask("--data-dir", &both.store, &lane).0 == Some(0) {
                        answered.lock().unwrap().insert(lane[0].to_owned());
                    }
                    if let Some(said) = both.differs(&lane) {
                        wrong.lock().unwrap().push(said);
                    }
                }
            });
        }
    });
    let wrong = wrong.into_inner().unwrap();
    assert!(
        wrong.is_empty(),
        "{} of {}:\n{}",
        wrong.len(),
        lanes.len(),
        wrong.join("\n")
    );
    // Two errors are the same answer too, so each lane needs one good answer.
    let answered = answered.into_inner().unwrap();
    let silent: BTreeSet<&String> = lanes.iter().map(|lane| &lane[0]).collect();
    let silent: Vec<_> = silent
        .into_iter()
        .filter(|lane| !answered.contains(*lane))
        .collect();
    assert!(silent.is_empty(), "{silent:?}");
}

/// `freshness` and `brief` know the commit of the store.
fn fresh(both: &Both, root: &Path) {
    let here = root.to_str().unwrap();
    let fresh = ["eg", "freshness", here, "--repo-id-override", "demo"];
    let (_, said) = Both::ask("--data-dir", &both.store, &fresh);
    assert!(said.concat().contains("freshness: fresh"), "{said:?}");
    let (status, said) = Both::ask("--data-dir", &both.store, &["eg", "brief", here]);
    assert_eq!(status, Some(0), "{said:?}");
}

/// A link of the store names a block by its whole name, and nothing else differs.
fn whole_names(both: &Both) {
    let [scan, store] =
        [("--graph", &both.graph), ("--data-dir", &both.store)].map(|(from, path)| {
            let lane = ["subsystem", "lib.rs", "--all-history"];
            let (status, mut lines) = Both::ask(from, path, &lane);
            lines.retain(|line| !line.contains("\"summary\""));
            (status, lines)
        });
    assert_eq!(store.0, Some(0));
    assert_eq!(store, scan);
}

/// A scan gives these the code of every commit, also what was new later. The
/// store gives them the code of the commits that they name. Of several links
/// to one file, each answer cites another one.
fn code_of_named_commits(both: &Both, error: &str, base: &str, range: &str) {
    for lane in [
        &["error-context", error, "--at", base][..],
        &["blast-radius", "--range", range],
    ] {
        let named = |from, path| -> BTreeSet<String> {
            let (status, said) = Both::ask(from, path, lane);
            assert_eq!(status, Some(0), "{lane:?}: {said:?}");
            let named = said.iter().filter(|line| line.contains("\"record_id\": "));
            named
                .map(|line| line.trim_matches([' ', ',']).to_owned())
                .collect()
        };
        let (scan, store) = (
            named("--graph", &both.graph),
            named("--data-dir", &both.store),
        );
        assert!(store.len() > 8, "{lane:?}: {store:?}");
        assert!(
            store.is_subset(&scan),
            "{lane:?}: {:?}",
            store.difference(&scan)
        );
        let later: Vec<_> = scan.difference(&store).collect();
        assert!(later.len() < 2, "{lane:?}: {later:?}");
    }
}

/// A lane that joins reports with the history gives one answer too.
#[test]
fn a_lane_about_reports_and_old_code_answers_from_the_store_as_from_a_file() {
    let root = tempfile::tempdir().unwrap();
    without_merges(root.path());
    let mut pair = history(root.path());
    let line = main_line(root.path());
    let mut made = Made {
        dir: tempfile::tempdir().unwrap(),
        batches: Vec::new(),
    };
    let repository = id_of(&pair.scan, NodeKind::Repository);
    let ids: BTreeSet<String> = ["helper", "left", "more"]
        .map(|name| symbol(&pair.scan, name))
        .into();
    for (day, id) in (1..).zip(&ids) {
        made.write(
            "observation",
            &format!("1970-01-0{day}T12:00:00Z"),
            &format!(
                "--text|seen|--confidence|0.9|--evidence-target|{id}|--evidence-domain|codegraph"
            ),
        );
    }
    for (revision, path) in [
        (&line[1], "lib.rs"),
        (&line[2], "more.rs"),
        (&line[7], "lib.rs"),
    ] {
        let span = SPANS[0]
            .replace(
                r#""service":"demo""#,
                &format!(r#""service":"demo","revision":"{revision}""#),
            )
            .replace("src/lib.rs", path)
            .replace(r#""line":4"#, r#""line":1"#);
        let graph = import_span_rollups(&span, &repository).unwrap();
        made.batches.push(graph.records().to_vec());
    }
    let log = "1970-01-05T10:00:00Z ERROR demo: it broke\n   0: demo::left\n             at twins.rs:3:5\n   1: helper\n             at lib.rs:1:1\n";
    let file = made.dir.path().join("a.log");
    std::fs::write(&file, log).unwrap();
    let time = "1970-01-01T00:00:00Z";
    let log = scan_log_records(&file, made.dir.path(), &repository, time, false).unwrap();
    let error = id_of(&log.records, NodeKind::ErrorSignature);
    made.batches.push(log.records);
    for batch in &made.batches {
        write_reports(&pair.store, batch, None, Dangling::LeaveOut).unwrap();
        pair.scan.extend_from_slice(batch);
    }
    add_links(&mut pair.scan);
    let both = Both::of(pair);
    let (base, head) = (line[1].as_str(), line[7].as_str());
    let range = format!("{base}..{head}");
    let mut wrong = Vec::new();
    for lane in [
        &["hot-paths"][..],
        &["hot-paths", "--range", &range],
        &["evidence-freshness"],
        &["changes", base, head],
        &["log-deltas", base, head],
        &["origin", "helper"],
        &["origin", "more", "--at", head],
        &["error-owners", &error],
        &["error-context", &error],
        &["error-context", &error, "--as-of", "1970-01-05T10:30:00Z"],
        &["locate", "lib.rs:3", "--at", base],
        &["context", "helper"],
        &["blast-radius", "helper"],
        &["context", "helper", "--all-history"],
        &["blast-radius", "helper", "--all-history"],
        &["failures", "helper", "--all-history"],
    ] {
        let (status, said) = Both::ask("--data-dir", &both.store, lane);
        assert_eq!(status, Some(0), "{lane:?}: {said:?}");
        wrong.extend(both.differs(lane));
    }
    // No link leads from the one to the other, in both.
    let seen = id_of(&made.batches[0], NodeKind::Observation);
    wrong.extend(both.differs(&["evidence-path", &seen, &error, "--all-history"]));
    whole_names(&both);
    fresh(&both, root.path());
    code_of_named_commits(&both, &error, base, &range);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The store keeps one version of code that only moved. A claim cites the lines
/// where the code was when the claim saw it, and not where that version began.
#[test]
fn a_claim_cites_the_place_that_it_saw() {
    let root = tempfile::tempdir().unwrap();
    without_merges(root.path());
    let mut pair = history(root.path());
    let line = main_line(root.path());
    let mut made = Made {
        dir: tempfile::tempdir().unwrap(),
        batches: Vec::new(),
    };
    let node = |wanted: NodeKind, is_it: fn(&str) -> bool| {
        let found = pair.scan.iter().find(|record| {
            matches!(record, GraphRecord::Node { kind, name: Some(name), .. } if *kind == wanted && is_it(name))
        });
        found.unwrap().id().to_owned()
    };
    let file = node(NodeKind::File, |name| name == "lib.rs");
    let cited = [
        node(NodeKind::Symbol, |name| name == "helper"),
        node(NodeKind::Symbol, |name| name.ends_with("Kept::go")),
        node(NodeKind::Module, |name| name.ends_with("inner")),
        // It stays where it is, and its file changes.
        node(NodeKind::Symbol, |name| name.ends_with("right")),
        file.clone(),
    ];
    // Before the first commit, and after each of the first ones.
    for day in 1..5 {
        for id in &cited {
            let args = format!(
                "--text|seen {day}|--confidence|0.9|--evidence-target|{id}|--evidence-domain|codegraph"
            );
            let at = format!("1970-01-0{day}T12:00:00Z");
            made.write("observation", &at, &args);
            // The same, and the claim names the commit.
            let mut pinned = made.write("observation", "1970-02-01T00:00:00Z", &args);
            made.batches.pop();
            pin(&mut pinned, &line[day - 1], None);
            made.batches.push(pinned);
        }
    }
    // A claim can name the place at a commit and no ID.
    let helper = &cited[0];
    let moved = pair.scan.iter().find_map(|record| match record {
        GraphRecord::Node {
            id,
            span,
            temporal: Some(at),
            ..
        } if id == helper && at.git_commit == line[1] => *span,
        _ => None,
    });
    let args = format!(
        "--text|there|--confidence|0.9|--evidence-target|{helper}|--evidence-domain|codegraph"
    );
    let mut placed = made.write("observation", "1970-02-02T00:00:00Z", &args);
    made.batches.pop();
    pin(&mut placed, &line[1], moved);
    made.batches.push(placed);
    for batch in &made.batches {
        write_reports(&pair.store, batch, None, Dangling::LeaveOut).unwrap();
        pair.scan.extend_from_slice(batch);
    }
    let both = Both::of(pair);
    let ask = |from, path| -> Vec<serde_json::Value> {
        let (status, said) = Both::ask(from, path, &["evidence-freshness"]);
        assert_eq!(status, Some(0), "{said:?}");
        let mut said: serde_json::Value = serde_json::from_str(&said.join("\n")).unwrap();
        let rows = said["verdicts"].as_array_mut().unwrap();
        for row in &mut *rows {
            // The store has a hash for the text of a file.
            if row["cited_handle"]["target_record_id"] == file.as_str() {
                row["triggering_handle"]["content_hash"].take();
            }
        }
        std::mem::take(rows)
    };
    let scan = ask("--graph", &both.graph);
    let store = ask("--data-dir", &both.store);
    // One for each claim, also where the store gives the edge of its link.
    assert_eq!(scan.len(), 41);
    // A claim about an old commit is about the symbol of now too.
    let pinned = id_of(&made.batches[1], NodeKind::Observation);
    let path = ["evidence-path", &pinned, helper];
    assert_eq!(Both::ask("--data-dir", &both.store, &path).0, Some(0));
    for (scan, store) in scan.iter().zip(&store) {
        assert_eq!(scan, store);
    }
    assert_eq!(scan.len(), store.len());
    // `helper` was on line 1, then on line 3, then on line 1 again.
    let lines = |pinned: bool| -> BTreeMap<String, u64> {
        let own = store.iter().filter(|row| {
            let handle = &row["cited_handle"];
            handle["target_record_id"] == helper.as_str()
                && handle["anchor_commit"].is_string() == pinned
        });
        own.map(|row| {
            let handle = &row["cited_handle"];
            let at = handle["anchor_valid_time"].as_str().unwrap();
            (
                at[..10].to_owned(),
                handle["span"]["start_line"].as_u64().unwrap(),
            )
        })
        .collect()
    };
    let expected: BTreeMap<String, u64> = [(1, 1), (2, 1), (3, 3), (4, 1)]
        .map(|(day, line)| (format!("1970-01-0{day}"), line))
        .into();
    assert_eq!(lines(false), expected);
    assert_eq!(lines(true).into_values().collect::<Vec<_>>(), [1, 3, 1, 1]);
}

/// Says at which commit a claim saw its target. With a place, the claim names the
/// place in `lib.rs` and no ID.
fn pin(claim: &mut [GraphRecord], commit: &str, place: Option<SourceSpan>) {
    for record in claim {
        if let GraphRecord::Node {
            evidence_links: Some(links),
            ..
        } = record
        {
            for link in links {
                link.as_of_commit = Some(commit.to_owned());
                if place.is_some() {
                    link.target_record_id = None;
                    link.target_repo_relative_path = Some("lib.rs".to_owned());
                    link.target_span = place;
                    link.target_git_commit = Some(commit.to_owned());
                }
            }
        }
    }
}
