use super::*;
use crate::current_view::{SpanPins, join_snapshots};
use crate::history_delta::{CommitFilter, CommitSelector, HistoryView, RecordKind, WindowGap};

pub(crate) fn load_query_records(
    graph: Option<&Path>,
    data_dir: Option<&Path>,
) -> Result<Vec<GraphRecord>> {
    // Config fallback (issue #261): explicit `--data-dir` > `egregore.toml`
    // `data_dir`, and the config value applies only when the caller passed
    // neither `--graph` nor `--data-dir` — a `--graph` file read plus a
    // pinned store must not read as "both provided". Only converts the
    // current `(None, None)` error into a success when a config pins a
    // store — purely additive.
    let config_dir = config_data_dir();
    let data_dir = match (graph, data_dir) {
        (None, None) => config_dir.as_deref(),
        (_, data_dir) => data_dir,
    };
    match (graph, data_dir) {
        (Some(path), None) => load_records_from_jsonl(path),
        (None, Some(dir)) => load_records_from_db(dir),
        (Some(_), Some(_)) => {
            anyhow::bail!("provide only one of --graph or --data-dir, not both")
        }
        (None, None) => anyhow::bail!("provide --graph <path> or --data-dir <path>"),
    }
}

/// For which commits the snapshots that this command loaded stand. Only a read
/// of the new store has one for several commits.
pub(crate) fn held_snapshots() -> query::Held {
    #[cfg(feature = "embedded-aletheiadb")]
    let held = engine_read::held();
    #[cfg(not(feature = "embedded-aletheiadb"))]
    let held = query::Held::default();
    held
}

/// Loads the head view of a history graph (ADR 0015) whatever read the
/// command selected: for a lane that joins a narrow history rebuild with the
/// code facts at `HEAD` (`hidden-coupling`). A snapshot store reads as is.
pub(crate) fn load_head_view_records(
    graph: Option<&Path>,
    data_dir: Option<&Path>,
) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    if let (None, Some(dir)) = (graph, data_dir)
        && engine_read::selected(dir).is_some()
    {
        return Ok(engine_read::EngineRead::Whole.load(dir, false)?.0);
    }
    load_records_with_view(graph, data_dir, HistoryView::Head, None)
}

/// Loads `view`, whatever read the command selected and without a budget.
/// With `pins`, only the records of `view` that a span can resolve to.
fn load_records_with_view(
    graph: Option<&Path>,
    data_dir: Option<&Path>,
    view: HistoryView,
    pins: Option<SpanPins>,
) -> Result<Vec<GraphRecord>> {
    let previous = command_history_read();
    select_history_read(HistoryRead {
        view,
        names_commits: names_commits(),
        budget: usize::MAX,
        window: None,
        over_budget_advice: "",
        pins,
    });
    let loaded = load_query_records(graph, data_dir);
    if let Ok(mut selected) = HISTORY_READ.lock() {
        *selected = previous;
    }
    loaded
}

/// The records of `eg query blast-radius`: the head view, with the files and
/// symbols of a `--range` and those that a span of an older build ran.
/// `--all-history` reads every commit instead.
///
/// The served tool makes the same records from one read of the daemon
/// ([`current_view`](crate::current_view)).
pub(crate) fn load_blast_radius_records(
    graph: Option<&Path>,
    data_dir: Option<&Path>,
    range: bool,
    all_history: bool,
) -> Result<Vec<GraphRecord>> {
    let selected = load_query_records(graph, data_dir)?;
    // The new store gives all of these records at once.
    #[cfg(feature = "embedded-aletheiadb")]
    if data_dir.is_some_and(|dir| engine_read::selected(dir).is_some()) {
        return Ok(join_snapshots(selected, Vec::new()));
    }
    if (all_history && !range) || selected_history_read().is_none() {
        return Ok(join_snapshots(selected, Vec::new()));
    }
    let (head, mut versions) = if range {
        (load_head_view_records(graph, data_dir)?, selected)
    } else {
        (selected, Vec::new())
    };
    if let Some(pins) = SpanPins::of(&head) {
        let view = pins.view();
        versions.extend(load_records_with_view(graph, data_dir, view, Some(pins))?);
    }
    Ok(join_snapshots(head, versions))
}

/// How this command reads a delta-encoded history graph: the view to
/// rebuild ([`HistoryView`]) and the most records the rebuild may emit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HistoryRead {
    /// The view to rebuild.
    pub view: HistoryView,
    /// Whether the query names a commit or an instant (`--at`, `--as-of`, a
    /// commit range). Only such a read sees the history of a repository that
    /// `eg forget-repo` evicted.
    pub names_commits: bool,
    /// The most records the rebuild may emit; past it the read is refused
    /// before anything is built ([`HistoryReadOverBudget`]).
    pub budget: usize,
    /// The window flag to check against the store before the rebuild.
    pub window: Option<WindowCheck>,
    /// How to make an over-budget read fit, for its refusal message.
    pub over_budget_advice: &'static str,
    /// Keep only the records that these spans can resolve to. They are chosen
    /// before anything is built, so many old builds cost what they name, not
    /// their whole trees.
    pub pins: Option<SpanPins>,
}

/// A window flag, and what the query needs the window to hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowCheck {
    /// The commits the window keeps.
    pub commits: CommitFilter,
    /// The flag that set the window, without its dashes.
    pub flag: &'static str,
    /// The flag's value.
    pub value: String,
    /// The commits the query names.
    pub selector: Option<CommitSelector>,
    /// The query's `--repo` selector, not yet resolved.
    pub repo: Option<String>,
    /// Whether the read already rebuilds only the commits the query names,
    /// so the window flag saves nothing.
    pub targeted: bool,
}

impl WindowCheck {
    /// Refuses the read when `gap` finds stored commits the window leaves out
    /// and the query needs. `records` must hold every stored `Repository`
    /// node and tombstone when `--repo` was given. An unknown or ambiguous
    /// `--repo` passes: the lane reports it.
    fn run(
        &self,
        records: &[GraphRecord],
        gap: impl FnOnce(
            &CommitFilter,
            Option<&CommitSelector>,
            bool,
            Option<&str>,
        ) -> Option<WindowGap>,
    ) -> Result<()> {
        let index;
        let repository = match &self.repo {
            None => None,
            Some(selector) => {
                index = query::RepositoryIndex::build(records);
                match index.resolve_selector(selector) {
                    Ok(id) => Some(id),
                    Err(_) => return Ok(()),
                }
            }
        };
        if let Some(gap) = gap(
            &self.commits,
            self.selector.as_ref(),
            self.targeted,
            repository,
        ) {
            return Err(HistoryWindowGap {
                gap,
                flag: self.flag,
                value: self.value.clone(),
                targeted: self.targeted,
            }
            .into());
        }
        Ok(())
    }
}

/// Whether [`WindowCheck::run`] reads records of `kind` to resolve `--repo`.
const fn names_a_repository(kind: RecordKind) -> bool {
    matches!(
        kind,
        RecordKind::Node(crate::NodeKind::Repository) | RecordKind::Tombstone
    )
}

/// A windowed read refused because its answer would call stored commits
/// absent (issue #627). Nothing was built; the query dispatch prints
/// [`Self::envelope`] and exits 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HistoryWindowGap {
    gap: WindowGap,
    flag: &'static str,
    value: String,
    targeted: bool,
}

impl HistoryWindowGap {
    /// The refusal's JSON envelope.
    pub(crate) fn envelope(&self) -> serde_json::Value {
        let mut error = serde_json::json!({
            "code": self.code(),
            "flag": self.flag,
            "message": self.to_string(),
        });
        match &self.gap {
            WindowGap::Empty { newest } => error["newest_commit"] = newest.as_str().into(),
            WindowGap::CommitsOutside(commits) => error["commits"] = commits.as_slice().into(),
        }
        serde_json::json!({ "ok": false, "error": error })
    }

    const fn code(&self) -> &'static str {
        match self.gap {
            WindowGap::Empty { .. } => "empty_history_window",
            WindowGap::CommitsOutside(_) => "commit_outside_history_window",
        }
    }
}

impl std::fmt::Display for HistoryWindowGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::embeddings::sanitized_handle as safe;

        let (code, flag, value) = (self.code(), self.flag, &self.value);
        match &self.gap {
            WindowGap::Empty { newest } => write!(
                f,
                "{code}: the store has commits, but none is in the --{flag} {value} window; \
                 the newest is {}",
                safe(newest)
            ),
            WindowGap::CommitsOutside(commits) => {
                write!(
                    f,
                    "{code}: the store has {}",
                    safe(commits.first().map_or("", String::as_str))
                )?;
                if commits.len() > 1 {
                    write!(
                        f,
                        " and {} more commit(s) this query needs",
                        commits.len() - 1
                    )?;
                }
                write!(f, ", outside the --{flag} {value} window; ")?;
                if self.targeted {
                    write!(
                        f,
                        "drop --{flag}: this read rebuilds only the commits it names"
                    )
                } else {
                    write!(f, "widen the window or drop --{flag}")
                }
            }
        }
    }
}

