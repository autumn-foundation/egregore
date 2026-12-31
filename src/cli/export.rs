use super::*;
#[cfg(feature = "embedded-aletheiadb")]
use crate::adapters::{StoredVersion, StoredVersionBody, StoredVersionClass};

/// Exports every persisted graph record from an embedded store as canonical
/// newline-delimited JSON (issue #155) — the inverse of `eg ingest`, distinct
/// from the issue #68 evidence bundle.
///
/// Reads the store directly (no daemon, no network, no embeddings) and writes
/// the full record set — nodes, edges, valid-time tombstones, diagnostics,
/// superseded versions, and unknown-version records — across every domain, in
/// the exact record shapes `eg scan` / `eg ingest` emit.
pub(crate) fn export(data_dir: &Path, out: &Path) -> Result<()> {
    export_embedded_store(data_dir, out)
}

/// Exports an embedded `--data-dir` store to canonical JSONL (issue #155).
///
/// Read surface. Export reads the same physical inventory
/// `eg inspect --data-dir` uses — `EmbeddedAletheiaSink::stored_versions`,
/// through the throwaway read-only store copy `readonly_audit_store` makes — so
/// the record set is identical to inspect's by construction: no temporal
/// deduplication, tombstones and superseded versions included, unknown
/// `(domain, kind, schema_version)` tuples preserved.
///
/// Suppression. The privacy departure from the raw physical inventory: a
/// record hidden by a transaction-time `eg forget` retraction (issue #231) OR an
/// `eg forget-repo` eviction (issue #248) is never re-emitted — re-exporting its
/// body would resurface exactly the bytes those commands hid, a redaction /
/// eviction leak. Suppression is identified by a `Retraction` event node
/// (`source_handle` names the target; both #231 and #248 reuse it) and the
/// deterministic retraction (`retraction_tombstone_id`) / eviction
/// (`eviction_tombstone_id`) tombstones; the suppressed ORIGINAL is dropped while
/// the audit trail — the event nodes and the `Tombstone`s — is preserved. In
/// addition, any SURVIVING edge whose source or target endpoint is a suppressed
/// id is dropped (the JSONL analog of the serving read's liveness gate), so no
/// live edge strands on a vanished node — this covers intra-evicted-repo edges
/// and surviving cross-repo citations into evicted records. The result
/// round-trips `eg validate` clean. Valid-time tombstones from history replay
/// carry none of these signals and are kept (a legitimate historical fact that
/// must round-trip). Every physical version of a suppressed stable ID is dropped
/// (fail-closed on privacy), so a forget-then-re-observe log signature is
/// over-suppressed rather than leaked.
///
/// Order (issue #713). Edges, then nodes, then tombstones, each by record ID,
/// and the versions of one ID in write order, so the last one is the current
/// one for every reader and for `eg ingest`. A tombstone always follows the
/// nodes and edges, so one that a later write of its target supersedes is left
/// out: written, it would delete the live record. The output carries no
/// sequence number, header, manifest, run id, or timestamp, so repeated
/// exports of an unchanged store are byte-identical.
///
/// The read is strictly read-only (the throwaway copy is never re-persisted to
/// the original), the store is fully read before the output file is written (a
/// mid-read failure leaves no partial file), and a missing / empty / non-store
/// `--data-dir` fails with a diagnostic naming the path before any write.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn export_embedded_store(data_dir: &Path, out: &Path) -> Result<()> {
    if let Some(read) = super::engine_read::selected(data_dir) {
        return export_new_store(read.load(data_dir, false)?.0, out);
    }
    // Validate BEFORE opening the engine or touching the output file: a missing,
    // empty, or unreadable data dir fails naming the path and writes nothing.
    validate_existing_embedded_store(data_dir)?;

    let (store_root, _readonly_guard) = readonly_audit_store(data_dir)?;
    let sink = EmbeddedAletheiaSink::open_private_copy(&store_root)
        .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
    let mut versions = sink.stored_versions().map_err(|error| {
        anyhow::anyhow!(
            "failed to read embedded store {} for export: {error}",
            data_dir.display()
        )
    })?;

    // A store directory can hold engine index/runtime files while containing
    // zero Egregore records (empty ingest, or a non-Egregore AletheiaDB dir).
    // That is a wrong-store diagnostic naming the path, never a valid empty
    // export (mirrors `eg inspect --data-dir`, issue #125). Guard before writing.
    if versions.is_empty() {
        // Issue #54: for an encrypted store, zero readable records after a
        // successful open means the key did not decrypt the data (wrong key,
        // or the key file changed since creation). Refuse with the
        // machine-readable key-error code rather than the generic
        // wrong-store diagnostic.
        #[cfg(feature = "embedded-aletheiadb")]
        if let Ok(resolved) = crate::encrypted_store::resolve_encryption_config(data_dir)
            && let (crate::encrypted_store::StorageMode::Encrypted, Some(descriptor)) =
                (resolved.mode, resolved.key_source)
        {
            let err = crate::encrypted_store::classify_encrypted_open_error(
                data_dir,
                &descriptor,
                "decryption produced no readable records",
            );
            anyhow::bail!("{err}");
        }
        anyhow::bail!(
            "error: embedded store at {} contains no Egregore records - \
             run `eg ingest --adapter embedded --data-dir <path>` first",
            data_dir.display()
        );
    }

    let suppressed = suppressed_record_ids(&versions);
    versions.retain(|version| is_exported(version, &suppressed));
    sort_for_file(&mut versions);
    drop_repeated_edge_versions(&mut versions);

    let mut lines: Vec<String> = Vec::with_capacity(versions.len());
    // A record of an unknown version that could not be rebuilt from its stored
    // properties (only reachable by raw injection, never by `eg ingest`) is
    // reported on stderr, never silently dropped.
    let mut unreconstructable: Vec<String> = Vec::new();
    for version in versions {
        match version.body {
            StoredVersionBody::Known(record) => lines.push(
                serde_json::to_string(&record)
                    .with_context(|| format!("failed to serialize record {}", record.id()))?,
            ),
            StoredVersionBody::Unknown(unknown) => match unknown.raw_line {
                Some(line) => lines.push(line),
                None => unreconstructable.push(format!(
                    "{}:{}:{}",
                    unknown.version.domain, unknown.version.kind, unknown.version.version
                )),
            },
        }
    }

    let content = format!("{}\n", lines.join("\n"));

    // Full read completed; only now write, so a mid-read error never leaves a
    // partial output file.
    fs::write(out, &content)
        .with_context(|| format!("failed to write export to {}", out.display()))?;

    if !unreconstructable.is_empty() {
        unreconstructable.sort_unstable();
        for tuple in &unreconstructable {
            eprintln!(
                "warning: skipped unknown-version record that could not be \
                 reconstructed from stored properties ({tuple})"
            );
        }
    }

    println!("exported {} records to {}", lines.len(), out.display());
    Ok(())
}

