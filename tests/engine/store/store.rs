//! What a caller of the store sees.

use aletheia_egregore::engine::store::{
    Batch, EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Properties, Receipt, Store, StoreError,
    Tally, ValidTime, Value,
};
use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::{AletheiaDB, NodeId, PropertyMapBuilder};
use tempfile::TempDir;

const fn at(seconds: i64) -> ValidTime {
    ValidTime::from_seconds(1_700_000_000 + seconds)
}

fn symbol(name: &str) -> NodeRef {
    NodeRef::new(NodeLabel::Symbol, format!("repo:{name}"))
}

fn content(name: &str, doc: &str) -> Properties {
    Properties::from([
        ("name", Value::from(name)),
        ("short_name", Value::from(name)),
        ("path", Value::from("repo/src/lib.rs")),
        ("doc", Value::from(doc)),
    ])
}

fn outside_content(name: &str) -> Properties {
    Properties::from([
        ("name", Value::from(name)),
        ("repo", Value::from("repo")),
        ("kind", Value::from("function")),
    ])
}

fn calls(source: &str, target: &str) -> EdgeRef {
    EdgeRef::new(symbol(source), EdgeLabel::Calls, symbol(target))
}

fn put(store: &Store, seconds: i64, name: &str, doc: &str) -> Receipt {
    let mut batch = Batch::new(at(seconds));
    batch.put(symbol(name), content(name, doc)).unwrap();
    store.apply(&batch).unwrap()
}

fn remove(store: &Store, seconds: i64, name: &str) -> Receipt {
    let mut batch = Batch::new(at(seconds));
    batch.remove(symbol(name)).unwrap();
    store.apply(&batch).unwrap()
}

/// `a` calls `b`, both from second 0.
fn pair() -> (TempDir, Store) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut batch = Batch::new(at(0));
    batch.put(symbol("a"), content("a", "one")).unwrap();
    batch.put(symbol("b"), content("b", "one")).unwrap();
    batch.link(calls("a", "b"), Properties::new()).unwrap();
    store.apply(&batch).unwrap();
    (dir, store)
}

fn doc(found: Option<Found>) -> Option<String> {
    match found?.live()?.properties.remove("doc")? {
        Value::Text(text) => Some(text),
        _ => None,
    }
}

const fn tally(created: usize, updated: usize, deleted: usize, unchanged: usize) -> Tally {
    Tally {
        created,
        updated,
        deleted,
        unchanged,
    }
}

#[test]
fn a_batch_is_there_after_a_reopen() {
    let (dir, store) = pair();
    let before = store.totals();
    assert_eq!((before.nodes, before.edges), (2, 1));
    drop(store);

    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.totals(), before);
    assert_eq!(doc(store.get(&symbol("a")).unwrap()).unwrap(), "one");
    assert_eq!(
        store.edge(&calls("a", "b")).unwrap(),
        Some(Properties::new())
    );
    assert_eq!(store.edge(&calls("b", "a")).unwrap(), None);
}

/// The old versions of the store in `dir` that its open brings into memory.
fn old_versions_in_memory(dir: &TempDir) -> usize {
    let mut config = durable_config_for_data_dir(dir.path());
    config.persistence.incremental_saves = true;
    config.historical.enable_cold_storage_in(dir.path());
    config.historical.auto_flush = false;
    let db = AletheiaDB::with_unified_config(config).unwrap();
    // What this flush moves was in memory.
    db.flush_history().unwrap().versions_moved()
}

#[test]
fn old_versions_leave_memory_and_answer_the_same() {
    let (dir, store) = pair();
    let one = symbol("a");
    for second in 1..=40 {
        put(&store, second, "a", &format!("version {second}"));
    }
    remove(&store, 50, "b");
    let said = |store: &Store| {
        let at_ten = store.get_at(&one, at(10)).unwrap();
        let edge = store.edge_at(&calls("a", "b"), at(49)).unwrap();
        (store.history(&one).unwrap(), doc(at_ten), edge)
    };
    let before = said(&store);
    assert_eq!(before.0.len(), 41);
    assert_eq!(before.1.as_deref(), Some("version 10"));
    assert!(before.2.is_some());

    store.save().unwrap();
    assert_eq!(said(&store), before);
    drop(store);
    assert_eq!(old_versions_in_memory(&dir), 0);

    // A write after the move adds to the history on disk.
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(said(&store), before);
    put(&store, 60, "a", "new");
    assert_eq!(store.history(&one).unwrap().len(), 42);
    store.save().unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.history(&one).unwrap().len(), 42);
}

