//! What is known about the code in a radius: open tasks, failed attempts,
//! errors and spans.
//!
//! Each part goes from the code to what names it. So its work grows with the
//! radius, and not with the tasks and the logs of the store.

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::store::read::{Entry, EntryId, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, Value as Stored};
use crate::evidence_answers::{diagnostic_row, failure_rows, node_handle, span_window};
use crate::ir::FrameResolution;
use crate::log_resolve::SpanOutcome;
use crate::log_resolve::definition::{is_code, last_name};
use crate::query::{
    FailureTargetKind, ResolvedFailureTarget, SPAN_WINDOW_HOURS, SpanBuckets, SpanWindow,
    TASK_OVERLAP_IN_FLIGHT_STATUSES, TASK_OVERLAP_TRUST, failure_history_context,
    in_flight_task_footprints,
};
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::places::Places;
use crate::engine::tools::records::{Records, record_id};
use crate::engine::tools::reports::{self, any};
use crate::engine::tools::spans::{self, Signature};
use crate::engine::tools::view::{View, id_of, inside, repo_name};
use crate::engine::tools::{questions, row};

/// The most characters of the text of an error.
const MOST_TEXT: usize = 400;

/// The rows of a section, all of them.
pub struct Known {
    pub project: &'static str,
    pub tasks: Vec<Value>,
    pub attempts: Attempts,
    /// The errors, then the spans, the busiest first.
    pub errors: Vec<Value>,
    pub spans: Vec<Value>,
}

impl Known {
    /// `changed` is the code that changes, and `radius` all code that the
    /// change reaches.
    pub fn about(
        view: &View<'_>,
        changed: &BTreeSet<EntryId>,
        radius: &BTreeSet<EntryId>,
    ) -> Result<Self, ToolError> {
        let has_tasks = any(view.store, NodeLabel::Task)?;
        let named = Named::of(view, radius)?;
        let places = Places::new(view);
        Ok(Self {
            project: if has_tasks {
                "available"
            } else {
                "no_project_data"
            },
            tasks: if has_tasks {
                tasks(view, radius)?
            } else {
                Vec::new()
            },
            attempts: attempts(view, changed)?,
            errors: named.errors(&places)?,
            spans: named.spans(&places)?,
        })
    }
}

/// The tasks in work that name code of the radius, themselves or through what
/// an agent said about them.
fn tasks(view: &View<'_>, radius: &BTreeSet<EntryId>) -> Result<Vec<Value>, ToolError> {
    let store = view.store;
    let mut reports = BTreeSet::new();
    for &code in radius {
        for arrow in store.arrows(code, Way::In, EdgeLabel::About)? {
            reports.insert(arrow.other);
        }
    }
    let mut found = BTreeSet::new();
    for &report in &reports {
        if view.entry(report)?.label == NodeLabel::Task {
            found.insert(report);
            continue;
        }
        for arrow in store.arrows(report, Way::Out, EdgeLabel::About)? {
            if view.entry(arrow.other)?.label == NodeLabel::Task {
                found.insert(arrow.other);
            }
        }
    }
    let mut open = Vec::new();
    for task in found {
        let entry = view.entry(task)?;
        let status = entry.stored.text("status").unwrap_or_default();
        if entry.live && TASK_OVERLAP_IN_FLIGHT_STATUSES.contains(&status) {
            open.push(task);
        }
    }
    if open.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = BTreeSet::new();
    for &code in radius {
        ids.insert(record_id(&*view.entry(code)?));
    }
    // The reports on a task, and the code that those name.
    let records = Records::around(view, open, 2, 0)?;
    let statuses = TASK_OVERLAP_IN_FLIGHT_STATUSES.iter();
    let statuses = statuses.map(|status| (*status).to_owned()).collect();
    let footprints = in_flight_task_footprints(&records.list, &statuses);
    let mut rows = Vec::new();
    for footprint in footprints.unwrap_or_default() {
        let shared = footprint.handles.keys().filter(|id| ids.contains(**id));
        let shared: Vec<&&str> = shared.collect();
        if !shared.is_empty() {
            rows.push(json!({
                "task": footprint.task,
                "shared_handles": shared,
                "trust": TASK_OVERLAP_TRUST,
            }));
        }
    }
    Ok(records.shown(rows))
}

/// What was tried on the code and failed.
#[derive(Default)]
pub struct Attempts {
    /// The failed checks.
    pub runtime: Vec<Value>,
    /// The failures that agents reported.
    pub agent: Vec<Value>,
    /// The problems on the way.
    pub diagnostics: Vec<Value>,
}

