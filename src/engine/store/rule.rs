//! The write rule: what one write does to one key.
//!
//! These functions are pure. `formal/verus/src/write_rule.rs` holds the same
//! bodies and proves that any run of writes keeps the promises of the crate.
//! The test `verus_mirror` fails when the two differ, so change both together.

/// What the store has for a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// Nothing, ever.
    Absent,
    /// A node or edge that is there now.
    Live,
    /// A node that was there. An edge is never in this state: a deleted edge
    /// leaves the current state, so it reads as [`Stored::Absent`].
    Deleted,
}

/// What a write asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    /// The key is there, with the content of the write.
    Present,
    /// The key is not there.
    Gone,
    /// The key is not there, and the current state keeps nothing of what it
    /// said.
    Erased,
}

/// What the store does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Make a new node or edge.
    Create,
    /// Add a version to the one that is there. This also brings back a deleted
    /// node.
    Update,
    /// Add a version that says that it is gone.
    Delete,
    /// Write nothing.
    Nothing,
}

/// Chooses the action for one key. `same` says that the stored content equals
/// the content of the write. That of [`Wanted::Erased`] is empty.
#[must_use]
pub const fn choose(stored: Stored, wanted: Wanted, same: bool) -> Action {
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

/// The time from which a new version is true, in microseconds.
///
/// `asked` is the time of the commit or report, `now` the clock, and `before`
/// the time of the version before it. Commit dates can go back and can be in
/// the future. The versions of one node always go forward.
#[must_use]
pub const fn next_time(asked: i64, now: i64, before: Option<i64>) -> i64 {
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

/// The time from which a version is true, when the batch can be a correction.
///
/// A correction says that the last version was read badly, not that something
/// changed. So a key that stays keeps the time of its last version.
#[must_use]
pub const fn version_time(
    corrects: bool,
    stored: Stored,
    wanted: Wanted,
    asked: i64,
    now: i64,
    before: Option<i64>,
) -> i64 {
    // mirror-begin version_time
    match (corrects, stored, wanted, before) {
        (true, Stored::Live, Wanted::Present, Some(last)) => last,
        _ => next_time(asked, now, before),
    }
    // mirror-end version_time
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_stays_when_it_is_past_the_last_version() {
        assert_eq!(next_time(5, 10, None), 5);
        assert_eq!(next_time(5, 10, Some(4)), 5);
    }

    #[test]
    fn a_clock_that_goes_back_gives_the_next_microsecond() {
        assert_eq!(next_time(5, 10, Some(5)), 6);
        assert_eq!(next_time(5, 10, Some(8)), 9);
        assert_eq!(next_time(5, 10, Some(i64::MAX)), i64::MAX);
    }

    #[test]
    fn a_future_time_counts_as_now() {
        assert_eq!(next_time(50, 10, None), 10);
        assert_eq!(next_time(50, 10, Some(10)), 11);
    }

    #[test]
    fn only_a_correction_of_what_stays_keeps_its_time() {
        let time =
            |corrects, stored, wanted| version_time(corrects, stored, wanted, 9, 10, Some(5));
        assert_eq!(time(true, Stored::Live, Wanted::Present), 5);
        assert_eq!(time(false, Stored::Live, Wanted::Present), 9);
        assert_eq!(time(true, Stored::Live, Wanted::Gone), 9);
        assert_eq!(time(true, Stored::Deleted, Wanted::Present), 9);
    }

    #[test]
    fn a_deleted_key_is_erased_once() {
        let choose = |same| choose(Stored::Deleted, Wanted::Erased, same);
        assert_eq!(choose(false), Action::Delete);
        assert_eq!(choose(true), Action::Nothing);
    }

    #[test]
    fn a_deleted_key_comes_back_even_with_the_same_content() {
        assert_eq!(
            choose(Stored::Deleted, Wanted::Present, true),
            Action::Update
        );
    }
}
