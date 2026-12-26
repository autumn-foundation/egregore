//! Blast radius of a change across every domain (ADR 0008).
//!
//! One call answers "what does this change touch?" for a code handle or a
//! commit range. It composes shipped lanes and adds no node kind, edge label,
//! or trust class:
//!
//! - `code` — [`change_impact_context`] (#76) over the anchor set.
//! - `tests` — [`covering_tests`](super::covering_tests()) (#126) for every symbol in the anchor set,
//!   plus the anchor symbols that no recorded test reaches.
//! - `project` — in-flight tasks whose footprint (#150, the same
//!   [`in_flight_task_footprints`] the overlap lane pairs over) meets the
//!   radius.
//! - `history` — [`failure_history_context`] (#188) over the anchor set.
//! - `runtime` — error signatures whose backtrace frames resolve into the
//!   radius (`FRAME_RESOLVES_TO`, #322), `resolved` or `path_only` only.
//!   Span signatures whose code location resolves into the radius join it,
//!   with the count, errors and p95 of their last seven days of buckets
//!   (ADR `spans-in-the-index`). A span resolves when the lane runs, with
//!   the ladder of `resolve-frames`, so a feed needs no resolution pass.
//!
//! The radius is the anchor set plus every live code-graph node the `code`
//! section reached. Every row is a lead to inspect, never proof of breakage,
//! and absence of a row is not proof that a change is safe.

use std::collections::{BTreeMap, BTreeSet};

use super::liveness::Liveness;
use super::span_stats::{SPAN_WINDOW_HOURS, SpanBuckets, SpanWindow};
use super::{
    CallerIndex, ChangeImpactContext, CoveringTestRow, FailureHistoryContext, FailureTargetKind,
    InFlightTaskFootprint, RangeDeltas, RepositoryIndex, ResolvedFailureTarget,
    TASK_OVERLAP_IN_FLIGHT_STATUSES, change_impact_context, failure_history_context,
    in_flight_task_footprints,
};
use crate::ir::{EdgeLabel, FrameResolution, GraphRecord, NodeKind};
use crate::log_resolve::{SpanBasis, SpanOutcome, resolve_spans};

/// Default hop depth of the `code` section.
pub const BLAST_RADIUS_DEFAULT_DEPTH: usize = 2;

/// Largest accepted hop depth of the `code` section.
pub const BLAST_RADIUS_MAX_DEPTH: usize = 5;

/// Hop bound of the covering-tests walk for each anchor symbol.
pub const BLAST_RADIUS_TEST_DEPTH: usize = 5;

/// Disclaimer carried by every blast-radius envelope.
pub const BLAST_RADIUS_DISCLAIMER: &str = "Rows are blast-radius LEADS to inspect before a change \
     lands, never proof of breakage. Absence of a row is not proof that a change is safe: the \
     radius only covers what the store records.";

/// One test that reaches an anchor symbol.
#[derive(Debug, Clone)]
pub struct BlastTest<'a> {
    /// The covering-tests row (test record, hop, path).
    pub row: CoveringTestRow<'a>,
    /// The anchor symbol the test reaches.
    pub anchor_id: &'a str,
}

/// One in-flight task whose footprint meets the radius.
#[derive(Debug, Clone)]
pub struct BlastTask<'a> {
    /// The task and its full footprint.
    pub footprint: InFlightTaskFootprint<'a>,
    /// Footprint handles inside the radius, ascending by record ID.
    pub shared_ids: Vec<&'a str>,
}

/// One error signature whose frame resolves into the radius.
#[derive(Debug, Clone)]
pub struct BlastSignature<'a> {
    /// The `ErrorSignature` node.
    pub signature: &'a GraphRecord,
    /// The `FRAME_RESOLVES_TO` edge.
    pub edge: &'a GraphRecord,
    /// The radius record the frame resolves to.
    pub target_id: &'a str,
    /// The frame resolution of the edge (`resolved` or `path_only`).
    pub frame_resolution: FrameResolution,
}