impl std::error::Error for HistoryWindowGap {}

/// The read selected for this command by the query dispatch
/// ([`select_history_read`]). `None` (any other reader) keeps the
/// unbudgeted full rebuild.
static HISTORY_READ: std::sync::Mutex<Option<HistoryRead>> = std::sync::Mutex::new(None);

/// Environment override: `EGREGORE_HISTORY_VIEW=every` makes every read
/// rebuild every commit's full state, unbudgeted, whatever the lane (an
/// escape hatch, and how tests compare the views).
const HISTORY_VIEW_ENV: &str = "EGREGORE_HISTORY_VIEW";

/// Selects the history read for this command's loads (ADR 0015, ADR 0016).
pub(crate) fn select_history_read(read: HistoryRead) {
    if let Ok(mut selected) = HISTORY_READ.lock() {
        *selected = Some(read);
    }
}

/// The read this command's loads use; `None` for the unbudgeted full
/// rebuild.
fn selected_history_read() -> Option<HistoryRead> {
    if std::env::var(HISTORY_VIEW_ENV).is_ok_and(|value| value == "every") {
        return None;
    }
    command_history_read()
}

/// The read that [`select_history_read`] took, whatever [`HISTORY_VIEW_ENV`]
/// says.
fn command_history_read() -> Option<HistoryRead> {
    HISTORY_READ
        .lock()
        .ok()
        .and_then(|selected| selected.clone())
}

/// The most records that this command may rebuild.
#[cfg(feature = "embedded-aletheiadb")]
pub(super) fn history_budget() -> usize {
    command_history_read().map_or(usize::MAX, |read| read.budget)
}

/// The commits that the window flag of this command keeps, among those that
/// `commits` gives, each with its repository. `None` when there is no flag, or
/// when the query reads only the commits that it names.
#[cfg(feature = "embedded-aletheiadb")]
pub(super) fn windowed_commits(
    commits: impl FnOnce() -> Result<Vec<GraphRecord>>,
) -> Result<Option<std::collections::HashSet<(String, String)>>> {
    let Some(read) = command_history_read() else {
        return Ok(None);
    };
    let Some(check) = &read.window else {
        return Ok(None);
    };
    let commits = commits()?;
    check_window(&commits, &read)?;
    if check.targeted {
        return Ok(None);
    }
    history_window::note_coverage(crate::history_delta::window_coverage(&commits, &read.view));
    let kept = crate::history_delta::window_commits(&commits, &check.commits);
    Ok(Some(kept))
}

/// The refusal of a read that stopped at the budget. It counted no further, so
/// it says one more than the budget.
#[cfg(feature = "embedded-aletheiadb")]
pub(super) fn over_budget() -> anyhow::Error {
    let budget = history_budget();
    HistoryReadOverBudget {
        emitted: budget.saturating_add(1),
        budget,
        advice: "ask about one symbol or file, pin a commit with --at <sha>, or raise \
                 --history-budget",
    }
    .into()
}

/// Whether this command's query names a commit or an instant
/// ([`HistoryRead::names_commits`]).
fn names_commits() -> bool {
    command_history_read().is_some_and(|read| read.names_commits)
}

/// A history read refused because rebuilding it would emit more records than
/// its budget (ADR 0016). Nothing was built; the query dispatch reports it
/// as the `history_read_over_budget` envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HistoryReadOverBudget {
    /// Records the rebuild would emit.
    pub emitted: usize,
    /// The budget it was checked against.
    pub budget: usize,
    /// How to make this read fit.
    pub advice: &'static str,
}

impl std::fmt::Display for HistoryReadOverBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "history_read_over_budget: rebuilding this history read would emit {} records, \
             over the budget of {}; {}",
            self.emitted, self.budget, self.advice
        )
    }
}

impl std::error::Error for HistoryReadOverBudget {}

fn check_budget(emitted: usize, read: &HistoryRead) -> Result<()> {
    if emitted > read.budget {
        return Err(HistoryReadOverBudget {
            emitted,
            budget: read.budget,
            advice: read.over_budget_advice,
        }
        .into());
    }
    Ok(())
}

/// Runs the window check of `read`, if any, over the stored `records`.
fn check_window(records: &[GraphRecord], read: &HistoryRead) -> Result<()> {
    read.window.as_ref().map_or(Ok(()), |check| {
        check.run(records, |window, selector, targeted, repository| {
            crate::history_delta::window_gap(records, window, selector, targeted, repository)
        })
    })
}

/// The window check of this command's read, for the store reads that load
/// every stored version whatever the window: they refuse the windows a
/// `--graph` read refuses.
#[cfg(feature = "embedded-aletheiadb")]
fn check_selected_window(records: &[GraphRecord]) -> Result<()> {
    selected_history_read().map_or(Ok(()), |read| check_window(records, &read))
}

pub(crate) fn load_records_from_jsonl(graph: &Path) -> Result<Vec<GraphRecord>> {
    if let Some(read) = selected_history_read() {
        return load_view_from_jsonl(graph, &read);
    }
    let jsonl = fs::read_to_string(graph)
        .with_context(|| format!("failed to read graph JSONL from {}", graph.display()))?;
    let records = crate::adapters::records_from_jsonl(&jsonl)
        .map_err(|e| anyhow::anyhow!("failed to parse graph JSONL: {e}"))?;
    // A delta-encoded `scan-history` graph is read back as every commit's
    // full state, exactly as a full-copy graph file reads.
    Ok(crate::history_delta::materialize_in_file_order(records))
}

/// Whether the file at `path` contains the quoted `"history_delta"` key
/// anywhere: a cheap superset test for a delta-encoded history graph (a
/// summary that spells the key only costs the streaming read). It matches
/// the key with no colon so whitespace before the `:` cannot hide it.
fn mentions_delta_marker(path: &Path) -> std::io::Result<bool> {
    use std::io::Read as _;

    const NEEDLE: &[u8] = b"\"history_delta\"";
    let finder = memchr::memmem::Finder::new(NEEDLE);
    let mut file = fs::File::open(path)?;
    let mut buffer = vec![0u8; 1 << 20];
    let mut carried = 0usize;
    loop {
        let read = file.read(&mut buffer[carried..])?;
        if read == 0 {
            return Ok(false);
        }
        let filled = carried + read;
        if finder.find(&buffer[..filled]).is_some() {
            return Ok(true);
        }
        // Keep the tail that could start a match split across reads.
        carried = (NEEDLE.len() - 1).min(filled);
        buffer.copy_within(filled - carried..filled, 0);
    }
}

/// The non-blank lines of a graph file, each with its number counting from 1,
/// read into one reused buffer.
struct RecordLines<R> {
    reader: R,
    line: String,
    number: usize,
}

impl<R: std::io::BufRead> RecordLines<R> {
    const fn new(reader: R) -> Self {
        Self {
            reader,
            line: String::new(),
            number: 0,
        }
    }

    /// The next non-blank line without its line ending; `None` at the end.
    fn next_record(&mut self) -> std::io::Result<Option<(&str, usize)>> {
        loop {
            self.line.clear();
            if self.reader.read_line(&mut self.line)? == 0 {
                return Ok(None);
            }
            self.number += 1;
            if !self.line.trim().is_empty() {
                break;
            }
        }
        let line = self.line.strip_suffix('\n').unwrap_or(&self.line);
        Ok(Some((line.strip_suffix('\r').unwrap_or(line), self.number)))
    }
}

