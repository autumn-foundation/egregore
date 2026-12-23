use super::*;

fn pending(hash: &str) -> IdempotencyEntry {
    IdempotencyEntry::Pending {
        payload_hash: hash.to_owned(),
        record_ids: vec!["codegraph:v3:secret-id".to_owned()],
        records: vec![GraphRecord::node(
            "codegraph:v3:secret-id".to_owned(),
            crate::ir::NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            "record-text".to_owned(),
        )],
    }
}

fn committed(hash: &str) -> IdempotencyEntry {
    IdempotencyEntry::Committed {
        payload_hash: hash.to_owned(),
        response: DaemonIngestResponse {
            attempted: 1,
            succeeded: 1,
            failed: 0,
            failures: Vec::new(),
            record_ids: vec!["codegraph:v3:id".to_owned()],
            idempotent: false,
            inserted: 1,
            unchanged: 0,
        },
    }
}

/// Each receipt as its key, its state and its payload hash.
fn seen(entries: &BTreeMap<String, IdempotencyEntry>) -> Vec<(String, bool, String)> {
    entries
        .iter()
        .map(|(key, entry)| {
            let hash = entry.payload_hash().to_owned();
            (key.clone(), entry.is_pending(), hash)
        })
        .collect()
}

fn on_disk(path: &Path) -> Vec<(String, bool, String)> {
    seen(&read(path).expect("reads").expect("exists").entries)
}

fn store() -> (tempfile::TempDir, PathBuf, IdempotencyStore) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("idempotency.json");
    let store = IdempotencyStore::load(path.clone()).expect("a new store");
    (dir, path, store)
}

#[test]
fn every_receipt_is_on_disk_as_soon_as_it_is_set() {
    let (_dir, path, mut store) = store();
    for (key, entry) in [
        ("a", pending("1")),
        ("a", committed("1")),
        ("b", pending("2")),
        ("c", committed("3")),
    ] {
        store.set_entry_durably(key.to_owned(), entry).expect("set");
        assert_eq!(on_disk(&path), seen(&store.entries));
    }
    let again = IdempotencyStore::load(path).expect("loads");
    assert_eq!(seen(&again.entries), seen(&store.entries));
}

/// Issue #639: a receipt must not cost more as the store takes more writes.
#[test]
fn a_commit_rewrites_no_earlier_receipt() {
    let (_dir, path, mut store) = store();
    let before = fs::read(&path).expect("the snapshot");
    let mut sizes = Vec::new();
    for number in 100..200 {
        let start = store.journal_bytes;
        store
            .set_entry_durably(format!("key-{number}"), committed("1"))
            .expect("set");
        sizes.push(store.journal_bytes - start);
    }
    assert!(sizes.iter().all(|size| *size == sizes[0]), "{sizes:?}");
    assert_eq!(fs::read(&path).expect("the snapshot"), before);
}

#[test]
fn a_full_journal_folds_and_loses_nothing() {
    let (_dir, path, mut store) = store();
    store
        .set_entry_durably("open".to_owned(), pending("9"))
        .expect("set");
    let big = "k".repeat(300 * 1024);
    for number in 0..5 {
        store
            .set_entry_durably(format!("{number}{big}"), committed("1"))
            .expect("set");
        assert_eq!(on_disk(&path), seen(&store.entries));
    }
    assert!(store.snapshot_bytes > MIN_FOLD_BYTES, "it folded");
    assert!(store.journal_bytes < MIN_FOLD_BYTES);
    store.fold_journal().expect("folds");
    assert!(!path.with_file_name(JOURNAL_FILE).exists());
    assert_eq!(on_disk(&path), seen(&store.entries));
}