/// One span signature whose code location resolves into the radius.
#[derive(Debug, Clone)]
pub struct BlastSpan<'a> {
    /// The `SpanSignature` node.
    pub signature: &'a GraphRecord,
    /// The radius record the span resolves to.
    pub target_id: &'a str,
    /// The ladder outcome (`resolved` or `path_only`).
    pub frame_resolution: FrameResolution,
    /// How the view of the span was chosen.
    pub basis: SpanBasis,
    /// The commit of a pinned view.
    pub at_commit: Option<&'a str>,
    /// The merged buckets of the window.
    pub window: SpanWindow,
}

/// The blast radius of one anchor set.
#[derive(Debug)]
pub struct BlastRadius<'a> {
    /// Live anchor record IDs, ascending.
    pub anchor_ids: Vec<&'a str>,
    /// Every live record ID in the radius (anchors plus code leads), ascending.
    pub radius_ids: BTreeSet<&'a str>,
    /// The `code` section.
    pub code: ChangeImpactContext<'a>,
    /// The `tests` section: covering tests, ordered by (hop, test ID, anchor).
    pub tests: Vec<BlastTest<'a>>,
    /// Anchor symbols with no recorded covering test, ascending.
    pub untested_symbols: Vec<&'a GraphRecord>,
    /// The `project` section: in-flight tasks meeting the radius. `None`
    /// when the store holds no task at all.
    pub tasks: Option<Vec<BlastTask<'a>>>,
    /// The `history` section.
    pub failures: FailureHistoryContext<'a>,
    /// The `runtime` section, ordered by (signature ID, target ID, edge ID).
    pub runtime: Vec<BlastSignature<'a>>,
    /// The span rows of the `runtime` section, ordered by (signature ID,
    /// target ID).
    pub runtime_spans: Vec<BlastSpan<'a>>,
    /// The last hour of the span window: the newest bucket hour in the
    /// store. `None` when the store holds no span bucket.
    pub span_window_end: Option<chrono::DateTime<chrono::Utc>>,
    /// The hours of the span window.
    pub span_window_hours: u32,
}

/// Builds the anchor set of a commit range from its symbol deltas.
///
/// Added, modified and removed symbols are anchors: a removed symbol's
/// callers are the breakage a reviewer must see. A range that changed no
/// symbol falls back to its added and modified files.
#[must_use]
pub fn blast_radius_range_target(deltas: &RangeDeltas<'_>, handle: &str) -> ResolvedFailureTarget {
    let symbols: Vec<&str> = deltas
        .added_symbols
        .iter()
        .chain(&deltas.modified_symbols)
        .chain(&deltas.removed_symbols)
        .map(|item| item.record_id)
        .collect();
    let files: Vec<&str> = deltas
        .added_files
        .iter()
        .chain(&deltas.modified_files)
        .map(|item| item.record_id)
        .collect();
    range_target(handle, &symbols, &files)
}

/// The anchor rule of [`blast_radius_range_target`]: symbols first, files
/// only when no symbol changed.
fn range_target(handle: &str, symbols: &[&str], files: &[&str]) -> ResolvedFailureTarget {
    let chosen = if symbols.is_empty() { files } else { symbols };
    ResolvedFailureTarget {
        handle: handle.to_owned(),
        kind: FailureTargetKind::WorkingSet,
        anchor_ids: chosen.iter().map(|id| (*id).to_owned()).collect(),
        seed_failures: BTreeSet::new(),
        stale: false,
    }
}

