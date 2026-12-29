//! The verbs that answer the tools of `eg serve` and `eg mcp`: each from the
//! part of the store that the question reaches, so neither the daemon nor its
//! client holds a full copy (ADR 0024).

use std::{
    sync::{Condvar, Mutex, PoisonError},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ApiError, Deadline, ErrorCode, HttpResponse, QueryVerbArgs, ServerState, check_query_budget,
    query_sink_read,
};
use crate::{
    adapters::{AdapterError, EmbeddedAletheiaSink, Question, Reach},
    cli::{
        CitedFiles,
        blast_radius::{parse_range, range_anchors},
    },
    current_view::current_view,
    evidence_answers,
    explore::{BrowseQuery, Explorer, ListedPage},
    ir::{GraphRecord, NodeKind},
    mcp::{self, SymbolAtSelector},
    query::{BLAST_RADIUS_DEFAULT_DEPTH, BLAST_RADIUS_MAX_DEPTH, HandleScope, RepositoryIndex},
};

/// A read of more record IDs than this is large.
///
/// A decoded record takes about 3 KB with its strings, so a read under it
/// stays near 150 MB. A widely called file reaches 400,000.
const LARGE_READ: usize = 50_000;

/// The one large read that this process has in memory at a time.
///
/// Each takes a gigabyte or more for some seconds. Several at once would add
/// up to a peak that no one of them needs.
static LARGE_READS: Turn = Turn::new();

/// Lets one holder in at a time. A holder that waits gives up at its budget.
struct Turn {
    taken: Mutex<bool>,
    freed: Condvar,
}

/// The turn, until it is dropped.
struct Held<'t>(&'t Turn);

impl Turn {
    const fn new() -> Self {
        Self {
            taken: Mutex::new(false),
            freed: Condvar::new(),
        }
    }

    /// The turn, if nobody has it.
    fn try_take(&self) -> Option<Held<'_>> {
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        // Built only when it is taken: a `Held` that drops frees the turn.
        (!std::mem::replace(&mut *taken, true)).then(|| Held(self))
    }

    /// Waits for the turn, up to the budget of a query that began at
    /// `started`.
    fn take(&self, started: Instant, budget: Option<Duration>) -> Result<Held<'_>, ApiError> {
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        while *taken {
            check_query_budget(started, budget)?;
            let wait = budget.map_or(Duration::from_secs(1), |budget| {
                budget.saturating_sub(started.elapsed())
            });
            (taken, _) = self
                .freed
                .wait_timeout(taken, wait)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *taken = true;
        drop(taken);
        Ok(Held(self))
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        *self.0.taken.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.0.freed.notify_one();
    }
}

/// The `result` of a verb that answers a tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolAnswer {
    /// The payload of the tool without its freshness stamp, an error envelope
    /// included.
    pub payload: Value,
    /// The `Repository` nodes of the store. With `cited_files`, they let the
    /// client judge whether the store is fresh, against its own checkout.
    pub repositories: Vec<GraphRecord>,
    /// The paths of the store's files, by owning repository.
    pub cited_files: CitedFiles,
}

/// The blast radius of `handle`.
pub(super) fn blast_radius(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("blast_radius", args, || {
        let depth = count(args, "depth")?;
        let repo = optional(args, "repo")?;
        let hops = depth.map_or(BLAST_RADIUS_DEFAULT_DEPTH, |depth| {
            usize::try_from(depth)
                .unwrap_or(BLAST_RADIUS_MAX_DEPTH)
                .min(BLAST_RADIUS_MAX_DEPTH)
        });
        let hops = hops.max(1);
        if let Some(range) = optional(args, "range")? {
            if args
                .params
                .get("handle")
                .is_some_and(|handle| !handle.is_null())
            {
                return Err(ApiError::bad_request("give params.handle or params.range"));
            }
            return radius_of_range(range, depth, hops, repo, args, state);
        }
        let handle = required(args, "handle")?;
        let question = Question::BlastRadius {
            handle,
            depth: hops,
        };
        answer(question, args, state, |records| {
            mcp::tool_blast_radius_from_records(records, Some(handle), None, depth, repo)
        })
    })
}

