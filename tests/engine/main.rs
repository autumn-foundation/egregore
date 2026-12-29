//! The tests of the engine: the store, the extractor and the tools of ADR
//! `the-database-is-the-engine`. `cargo xtask store` runs them.

#![cfg(feature = "embedded-aletheiadb")]

mod extract;
mod store;
mod tools;