#[test]
fn an_equal_write_adds_no_version() {
    let (_dir, store) = pair();
    let mut batch = Batch::new(at(10));
    batch.put(symbol("a"), content("a", "one")).unwrap();
    batch.put(symbol("b"), content("b", "one")).unwrap();
    batch.link(calls("a", "b"), Properties::new()).unwrap();
    let receipt = store.apply(&batch).unwrap();
    assert_eq!(receipt.nodes, tally(0, 0, 0, 2));
    assert_eq!(receipt.edges, tally(0, 0, 0, 1));
    assert_eq!(store.history(&symbol("a")).unwrap().len(), 1);
}

#[test]
fn a_change_is_a_version_from_its_time() {
    let (_dir, store) = pair();
    assert_eq!(put(&store, 10, "a", "two").nodes, tally(0, 1, 0, 0));
    let read = |seconds| doc(store.get_at(&symbol("a"), at(seconds)).unwrap());
    assert_eq!(read(-1), None);
    assert_eq!(read(0).unwrap(), "one");
    assert_eq!(read(9).unwrap(), "one");
    assert_eq!(read(10).unwrap(), "two");
    assert_eq!(doc(store.get(&symbol("a")).unwrap()).unwrap(), "two");
}

#[test]
fn a_correction_keeps_the_time_of_what_stays() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();
    for name in ["a", "b", "gone"] {
        put(&store, 1, name, "one");
    }
    put(&store, 5, "a", "two");
    let mut batch = Batch::new(at(5));
    let sites = |site: u8| Properties::from([("sites", Value::from(vec![site]))]);
    batch.link(calls("a", "b"), sites(1)).unwrap();
    batch.link(calls("a", "gone"), sites(1)).unwrap();
    store.apply(&batch).unwrap();

    let mut batch = Batch::new(at(9)).correcting();
    batch
        .put(symbol("a"), content("a", "two, read better"))
        .unwrap();
    batch.put(symbol("new"), content("new", "one")).unwrap();
    batch.remove(symbol("gone")).unwrap();
    batch.link(calls("a", "b"), sites(2)).unwrap();
    batch.link(calls("b", "a"), sites(1)).unwrap();
    let receipt = store.apply(&batch).unwrap();
    let tally = |created, updated, deleted| Tally {
        created,
        updated,
        deleted,
        unchanged: 0,
    };
    assert_eq!(receipt.nodes, tally(1, 1, 1));
    assert_eq!(receipt.edges, tally(1, 1, 1));

    let check = |store: &Store| {
        let doc = |name: &str, seconds| {
            let found = store.get_at(&symbol(name), at(seconds)).unwrap();
            let version = found.and_then(Found::live)?;
            Some((version.since, version.properties["doc"].clone()))
        };
        // What stays has its old time, and the past reads it better.
        assert_eq!(doc("a", 4), Some((at(1), "one".into())));
        assert_eq!(doc("a", 5), Some((at(5), "two, read better".into())));
        assert_eq!(doc("a", 10), Some((at(5), "two, read better".into())));
        assert_eq!(store.history(&symbol("a")).unwrap().len(), 2);
        assert_eq!(
            store.edge_at(&calls("a", "b"), at(5)).unwrap(),
            Some(sites(2))
        );
        // What comes and what goes does so at the time of the correction.
        assert_eq!(doc("new", 8), None);
        assert_eq!(doc("new", 9), Some((at(9), "one".into())));
        assert_eq!(doc("gone", 8), Some((at(1), "one".into())));
        assert_eq!(doc("gone", 9), None);
        assert_eq!(store.edge_at(&calls("b", "a"), at(8)).unwrap(), None);
        assert!(store.edge_at(&calls("a", "gone"), at(8)).unwrap().is_some());
        assert_eq!(store.edge_at(&calls("a", "gone"), at(9)).unwrap(), None);
    };
    check(&store);
    // The same correction again says nothing new.
    let again = store.apply(&batch).unwrap();
    assert_eq!((again.nodes.versions(), again.edges.versions()), (0, 0));
    drop(store);
    check(&Store::open(dir.path()).unwrap());
}

#[test]
fn a_write_takes_away_a_property_that_it_leaves_out() {
    let (_dir, store) = pair();
    let mut less = content("a", "");
    less.remove("doc");
    let mut batch = Batch::new(at(10));
    batch.put(symbol("a"), less.clone()).unwrap();
    assert_eq!(store.apply(&batch).unwrap().nodes, tally(0, 1, 0, 0));
    let version = store.get(&symbol("a")).unwrap().unwrap().live().unwrap();
    assert_eq!(version.properties, less);
}