/// Writes what a new store holds: the commits, the code of now and the reports.
/// What somebody forgot stays out, as in the export of an old store.
#[cfg(feature = "embedded-aletheiadb")]
fn export_new_store(mut records: Vec<GraphRecord>, out: &Path) -> Result<()> {
    let forgotten = super::engine_forget::forgotten_ids(&records)?;
    records.retain(|record| is_shown(record, &forgotten));
    let class = |record: &GraphRecord| match record {
        GraphRecord::Edge { .. } => 0,
        GraphRecord::Node { .. } => 1,
        GraphRecord::Tombstone { .. } => 2,
    };
    // The versions of one ID keep their order, and the last one is current.
    records.sort_by(|a, b| (class(a), a.id()).cmp(&(class(b), b.id())));
    let mut content = String::new();
    let mut last = String::new();
    let mut count = 0_usize;
    for record in &records {
        let line = serde_json::to_string(record)
            .with_context(|| format!("failed to serialize record {}", record.id()))?;
        if line != last {
            content.push_str(&line);
            content.push('\n');
            count += 1;
            last = line;
        }
    }
    fs::write(out, &content)
        .with_context(|| format!("failed to write export to {}", out.display()))?;
    println!("exported {count} records to {}", out.display());
    Ok(())
}

/// Whether export writes `version`, given the IDs that `eg forget` and
/// `eg forget-repo` hid.
#[cfg(feature = "embedded-aletheiadb")]
fn is_exported(version: &StoredVersion, suppressed: &std::collections::BTreeSet<String>) -> bool {
    if let Some(deleted_id) = &version.superseded_deletion_of {
        // The target of a retraction stays out of the export even when a later
        // write revived it, so the tombstone stays as its audit trail.
        return suppressed.contains(deleted_id);
    }
    let StoredVersionBody::Known(record) = &version.body else {
        return true;
    };
    is_shown(record, suppressed)
}

/// Whether neither the record nor an end of it is suppressed.
#[cfg(feature = "embedded-aletheiadb")]
fn is_shown(record: &GraphRecord, suppressed: &std::collections::BTreeSet<String>) -> bool {
    if suppressed.contains(record.id()) {
        return false;
    }
    // An edge into a suppressed record would strand on a vanished node and
    // fail `eg validate`.
    !matches!(
        record,
        GraphRecord::Edge { source, target, .. }
            if suppressed.contains(source) || suppressed.contains(target)
    )
}

