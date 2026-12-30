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
}