#[test]
fn a_deleted_symbol_stays_searchable_and_is_never_live() {
    let (_dir, store) = pair();
    let receipt = remove(&store, 10, "b");
    assert_eq!(receipt.nodes, tally(0, 0, 1, 0));
    // The call to it goes too, or a walk would answer it as live.
    assert_eq!(receipt.edges, tally(0, 0, 1, 0));
    assert_eq!(store.edge(&calls("a", "b")).unwrap(), None);

    let Some(Found::Deleted(last)) = store.get(&symbol("b")).unwrap() else {
        panic!("want a deleted node");
    };
    assert_eq!(last.since, at(10));
    assert_eq!(last.properties, content("b", "one"));
    assert_eq!(
        doc(store.get_at(&symbol("b"), at(5)).unwrap()).unwrap(),
        "one"
    );
    assert_eq!(remove(&store, 20, "b").nodes, tally(0, 0, 0, 1));
    assert_eq!(remove(&store, 20, "never").nodes, tally(0, 0, 0, 1));
}

#[test]
fn a_symbol_that_returns_goes_on_as_the_same_node() {
    let (_dir, store) = pair();
    remove(&store, 10, "b");
    let nodes = store.totals().nodes;
    assert_eq!(put(&store, 20, "b", "one").nodes, tally(0, 1, 0, 0));
    assert_eq!(store.totals().nodes, nodes);
    let states: Vec<bool> = store
        .history(&symbol("b"))
        .unwrap()
        .into_iter()
        .map(|found| found.live().is_some())
        .collect();
    assert_eq!(states, [true, false, true]);
}

#[test]
fn a_commit_date_that_goes_back_keeps_the_versions_in_order() {
    let (_dir, store) = pair();
    put(&store, 100, "a", "two");
    put(&store, 50, "a", "three");
    let version = store.get(&symbol("a")).unwrap().unwrap().live().unwrap();
    assert_eq!(version.since.micros(), at(100).micros() + 1);
    assert_eq!(
        doc(store.get_at(&symbol("a"), at(100)).unwrap()).unwrap(),
        "two"
    );
}

#[test]
fn a_date_in_the_future_counts_as_now() {
    let (_dir, store) = pair();
    let now = ValidTime::now();
    let mut batch = Batch::new(ValidTime::from_micros(i64::MAX / 2));
    batch.put(symbol("a"), content("a", "two")).unwrap();
    batch.put(symbol("c"), content("c", "one")).unwrap();
    batch.link(calls("c", "a"), Properties::new()).unwrap();
    store.apply(&batch).unwrap();
    for name in ["a", "c"] {
        let version = store.get(&symbol(name)).unwrap().unwrap().live().unwrap();
        assert!(version.since >= now && version.since <= ValidTime::now());
    }
}

#[test]
fn an_edge_changes_ends_and_returns() {
    let (_dir, store) = pair();
    let sites = Properties::from([("sites", Value::from(vec![1_u8, 2]))]);
    let link = |seconds, properties: Option<Properties>| {
        let mut batch = Batch::new(at(seconds));
        match properties {
            Some(properties) => batch.link(calls("a", "b"), properties).unwrap(),
            None => batch.unlink(calls("a", "b")).unwrap(),
        };
        store.apply(&batch).unwrap().edges
    };
    assert_eq!(link(10, Some(sites.clone())), tally(0, 1, 0, 0));
    assert_eq!(link(20, Some(sites.clone())), tally(0, 0, 0, 1));
    assert_eq!(store.edge(&calls("a", "b")).unwrap(), Some(sites.clone()));
    assert_eq!(link(30, None), tally(0, 0, 1, 0));
    assert_eq!(link(40, None), tally(0, 0, 0, 1));
    assert_eq!(store.edge(&calls("a", "b")).unwrap(), None);
    assert_eq!(link(50, Some(sites.clone())), tally(1, 0, 0, 0));
    assert_eq!(store.edge(&calls("a", "b")).unwrap(), Some(sites));
    assert_eq!(store.totals().edges, 1);
}

#[test]
fn an_edge_that_ended_stays_readable_in_the_past() {
    let (_dir, store) = pair();
    remove(&store, 10, "b");
    let callees = |seconds: i64| {
        // Second 0 of these tests is 2023-11-14T22:13:20Z.
        let query = format!(
            "AS OF '2023-11-14T22:13:{}Z' MATCH (a:Symbol {{name: 'a'}})-[:CALLS]->(b) RETURN b",
            20 + seconds
        );
        store.query(&query).unwrap().map(Result::unwrap).count()
    };
    assert_eq!(callees(5), 1);
    assert_eq!(callees(15), 0);
}

