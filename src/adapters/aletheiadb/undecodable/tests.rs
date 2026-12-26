use super::*;
use crate::{
    adapters::{GraphSink, ingest_records},
    ir::{EdgeLabel, GraphRecord, NodeKind, SCHEMA_VERSION},
};

const KEPT: &str = "codegraph:v12:kept";
const TARGET: &str = "codegraph:v12:target";
const EDGE: &str = "codegraph:v12:edge";
const DELETED: &str = "codegraph:v12:deleted";
const TOMBSTONE: &str = "codegraph:v12:tombstone";

fn node(id: &str) -> GraphRecord {
    GraphRecord::node(
        id.to_owned(),
        NodeKind::File,
        Some("src/lib.rs".to_owned()),
        None,
        Some("lib.rs".to_owned()),
        "File src/lib.rs".to_owned(),
    )
}

fn edge() -> GraphRecord {
    let mut edge = GraphRecord::edge(
        EdgeLabel::Imports,
        KEPT.to_owned(),
        TARGET.to_owned(),
        None,
        "kept imports target".to_owned(),
    );
    if let GraphRecord::Edge { id, .. } = &mut edge {
        EDGE.clone_into(id);
    }
    edge
}

fn tombstone() -> GraphRecord {
    GraphRecord::Tombstone {
        id: TOMBSTONE.to_owned(),
        schema_version: SCHEMA_VERSION,
        deleted_id: DELETED.to_owned(),
        summary: "deleted".to_owned(),
        producer: None,
    }
}

fn records() -> Vec<GraphRecord> {
    vec![node(KEPT), node(TARGET), node(DELETED), edge(), tombstone()]
}

fn store(temp: &tempfile::TempDir) -> EmbeddedAletheiaSink {
    let mut sink = EmbeddedAletheiaSink::open(temp.path()).expect("store opens");
    let report = ingest_records(&records(), &mut sink);
    assert_eq!(report.failed, 0, "{report:?}");
    sink
}

fn set_node(sink: &EmbeddedAletheiaSink, node_id: NodeId, key: &str, value: &str) {
    let properties = ::aletheiadb::PropertyMapBuilder::new()
        .insert(key, value)
        .build();
    sink.db
        .write(|tx| tx.update_node(node_id, properties))
        .expect("damage node");
}

fn node_id(sink: &EmbeddedAletheiaSink, record_id: &str) -> NodeId {
    sink.node_lookup
        .latest_node(record_id)
        .or_else(|| sink.tombstone_ids.get(record_id).copied())
        .expect("node is stored")
}

fn read_ids(sink: &EmbeddedAletheiaSink) -> Vec<String> {
    let mut ids: Vec<String> = sink
        .read_all_records()
        .expect("store reads")
        .iter()
        .map(|record| record.id().to_owned())
        .collect();
    ids.sort();
    ids
}

#[test]
fn a_readable_store_scans_clean_and_is_not_changed() {
    let temp = tempfile::tempdir().expect("temp dir");
    drop(store(&temp));

    let report = repair_stored_records(temp.path()).expect("repair runs");

    assert_eq!(report.scan.undecodable, []);
    assert_eq!(
        (report.scan.scanned_nodes, report.scan.scanned_edges),
        (4, 1)
    );
    assert!(!report.mutated);
}

#[test]
fn a_damaged_node_is_retired_and_its_source_restores_it() {
    let temp = tempfile::tempdir().expect("temp dir");
    let sink = store(&temp);
    let damaged = node_id(&sink, TARGET);
    set_node(&sink, damaged, "producer_json", "91");
    let error = sink
        .read_all_records()
        .expect_err("one record fails")
        .to_string();
    assert!(error.contains(TARGET), "{error}");
    assert!(error.contains("domain codegraph"), "{error}");
    assert!(error.contains("eg repair run"), "{error}");
    drop(sink);

    let scan = scan_stored_records(temp.path()).expect("scan runs");
    assert_eq!(
        scan.undecodable,
        [UndecodableRecord {
            record_type: StoredRecordType::Node,
            storage_id: damaged.as_u64(),
            record_id: Some(TARGET.to_owned()),
            domain: Some("codegraph"),
            reason: UndecodableReason::UndecodableProperty,
            property: Some("producer_json".to_owned()),
            action: RecordRepairAction::Retire,
        }]
    );
    assert_eq!(scan.attached_edges, 1);

    let report = repair_stored_records(temp.path()).expect("repair runs");
    assert_eq!(report.scan, scan);
    let after = report.post_scan.expect("the store is read again");
    assert_eq!(after.undecodable, []);
    assert_eq!((after.scanned_nodes, after.scanned_edges), (3, 0));

    let mut sink = EmbeddedAletheiaSink::open(temp.path()).expect("store opens");
    assert_eq!(read_ids(&sink), [KEPT, TOMBSTONE]);
    let report = ingest_records(&[node(TARGET), edge()], &mut sink);
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(read_ids(&sink), [EDGE, KEPT, TARGET, TOMBSTONE]);
}

