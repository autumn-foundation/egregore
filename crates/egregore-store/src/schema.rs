//! What the store holds: each label, its properties and its indexes.
//!
//! Each property has a real type, so a query can filter on it. No property
//! holds JSON. [`Batch`](crate::Batch) refuses a property that is not here.
//!
//! The store adds three properties to each node. A caller never sets them:
//!
//! - `key`: the key of the node, unique in its label.
//! - `live`: `false` when the node is deleted.
//! - `since`: the time from which this version is true, in microseconds.

/// The property that holds the key of a node.
pub const KEY: &str = "key";
/// The property that says that a node is not deleted.
pub const LIVE: &str = "live";
/// The property that holds the time of the current version.
pub const SINCE: &str = "since";

/// The label of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeLabel {
    /// A repository.
    Repo,
    /// A path in a repository.
    File,
    /// A symbol, for its whole life.
    Symbol,
    /// One distinct set of symbols that an unresolved call can mean.
    Candidates,
    /// A name that has no definition in the repository.
    Outside,
    /// A commit on the default branch.
    Commit,
    /// One run of the extractor or of a feed, with its tool and version.
    Ingest,
    /// A task that an agent works on.
    Task,
    /// One run of an agent.
    Run,
    /// A decision that an agent or a person made.
    Decision,
    /// Something that failed.
    Failure,
    /// Something that an agent saw.
    Observation,
    /// A post on a message board.
    Post,
    /// One kind of error in the logs.
    ErrorSignature,
    /// One kind of span in the traces.
    SpanSignature,
}

/// The label of an edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeLabel {
    /// A repository holds a file, a file a symbol, a symbol a symbol.
    Contains,
    /// A proven call.
    Calls,
    /// A call that can mean any symbol of one candidate set. It is not
    /// [`EdgeLabel::Calls`], so a walk over calls never crosses a guess.
    MayCall,
    /// A symbol of a candidate set.
    Candidate,
    /// A use of a name with no definition in the repository.
    UsesOutside,
    /// A use that is not a call.
    References,
    /// An import.
    Imports,
    /// A type implements a trait or an interface.
    Implements,
    /// Text names a symbol.
    Mentions,
    /// Code makes a value of a type.
    Constructs,
    /// Code gives a route its handler.
    RegistersRoute,
    /// A commit is the parent of a commit.
    ParentOf,
}

/// The type of a property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// [`Value::Text`](crate::Value::Text).
    Text,
    /// [`Value::Integer`](crate::Value::Integer).
    Integer,
    /// [`Value::Flag`](crate::Value::Flag).
    Flag,
    /// [`Value::Bytes`](crate::Value::Bytes).
    Bytes,
}

/// The index of a property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Index {
    /// None.
    None,
    /// Answers `=`.
    Equal,
    /// Also answers ranges, prefixes and `ORDER BY` with a limit.
    Ordered,
}

/// One property of a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Property {
    /// Its name.
    pub name: &'static str,
    /// Its type.
    pub kind: Kind,
    /// Its index.
    pub index: Index,
    /// Whether each write must give it, always with the same value.
    ///
    /// Property indexes hold the current state only. A question about the past
    /// finds the node by a fixed property, then reads it at the time.
    pub fixed: bool,
}

const fn fixed(name: &'static str, kind: Kind, index: Index) -> Property {
    Property {
        name,
        kind,
        index,
        fixed: true,
    }
}

const fn plain(name: &'static str, kind: Kind) -> Property {
    Property {
        name,
        kind,
        index: Index::None,
        fixed: false,
    }
}

const REPO: &[Property] = &[
    fixed("name", Kind::Text, Index::None),
    plain("head", Kind::Text),
];

const FILE: &[Property] = &[
    fixed("path", Kind::Text, Index::Ordered),
    plain("language", Kind::Text),
    plain("role", Kind::Text),
    plain("content_hash", Kind::Text),
    // The first and last line of each symbol in the file. A commit that moves
    // every symbol adds one version here, and none to the symbols.
    plain("lines", Kind::Bytes),
];

const SYMBOL: &[Property] = &[
    fixed("name", Kind::Text, Index::Ordered),
    fixed("short_name", Kind::Text, Index::Equal),
    fixed("path", Kind::Text, Index::Equal),
    plain("kind", Kind::Text),
    plain("visibility", Kind::Text),
    plain("signature", Kind::Text),
    plain("doc", Kind::Text),
    plain("role", Kind::Text),
    plain("body_hash", Kind::Text),
    Property {
        name: "complexity",
        kind: Kind::Integer,
        index: Index::Ordered,
        fixed: false,
    },
];

const CANDIDATES: &[Property] = &[fixed("name", Kind::Text, Index::Equal)];

const OUTSIDE: &[Property] = &[fixed("name", Kind::Text, Index::Ordered)];

const COMMIT: &[Property] = &[
    fixed("sha", Kind::Text, Index::Ordered),
    fixed("repo", Kind::Text, Index::None),
    fixed("time", Kind::Integer, Index::Ordered),
    plain("author", Kind::Text),
    plain("summary", Kind::Text),
];

const INGEST: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    fixed("tool", Kind::Text, Index::None),
    fixed("version", Kind::Text, Index::None),
    plain("commit", Kind::Text),
];

// Step 4 of the ADR adds the properties that each report needs.
const REPORT: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    plain("author", Kind::Text),
    plain("text", Kind::Text),
];

/// The offsets of the lines where the source uses the target, packed. They
/// count from the first line of the source, so an edge does not change when
/// its source only moves.
const SITES: &[Property] = &[plain("sites", Kind::Bytes)];