#[test]
fn an_edge_that_returns_at_the_same_time_never_overlaps_its_past() {
    let (_dir, store) = pair();
    let write = |sites: Option<u8>| {
        let mut batch = Batch::new(at(0));
        match sites {
            Some(site) => {
                let sites = Properties::from([("sites", Value::from(vec![site]))]);
                batch.link(calls("a", "b"), sites).unwrap()
            }
            None => batch.unlink(calls("a", "b")).unwrap(),
        };
        store.apply(&batch).unwrap();
    };
    // Every batch has the time of the first one.
    for sites in [Some(1), None, Some(2), Some(3), None, Some(4)] {
        write(sites);
    }
    for micros in 0..20 {
        let moment = ValidTime::from_micros(at(0).micros() + micros);
        assert!(store.edge_at(&calls("a", "b"), moment).unwrap().is_some());
    }
    assert_eq!(
        store.edge_at(&calls("a", "b"), at(1)).unwrap(),
        store.edge(&calls("a", "b")).unwrap()
    );
}

#[test]
fn a_new_edge_starts_when_both_ends_are_back() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();
    put(&store, 0, "a", "one");
    put(&store, 0, "b", "one");
    remove(&store, 0, "b");
    put(&store, 0, "b", "one");
    let mut batch = Batch::new(at(0));
    batch.link(calls("a", "b"), Properties::new()).unwrap();
    store.apply(&batch).unwrap();
    for micros in 0..5 {
        let moment = ValidTime::from_micros(at(0).micros() + micros);
        let there = store.edge_at(&calls("a", "b"), moment).unwrap().is_some();
        assert_eq!(there, micros >= 2, "{micros}");
    }
}

#[test]
fn a_change_of_an_end_does_not_move_a_late_edge() {
    let (_dir, store) = pair();
    put(&store, 100, "b", "two");
    let mut batch = Batch::new(at(50));
    batch.link(calls("b", "a"), Properties::new()).unwrap();
    store.apply(&batch).unwrap();
    assert!(store.edge_at(&calls("b", "a"), at(50)).unwrap().is_some());
}

#[test]
fn a_report_stays_with_the_code_that_goes() {
    let (_dir, store) = pair();
    let failure = NodeRef::new(NodeLabel::Failure, "f");
    let about = EdgeRef::new(failure.clone(), EdgeLabel::About, symbol("a"));
    let relation = Properties::from([("relation", Value::from("FAILED_ON"))]);
    let mut batch = Batch::new(at(20));
    batch
        .put(
            failure.clone(),
            Properties::from([("time", Value::from(20))]),
        )
        .unwrap();
    batch.link(about.clone(), relation.clone()).unwrap();
    store.apply(&batch).unwrap();

    // The code goes and comes back. Nobody gives the edge again.
    remove(&store, 30, "a");
    assert_eq!(store.edge(&about).unwrap(), Some(relation.clone()));
    put(&store, 40, "a", "back");
    assert_eq!(store.edge(&about).unwrap(), Some(relation.clone()));

    // A report can name code that is deleted already, but not unknown code.
    remove(&store, 50, "b");
    let mut batch = Batch::new(at(60));
    let second = EdgeRef::new(failure.clone(), EdgeLabel::About, symbol("b"));
    batch.link(second.clone(), relation.clone()).unwrap();
    store.apply(&batch).unwrap();
    assert_eq!(store.edge(&second).unwrap(), Some(relation.clone()));
    let mut batch = Batch::new(at(60));
    let third = EdgeRef::new(failure.clone(), EdgeLabel::About, symbol("nowhere"));
    batch.link(third, relation).unwrap();
    assert!(matches!(
        store.apply(&batch),
        Err(StoreError::MissingEnd { .. })
    ));

    // The edges of a report go with the report.
    let mut batch = Batch::new(at(70));
    batch.remove(failure).unwrap();
    store.apply(&batch).unwrap();
    assert_eq!(store.edge(&about).unwrap(), None);
    assert_eq!(store.edge(&second).unwrap(), None);
}

#[test]
fn one_batch_can_unlink_an_edge_and_remove_its_end() {
    let (_dir, store) = pair();
    let mut batch = Batch::new(at(10));
    batch.remove(symbol("b")).unwrap();
    batch.unlink(calls("a", "b")).unwrap();
    let receipt = store.apply(&batch).unwrap();
    assert_eq!(receipt.edges.deleted, 1);
    assert_eq!(store.totals().edges, 0);
}

#[test]
fn a_call_to_itself_ends_once() {
    let (_dir, store) = pair();
    let mut batch = Batch::new(at(5));
    batch.link(calls("b", "b"), Properties::new()).unwrap();
    store.apply(&batch).unwrap();
    assert_eq!(remove(&store, 10, "b").edges, tally(0, 0, 2, 0));
}