/// Computes the blast radius of a resolved code target.
///
/// `target` comes from [`super::resolve_failure_handle`] or
/// [`blast_radius_range_target`]. `depth` bounds the `code` section and is
/// clamped to `1..=BLAST_RADIUS_MAX_DEPTH`. Deterministic: every section is
/// canonically ordered, so an unchanged store yields identical output.
#[must_use]
pub fn blast_radius<'a>(
    records: &'a [GraphRecord],
    target: &ResolvedFailureTarget,
    depth: usize,
    repo_index: &RepositoryIndex,
    repo_scope: Option<&str>,
) -> BlastRadius<'a> {
    let depth = depth.clamp(1, BLAST_RADIUS_MAX_DEPTH);
    let liveness = Liveness::new(records);
    let mut live_nodes: BTreeMap<&'a str, &'a GraphRecord> = BTreeMap::new();
    for record in records {
        if let GraphRecord::Node { id, .. } = record
            && !liveness.deleted(id)
        {
            live_nodes.insert(id.as_str(), record);
        }
    }

    let anchor_ids: Vec<&'a str> = target
        .anchor_ids
        .iter()
        .filter_map(|id| live_nodes.get_key_value(id.as_str()).map(|(key, _)| *key))
        .collect();

    let code = change_impact_context(records, target, depth, repo_index, repo_scope);
    // A change to a file changes the symbols that it holds, so they are in its
    // radius too, also when nothing calls them.
    let anchor_symbols = anchor_symbols(records, &liveness, &live_nodes, &anchor_ids);
    let mut radius_ids: BTreeSet<&'a str> = anchor_ids.iter().copied().collect();
    radius_ids.extend(anchor_symbols.iter().map(|symbol| symbol.id()));
    let changed_ids = radius_ids.clone();
    for lead in code
        .direct_callers
        .iter()
        .chain(&code.direct_callees)
        .chain(&code.referencing_files)
        .chain(&code.implementation_symbols)
        .chain(&code.containing_context)
        .chain(&code.construction_sites)
    {
        radius_ids.insert(lead.record.id());
    }

    let mut tests: Vec<BlastTest<'a>> = Vec::new();
    let mut untested_symbols: Vec<&'a GraphRecord> = Vec::new();
    let callers = CallerIndex::new(records);
    for anchor in &anchor_symbols {
        let rows = callers.covering_rows(anchor.id(), BLAST_RADIUS_TEST_DEPTH);
        if rows.is_empty() {
            untested_symbols.push(anchor);
        }
        tests.extend(rows.into_iter().map(|row| BlastTest {
            row,
            anchor_id: anchor.id(),
        }));
    }
    tests.sort_by(|a, b| {
        a.row
            .hop
            .cmp(&b.row.hop)
            .then_with(|| a.row.record.id().cmp(b.row.record.id()))
            .then_with(|| a.anchor_id.cmp(b.anchor_id))
    });

    let in_flight: BTreeSet<String> = TASK_OVERLAP_IN_FLIGHT_STATUSES
        .iter()
        .map(|status| (*status).to_owned())
        .collect();
    let tasks = in_flight_task_footprints(records, &in_flight).map(|footprints| {
        footprints
            .into_iter()
            .filter_map(|footprint| {
                let shared_ids: Vec<&'a str> = footprint
                    .handles
                    .keys()
                    .copied()
                    .filter(|id| radius_ids.contains(id))
                    .collect();
                (!shared_ids.is_empty()).then_some(BlastTask {
                    footprint,
                    shared_ids,
                })
            })
            .collect()
    });

    let failure_target = ResolvedFailureTarget {
        handle: target.handle.clone(),
        kind: FailureTargetKind::WorkingSet,
        anchor_ids: changed_ids.iter().map(|id| (*id).to_owned()).collect(),
        seed_failures: BTreeSet::new(),
        stale: false,
    };
    let failures = failure_history_context(records, &failure_target);

    let runtime = runtime_signatures(records, &liveness, &live_nodes, &radius_ids);
    let buckets = SpanBuckets::build(records);
    let span_window_end = buckets.newest_hour();
    let runtime_spans = runtime_spans(records, &radius_ids, &buckets);

    BlastRadius {
        anchor_ids,
        radius_ids,
        code,
        tests,
        untested_symbols,
        tasks,
        failures,
        runtime,
        runtime_spans,
        span_window_end,
        span_window_hours: SPAN_WINDOW_HOURS,
    }
}