/// Puts `versions` in file order: by class, then ID, then write order.
///
/// A `scan-history` replay stores a record only at the commits that changed
/// it, so "the replay came after this working-tree version" can show in the
/// store without any commit version of the record that says so. The file has
/// no write order across IDs, so it says it within the ID: the unstamped
/// versions stand after the commit versions when the store reads the newest
/// one as newer, and before them otherwise.
#[cfg(feature = "embedded-aletheiadb")]
fn sort_for_file(versions: &mut [StoredVersion]) {
    let stamped = |version: &StoredVersion| match &version.body {
        StoredVersionBody::Known(record) => record.temporal().is_some(),
        StoredVersionBody::Unknown(_) => false,
    };
    versions.sort_by(|left, right| {
        (left.class, &left.record_id, left.write_order).cmp(&(
            right.class,
            &right.record_id,
            right.write_order,
        ))
    });
    let same_id = |left: &StoredVersion, right: &StoredVersion| {
        left.class == right.class && left.record_id == right.record_id
    };
    let is_mixed = |group: &[StoredVersion]| {
        group.iter().any(stamped) && group.iter().any(|version| !stamped(version))
    };
    if !versions.chunk_by(same_id).any(is_mixed) {
        return;
    }

    // Whether the store reads the unstamped version of an ID as its newest:
    // the order of a store read, rebuilt from the versions at hand. A read of
    // the store itself would refuse a record of an unknown schema version. The
    // head view holds the newest commit version of every ID: enough here.
    let deleted: std::collections::HashSet<&str> = versions
        .iter()
        .filter(|version| version.superseded_deletion_of.is_none())
        .filter_map(|version| match &version.body {
            StoredVersionBody::Known(record) => match record.as_ref() {
                GraphRecord::Tombstone { deleted_id, .. } => Some(deleted_id.as_str()),
                GraphRecord::Node { .. } | GraphRecord::Edge { .. } => None,
            },
            StoredVersionBody::Unknown(_) => None,
        })
        .collect();
    let mut written: Vec<(bool, (u64, u64), &GraphRecord)> = versions
        .iter()
        .filter_map(|version| match &version.body {
            StoredVersionBody::Known(record) => Some((
                version.class == StoredVersionClass::Edge,
                version.write_order,
                record.as_ref(),
            )),
            StoredVersionBody::Unknown(_) => None,
        })
        .filter(|(_, _, record)| record.temporal().is_some() || !deleted.contains(record.id()))
        .collect();
    written.sort_by_key(|&(is_edge, order, _)| (is_edge, order));
    let written: Vec<GraphRecord> = written
        .into_iter()
        .map(|(_, _, record)| record.clone())
        .collect();
    let mut unstamped_is_newest = std::collections::HashMap::new();
    for record in crate::history_delta::materialize_in_store_order_with(
        written,
        &crate::history_delta::HistoryView::Head,
    ) {
        let class = match &record {
            GraphRecord::Node { .. } => StoredVersionClass::Node,
            GraphRecord::Edge { .. } => StoredVersionClass::Edge,
            GraphRecord::Tombstone { .. } => continue,
        };
        let key = (class, record.id().to_owned());
        if record.temporal().is_none() {
            unstamped_is_newest.insert(key, true);
        } else if let Some(newest) = unstamped_is_newest.get_mut(&key) {
            *newest = false;
        }
    }
    for group in versions.chunk_by_mut(same_id) {
        if !is_mixed(group) {
            continue;
        }
        // An unstamped version under an active tombstone is not in that read.
        // It only shows as the last version of deleted code, so it stays last.
        let last = unstamped_is_newest
            .get(&(group[0].class, group[0].record_id.clone()))
            .copied()
            .unwrap_or(true);
        group.sort_by_key(|version| stamped(version) != last);
    }
}

/// Drops an edge version that a later version of the same edge repeats.
///
/// Ingest skips an edge that equals any stored version of its ID, not only the
/// newest one. With `A, B, A` in the file it would skip the second `A` and
/// leave `B` current. `versions` holds the versions of one ID together, in
/// write order.
#[cfg(feature = "embedded-aletheiadb")]
fn drop_repeated_edge_versions(versions: &mut Vec<StoredVersion>) {
    let mut keep = vec![true; versions.len()];
    let mut end = versions.len();
    while end > 0 {
        let id = &versions[end - 1].record_id;
        let class = versions[end - 1].class;
        let start = versions[..end]
            .iter()
            .rposition(|version| version.class != class || version.record_id != *id)
            .map_or(0, |before| before + 1);
        if class == StoredVersionClass::Edge && end - start > 1 {
            let mut later = std::collections::HashSet::new();
            for index in (start..end).rev() {
                if let StoredVersionBody::Known(record) = &versions[index].body {
                    let form = serde_json::to_string(&record.convergence_form());
                    keep[index] = form.map_or(true, |form| later.insert(form));
                }
            }
        }
        end = start;
    }
    let mut keep = keep.into_iter();
    versions.retain(|_| keep.next().unwrap_or(true));
}