#[test]
fn a_damaged_edge_is_retired_alone() {
    let temp = tempfile::tempdir().expect("temp dir");
    let sink = store(&temp);
    let edge_id = sink.edge_ids_by_record.get(EDGE).expect("stored edge")[0];
    let properties = ::aletheiadb::PropertyMapBuilder::new()
        .insert("label", "some stored text")
        .build();
    sink.db
        .write(|tx| tx.update_edge(edge_id, properties))
        .expect("damage edge");
    drop(sink);

    let report = repair_stored_records(temp.path()).expect("repair runs");

    assert_eq!(report.scan.undecodable.len(), 1);
    assert_eq!(
        report.scan.undecodable[0].record_type,
        StoredRecordType::Edge
    );
    assert_eq!(
        report.scan.undecodable[0].property.as_deref(),
        Some("label")
    );
    let after = report.post_scan.expect("the store is read again");
    assert_eq!((after.scanned_nodes, after.scanned_edges), (4, 0));
}

/// Both ends of the edge and the edge itself go, in one transaction.
#[test]
fn two_damaged_nodes_and_their_damaged_edge_are_retired_together() {
    let temp = tempfile::tempdir().expect("temp dir");
    let sink = store(&temp);
    for id in [KEPT, TARGET] {
        set_node(&sink, node_id(&sink, id), "producer_json", "91");
    }
    let properties = ::aletheiadb::PropertyMapBuilder::new()
        .insert("producer_json", "91")
        .build();
    sink.db
        .write(|tx| {
            tx.update_edge(
                sink.edge_ids_by_record.get(EDGE).expect("stored edge")[0],
                properties,
            )
        })
        .expect("damage edge");
    drop(sink);

    let report = repair_stored_records(temp.path()).expect("repair runs");

    assert_eq!(report.scan.undecodable.len(), 3);
    assert_eq!(report.scan.attached_edges, 0);
    let after = report.post_scan.expect("the store is read again");
    assert_eq!(after.undecodable, []);
    assert_eq!((after.scanned_nodes, after.scanned_edges), (2, 0));
}

/// Retiring a tombstone would bring back what it deleted.
#[test]
fn a_tombstone_with_a_damaged_producer_still_deletes_after_the_repair() {
    let temp = tempfile::tempdir().expect("temp dir");
    let sink = store(&temp);
    set_node(&sink, node_id(&sink, TOMBSTONE), "producer_json", "91");
    drop(sink);

    let report = repair_stored_records(temp.path()).expect("repair runs");

    assert_eq!(
        report.scan.undecodable[0].action,
        RecordRepairAction::RewriteTombstone
    );
    assert_eq!(report.post_scan.expect("read again").undecodable, []);
    let sink = EmbeddedAletheiaSink::open(temp.path()).expect("store opens");
    assert_eq!(read_ids(&sink), [EDGE, KEPT, TARGET, TOMBSTONE]);
}

/// The rewrite keeps the tombstone's write position, so a record that was written again
/// after its deletion stays live.
#[test]
fn a_rewritten_tombstone_does_not_delete_a_later_write() {
    let temp = tempfile::tempdir().expect("temp dir");
    let mut sink = store(&temp);
    sink.write_record(&node(DELETED))
        .expect("record is revived");
    set_node(&sink, node_id(&sink, TOMBSTONE), "producer_json", "91");
    drop(sink);

    repair_stored_records(temp.path()).expect("repair runs");

    let sink = EmbeddedAletheiaSink::open(temp.path()).expect("store opens");
    assert!(read_ids(&sink).contains(&DELETED.to_owned()));
}