/// Span signatures whose code location resolves into the radius.
fn runtime_spans<'a>(
    records: &'a [GraphRecord],
    radius_ids: &BTreeSet<&'a str>,
    buckets: &SpanBuckets<'a>,
) -> Vec<BlastSpan<'a>> {
    let mut rows = Vec::new();
    for resolution in resolve_spans(records) {
        let (target, frame_resolution) = match &resolution.outcome {
            SpanOutcome::Resolved(target) => (target, FrameResolution::Resolved),
            SpanOutcome::PathOnly(target) => (target, FrameResolution::PathOnly),
            SpanOutcome::NoLocation
            | SpanOutcome::External
            | SpanOutcome::Ambiguous(_)
            | SpanOutcome::Unresolved => continue,
        };
        let Some(target_id) = radius_ids.get(target.target_id.as_str()).copied() else {
            continue;
        };
        let window = buckets
            .newest_hour()
            .map_or_else(SpanWindow::default, |end| {
                buckets.window(resolution.signature.id(), end, SPAN_WINDOW_HOURS)
            });
        rows.push(BlastSpan {
            signature: resolution.signature,
            target_id,
            frame_resolution,
            basis: resolution.basis,
            at_commit: resolution.at_commit,
            window,
        });
    }
    rows.sort_by(|a, b| {
        a.signature
            .id()
            .cmp(b.signature.id())
            .then_with(|| a.target_id.cmp(b.target_id))
    });
    rows
}

/// The symbols that a change to the anchors changes: every anchor symbol, plus
/// every symbol that an anchor file holds, nested modules and methods
/// included. The `tests` section reports the covering tests of each.
fn anchor_symbols<'a>(
    records: &'a [GraphRecord],
    liveness: &Liveness<'a>,
    live_nodes: &BTreeMap<&'a str, &'a GraphRecord>,
    anchor_ids: &[&'a str],
) -> Vec<&'a GraphRecord> {
    let is_symbol = |record: &GraphRecord| {
        matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::Symbol,
                ..
            }
        )
    };
    let anchor_files: BTreeSet<&str> = anchor_ids
        .iter()
        .copied()
        .filter(|id| {
            matches!(
                live_nodes.get(id),
                Some(GraphRecord::Node {
                    kind: NodeKind::File,
                    ..
                })
            )
        })
        .collect();
    let mut symbols: BTreeMap<&'a str, &'a GraphRecord> = anchor_ids
        .iter()
        .filter_map(|id| live_nodes.get(id).copied())
        .filter(|record| is_symbol(record))
        .map(|record| (record.id(), record))
        .collect();
    // A file holds its symbols through containers: an inline module
    // CONTAINS its items, and an owner DEFINES its methods. So the walk
    // follows both labels down from each anchor file.
    let mut children: BTreeMap<&'a str, Vec<&'a str>> = BTreeMap::new();
    for (index, record) in records.iter().enumerate() {
        if let GraphRecord::Edge {
            id,
            label: EdgeLabel::Defines | EdgeLabel::Contains,
            source,
            target,
            ..
        } = record
            && !liveness.deleted(id)
            && liveness.is_latest_edge_version(id, index)
            && live_nodes.contains_key(target.as_str())
        {
            children
                .entry(source.as_str())
                .or_default()
                .push(target.as_str());
        }
    }
    let mut seen: BTreeSet<&'a str> = anchor_files.clone();
    let mut frontier: Vec<&'a str> = anchor_files.into_iter().collect();
    while let Some(parent) = frontier.pop() {
        for &child in children.get(parent).map_or(&[][..], Vec::as_slice) {
            if !seen.insert(child) {
                continue;
            }
            if let Some(record) = live_nodes.get(child)
                && is_symbol(record)
            {
                symbols.insert(record.id(), record);
            }
            frontier.push(child);
        }
    }
    symbols.into_values().collect()
}