/// [`load_records_from_jsonl`] under `read`, streaming: the graph is never
/// held whole.
///
/// A byte scan first looks for a delta marker; a graph without one (a plain
/// `eg scan` graph) is read whole, as before. Otherwise the first pass reads
/// each line's syntax, schema version and planning fields into a
/// [`HistoryReadPlanner`] stub; the plan's size is checked against the
/// budget; and the second pass decodes and validates only the lines the plan
/// keeps. The result equals
/// [`crate::history_delta::materialize_view_in_file_order`] over the whole
/// file. A mistyped field that no plan reads, on a line the view drops, is
/// left to `eg validate` (ADR 0015).
///
/// [`HistoryReadPlanner`]: crate::history_delta::HistoryReadPlanner
fn load_view_from_jsonl(graph: &Path, read: &HistoryRead) -> Result<Vec<GraphRecord>> {
    use crate::history_delta::{HistoryReadPlan, HistoryReadPlanner, PlacedRecords};

    let open = || -> Result<RecordLines<std::io::BufReader<fs::File>>> {
        let file = fs::File::open(graph)
            .with_context(|| format!("failed to read graph JSONL from {}", graph.display()))?;
        Ok(RecordLines::new(std::io::BufReader::with_capacity(
            1 << 20,
            file,
        )))
    };
    let read_error = || format!("failed to read graph JSONL from {}", graph.display());
    let parse_error = |e| anyhow::anyhow!("failed to parse graph JSONL: {e}");
    let whole = || -> Result<Vec<GraphRecord>> {
        let jsonl = fs::read_to_string(graph).with_context(read_error)?;
        let records = crate::adapters::records_from_jsonl(&jsonl).map_err(parse_error)?;
        if let Some(pins) = &read.pins {
            return Ok(pins.versions(records));
        }
        check_window(&records, read)?;
        check_budget(
            crate::history_delta::planned_emission(&records, &read.view),
            read,
        )?;
        history_window::note_coverage(crate::history_delta::window_coverage(&records, &read.view));
        Ok(crate::history_delta::materialize_view_in_file_order(
            records, &read.view,
        ))
    };

    if !mentions_delta_marker(graph).with_context(read_error)? {
        // Most likely no delta marker (a plain `eg scan` graph). The scan is
        // only a byte heuristic (a key spelled with a JSON escape evades it),
        // so the parsed records still go through the view, which returns
        // them untouched when none is delta-encoded.
        return whole();
    }
    let mut planner = HistoryReadPlanner::default();
    let mut stored = 0usize;
    let scoped_window = read
        .window
        .as_ref()
        .is_some_and(|check| check.repo.is_some());
    let mut repositories = Vec::new();
    let mut lines = open()?;
    while let Some((line, number)) = lines.next_record().with_context(read_error)? {
        let kind = planner.push_line(line, number).map_err(parse_error)?;
        stored += 1;
        if scoped_window && names_a_repository(kind) {
            repositories
                .push(crate::adapters::record_from_jsonl_line(line, number).map_err(parse_error)?);
        }
    }
    if let Some(check) = &read.window {
        check.run(&repositories, |window, selector, targeted, repository| {
            planner.window_gap(window, selector, targeted, repository)
        })?;
    }
    let Some(plan) = planner.plan(&read.view) else {
        // No delta chain after all, or chains the streaming plan cannot
        // route (SHAs shared across repositories): read the whole file.
        return whole();
    };
    if read.pins.is_none() {
        check_budget(plan.emitted(), read)?;
        history_window::note_coverage(plan.window_coverage().map(<[_]>::to_vec));
    }
    let mut placed = PlacedRecords::with_capacity(if read.pins.is_none() {
        plan.emitted()
    } else {
        0
    });
    let mut position = 0usize;
    let mut lines = open()?;
    while let Some((line, number)) = lines.next_record().with_context(read_error)? {
        if plan.keeps(position) {
            let record =
                crate::adapters::record_from_jsonl_line(line, number).map_err(parse_error)?;
            if read.pins.as_ref().is_none_or(|pins| pins.wants(&record)) {
                plan.place(position, record, &mut placed);
            }
        }
        position += 1;
    }
    if position != stored {
        anyhow::bail!(
            "graph JSONL {} changed while it was read ({stored} records, then {position})",
            graph.display()
        );
    }
    Ok(HistoryReadPlan::into_file_order(placed))
}

/// Reads a store that keeps its history as versions (ADR 0025): the checks of
/// [`load_view_from_jsonl`], then only the versions that the view shows.
/// `None` when the read cannot be planned.
#[cfg(feature = "embedded-aletheiadb")]
fn read_planned(
    planned: crate::adapters::PlannedRead<'_>,
    read: &HistoryRead,
) -> Result<Option<Vec<GraphRecord>>> {
    if let Some(check) = read.window.as_ref().filter(|_| read.pins.is_none()) {
        let repositories = if check.repo.is_some() {
            planned.repositories()
        } else {
            Vec::new()
        };
        check.run(&repositories, |window, selector, targeted, repository| {
            planned.window_gap(window, selector, targeted, repository)
        })?;
    }
    let Some(view) = planned.plan() else {
        return Ok(None);
    };
    if read.pins.is_none() {
        check_budget(view.emitted(), read)?;
        history_window::note_coverage(view.window_coverage().map(<[_]>::to_vec));
    }
    let records = match &read.pins {
        Some(pins) => view.read_wanted(|record| pins.wants(record)),
        None => view.read(),
    };
    records
        .map(Some)
        .map_err(|e| anyhow::anyhow!("failed to read from embedded store: {e}"))
}

/// The records of an embedded store that this command may answer from.
///
/// Every lane, audit and export that reads a store comes through here, so
/// this is where an eviction (`eg forget-repo`) holds. A store re-emits the
/// commit snapshots of an evicted repository for the reads that name a
/// commit ([`HistoryRead::names_commits`]); every other read drops them.
#[cfg(feature = "embedded-aletheiadb")]
fn read_store_records(sink: &EmbeddedAletheiaSink) -> Result<Vec<GraphRecord>> {
    let records = read_stored_records(sink)?;
    Ok(if names_commits() {
        records
    } else {
        crate::repo_evict::without_evicted_snapshots(records)
    })
}

/// Reads every record of an embedded store under this command's
/// [`HistoryRead`] (budget-checked before the rebuild), with the commit
/// snapshots of evicted repositories.
#[cfg(feature = "embedded-aletheiadb")]
fn read_stored_records(sink: &EmbeddedAletheiaSink) -> Result<Vec<GraphRecord>> {
    let read_err = |e| anyhow::anyhow!("failed to read from embedded store: {e}");
    let Some(read) = selected_history_read() else {
        return sink.read_all_records().map_err(read_err);
    };
    if let Some(planned) = sink.plan_read(&read.view).map_err(read_err)?
        && let Some(records) = read_planned(planned, &read)?
    {
        return Ok(records);
    }
    let physical = sink.read_all_records_physical().map_err(read_err)?;
    if let Some(pins) = &read.pins {
        return Ok(pins.versions(physical));
    }
    check_window(&physical, &read)?;
    check_budget(
        crate::history_delta::planned_emission(&physical, &read.view),
        &read,
    )?;
    history_window::note_coverage(crate::history_delta::window_coverage(&physical, &read.view));
    Ok(crate::history_delta::materialize_in_store_order_with(
        physical, &read.view,
    ))
}

/// Loads query records for a targeted lane, using the sidecar index (issue #447)
/// to hydrate only the [`Selector`]'s closure when a valid `<graph>.idx` exists.
///
/// This is the ONE loader hook for the graph sidecar index. It is a pure
/// access-path optimization: the records it returns for a non-`Whole` selector
/// are a byte-identical superset of the records the migrated lane needs, so the
/// lane's output is unchanged from the cold path.
///
/// * `--data-dir`: unchanged embedded load (the embedded store is out of scope
///   for #447); the selector is ignored.
/// * `--graph` + [`Selector::Whole`]: the existing cold scan, byte-identical to
///   today (no index consulted).
/// * `--graph` + a non-`Whole` selector: load and validate `<graph>.idx`; on a
///   valid index hydrate the closure by seek, otherwise transparently fall back
///   to the cold scan. This path NEVER fails because of the index and NEVER
///   writes it.
pub(crate) fn load_records_selected(
    graph: Option<&Path>,
    data_dir: Option<&Path>,
    selector: &crate::graph_index::Selector,
) -> Result<Vec<GraphRecord>> {
    // Config fallback (issue #261): explicit `--data-dir` > `egregore.toml`
    // `data_dir`, and the config value applies only when the caller passed
    // neither `--graph` nor `--data-dir` — a `--graph` file read plus a
    // pinned store must not read as "both provided". Purely additive — only
    // turns the `(None, None)` error into a success when a config pins a store.
    let config_dir = config_data_dir();
    let data_dir = match (graph, data_dir) {
        (None, None) => config_dir.as_deref(),
        (_, data_dir) => data_dir,
    };
    match (graph, data_dir) {
        (Some(path), None) => load_records_from_jsonl_selected(path, selector),
        (None, Some(dir)) => load_records_from_db(dir),
        (Some(_), Some(_)) => {
            anyhow::bail!("provide only one of --graph or --data-dir, not both")
        }
        (None, None) => anyhow::bail!("provide --graph <path> or --data-dir <path>"),
    }
}

/// `--graph` half of [`load_records_selected`]: hydrate the selector's closure
/// through a valid sidecar index, else cold-scan the whole file.
pub(crate) fn load_records_from_jsonl_selected(
    graph: &Path,
    selector: &crate::graph_index::Selector,
) -> Result<Vec<GraphRecord>> {
    load_records_from_jsonl_selected_many(graph, std::slice::from_ref(selector))
}

