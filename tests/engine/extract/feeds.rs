//! What each feed leaves in the store.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;

use aletheia_egregore::engine::extract::feeds::{self, FeedError};
use aletheia_egregore::engine::extract::{Copied, Dangling, copy_reports, find, write_reports};
use aletheia_egregore::engine::store::pack::{Hour, unpack_moments, unpack_spans};
use aletheia_egregore::engine::store::{
    Batch, EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Properties, Store, Tally, ValidTime,
    Value,
};
use aletheia_egregore::feed_formats::{import_span_rollups, pick_repository_id};
use aletheia_egregore::github::import::ImportOptions;
use aletheia_egregore::github::state::State;
use aletheia_egregore::ir::{
    GraphRecord, NodeKind, agent_memory_stable_id, verification_stable_id,
};
use aletheia_egregore::local_project::{self, import_local_tasks};
use tempfile::TempDir;

const RUN: &str = r#"{"format":"littleguy-run/1","agent":"vesper","session":"chat-42","run":"4bf92f3577b34da6a3ce929d0e0e4736","trigger":"chat","started_at":"2026-12-07T10:00:00Z","finished_at":"2026-12-07T10:01:30Z","outcome":"error","tools":[{"name":"board__post","calls":2,"errors":1},{"name":"run_code","calls":1,"errors":0}],"error_kinds":["tool_error"]}"#;
const POST: &str = r#"{"format":"board-post/1","board":"widget","thread":"t-12","post":"p-40","author":"vesper","at":"2026-12-07T10:00:00Z","text":"The parser change broke the empty case."}"#;
const SPAN: &str = r#"{"format":"span-rollup/1","service":"littleguy","revision":"0c039b0e5a1f4b8f0d6a2c9e7b1d3f5a8c0e2d4b","name":"execute_tool {name}","code":{"path":"src/run.rs","line":88},"hour":"2026-12-13T22:00:00Z","count":51,"errors":3,"error_kinds":["timeout"],"p50_us":1200,"p95_us":48000,"max_us":91000,"histogram":{"base_us":1,"counts":[[10,40],[16,8],[17,3]]},"exemplars":["4bf92f3577b34da6a3ce929d0e0e4736"],"agents":["scout","vesper"]}"#;
const LOG: &str = "\
2026-12-07T10:00:00Z ERROR lg::run: could not open /home/x/a.db: locked
2026-12-07T10:05:00Z ERROR lg::run: could not open /home/x/b.db: locked
2026-12-07T11:05:00Z WARN lg::run: slow 12 ms
";
const HEADER: &str = r#"{"kind":"header","schema_version":1,"project_slug":"demo","created_at":"2026-09-16T05:30:00Z"}"#;
const CRITERION: &str = r#"{"kind":"acceptance_criterion","local_id":"fix-1","parent_task_local_id":"fix","ordinal":1,"text":"It ends.","status":"unverified","updated_at":"2026-09-16T05:30:00Z"}"#;

fn task(status: &str, updated: &str) -> String {
    format!(
        r#"{{"kind":"task","local_id":"fix","title":"Fix the loop","body":"It never ends.","status":"{status}","priority":"high","assignees":["vesper"],"labels":["bug"],"created_at":"2026-09-16T05:30:00Z","updated_at":"{updated}"}}"#
    )
}

fn open() -> (TempDir, Store) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();
    (dir, store)
}

fn time(text: &str) -> ValidTime {
    let time = chrono::DateTime::parse_from_rfc3339(text).unwrap();
    ValidTime::from_micros(time.timestamp_micros())
}

fn live_or_none(store: &Store, node: &NodeRef) -> Option<Properties> {
    let found = store.get(node).unwrap().and_then(Found::live);
    found.map(|version| version.properties)
}

fn live(store: &Store, node: &NodeRef) -> Properties {
    live_or_none(store, node).unwrap_or_else(|| panic!("{node}"))
}

/// The one node of `label` whose `name` is `value`.
fn one(store: &Store, label: NodeLabel, name: &'static str, value: &str) -> (NodeRef, Properties) {
    let found = store.with(label, name, &Value::from(value)).unwrap();
    assert_eq!(found.len(), 1, "{value}: {found:?}");
    let properties = live(store, &found[0]);
    (found[0].clone(), properties)
}

fn text<'p>(properties: &'p Properties, name: &str) -> &'p str {
    match properties.get(name) {
        Some(Value::Text(text)) => text,
        other => panic!("{name}: {other:?}"),
    }
}

