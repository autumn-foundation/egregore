//! What can go wrong.

use crate::engine::store::StoreError;
use crate::engine::store::pack::PackError;
use crate::error::CodegraphError;
use thiserror::Error;

/// An error of the extractor.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ExtractError {
    /// The code cannot be read.
    #[error(transparent)]
    Code(#[from] CodegraphError),
    /// The store refused.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Git refused, or a file from it cannot be kept.
    #[error("git: {what}: {reason}")]
    Git {
        /// The command or the file.
        what: String,
        /// The reason.
        reason: String,
    },
    /// The places in a file cannot be packed.
    #[error("{path}: {source}")]
    Pack {
        /// The file.
        path: String,
        /// The reason.
        source: PackError,
    },
    /// The commits that a merge brought in cannot be packed.
    #[error("the commits of a merge: {0}")]
    Merged(PackError),
    /// A report has no time.
    #[error("record {0} has no time")]
    NoTime(String),
    /// An hour of spans comes without the kind of span.
    #[error("record {0} does not come with its kind of span")]
    NoSpan(String),
    /// A report is about something that the store does not have.
    #[error("{} is about {}, which the store does not have", .0.from, .0.to)]
    Dangling(crate::engine::extract::Unlinked),
    /// A parser says something that the store has no place for.
    #[error("{path}: no place in the store for {what}")]
    NoPlace {
        /// The file.
        path: String,
        /// What it is.
        what: String,
    },
}
