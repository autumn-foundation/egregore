use crate::engine::extract::ExtractError;
use crate::engine::store::{StoreError, pack::PackError};
use thiserror::Error;

/// Why a tool has no answer. A question that has no answer in the store is not
/// an error: the answer says so.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ToolError {
    /// The store cannot be read.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// What an agent says cannot be written.
    #[error(transparent)]
    Write(#[from] ExtractError),
    /// Packed data in the store cannot be read.
    #[error(transparent)]
    Pack(#[from] PackError),
    /// The store has code from before it kept the record ID of a repository.
    #[error("the code of {0} came from an older eg: send its code again")]
    Unnamed(String),
    /// The store has a commit from before it kept what a merge brought in.
    #[error(
        "an older eg wrote commit {0} without the commits that its merge brought in: \
         start an empty store and send the code again"
    )]
    NoMerged(String),
    /// A question about the code of a commit that has none in the store.
    #[error(
        "a merge brought commit {0} in, and the store has the code of the merge only: \
         name a commit of the main line"
    )]
    NoCode(String),
}