const fn made(created: usize) -> Tally {
    Tally {
        created,
        updated: 0,
        deleted: 0,
        unchanged: 0,
    }
}

const fn same(unchanged: usize) -> Tally {
    Tally {
        created: 0,
        updated: 0,
        deleted: 0,
        unchanged,
    }
}

#[test]
fn a_run_is_one_node() {
    let (_dir, store) = open();
    let done = feeds::runs(&store, RUN).unwrap();
    assert_eq!(done.receipt.nodes, made(1));
    assert_eq!((done.unlinked.len(), done.no_place.len()), (0, 0));
    let (_, run) = one(&store, NodeLabel::Run, "session", "chat-42");
    let start = time("2026-12-07T10:00:00Z");
    let end = time("2026-12-07T10:01:30Z");
    assert_eq!(run.get("time"), Some(&Value::from(start.micros())));
    assert_eq!(run.get("finished"), Some(&Value::from(end.micros())));
    let said = ["author", "trigger", "outcome", "tools", "error_kinds"].map(|p| text(&run, p));
    assert_eq!(
        said,
        [
            "vesper",
            "chat",
            "error",
            "2 1 board__post\n1 0 run_code",
            "tool_error"
        ]
    );
    assert_eq!(feeds::runs(&store, RUN).unwrap().receipt.nodes, same(1));
}

#[test]
fn a_post_is_one_node_and_no_claim() {
    let (_dir, store) = open();
    let done = feeds::board(&store, POST).unwrap();
    assert_eq!(done.receipt.nodes, made(1));
    assert_eq!((done.unlinked.len(), done.no_place.len()), (0, 0));
    let (_, post) = one(&store, NodeLabel::Post, "thread", "widget/t-12");
    let said = ["post", "author", "text"].map(|p| text(&post, p));
    assert_eq!(
        said,
        ["p-40", "vesper", "The parser change broke the empty case."]
    );
    assert_eq!(feeds::board(&store, POST).unwrap().receipt.nodes, same(1));
}

#[test]
fn an_hour_of_a_service_has_its_spans() {
    let (_dir, store) = open();
    let done = feeds::spans(&store, Some("acme/app"), SPAN).unwrap();
    assert_eq!((done.receipt.nodes, done.receipt.edges), (made(2), made(0)));
    let (span, said) = one(
        &store,
        NodeLabel::SpanSignature,
        "name",
        "execute_tool {name}",
    );
    assert_eq!(
        (text(&said, "service"), text(&said, "file")),
        ("littleguy", "src/run.rs")
    );
    // The code feed of the pick has the same key.
    assert!(pick_repository_id("acme/app").contains(text(&said, "repo")));
    let (_, said) = one(&store, NodeLabel::SpanHour, "service", "littleguy");
    assert_eq!(
        said.get("time"),
        Some(&Value::from(time("2026-12-13T22:00:00Z").micros()))
    );
    assert_eq!(said.get("count"), Some(&Value::from(51)));
    assert_eq!(said.get("errors"), Some(&Value::from(3)));
    let hour = &hour_of(&said)[&span.key];
    assert_eq!((hour.p95_us, hour.max_us), (48_000, 91_000));
    assert_eq!(hour.histogram, [(10, 40), (16, 8), (17, 3)]);
    assert_eq!(hour.agents, ["scout", "vesper"]);
    let done = feeds::spans(&store, Some("acme/app"), SPAN).unwrap();
    assert_eq!((done.receipt.nodes, done.receipt.edges), (same(2), same(0)));
    // A service whose code is not in the index.
    assert!(feeds::spans(&store, None, SPAN).is_ok());
    assert!(matches!(
        feeds::spans(&store, Some("acme"), SPAN),
        Err(FeedError::Repo)
    ));
}

fn hour_of(said: &Properties) -> BTreeMap<String, Hour> {
    let Some(Value::Bytes(spans)) = said.get("spans") else {
        panic!("{said:?}");
    };
    unpack_spans(spans, |_| true).unwrap()
}

#[test]
fn an_hour_can_come_in_parts() {
    let (_dir, store) = open();
    let other = SPAN.replace("execute_tool {name}", "chat");
    // The same kind of span again, with other numbers.
    let again = SPAN.replace("\"errors\":3", "\"errors\":5");
    for part in [SPAN, &other, &again] {
        feeds::spans(&store, Some("acme/app"), part).unwrap();
    }
    let (_, said) = one(&store, NodeLabel::SpanHour, "service", "littleguy");
    let errors: BTreeSet<u64> = hour_of(&said).values().map(|hour| hour.errors).collect();
    assert_eq!(errors, BTreeSet::from([3, 5]));
    assert_eq!(said.get("count"), Some(&Value::from(102)));
    assert_eq!(said.get("errors"), Some(&Value::from(8)));
}