/// Error signatures whose `FRAME_RESOLVES_TO` edge lands inside the radius.
fn runtime_signatures<'a>(
    records: &'a [GraphRecord],
    liveness: &Liveness<'a>,
    live_nodes: &BTreeMap<&'a str, &'a GraphRecord>,
    radius_ids: &BTreeSet<&'a str>,
) -> Vec<BlastSignature<'a>> {
    let mut rows: Vec<BlastSignature<'a>> = Vec::new();
    for (index, edge) in records.iter().enumerate() {
        let GraphRecord::Edge {
            id,
            label: EdgeLabel::FrameResolvesTo,
            source,
            target,
            ..
        } = edge
        else {
            continue;
        };
        if liveness.deleted(id) || !liveness.is_latest_edge_version(id, index) {
            continue;
        }
        let Some(frame_resolution) = edge.frame_resolution() else {
            continue;
        };
        if !matches!(
            frame_resolution,
            FrameResolution::Resolved | FrameResolution::PathOnly
        ) {
            continue;
        }
        let Some(target_id) = radius_ids.get(target.as_str()).copied() else {
            continue;
        };
        let Some(signature) = live_nodes.get(source.as_str()).copied() else {
            continue;
        };
        if !matches!(
            signature,
            GraphRecord::Node {
                kind: NodeKind::ErrorSignature,
                ..
            }
        ) {
            continue;
        }
        rows.push(BlastSignature {
            signature,
            edge,
            target_id,
            frame_resolution,
        });
    }
    rows.sort_by(|a, b| {
        a.signature
            .id()
            .cmp(b.signature.id())
            .then_with(|| a.target_id.cmp(b.target_id))
            .then_with(|| a.edge.id().cmp(b.edge.id()))
    });
    rows
}

#[cfg(test)]
mod tests {
    //! RED-first tests for the blast-radius composition (ADR 0008).
    //!
    //! Fixture: `anchor` is called by `caller`, which `test_caller` (a
    //! stamped test) calls, so the test reaches the anchor at hop 2.
    //! `lonely` has no test. Task `t-open` names `caller` (inside the
    //! radius); `t-done` names the anchor but is closed; `t-far` names an
    //! unrelated symbol. Signature `sig-hit` resolves to `caller`;
    //! `sig-amb` names the anchor only ambiguously and must not appear.
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;
    use crate::query::resolve_failure_handle;

    fn node(id: &str, kind: &str, extra: &serde_json::Value) -> String {
        let mut v = json!({
            "record_type": "node",
            "id": id,
            "kind": kind,
            "schema_version": 1,
            "summary": format!("{kind} {id}"),
        });
        for (k, val) in extra.as_object().expect("extra is an object") {
            v[k] = val.clone();
        }
        v.to_string()
    }

    fn symbol(id: &str, name: &str, path: &str, role: &str) -> String {
        node(
            id,
            "Symbol",
            &json!({
                "name": name,
                "repo_relative_path": path,
                "role": role,
                "span": {"start_byte": 0, "end_byte": 10, "start_line": 1, "end_line": 3},
            }),
        )
    }

    fn task(id: &str, status: &str) -> String {
        node(
            id,
            "Task",
            &json!({
                "title": format!("Task {id}"),
                "status": status,
                "transaction_time": "2026-12-07T00:00:00Z",
            }),
        )
    }

    fn edge(
        id: &str,
        label: &str,
        source: &str,
        target: &str,
        extra: &serde_json::Value,
    ) -> String {
        let mut v = json!({
            "record_type": "edge",
            "id": id,
            "schema_version": 1,
            "label": label,
            "source": source,
            "target": target,
            "summary": format!("{label} {source} -> {target}"),
        });
        for (k, val) in extra.as_object().expect("extra is an object") {
            v[k] = val.clone();
        }
        v.to_string()
    }

