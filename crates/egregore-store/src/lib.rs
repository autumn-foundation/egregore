//! Egregore's store: a schema that `AletheiaDB` can query, and one way to
//! write to it.
//!
//! ADR `the-database-is-the-engine` gives the reasons. In short:
//!
//! - [`schema`] lists each label, its properties, their types and indexes.
//! - A caller puts what one commit or one report says into a [`Batch`], and
//!   [`Store::apply`] writes it in one transaction.
//! - [`rule`] decides between create, update, delete and no write. Verus
//!   proves it in `formal/verus/src/write_rule.rs`.
//!
//! What a caller can rely on:
//!
//! 1. One key has one node. One source, label and target has one live edge.
//! 2. A write of what is already stored adds no version.
//! 3. A deleted node is never answered as live. [`Found`] makes each reader
//!    say which one it wants.

mod batch;
mod error;
pub mod pack;
pub mod rule;
pub mod schema;
mod store;
mod time;
mod value;

pub use batch::{Batch, EdgeRef, NodeRef};
pub use error::StoreError;
pub use schema::{EdgeLabel, NodeLabel};
pub use store::{Found, Receipt, Store, Tally, Totals, Version};
pub use store::{question, read};
pub use time::ValidTime;
pub use value::{Properties, Value};