#[test]
fn a_log_is_its_errors_and_their_hours() {
    let (_dir, store) = open();
    let done = feeds::logs(&store, "vesper", LOG).unwrap();
    assert_eq!((done.receipt.nodes, done.receipt.edges), (made(4), made(2)));
    assert_eq!((done.unlinked.len(), done.no_place.len()), (0, 0));
    let (error, said) = one(&store, NodeLabel::ErrorSignature, "severity", "error");
    let (repo, _) = one(&store, NodeLabel::Repo, "name", "littleguy/vesper");
    assert_eq!(text(&said, "repo"), repo.key);
    assert!(text(&said, "text").contains("could not open"));
    let hours: Vec<EdgeRef> = store.links(&error).unwrap();
    assert_eq!(hours.len(), 1);
    let hour = live(&store, &hours[0].target);
    assert_eq!(
        hour.get("time"),
        Some(&Value::from(time("2026-12-07T10:00:00Z").micros()))
    );
    assert_eq!(hour.get("count"), Some(&Value::from(2)));
    let Some(Value::Bytes(times)) = hour.get("times") else {
        panic!("no times");
    };
    assert_eq!(unpack_moments(times), Ok(vec![0, 300_000_000]));
    let again = feeds::logs(&store, "vesper", LOG).unwrap();
    assert_eq!(again.receipt.nodes, same(4));
    assert!(matches!(
        feeds::logs(&store, "..", LOG),
        Err(FeedError::Agent)
    ));
    assert!(matches!(
        feeds::logs(&store, "vesper", "a\0b"),
        Err(FeedError::Log)
    ));
}

const PANIC: &str = "thread 'main' panicked at src/a.rs:2:5:\nboom\n";

/// Each hour of errors in the store: its start, its count and its moments, in
/// microseconds.
fn error_hours(store: &Store) -> Vec<(i64, i64, Vec<i64>)> {
    let errors = ["error", "fatal"].map(|severity| {
        let severity = Value::from(severity);
        store
            .with(NodeLabel::ErrorSignature, "severity", &severity)
            .unwrap()
    });
    let errors = errors.concat();
    let edges = errors.iter().flat_map(|error| store.links(error).unwrap());
    let hours = edges.filter(|edge| edge.label == EdgeLabel::Contains);
    let mut hours: Vec<_> = hours
        .map(|edge| {
            let hour = live(store, &edge.target);
            let (
                Some(Value::Integer(start)),
                Some(Value::Integer(count)),
                Some(Value::Bytes(times)),
            ) = (hour.get("time"), hour.get("count"), hour.get("times"))
            else {
                panic!("{hour:?}");
            };
            let times = unpack_moments(times).unwrap().into_iter();
            let times = times.map(|after| start + i64::try_from(after).unwrap());
            (*start, *count, times.collect())
        })
        .collect();
    hours.sort();
    hours
}

fn micros(text: &str) -> i64 {
    time(text).micros()
}

#[test]
fn an_error_without_a_time_came_when_its_log_came() {
    let (_dir, store) = open();
    let before = ValidTime::now().micros();
    feeds::logs(&store, "vesper", PANIC).unwrap();
    let hours = error_hours(&store);
    let [(start, 1, times)] = &hours[..] else {
        panic!("{hours:?}");
    };
    // It has the precision of a second.
    assert!(times[0] > before - 1_000_000 && times[0] <= ValidTime::now().micros());
    assert!((0..3_600_000_000).contains(&(times[0] - start)));
    let (error, _) = one(&store, NodeLabel::ErrorSignature, "severity", "fatal");
    let since = store
        .get(&error)
        .unwrap()
        .and_then(Found::live)
        .unwrap()
        .since
        .micros();
    assert_eq!(since, times[0]);
}

