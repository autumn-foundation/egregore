//! AletheiaDB as the engine (ADR `the-database-is-the-engine`).
//!
//! [`store`] holds the graph and its write rule. [`extract`] writes code and
//! reports to it. [`tools`] asks it questions. [`records`] reads its code as the
//! records of a scan. [`moved`] gives a repository another
//! identity. [`service`] is all of it behind `eg serve --engine`. They
//! know each other in that order only.

pub mod extract;
pub mod local;
pub mod moved;
mod reader;
pub mod records;
pub mod service;
pub mod store;
pub mod tools;