/// The blast radius of the commits of `range`.
///
/// Two reads: the first finds what the range changed, and the second reads
/// around that.
fn radius_of_range(
    range: &str,
    depth: Option<u64>,
    hops: usize,
    repo: Option<&str>,
    args: &QueryVerbArgs<'_>,
    state: &ServerState,
) -> Result<ToolAnswer, ApiError> {
    let (base, head) = parse_range(range)
        .ok_or_else(|| ApiError::bad_request("params.range must be BASE..HEAD"))?;
    // A range that is over the budget is over it in the second read too.
    let changes = Question::Changes { base, head };
    let (mut anchors, mut found_at) = over(changes, args, state, |stored, writes| {
        let anchors = mcp::range_records(stored, base, head).map_or_else(
            |_| Vec::new(),
            |records| range_anchors(&records, base, head, repo),
        );
        (anchors, writes)
    })?;
    loop {
        let question = Question::RangeRadius {
            base,
            head,
            anchors: &anchors,
            depth: hops,
        };
        let answered = over(question, args, state, |stored, writes| {
            let records = match mcp::range_records(stored, base, head) {
                Ok(records) => records,
                Err(payload) => return Ok(tool_answer(payload, Vec::new())),
            };
            // A write between the two reads can change what the range names.
            if writes != found_at {
                let now = range_anchors(&records, base, head, repo);
                if now != anchors {
                    return Err((now, writes));
                }
            }
            let payload =
                mcp::tool_blast_radius_from_records(&records, None, Some(range), depth, repo);
            Ok(tool_answer(payload, records))
        })?;
        match answered {
            Ok(answer) => return Ok(answer),
            Err(moved) => (anchors, found_at) = moved,
        }
    }
}

/// The counts of the whole store.
///
/// Every record is read, one at a time, and none is kept. The counts are kept
/// until the next write.
pub(super) fn inspect_store(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("inspect_store", args, || {
        refuse_as_of(args)?;
        let deadline = Deadline::of_query(args.started, args.budget);
        let kept = state.snapshots.summary(
            deadline,
            || query_sink_read(state, args.started, args.budget),
            |sink| count_records(sink, args.started, args.budget),
        )?;
        check_query_budget(args.started, args.budget)?;
        let mut answer = ToolAnswer::clone(&kept);
        answer.payload["snapshot_timestamp"] = json!(chrono::Utc::now().to_rfc3339());
        Ok(answer)
    })
}

/// The counts of `sink`. Stops at the budget of a query that began at
/// `started`, so that a write does not wait for an answer that nobody gets.
fn count_records(
    sink: &EmbeddedAletheiaSink,
    started: Instant,
    budget: Option<Duration>,
) -> Result<ToolAnswer, ApiError> {
    let mut summary = mcp::StoreSummary::default();
    let unknown = sink
        .visit_current_records(|record| {
            in_budget(started, budget)?;
            summary.add(&record);
            Ok(())
        })
        .map_err(|error| late_or_failed(&error, started, budget))?;
    let basis = sink
        .reach(Question::Freshness)
        .and_then(|reach| sink.read_reach(&reach))
        .map_err(|error| unreadable(&error))?;
    Ok(tool_answer(
        summary.finish(&unknown, ""),
        current_view(basis),
    ))
}

/// The symbol `name` at a `commit` or at an `instant`.
pub(super) fn symbol_at(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("symbol_at", args, || {
        let name = required(args, "name")?;
        let candidate = optional(args, "candidate")?;
        let selector = match (optional(args, "commit")?, optional(args, "instant")?) {
            (Some(commit), None) if !commit.trim().is_empty() => SymbolAtSelector::Commit(commit),
            (None, Some(instant)) if !instant.trim().is_empty() => SymbolAtSelector::AsOf(instant),
            _ => {
                return Err(ApiError::bad_request(
                    "give exactly one of params.commit and params.instant",
                ));
            }
        };
        over(Question::SymbolAt { name }, args, state, |stored, _| {
            let (payload, records) =
                mcp::tool_symbol_at_from_stored(stored, name, selector, candidate);
            tool_answer(payload, records)
        })
    })
}