#[test]
fn a_log_without_times_counts_once() {
    let (_dir, store) = open();
    // The last error is the first one again, with a time.
    let mixed = format!("{PANIC}2026-12-07T09:30:00Z ERROR late\n{PANIC}ERROR late\n");
    let first = time("2026-12-07T10:59:59Z");
    let later = time("2026-12-07T11:00:01Z");
    for text in [PANIC, &mixed] {
        feeds::logs_at(&store, "vesper", text, first).unwrap();
        let hours = error_hours(&store);
        let again = feeds::logs_at(&store, "vesper", text, later).unwrap();
        assert_eq!(again.receipt.nodes.versions(), 0, "{text}");
        assert_eq!(again.receipt.edges.versions(), 0, "{text}");
        assert_eq!(error_hours(&store), hours);
    }
    // Another text is another log, and has its own time.
    let other = format!("{PANIC}{PANIC}");
    feeds::logs_at(&store, "vesper", &other, later).unwrap();
    let eleven = micros("2026-12-07T11:00:00Z");
    let came = later.micros();
    assert_eq!(
        error_hours(&store).last(),
        Some(&(eleven, 2, vec![came, came]))
    );
}

#[test]
fn a_time_in_the_log_wins_over_the_time_when_it_came() {
    let (_dir, store) = open();
    let text = format!("2026-12-07T09:30:00Z ERROR late\n{PANIC}");
    feeds::logs_at(&store, "vesper", &text, time("2026-12-07T10:20:00Z")).unwrap();
    let hour = |start: &str, at: &str| (micros(start), 1, vec![micros(at)]);
    assert_eq!(
        error_hours(&store),
        [
            hour("2026-12-07T09:00:00Z", "2026-12-07T09:30:00Z"),
            hour("2026-12-07T10:00:00Z", "2026-12-07T10:20:00Z"),
        ]
    );
}

#[test]
fn a_log_that_was_stored_under_1970_gets_its_time_when_it_comes_again() {
    let (_dir, store) = open();
    let text = format!("2026-12-07T09:30:00Z ERROR late\n{PANIC}");
    let before = ValidTime::now().micros();
    // An earlier version gave this time to a line without one.
    feeds::logs_at(&store, "vesper", &text, ValidTime::from_micros(0)).unwrap();
    let wrong = error_hours(&store);
    assert_eq!(wrong[0], (0, 1, vec![0]));
    feeds::logs_at(&store, "vesper", &text, time("2026-12-08T10:00:00Z")).unwrap();
    let hours = error_hours(&store);
    assert_eq!(hours.len(), 2, "{hours:?}");
    assert_eq!(hours[0], wrong[1]);
    // The store knows when it learned of the error.
    let came = hours[1].2[0];
    assert!(came > before - 1_000_000 && came <= ValidTime::now().micros());
    let again = feeds::logs(&store, "vesper", &text).unwrap();
    assert_eq!(again.receipt.nodes.versions(), 0);
    assert_eq!(error_hours(&store), hours);
}

#[test]
fn an_error_names_the_places_of_its_backtrace() {
    let (_dir, store) = open();
    let trace = |line: u32| {
        format!(
            "2026-12-07T10:00:00Z ERROR crash\nstack backtrace:\n   0: app::beta::run\n             \
             at ./src/run.rs:{line}\n   1: core::panicking::panic\n             \
             at /rustc/abc/library/core/src/panicking.rs:9\n   2: app::main\n"
        )
    };
    feeds::logs(&store, "vesper", &trace(7)).unwrap();
    let (error, said) = one(&store, NodeLabel::ErrorSignature, "severity", "error");
    assert_eq!(text(&said, "frames").lines().count(), 3);
    let places = || {
        let edges = store.links(&error).unwrap();
        let edges = edges
            .iter()
            .filter(|edge| edge.label == EdgeLabel::Mentions);
        let places = edges.map(|edge| {
            let place = live(&store, &edge.target);
            let line = place.get("line").map(|line| format!("{line:?}"));
            let part = |name| place.get(name).map_or("-", |_| text(&place, name));
            format!("{} {} {line:?}", part("function"), part("file"))
        });
        places.collect::<BTreeSet<_>>()
    };
    let run = |line: i64| {
        let line = Some(format!("{:?}", Value::from(line)));
        format!("run src/run.rs {line:?}")
    };
    let main = "main - None".to_owned();
    // A place in a library is only in the text.
    assert_eq!(places(), BTreeSet::from([main.clone(), run(7)]));

    // The same error at another line, after a change of the code.
    let later = trace(9).replace("12-07", "12-08");
    feeds::logs(&store, "vesper", &later).unwrap();
    assert_eq!(places(), BTreeSet::from([main, run(9)]));
}

