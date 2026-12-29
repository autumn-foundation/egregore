//! `hot_paths`: which calls are slow, fail or run often.
//!
//! The index on the hour finds the spans of a window, and the index on the
//! revision those of a release. The place of a span then finds its code, as it
//! was at the revision when the store has that commit. The rules of
//! `eg query hot-paths` add the hours up and sort.

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::store::pack::unpack_spans;
use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, NodeRef, Store, ValidTime, Value as Stored};
use crate::evidence_answers::{HotPathsArgs, hot_paths_answer, hot_paths_options};
use crate::ir::{
    GraphRecord, LogPayload, NodeKind, SpanBucketPayload, SpanCode, SpanSignaturePayload,
};
use crate::log_resolve::{
    SpanBasis, SpanOutcome, SpanResolution, is_external, simple_name, span_frame,
};
use crate::query::{HotPathsOptions, SpanBuckets, hot_paths_of};
use serde_json::Value;

use crate::engine::tools::error::ToolError;
use crate::engine::tools::view::{View, id_of, repo_name};
use crate::engine::tools::{at, handle, questions, row};

use crate::engine::tools::places::Places;

/// Microseconds of an hour.
pub const HOUR: i64 = 3_600_000_000;

/// Answers `hot_paths`.
///
/// # Errors
///
/// When the store cannot be read.
pub fn hot_paths(store: &Store, asked: &HotPathsArgs) -> Result<Value, ToolError> {
    let mut options = match hot_paths_options(asked) {
        Ok(options) => options,
        Err(answer) => return Ok(answer),
    };
    let view = View::new(store)?;
    let scope = match handle::scope(&view, asked.repo.as_deref()) {
        Ok(scope) => scope,
        Err(answer) => return Ok(answer),
    };
    if let Err(error) = options.check() {
        return Ok(hot_paths_answer(Err(error)));
    }
    let scope_id = scope.map(id_of);
    options.repo_scope = scope_id.as_deref();

    let spans = Spans::read(&view, scope, &options)?;
    let places = Places::new(&view);
    let mut resolved = Vec::new();
    for span in &spans.signatures {
        resolved.push(resolve(&places, span)?);
    }
    let buckets = SpanBuckets::build(&spans.hours);
    Ok(hot_paths_answer(hot_paths_of(&buckets, resolved, &options)))
}

/// What a question about spans reads.
#[derive(Default)]
struct Spans {
    /// By their ID.
    signatures: Vec<Signature>,
    hours: Vec<GraphRecord>,
}

pub struct Signature {
    pub entry: Entry,
    pub payload: SpanSignaturePayload,
    /// The same, as the rules take it.
    pub record: GraphRecord,
}

impl Spans {
    fn read(
        view: &View<'_>,
        scope: Option<&Entry>,
        options: &HotPathsOptions<'_>,
    ) -> Result<Self, ToolError> {
        let store = view.store;
        let from = |time: i64| [("from", Stored::from(time))];
        let Some(last) = questions::LAST_SPAN_HOUR.ask(store, &from(0))?.pop() else {
            return Ok(Self::default());
        };
        let end = last.stored.integer("time").unwrap_or_default();
        let mut hours = Vec::new();
        if let Some(range) = options.range {
            for revision in BTreeSet::from(<[&str; 2]>::from(range)) {
                let with = [("revision", Stored::from(revision))];
                hours.extend(questions::SPAN_HOURS_OF.ask(store, &with)?);
            }
        } else {
            let window = i64::from(options.hours.saturating_sub(1)) * HOUR;
            hours = questions::SPAN_HOURS_FROM.ask(store, &from(end - window))?;
        }
        let mut found = Self::of(view, &hours, scope, options)?;
        if found.signatures.is_empty()
            && let Some(span) = older(view, scope, options)?
        {
            // A scope with old spans has an answer with no rows, and a scope
            // with none has the error that says so. A kind of span is true
            // from an hour that had it.
            let since = span.since.micros();
            let with = [("time", Stored::from(since - since.rem_euclid(HOUR)))];
            let hours = questions::SPAN_HOURS_AT.ask(store, &with)?;
            found = Self::of(view, &hours, scope, options)?;
        }
        // The last hour ends the window, also when it is of another scope.
        found.hours.extend(buckets(&last, |_| true)?);
        Ok(found)
    }

