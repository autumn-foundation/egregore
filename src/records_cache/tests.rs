use std::cell::Cell;

use super::*;

fn generation(writes: u64) -> StoreGeneration {
    StoreGeneration {
        store: "/data/.egregore".to_owned(),
        daemon_pid: 7,
        daemon_started_at_unix_ms: 1_000,
        writes,
    }
}

fn store(len: usize) -> Vec<GraphRecord> {
    let line = r#"{"record_type":"edge","id":"codegraph:v12:0000d6ee5a12100cace615dacb8729b21c272a4593d0d6ee286e74b00889feee","schema_version":12,"label":"CALLS","source":"codegraph:v12:46eda1c7a9b0c107584e7e60332d861ced409ef5ce0dbd804a19e74f6ee7a561","target":"codegraph:v12:57d1d78b6da3b83b67692866a859a1dd0062b3e8afadcff6713bf91738f567b1","resolution":"ambiguous","summary":"a calls b"}"#;
    let record: GraphRecord = serde_json::from_str(line).expect("a record parses");
    vec![record; len]
}

/// Counts the reads that a cache asks for.
struct Reads(Cell<usize>);

impl Reads {
    fn read(&self, len: usize) -> impl FnOnce() -> Result<Vec<GraphRecord>, String> + '_ {
        move || {
            self.0.set(self.0.get() + 1);
            Ok(store(len))
        }
    }
}

#[test]
fn the_same_generation_reuses_the_records() {
    let cache = RecordsCache::new();
    let reads = Reads(Cell::new(0));
    let first = cache
        .get_or_read(Some(generation(3)), reads.read(2))
        .expect("reads");
    let second = cache
        .get_or_read(Some(generation(3)), reads.read(5))
        .expect("reuses");
    assert_eq!(reads.0.get(), 1, "one read for two calls");
    assert!(Arc::ptr_eq(&first, &second), "one copy of the store");
    assert_eq!(second.len(), 2);
}

#[test]
fn a_write_in_between_reads_again() {
    let cache = RecordsCache::new();
    let reads = Reads(Cell::new(0));
    cache
        .get_or_read(Some(generation(3)), reads.read(2))
        .expect("reads");
    let after = cache
        .get_or_read(Some(generation(4)), reads.read(5))
        .expect("reads again");
    assert_eq!(reads.0.get(), 2);
    assert_eq!(after.len(), 5, "the records after the write");
}

#[test]
fn a_restarted_daemon_reads_again_at_the_same_count() {
    let cache = RecordsCache::new();
    let reads = Reads(Cell::new(0));
    cache
        .get_or_read(Some(generation(0)), reads.read(2))
        .expect("reads");
    let restarted = StoreGeneration {
        daemon_started_at_unix_ms: 2_000,
        daemon_pid: 8,
        ..generation(0)
    };
    cache
        .get_or_read(Some(restarted), reads.read(2))
        .expect("reads again");
    assert_eq!(reads.0.get(), 2, "a new daemon counts from zero again");
}

#[test]
fn another_store_reads_again() {
    let cache = RecordsCache::new();
    let reads = Reads(Cell::new(0));
    cache
        .get_or_read(Some(generation(1)), reads.read(2))
        .expect("reads");
    let other = StoreGeneration {
        store: "/other/.egregore".to_owned(),
        ..generation(1)
    };
    cache
        .get_or_read(Some(other), reads.read(1))
        .expect("reads again");
    assert_eq!(reads.0.get(), 2);
}

#[test]
fn no_generation_reads_every_time_and_keeps_nothing() {
    let cache = RecordsCache::new();
    let reads = Reads(Cell::new(0));
    cache.get_or_read(None, reads.read(2)).expect("reads");
    cache.get_or_read(None, reads.read(2)).expect("reads");
    assert_eq!(reads.0.get(), 2);
    // A daemon that reports a generation later starts the cache then.
    cache
        .get_or_read(Some(generation(1)), reads.read(2))
        .expect("reads");
    cache
        .get_or_read(Some(generation(1)), reads.read(2))
        .expect("reuses");
    assert_eq!(reads.0.get(), 3);
}

#[test]
fn a_failed_read_keeps_nothing() {
    let cache = RecordsCache::new();
    let reads = Reads(Cell::new(0));
    cache
        .get_or_read(Some(generation(1)), reads.read(2))
        .expect("reads");
    let failed = cache.get_or_read(Some(generation(2)), || Err::<Vec<GraphRecord>, _>("down"));
    assert_eq!(failed.err(), Some("down"));
    // The old records went with the failed read; generation 1 reads again.
    cache
        .get_or_read(Some(generation(1)), reads.read(2))
        .expect("reads again");
    assert_eq!(reads.0.get(), 2);
}