    fn fixture() -> Vec<GraphRecord> {
        let none = json!({});
        let lines = [
            node(
                "file:lib",
                "File",
                &json!({"repo_relative_path": "src/lib.rs"}),
            ),
            symbol("sym:anchor", "anchor", "src/lib.rs", "production"),
            symbol("sym:lonely", "lonely", "src/lib.rs", "production"),
            symbol("sym:caller", "caller", "src/app.rs", "production"),
            symbol("sym:test_caller", "test_caller", "tests/app.rs", "test"),
            symbol("sym:far", "far", "src/far.rs", "production"),
            edge("e:def-anchor", "DEFINES", "file:lib", "sym:anchor", &none),
            edge("e:def-lonely", "DEFINES", "file:lib", "sym:lonely", &none),
            edge(
                "e:call-1",
                "CALLS",
                "sym:caller",
                "sym:anchor",
                &json!({"resolution": "resolved"}),
            ),
            edge(
                "e:call-2",
                "CALLS",
                "sym:test_caller",
                "sym:caller",
                &json!({"resolution": "resolved"}),
            ),
            task("task:t-open", "open"),
            task("task:t-done", "closed_completed"),
            task("task:t-far", "open"),
            edge(
                "e:t1",
                "MENTIONS_SYMBOL",
                "task:t-open",
                "sym:caller",
                &none,
            ),
            edge(
                "e:t2",
                "MENTIONS_SYMBOL",
                "task:t-done",
                "sym:anchor",
                &none,
            ),
            edge("e:t3", "MENTIONS_SYMBOL", "task:t-far", "sym:far", &none),
            node("sig:hit", "ErrorSignature", &json!({})),
            node("sig:amb", "ErrorSignature", &json!({})),
            edge(
                "e:f1",
                "FRAME_RESOLVES_TO",
                "sig:hit",
                "sym:caller",
                &json!({"frame_resolution": "resolved", "frame_index": 0}),
            ),
            edge(
                "e:f2",
                "FRAME_RESOLVES_TO",
                "sig:amb",
                "sym:anchor",
                &json!({"frame_resolution": "ambiguous", "frame_index": 0}),
            ),
        ];
        lines
            .iter()
            .map(|l| serde_json::from_str::<GraphRecord>(l).expect("valid fixture line"))
            .collect()
    }

