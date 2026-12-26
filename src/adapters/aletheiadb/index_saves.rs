//! When a store owes its directory a save of its indexes.
//!
//! The write-ahead log keeps each write. A saved index only spares the next
//! open a replay of the log. The engine writes every index whole, so a save
//! takes as long after 5 records as after 50,000: 23 seconds over 960,000
//! records, and the next write waits for it. So a save is due once the
//! unsaved writes are a real part of the store, not after each write.
//!
//! The store remembers, in a small file, how many writes the last save
//! covers. Without it a daemon that is killed before a save is due would
//! start from zero each time, and the log would grow for good.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// The file in the data directory that holds the write count of the last save.
const MARK_FILE: &str = "saved-indexes.seq";

/// A save is due once one write in this many is unsaved.
const DUE_SHARE: u64 = 40;

/// The most unsaved writes. More would make the next open slow.
const MOST_UNSAVED: u64 = 20_000;

/// Whether a store that took `writes` writes, `saved` of them saved, owes a
/// save. A store that does not know what it saved owes one.
const fn is_due(writes: u64, saved: Option<u64>) -> bool {
    let Some(saved) = saved else {
        return writes > 0;
    };
    // A count from another store: the directory was replaced.
    if saved > writes {
        return true;
    }
    let share = writes / DUE_SHARE;
    let allowed = if share < MOST_UNSAVED {
        share
    } else {
        MOST_UNSAVED
    };
    writes - saved > allowed
}

/// The write count that the last save of a store covers.
#[derive(Debug)]
pub(super) struct SavedIndexes {
    file: PathBuf,
    /// The count plus one; zero when it is not known.
    count: AtomicU64,
}

impl SavedIndexes {
    /// Reads the count of the store in `data_dir`.
    pub(super) fn of(data_dir: &Path) -> Self {
        let file = data_dir.join(MARK_FILE);
        let count = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .and_then(|count| count.checked_add(1))
            .unwrap_or(0);
        Self {
            file,
            count: AtomicU64::new(count),
        }
    }

    /// Whether the store owes a save after `writes` writes.
    pub(super) fn are_due(&self, writes: u64) -> bool {
        is_due(writes, self.count.load(Ordering::SeqCst).checked_sub(1))
    }

    /// Notes a save that covers `writes` writes.
    ///
    /// A file that cannot be written costs one more save after the next open,
    /// and nothing else, so it fails no write.
    pub(super) fn note(&self, writes: u64) {
        self.count.store(writes.saturating_add(1), Ordering::SeqCst);
        let next = self.file.with_extension("seq.next");
        if std::fs::write(&next, writes.to_string()).is_ok() {
            let _ = std::fs::rename(&next, &self.file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_is_due_after_a_share_of_the_store() {
        // Nothing is owed for what is saved, at any size.
        for writes in [0, 1, 100, 1_000_000] {
            assert!(!is_due(writes, Some(writes)));
        }
        // A small store saves at once: that is quick.
        assert!(is_due(1, Some(0)));
        assert!(is_due(30, Some(29)));
        // A large one waits.
        assert!(!is_due(100_000, Some(97_500)));
        assert!(is_due(100_000, Some(97_499)));
        assert!(!is_due(9_000_000, Some(8_980_000)));
        assert!(is_due(9_000_000, Some(8_979_999)));
    }

    #[test]
    fn a_store_that_does_not_know_its_saves_owes_one() {
        assert!(!is_due(0, None));
        assert!(is_due(1, None));
        // The mark of a larger store that was here before.
        assert!(is_due(10, Some(11)));
    }

    #[test]
    fn the_count_outlives_the_store() {
        let dir = tempfile::tempdir().expect("temp dir");
        let saved = SavedIndexes::of(dir.path());
        assert!(saved.are_due(100_000));
        saved.note(100_000);
        assert!(!saved.are_due(100_000));

        let reopened = SavedIndexes::of(dir.path());
        assert!(!reopened.are_due(102_000));
        assert!(reopened.are_due(103_000));

        std::fs::write(dir.path().join(MARK_FILE), "not a number").expect("written");
        assert!(SavedIndexes::of(dir.path()).are_due(100_000));
    }
}