/// [`load_records_from_jsonl_selected`] over the union of several selectors'
/// closures, for a lane whose answer reads records that no single closure
/// reaches.
///
/// Every indexed load also hydrates every `Repository` node: corpus-mode
/// detection reads the `source_snapshot` they carry, and owner / display
/// attribution reads their names. A closure that does not climb to the
/// repository (`ByKind("Import")` for `who-imports`) would otherwise see a
/// snapshot-less corpus and disclose `single_snapshot` where the cold read
/// says `head_anchored` (issue #538). Repository nodes are a handful of lines,
/// so this keeps the read targeted.
///
/// An empty slice, or any [`Selector::Whole`](crate::graph_index::Selector::Whole)
/// in it, is the cold whole-file scan.
pub(crate) fn load_records_from_jsonl_selected_many(
    graph: &Path,
    selectors: &[crate::graph_index::Selector],
) -> Result<Vec<GraphRecord>> {
    use crate::graph_index::{LazyGraphIndex, Selector};

    if selectors.is_empty() || selectors.iter().any(|s| matches!(s, Selector::Whole)) {
        return load_records_from_jsonl(graph);
    }
    // Try the index; ANY failure (absent, stale, corrupt, version mismatch, or a
    // hydration I/O error) transparently degrades to the cold scan.
    let Ok(index) = LazyGraphIndex::open(graph) else {
        return load_records_from_jsonl(graph);
    };
    // Compose with #457: over a history / corpus store the default HEAD-anchor
    // gate (`query::non_head_current_record_ids`) and the other history-view
    // lanes need GLOBAL commit topology and every version of every record to
    // decide what is current at HEAD — a set a targeted closure cannot soundly
    // supply. A closure would silently omit off-HEAD versions (or the
    // `Repository` snapshot / commit topology the gate reads), diverging from the
    // cold answer. So a history store falls back to the cold whole-file scan; a
    // plain current-tree `scan` graph (no temporal records) keeps the #447 fast
    // path, where head-anchoring drops nothing and the closure is byte-identical.
    if index.has_temporal_history() {
        return load_records_from_jsonl(graph);
    }
    let mut all = selectors.to_vec();
    all.push(Selector::ByKind("Repository".to_owned()));
    match index.hydrate_many(&all) {
        Ok(Some(records)) if !misses_bare_name(selectors, &records) => Ok(records),
        Ok(_) | Err(_) => load_records_from_jsonl(graph),
    }
}

/// True when a [`ByName`](crate::graph_index::Selector::ByName) selector holds
/// a bare symbol name (`leaf`, no qualifier) that no hydrated `Symbol` node
/// carries live. A same-named `Repository`, `File` or `Module` node, or a
/// tombstoned symbol (the closure pulls its tombstone), does not count:
/// the symbol lookup still misses and its closure lacks the qualified symbols.
///
/// That lane is about to answer `no_match`, and its envelope lists the
/// qualified names ending in the bare name (`a::leaf`), which a by-name
/// closure cannot reach. The caller then reads the whole graph, on that miss
/// only; a hit keeps the targeted read.
fn misses_bare_name(selectors: &[crate::graph_index::Selector], records: &[GraphRecord]) -> bool {
    selectors.iter().any(|selector| match selector {
        crate::graph_index::Selector::ByName(name) => {
            crate::query::is_bare_symbol_name(name) && {
                let liveness = crate::query::liveness::Liveness::new(records);
                !records.iter().any(|record| {
                    matches!(
                        record,
                        GraphRecord::Node {
                            id,
                            kind: crate::NodeKind::Symbol,
                            name: Some(n),
                            ..
                        } if n == name && !liveness.deleted(id)
                    )
                })
            }
        }
        _ => false,
    })
}

/// Loads the records `eg query symbol <handle> --graph` needs on the plain
/// current-state fast path (issues #447, #538).
///
/// Each row's `extraction_completeness` reads the `Diagnostic` markers on the
/// symbol's file, and those markers have no edge to the symbol, so the symbol's
/// own closure never reaches them. Through a valid sidecar index this hydrates
/// the symbol closure first, then adds a [`ByPath`](crate::graph_index::Selector::ByPath)
/// closure for every file a matched symbol lives in. The read grows with the
/// matched files, not with the graph (hydrating every `Diagnostic` node would
/// grow with the graph and break the `query-budget` scaling gate). Without a
/// usable index, or over a history store, it cold-scans the whole file.
pub(crate) fn load_symbol_records_from_jsonl(
    graph: &Path,
    handle: &str,
) -> Result<Vec<GraphRecord>> {
    use crate::graph_index::{LazyGraphIndex, Selector};

    let indexed = || -> Option<Vec<GraphRecord>> {
        let index = LazyGraphIndex::open(graph).ok()?;
        if index.has_temporal_history() {
            return None;
        }
        let symbol = super::symbol_handle_selector(handle);
        let closure = index.hydrate(&symbol).ok()??;
        let mut selectors = vec![symbol, Selector::ByKind("Repository".to_owned())];
        selectors.extend(
            paths_of_symbol(&closure, handle)
                .into_iter()
                .map(Selector::ByPath),
        );
        index.hydrate_many(&selectors).ok()?
    };
    indexed().map_or_else(|| load_records_from_jsonl(graph), Ok)
}

/// The files of the symbols that a record ID or a name stands for.
pub(super) fn paths_of_symbol(
    records: &[GraphRecord],
    handle: &str,
) -> std::collections::BTreeSet<String> {
    let path = |record: &GraphRecord| match record {
        GraphRecord::Node {
            id,
            kind: crate::NodeKind::Symbol,
            name,
            repo_relative_path: Some(path),
            ..
        } if id == handle || name.as_deref() == Some(handle) => Some(path.clone()),
        _ => None,
    };
    records.iter().filter_map(path).collect()
}

/// Loads the records `eg query transitive-callers <handle> --graph` needs on
/// the plain current-state, unscoped path.
///
/// Through a valid sidecar index (issue #447) this hydrates the handle's own
/// closure (what `query deps` reads to resolve the same handle), every node
/// whose path is the handle (handle resolution tries a file path before a
/// symbol name), and the handle's whole inbound `CALLS`/`REFERENCES` reach
/// ([`Selector::Callers`](crate::graph_index::Selector::Callers)). The read
/// grows with the answer, not with the graph.
///
/// The targeted read is kept only when it resolves the handle to a target.
/// Every other outcome reads the whole file, so its answer is the cold one:
/// a task-shaped handle (resolved through task links no closure reaches), a
/// miss (its `no_match` envelope lists qualified-name suggestions from the
/// whole graph, and the source-handle step reads failure provenance), and a
/// resolution error. Without a usable index, or over a history store, it
/// cold-scans the whole file.
pub(crate) fn load_transitive_callers_records_from_jsonl(
    graph: &Path,
    handle: &str,
) -> Result<Vec<GraphRecord>> {
    use crate::graph_index::Selector;

    load_reach_records_from_jsonl(graph, handle, Selector::Callers(handle.to_owned()))
}

/// Loads the records `eg query transitive-callees <handle> --graph` needs on
/// the plain current-state, unscoped path.
///
/// The outbound mirror of [`load_transitive_callers_records_from_jsonl`]: the
/// lane resolves its handle the same way, then walks the outbound
/// `CALLS`/`IMPLEMENTS`/`IMPORTS`/`REFERENCES` reach that
/// [`Selector::Callees`](crate::graph_index::Selector::Callees) hydrates. The
/// same outcomes read the whole file.
pub(crate) fn load_transitive_callees_records_from_jsonl(
    graph: &Path,
    handle: &str,
) -> Result<Vec<GraphRecord>> {
    use crate::graph_index::Selector;

    load_reach_records_from_jsonl(graph, handle, Selector::Callees(handle.to_owned()))
}

/// Loads the records `eg query change-impact <handle> --graph` needs on the
/// plain current-state, unscoped path.
///
/// Through a valid sidecar index this hydrates the `depth`-hop neighbourhood
/// the lane reports ([`Selector::Impact`](crate::graph_index::Selector::Impact)),
/// so the read grows with the answer and with the graph's `Import` nodes, which
/// the lane matches by name. The read is kept only when it resolves the handle
/// to a target; see [`load_transitive_callers_records_from_jsonl`] for the
/// outcomes that read the whole file instead.
pub(crate) fn load_change_impact_records_from_jsonl(
    graph: &Path,
    handle: &str,
    depth: usize,
) -> Result<Vec<GraphRecord>> {
    use crate::graph_index::Selector;

    let impact = Selector::Impact {
        handle: handle.to_owned(),
        depth,
    };
    load_resolved_records_from_jsonl(graph, handle, &[impact])
}

/// The targeted read behind the reach lanes: `reach` plus what
/// `resolve_failure_handle` needs to resolve `handle` as the whole graph does.
/// See [`load_transitive_callers_records_from_jsonl`] for the outcomes that
/// read the whole file instead.
fn load_reach_records_from_jsonl(
    graph: &Path,
    handle: &str,
    reach: crate::graph_index::Selector,
) -> Result<Vec<GraphRecord>> {
    use crate::graph_index::Selector;

    let selectors = [
        super::symbol_handle_selector(handle),
        Selector::ByPath(handle.to_owned()),
        reach,
    ];
    load_resolved_records_from_jsonl(graph, handle, &selectors)
}