/// The span signatures by p95, error rate or count.
pub(super) fn hot_paths(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("hot_paths", args, || {
        let tool: mcp::HotPathsArgs = serde_json::from_value(args.params.clone())
            .map_err(|error| ApiError::bad_request(format!("params: {error}")))?;
        answer(Question::HotPaths, args, state, |records| {
            mcp::tool_hot_paths_from_records(records, &tool)
        })
    })
}

/// What the store knows about the symbol `name`, or about the one `candidate`.
pub(super) fn symbol_context(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("symbol_context", args, || {
        let candidate = optional(args, "candidate")?;
        let name = match candidate {
            Some(_) => optional(args, "name")?.unwrap_or_default(),
            None => required(args, "name")?,
        };
        let handle = candidate.unwrap_or(name);
        about_code(handle, HandleScope::Symbols, args, state, |records| {
            mcp::tool_symbol_context_from_records_with_candidate(records, name, candidate)
        })
    })
}

/// The evidence of the task that `handle` names.
pub(super) fn task_evidence(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("task_evidence", args, || {
        // An empty handle has an answer of its own in the tool.
        let handle =
            optional(args, "handle")?.ok_or_else(|| ApiError::missing_field("params.handle"))?;
        answer(Question::Evidence { handle }, args, state, |records| {
            mcp::tool_task_evidence_from_records(records, handle)
        })
    })
}

/// The failed attempts at the symbol, file, task or source `handle`.
pub(super) fn failure_history(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("failure_history", args, || {
        let handle = required(args, "handle")?;
        about_code(handle, HandleScope::AnyCode, args, state, |records| {
            mcp::tool_failure_history_from_records(records, handle)
        })
    })
}

/// [`answer`] about the code that `handle` names. A refusal names the code
/// that a refresh retired, which a store read leaves out. Only a refusal
/// reads it.
fn about_code(
    handle: &str,
    scope: HandleScope,
    args: &QueryVerbArgs<'_>,
    state: &ServerState,
    payload: impl FnOnce(&[GraphRecord]) -> Value,
) -> Result<ToolAnswer, ApiError> {
    over(Question::Evidence { handle }, args, state, |stored, _| {
        let records = current_view(stored);
        let mut payload = payload(&records);
        if evidence_answers::is_bare_miss(&payload) {
            let retired = query_sink_read(state, args.started, args.budget)?
                .read_retired_code_nodes()
                .map_err(|error| unreadable(&error))?;
            evidence_answers::tell_deleted_code(&mut payload, &records, &retired, handle, scope);
        }
        Ok(tool_answer(payload, records))
    })?
}

/// What a client needs to judge whether the store is fresh.
///
/// Every `search_code` asks for it, and it reads every version of every file,
/// so the answer is kept until the next write.
pub(super) fn freshness_basis(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("freshness_basis", args, || {
        refuse_as_of(args)?;
        let deadline = Deadline::of_query(args.started, args.budget);
        let kept = state.snapshots.freshness(deadline, || {
            answer(Question::Freshness, args, state, |_| json!({ "ok": true }))
        })?;
        check_query_budget(args.started, args.budget)?;
        Ok(ToolAnswer::clone(&kept))
    })
}

/// One page of the nodes that match a text, a kind, a domain and a repository.
///
/// The counts take a pass over every node, which decodes no record. Only the
/// nodes of the page are read.
pub(super) fn browse_nodes(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("browse_nodes", args, || {
        refuse_as_of(args)?;
        let query = BrowseQuery {
            text: optional(args, "text")?,
            kind: optional(args, "kind")?,
            domain: optional(args, "domain")?,
            repo: optional(args, "repo")?,
            after: optional(args, "after")?,
            limit: count(args, "limit")?,
        };
        let (listed, stored, _, _turn) = read_found(args, state, |sink| {
            let listed = ListedPage::of(sink, &query, || in_budget(args.started, args.budget))
                .map_err(|error| late_or_failed(&error, args.started, args.budget))?;
            let ids = listed.as_ref().map_or(&[][..], ListedPage::ids);
            let reach = sink
                .reach(Question::Nodes { ids })
                .map_err(|error| unreadable(&error))?;
            Ok((listed, reach))
        })?;
        check_query_budget(args.started, args.budget)?;
        let explorer = Explorer::new(stored);
        let payload = match listed {
            Ok(listed) => listed.answer(&explorer),
            Err(refusal) => refusal,
        };
        Ok(tool_answer(payload, explorer.into_records()))
    })
}

