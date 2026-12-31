//! What can go wrong.

use std::path::PathBuf;

use thiserror::Error;

use crate::engine::store::batch::{EdgeRef, NodeRef};

/// An error of the store.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StoreError {
    /// The database refused.
    #[error("the database refused: {0}")]
    Database(#[from] aletheiadb::Error),
    /// The store is encrypted, and its key or its marker does not fit.
    #[error(transparent)]
    Encryption(#[from] crate::encrypted_store::EncryptedStoreError),
    /// A file of the store cannot be read or written.
    #[error("cannot use {path}: {source}")]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The reason.
        source: std::io::Error,
    },
    /// The directory holds something else, such as a store of the old layout.
    #[error("{0} is not empty and holds no store of this layout; give a new directory")]
    NotAStore(PathBuf),
    /// Another version of Egregore made this store.
    #[error("the store in {path} has layout {found:?}; this version reads {expected:?}")]
    Layout {
        /// The directory.
        path: PathBuf,
        /// The layout that the directory names.
        found: String,
        /// The layout that this version reads.
        expected: &'static str,
    },
    /// The key is empty.
    #[error("a {0} needs a key")]
    EmptyKey(&'static str),
    /// The schema does not have this property.
    #[error("{label} has no property {property:?}")]
    UnknownProperty {
        /// The label.
        label: &'static str,
        /// The property.
        property: &'static str,
    },
    /// The property has another type.
    #[error("{label}.{property} has another type")]
    WrongType {
        /// The label.
        label: &'static str,
        /// The property.
        property: &'static str,
    },
    /// Each write of this label needs the property.
    #[error("{node} needs {property:?}")]
    MissingProperty {
        /// The node.
        node: NodeRef,
        /// The property.
        property: &'static str,
    },
    /// The property never changes. Another value needs another key.
    #[error("{node} cannot change {property:?}")]
    FixedProperty {
        /// The node.
        node: NodeRef,
        /// The property.
        property: &'static str,
    },
    /// The schema has no such edge.
    #[error("{0} does not fit the schema")]
    WrongEnds(EdgeRef),
    /// One batch says what one node must be, once.
    #[error("the batch writes {0} twice")]
    NodeTwice(NodeRef),
    /// One batch says what one edge must be, once.
    #[error("the batch writes {0} twice")]
    EdgeTwice(EdgeRef),
    /// An end of the edge is not there, or is deleted.
    #[error("{edge} needs {missing}, which is not there")]
    MissingEnd {
        /// The edge.
        edge: EdgeRef,
        /// The end.
        missing: NodeRef,
    },
    /// One transaction cannot hold the batch. Split it: batches with the same
    /// time make the same store.
    #[error("the batch needs {writes} writes; one transaction holds {most}")]
    TooLarge {
        /// What the batch needs.
        writes: usize,
        /// What a transaction holds.
        most: usize,
    },
    /// A query of the program does not return what its caller reads.
    #[error("the query returns something else: {0}")]
    WrongAnswer(&'static str),
    /// A question would write. It has this clause.
    #[error("the question must only read, but it has the clause {0}")]
    Writes(&'static str),
    /// A question asks for something that its rows do not have.
    #[error("{0}")]
    Question(String),
    /// The store breaks its own rules. Something else wrote to it.
    #[error("the store is damaged at {place}: {reason}")]
    Damaged {
        /// Where.
        place: String,
        /// What is wrong.
        reason: &'static str,
    },
}
