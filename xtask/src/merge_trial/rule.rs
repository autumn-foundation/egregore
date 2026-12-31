//! The merge rule: whether a pull request would merge by itself on green.
//!
//! The rule only decides. During the trial nothing acts on the answer (ADR
//! `low-risk-prs-merge-themselves`). `formal/verus/src/merge_rule.rs` proves
//! it over a copy of the bodies between the mirror markers.

/// What the rule decides from. Each `bool` except `low` holds the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each field is one independent fact, and the proof reads them by name"
)]
pub struct Facts {
    /// `eg risk` answered `low`.
    pub low: bool,
    /// Production lines that the change adds.
    pub lines: u64,
    /// The most lines that may merge by themselves.
    pub cap: u64,
    /// A category that always waits for the owner matched.
    pub category: bool,
    /// The change removes more tests than it adds.
    pub tests_lost: bool,
    /// The change mostly deletes code, which the score does not count.
    pub mostly_deletes: bool,
    /// The change comes from a fork or goes to another branch.
    pub outside: bool,
}

/// Whether the change would merge by itself once every check is green.
#[must_use]
pub const fn would_merge(f: Facts) -> bool {
    // mirror-begin would_merge
    f.low && f.lines <= f.cap && !f.category && !f.tests_lost && !f.mostly_deletes && !f.outside
    // mirror-end would_merge
}

/// Whether a change that removes `removed` code lines and adds `added` is
/// mostly a deletion. Up to 50 removed lines are a normal edit.
#[must_use]
pub const fn mostly_deletes(removed: u64, added: u64) -> bool {
    // mirror-begin mostly_deletes
    removed > 50 && removed / 2 > added
    // mirror-end mostly_deletes
}