fn attempts(view: &View<'_>, changed: &BTreeSet<EntryId>) -> Result<Attempts, ToolError> {
    let mut named = false;
    let mut anchor_ids = BTreeSet::new();
    for &code in changed {
        named = named
            || !view
                .store
                .arrows(code, Way::In, EdgeLabel::About)?
                .is_empty();
        anchor_ids.insert(record_id(&*view.entry(code)?));
    }
    if !named {
        return Ok(Attempts::default());
    }
    let (hops, code_hops) = (reports::HOPS, reports::CODE_HOPS);
    let records = Records::around(view, changed.iter().copied(), hops, code_hops)?;
    let target = ResolvedFailureTarget {
        handle: String::new(),
        kind: FailureTargetKind::WorkingSet,
        anchor_ids,
        seed_failures: BTreeSet::new(),
        stale: false,
    };
    let known = failure_history_context(&records.list, &target);
    Ok(Attempts {
        runtime: records.shown(failure_rows(&known.runtime_failures)),
        agent: records.shown(failure_rows(&known.agent_failures)),
        diagnostics: records.shown(known.diagnostics.iter().map(diagnostic_row).collect()),
    })
}

/// The names that a log or a trace can have for the code of a radius.
struct Named<'v, 's> {
    view: &'v View<'s>,
    /// The IDs of the radius.
    ids: BTreeSet<String>,
    /// The paths of the files in their repositories.
    files: BTreeSet<String>,
    /// The last parts of the names of the functions.
    functions: BTreeSet<String>,
}

impl<'v, 's> Named<'v, 's> {
    fn of(view: &'v View<'s>, radius: &BTreeSet<EntryId>) -> Result<Self, ToolError> {
        let mut named = Self {
            view,
            ids: BTreeSet::new(),
            files: BTreeSet::new(),
            functions: BTreeSet::new(),
        };
        for &id in radius {
            let entry = view.entry(id)?;
            named.ids.insert(id_of(&entry));
            let path = entry.stored.text("path").unwrap_or_default();
            if let Some(repo) = view.owner(&entry)?
                && let Some(path) = inside(repo, path)
            {
                named.files.insert(path.to_owned());
            }
            let name = entry.stored.text("short_name").unwrap_or_default();
            if entry.label == NodeLabel::Symbol && is_code(entry.stored.text("kind")) {
                named.functions.insert(last_name(name).to_owned());
            }
        }
        Ok(named)
    }

    /// What `outcome` finds, when it is one node of the radius.
    fn here(&self, outcome: SpanOutcome) -> Option<(String, FrameResolution)> {
        let (target, how) = match outcome {
            SpanOutcome::Resolved(target) => (target, FrameResolution::Resolved),
            SpanOutcome::PathOnly(target) => (target, FrameResolution::PathOnly),
            _ => return None,
        };
        let id = target.target_id;
        self.ids.contains(&id).then_some((id, how))
    }

    /// The errors with a backtrace through the radius.
    fn errors(&self, places: &Places<'_, '_>) -> Result<Vec<Value>, ToolError> {
        let store = self.view.store;
        if !any(store, NodeLabel::Frame)? {
            return Ok(Vec::new());
        }
        let mut frames = Vec::new();
        for file in &self.files {
            let with = [("file", Stored::from(file.as_str()))];
            frames.extend(questions::FRAMES_IN.ask(store, &with)?);
        }
        for function in &self.functions {
            let with = [("function", Stored::from(function.as_str()))];
            let found = questions::FRAMES_NAMED.ask(store, &with)?;
            frames.extend(found.into_iter().filter(|frame| line_of(frame).is_none()));
        }
        frames.sort_by_key(Entry::id);
        frames.dedup_by_key(|frame| frame.id());
        let mut rows = BTreeMap::new();
        for frame in frames {
            let outcome = if let Some((file, line)) = line_of(&frame) {
                self.in_any(places, file, line)?
            } else {
                let name = frame.stored.text("module").unwrap_or_default();
                places.by_name(None, name, None)?
            };
            let Some((target, how)) = self.here(outcome) else {
                continue;
            };
            for arrow in store.arrows(frame.id(), Way::In, EdgeLabel::Mentions)? {
                let error = self.view.entry(arrow.other)?;
                if !error.live {
                    continue;
                }
                for index in positions(&error, &frame) {
                    let text = error.stored.text("text").unwrap_or_default();
                    let row = json!({
                        "record_id": id_of(&error),
                        "kind": error.label.name(),
                        "severity": error.stored.text("severity"),
                        "text": row::cut(text, MOST_TEXT),
                        "source": "log",
                        "target_record_id": target,
                        "frame_resolution": how.as_str(),
                        "frame_index": index,
                        "edge_record_id": row::link_id(&error, EdgeLabel::Mentions, &frame),
                        "trust_class": "runtime_observation",
                    });
                    rows.insert((id_of(&error), target.clone(), index), row);
                }
            }
        }
        Ok(rows.into_values().collect())
    }