#[test]
fn a_batch_with_an_error_writes_nothing() {
    let (_dir, store) = pair();
    let mut batch = Batch::new(at(10));
    batch.put(symbol("a"), content("a", "two")).unwrap();
    batch.link(calls("a", "gone"), Properties::new()).unwrap();
    let error = store.apply(&batch).unwrap_err();
    assert!(matches!(error, StoreError::MissingEnd { missing, .. } if missing == symbol("gone")));
    assert_eq!(doc(store.get(&symbol("a")).unwrap()).unwrap(), "one");
}

#[test]
fn an_edge_needs_live_ends() {
    let (_dir, store) = pair();
    remove(&store, 10, "b");
    let mut batch = Batch::new(at(20));
    batch.link(calls("a", "b"), Properties::new()).unwrap();
    assert!(matches!(
        store.apply(&batch),
        Err(StoreError::MissingEnd { .. })
    ));
    // The batch that removes the end is no better.
    let mut batch = Batch::new(at(20));
    batch.remove(symbol("a")).unwrap();
    batch.link(calls("a", "a"), Properties::new()).unwrap();
    assert!(matches!(
        store.apply(&batch),
        Err(StoreError::MissingEnd { .. })
    ));
}

#[test]
fn a_fixed_property_never_changes_in_a_life() {
    let (_dir, store) = pair();
    let moved = |name| {
        let mut content = content(name, "one");
        content.insert("path", Value::from("repo/src/other.rs"));
        let mut batch = Batch::new(at(10));
        batch.put(symbol(name), content).unwrap();
        batch
    };
    assert!(matches!(
        store.apply(&moved("a")),
        Err(StoreError::FixedProperty {
            property: "path",
            ..
        })
    ));
    // A deleted node that comes back starts another life.
    remove(&store, 5, "b");
    store.apply(&moved("b")).unwrap();
    let found = store.get(&symbol("b")).unwrap().unwrap().live().unwrap();
    assert_eq!(
        found.properties.get("path"),
        Some(&Value::from("repo/src/other.rs"))
    );
}

#[test]
fn the_schema_refuses_what_it_does_not_have() {
    let mut batch = Batch::new(at(0));
    let with = |name, value| {
        let mut properties = content("a", "one");
        properties.insert(name, value);
        properties
    };
    let unknown = batch.put(symbol("a"), with("color", Value::from("red")));
    assert!(matches!(unknown, Err(StoreError::UnknownProperty { .. })));
    let reserved = batch.put(symbol("a"), with("live", Value::from(true)));
    assert!(matches!(reserved, Err(StoreError::UnknownProperty { .. })));
    let wrong = batch.put(symbol("a"), with("complexity", Value::from("high")));
    assert!(matches!(wrong, Err(StoreError::WrongType { .. })));
    let missing = batch.put(symbol("a"), Properties::new());
    assert!(matches!(missing, Err(StoreError::MissingProperty { .. })));
    let empty = batch.put(NodeRef::new(NodeLabel::Symbol, ""), content("a", "one"));
    assert!(matches!(empty, Err(StoreError::EmptyKey("Symbol"))));

    let guesses = NodeRef::new(NodeLabel::Candidates, "set");
    let guess = EdgeRef::new(symbol("a"), EdgeLabel::Calls, guesses);
    assert!(matches!(
        batch.link(guess, Properties::new()),
        Err(StoreError::WrongEnds(_))
    ));

    batch.put(symbol("a"), content("a", "one")).unwrap();
    assert!(matches!(
        batch.remove(symbol("a")),
        Err(StoreError::NodeTwice(_))
    ));
    batch.link(calls("a", "a"), Properties::new()).unwrap();
    assert!(matches!(
        batch.unlink(calls("a", "a")),
        Err(StoreError::EdgeTwice(_))
    ));
}

#[test]
fn two_labels_can_share_a_key() {
    let (_dir, store) = pair();
    let outside = NodeRef::new(NodeLabel::Outside, "repo:a");
    let mut batch = Batch::new(at(10));
    batch.put(outside.clone(), outside_content("a")).unwrap();
    assert_eq!(store.apply(&batch).unwrap().nodes, tally(1, 0, 0, 0));
    assert!(store.get(&outside).unwrap().is_some());
}

/// The database of the store, past the rules of [`Store`].
fn database(dir: &TempDir) -> AletheiaDB {
    AletheiaDB::with_unified_config(durable_config_for_data_dir(dir.path())).unwrap()
}

fn second_a(database: &AletheiaDB) -> Result<NodeId, aletheiadb::Error> {
    let properties = PropertyMapBuilder::new().insert("key", "repo:a").build();
    database.create_node("Symbol", properties)
}