#[test]
fn a_task_keeps_each_state_that_a_project_file_has() {
    let (_dir, store) = open();
    let first = task("open", "2026-09-16T05:30:00Z");
    let second = task("in_progress", "2026-09-17T05:30:00Z");
    let file = [HEADER, &first, CRITERION, &second].join("\n");
    let done = feeds::project(&store, &file).unwrap();
    assert_eq!((done.unlinked.len(), done.no_place.len()), (0, 0));
    let handle = ".egregore%2Ftasks%2Fdemo.jsonl:fix";
    let (node, now) = one(&store, NodeLabel::Task, "handle", handle);
    let said = [
        "kind",
        "status",
        "title",
        "text",
        "priority",
        "assignees",
        "labels",
    ];
    assert_eq!(
        said.map(|name| text(&now, name)),
        [
            "local",
            "in_progress",
            "Fix the loop",
            "It never ends.",
            "high",
            "vesper",
            "bug"
        ]
    );
    let then = store.get_at(&node, time("2026-09-16T12:00:00Z")).unwrap();
    let then = then.and_then(Found::live).unwrap().properties;
    assert_eq!(text(&then, "status"), "open");
    let (criterion, said) = one(&store, NodeLabel::Criterion, "status", "unverified");
    assert_eq!(text(&said, "text"), "It ends.");
    let edge = EdgeRef::new(node, EdgeLabel::Contains, criterion);
    assert!(store.edge(&edge).unwrap().is_some());
}

#[test]
fn a_project_file_that_comes_again_goes_through_no_old_state() {
    let (_dir, store) = open();
    let states = [
        ("open", "2026-09-16T05:30:00Z"),
        ("in_progress", "2026-09-17T05:30:00Z"),
        ("open", "2026-09-18T05:30:00Z"),
        ("closed_completed", "2026-09-19T05:30:00Z"),
    ];
    let lines = states.map(|(status, updated)| task(status, updated));
    // It stopped after the second state. The next call goes on from there.
    let part = [HEADER, &lines[0], &lines[1]].join("\n");
    feeds::project(&store, &part).unwrap();
    let file = [HEADER, &lines.join("\n")].join("\n");
    for new in [2, 0] {
        let done = feeds::project(&store, &file).unwrap();
        assert_eq!(done.receipt.nodes.versions(), new);
        assert_eq!(done.receipt.edges.versions(), 0);
    }
    let handle = ".egregore%2Ftasks%2Fdemo.jsonl:fix";
    let (node, _) = one(&store, NodeLabel::Task, "handle", handle);
    let history = store.history(&node).unwrap().into_iter();
    let said: Vec<_> = history
        .filter_map(Found::live)
        .map(|version| {
            (
                text(&version.properties, "status").to_owned(),
                version.since,
            )
        })
        .collect();
    assert_eq!(
        said,
        states.map(|(status, updated)| (status.to_owned(), time(updated)))
    );
}

#[test]
fn a_copy_of_an_old_store_leaves_a_newer_state_alone() {
    let (_dir, store) = open();
    let old = task("open", "2026-09-16T05:30:00Z");
    let new = task("closed_completed", "2026-09-19T05:30:00Z");
    let records = project(&[HEADER, &old]);
    let done = copy_reports(&store, &records, &Copied::All).unwrap();
    assert!(done.receipt.nodes.created > 0);
    let id = records.iter().find(|r| r.node_kind_name() == Some("Task"));
    let node = find(&store, id.unwrap().id()).unwrap().unwrap();
    assert_eq!(text(&live(&store, &node), "status"), "open");

    // A feed knows more than the old store. A copy that goes on after a stop
    // must not take that back.
    write_reports(&store, &project(&[HEADER, &new]), None, Dangling::LeaveOut).unwrap();
    for copied in [
        Copied::All,
        Copied::Only(BTreeSet::from([node.clone()])),
        Copied::Only(BTreeSet::new()),
    ] {
        let done = copy_reports(&store, &records, &copied).unwrap();
        assert_eq!(done.receipt.nodes.versions(), 0, "{copied:?}");
        assert_eq!(text(&live(&store, &node), "status"), "closed_completed");
    }
}