#[test]
fn a_garbled_record_id_is_not_repeated() {
    let temp = tempfile::tempdir().expect("temp dir");
    let sink = store(&temp);
    let damaged = node_id(&sink, TARGET);
    set_node(&sink, damaged, "codegraph_id", "private stored text");
    set_node(&sink, damaged, "producer_json", "91");
    drop(sink);

    let sink = EmbeddedAletheiaSink::open(temp.path()).expect("store opens");
    let error = sink
        .read_all_records()
        .expect_err("one record fails")
        .to_string();
    assert!(!error.contains("private"), "{error}");
    assert!(
        error.contains(&format!("stored node {}", damaged.as_u64())),
        "{error}"
    );
    drop(sink);

    let scan = scan_stored_records(temp.path()).expect("scan runs");
    assert_eq!(scan.undecodable.len(), 1);
    assert_eq!(scan.undecodable[0].record_id, None);
    assert_eq!(scan.undecodable[0].domain, None);
}

/// An open refuses a store whose history chain does not decode, so the scan
/// must not need one.
#[test]
fn a_record_that_blocks_the_open_is_still_found_and_retired() {
    let temp = tempfile::tempdir().expect("temp dir");
    let sink = store(&temp);
    let damaged = node_id(&sink, TARGET);
    for (key, value) in [
        ("git_commit", "abc"),
        ("valid_time", "not a time"),
        ("observed_at", "not a time"),
    ] {
        set_node(&sink, damaged, key, value);
    }
    drop(sink);
    let Err(error) = EmbeddedAletheiaSink::open(temp.path()) else {
        panic!("the damaged record must block the open");
    };
    assert!(error.to_string().contains("stored node"), "{error}");

    let report = repair_stored_records(temp.path()).expect("repair runs");

    assert_eq!(report.scan.undecodable.len(), 1);
    EmbeddedAletheiaSink::open(temp.path()).expect("the repaired store opens");
}

#[test]
fn entities_that_egregore_did_not_write_and_newer_records_stay() {
    let temp = tempfile::tempdir().expect("temp dir");
    let sink = store(&temp);
    sink.db
        .create_node(
            "Person",
            ::aletheiadb::PropertyMapBuilder::new()
                .insert("name", "Ada")
                .build(),
        )
        .expect("foreign node");
    let newer = ::aletheiadb::PropertyMapBuilder::new()
        .insert("schema_version", i64::from(SCHEMA_VERSION) + 1)
        .insert("kind", "KindOfALaterBuild")
        .build();
    let target = node_id(&sink, TARGET);
    sink.db
        .write(|tx| tx.update_node(target, newer))
        .expect("newer record");
    drop(sink);

    let report = repair_stored_records(temp.path()).expect("repair runs");

    assert_eq!(report.scan.undecodable, []);
    assert_eq!(report.scan.foreign_entities, 1);
    assert_eq!(report.scan.unknown_versions, 1);
    assert!(!report.mutated);
}

/// Deleting the damaged node would delete the edge with it, and no ingest
/// brings that edge back.
#[test]
fn a_damaged_node_with_a_protected_edge_is_kept() {
    let foreign = ::aletheiadb::PropertyMapBuilder::new()
        .insert("since", "2020")
        .build();
    let newer = super::super::base_properties(
        "codegraph:v12:newer",
        "edge",
        SCHEMA_VERSION + 1,
        "of a later build",
    )
    .insert("label", "LABEL_OF_A_LATER_BUILD")
    .build();
    for properties in [foreign, newer] {
        let temp = tempfile::tempdir().expect("temp dir");
        let sink = store(&temp);
        let (kept, target) = (node_id(&sink, KEPT), node_id(&sink, TARGET));
        sink.db
            .create_edge(kept, target, "KNOWS", properties)
            .expect("protected edge");
        set_node(&sink, target, "producer_json", "91");
        drop(sink);

        let report = repair_stored_records(temp.path()).expect("repair runs");

        assert_eq!(
            report.scan.undecodable[0].action,
            RecordRepairAction::KeepProtectedEdge
        );
        assert_eq!(report.scan.attached_edges, 0);
        assert!(!report.mutated);
        let after = scan_stored_records(temp.path()).expect("scan runs");
        assert_eq!((after.scanned_nodes, after.scanned_edges), (4, 2));
    }
}