#[test]
fn the_database_refuses_a_second_node_with_a_key() {
    let (dir, store) = pair();
    store.save().unwrap();
    drop(store);
    let database = database(&dir);
    let mut unique = database.list_unique_constraints();
    unique.sort();
    let mut keys: Vec<_> = NodeLabel::ALL
        .into_iter()
        .map(|label| (label.name().to_owned(), "key".to_owned()))
        .collect();
    keys.sort();
    assert_eq!(unique, keys);
    let error = second_a(&database).unwrap_err().to_string();
    assert!(error.contains("Symbol.key"), "{error}");
}

#[test]
fn a_store_from_before_the_rule_gets_it_when_it_opens() {
    let (dir, store) = pair();
    drop(store);
    let old = database(&dir);
    old.disable_unique_constraint("Symbol", "key").unwrap();
    drop(old);
    drop(Store::open(dir.path()).unwrap());
    assert!(second_a(&database(&dir)).is_err());
}

#[test]
fn a_store_with_two_nodes_for_a_key_does_not_open() {
    let (dir, store) = pair();
    drop(store);
    let broken = database(&dir);
    broken.disable_unique_constraint("Symbol", "key").unwrap();
    second_a(&broken).unwrap();
    drop(broken);
    let error = Store::open(dir.path()).unwrap_err().to_string();
    assert!(error.contains("repo:a"), "{error}");
}

#[test]
fn an_open_writes_no_rule_that_is_there() {
    let (dir, store) = pair();
    drop(store);
    let size = || -> u64 {
        std::fs::read_dir(dir.path().join("wal"))
            .unwrap()
            .map(|file| file.unwrap().metadata().unwrap().len())
            .sum()
    };
    drop(Store::open(dir.path()).unwrap());
    let before = size();
    drop(Store::open(dir.path()).unwrap());
    assert_eq!(size(), before);
}

/// The sizes of the files of the log after 24 writes of 1 MB, with a save after each. The
/// store still has every version after that.
fn log_after_writes(dir: &TempDir) -> Vec<u64> {
    let docs = |turn: i64| format!("{turn:08}").repeat(128 * 1024);
    let store = Store::open(dir.path()).unwrap();
    for turn in 0..24 {
        put(&store, turn, "a", &docs(turn));
        store.save().unwrap();
    }
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(doc(store.get(&symbol("a")).unwrap()).unwrap(), docs(23));
    assert_eq!(store.history(&symbol("a")).unwrap().len(), 24);
    drop(store);
    std::fs::read_dir(dir.path().join("wal"))
        .unwrap()
        .map(|file| file.unwrap().metadata().unwrap().len())
        .collect()
}

#[test]
fn a_new_store_deletes_the_old_files_of_its_log() {
    let dir = TempDir::new().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let files = log_after_writes(&dir);
    // A file is full at 4 MB, and the last write can go past that. The first file stays for
    // the rules in it, and so does one full file beside the open one.
    assert!(files.iter().all(|size| *size < 6 << 20), "{files:?}");
    assert!(files.iter().sum::<u64>() < 16 << 20, "{files:?}");
}

#[test]
fn a_store_from_before_the_small_log_keeps_its_log() {
    let dir = TempDir::new().unwrap();
    drop(Store::open(dir.path()).unwrap());
    std::fs::remove_file(dir.path().join("egregore-small-log")).unwrap();
    let files = log_after_writes(&dir);
    assert!(files.iter().sum::<u64>() > 24 << 20, "{files:?}");
    assert!(!dir.path().join("egregore-small-log").exists());
}

#[test]
fn writes_from_two_threads_make_one_node_per_key() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for name in 0..20 {
                    put(&store, 0, &name.to_string(), "one");
                }
            });
        }
    });
    assert_eq!(store.totals().nodes, 20);
    for name in 0..20 {
        assert_eq!(store.history(&symbol(&name.to_string())).unwrap().len(), 1);
    }
}

#[test]
fn a_query_sees_the_schema_and_uses_its_indexes() {
    let (_dir, store) = pair();
    remove(&store, 10, "b");
    let rows = |aql| store.query(aql).unwrap().map(Result::unwrap).count();
    assert_eq!(rows("MATCH (s:Symbol {name: 'a'}) RETURN s"), 1);
    assert_eq!(rows("MATCH (s:Symbol) RETURN s"), 2);
    assert_eq!(rows("MATCH (s:Symbol {live: true}) RETURN s"), 1);
    assert!(store.query("CREATE (s:Symbol {name: 'c'})").is_err());
}

fn outside(numbers: std::ops::Range<usize>) -> Batch {
    let mut batch = Batch::new(at(0));
    for n in numbers {
        let node = NodeRef::new(NodeLabel::Outside, n.to_string());
        let properties = outside_content("x");
        batch.put(node, properties).unwrap();
    }
    batch
}