#[test]
fn a_copied_hour_leaves_the_spans_that_a_feed_sent() {
    let (_dir, store) = open();
    let newer = SPAN
        .replace("\"count\":51", "\"count\":60")
        .replace("[10,40]", "[10,49]");
    feeds::spans(&store, Some("acme/app"), &newer).unwrap();
    let other = SPAN.replace("execute_tool {name}", "chat");
    let old = [SPAN, &other].join("\n");
    let old = import_span_rollups(&old, &pick_repository_id("acme/app")).unwrap();
    copy_reports(&store, old.records(), &Copied::All).unwrap();
    let (_, said) = one(&store, NodeLabel::SpanHour, "service", "littleguy");
    let spans = hour_of(&said);
    let counts: BTreeSet<u64> = spans.values().map(|hour| hour.count).collect();
    // The feed has the last word on its span, and the old store adds the other.
    assert_eq!(counts, BTreeSet::from([51, 60]));
}

#[test]
fn a_copied_deletion_leaves_what_a_feed_said_later() {
    let old = project(&[HEADER, &task("open", "2026-09-16T05:30:00Z")]);
    let new = project(&[HEADER, &task("closed_completed", "2026-09-19T05:30:00Z")]);
    let id = old.iter().find(|r| r.node_kind_name() == Some("Task"));
    let id = id.unwrap().id().to_owned();
    let gone = GraphRecord::from_json_str(&format!(
        r#"{{"record_type":"tombstone","id":"project:v1:gone","schema_version":1,"deleted_id":"{id}","summary":"removed"}}"#
    ))
    .unwrap();
    let mut both = old;
    both.push(gone.clone());
    let live_after = |fed: Option<&[GraphRecord]>, copied: &[GraphRecord]| {
        let (_dir, store) = open();
        if let Some(fed) = fed {
            write_reports(&store, fed, None, Dangling::LeaveOut).unwrap();
        }
        copy_reports(&store, copied, &Copied::All).unwrap();
        let node = find(&store, &id).unwrap().unwrap();
        live_or_none(&store, &node).is_some()
    };
    // The old store can hold the report and its deletion, or the deletion only.
    assert!(live_after(Some(&new), &both));
    assert!(live_after(Some(&new), &[gone]));
    // With no later word of a feed, the deletion counts.
    assert!(!live_after(None, &both));
}

/// Warden: what an agent says that it ran is agent memory, also when the
/// record has the kind of a check. A `CommandEvidence` is always agent memory, so
/// its kind tells: see `a_check_that_an_agent_wrote_verifies_no_claim`.
#[test]
fn what_an_agent_ran_is_no_check() {
    let kinds = [
        NodeKind::Verification,
        NodeKind::TestRun,
        NodeKind::CommandRun,
        NodeKind::CIStatus,
        NodeKind::BenchmarkRun,
        NodeKind::CoverageReport,
        NodeKind::ProofResult,
    ];
    for kind in kinds {
        let (_dir, store) = open();
        let said = |id: &str| {
            let summary = "CommandRun exit=0".to_owned();
            let mut record = GraphRecord::node(id.to_owned(), kind, None, None, None, summary);
            if let GraphRecord::Node {
                observed_at,
                exit_code,
                ..
            } = &mut record
            {
                *observed_at = Some("2026-12-07T10:00:00Z".into());
                *exit_code = Some(0);
            }
            record
        };
        let ran = agent_memory_stable_id(&["node", "ran"]);
        let checked = verification_stable_id(&["node", "checked"]);
        let records = [said(&ran), said(&checked)];
        let done = copy_reports(&store, &records, &Copied::All).unwrap();
        assert_eq!(find(&store, &ran).unwrap(), None, "{kind:?}");
        assert_eq!(done.no_place, BTreeMap::from([(kind.as_str(), 1)]));
        let check = find(&store, &checked).unwrap().unwrap();
        assert_eq!(check.label, NodeLabel::Check, "{kind:?}");
    }
}

#[test]
fn a_deletion_counts_after_a_report_of_the_same_batch() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("demo.jsonl");
    let line = task("open", "2026-09-16T05:30:00Z");
    std::fs::write(&path, [HEADER, &line].join("\n")).unwrap();
    let read = import_local_tasks(&path, dir.path(), &local_project::ImportOptions::default());
    let mut records = read.unwrap().graph.records().to_vec();
    let id = records.iter().find(|r| r.node_kind_name() == Some("Task"));
    let id = id.unwrap().id().to_owned();
    let gone = format!(
        r#"{{"record_type":"tombstone","id":"project:v1:gone","schema_version":1,"deleted_id":"{id}","summary":"removed"}}"#
    );
    records.push(GraphRecord::from_json_str(&gone).unwrap());

    // The node is new, then deleted, then there again.
    let (_dir, store) = open();
    for (round, versions) in [(1, 2), (2, 0)] {
        let done = write_reports(&store, &records, None, Dangling::LeaveOut).unwrap();
        let node = find(&store, &id).unwrap().unwrap();
        assert!(live_or_none(&store, &node).is_none(), "round {round}");
        assert_eq!(done.receipt.nodes.versions(), versions, "round {round}");
    }
    records.pop();
    write_reports(&store, &records, None, Dangling::LeaveOut).unwrap();
    let node = find(&store, &id).unwrap().unwrap();
    assert!(live_or_none(&store, &node).is_some());
}

