//! The tests of the engine: the store, the extractor, the tools and the records of ADR
//! `the-database-is-the-engine`. `cargo xtask store` runs them.

#![cfg(feature = "embedded-aletheiadb")]

mod encryption;
mod extract;
mod local;
mod records;
mod store;
mod tools;