    fn radius_of<'a>(records: &'a [GraphRecord], handle: &str) -> BlastRadius<'a> {
        let index = RepositoryIndex::build(records);
        let target =
            resolve_failure_handle(records, handle, &index, None).expect("handle resolves");
        blast_radius(records, &target, BLAST_RADIUS_DEFAULT_DEPTH, &index, None)
    }

    #[test]
    fn code_section_reaches_the_caller() {
        let records = fixture();
        let radius = radius_of(&records, "anchor");
        assert_eq!(radius.anchor_ids, vec!["sym:anchor"]);
        let callers: Vec<&str> = radius
            .code
            .direct_callers
            .iter()
            .map(|l| l.record.id())
            .collect();
        assert!(callers.contains(&"sym:caller"), "callers: {callers:?}");
        assert!(radius.radius_ids.contains("sym:caller"));
        assert!(!radius.radius_ids.contains("sym:far"));
    }

    #[test]
    fn tests_section_names_transitive_test_and_untested_symbols() {
        let records = fixture();
        let radius = radius_of(&records, "anchor");
        let tests: Vec<(&str, usize)> = radius
            .tests
            .iter()
            .map(|t| (t.row.record.id(), t.row.hop))
            .collect();
        assert_eq!(tests, vec![("sym:test_caller", 2)]);
        assert!(radius.untested_symbols.is_empty());

        let by_file = radius_of(&records, "src/lib.rs");
        let untested: Vec<&str> = by_file.untested_symbols.iter().map(|r| r.id()).collect();
        assert_eq!(untested, vec!["sym:lonely"]);
    }

    #[test]
    fn a_file_anchor_reaches_symbols_nested_in_its_modules() {
        let none = json!({});
        let nested = [
            node(
                "mod:inner",
                "Module",
                &json!({"repo_relative_path": "src/lib.rs"}),
            ),
            symbol("sym:method", "method", "src/lib.rs", "production"),
            edge(
                "e:contains-inner",
                "CONTAINS",
                "file:lib",
                "mod:inner",
                &none,
            ),
            edge("e:def-method", "DEFINES", "mod:inner", "sym:method", &none),
        ];
        let mut records = fixture();
        records.extend(
            nested
                .iter()
                .map(|l| serde_json::from_str::<GraphRecord>(l).expect("valid fixture line")),
        );
        let by_file = radius_of(&records, "src/lib.rs");
        let untested: Vec<&str> = by_file.untested_symbols.iter().map(|r| r.id()).collect();
        assert_eq!(untested, vec!["sym:lonely", "sym:method"]);
    }

    /// `sym:lonely` has no caller, so nothing but its file leads to it.
    #[test]
    fn a_file_anchor_keeps_what_is_recorded_on_its_own_symbols() {
        let none = json!({});
        let on_lonely = [
            task("task:t-own", "open"),
            edge(
                "e:t-own",
                "MENTIONS_SYMBOL",
                "task:t-own",
                "sym:lonely",
                &none,
            ),
            node("sig:own", "ErrorSignature", &json!({})),
            edge(
                "e:f-own",
                "FRAME_RESOLVES_TO",
                "sig:own",
                "sym:lonely",
                &json!({"frame_resolution": "resolved", "frame_index": 0}),
            ),
            node("agent_memory:v1:fail", "Failure", &json!({})),
            edge(
                "e:fail-own",
                "FAILED_ON",
                "agent_memory:v1:fail",
                "sym:lonely",
                &none,
            ),
        ];
        let mut records = fixture();
        records.extend(
            on_lonely
                .iter()
                .map(|l| serde_json::from_str::<GraphRecord>(l).expect("valid fixture line")),
        );
        for handle in ["lonely", "src/lib.rs"] {
            let radius = radius_of(&records, handle);
            assert!(radius.radius_ids.contains("sym:lonely"), "{handle}");
            let runtime: Vec<&str> = radius.runtime.iter().map(|r| r.signature.id()).collect();
            assert!(runtime.contains(&"sig:own"), "{handle}: {runtime:?}");
            let tasks = radius.tasks.expect("store holds tasks");
            assert!(
                tasks
                    .iter()
                    .any(|t| t.footprint.task.record_id == "task:t-own"),
                "{handle}"
            );
            assert_eq!(radius.failures.agent_failures.len(), 1, "{handle}");
        }
    }

    #[test]
    fn project_section_keeps_only_in_flight_tasks_inside_the_radius() {
        let records = fixture();
        let radius = radius_of(&records, "anchor");
        let tasks = radius.tasks.expect("store holds tasks");
        let rows: Vec<(&str, Vec<&str>)> = tasks
            .iter()
            .map(|t| (t.footprint.task.record_id.as_str(), t.shared_ids.clone()))
            .collect();
        assert_eq!(rows, vec![("task:t-open", vec!["sym:caller"])]);
    }

    #[test]
    fn project_section_is_none_without_tasks() {
        let records: Vec<GraphRecord> = fixture()
            .into_iter()
            .filter(|r| {
                !matches!(
                    r,
                    GraphRecord::Node {
                        kind: NodeKind::Task,
                        ..
                    }
                )
            })
            .collect();
        let radius = radius_of(&records, "anchor");
        assert!(radius.tasks.is_none());
    }

    #[test]
    fn runtime_section_skips_ambiguous_frames() {
        let records = fixture();
        let radius = radius_of(&records, "anchor");
        let rows: Vec<(&str, &str, &str)> = radius
            .runtime
            .iter()
            .map(|r| (r.signature.id(), r.target_id, r.frame_resolution.as_str()))
            .collect();
        assert_eq!(rows, vec![("sig:hit", "sym:caller", "resolved")]);
    }

    #[test]
    fn task_footprints_agree_with_the_overlap_lane() {
        let records = fixture();
        let in_flight: BTreeSet<String> = TASK_OVERLAP_IN_FLIGHT_STATUSES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let footprints = in_flight_task_footprints(&records, &in_flight).expect("tasks");
        let ids: Vec<&str> = footprints
            .iter()
            .map(|f| f.task.record_id.as_str())
            .collect();
        assert_eq!(ids, vec!["task:t-far", "task:t-open"]);
    }

    #[test]
    fn range_target_prefers_symbols_then_files() {
        let both = range_target("a..b", &["sym:x"], &["file:y"]);
        assert_eq!(both.anchor_ids, BTreeSet::from(["sym:x".to_owned()]));
        let files_only = range_target("a..b", &[], &["file:y"]);
        assert_eq!(files_only.anchor_ids, BTreeSet::from(["file:y".to_owned()]));
        assert_eq!(files_only.kind, FailureTargetKind::WorkingSet);
    }

    #[test]
    fn output_is_deterministic() {
        let records = fixture();
        let a = format!("{:?}", radius_of(&records, "anchor"));
        let b = format!("{:?}", radius_of(&records, "anchor"));
        assert_eq!(a, b);
    }
}
