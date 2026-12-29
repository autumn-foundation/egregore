//! Decoding only the fields of a graph line that a [`ChainStub`] keeps
//! (ADR 0015, issue #652).
//!
//! A streamed history read looks at every stored line to plan the view, then
//! keeps a small part of them. Decoding a whole [`GraphRecord`] per line to
//! keep eight fields was more than half of the cost of an answer, so the
//! planning pass reads the line's syntax, these fields and its schema
//! version. The other fields are typed only when the plan keeps the line.
//!
//! [`stub_from_line`] never reports an error. A line it cannot vouch for is
//! left to the full decoding, which owns every message and every rare shape.

use std::borrow::Cow;

use serde::{
    Deserialize, Deserializer,
    de::{Error as _, MapAccess, Visitor, value::MapAccessDeserializer},
};

use super::{
    ChainStub, HistoryDeltaPayload, RecordKind, SharedShas, TemporalMetadata, edge_label_kept,
    is_replay_edge_label, is_replay_owned_node,
};
use crate::{
    ir::{
        EdgeLabel, FirstKeyIsTag, GraphRecordTag, NodeKind, SnapshotHead,
        refuse_duplicate_record_type,
    },
    schema_version::{edge_domain, is_accepted_version, node_domain, tombstone_domain},
};

/// A JSON string borrowed from the line unless it holds an escape.
///
/// The newtype is what lets `Option` and `Vec` fields borrow: serde borrows
/// a `Cow` only where the field itself is one.
#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

/// [`TemporalMetadata`], borrowed.
#[derive(Deserialize)]
struct TemporalLine<'a> {
    #[serde(borrow)]
    git_commit: Text<'a>,
    #[serde(borrow)]
    git_parent_commits: Vec<Text<'a>>,
    #[serde(borrow)]
    valid_time: Text<'a>,
    #[serde(borrow)]
    author_time: Option<Text<'a>>,
    #[serde(borrow)]
    observed_at: Text<'a>,
    #[serde(borrow)]
    valid_time_source: Option<Text<'a>>,
}

impl From<TemporalLine<'_>> for TemporalMetadata {
    fn from(line: TemporalLine<'_>) -> Self {
        let owned = |text: Text<'_>| text.0.into_owned();
        Self {
            git_commit: owned(line.git_commit),
            git_parent_commits: line.git_parent_commits.into_iter().map(owned).collect(),
            valid_time: owned(line.valid_time),
            author_time: line.author_time.map(owned),
            observed_at: owned(line.observed_at),
            valid_time_source: line.valid_time_source.map(owned),
        }
    }
}

/// The planning field of a `source_snapshot`.
#[derive(Deserialize)]
struct SnapshotLine {
    head: SnapshotHead,
}

#[derive(Deserialize)]
struct NodeLine<'a> {
    #[serde(borrow)]
    id: Text<'a>,
    kind: NodeKind,
    schema_version: u32,
    #[serde(borrow)]
    domain: Option<Text<'a>>,
    #[serde(borrow)]
    temporal: Option<TemporalLine<'a>>,
    history_delta: Option<Box<HistoryDeltaPayload>>,
    source_snapshot: Option<SnapshotLine>,
    #[serde(
        default,
        rename = "record_type",
        deserialize_with = "refuse_duplicate_record_type"
    )]
    _duplicate_record_type: (),
}

#[derive(Deserialize)]
struct EdgeLine<'a> {
    #[serde(borrow)]
    id: Text<'a>,
    label: EdgeLabel,
    schema_version: u32,
    #[serde(borrow)]
    source: Text<'a>,
    #[serde(borrow)]
    target: Text<'a>,
    #[serde(borrow)]
    temporal: Option<TemporalLine<'a>>,
    #[serde(
        default,
        rename = "record_type",
        deserialize_with = "refuse_duplicate_record_type"
    )]
    _duplicate_record_type: (),
}

#[derive(Deserialize)]
struct TombstoneLine<'a> {
    #[serde(borrow)]
    id: Text<'a>,
    schema_version: u32,
    #[serde(borrow)]
    deleted_id: Text<'a>,
    #[serde(
        default,
        rename = "record_type",
        deserialize_with = "refuse_duplicate_record_type"
    )]
    _duplicate_record_type: (),
}

