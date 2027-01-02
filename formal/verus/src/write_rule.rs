//! The write rule of the store (ADR `the-database-is-the-engine`): what one
//! write does to one key, and what any run of writes leaves behind.
//!
//! `choose`, `next_time` and `version_time` mirror
//! `src/engine/store/rule.rs`. The
//! bodies between the mirror markers must match that file token for token.

use vstd::prelude::*;

verus! {

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Stored {
    Absent,
    Live,
    Deleted,
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Wanted {
    Present,
    Gone,
    Erased,
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Action {
    Create,
    Update,
    Delete,
    Nothing,
}

/// The rule as a table. `choose` returns exactly this.
pub open spec fn rule(stored: Stored, wanted: Wanted, same: bool) -> Action {
    match (stored, wanted) {
        (Stored::Absent, Wanted::Present) => Action::Create,
        (Stored::Live, Wanted::Present) => if same { Action::Nothing } else { Action::Update },
        (Stored::Deleted, Wanted::Present) => Action::Update,
        (Stored::Live, Wanted::Gone) | (Stored::Live, Wanted::Erased) => Action::Delete,
        (Stored::Deleted, Wanted::Erased) => if same { Action::Nothing } else { Action::Delete },
        (Stored::Absent, Wanted::Gone) | (Stored::Absent, Wanted::Erased) | (
            Stored::Deleted,
            Wanted::Gone,
        ) => Action::Nothing,
    }
}

// mirror: src/engine/store/rule.rs choose
pub const fn choose(stored: Stored, wanted: Wanted, same: bool) -> (r: Action)
    ensures
        r == rule(stored, wanted, same),
{
    // mirror-begin choose
    match (stored, wanted) {
        (Stored::Absent, Wanted::Present) => Action::Create,
        (Stored::Live, Wanted::Present) => {
            if same {
                Action::Nothing
            } else {
                Action::Update
            }
        }
        (Stored::Deleted, Wanted::Present) => Action::Update,
        (Stored::Live, Wanted::Gone | Wanted::Erased) => Action::Delete,
        (Stored::Deleted, Wanted::Erased) => {
            if same {
                Action::Nothing
            } else {
                Action::Delete
            }
        }
        (Stored::Absent, Wanted::Gone | Wanted::Erased) | (Stored::Deleted, Wanted::Gone) => {
            Action::Nothing
        }
    }
    // mirror-end choose
}

// mirror: src/engine/store/rule.rs next_time
pub const fn next_time(asked: i64, now: i64, before: Option<i64>) -> (r: i64)
    ensures
        // Each version starts after the one before it.
        before.is_some() ==> r >= before.unwrap(),
        before.is_some() && before.unwrap() < i64::MAX ==> r > before.unwrap(),
        // A time that is past the last version and not in the future stays.
        asked <= now && (before.is_none() || asked > before.unwrap()) ==> r == asked,
        // A version is in the future only to come after the one before it.
        r > now ==> before.is_some() && (r == before.unwrap() || r == before.unwrap() + 1),
{
    // mirror-begin next_time
    let past = if asked > now { now } else { asked };
    match before {
        Some(last) if past <= last => {
            if last == i64::MAX {
                last
            } else {
                last + 1
            }
        }
        _ => past,
    }
    // mirror-end next_time
}

// mirror: src/engine/store/rule.rs version_time
pub const fn version_time(
    corrects: bool,
    stored: Stored,
    wanted: Wanted,
    asked: i64,
    now: i64,
    before: Option<i64>,
) -> (r: i64)
    ensures
        // No version starts before the one before it.
        before.is_some() ==> r >= before.unwrap(),
        // Only a correction of a key that stays has the time of the version
        // before it, and it always has.
        corrects && stored == Stored::Live && wanted == Wanted::Present && before.is_some()
            ==> r == before.unwrap(),
        !(corrects && stored == Stored::Live && wanted == Wanted::Present) && before.is_some()
            && before.unwrap() < i64::MAX ==> r > before.unwrap(),
        // Any other write has the time that it has without corrections.
        !(corrects && stored == Stored::Live && wanted == Wanted::Present) && asked <= now && (
        before.is_none() || asked > before.unwrap()) ==> r == asked,
{
    // mirror-begin version_time
    match (corrects, stored, wanted, before) {
        (true, Stored::Live, Wanted::Present, Some(last)) => last,
        _ => next_time(asked, now, before),
    }
    // mirror-end version_time
}

/// One node of the model. Its place in the store is its node id. An erased node
/// has no content.
pub struct Cell {
    pub key: int,
    pub content: Option<int>,
    pub live: bool,
    pub versions: nat,
}

/// One write: the key, and the content that it must have, or none for a
/// delete. A delete with `erases` takes the last content away too.
pub struct Write {
    pub key: int,
    pub content: Option<int>,
    pub erases: bool,
}

pub open spec fn erases(w: Write) -> bool {
    w.content.is_none() && w.erases
}

pub open spec fn one_node_per_key(s: Seq<Cell>) -> bool {
    forall|i: int, j: int|
        0 <= i < s.len() && 0 <= j < s.len() && #[trigger] s[i].key == #[trigger] s[j].key ==> i == j
}

pub open spec fn holds(s: Seq<Cell>, key: int, i: int) -> bool {
    0 <= i < s.len() && s[i].key == key
}

pub open spec fn known(s: Seq<Cell>, key: int) -> bool {
    exists|i: int| holds(s, key, i)
}

/// What the index lookup by key returns.
pub open spec fn find(s: Seq<Cell>, key: int) -> int {
    choose|i: int| holds(s, key, i)
}

pub open spec fn stored(s: Seq<Cell>, key: int) -> Stored {
    if !known(s, key) {
        Stored::Absent
    } else if s[find(s, key)].live {
        Stored::Live
    } else {
        Stored::Deleted
    }
}

pub open spec fn answered_live(s: Seq<Cell>, key: int) -> bool {
    known(s, key) && s[find(s, key)].live
}

/// The versions of every node with this key.
pub open spec fn versions(s: Seq<Cell>, key: int) -> nat {
    if known(s, key) { s[find(s, key)].versions } else { 0 }
}

/// The store after one write, by the rule.
pub open spec fn step(s: Seq<Cell>, w: Write) -> Seq<Cell> {
    let i = find(s, w.key);
    let wanted = if w.content.is_some() {
        Wanted::Present
    } else if w.erases {
        Wanted::Erased
    } else {
        Wanted::Gone
    };
    // An erased node has no content, and neither has a write that erases.
    let same = known(s, w.key) && w.content == s[i].content;
    match rule(stored(s, w.key), wanted, same) {
        Action::Create => s.push(
            Cell { key: w.key, content: w.content, live: true, versions: 1 },
        ),
        Action::Update => s.update(
            i,
            Cell { key: w.key, content: w.content, live: true, versions: s[i].versions + 1 },
        ),
        Action::Delete => s.update(
            i,
            Cell {
                content: if w.erases { None } else { s[i].content },
                live: false,
                versions: s[i].versions + 1,
                ..s[i]
            },
        ),
        Action::Nothing => s,
    }
}

pub open spec fn run(ws: Seq<Write>) -> Seq<Cell>
    decreases ws.len(),
{
    if ws.len() == 0 { Seq::empty() } else { step(run(ws.drop_last()), ws.last()) }
}

/// The content that the last write of a key asked for.
pub open spec fn last_asked(ws: Seq<Write>, key: int) -> Option<int>
    decreases ws.len(),
{
    if ws.len() == 0 {
        None
    } else if ws.last().key == key {
        ws.last().content
    } else {
        last_asked(ws.drop_last(), key)
    }
}

/// Whether the last write of a key erased it.
pub open spec fn last_erased(ws: Seq<Write>, key: int) -> bool
    decreases ws.len(),
{
    if ws.len() == 0 {
        false
    } else if ws.last().key == key {
        erases(ws.last())
    } else {
        last_erased(ws.drop_last(), key)
    }
}

proof fn lemma_find(s: Seq<Cell>, key: int, i: int)
    requires
        one_node_per_key(s),
        holds(s, key, i),
    ensures
        known(s, key),
        find(s, key) == i,
{
    let f = find(s, key);
    assert(holds(s, key, f));
    assert(s[i].key == s[f].key);
}

/// Invariant 1: a write keeps one node per key.
/// Invariant 3: after it, the key is live exactly when the write asked for
/// content, and it has that content. No other key changes. An erased key has no
/// content.
pub proof fn lemma_step(s: Seq<Cell>, w: Write)
    requires
        one_node_per_key(s),
    ensures
        one_node_per_key(step(s, w)),
        answered_live(step(s, w), w.key) <==> w.content.is_some(),
        w.content.is_some() ==> step(s, w)[find(step(s, w), w.key)].content == w.content,
        // Whatever the state was, the current state keeps nothing of what a
        // write erases.
        erases(w) && known(s, w.key) ==> step(s, w)[find(step(s, w), w.key)].content is None,
        forall|k: int| k != w.key ==> {
            &&& #[trigger] known(step(s, w), k) == known(s, k)
            &&& known(s, k) ==> step(s, w)[find(step(s, w), k)] == s[find(s, k)]
        },
{
    let t = step(s, w);
    if known(s, w.key) {
        let i = find(s, w.key);
        assert(holds(s, w.key, i));
        assert(t.len() == s.len());
        assert forall|j: int| #![auto] 0 <= j < s.len() implies t[j].key == s[j].key by {}
        assert(one_node_per_key(t));
        lemma_find(t, w.key, i);
    } else if w.content.is_some() {
        assert forall|j: int| #![auto] 0 <= j < s.len() implies s[j].key != w.key by {
            if s[j].key == w.key {
                assert(holds(s, w.key, j));
            }
        }
        assert(one_node_per_key(t));
        lemma_find(t, w.key, s.len() as int);
    }
    assert forall|k: int| k != w.key implies {
        &&& #[trigger] known(t, k) == known(s, k)
        &&& known(s, k) ==> t[find(t, k)] == s[find(s, k)]
    } by {
        if known(s, k) {
            let i = find(s, k);
            assert(holds(s, k, i));
            assert(holds(t, k, i));
            lemma_find(t, k, i);
        }
        if known(t, k) {
            let i = find(t, k);
            assert(holds(t, k, i));
            assert(holds(s, k, i));
        }
    }
}

/// Invariant 2: a write of what is already there changes nothing, so it adds
/// no version.
pub proof fn lemma_an_equal_write_adds_nothing(s: Seq<Cell>, w: Write)
    requires
        one_node_per_key(s),
        w.content.is_some() ==> answered_live(s, w.key)
            && s[find(s, w.key)].content == w.content,
        w.content.is_none() ==> !answered_live(s, w.key),
        erases(w) && known(s, w.key) ==> s[find(s, w.key)].content is None,
    ensures
        step(s, w) == s,
        versions(step(s, w), w.key) == versions(s, w.key),
{
}

/// The three invariants hold after any run of writes, and the store answers
/// with the last write of each key.
pub proof fn theorem_any_run(ws: Seq<Write>)
    ensures
        one_node_per_key(run(ws)),
        forall|k: int| #[trigger]
            answered_live(run(ws), k) <==> last_asked(ws, k).is_some(),
        forall|k: int|
            answered_live(run(ws), k) ==> (#[trigger] run(ws)[find(run(ws), k)]).content
                == last_asked(ws, k),
        // What the last write of a key erased is not in the current state.
        forall|k: int|
            last_erased(ws, k) && known(run(ws), k) ==> (#[trigger] run(ws)[find(
                run(ws),
                k,
            )]).content is None,
    decreases ws.len(),
{
    if ws.len() == 0 {
        assert forall|k: int| !#[trigger] answered_live(run(ws), k) by {}
    } else {
        let before = run(ws.drop_last());
        let w = ws.last();
        theorem_any_run(ws.drop_last());
        lemma_step(before, w);
        assert(run(ws) == step(before, w));
        assert forall|k: int| #[trigger]
            answered_live(run(ws), k) <==> last_asked(ws, k).is_some() by {
            if k != w.key {
                assert(known(run(ws), k) == known(before, k));
                assert(answered_live(before, k) <==> last_asked(ws.drop_last(), k).is_some());
            }
        }
        assert forall|k: int| answered_live(run(ws), k) implies (#[trigger] run(ws)[find(
            run(ws),
            k,
        )]).content == last_asked(ws, k) by {
            if k != w.key {
                assert(known(run(ws), k) == known(before, k));
                assert(answered_live(before, k));
                assert(before[find(before, k)].content == last_asked(ws.drop_last(), k));
            }
        }
        assert forall|k: int| last_erased(ws, k) && known(run(ws), k) implies (#[trigger] run(
            ws,
        )[find(run(ws), k)]).content is None by {
            if k != w.key {
                assert(known(before, k));
                assert(last_erased(ws.drop_last(), k));
                assert(before[find(before, k)].content is None);
            } else {
                assert(erases(w));
            }
        }
    }
}

} // verus!
