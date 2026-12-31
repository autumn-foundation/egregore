//! The merge rule of the trial (ADR `low-risk-prs-merge-themselves`): which
//! pull requests would merge by themselves on green.
//!
//! `would_merge` and `mostly_deletes` mirror
//! `xtask/src/merge_trial/rule.rs`. The bodies between the mirror markers
//! must match that file token for token.

use vstd::prelude::*;

verus! {

#[derive(Clone, Copy)]
pub struct Facts {
    pub low: bool,
    pub lines: u64,
    pub cap: u64,
    pub category: bool,
    pub tests_lost: bool,
    pub mostly_deletes: bool,
    pub outside: bool,
}

/// Something about the change asks for the owner.
pub open spec fn held(f: Facts) -> bool {
    f.category || f.tests_lost || f.mostly_deletes || f.outside
}

/// `b` is at least as worrying as `a` in every fact.
pub open spec fn no_safer(a: Facts, b: Facts) -> bool {
    &&& b.low ==> a.low
    &&& a.lines <= b.lines
    &&& b.cap <= a.cap
    &&& a.category ==> b.category
    &&& a.tests_lost ==> b.tests_lost
    &&& a.mostly_deletes ==> b.mostly_deletes
    &&& a.outside ==> b.outside
}

pub open spec fn merges(f: Facts) -> bool {
    f.low && f.lines <= f.cap && !held(f)
}

// mirror: xtask/src/merge_trial/rule.rs would_merge
pub const fn would_merge(f: Facts) -> (r: bool)
    ensures
        r == merges(f),
{
    // mirror-begin would_merge
    f.low && f.lines <= f.cap && !f.category && !f.tests_lost && !f.mostly_deletes && !f.outside
    // mirror-end would_merge
}

// mirror: xtask/src/merge_trial/rule.rs mostly_deletes
pub const fn mostly_deletes(removed: u64, added: u64) -> (r: bool)
    ensures
        r ==> removed > 50 && removed > 2 * added,
        removed > 50 && removed >= 2 * added + 2 ==> r,
{
    // mirror-begin mostly_deletes
    removed > 50 && removed / 2 > added
    // mirror-end mostly_deletes
}

/// One held fact is enough to hold, whatever the score and the size.
pub proof fn theorem_a_hold_always_holds(f: Facts)
    requires
        held(f),
    ensures
        !merges(f),
{
}

/// A more worrying change never merges where a safer one holds.
pub proof fn theorem_more_worry_never_merges(a: Facts, b: Facts)
    requires
        no_safer(a, b),
        merges(b),
    ensures
        merges(a),
{
}

} // verus!