    /// The kinds of span that `hours` have, with their hours.
    fn of(
        view: &View<'_>,
        hours: &[Entry],
        scope: Option<&Entry>,
        options: &HotPathsOptions<'_>,
    ) -> Result<Self, ToolError> {
        let mut found = Vec::new();
        for hour in hours {
            if scope.is_none_or(|repo| hour.stored.text("repo") == Some(repo.key())) {
                found.extend(buckets(hour, |_| true)?);
            }
        }
        let ids: BTreeSet<&str> = found.iter().filter_map(signature_id).collect();
        let mut signatures = BTreeMap::new();
        for id in ids {
            let key = id.rsplit(':').next().unwrap_or(id);
            let span = NodeRef::new(NodeLabel::SpanSignature, key);
            let span = view.store.entry(&span)?;
            if let Some(span) = span.filter(|span| within(span, scope, options)) {
                signatures.insert(id.to_owned(), Signature::of(span));
            }
        }
        found.retain(|hour| signature_id(hour).is_some_and(|id| signatures.contains_key(id)));
        Ok(Self {
            signatures: signatures.into_values().collect(),
            hours: found,
        })
    }
}

fn signature_id(hour: &GraphRecord) -> Option<&str> {
    match hour.log_payload() {
        Some(LogPayload::SpanBucket(hour)) => Some(&hour.signature_id),
        _ => None,
    }
}

/// Whether a kind of span is live and in the scope. A deleted one keeps its
/// hours, which hold other kinds too.
fn within(span: &Entry, scope: Option<&Entry>, options: &HotPathsOptions<'_>) -> bool {
    let file = span.stored.text("file");
    span.live
        && scope.is_none_or(|repo| span.stored.text("repo") == Some(repo.key()))
        && options
            .under
            .is_none_or(|under| file.is_some_and(|file| file.starts_with(under)))
}

/// Any span of the scope, when none is in the window.
fn older(
    view: &View<'_>,
    scope: Option<&Entry>,
    options: &HotPathsOptions<'_>,
) -> Result<Option<Entry>, ToolError> {
    let asked = |span: &Entry| within(span, scope, options);
    if let Some(repo) = scope {
        let with = [("repo", Stored::from(repo.key()))];
        let found = questions::SPANS_OF.ask(view.store, &with)?;
        return Ok(found.into_iter().find(asked));
    }
    // Spans can come before the code of their repository, so the
    // repositories of the store do not lead to all of them. The keys do.
    let mut after = String::new();
    loop {
        let with = [("after", Stored::from(after.as_str()))];
        let found = questions::page(NodeLabel::SpanSignature).ask(view.store, &with)?;
        let Some(last) = found.last() else {
            return Ok(None);
        };
        last.key().clone_into(&mut after);
        if let Some(span) = found.into_iter().find(asked) {
            return Ok(Some(span));
        }
    }
}

fn number(entry: &Entry, name: &str) -> u64 {
    let number = entry.stored.integer(name).unwrap_or_default();
    u64::try_from(number).unwrap_or_default()
}

fn repo_id(span: &Entry) -> String {
    match span.stored.text("repo").unwrap_or_default() {
        "" => String::new(),
        key => format!("{}:{key}", NodeLabel::Repo.name()),
    }
}