/// The node `id`, and the edges in and out of it.
pub(super) fn node_neighbors(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    respond("node_neighbors", args, || {
        let id = required(args, "id")?.trim();
        let limit = count(args, "limit")?;
        over(Question::Neighbors { id }, args, state, |stored, _| {
            let explorer = Explorer::new(stored);
            tool_answer(explorer.neighbors(id, limit), explorer.into_records())
        })
    })
}

fn respond(
    verb: &str,
    args: &QueryVerbArgs<'_>,
    answer: impl FnOnce() -> Result<ToolAnswer, ApiError>,
) -> HttpResponse {
    match answer() {
        Ok(answer) => {
            let mut result = json!(answer);
            result["verb"] = json!(verb);
            HttpResponse::success(Some(args.request_id), 200, result)
        }
        Err(error) => HttpResponse::error_with_id(args.request_id, error),
    }
}

/// The string parameter `key`; `None` when it is absent or null.
fn optional<'a>(args: &QueryVerbArgs<'a>, key: &str) -> Result<Option<&'a str>, ApiError> {
    match args.params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(ApiError::bad_request(format!(
            "params.{key} must be a string"
        ))),
    }
}

/// The non-negative integer parameter `key`; `None` when it is absent or null.
fn count(args: &QueryVerbArgs<'_>, key: &str) -> Result<Option<u64>, ApiError> {
    match args.params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(number) => number.as_u64().map(Some).ok_or_else(|| {
            ApiError::bad_request(format!("params.{key} must be a non-negative integer"))
        }),
    }
}

/// The string parameter `key`, which must not be empty.
pub(super) fn required<'a>(args: &QueryVerbArgs<'a>, key: &str) -> Result<&'a str, ApiError> {
    optional(args, key)?
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ApiError::missing_field(format!("params.{key}")))
}

/// Answers `question` with `payload` over the state at `HEAD` of the records
/// that it reaches.
fn answer(
    question: Question<'_>,
    args: &QueryVerbArgs<'_>,
    state: &ServerState,
    payload: impl FnOnce(&[GraphRecord]) -> Value,
) -> Result<ToolAnswer, ApiError> {
    over(question, args, state, |stored, _| {
        let records = current_view(stored);
        let payload = payload(&records);
        tool_answer(payload, records)
    })
}

/// An answer for another instant than the one asked would mislead.
pub(super) fn refuse_as_of(args: &QueryVerbArgs<'_>) -> Result<(), ApiError> {
    if args.as_of_valid_time.is_some() || args.as_of_transaction_time.is_some() {
        return Err(ApiError::new(
            ErrorCode::NotImplemented,
            "as_of is not supported for this verb; it answers at HEAD",
        ));
    }
    Ok(())
}

/// `work` over the stored records that `question` reads, and the write count
/// of the store that they are from.
pub(super) fn over<T>(
    question: Question<'_>,
    args: &QueryVerbArgs<'_>,
    state: &ServerState,
    work: impl FnOnce(Vec<GraphRecord>, u64) -> T,
) -> Result<T, ApiError> {
    refuse_as_of(args)?;
    // The turn, if the read is large, lasts until the records are gone.
    let (stored, writes, _turn) = read(question, args, state)?;
    check_query_budget(args.started, args.budget)?;
    Ok(work(stored, writes))
}

/// `payload`, with what the freshness stamp reads of `records`.
fn tool_answer(payload: Value, records: Vec<GraphRecord>) -> ToolAnswer {
    let cited_files = crate::cli::cited_files(&records, &RepositoryIndex::build(&records));
    let repositories = records
        .into_iter()
        .filter(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::Repository,
                    ..
                }
            )
        })
        .collect();
    ToolAnswer {
        payload,
        repositories,
        cited_files,
    }
}

fn unreadable(error: &AdapterError) -> ApiError {
    ApiError::internal(format!("cannot read the store: {error}"))
}