/// Collects the stable IDs of records suppressed by an active transaction-time
/// retraction (`eg forget`, issue #231) OR eviction (`eg forget-repo`,
/// issue #248), so export never re-emits a body those commands hid.
///
/// This is the JSONL analog of the serving read's liveness gate: a record
/// hidden by a current tombstone is not re-surfaced, and (at the callsite) any
/// surviving edge touching a suppressed id is dropped — so the export stays
/// re-ingestable and round-trips `eg validate` clean while preserving the audit
/// trail (the `Retraction` / eviction event nodes and the tombstones
/// themselves, whose own IDs are never in the suppressed set).
///
/// Signals, unioned so a partially-written retraction/eviction (event without
/// tombstone, or vice versa) still fails closed:
///
/// * a `Retraction` event node whose `source_handle` names the retracted /
///   evicted record (both #231 and #248 reuse `NodeKind::Retraction`),
/// * a retraction tombstone, recognized by its deterministic
///   [`crate::forget::retraction_tombstone_id`] identity over its `deleted_id`
///   (issue #231), and
/// * an eviction tombstone, recognized by its deterministic
///   [`crate::repo_evict::eviction_tombstone_id`] identity over its `deleted_id`
///   (issue #248).
///
/// Valid-time (history-replay) tombstones carry none of these signals — their
/// IDs are neither the retraction- nor the eviction-tombstone hash and no
/// `Retraction` event names them — so the removed historical nodes they mark are
/// preserved.
#[cfg(feature = "embedded-aletheiadb")]
fn suppressed_record_ids(versions: &[StoredVersion]) -> std::collections::BTreeSet<String> {
    let mut suppressed = std::collections::BTreeSet::new();
    for version in versions {
        let StoredVersionBody::Known(record) = &version.body else {
            continue;
        };
        match record.as_ref() {
            GraphRecord::Node {
                kind: NodeKind::Retraction,
                source_handle: Some(handle),
                ..
            } => {
                suppressed.insert(handle.to_string());
            }
            GraphRecord::Tombstone { id, deleted_id, .. }
                if *id == crate::forget::retraction_tombstone_id(deleted_id).0
                    || *id == crate::repo_evict::eviction_tombstone_id(deleted_id).0 =>
            {
                suppressed.insert(deleted_id.clone());
            }
            _ => {}
        }
    }
    suppressed
}

/// Exports a definitions-only SCIP code-intelligence index (issue #233).
///
/// Reads a graph JSONL (`--graph`) or an embedded store (`--data-dir`),
/// strictly read-only and offline, maps every span-bearing `Symbol`/`Module`
/// node to a SCIP `SymbolInformation` + definition `Occurrence`, and writes the
/// encoded protobuf to `out`. Positionless edges, `Diagnostic` stubs, span-less
/// nodes, and anonymous `impl` blocks are dropped and reported (AC#7). The
/// output is byte-identical across runs. See `docs/cli/export-scip.md`.
pub(crate) fn export_scip(graph: Option<&Path>, data_dir: Option<&Path>, out: &Path) -> Result<()> {
    let records = match (graph, data_dir) {
        (Some(path), None) => load_records_from_jsonl(path)?,
        (None, Some(dir)) => load_records_from_data_dir_readonly(dir)?,
        (Some(_), Some(_)) => {
            anyhow::bail!("provide only one of --graph or --data-dir, not both")
        }
        (None, None) => anyhow::bail!("provide --graph <path> or --data-dir <path>"),
    };

    let project_root = crate::scip::package_name(&records);
    let export = crate::scip::build_index(&records, &project_root, env!("CARGO_PKG_VERSION"));
    let bytes = crate::scip::encode_index(&export.index)?;

    fs::write(out, &bytes)
        .with_context(|| format!("failed to write SCIP index to {}", out.display()))?;

    let skipped = export.skipped;
    println!(
        "exported {} definitions across {} documents to {}; \
         skipped {} nodes ({} no-span, {} diagnostic-stubs, {} impl-blocks)",
        export.definition_count,
        export.document_count,
        out.display(),
        skipped.no_span + skipped.diagnostic + skipped.impl_block,
        skipped.no_span,
        skipped.diagnostic,
        skipped.impl_block,
    );
    Ok(())
}

/// Feature-off stub: embedded-store export needs the embedded adapter.
#[cfg(not(feature = "embedded-aletheiadb"))]
pub(crate) fn export_embedded_store(data_dir: &Path, _out: &Path) -> Result<()> {
    anyhow::bail!(
        "exporting {} requires the 'embedded-aletheiadb' feature",
        data_dir.display()
    )
}