/// The records of a project file with these lines.
fn project(lines: &[&str]) -> Vec<GraphRecord> {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("demo.jsonl");
    std::fs::write(&path, lines.join("\n")).unwrap();
    let read = import_local_tasks(&path, dir.path(), &local_project::ImportOptions::default());
    read.unwrap().graph.records().to_vec()
}

#[test]
fn a_state_takes_back_a_link_that_waits_for_its_other_end() {
    let task_of = |lines: &[&str]| -> GraphRecord {
        let records = project(lines);
        let task = |record: &&GraphRecord| record.node_kind_name() == Some("Task");
        records.iter().find(task).unwrap().clone()
    };
    let old = task("open", "2026-09-16T05:30:00Z");
    let new = task("in_progress", "2026-09-17T05:30:00Z");
    let other = old.replace("\"fix\"", "\"other\"");
    let (new, other) = (task_of(&[HEADER, &new]), task_of(&[HEADER, &other]));
    // The first state names a task that comes later in the batch.
    let mut old = serde_json::to_value(task_of(&[HEADER, &old])).unwrap();
    old["evidence_links"] = serde_json::json!([{
        "target_record_id": other.id(), "target_domain": "project",
        "relation": "MENTIONS", "confidence": "1.0",
    }]);
    let old = GraphRecord::from_json_str(&old.to_string()).unwrap();
    for (records, links) in [
        (vec![old.clone(), other.clone()], 1),
        (vec![old, new.clone(), other], 0),
    ] {
        let (_dir, store) = open();
        write_reports(&store, &records, None, Dangling::LeaveOut).unwrap();
        let node = find(&store, new.id()).unwrap().unwrap();
        assert_eq!(store.links(&node).unwrap().len(), links);
    }
}

#[test]
fn an_hour_that_its_batch_deletes_is_not_written() {
    let graph = import_span_rollups(SPAN, "").unwrap();
    let mut records = graph.records().to_vec();
    let bucket = |record: &&GraphRecord| record.node_kind_name() == Some("SpanBucket");
    let id = records.iter().find(bucket).unwrap().id();
    let gone = format!(
        r#"{{"record_type":"tombstone","id":"log:v1:gone","schema_version":1,"deleted_id":"{id}","summary":"removed"}}"#
    );
    records.push(GraphRecord::from_json_str(&gone).unwrap());
    let (_dir, store) = open();
    write_reports(&store, &records, None, Dangling::LeaveOut).unwrap();
    let service = Value::from("littleguy");
    let hours = store.with(NodeLabel::SpanHour, "service", &service);
    assert_eq!(hours.unwrap(), []);
}

#[test]
fn a_bad_line_writes_nothing() {
    let (_dir, store) = open();
    let runs = format!("{RUN}\n{{\"format\":\"littleguy-run/1\"}}");
    assert!(matches!(
        feeds::runs(&store, &runs),
        Err(FeedError::Line(_))
    ));
    let project = format!(
        "{HEADER}\n{}",
        task("no such status", "2026-09-16T05:30:00Z")
    );
    assert!(matches!(
        feeds::project(&store, &project),
        Err(FeedError::Line(_))
    ));
    assert!(matches!(
        feeds::project(&store, RUN),
        Err(FeedError::Header)
    ));
    assert_eq!(store.totals().nodes, 0);
}

#[test]
fn nothing_there_is_not_found() {
    let (_dir, store) = open();
    assert_eq!(find(&store, "project:v1:0123").unwrap(), None);
    assert_eq!(find(&store, "Task:0123").unwrap(), None);
    let done = write_reports(&store, &[], None, Dangling::Refuse).unwrap();
    assert_eq!(done.receipt.nodes, made(0));
}

