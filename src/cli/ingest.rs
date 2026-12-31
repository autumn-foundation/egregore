use super::*;

/// `eg ingest`: checks the records of a graph file, or writes the reports of
/// one to a store. An empty directory becomes a store.
pub(crate) fn ingest(
    graph: &Path,
    adapter: IngestAdapter,
    data_dir: Option<&Path>,
    policy: DanglingCitationPolicy,
    no_index: bool,
) -> Result<()> {
    // A bad config fails here, before anything is written (issue #261).
    let data_dir = resolve_data_dir(data_dir);
    let jsonl = fs::read_to_string(graph)
        .with_context(|| format!("failed to read graph JSONL from {}", graph.display()))?;
    let records = records_from_jsonl(&jsonl).context("failed to parse graph JSONL")?;
    let report = match adapter {
        IngestAdapter::DryRun => {
            let _ = data_dir;
            let mut sink = DryRunSink::default();
            ingest_records_with_policy(&records, &mut sink, policy)
        }
        #[cfg(feature = "embedded-aletheiadb")]
        IngestAdapter::Embedded => {
            check_new_or_empty(&data_dir)?;
            engine_write::ingest(&records, &data_dir, policy)?
        }
    };
    finish_ingest(&report, graph, no_index)
}

/// Prints the upsert summary, builds the input graph's sidecar index on
/// success, and fails on any per-record failure.
fn finish_ingest(
    report: &crate::adapters::IngestReport,
    graph: &Path,
    no_index: bool,
) -> Result<()> {
    // Upsert summary (issue #130): `inserted` counts records newly written by
    // this ingest, `unchanged` counts records skipped because the sink already
    // held byte-identical state. A no-op re-ingest of an unchanged source
    // reports `inserted: 0` / `unchanged: N` instead of silent `+N` growth.
    // `succeeded` is kept as the `inserted + unchanged` total for back-compat.
    println!("attempted: {}", report.attempted);
    println!("inserted: {}", report.inserted);
    println!("unchanged: {}", report.unchanged);
    println!("succeeded: {}", report.succeeded);
    println!("failed: {}", report.failed);

    if report.is_success() {
        // Producer-side sidecar build (issue #447): the ingested graph is
        // the artifact targeted `--graph` queries read, and ingest is the
        // step that validated and consumed it — so (re)build its
        // `<graph>.idx` here, covering graphs produced elsewhere or whose
        // sidecar went stale, instead of leaving queries to cold-scan
        // until someone runs `eg index` by hand. This applies to every
        // adapter, dry-run included: dry-run writes no store, but the
        // graph remains the queryable artifact and validating it is
        // exactly what dry-run is for. Best-effort: a build failure warns, never fails an ingest whose
        // store writes already succeeded. `--no-index` opts out.
        auto_build_sidecar_index_unless(graph, no_index);
        Ok(())
    } else {
        for failure in &report.failures {
            eprintln!("{}: {}", failure.record_id, failure.message);
        }
        anyhow::bail!("ingest failed for {} records", report.failed);
    }
}