    /// The code at a line, when one repository has the file. A log does not
    /// say which repository it means.
    fn in_any(
        &self,
        places: &Places<'_, '_>,
        file: &str,
        line: u64,
    ) -> Result<SpanOutcome, ToolError> {
        let mut found = SpanOutcome::Unresolved;
        for repo in self.view.repos() {
            let path = format!("{}/{file}", repo_name(repo));
            let outcome = places.on_line(repo, &path, line, None)?;
            match (&found, outcome) {
                (_, SpanOutcome::Unresolved) => {}
                (SpanOutcome::Unresolved, one) => found = one,
                _ => return Ok(SpanOutcome::Ambiguous(Vec::new())),
            }
        }
        Ok(found)
    }

    /// The kinds of span whose code is in the radius.
    fn spans(&self, places: &Places<'_, '_>) -> Result<Vec<Value>, ToolError> {
        let store = self.view.store;
        let zero = [("from", Stored::from(0_i64))];
        let Some(last) = questions::LAST_SPAN_HOUR.ask(store, &zero)?.pop() else {
            return Ok(Vec::new());
        };
        let mut found = Vec::new();
        for file in &self.files {
            let with = [("file", Stored::from(file.as_str()))];
            found.extend(questions::SPANS_IN.ask(store, &with)?);
        }
        for function in &self.functions {
            let with = [("function", Stored::from(function.as_str()))];
            found.extend(questions::SPANS_NAMED.ask(store, &with)?);
        }
        found.retain(|span| span.live);
        found.sort_by_key(Entry::id);
        found.dedup_by_key(|span| span.id());
        let keys: BTreeSet<&str> = found.iter().map(Entry::key).collect();
        // The last hour of the store ends the window of each span.
        let mut hours = spans::buckets(&last, |_| true)?;
        let end = last.stored.integer("time").unwrap_or_default();
        let window = (i64::from(SPAN_WINDOW_HOURS) - 1) * spans::HOUR;
        if !keys.is_empty() {
            let with = [("from", Stored::from(end - window))];
            for hour in questions::SPAN_HOURS_FROM.ask(store, &with)? {
                if hour.id() != last.id() {
                    hours.extend(spans::buckets(&hour, |key| keys.contains(key))?);
                }
            }
        }
        let buckets = SpanBuckets::build(&hours);
        let mut rows = Vec::new();
        for span in &found {
            let span = Signature::of(span.clone());
            let resolution = spans::resolve(places, &span)?;
            let Some((target, how)) = self.here(resolution.outcome) else {
                continue;
            };
            let end = buckets.newest_hour();
            let window = end.map_or_else(SpanWindow::default, |end| {
                buckets.window(span.record.id(), end, SPAN_WINDOW_HOURS)
            });
            let mut row = node_handle(&span.record);
            row["name"] = json!(span.payload.name);
            row["source"] = json!("span");
            row["target_record_id"] = json!(target);
            row["frame_resolution"] = json!(how.as_str());
            row["frame_index"] = json!(0);
            row["basis"] = json!(resolution.basis.as_str());
            row["at_commit"] = json!(resolution.at_commit);
            row["trust_class"] = json!("runtime_observation");
            row["window"] = span_window(&window, end, SPAN_WINDOW_HOURS);
            rows.push((window.count, id_of(&span.entry), row));
        }
        rows.sort_by(|a, b| (b.0, &a.1).cmp(&(a.0, &b.1)));
        Ok(rows.into_iter().map(|(.., row)| row).collect())
    }
}

/// The file and the line of a place, when it has both.
fn line_of(frame: &Entry) -> Option<(&str, u64)> {
    let file = frame.stored.text("file")?;
    let line = frame.stored.integer("line")?;
    Some((file, u64::try_from(line).ok()?))
}

/// Where a place is in the backtrace of an error, from 0.
fn positions(error: &Entry, frame: &Entry) -> Vec<usize> {
    let line = frame.stored.integer("line").map(|line| line.to_string());
    let part = |text: Option<&str>| text.unwrap_or("-").to_owned();
    let asked = [
        part(line.as_deref()),
        part(frame.stored.text("file")),
        part(frame.stored.text("module")),
    ]
    .join("\t");
    let lines = error.stored.text("frames").unwrap_or_default().lines();
    lines
        .enumerate()
        .filter(|(_, line)| *line == asked)
        .map(|(index, _)| index)
        .collect()
}