/// Answers the paths of GitHub's API with `answers`, in a thread. Another path
/// has an empty list.
fn github(answers: Vec<(&'static str, String)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let request = lines.next().unwrap().unwrap();
            while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
            let path = request.split([' ', '?']).nth(1).unwrap();
            let body = answers.iter().find(|(at, _)| *at == path);
            let body = body.map_or("[]", |(_, body)| body);
            let length = body.len();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    base
}

const ISSUE: &str = r#"[{"number":1,"title":"It loops","body":"Body one.","state":"open","labels":[{"name":"bug","color":"f00"}],"assignees":[{"login":"alice"}],"user":{"login":"reporter"},"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-02T00:00:00Z","html_url":"https://github.com/acme/app/issues/1"}]"#;
const PULL: &str = r#"[{"number":7,"title":"Stop the loop","body":"Closes #1","state":"open","draft":false,"labels":[],"assignees":[],"user":{"login":"dev"},"requested_reviewers":[{"login":"bob"}],"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-03T00:00:00Z","head":{"ref":"feature","sha":"abc123"},"base":{"ref":"main","sha":"def456"},"html_url":"https://github.com/acme/app/pull/7"}]"#;
const REMARK: &str = r#"[{"id":201,"body":"Why here?","user":{"login":"bob"},"path":"src/run.rs","line":12,"commit_id":"abc123","original_commit_id":"abc123","pull_request_url":"https://api.github.com/repos/acme/app/pulls/7","created_at":"2026-01-03T01:00:00Z","updated_at":"2026-01-03T01:00:00Z","html_url":"https://github.com/acme/app/pull/7#discussion_r201"}]"#;

#[test]
fn github_gives_tasks_and_reviews() {
    let (_dir, store) = open();
    // The code feed has read the file of the review.
    let file = NodeRef::new(NodeLabel::File, "file");
    let mut code = Batch::new(ValidTime::from_micros(0));
    code.put(
        file.clone(),
        Properties::from([("path", "acme/app/src/run.rs".into())]),
    )
    .unwrap();
    store.apply(&code).unwrap();

    let base = github(vec![
        ("/repos/acme/app", "{}".to_owned()),
        ("/repos/acme/app/issues", ISSUE.to_owned()),
        ("/repos/acme/app/pulls", PULL.to_owned()),
        ("/repos/acme/app/pulls/comments", REMARK.to_owned()),
    ]);
    let options = ImportOptions {
        source_repo: "acme/app",
        api_base: base.clone(),
        token: None,
        token_file: None,
        code_graph: None,
        transaction_time: Some("2026-02-01T00:00:00Z".to_owned()),
        no_backoff: true,
    };
    let fresh = State::fresh("acme/app", &base);
    let (done, state) = feeds::github(&store, &options, fresh).unwrap();
    assert_eq!((&done.unlinked[..], done.no_place.len()), (&[][..], 0));

    let (issue, said) = one(&store, NodeLabel::Task, "handle", "acme/app#1");
    let names = ["kind", "title", "text", "labels", "assignees", "url"];
    assert_eq!(
        names.map(|name| text(&said, name)),
        [
            "issue",
            "It loops",
            "Body one.",
            "bug",
            "alice",
            "https://github.com/acme/app/issues/1"
        ]
    );
    let updated = time("2026-01-02T00:00:00Z").micros();
    assert_eq!(said.get("updated"), Some(&Value::from(updated)));
    let (pull, said) = one(&store, NodeLabel::Task, "handle", "acme/app#7");
    let names = ["kind", "head_sha", "head_ref", "base_ref", "reviewers"];
    assert_eq!(
        names.map(|name| text(&said, name)),
        ["pull_request", "abc123", "feature", "main", "bob"]
    );

    let (review, said) = one(&store, NodeLabel::Review, "commit", "abc123");
    let names = ["author", "text", "file"];
    assert_eq!(
        names.map(|name| text(&said, name)),
        ["bob", "Why here?", "src/run.rs"]
    );
    assert_eq!(said.get("first_line"), Some(&Value::from(12)));
    let about = |target: &NodeRef| {
        let edge = EdgeRef::new(review.clone(), EdgeLabel::About, target.clone());
        store.edge(&edge).unwrap().is_some()
    };
    assert_eq!(
        (about(&pull), about(&file), about(&issue)),
        (true, true, false)
    );

    // What did not change adds nothing.
    let nodes = store.totals().nodes;
    let (done, _) = feeds::github(&store, &options, state).unwrap();
    assert_eq!(
        (done.receipt.nodes.versions(), store.totals().nodes),
        (0, nodes)
    );
}