/// The default of the database reads the first 50,000 nodes and says nothing
/// about the rest. A transaction holds 50,000 writes, so this takes two.
#[test]
fn a_scan_of_the_past_gives_every_node() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();
    assert!(matches!(
        store.apply(&outside(0..50_001)),
        Err(StoreError::TooLarge { writes: 50_001, .. })
    ));
    assert_eq!(store.totals().nodes, 0);
    store.apply(&outside(0..50_000)).unwrap();
    store.apply(&outside(50_000..50_100)).unwrap();
    let rows = store
        .query("AS OF '2023-11-15T00:00:00Z' MATCH (o:Outside) RETURN o")
        .unwrap();
    assert_eq!(rows.map(Result::unwrap).count(), 50_100);
}

#[test]
fn only_a_new_directory_or_a_store_opens() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("wal"), "old").unwrap();
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::NotAStore(_))
    ));

    let (dir, store) = pair();
    assert!(
        Store::open(dir.path()).is_err(),
        "a second handle must fail"
    );
    drop(store);
    std::fs::write(dir.path().join("egregore-store"), "layout 99\n").unwrap();
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::Layout { found, .. }) if found == "layout 99"
    ));
}

#[test]
fn a_first_start_that_stopped_half_way_starts_again() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("egregore-store.new"), "lay").unwrap();
    std::fs::write(dir.path().join("egregore-small-log"), "").unwrap();
    assert!(Store::open(dir.path()).is_ok());
}

#[test]
fn the_links_of_a_node_are_those_that_are_there_now() {
    let (_dir, store) = pair();
    assert_eq!(store.links(&symbol("a")).unwrap(), [calls("a", "b")]);
    assert_eq!(store.links(&symbol("b")).unwrap(), []);
    assert_eq!(store.links(&symbol("none")).unwrap(), []);
    remove(&store, 1, "b");
    assert_eq!(store.links(&symbol("a")).unwrap(), []);
}

#[test]
fn the_links_of_some_labels_are_those_among_all() {
    let (_dir, store) = pair();
    let other = |label, to| EdgeRef::new(symbol("a"), label, symbol(to));
    let mut batch = Batch::new(at(1));
    batch.put(symbol("c"), content("c", "one")).unwrap();
    for edge in [
        calls("a", "c"),
        other(EdgeLabel::References, "b"),
        other(EdgeLabel::Constructs, "c"),
    ] {
        batch.link(edge, Properties::new()).unwrap();
    }
    store.apply(&batch).unwrap();

    let of = |labels: &[EdgeLabel]| store.links_of(&symbol("a"), labels).unwrap();
    let all = store.links(&symbol("a")).unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(of(&EdgeLabel::ALL), all);
    assert_eq!(of(&[EdgeLabel::Calls]), [calls("a", "b"), calls("a", "c")]);
    // In the order of `links`, whatever the order of the labels.
    let two = [EdgeLabel::References, EdgeLabel::Calls];
    let mut among = all;
    among.retain(|edge| two.contains(&edge.label));
    assert_eq!(of(&two), among);
    assert_eq!(of(&[EdgeLabel::Implements]), []);
    assert_eq!(of(&[]), []);
    let none = store.links_of(&symbol("none"), &two).unwrap();
    assert_eq!(none, []);

    remove(&store, 2, "b");
    let two = store.links_of(&symbol("a"), &two).unwrap();
    assert_eq!(two, [calls("a", "c")]);
}

#[test]
fn a_lookup_by_a_property_leaves_deleted_nodes_out() {
    let (_dir, store) = pair();
    let path = Value::from("repo/src/lib.rs");
    let with = |property| store.with(NodeLabel::Symbol, property, &path).unwrap();
    assert_eq!(with("path"), [symbol("a"), symbol("b")]);
    // A property with no index too.
    let one = Value::from("one");
    let by_doc = store.with(NodeLabel::Symbol, "doc", &one).unwrap();
    assert_eq!(by_doc, with("path"));
    remove(&store, 1, "a");
    assert_eq!(with("path"), [symbol("b")]);
}

#[test]
fn a_preview_says_what_the_write_does_and_writes_nothing() {
    let (_dir, store) = pair();
    let before = store.totals();
    let mut batch = Batch::new(at(1));
    batch.put(symbol("a"), content("a", "two")).unwrap();
    batch.remove(symbol("b")).unwrap();
    let preview = store.preview(&batch).unwrap();
    assert_eq!(store.totals(), before);
    assert_eq!(doc(store.get(&symbol("a")).unwrap()).unwrap(), "one");
    assert_eq!(store.apply(&batch).unwrap(), preview);
    assert_eq!(preview.nodes, tally(0, 1, 1, 0));
    assert_eq!(preview.edges, tally(0, 0, 1, 0));
}