#[test]
fn a_forgotten_read_is_freed_and_read_again() {
    let cache = RecordsCache::new();
    let reads = Reads(Cell::new(0));
    let first = cache
        .get_or_read(Some(generation(3)), reads.read(2))
        .expect("reads");
    cache.forget();
    assert_eq!(Arc::strong_count(&first), 1, "only the call holds them");
    cache
        .get_or_read(Some(generation(3)), reads.read(2))
        .expect("reads again");
    assert_eq!(reads.0.get(), 2);
}

#[test]
fn a_forget_does_not_wait_for_a_read_under_way() {
    let cache = RecordsCache::new();
    let records = cache
        .get_or_read(Some(generation(3)), || {
            // The read holds the lock here.
            cache.forget();
            Ok::<_, String>(store(1))
        })
        .expect("reads");
    assert_eq!(records.len(), 1);
}

fn slim_store(len: usize) -> SlimRecords {
    let json = serde_json::to_string(&store(len)).expect("the records encode");
    serde_json::from_str(&json).expect("the records read as slim ones")
}

/// A slim read that must find records in the cache.
fn no_read() -> Result<SlimRecords, String> {
    Err("the cache must answer".to_owned())
}

#[test]
fn a_slim_read_is_kept_until_a_write() {
    let cache = RecordsCache::new();
    let slim = |records| match records {
        ReadRecords::Slim(records) => records,
        ReadRecords::Full(_) => panic!("a slim read"),
    };
    let first = slim(
        cache
            .get_or_read_slim(Some(generation(3)), || Ok::<_, String>(slim_store(2)))
            .expect("reads"),
    );
    let second = slim(
        cache
            .get_or_read_slim(Some(generation(3)), no_read)
            .expect("reuses"),
    );
    assert!(Arc::ptr_eq(&first, &second));
    let after = slim(
        cache
            .get_or_read_slim(Some(generation(4)), || Ok::<_, String>(slim_store(5)))
            .expect("reads again"),
    );
    assert_eq!(after.records().len(), 5);
}

#[test]
fn the_explorer_reuses_the_full_records() {
    let cache = RecordsCache::new();
    let full = cache
        .get_or_read(Some(generation(3)), || Ok::<_, String>(store(2)))
        .expect("reads");
    let kept = cache
        .get_or_read_slim(Some(generation(3)), no_read)
        .expect("reuses");
    assert!(matches!(kept, ReadRecords::Full(kept) if Arc::ptr_eq(&kept, &full)));
}

/// Each form lets go of the other before it reads, so the server never keeps
/// both.
#[test]
fn a_read_of_one_form_lets_go_of_the_other_first() {
    let cache = RecordsCache::new();
    let ReadRecords::Slim(slim) = cache
        .get_or_read_slim(Some(generation(3)), || Ok::<_, String>(slim_store(2)))
        .expect("reads")
    else {
        panic!("a slim read");
    };
    let full = cache
        .get_or_read(Some(generation(3)), || {
            assert_eq!(Arc::strong_count(&slim), 1, "gone before the read");
            Ok::<_, String>(store(2))
        })
        .expect("reads");
    cache
        .get_or_read_slim(Some(generation(4)), || {
            assert_eq!(Arc::strong_count(&full), 1, "gone before the read");
            Ok::<_, String>(slim_store(2))
        })
        .expect("reads");
}

/// An explorer call that comes during a full read waits for it and uses it,
/// so one read and one copy serve both.
#[test]
fn the_explorer_waits_for_a_full_read_under_way() {
    let cache = RecordsCache::new();
    let (started, reading) = std::sync::mpsc::channel();
    let (finish, finished) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let cache = &cache;
        scope.spawn(move || {
            cache.get_or_read(Some(generation(3)), || {
                started.send(()).expect("the test listens");
                finished.recv().map_err(|error| error.to_string())?;
                Ok::<_, String>(store(2))
            })
        });
        reading.recv().expect("the full read starts");
        let explorer = scope.spawn(|| cache.get_or_read_slim(Some(generation(3)), no_read));
        // A second read would fail at once. A waiting call is still there.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!explorer.is_finished(), "it waits for the read");
        finish.send(()).expect("the read waits");
        let kept = explorer.join().expect("no panic").expect("reuses");
        assert!(matches!(kept, ReadRecords::Full(_)));
    });
}

#[test]
fn forget_lets_go_of_the_slim_copy() {
    let cache = RecordsCache::new();
    let slim = cache
        .get_or_read_slim(Some(generation(3)), || Ok::<_, String>(slim_store(2)))
        .expect("reads");
    cache.forget();
    assert!(matches!(slim, ReadRecords::Slim(slim) if Arc::strong_count(&slim) == 1));
}