/// Ends a pass over the store at the budget of a query that began at
/// `started`.
fn in_budget(started: Instant, budget: Option<Duration>) -> Result<(), AdapterError> {
    check_query_budget(started, budget).map_err(|late| AdapterError::Rejected {
        record_id: "query".to_owned(),
        message: late.message,
    })
}

/// The timeout, when the budget is what ended the pass, else `error`.
fn late_or_failed(error: &AdapterError, started: Instant, budget: Option<Duration>) -> ApiError {
    check_query_budget(started, budget)
        .err()
        .unwrap_or_else(|| unreadable(error))
}

/// What a question read.
type Read = (Vec<GraphRecord>, u64, Option<Held<'static>>);

/// The stored records that `question` reads, the write count of the store, and
/// the turn that a large read holds.
fn read(
    question: Question<'_>,
    args: &QueryVerbArgs<'_>,
    state: &ServerState,
) -> Result<Read, ApiError> {
    read_found(args, state, |sink| {
        Ok((
            (),
            sink.reach(question).map_err(|error| unreadable(&error))?,
        ))
    })
    .map(|((), stored, writes, turn)| (stored, writes, turn))
}

/// [`read`] of the reach that `find` gives, with what it found on the way.
/// `find` sees the store that the records are from, and can run twice.
fn read_found<T>(
    args: &QueryVerbArgs<'_>,
    state: &ServerState,
    find: impl Fn(&EmbeddedAletheiaSink) -> Result<(T, Reach), ApiError>,
) -> Result<(T, Vec<GraphRecord>, u64, Option<Held<'static>>), ApiError> {
    let sink = query_sink_read(state, args.started, args.budget)?;
    let (found, reach) = find(&sink)?;
    let small = reach.record_ids().is_some_and(|ids| ids <= LARGE_READ);
    let turn = if small { None } else { LARGE_READS.try_take() };
    if small || turn.is_some() {
        let stored = sink
            .read_reach(&reach)
            .map_err(|error| unreadable(&error))?;
        return Ok((found, stored, sink.writes(), turn));
    }
    // Wait without the store, so that writes go on, then look again: the
    // store can have changed.
    drop((reach, sink));
    let turn = LARGE_READS.take(args.started, args.budget)?;
    let sink = query_sink_read(state, args.started, args.budget)?;
    let (found, reach) = find(&sink)?;
    let stored = sink
        .read_reach(&reach)
        .map_err(|error| unreadable(&error))?;
    Ok((found, stored, sink.writes(), Some(turn)))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::adapters::ingest_records;

    #[test]
    fn one_holder_has_the_turn_and_the_next_gets_it_after() {
        let turn = Turn::new();
        let inside = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let held = turn.take(Instant::now(), Some(Duration::from_mins(1)));
                    assert!(held.is_ok(), "the turn comes");
                    assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                    std::thread::yield_now();
                    inside.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert!(turn.try_take().is_some(), "the last holder gave it back");
    }

    #[test]
    fn a_wait_for_the_turn_ends_at_the_budget() {
        let turn = Turn::new();
        let held = turn.try_take();
        assert!(held.is_some());
        assert!(turn.try_take().is_none());
        let refused = turn.take(Instant::now(), Some(Duration::from_millis(20)));
        assert_eq!(
            refused.err().map(|error| error.code),
            Some(ErrorCode::QueryTimeout)
        );
        drop(held);
        assert!(turn.try_take().is_some());
    }

    #[test]
    fn a_count_ends_at_the_budget() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut sink = EmbeddedAletheiaSink::open_unleased(dir.path()).expect("the store opens");
        let file: GraphRecord = serde_json::from_value(json!({
            "record_type": "node", "id": "codegraph:v1:a", "kind": "File",
            "schema_version": 1, "summary": "a file", "repo_relative_path": "src/a.rs",
        }))
        .expect("a record");
        assert_eq!(ingest_records(&[file], &mut sink).failed, 0);

        let counted = count_records(&sink, Instant::now(), Some(Duration::from_mins(1)));
        assert_eq!(counted.expect("in the budget").payload["records"], 1);
        let late = count_records(&sink, Instant::now(), Some(Duration::ZERO));
        assert_eq!(
            late.err().map(|error| error.code),
            Some(ErrorCode::QueryTimeout)
        );
    }
}