/// The stub fields of one line whose first key is `record_type`, as every
/// writer spells it; any other shape is refused.
enum StubLine<'a> {
    Node(NodeLine<'a>),
    Edge(EdgeLine<'a>),
    Tombstone(TombstoneLine<'a>),
}

impl<'de> Deserialize<'de> for StubLine<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StubLineVisitor;

        impl<'de> Visitor<'de> for StubLineVisitor {
            type Value = StubLine<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a graph record whose first key is record_type")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                if map.next_key::<FirstKeyIsTag>()?.is_none_or(|key| !key.0) {
                    return Err(A::Error::custom("record_type is not the first key"));
                }
                let tag: GraphRecordTag = map.next_value()?;
                let rest = MapAccessDeserializer::new(map);
                match tag {
                    GraphRecordTag::Node => NodeLine::deserialize(rest).map(StubLine::Node),
                    GraphRecordTag::Edge => EdgeLine::deserialize(rest).map(StubLine::Edge),
                    GraphRecordTag::Tombstone => {
                        TombstoneLine::deserialize(rest).map(StubLine::Tombstone)
                    }
                }
            }
        }

        deserializer.deserialize_map(StubLineVisitor)
    }
}

/// The stub of the record on `line`, equal to the stub of the decoded record.
///
/// `None` when the line is malformed, lacks or mistypes a stub field, has a
/// schema version this binary does not read, or does not start with its
/// `record_type`: decode it whole, for the record or the error.
pub(super) fn stub_from_line(line: &str, shas: &mut SharedShas) -> Option<ChainStub> {
    match serde_json::from_str::<StubLine<'_>>(line).ok()? {
        StubLine::Node(node) => {
            let domain = node.domain.as_ref().map(|domain| &*domain.0);
            if !is_accepted_version(
                node_domain(&node.id.0, node.kind.as_str(), domain),
                node.schema_version,
            ) {
                return None;
            }
            let commit = node
                .temporal
                .as_ref()
                .map(|temporal| shas.share(&temporal.git_commit.0));
            let head = node
                .source_snapshot
                .and_then(|snapshot| match snapshot.head {
                    SnapshotHead::Commit { sha } => Some(shas.share(&sha)),
                    SnapshotHead::NoGit | SnapshotHead::UnbornHead => None,
                });
            Some(ChainStub {
                commit_node: node.kind == NodeKind::Commit,
                replay_owned: is_replay_owned_node(node.kind, domain),
                kind: RecordKind::Node(node.kind),
                kept_when_retired: true,
                commit,
                head,
                contains: None,
                marker: node
                    .history_delta
                    .zip(node.temporal)
                    .map(|(delta, temporal)| Box::new((*delta, temporal.into()))),
                id: node.id.0.into(),
            })
        }
        StubLine::Edge(edge) => {
            if !is_accepted_version(
                edge_domain(&edge.id.0, edge.label.as_str()),
                edge.schema_version,
            ) {
                return None;
            }
            Some(ChainStub {
                commit_node: false,
                replay_owned: is_replay_edge_label(edge.label),
                kind: RecordKind::Edge(edge.label),
                kept_when_retired: edge_label_kept(edge.label),
                commit: edge
                    .temporal
                    .map(|temporal| shas.share(&temporal.git_commit.0)),
                head: None,
                contains: (edge.label == EdgeLabel::Contains)
                    .then(|| Box::new((edge.source.0.into(), edge.target.0.into()))),
                marker: None,
                id: edge.id.0.into(),
            })
        }
        StubLine::Tombstone(tombstone) => {
            if !is_accepted_version(
                tombstone_domain(&tombstone.id.0, &tombstone.deleted_id.0),
                tombstone.schema_version,
            ) {
                return None;
            }
            Some(ChainStub {
                commit_node: false,
                replay_owned: false,
                kind: RecordKind::Tombstone,
                kept_when_retired: true,
                commit: None,
                head: None,
                contains: None,
                marker: None,
                id: tombstone.id.0.into(),
            })
        }
    }
}