/// Reads the closure of `selectors`, and the whole file instead when `handle`
/// is task-shaped or the closure does not resolve it to a target.
fn load_resolved_records_from_jsonl(
    graph: &Path,
    handle: &str,
    selectors: &[crate::graph_index::Selector],
) -> Result<Vec<GraphRecord>> {
    if is_task_shaped(handle) {
        return load_records_from_jsonl(graph);
    }
    let records = load_records_from_jsonl_selected_many(graph, selectors)?;
    if resolves(&records, handle) {
        Ok(records)
    } else {
        load_records_from_jsonl(graph)
    }
}

/// Whether a handle names a task and not code.
pub(super) fn is_task_shaped(handle: &str) -> bool {
    handle.starts_with("project:")
        || !matches!(
            crate::query::resolve_task_ids(&[], handle),
            Err(crate::query::TaskResolveError::Unsupported { .. })
        )
}

/// Whether `handle` names something in `records`.
pub(super) fn resolves(records: &[GraphRecord], handle: &str) -> bool {
    let index = crate::query::RepositoryIndex::build(records);
    crate::query::resolve_failure_handle(records, handle, &index, None)
        .is_ok_and(|target| !target.is_empty())
}

/// Loads the records `eg query tests <handle> --graph` needs on the plain
/// current-state, unscoped path.
///
/// `query tests` resolves the handle exactly as `transitive-callers` does
/// (`resolve_failure_handle`) and then walks the inbound `CALLS` reach,
/// which is contained in the inbound `CALLS`/`REFERENCES` reach the
/// transitive-callers read hydrates, so it reads the same targeted record
/// set: the handle's closure, every node whose path is the handle, and the
/// [`Selector::Callers`](crate::graph_index::Selector::Callers) closure. The
/// lane ignores the extra `REFERENCES` edges just as it does over the whole
/// graph. The read is kept only when it resolves the handle to a target; a
/// miss (its `no_match` envelope suggests names from the whole graph), a
/// task-shaped handle and a resolution error read the whole file, and so
/// does a graph without a usable index or with temporal history.
pub(crate) fn load_covering_tests_records_from_jsonl(
    graph: &Path,
    handle: &str,
) -> Result<Vec<GraphRecord>> {
    load_transitive_callers_records_from_jsonl(graph, handle)
}

/// Loads the records `eg query drift --graph` needs (issue #120).
///
/// Through a valid sidecar index it reads every `SemanticDrift` node, ranks
/// them like the lane does, then adds only the closure of the top `limit`
/// rows (the drift node and the target it resolves), so the read does not
/// grow with the rest of the graph. Without a usable index, or over a history
/// store, it cold-scans the whole file.
pub(crate) fn load_drift_records(graph: &Path, limit: usize) -> Result<Vec<GraphRecord>> {
    use crate::graph_index::{LazyGraphIndex, Selector};

    let kind = Selector::ByKind("SemanticDrift".to_owned());
    let indexed = || -> Option<Vec<GraphRecord>> {
        let index = LazyGraphIndex::open(graph).ok()?;
        if index.has_temporal_history() {
            return None;
        }
        let drifts = index.hydrate(&kind).ok()??;
        // Every `Repository` node, so owner and display attribution see the
        // same repositories (and schema versions) as a cold read.
        let mut selectors = vec![kind.clone(), Selector::ByKind("Repository".to_owned())];
        for record in query::largest_semantic_drifts(&drifts, limit) {
            selectors.push(Selector::Anchored(record.id().to_owned()));
            if let GraphRecord::Node {
                semantic_drift: Some(drift),
                ..
            } = record
            {
                selectors.push(Selector::Lineage(drift.target_record_id.clone()));
                selectors.push(Selector::Lineage(drift.prior_record_id.clone()));
            }
        }
        index.hydrate_many(&selectors).ok()?
    };
    indexed().map_or_else(|| load_records_from_jsonl(graph), Ok)
}

/// Refuses a `--data-dir` that is missing, empty or not a store, before a read
/// copies and opens it.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn validate_existing_embedded_store(data_dir: &Path) -> Result<()> {
    match fs::read_dir(data_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!(
                "error: embedded store not found at {} - \
                 run `eg ingest --adapter embedded --data-dir <path>` first",
                data_dir.display()
            );
        }
        Ok(mut entries) => {
            if entries.next().is_none() {
                anyhow::bail!(
                    "error: embedded store at {} is empty - \
                     run `eg ingest --adapter embedded --data-dir <path>` first",
                    data_dir.display()
                );
            }
            if crate::engine::store::Store::is_in(data_dir) {
                anyhow::bail!(
                    "error: {} {}",
                    data_dir.display(),
                    crate::adapters::aletheiadb::ENGINE_STORE_ADVICE
                );
            }
            if !holds_embedded_store(data_dir) {
                anyhow::bail!("{}", not_a_store_message(data_dir));
            }
        }
        Err(_) => {}
    }
    Ok(())
}

/// Whether `data_dir` has a folder that every `AletheiaDB` open creates. One is
/// enough: a store that lost the other is damaged, and the engine reports that.
#[cfg(feature = "embedded-aletheiadb")]
fn holds_embedded_store(data_dir: &Path) -> bool {
    ["wal", "indexes"]
        .iter()
        .any(|name| data_dir.join(name).is_dir())
}

/// The engine opens any folder as a store without records, so without this
/// refusal a wrong `--data-dir` reads as "no such symbol".
#[cfg(feature = "embedded-aletheiadb")]
fn not_a_store_message(data_dir: &Path) -> String {
    let inner = data_dir.join(crate::project_config::default_data_dir());
    let remedy = if holds_embedded_store(&inner) {
        format!(
            "the store is inside it: pass `--data-dir {}`",
            inner.display()
        )
    } else {
        "run `eg ingest --adapter embedded --data-dir <path>` first".to_owned()
    };
    format!(
        "error: {} is not an embedded store (no `wal` or `indexes` folder) - {remedy}",
        data_dir.display()
    )
}

pub(crate) fn load_records_from_db(data_dir: &Path) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        if let Some(read) = engine_read::selected(data_dir) {
            return Ok(read.load(data_dir, false)?.0);
        }
        validate_existing_embedded_store(data_dir)?;
        let sink = EmbeddedAletheiaSink::open_read_snapshot(data_dir)
            .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
        read_store_records(&sink)
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// [`load_records_from_db`] with the commit snapshots of evicted
/// repositories: for `eg forget-repo` itself, whose plan discloses them, and
/// for `eg init`, which must not take an evicted history for a missing one.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn load_records_with_evicted_history(data_dir: &Path) -> Result<Vec<GraphRecord>> {
    validate_existing_embedded_store(data_dir)?;
    let sink = EmbeddedAletheiaSink::open_read_snapshot(data_dir)
        .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
    read_stored_records(&sink)
}

/// What a working-tree refresh retired from an embedded store, which the
/// serving read drops: the last version of each retired code node, and the
/// attribution parents of tombstoned records (issue #585), so a deleted row
/// can still be attributed to its repository for `--repo` scoping.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RetiredCode {
    /// See `EmbeddedAletheiaSink::read_retired_code_nodes`.
    pub nodes: Vec<GraphRecord>,
    /// See `EmbeddedAletheiaSink::tombstoned_record_parents`.
    pub parents: BTreeMap<String, String>,
    /// The commit that deleted a node, and its time, by record ID. Only the
    /// new store knows it without the history of the node.
    pub commits: BTreeMap<String, (String, String)>,
}

/// [`load_records_selected`] plus, when `want_retired`, the [`RetiredCode`]
/// of the same store.
///
/// Over `--data-dir` both reads come from ONE private store snapshot, so the
/// answer costs one store copy and one engine open, and the two halves can
/// never disagree about which store state they describe. A `--graph` file's
/// lines already carry every retired node and tombstoned edge, so it returns
/// none.
pub(crate) fn load_records_with_retired_selected(
    graph: Option<&Path>,
    data_dir: Option<&Path>,
    selectors: &[crate::graph_index::Selector],
    want_retired: bool,
) -> Result<(Vec<GraphRecord>, RetiredCode)> {
    // Same `egregore.toml` fallback as [`load_records_selected`].
    let config_dir = config_data_dir();
    let data_dir = match (graph, data_dir) {
        (None, None) => config_dir.as_deref(),
        (_, data_dir) => data_dir,
    };
    match (graph, data_dir) {
        (Some(path), None) => Ok((
            load_records_from_jsonl_selected_many(path, selectors)?,
            RetiredCode::default(),
        )),
        (None, Some(dir)) => load_records_with_retired_from_db(dir, want_retired),
        (Some(_), Some(_)) => {
            anyhow::bail!("provide only one of --graph or --data-dir, not both")
        }
        (None, None) => anyhow::bail!("provide --graph <path> or --data-dir <path>"),
    }
}

