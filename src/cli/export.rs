use super::*;
/// Writes what a store holds as graph JSONL: the commits, the code of now and
/// the reports (issue #155). It reads a private copy, and writes the file only
/// after the whole read. Two exports of one store give the same bytes.
///
/// What `eg forget` or `eg forget-repo` hid stays out, and so does each edge to
/// it. The event that says so stays in.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn export(data_dir: &Path, out: &Path) -> Result<()> {
    let mut records = load_records_from_db(data_dir)?;
    anyhow::ensure!(!records.is_empty(), empty_store(data_dir));
    let forgotten = super::engine_forget::forgotten_ids(&records)?;
    records.retain(|record| is_shown(record, &forgotten));
    let class = |record: &GraphRecord| match record {
        GraphRecord::Edge { .. } => 0,
        GraphRecord::Node { .. } => 1,
        GraphRecord::Tombstone { .. } => 2,
    };
    // The versions of one ID keep their order, and the last one is current.
    records.sort_by(|a, b| (class(a), a.id()).cmp(&(class(b), b.id())));
    // Two reads can give one version. Its last place says whether it is current.
    let mut lines = Vec::with_capacity(records.len());
    for versions in records.chunk_by(|a, b| class(a) == class(b) && a.id() == b.id()) {
        let first = lines.len();
        for record in versions {
            let line = serde_json::to_string(record)
                .with_context(|| format!("failed to serialize record {}", record.id()))?;
            if let Some(at) = lines[first..].iter().position(|seen| *seen == line) {
                lines.remove(first + at);
            }
            lines.push(line);
        }
    }
    let count = lines.len();
    lines.push(String::new());
    fs::write(out, lines.join("\n"))
        .with_context(|| format!("failed to write export to {}", out.display()))?;
    println!("exported {count} records to {}", out.display());
    Ok(())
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
        (None, Some(dir)) => load_records_from_db(dir)?,
        (Some(_), Some(_)) => {
            anyhow::bail!("provide only one of --graph or --data-dir, not both")
        }
        (None, None) => anyhow::bail!("provide --graph <path> or --data-dir <path>"),
    };

    // The commits come with the files that they deleted.
    let records = head_anchor_snapshot_store(records);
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
pub(crate) fn export(data_dir: &Path, _out: &Path) -> Result<()> {
    anyhow::bail!(
        "exporting {} requires the 'embedded-aletheiadb' feature",
        data_dir.display()
    )
}
