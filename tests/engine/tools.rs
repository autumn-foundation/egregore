//! The tests of `engine::tools`.

mod compare;
mod evidence;
mod gone;
mod known;
mod memory;
mod same;
mod spans;
mod store;
#[expect(clippy::module_inception, reason = "it tests the tools for code")]
mod tools;
