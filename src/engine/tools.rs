//! Answers the questions of agents about code.
//!
//! ADR `the-database-is-the-engine`, step 3. Each tool runs a few fixed
//! queries, follows links from the nodes that they find, and formats rows. No
//! tool loads a label to filter it here. [`questions::all`] lists the queries,
//! and a test checks the plan of each one.
//!
//! The answers have the shape that `docs/schema/mcp.md` freezes. What is new
//! in them is in `docs/schema/tools.md`.

mod at;
mod context;
mod error;
mod evidence;
mod explore;
pub(in crate::engine) mod gone;
mod handle;
mod known;
mod places;
mod query;
pub mod questions;
mod radius;
mod range;
mod record;
mod records;
mod reports;
mod row;
mod search;
mod spans;
mod store;
pub(in crate::engine) mod vectors;
pub(in crate::engine) mod view;

pub use crate::evidence_answers::HotPathsArgs;
pub use crate::explore::BrowseQuery;
pub use at::{AtQuestion, Sightings, symbol_at};
pub use context::symbol_context;
pub use error::ToolError;
pub use explore::{browse_nodes, node_neighbors};
pub use query::{Asked, Cursors};
pub use radius::{RadiusQuestion, blast_radius};
pub use range::{RangeQuestion, range_radius};
pub use record::{
    Author, Decision, Evidence, Failure, Observation, record_decision, record_failure,
    record_observation,
};
pub use reports::{failure_history, task_evidence};
pub(in crate::engine) use row::time;
pub use search::CodeVectors;
pub use spans::hot_paths;
pub use store::{inspect_store, stamp_freshness, store_freshness};
pub use vectors::{Followed, Generation, Meant, Reach, VectorError, drifted, generation, meant};