/// `--data-dir` half of [`load_records_with_retired_selected`].
fn load_records_with_retired_from_db(
    data_dir: &Path,
    want_retired: bool,
) -> Result<(Vec<GraphRecord>, RetiredCode)> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        if let Some(read) = engine_read::selected(data_dir) {
            return read.load(data_dir, want_retired);
        }
        validate_existing_embedded_store(data_dir)?;
        let sink = EmbeddedAletheiaSink::open_read_snapshot(data_dir)
            .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
        let records = read_store_records(&sink)?;
        let retired = if want_retired {
            let read_err = |e| anyhow::anyhow!("failed to read from embedded store: {e}");
            RetiredCode {
                nodes: sink.read_retired_code_nodes().map_err(read_err)?,
                parents: sink.tombstoned_record_parents().map_err(read_err)?,
                commits: BTreeMap::new(),
            }
        } else {
            RetiredCode::default()
        };
        Ok((records, retired))
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = (data_dir, want_retired);
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// Reads the tombstoned-record → attribution-parent map from an embedded
/// store (issue #234 `--repo` scoping).
///
/// The current-state read suppresses tombstoned edge and node records, so a
/// scoped producer-drift run cannot resolve a deletion tombstone's
/// `deleted_id` from the record slice alone; this recovers the edge sources
/// and containment parents the append-only store still holds. Callers
/// honouring the read-only guarantee must pass the same throwaway store copy
/// they load records from.
pub(crate) fn load_tombstoned_record_parents_from_db(
    data_dir: &Path,
) -> Result<BTreeMap<String, String>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        // The new store has no tombstones in its records.
        if engine_read::selected(data_dir).is_some() {
            return Ok(BTreeMap::default());
        }
        validate_existing_embedded_store(data_dir)?;
        let sink = EmbeddedAletheiaSink::open_read_snapshot(data_dir)
            .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
        sink.tombstoned_record_parents()
            .map_err(|e| anyhow::anyhow!("failed to read from embedded store: {e}"))
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// Keeps a [`readonly_audit_store`] copy alive; dropping it removes the copy.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) type ReadOnlyStoreGuard = crate::adapters::read_copy::ReadCopyDir;
/// Keeps a [`readonly_audit_store`] copy alive (no copy without the feature).
#[cfg(not(feature = "embedded-aletheiadb"))]
pub(crate) type ReadOnlyStoreGuard = std::convert::Infallible;

/// Returns a read-only working location for embedded-store audit reads plus the
/// copy guard that must outlive those reads.
///
/// With the embedded feature this is a private copy of the store, so the audit
/// never re-persists or otherwise mutates the original; the copy's directory
/// is reclaimed even when the command ends through `process::exit`. Without
/// the feature the path is returned unchanged (the subsequent read bails on
/// the missing feature).
#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(clippy::unnecessary_wraps))]
pub(crate) fn readonly_audit_store(
    data_dir: &Path,
) -> Result<(PathBuf, Option<ReadOnlyStoreGuard>)> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        if engine_read::selected(data_dir).is_none() {
            validate_existing_embedded_store(data_dir)?;
        }
        let temp = crate::adapters::read_copy::ReadCopyDir::claim(data_dir)
            .context("failed to create temporary read-only store copy")?;
        let copy_root = temp.path().join("store");
        crate::adapters::read_copy::copy_store_tree(data_dir, &copy_root).with_context(|| {
            format!(
                "failed to copy store {} for read-only audit",
                data_dir.display()
            )
        })?;
        Ok((copy_root, Some(temp)))
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        Ok((data_dir.to_path_buf(), None))
    }
}

/// Loads records from an embedded `--data-dir` store without mutating it (issue #82).
///
/// The embedded engine re-persists its index files on open, so a freshness check
/// that opened the live store directly would modify it — violating the read-only
/// guarantee. The base loader reads a private copy, leaving the original
/// byte-for-byte untouched.
pub(crate) fn load_records_from_data_dir_readonly(data_dir: &Path) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        // The base loader already reads a private copy (`open_read_snapshot`).
        load_records_from_db(data_dir)
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// Loads records from an embedded store, additionally retaining every
/// superseded non-temporal log observation (issue #363).
///
/// Mirrors [`load_records_from_db`] but calls
/// [`EmbeddedAletheiaSink::read_all_records_log_retained`], so the `--data-dir`
/// log-signature coalescers (#326 `log-deltas`, #324 `error-context`) see the
/// duplicate `ErrorSignature` / `LogOccurrenceBucket` versions that differing
/// `scan-logs` ingests append, exactly as the `--graph` path does over
/// concatenated JSONL. Non-log kinds keep their single current-state record.
#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(dead_code))]
pub(crate) fn load_records_from_db_log_retained(data_dir: &Path) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        if let Some(read) = engine_read::selected(data_dir) {
            return Ok(read.load(data_dir, false)?.0);
        }
        validate_existing_embedded_store(data_dir)?;
        let sink = EmbeddedAletheiaSink::open_read_snapshot(data_dir)
            .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
        let records = sink
            .read_all_records_log_retained()
            .map_err(|e| anyhow::anyhow!("failed to read from embedded store: {e}"))?;
        check_selected_window(&records)?;
        Ok(records)
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// Log-retained record load that leaves the store byte-for-byte untouched (issue
/// #363), for the strictly read-only `log-deltas` / `error-context` lanes.
///
/// Opening the embedded engine in place re-persists its on-disk index files, so
/// this copies the store to a throwaway temporary directory and reads the
/// log-retained view from the copy (mirrors [`load_records_from_data_dir_readonly`]).
pub(crate) fn load_records_from_data_dir_log_retained_readonly(
    data_dir: &Path,
) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        // The base loader checks the store and reads a private copy.
        load_records_from_db_log_retained(data_dir)
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// Loads query records for a transaction-time query (issue #66).
///
/// The `--graph` JSONL path already preserves every written line, so it is used
/// unchanged. The embedded `--data-dir` path additionally surfaces superseded
/// non-temporal versions so a prior store view can be reconstructed.
pub(crate) fn load_query_records_history(
    graph: Option<&Path>,
    data_dir: Option<&Path>,
) -> Result<Vec<GraphRecord>> {
    // Config fallback (issue #261): explicit `--data-dir` > `egregore.toml`
    // `data_dir`, and the config value applies only when the caller passed
    // neither `--graph` nor `--data-dir` — a `--graph` file read plus a
    // pinned store must not read as "both provided". Purely additive — only
    // turns the `(None, None)` error into a success when a config pins a store.
    let config_dir = config_data_dir();
    let data_dir = match (graph, data_dir) {
        (None, None) => config_dir.as_deref(),
        (_, data_dir) => data_dir,
    };
    match (graph, data_dir) {
        (Some(path), None) => load_records_from_jsonl(path),
        (None, Some(dir)) => load_records_from_db_history(dir),
        (Some(_), Some(_)) => {
            anyhow::bail!("provide only one of --graph or --data-dir, not both")
        }
        (None, None) => anyhow::bail!("provide --graph <path> or --data-dir <path>"),
    }
}

pub(crate) fn load_records_from_db_history(data_dir: &Path) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        if let Some(read) = engine_read::selected(data_dir) {
            return Ok(read.load(data_dir, false)?.0);
        }
        validate_existing_embedded_store(data_dir)?;
        let sink = EmbeddedAletheiaSink::open_read_snapshot(data_dir)
            .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
        let records = sink
            .read_all_records_including_superseded()
            .map_err(|e| anyhow::anyhow!("failed to read from embedded store: {e}"))?;
        check_selected_window(&records)?;
        Ok(records)
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// Loads the history-inclusive view from a store without mutating it (issue #85).
///
/// `eg evidence_freshness` is strictly read-only, but opening the embedded engine
/// re-persists its on-disk index files. This copies the store to a throwaway
/// temporary directory and reads the history-inclusive view from the copy, leaving
/// the original byte-for-byte untouched (mirrors `load_records_from_data_dir_readonly`).
pub(crate) fn load_records_from_db_history_readonly(data_dir: &Path) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        // The base loader checks the store and reads a private copy.
        load_records_from_db_history(data_dir)
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// Like [`load_records_from_db_history`], but additionally collapses
/// enrichment-only rewrites of a non-temporal log observation (issue #363).
///
/// Mirrors [`load_records_from_db_history`] but calls
/// [`EmbeddedAletheiaSink::read_all_records_including_superseded_log_retained`],
/// so the `--at`/`--as-of` `error-context` (#324) lane sees enrichment-only
/// `ErrorSignature` rewrites collapsed to a single observation (never
/// double-counted) while every non-log superseded/temporal version stays intact
/// for valid-time reconstruction.
#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(dead_code))]
pub(crate) fn load_records_from_db_history_log_retained(
    data_dir: &Path,
) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        if let Some(read) = engine_read::selected(data_dir) {
            return Ok(read.load(data_dir, false)?.0);
        }
        validate_existing_embedded_store(data_dir)?;
        let sink = EmbeddedAletheiaSink::open_read_snapshot(data_dir)
            .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
        let records = sink
            .read_all_records_including_superseded_log_retained()
            .map_err(|e| anyhow::anyhow!("failed to read from embedded store: {e}"))?;
        check_selected_window(&records)?;
        Ok(records)
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// History-inclusive, log-retained record load that leaves the store
/// byte-for-byte untouched (issue #363), for the strictly read-only
/// `error-context --at`/`--as-of` lane.
///
/// Opening the embedded engine in place re-persists its on-disk index files, so
/// this copies the store to a throwaway temporary directory and reads the
/// log-retained history-inclusive view from the copy (mirrors
/// [`load_records_from_db_history_readonly`]). The only difference from that
/// function is the underlying read: enrichment-only log rewrites are collapsed
/// (see [`load_records_from_db_history_log_retained`]).
pub(crate) fn load_records_from_db_history_log_retained_readonly(
    data_dir: &Path,
) -> Result<Vec<GraphRecord>> {
    #[cfg(feature = "embedded-aletheiadb")]
    {
        // The base loader checks the store and reads a private copy.
        load_records_from_db_history_log_retained(data_dir)
    }
    #[cfg(not(feature = "embedded-aletheiadb"))]
    {
        let _ = data_dir;
        anyhow::bail!("--data-dir requires the embedded-aletheiadb feature")
    }
}