/// An edge's deletion is ordered by write sequence alone, so a tombstone
/// without a readable one no longer deletes the edge.
#[test]
fn a_tombstone_of_an_edge_with_a_damaged_sequence_still_deletes_after_the_repair() {
    let seqs: [::aletheiadb::PropertyValue; 2] = [7_i64.into(), "some stored text".into()];
    for seq in seqs {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut sink = store(&temp);
        let id = "codegraph:v12:edge-tombstone";
        let mut deletion = tombstone();
        if let GraphRecord::Tombstone {
            id: own,
            deleted_id,
            ..
        } = &mut deletion
        {
            id.clone_into(own);
            EDGE.clone_into(deleted_id);
        }
        sink.write_record(&deletion).expect("edge is deleted");
        let damage = ::aletheiadb::PropertyMapBuilder::new()
            .insert("egregore_seq", seq)
            .build();
        let damaged = node_id(&sink, id);
        sink.db
            .write(|tx| tx.update_node(damaged, damage))
            .expect("damage the sequence");
        drop(sink);

        let report = repair_stored_records(temp.path()).expect("repair runs");

        assert_eq!(
            report.scan.undecodable[0].action,
            RecordRepairAction::RewriteTombstone
        );
        let mut sink = EmbeddedAletheiaSink::open(temp.path()).expect("store opens");
        assert!(!read_ids(&sink).contains(&EDGE.to_owned()));
        sink.write_record(&edge()).expect("edge is written again");
        assert!(read_ids(&sink).contains(&EDGE.to_owned()));
    }
}

/// Only the lookup-index rebuild of an open reads the write sequence.
#[test]
fn a_write_sequence_that_blocks_the_open_is_found_and_repaired() {
    let damage = || {
        ::aletheiadb::PropertyMapBuilder::new()
            .insert("egregore_seq", 7_i64)
            .build()
    };
    for record_id in [TARGET, TOMBSTONE, EDGE] {
        let temp = tempfile::tempdir().expect("temp dir");
        let sink = store(&temp);
        sink.db
            .write(|tx| {
                if record_id == EDGE {
                    tx.update_edge(
                        sink.edge_ids_by_record.get(EDGE).expect("stored edge")[0],
                        damage(),
                    )
                } else {
                    tx.update_node(node_id(&sink, record_id), damage())
                }
            })
            .expect("damage the record");
        drop(sink);
        assert!(EmbeddedAletheiaSink::open(temp.path()).is_err());

        let report = repair_stored_records(temp.path()).expect("repair runs");

        assert_eq!(report.scan.undecodable.len(), 1, "{record_id}");
        assert_eq!(
            report.scan.undecodable[0].property.as_deref(),
            Some("egregore_seq")
        );
        let sink = EmbeddedAletheiaSink::open(temp.path()).expect("the repaired store opens");
        assert!(
            !read_ids(&sink).contains(&DELETED.to_owned()),
            "{record_id}"
        );
    }
}

#[test]
fn a_store_with_a_live_writer_is_refused() {
    let temp = tempfile::tempdir().expect("temp dir");
    let _writer = store(&temp);

    let error = repair_stored_records(temp.path()).expect_err("the lease is held");

    assert!(matches!(error, AdapterError::Contended { .. }), "{error}");
}

#[test]
fn a_failed_property_is_named_without_its_value() {
    for (message, property) in [
        (
            "producer_json invalid: expected value",
            Some("producer_json"),
        ),
        ("turn_index parse error: invalid digit", Some("turn_index")),
        ("missing embedded string property summary", Some("summary")),
        ("embedded property name is not a string", Some("name")),
        ("unknown embedded node kind secret", Some("kind")),
        ("unknown embedded edge label secret", Some("label")),
        ("embedded node codegraph_id mismatch: secret", None),
        ("Secret invalid", None),
    ] {
        assert_eq!(failed_property(message).as_deref(), property, "{message}");
    }
}

/// History reads need every version of an entity, not only the newest.
#[test]
fn a_damaged_older_version_is_found() {
    let temp = tempfile::tempdir().expect("temp dir");
    let sink = store(&temp);
    let id = node_id(&sink, KEPT);
    let properties = |kind: &str| {
        ::aletheiadb::PropertyMapBuilder::new()
            .insert(super::super::versions::LINE_PROPERTY, 0_i64)
            .insert("kind", kind)
            .build()
    };
    let kind = sink
        .db
        .get_node(id)
        .expect("node")
        .get_property("kind")
        .and_then(PropertyValue::as_str)
        .expect("kind")
        .to_owned();
    for kind in ["no such kind", &kind] {
        sink.db
            .write(|tx| tx.update_node(id, properties(kind)))
            .expect("a version");
    }
    let scan = sink.scan_undecodable().expect("scan");
    assert_eq!(scan.undecodable.len(), 1, "{scan:?}");
    assert_eq!(scan.undecodable[0].record_id.as_deref(), Some(KEPT));
    assert_eq!(scan.undecodable[0].property.as_deref(), Some("kind"));
}