impl Signature {
    pub fn of(entry: Entry) -> Self {
        let said = |name: &str| entry.stored.text(name).map(row::clean);
        let code = said("file").map_or_else(
            || said("module").map(|function| SpanCode::Function { function }),
            |path| {
                let line = u32::try_from(number(&entry, "line")).unwrap_or(u32::MAX);
                Some(SpanCode::Line { path, line })
            },
        );
        let payload = SpanSignaturePayload {
            repository_id: repo_id(&entry),
            service: said("service").unwrap_or_default(),
            revision: said("revision"),
            name: said("name").unwrap_or_default(),
            code,
        };
        let kind = NodeKind::SpanSignature;
        let record = GraphRecord::node(id_of(&entry), kind, None, None, None, String::new())
            .with_log(LogPayload::SpanSignature(payload.clone()));
        Self {
            entry,
            payload,
            record,
        }
    }
}

/// The spans of an hour as the rules take them, for the keys of the kinds that
/// are `wanted`.
///
/// # Errors
///
/// When the packed data is damaged.
pub fn buckets(hour: &Entry, wanted: impl Fn(&str) -> bool) -> Result<Vec<GraphRecord>, ToolError> {
    let time = hour.stored.integer("time").unwrap_or_default();
    let time = row::time(ValidTime::from_micros(time)).unwrap_or_default();
    let spans = unpack_spans(hour.stored.bytes("spans").unwrap_or_default(), wanted)?;
    let rows = spans.into_iter().map(|(key, said)| {
        let payload = SpanBucketPayload {
            repository_id: String::new(),
            signature_id: format!("{}:{key}", NodeLabel::SpanSignature.name()),
            hour: time.clone(),
            count: said.count,
            errors: said.errors,
            error_kinds: said.error_kinds,
            p50_us: said.p50_us,
            p95_us: said.p95_us,
            max_us: said.max_us,
            histogram: said.histogram,
            exemplars: said.exemplars,
            agents: said.agents,
        };
        let id = format!("{}/{key}", id_of(hour));
        let kind = NodeKind::SpanBucket;
        GraphRecord::node(id, kind, None, None, None, String::new())
            .with_log(LogPayload::SpanBucket(payload))
    });
    Ok(rows.collect())
}

/// Finds the code of a span, as [`crate::log_resolve`] does.
pub fn resolve<'r>(
    places: &Places<'_, '_>,
    span: &'r Signature,
) -> Result<SpanResolution<'r>, ToolError> {
    let view = places.view;
    let payload = &span.payload;
    let key = span.entry.stored.text("repo").unwrap_or_default();
    let repo = view.repos().iter().find(|repo| repo.key() == key);
    let commits = match (repo, payload.revision.as_deref()) {
        (Some(_), Some(revision)) => at::commits(view.store, revision)?,
        _ => Vec::new(),
    };
    let moment = commits
        .iter()
        .find(|commit| commit.stored.text("repo") == Some(key))
        .and_then(|commit| commit.stored.integer("time"))
        .map(ValidTime::from_micros);
    let basis = match (repo, moment) {
        (None, _) => SpanBasis::RepositoryAbsent,
        (_, Some(_)) => SpanBasis::Pinned,
        _ => SpanBasis::RevisionUnpinned,
    };
    let frame = payload.code.as_ref().map(span_frame);
    let outcome = match (&payload.code, &frame, repo) {
        (None, ..) | (_, None, _) => SpanOutcome::NoLocation,
        (_, _, None) => SpanOutcome::Unresolved,
        (_, Some(frame), _) if is_external(frame) => SpanOutcome::External,
        (Some(SpanCode::Line { path, line }), _, Some(repo)) => {
            let path = format!("{}/{path}", repo_name(repo));
            places.on_line(repo, &path, u64::from(*line), moment)?
        }
        (Some(SpanCode::Function { .. }), Some(frame), Some(repo)) => {
            places.by_name(Some(repo), simple_name(frame).unwrap_or_default(), moment)?
        }
    };
    Ok(SpanResolution {
        signature: &span.record,
        repository_id: &payload.repository_id,
        basis,
        at_commit: payload.revision.as_deref().filter(|_| moment.is_some()),
        frame,
        outcome,
    })
}