/// History-inclusive record load for the strictly read-only evidence-freshness
/// command. `--graph` is already read-only; `--data-dir` reads a throwaway copy.
pub(crate) fn load_evidence_freshness_records(
    graph: Option<&Path>,
    data_dir: Option<&Path>,
) -> Result<Vec<GraphRecord>> {
    // Config fallback (issue #261): explicit `--data-dir` > `egregore.toml`
    // `data_dir`, and the config value applies only when the caller passed
    // neither `--graph` nor `--data-dir` — a `--graph` file read plus a
    // pinned store must not read as "both provided". Purely additive — only
    // turns the `(None, None)` error into a success when a config pins a store.
    let config_dir = config_data_dir();
    let data_dir = match (graph, data_dir) {
        (None, None) => config_dir.as_deref(),
        (_, data_dir) => data_dir,
    };
    match (graph, data_dir) {
        (Some(path), None) => load_records_from_jsonl(path),
        (None, Some(dir)) => load_records_from_db_history_readonly(dir),
        (Some(_), Some(_)) => {
            anyhow::bail!("provide only one of --graph or --data-dir, not both")
        }
        (None, None) => anyhow::bail!("provide --graph <path> or --data-dir <path>"),
    }
}

#[cfg(all(test, feature = "embedded-aletheiadb"))]
mod tests {
    use super::*;
    use crate::adapters::GraphSink;
    use crate::adapters::read_snapshot_opens_for_test;
    use crate::graph_index::Selector;
    use crate::ir::{SourceSpan, stable_id};

    fn symbol(id: &str, name: &str) -> GraphRecord {
        GraphRecord::symbol(
            id.to_owned(),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            name.to_owned(),
            format!("fn {name}"),
        )
    }

    /// A store holding one live symbol and one symbol a tombstone retired.
    fn store_with_retired_symbol(data_dir: &Path) -> (String, String) {
        let live = stable_id(&["node", "symbol", "src/lib.rs", "stays"]);
        let retired = stable_id(&["node", "symbol", "src/lib.rs", "goes"]);
        let mut sink = EmbeddedAletheiaSink::open(data_dir).expect("store opens");
        sink.write_record(&symbol(&live, "stays"))
            .expect("live symbol writes");
        sink.write_record(&symbol(&retired, "goes"))
            .expect("retired symbol writes");
        sink.write_record(&GraphRecord::Tombstone {
            id: stable_id(&["tombstone", &retired, "refresh"]),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: retired.clone(),
            summary: "retired by refresh".to_owned(),
            producer: None,
        })
        .expect("tombstone writes");
        (live, retired)
    }

    /// `query symbol --data-dir` reads its records AND the retired code
    /// nodes from ONE private store snapshot: one copy, one engine open, per
    /// answer — and both reads return exactly what two separate snapshots
    /// of the same store returned.
    #[test]
    fn records_and_retired_nodes_come_from_one_snapshot() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("store");
        let (live, retired) = store_with_retired_symbol(&data_dir);

        let expected_records = load_records_from_db(&data_dir).expect("records load");
        let expected_retired = EmbeddedAletheiaSink::open_read_snapshot(&data_dir)
            .expect("snapshot opens")
            .read_retired_code_nodes()
            .expect("retired nodes read");
        let expected_parents = EmbeddedAletheiaSink::open_read_snapshot(&data_dir)
            .expect("snapshot opens")
            .tombstoned_record_parents()
            .expect("parents read");
        assert!(expected_records.iter().any(|r| r.id() == live));
        assert!(expected_retired.iter().any(|r| r.id() == retired));

        let before = read_snapshot_opens_for_test();
        let (records, retired_nodes) =
            load_records_with_retired_selected(None, Some(&data_dir), &[Selector::Whole], true)
                .expect("combined load");
        assert_eq!(
            read_snapshot_opens_for_test() - before,
            1,
            "one snapshot per answer"
        );
        assert_eq!(records, expected_records);
        assert_eq!(retired_nodes.nodes, expected_retired);
        // The tombstoned-record parents (issue #585 `--repo` attribution of
        // deleted rows) come from the same snapshot read.
        assert_eq!(retired_nodes.parents, expected_parents);
    }

    /// Lanes that never read retired nodes (`--at`, `--as-of`) skip that
    /// read, and still open the store once.
    #[test]
    fn retired_read_is_skipped_when_not_wanted() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("store");
        store_with_retired_symbol(&data_dir);

        let expected_records = load_records_from_db(&data_dir).expect("records load");
        let before = read_snapshot_opens_for_test();
        let (records, retired_nodes) =
            load_records_with_retired_selected(None, Some(&data_dir), &[Selector::Whole], false)
                .expect("combined load");
        assert_eq!(read_snapshot_opens_for_test() - before, 1);
        assert_eq!(records, expected_records);
        assert_eq!(retired_nodes, RetiredCode::default());
    }

    /// A `--graph` file already carries every retired node on its own
    /// lines, so the combined load returns none and opens no store.
    #[test]
    fn graph_file_load_has_no_retired_nodes_and_opens_no_store() {
        let temp = tempfile::tempdir().expect("temp dir");
        let graph = temp.path().join("graph.jsonl");
        let record = symbol(&stable_id(&["node", "symbol", "src/lib.rs", "f"]), "f");
        fs::write(
            &graph,
            format!("{}\n", serde_json::to_string(&record).expect("serialize")),
        )
        .expect("graph writes");

        let before = read_snapshot_opens_for_test();
        let (records, retired_nodes) =
            load_records_with_retired_selected(Some(&graph), None, &[Selector::Whole], true)
                .expect("combined load");
        assert_eq!(read_snapshot_opens_for_test(), before);
        assert_eq!(records, vec![record]);
        assert_eq!(retired_nodes, RetiredCode::default());
    }
}

#[cfg(test)]
mod transitive_callers_read_tests {
    use super::*;
    use crate::graph_index::{GraphIndex, index_path_for};
    use crate::ir::{EdgeLabel, Graph, NodeKind, SourceSpan, stable_id};

    const fn span(line: usize) -> SourceSpan {
        SourceSpan {
            start_byte: 0,
            end_byte: 10,
            start_line: line,
            end_line: line,
            start_column: None,
            end_column: None,
        }
    }

    fn sym(graph: &mut Graph, name: &str, line: usize) -> String {
        let id = stable_id(&["node", "Symbol", "src/lib.rs", name]);
        graph.push(GraphRecord::syntax_node(
            id.clone(),
            NodeKind::Symbol,
            "src/lib.rs".to_owned(),
            span(line),
            name.to_owned(),
            "rust",
            format!("fn {name}"),
        ));
        id
    }

    /// A repository with 300 unrelated symbols and one caller chain
    /// `top -> mid -> leaf`, written with its sidecar index.
    fn indexed_graph() -> (tempfile::TempDir, std::path::PathBuf, usize) {
        let mut graph = Graph::new();
        graph.push(GraphRecord::node(
            stable_id(&["node", "Repository", "r"]),
            NodeKind::Repository,
            None,
            None,
            Some("r".to_owned()),
            "Repository r".to_owned(),
        ));
        for n in 0..300 {
            sym(&mut graph, &format!("unrelated_{n}"), n + 10);
        }
        let leaf = sym(&mut graph, "leaf", 1);
        let mid = sym(&mut graph, "mid", 2);
        let top = sym(&mut graph, "top", 3);
        for (from, to) in [(&mid, &leaf), (&top, &mid)] {
            graph.push(GraphRecord::edge(
                EdgeLabel::Calls,
                from.clone(),
                to.clone(),
                None,
                "calls".to_owned(),
            ));
        }
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("graph.jsonl");
        let text = graph.to_jsonl().expect("jsonl");
        let total = text.lines().count();
        std::fs::write(&path, text).expect("write graph");
        GraphIndex::build(&path)
            .expect("index builds")
            .write_atomic(&index_path_for(&path))
            .expect("index writes");
        (dir, path, total)
    }