mod reading {
    use aletheia_egregore::engine::store::read::Way;

    use super::*;

    const NAMED: &str = "MATCH (s:Symbol) WHERE s.name = $name RETURN s";
    const LIVE: &str = "MATCH (s:Symbol) WHERE s.live = true RETURN count(s)";

    #[test]
    fn a_question_gives_nodes_and_their_links() {
        let (_dir, store) = pair();
        let found = store.ask(NAMED, &[("name", Value::from("b"))]).unwrap();
        let [b] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert_eq!((b.key(), b.live, b.since), ("repo:b", true, at(0)));
        assert_eq!(b.stored.text("doc"), Some("one"));
        assert_eq!(b.stored.integer("doc"), None, "it is a text");

        let callers = store.arrows(b.id(), Way::In, EdgeLabel::Calls).unwrap();
        assert_eq!(callers.len(), 1);
        let a = store.read_entry(callers[0].other).unwrap();
        assert_eq!(a.node(), symbol("a"));
        assert_eq!(store.degree(a.id(), Way::Out, EdgeLabel::Calls), 1);
        assert_eq!(store.degree(b.id(), Way::Out, EdgeLabel::Calls), 0);
    }

    #[test]
    fn a_deleted_node_is_found_and_says_so() {
        let (_dir, store) = pair();
        remove(&store, 5, "b");
        let found = store.ask(NAMED, &[("name", Value::from("b"))]).unwrap();
        assert_eq!(found.len(), 1);
        assert!(!found[0].live);
        assert_eq!(store.versions(found[0].id()).unwrap(), 2);
        assert_eq!(store.count(LIVE, &[]).unwrap(), 1);
        let past = store.entry_at(&symbol("b"), at(3), None).unwrap().unwrap();
        assert!(past.live);
        // Its link ended with it.
        let callers = |at| {
            let arrows = store.arrows_at(found[0].id(), Way::In, EdgeLabel::Calls, at);
            arrows.unwrap().len()
        };
        assert_eq!((callers(at(3)), callers(at(5))), (1, 0));
        let other = store.arrows_at(found[0].id(), Way::In, EdgeLabel::Contains, at(3));
        assert!(other.unwrap().is_empty());
        assert!(
            store
                .entry_at(&symbol("b"), at(-1), None)
                .unwrap()
                .is_none()
        );
        assert!(store.entry(&symbol("nobody")).unwrap().is_none());
    }

    #[test]
    fn a_plan_says_which_index_a_question_uses() {
        let (_dir, store) = pair();
        let named = store.explain(NAMED, &[("name", Value::from("b"))]).unwrap();
        let live = store.explain(LIVE, &[]).unwrap();
        assert!(named.contains("PropertyScan"), "{named}");
        assert!(named.contains("key=name"), "{named}");
        assert!(live.contains("key=live"), "{live}");
    }

    #[test]
    fn a_question_that_returns_no_node_is_an_error() {
        let (_dir, store) = pair();
        assert!(matches!(
            store.ask(LIVE, &[]),
            Err(StoreError::WrongAnswer(_))
        ));
        assert!(matches!(
            store.count("MATCH (s:Symbol) RETURN s", &[]),
            Err(StoreError::WrongAnswer(_))
        ));
    }
}

#[test]
fn a_batch_can_hold_reports_of_many_moments() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut batch = Batch::new(at(10));
    batch.put(symbol("a"), content("a", "one")).unwrap();
    batch.put(symbol("b"), content("b", "one")).unwrap();
    batch.date(symbol("b"), at(20));
    batch.link(calls("a", "b"), Properties::new()).unwrap();
    store.apply(&batch).unwrap();
    let there = |name, seconds| {
        let found = store.get_at(&symbol(name), at(seconds)).unwrap();
        doc(found).is_some()
    };
    assert!(there("a", 10) && !there("b", 19) && there("b", 20));
    let call = |seconds| store.edge_at(&calls("a", "b"), at(seconds)).unwrap();
    assert_eq!((call(19), call(20)), (None, Some(Properties::new())));

    // A node that goes takes its edges at its own time.
    let mut batch = Batch::new(at(30));
    batch.put(symbol("a"), content("a", "two")).unwrap();
    batch.remove(symbol("b")).unwrap();
    batch.date(symbol("b"), at(40));
    store.apply(&batch).unwrap();
    assert_eq!((call(39), call(40)), (Some(Properties::new()), None));
}