impl NodeLabel {
    /// Every label.
    pub const ALL: [Self; 15] = [
        Self::Repo,
        Self::File,
        Self::Symbol,
        Self::Candidates,
        Self::Outside,
        Self::Commit,
        Self::Ingest,
        Self::Task,
        Self::Run,
        Self::Decision,
        Self::Failure,
        Self::Observation,
        Self::Post,
        Self::ErrorSignature,
        Self::SpanSignature,
    ];

    /// The name of the label in a query.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Repo => "Repo",
            Self::File => "File",
            Self::Symbol => "Symbol",
            Self::Candidates => "Candidates",
            Self::Outside => "Outside",
            Self::Commit => "Commit",
            Self::Ingest => "Ingest",
            Self::Task => "Task",
            Self::Run => "Run",
            Self::Decision => "Decision",
            Self::Failure => "Failure",
            Self::Observation => "Observation",
            Self::Post => "Post",
            Self::ErrorSignature => "ErrorSignature",
            Self::SpanSignature => "SpanSignature",
        }
    }

    /// The properties that a caller can set.
    #[must_use]
    pub const fn properties(self) -> &'static [Property] {
        match self {
            Self::Repo => REPO,
            Self::File => FILE,
            Self::Symbol => SYMBOL,
            Self::Candidates => CANDIDATES,
            Self::Outside => OUTSIDE,
            Self::Commit => COMMIT,
            Self::Ingest => INGEST,
            Self::Task
            | Self::Run
            | Self::Decision
            | Self::Failure
            | Self::Observation
            | Self::Post
            | Self::ErrorSignature
            | Self::SpanSignature => REPORT,
        }
    }
}

impl EdgeLabel {
    /// Every label.
    pub const ALL: [Self; 12] = [
        Self::Contains,
        Self::Calls,
        Self::MayCall,
        Self::Candidate,
        Self::UsesOutside,
        Self::References,
        Self::Imports,
        Self::Implements,
        Self::Mentions,
        Self::Constructs,
        Self::RegistersRoute,
        Self::ParentOf,
    ];

    /// The name of the label in a query.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Contains => "CONTAINS",
            Self::Calls => "CALLS",
            Self::MayCall => "MAY_CALL",
            Self::Candidate => "CANDIDATE",
            Self::UsesOutside => "USES_OUTSIDE",
            Self::References => "REFERENCES",
            Self::Imports => "IMPORTS",
            Self::Implements => "IMPLEMENTS",
            Self::Mentions => "MENTIONS",
            Self::Constructs => "CONSTRUCTS",
            Self::RegistersRoute => "REGISTERS_ROUTE",
            Self::ParentOf => "PARENT_OF",
        }
    }

    /// The properties that a caller can set.
    #[must_use]
    pub const fn properties(self) -> &'static [Property] {
        match self {
            Self::Calls
            | Self::MayCall
            | Self::UsesOutside
            | Self::References
            | Self::Imports
            | Self::Mentions
            | Self::Constructs
            | Self::RegistersRoute => SITES,
            Self::Contains | Self::Candidate | Self::Implements | Self::ParentOf => &[],
        }
    }

    /// Whether an edge with this label can go from `source` to `target`.
    #[must_use]
    pub const fn joins(self, source: NodeLabel, target: NodeLabel) -> bool {
        use NodeLabel::{Candidates, Commit, File, Outside, Repo, Symbol};
        match self {
            Self::Contains => matches!((source, target), (Repo, File) | (File | Symbol, Symbol)),
            Self::MayCall => matches!((source, target), (File | Symbol, Candidates)),
            Self::Candidate => matches!((source, target), (Candidates, Symbol)),
            Self::UsesOutside => matches!((source, target), (File | Symbol, Outside)),
            Self::Imports => matches!((source, target), (File | Symbol, File | Symbol)),
            Self::Calls
            | Self::References
            | Self::Implements
            | Self::Mentions
            | Self::Constructs
            | Self::RegistersRoute => matches!((source, target), (File | Symbol, Symbol)),
            Self::ParentOf => matches!((source, target), (Commit, Commit)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn names_are_unique() {
        let nodes: BTreeSet<_> = NodeLabel::ALL.iter().map(|l| l.name()).collect();
        assert_eq!(nodes.len(), NodeLabel::ALL.len());
        let edges: BTreeSet<_> = EdgeLabel::ALL.iter().map(|l| l.name()).collect();
        assert_eq!(edges.len(), EdgeLabel::ALL.len());
    }

    #[test]
    fn no_label_declares_a_property_of_the_store_or_one_name_twice() {
        for label in NodeLabel::ALL {
            let names: BTreeSet<_> = label.properties().iter().map(|p| p.name).collect();
            assert_eq!(names.len(), label.properties().len(), "{label:?}");
            for reserved in [KEY, LIVE, SINCE] {
                assert!(!names.contains(reserved), "{label:?} declares {reserved}");
            }
        }
    }

    #[test]
    fn packed_data_has_no_index() {
        for property in NodeLabel::ALL.iter().flat_map(|l| l.properties()) {
            assert!(
                property.kind != Kind::Bytes || property.index == Index::None,
                "{property:?}"
            );
        }
    }

    #[test]
    fn a_guess_is_never_a_call() {
        assert!(!EdgeLabel::Calls.joins(NodeLabel::Symbol, NodeLabel::Candidates));
        assert!(!EdgeLabel::MayCall.joins(NodeLabel::Symbol, NodeLabel::Symbol));
    }
}