    fn names(records: &[GraphRecord]) -> Vec<&str> {
        records
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node {
                    kind: NodeKind::Symbol,
                    name: Some(name),
                    ..
                } => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn indexed_read_hydrates_only_the_inbound_reach() {
        let (_dir, path, total) = indexed_graph();
        let records =
            load_transitive_callers_records_from_jsonl(&path, "leaf").expect("targeted read");
        // The repository node, three symbols and two CALLS edges.
        assert_eq!(records.len(), 6, "read {} of {total}", records.len());
        assert_eq!(names(&records), ["leaf", "mid", "top"]);
    }

    #[test]
    fn callees_indexed_read_hydrates_only_the_outbound_reach() {
        let (_dir, path, total) = indexed_graph();
        let records =
            load_transitive_callees_records_from_jsonl(&path, "top").expect("targeted read");
        // The repository node, three symbols and two CALLS edges.
        assert_eq!(records.len(), 6, "read {} of {total}", records.len());
        assert_eq!(names(&records), ["leaf", "mid", "top"]);
        // `leaf` calls nothing, so its read stays its own neighbourhood.
        let records =
            load_transitive_callees_records_from_jsonl(&path, "leaf").expect("targeted read");
        assert!(records.len() <= 6, "read {} of {total}", records.len());
    }

    #[test]
    fn callees_miss_task_handle_and_absent_index_read_the_whole_graph() {
        let (_dir, path, total) = indexed_graph();
        for handle in ["no_such_symbol", "owner/repo#12", "t.jsonl:1"] {
            let records = load_transitive_callees_records_from_jsonl(&path, handle).expect("cold");
            assert_eq!(records.len(), total, "{handle} reads the whole graph");
        }
        std::fs::remove_file(index_path_for(&path)).expect("drop index");
        let records = load_transitive_callees_records_from_jsonl(&path, "top").expect("cold read");
        assert_eq!(records.len(), total);
    }

    #[test]
    fn change_impact_indexed_read_hydrates_only_the_neighbourhood() {
        let (_dir, path, total) = indexed_graph();
        let read = |handle: &str, depth: usize| {
            load_change_impact_records_from_jsonl(&path, handle, depth).expect("targeted read")
        };
        // One hop from `leaf`: the repository node, two symbols, one edge.
        let records = read("leaf", 1);
        assert_eq!(records.len(), 4, "read {} of {total}", records.len());
        assert_eq!(names(&records), ["leaf", "mid"]);
        // The next hop adds `top` and its edge, and nothing is left to add.
        assert_eq!(names(&read("leaf", 2)), ["leaf", "mid", "top"]);
        assert_eq!(read("leaf", usize::MAX), read("leaf", 2));
        // `mid` is reported from both sides.
        assert_eq!(names(&read("mid", 1)), ["leaf", "mid", "top"]);
        // Zero hops read the anchor alone.
        assert_eq!(names(&read("leaf", 0)), ["leaf"]);
    }

    #[test]
    fn change_impact_miss_task_handle_and_absent_index_read_the_whole_graph() {
        let (_dir, path, total) = indexed_graph();
        for handle in ["no_such_symbol", "owner/repo#12", "t.jsonl:1", "r"] {
            let records = load_change_impact_records_from_jsonl(&path, handle, 1).expect("cold");
            assert_eq!(records.len(), total, "{handle} reads the whole graph");
        }
        std::fs::remove_file(index_path_for(&path)).expect("drop index");
        let records = load_change_impact_records_from_jsonl(&path, "leaf", 1).expect("cold read");
        assert_eq!(records.len(), total);
    }

    #[test]
    fn covering_tests_indexed_read_hydrates_only_the_inbound_reach() {
        let (_dir, path, total) = indexed_graph();
        for handle in ["leaf", "mid"] {
            let records =
                load_covering_tests_records_from_jsonl(&path, handle).expect("targeted read");
            assert!(
                records.len() < total,
                "{handle}: read {} of {total}",
                records.len()
            );
            assert!(names(&records).contains(&handle));
            assert!(names(&records).iter().all(|n| !n.starts_with("unrelated_")));
        }
        // The anchor's whole inbound CALLS reach is present: `top` reaches
        // `leaf` through `mid`.
        let records = load_covering_tests_records_from_jsonl(&path, "leaf").expect("read");
        assert_eq!(names(&records), ["leaf", "mid", "top"]);
    }

    #[test]
    fn covering_tests_miss_task_handle_and_absent_index_read_the_whole_graph() {
        let (_dir, path, total) = indexed_graph();
        for handle in ["no_such_symbol", "owner/repo#12", "t.jsonl:1"] {
            let records = load_covering_tests_records_from_jsonl(&path, handle).expect("cold");
            assert_eq!(records.len(), total, "{handle} reads the whole graph");
        }
        std::fs::remove_file(index_path_for(&path)).expect("drop index");
        let records = load_covering_tests_records_from_jsonl(&path, "leaf").expect("cold read");
        assert_eq!(records.len(), total);
    }

    #[test]
    fn miss_task_handle_and_absent_index_read_the_whole_graph() {
        let (_dir, path, total) = indexed_graph();
        for handle in [
            "no_such_symbol",
            "crate::no::such",
            "owner/repo#12",
            "t.jsonl:1",
        ] {
            let records =
                load_transitive_callers_records_from_jsonl(&path, handle).expect("cold read");
            assert_eq!(records.len(), total, "{handle} reads the whole graph");
        }
        std::fs::remove_file(index_path_for(&path)).expect("drop index");
        let records = load_transitive_callers_records_from_jsonl(&path, "leaf").expect("cold read");
        assert_eq!(records.len(), total);
    }
}

#[cfg(test)]
mod pinned_read_tests {
    use super::*;
    use crate::history_delta::DeltaEncoder;
    use serde_json::json;

    /// Three commits of three symbols, and a span that ran `wanted` at the
    /// first one.
    fn history_with_a_span() -> Vec<GraphRecord> {
        let mut encoder = DeltaEncoder::new();
        let mut records = Vec::new();
        for (index, sha) in ["c0", "c1", "c2"].iter().enumerate() {
            let parents: Vec<String> = index
                .checked_sub(1)
                .map(|parent| format!("c{parent}"))
                .into_iter()
                .collect();
            let node = |id: &str, kind: &str, name: &str| {
                serde_json::from_value(json!({
                    "record_type": "node", "id": id, "kind": kind, "schema_version": 1,
                    "name": name, "repo_relative_path": "src/lib.rs",
                    "summary": format!("{name} v{index}"),
                    "temporal": {
                        "git_commit": sha, "git_parent_commits": parents,
                        "valid_time": format!("2026-01-0{}T00:00:00Z", index + 1),
                        "observed_at": format!("2026-01-0{}T00:00:00Z", index + 1),
                    },
                }))
                .expect("the record parses")
            };
            let commit = vec![
                node(&format!("commit:{sha}"), "Commit", sha),
                node("sym:wanted", "Symbol", "wanted"),
                node("sym:other", "Symbol", "other"),
                node("sym:third", "Symbol", "third"),
            ];
            records.extend(encoder.encode_commit(sha, commit));
        }
        records.push(
            serde_json::from_value(json!({
                "record_type": "node", "id": "span:v1:s", "kind": "SpanSignature",
                "schema_version": crate::ir::LOG_SCHEMA_VERSION, "summary": "s",
                "log": {
                    "log_kind": "span_signature", "repository_id": "repo", "service": "app",
                    "revision": "c0", "name": "s", "code": { "function": "app::wanted" },
                },
            }))
            .expect("the span parses"),
        );
        records
    }

    /// The read of the builds that spans name keeps only what a span can
    /// resolve to, whichever way it reads the graph.
    #[test]
    fn a_pinned_read_builds_only_what_the_spans_name() {
        let records = history_with_a_span();
        let pins = SpanPins::of(&records).expect("the span names an old build");
        let temp = tempfile::tempdir().expect("temp dir");
        let graph = temp.path().join("graph.jsonl");
        let lines: Vec<String> = records
            .iter()
            .map(|record| serde_json::to_string(record).expect("serialize"))
            .collect();
        fs::write(&graph, lines.join("\n")).expect("graph writes");
        let read = HistoryRead {
            view: pins.view(),
            names_commits: false,
            budget: 0,
            window: None,
            over_budget_advice: "",
            pins: Some(pins.clone()),
        };
        let streamed = load_view_from_jsonl(&graph, &read).expect("the graph reads");
        assert_eq!(streamed.len(), 1, "{streamed:?}");
        assert_eq!(streamed[0].id(), "sym:wanted");
        assert_eq!(
            serde_json::to_value(&streamed[0]).expect("serialize")["summary"],
            "wanted v0"
        );
        assert_eq!(pins.versions(records), streamed);
    }
}
