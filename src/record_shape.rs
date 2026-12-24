//! What a whole-store pass reads of a record.
//!
//! Liveness, repository ownership, freshness and the explorer each walk every
//! record of a store and read a few fields of it. A [`GraphRecord`] is as wide
//! as its widest node, so a reader that keeps one per record pays for fields
//! that those passes never touch. They take a [`RecordShape`] instead: a
//! `GraphRecord` has one, and so does a smaller copy of it
//! ([`SlimRecords`](crate::slim_records::SlimRecords)). One rule then answers
//! for both.

use crate::ir::{
    EdgeLabel, GraphRecord, NodeKind, RepositoryIdentityPayload, SourceSnapshotPayload,
};
use crate::schema_version::node_domain;

/// A record that a whole-store pass can read.
pub trait RecordShape {
    /// The fields of this record that those passes read.
    fn shape(&self) -> Shape<'_>;
}

/// The fields of one record.
#[derive(Debug, Clone, Copy)]
pub enum Shape<'a> {
    /// A node.
    Node(NodeShape<'a>),
    /// An edge.
    Edge(EdgeShape<'a>),
    /// A tombstone.
    Tombstone {
        /// The id that the tombstone deletes.
        deleted_id: &'a str,
    },
}

/// The fields of one node.
#[derive(Debug, Clone, Copy)]
pub struct NodeShape<'a> {
    /// Stable record ID.
    pub id: &'a str,
    /// Node kind.
    pub kind: NodeKind,
    /// The `domain` field of the record, as stored. See [`Self::domain`].
    pub stored_domain: Option<&'a str>,
    /// Repository-relative path.
    pub path: Option<&'a str>,
    /// Human-readable name.
    pub name: Option<&'a str>,
    /// Title of an agent or project record.
    pub title: Option<&'a str>,
    /// Language-specific symbol category.
    pub symbol_kind: Option<&'a str>,
    /// Human-readable summary. A slim record may cut it past
    /// [`ROW_SUMMARY_MAX_CHARS`](crate::explore::ROW_SUMMARY_MAX_CHARS).
    pub summary: &'a str,
    /// The first and last line of the span, one-based.
    pub lines: Option<(usize, usize)>,
    /// Whether the record is a version of a history.
    pub temporal: bool,
    /// The identity of a `Repository` node.
    pub repository_identity: Option<&'a RepositoryIdentityPayload>,
    /// The source snapshot of a `Repository` node.
    pub source_snapshot: Option<&'a SourceSnapshotPayload>,
    /// When a `Repository` node was ingested.
    pub ingested_at: Option<&'a str>,
    /// The target and the prior record of a `SemanticDrift` node.
    pub drift: Option<(&'a str, &'a str)>,
    /// The repository that a log-domain node names.
    pub log_repository: Option<&'a str>,
}

impl<'a> NodeShape<'a> {
    /// The version domain of the node.
    #[must_use]
    pub fn domain(&self) -> &'a str {
        node_domain(self.id, self.kind.as_str(), self.stored_domain)
    }
}

/// The fields of one edge.
#[derive(Debug, Clone, Copy)]
pub struct EdgeShape<'a> {
    /// Stable record ID.
    pub id: &'a str,
    /// Edge label.
    pub label: EdgeLabel,
    /// Source record ID.
    pub source: &'a str,
    /// Target record ID.
    pub target: &'a str,
    /// Whether the record is a version of a history.
    pub temporal: bool,
}

impl RecordShape for GraphRecord {
    #[inline]
    fn shape(&self) -> Shape<'_> {
        match self {
            Self::Node {
                id,
                kind,
                domain,
                repo_relative_path,
                name,
                title,
                symbol_kind,
                summary,
                span,
                temporal,
                repository_identity,
                source_snapshot,
                ingested_at,
                semantic_drift,
                log,
                ..
            } => Shape::Node(NodeShape {
                id,
                kind: *kind,
                stored_domain: domain.as_deref(),
                path: repo_relative_path.as_deref(),
                name: name.as_deref(),
                title: title.as_deref(),
                symbol_kind: symbol_kind.as_deref(),
                summary,
                lines: span.as_ref().map(|span| (span.start_line, span.end_line)),
                temporal: temporal.is_some(),
                repository_identity: repository_identity.as_deref(),
                source_snapshot: source_snapshot.as_deref(),
                ingested_at: ingested_at.as_deref(),
                drift: semantic_drift.as_deref().map(|drift| {
                    (
                        drift.target_record_id.as_str(),
                        drift.prior_record_id.as_str(),
                    )
                }),
                log_repository: log.as_deref().map(crate::ir::LogPayload::repository_id),
            }),
            Self::Edge {
                id,
                label,
                source,
                target,
                temporal,
                ..
            } => Shape::Edge(EdgeShape {
                id,
                label: *label,
                source,
                target,
                temporal: temporal.is_some(),
            }),
            Self::Tombstone { deleted_id, .. } => Shape::Tombstone { deleted_id },
        }
    }
}
