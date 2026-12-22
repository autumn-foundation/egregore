//! Span signatures take the frame ladder (ADR `spans-in-the-index`).
//!
//! The code location of a `SpanSignature` is one frame at `frame_index` 0.
//! It takes the same ladder as a backtrace frame, inside the repository that
//! the span names. A span with a `revision` that the store holds resolves at
//! that commit, so a span of an older release still finds the symbol it ran.
//! Any other span resolves HEAD-anchored and says so. A span of a repository
//! that the store does not hold is `unresolved`, never guessed.
//!
//! A binding proves only that the span names the symbol. It is never proof
//! that the symbol is slow or at fault.

use std::collections::{BTreeMap, BTreeSet};

use super::{FrameOutcome, NameView, ViewInputs, classify_frame, name_view};
use crate::ir::{GraphRecord, LogPayload, NodeKind, SourceSpan, SpanCode, StackFrame};
use crate::query::RepositoryIndex;
use crate::query::liveness::Liveness;

/// How the view of one span signature was chosen.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanBasis {
    /// The ladder ran at the revision of the span.
    Pinned,
    /// The span names no revision, or one the store does not hold. The
    /// ladder ran HEAD-anchored.
    RevisionUnpinned,
    /// The span names no repository that the store holds.
    RepositoryAbsent,
}

impl SpanBasis {
    /// The stable wire name of the basis.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::RevisionUnpinned => "revision_unpinned",
            Self::RepositoryAbsent => "repository_absent",
        }
    }
}

/// One code target that a span resolves to.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SpanTarget {
    /// The `Symbol` or `File` record ID.
    pub target_id: String,
    /// The repo-relative path of the target, when known.
    pub path: Option<String>,
    /// The source span of the target, when known.
    pub span: Option<SourceSpan>,
    /// The commit of the target snapshot, when it is history-backed.
    pub commit: Option<String>,
}

/// The ladder outcome of one span signature.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum SpanOutcome {
    /// The span carries no code location. Nothing to resolve.
    NoLocation,
    /// The location is in the standard library or a dependency.
    External,
    /// One symbol encloses the location, or one symbol has the name.
    Resolved(SpanTarget),
    /// The file exists, but no symbol encloses the line.
    PathOnly(SpanTarget),
    /// Two or more symbols have the name. Every candidate is listed.
    Ambiguous(Vec<SpanTarget>),
    /// The view holds no such path or name, or no such repository.
    Unresolved,
}

/// The resolution of one live span signature.
#[derive(Debug, Clone)]
pub struct SpanResolution<'a> {
    /// The `SpanSignature` node.
    pub signature: &'a GraphRecord,
    /// The repository the span names. Empty when it names none.
    pub repository_id: &'a str,
    /// How the view was chosen.
    pub basis: SpanBasis,
    /// The commit of the view, for a pinned basis.
    pub at_commit: Option<&'a str>,
    /// The frame that the code location makes, at index 0.
    pub frame: Option<StackFrame>,
    /// The ladder outcome.
    pub outcome: SpanOutcome,
}

/// The frame that a span code location makes.
#[must_use]
pub fn span_frame(code: &SpanCode) -> StackFrame {
    match code {
        SpanCode::Line { path, line } => StackFrame {
            frame_index: 0,
            module_path: None,
            file_path: Some(path.clone()),
            line: Some(*line),
        },
        SpanCode::Function { function } => StackFrame {
            frame_index: 0,
            module_path: Some(function.clone()),
            file_path: None,
            line: None,
        },
    }
}

/// Resolves every live `SpanSignature` in `records`, ordered by record ID.
#[must_use]
pub fn resolve_spans(records: &[GraphRecord]) -> Vec<SpanResolution<'_>> {
    // Most stores hold no span yet. Skip the views they would not read.
    if !records.iter().any(|record| {
        matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::SpanSignature,
                ..
            }
        )
    }) {
        return Vec::new();
    }
    let index = RepositoryIndex::build(records);
    let inputs = ViewInputs::new(records, &index);

    // The latest live write of each span signature. Latest-write-wins, so a
    // signature written again after its tombstone is live again, as the
    // embedded read answers.
    let liveness = Liveness::new(records);
    let mut signatures: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
    for (position, record) in records.iter().enumerate() {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::SpanSignature,
            ..
        } = record
            && !liveness.deleted(id)
            && liveness.is_latest_node_version(id, position)
        {
            signatures.insert(id.as_str(), record);
        }
    }

    // The commits that each repository holds, so a revision pins only a view
    // that the store can answer.
    let mut held: BTreeSet<(&str, &str)> = BTreeSet::new();
    for record in records {
        if let GraphRecord::Node {
            id,
            temporal: Some(temporal),
            ..
        } = record
            && let Some(owner) = index.owner_of(id)
        {
            held.insert((owner, temporal.git_commit.as_str()));
        }
    }

    let mut views: BTreeMap<Option<&str>, NameView<'_>> = BTreeMap::new();
    let mut out = Vec::new();
    for signature in signatures.into_values() {
        let Some(LogPayload::SpanSignature(payload)) = signature.log_payload() else {
            continue;
        };
        let repository_id = payload.repository_id.as_str();
        let frame = payload.code.as_ref().map(span_frame);
        let present = !repository_id.is_empty() && index.display_of(repository_id).is_some();
        let at_commit = payload
            .revision
            .as_deref()
            .filter(|revision| present && held.contains(&(repository_id, *revision)));
        let basis = if !present {
            SpanBasis::RepositoryAbsent
        } else if at_commit.is_some() {
            SpanBasis::Pinned
        } else {
            SpanBasis::RevisionUnpinned
        };
        let outcome = match &frame {
            None => SpanOutcome::NoLocation,
            Some(_) if !present => SpanOutcome::Unresolved,
            Some(frame) => {
                let view = views
                    .entry(at_commit)
                    .or_insert_with(|| name_view(records, &index, &inputs, at_commit));
                outcome_of(classify_frame(
                    records,
                    &index,
                    view,
                    frame,
                    at_commit,
                    Some(repository_id),
                ))
            }
        };
        out.push(SpanResolution {
            signature,
            repository_id,
            basis,
            at_commit,
            frame,
            outcome,
        });
    }
    out
}

fn outcome_of(outcome: FrameOutcome) -> SpanOutcome {
    match outcome {
        FrameOutcome::External => SpanOutcome::External,
        FrameOutcome::Resolved {
            target,
            path,
            span,
            commit,
        } => SpanOutcome::Resolved(SpanTarget {
            target_id: target,
            path,
            span,
            commit,
        }),
        FrameOutcome::PathOnly {
            target,
            path,
            commit,
        } => SpanOutcome::PathOnly(SpanTarget {
            target_id: target,
            path,
            span: None,
            commit,
        }),
        FrameOutcome::Ambiguous(candidates) => SpanOutcome::Ambiguous(
            candidates
                .into_iter()
                .map(|(target_id, path, span, commit)| SpanTarget {
                    target_id,
                    path,
                    span,
                    commit,
                })
                .collect(),
        ),
        FrameOutcome::Unresolved => SpanOutcome::Unresolved,
    }
}

#[cfg(test)]
mod tests;
