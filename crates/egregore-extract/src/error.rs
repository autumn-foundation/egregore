//! What can go wrong.

use aletheia_egregore::error::CodegraphError;
use egregore_store::StoreError;
use egregore_store::pack::PackError;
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
    /// A parser says something that the store has no place for.
    #[error("{path}: no place in the store for {what}")]
    NoPlace {
        /// The file.
        path: String,
        /// What it is.
        what: String,
    },
}