#[test]
fn a_short_last_line_is_dropped_and_the_next_commit_replaces_it() {
    let (_dir, path, mut store) = store();
    store
        .set_entry_durably("a".to_owned(), committed("1"))
        .expect("set");
    let journal = path.with_file_name(JOURNAL_FILE);
    let mut bytes = fs::read(&journal).expect("the journal");
    // Half a line, cut inside a character.
    bytes.extend_from_slice(b"{\"key\":\"caf\xc3");
    fs::write(&journal, bytes).expect("a torn journal");

    let mut store = IdempotencyStore::load(path.clone()).expect("loads");
    assert_eq!(store.len(), 1);
    store
        .set_entry_durably("b".to_owned(), committed("2"))
        .expect("set");
    assert_eq!(on_disk(&path), seen(&store.entries));
    assert_eq!(store.len(), 2);
}

#[test]
fn a_broken_whole_line_is_an_error() {
    let (_dir, path, _store) = store();
    fs::write(path.with_file_name(JOURNAL_FILE), "{\"key\":1}\n").expect("a journal");
    assert!(read(&path).is_err());
    assert!(IdempotencyStore::load(path).is_err());
}

#[test]
fn a_crash_between_a_commit_and_its_tidy_up_keeps_the_commit() {
    let (_dir, path, mut store) = store();
    store
        .set_entry_durably("a".to_owned(), pending("1"))
        .expect("set");
    let pending_file = path.with_file_name(PENDING_FILE);
    let journal = path.with_file_name(JOURNAL_FILE);
    let left = fs::read(&pending_file).expect("the pending receipt");
    store
        .set_entry_durably("a".to_owned(), committed("1"))
        .expect("set");
    // The commit was appended, and the pending receipt was not yet removed.
    fs::write(&pending_file, left).expect("left behind");
    assert_eq!(on_disk(&path), seen(&store.entries));
    // The fold wrote its file, and the journal was not yet removed.
    let lines = fs::read(&journal).expect("the journal");
    store.fold().expect("folds");
    fs::write(&journal, lines).expect("left behind");
    assert_eq!(on_disk(&path), seen(&store.entries));
}

#[test]
fn a_committed_write_leaves_no_record_text_behind() {
    let (dir, path, mut store) = store();
    let text_on_disk = || {
        fs::read_dir(dir.path())
            .expect("the dir")
            .filter_map(|entry| fs::read_to_string(entry.expect("an entry").path()).ok())
            .any(|text| text.contains("record-text"))
    };
    store
        .set_entry_durably("a".to_owned(), pending("1"))
        .expect("set");
    assert!(text_on_disk(), "a pending receipt keeps its records");
    store
        .set_entry_durably("a".to_owned(), committed("1"))
        .expect("set");
    assert!(!text_on_disk());

    // An older daemon left two pending receipts in `idempotency.json`.
    let (old, other) = (pending("2"), pending("3"));
    let entries = BTreeMap::from([("old", &old), ("other", &other)]);
    write_receipts(&path, entries).expect("an older file");
    let mut store = IdempotencyStore::load(path.clone()).expect("loads");
    store
        .set_entry_durably("old".to_owned(), committed("2"))
        .expect("set");
    assert_eq!(
        on_disk(&path),
        seen(&store.entries),
        "`other` stays pending"
    );
    assert!(
        !fs::read_to_string(&path)
            .expect("reads")
            .contains("record-text")
    );
    store
        .set_entry_durably("other".to_owned(), committed("3"))
        .expect("set");
    assert!(!text_on_disk());
}

#[test]
fn a_receipt_that_cannot_be_written_changes_nothing() {
    let (_dir, path, mut store) = store();
    fs::create_dir(path.with_file_name(JOURNAL_FILE)).expect("a blocked journal");
    assert!(
        store
            .set_entry_durably("a".to_owned(), committed("1"))
            .is_err()
    );
    assert_eq!(store.len(), 0);
}

#[cfg(unix)]
#[test]
fn receipt_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, _path, mut store) = store();
    store
        .set_entry_durably("a".to_owned(), committed("1"))
        .expect("set");
    store
        .set_entry_durably("b".to_owned(), pending("2"))
        .expect("set");
    let mut files = 0;
    for entry in fs::read_dir(dir.path()).expect("the dir") {
        let mode = entry.expect("an entry").metadata().expect("mode");
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        files += 1;
    }
    assert_eq!(files, 3);
}
