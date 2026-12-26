use super::*;

/// Fatal-refusal exit code for an ingest that would (or did) overflow the
/// configured `AletheiaDB` string-interner cap (issue #439).
///
/// `eg ingest` otherwise uses only 0 (every record ingested) and 1 (a generic
/// per-record failure, surfaced via `anyhow` through `main`). 2 has no prior
/// ingest meaning, so it is reserved here for the distinct "capacity exceeded"
/// fatal class — both the preflight refusal and a real write/persist overflow.
/// Documented in `docs/cli/ingest.md`.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) const INGEST_CAPACITY_EXIT_CODE: i32 = 2;

/// Stable machine code carried by every ingest capacity-overflow refusal.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) const INGEST_CAPACITY_EXCEEDED_CODE: &str = "ingest_capacity_exceeded";

/// Human-readable + machine-readable text shared by the preflight and runtime
/// capacity refusals: names the upstream cap and the workarounds.
#[cfg(feature = "embedded-aletheiadb")]
const INGEST_CAPACITY_MESSAGE: &str = "ingest would overflow AletheiaDB's process-global string-interner cap of \
     10000000 entries (the cap Egregore configures on every embedded store via \
     PersistenceConfig.max_interned_strings); the interner is process-global and \
     read once at open, so the budget is shared by every store this process \
     opens";

#[cfg(feature = "embedded-aletheiadb")]
const INGEST_CAPACITY_WORKAROUND: &str = "split the graph into smaller per-crate / per-subsystem ingests, or query \
     the JSONL directly with the `--graph` query path (which needs no embedded \
     store)";

/// Prints the machine-readable capacity envelope on stdout, a one-line human
/// summary on stderr, and exits with [`INGEST_CAPACITY_EXIT_CODE`].
///
/// The preflight case (before the store is opened) carries
/// `estimated_distinct_strings`; the runtime case (a real write/persist
/// overflow) carries `records_written`. Both share the stable `code`, `limit`,
/// `record_count`, `message`, and `workaround` fields.
#[cfg(feature = "embedded-aletheiadb")]
fn refuse_ingest_capacity(
    data_dir: &Path,
    record_count: usize,
    estimated_distinct_strings: Option<u64>,
    records_written: Option<usize>,
    detail: Option<&str>,
) -> ! {
    let mut error = serde_json::json!({
        "code": INGEST_CAPACITY_EXCEEDED_CODE,
        "limit": MAX_INTERNED_STRINGS,
        "record_count": record_count,
        "message": INGEST_CAPACITY_MESSAGE,
        "workaround": INGEST_CAPACITY_WORKAROUND,
        "data_dir": data_dir.display().to_string(),
    });
    let map = error
        .as_object_mut()
        .expect("capacity error envelope is a JSON object");
    if let Some(estimate) = estimated_distinct_strings {
        map.insert("estimated_distinct_strings".to_owned(), estimate.into());
    }
    if let Some(written) = records_written {
        map.insert("records_written".to_owned(), written.into());
    }
    if let Some(detail) = detail {
        map.insert("detail".to_owned(), detail.into());
    }
    let envelope = serde_json::json!({ "ok": false, "error": error });
    println!("{envelope}");
    match estimated_distinct_strings {
        Some(estimate) => eprintln!(
            "ingest refused: estimated {estimate} distinct interned strings \
             meets AletheiaDB's {MAX_INTERNED_STRINGS} cap; {INGEST_CAPACITY_WORKAROUND} \
             (or re-run with --force to bypass the estimate)"
        ),
        None => eprintln!(
            "ingest aborted: AletheiaDB reached its {MAX_INTERNED_STRINGS} \
             string-interner cap during write/persist; {INGEST_CAPACITY_WORKAROUND}"
        ),
    }
    std::process::exit(INGEST_CAPACITY_EXIT_CODE);
}

/// Maps an embedded open failure on the ingest write path into a CLI error.
///
/// A write-lease contention refusal (issue #200) additionally prints the
/// structured `{"ok": false, "error": {...}}` envelope on stdout so agents can
/// machine-parse the `store_contended` contract — the write was refused before
/// any record was persisted, and the remedy is to route concurrent writers
/// through the daemon or retry after the current writer releases the store.
/// Other failures keep the existing human-readable context.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn embedded_write_open_error(data_dir: &Path, error: AdapterError) -> anyhow::Error {
    if let AdapterError::Contended { message, .. } = &error {
        let envelope = serde_json::json!({
            "ok": false,
            "error": {
                "code": STORE_CONTENDED_CODE,
                "message": message,
                "data_dir": data_dir.display().to_string(),
                "remedy": "route concurrent writers through the daemon (`eg daemon start`, \
                           then re-run with `--adapter daemon`), or retry after the current \
                           writer releases the store",
            },
        });
        println!("{envelope}");
        return anyhow::anyhow!("{error}");
    }
    // Issue #54: machine-readable envelopes for the encrypted-store refusals.
    // The `message` already names the diagnosis and remedy; the envelope adds
    // the stable code for programmatic handling. Key material is never echoed.
    let (code, message) = match &error {
        AdapterError::StorageModeMismatch { message, .. } => {
            (crate::encrypted_store::STORAGE_MODE_MISMATCH_CODE, message)
        }
        AdapterError::EncryptedStoreKeyUnavailable { message, .. } => (
            crate::encrypted_store::ENCRYPTED_STORE_KEY_UNAVAILABLE_CODE,
            message,
        ),
        AdapterError::EncryptedStoreKeyError { message, .. } => (
            crate::encrypted_store::ENCRYPTED_STORE_KEY_ERROR_CODE,
            message,
        ),
        _ => {
            return anyhow::Error::new(error).context(format!(
                "failed to open embedded store {}",
                data_dir.display()
            ));
        }
    };
    let envelope = serde_json::json!({
        "ok": false,
        "error": {
            "code": code,
            "message": message,
            "data_dir": data_dir.display().to_string(),
        },
    });
    println!("{envelope}");
    anyhow::anyhow!("{error}")
}

/// Maps a chunked-ingest error onto the whole-batch path's error text
/// (issue #519), so a streamed ingest fails exactly as a loaded one does.
#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(dead_code))]
pub(crate) fn chunked_ingest_error(
    error: crate::adapters::chunked::ChunkedIngestError,
) -> anyhow::Error {
    use crate::adapters::chunked::ChunkedIngestError;
    match error {
        read @ ChunkedIngestError::Read { .. } => anyhow::anyhow!(read.to_string()),
        ChunkedIngestError::Adapter(error) => {
            anyhow::Error::new(error).context("failed to parse graph JSONL")
        }
    }
}

/// True when a chunk's report carries an interner-overflow failure: every
/// later write would fail the same way, and the caller refuses the ingest.
#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(dead_code))]
pub(crate) fn report_hit_interner_cap(report: &crate::adapters::IngestReport) -> bool {
    report
        .failures
        .iter()
        .any(|failure| crate::adapters::is_string_interner_capacity_error(&failure.message))
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::fn_params_excessive_bools
)]
pub(crate) fn ingest(
    graph: &Path,
    adapter: IngestAdapter,
    data_dir: Option<&Path>,
    agent_id: &str,
    session_id: &str,
    idempotency_key: Option<&str>,
    #[cfg(feature = "embeddings")] embed: bool,
    #[cfg(feature = "embeddings")] embed_model: Option<String>,
    #[cfg(feature = "embedded-aletheiadb")] force: bool,
    // Bulk (batched-transaction) write path for the embedded sink
    // (`--no-bulk` / `--bulk-batch-size`).
    #[cfg(feature = "embedded-aletheiadb")] no_bulk: bool,
    #[cfg(feature = "embedded-aletheiadb")] bulk_batch_size: usize,
    // Keep code history as versions (ADR 0025).
    #[cfg(feature = "embedded-aletheiadb")] history_versions: bool,
    // Encrypted local store mode (issue #54): creation-time opt-in.
    #[cfg(feature = "embedded-aletheiadb")] encrypted: bool,
    #[cfg(feature = "embedded-aletheiadb")] key_file: Option<&Path>,
    #[cfg(feature = "embedded-aletheiadb")] passphrase_env: Option<&str>,
    // Records per request on the batched daemon path.
    #[cfg(feature = "embedded-aletheiadb")] daemon_batch_records: usize,
    // Dangling cross-domain evidence citation policy (issue #241).
    dangling_citation_policy: DanglingCitationPolicy,
    // Skip the producer-side sidecar build for the input graph (`--no-index`).
    no_index: bool,
) -> Result<()> {
    // Resolve the data directory: explicit `--data-dir` > `egregore.toml` >
    // `.egregore` (issue #261). Discovery fails fast on a malformed config
    // before the graph is read, so a bad config never yields a half-ingested
    // store.
    let data_dir = resolve_data_dir(data_dir);

    #[cfg(not(feature = "embedded-aletheiadb"))]
    let _ = (data_dir, agent_id, session_id, idempotency_key);

    // Encrypted local store mode (issue #54): validate the flag combination
    // before touching the store. The key source is pinned at creation; the
    // flags are refused for non-embedded adapters and refused without
    // `--encrypted`.
    #[cfg(feature = "embedded-aletheiadb")]
    if !encrypted && (key_file.is_some() || passphrase_env.is_some()) {
        anyhow::bail!(
            "--key-file/--passphrase-env require --encrypted; refusing to ignore key material silently"
        );
    }
    #[cfg(feature = "embedded-aletheiadb")]
    if encrypted && adapter != IngestAdapter::Embedded {
        anyhow::bail!("--encrypted requires --adapter embedded");
    }
    #[cfg(feature = "embedded-aletheiadb")]
    if history_versions && adapter != IngestAdapter::Embedded {
        anyhow::bail!("--history-versions requires --adapter embedded");
    }
    #[cfg(feature = "embedded-aletheiadb")]
    let enable_encryption_key_source = if encrypted {
        crate::encrypted_store::prepare_encrypted_ingest(&data_dir, key_file, passphrase_env)
            .map_err(|error| embedded_write_open_error(&data_dir, error.to_adapter_error()))?
    } else {
        None
    };

    #[cfg(feature = "embeddings")]
    if embed && adapter != IngestAdapter::Embedded {
        anyhow::bail!("--embed requires --adapter embedded");
    }

    // Chunked path (issue #519): an embedded ingest that generates no
    // embeddings streams the graph from disk in bounded chunks instead of
    // loading it whole, with the same writes and the same summary. An
    // ineligible graph (see `adapters::chunked`) falls through to the
    // whole-batch path below.
    #[cfg(feature = "embedded-aletheiadb")]
    if adapter == IngestAdapter::Embedded {
        #[cfg(feature = "embeddings")]
        let embeds = embed;
        #[cfg(not(feature = "embeddings"))]
        let embeds = false;
        if !embeds
            && let Some(report) = ingest_embedded_chunked(
                graph,
                &data_dir,
                force,
                (no_bulk, bulk_batch_size),
                history_versions,
                enable_encryption_key_source.as_ref(),
                dangling_citation_policy,
            )?
        {
            return finish_ingest(&report, graph, no_index);
        }
    }

    // Batched daemon path (issues #513, #519): an eligible graph streams to
    // the daemon in bounded requests, so neither the client memory nor the
    // daemon request limit grows with the graph.
    #[cfg(feature = "embedded-aletheiadb")]
    if adapter == IngestAdapter::Daemon
        && ingest_daemon_batched(
            graph,
            &data_dir,
            (agent_id, session_id),
            idempotency_key,
            (daemon_batch_records, dangling_citation_policy),
            no_index,
        )?
    {
        return Ok(());
    }

    let jsonl = fs::read_to_string(graph)
        .with_context(|| format!("failed to read graph JSONL from {}", graph.display()))?;
    #[cfg_attr(not(feature = "embeddings"), allow(unused_mut))]
    let mut records = records_from_jsonl(&jsonl).context("failed to parse graph JSONL")?;

    let report = match adapter {
        IngestAdapter::DryRun => {
            let mut sink = DryRunSink::default();
            ingest_records_with_policy(&records, &mut sink, dangling_citation_policy)
        }
        #[cfg(feature = "embedded-aletheiadb")]
        IngestAdapter::Embedded => {
            // Capacity preflight (issue #439): refuse fast BEFORE opening the
            // store when a graph is estimated to overflow the configured
            // string-interner cap, rather than writing for a long time and
            // failing at persist. On AletheiaDB 0.1.1 this was the only safe
            // defense — an overflow made the background persistence thread
            // hot-loop forever. 0.2.0 raised the cap 100x AND removed that retry
            // loop, so this is now an early, better-diagnosed refusal rather
            // than hang avoidance. Skipped under `--force`; a real overflow
            // during write/persist is still fatal below.
            if let Err(refusal) = check_ingest_capacity(&records, force) {
                let PreflightRefusal {
                    estimate,
                    record_count,
                    ..
                } = refusal;
                refuse_ingest_capacity(&data_dir, record_count, Some(estimate), None, None);
            }
            #[cfg(feature = "embeddings")]
            let mut sink = if embed {
                // Resolve the embedding model (issue #261): `--embed-model` >
                // `[embeddings].model` > built-in default. The resolved name is
                // what the embedder loads AND what the vector-index identity
                // records, so a config-pinned model is honored and described
                // honestly instead of refused.
                let (embed_model, _) = resolve_embed_model(embed_model);
                let (vectors, dimensions, model) = generate_embeddings(&records, &embed_model)
                    .map_err(refuse_unavailable_embed_model)?;
                let sink =
                    EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, dimensions)
                        .map_err(|error| embedded_write_open_error(&data_dir, error))?;
                // Refuse before writing anything when the index was built by a
                // different model (issue #104): embedding into it again would
                // blend two vector spaces that no ranking can compare.
                refuse_conflicting_index_identity(&sink, &model)?;
                // Record which model produced the queryable vector index so
                // `eg query semantic` can prove the query embedder shares the
                // index's vector space instead of ranking silently across
                // incompatible ones. Keyed on a fixed ID, so a repeated ingest
                // supersedes rather than accumulating a second identity.
                records.push(crate::embeddings::embedding_index_identity_record(&model));
                sink
            } else {
                EmbeddedAletheiaSink::open(&data_dir)
                    .map_err(|error| embedded_write_open_error(&data_dir, error))?
            };
            #[cfg(not(feature = "embeddings"))]
            let mut sink = EmbeddedAletheiaSink::open(&data_dir)
                .map_err(|error| embedded_write_open_error(&data_dir, error))?;
            // Bulk write path (default on): batched-transaction commits via
            // `write_and_verify_records`; `--no-bulk` restores per-record
            // transactions. Applies to the `--embed` sink identically — the
            // prepared node write carries the embedding vector either way,
            // and matched-node backfill runs in both paths.
            sink.set_bulk_writes(!no_bulk, bulk_batch_size);
            // Issue #54: fresh store + --encrypted — flip the engine's
            // durable encryption authority, then the marker is written inside
            // `enable_store_encryption`. Must happen before any record is
            // written so the store is encrypted from the first byte.
            if let Some(key_source) = &enable_encryption_key_source {
                sink.enable_store_encryption(key_source)
                    .map_err(|error| embedded_write_open_error(&data_dir, error))?;
            }
            place_history(&mut sink, history_versions, graph, &data_dir, records.len())?;
            let report = ingest_records_with_policy(&records, &mut sink, dangling_citation_policy);
            // A capacity overflow surfaced as a per-record write failure is
            // fatal (never a generic exit-1 failure): a partial store whose
            // interner is at the cap cannot be persisted.
            if let Some(failure) = report.failures.iter().find(|failure| {
                crate::adapters::is_string_interner_capacity_error(&failure.message)
            }) {
                refuse_ingest_capacity(
                    &data_dir,
                    records.len(),
                    None,
                    Some(report.succeeded),
                    Some(&failure.message),
                );
            }
            if report.is_success() {
                match sink.persist_indexes() {
                    Ok(()) => {}
                    Err(AdapterError::CapacityExceeded { detail, .. }) => {
                        refuse_ingest_capacity(
                            &data_dir,
                            records.len(),
                            None,
                            Some(report.succeeded),
                            Some(&detail),
                        );
                    }
                    Err(error) => {
                        return Err(anyhow::Error::new(error).context(format!(
                            "failed to persist embedded store {}",
                            data_dir.display()
                        )));
                    }
                }
            }
            report
        }
        #[cfg(feature = "embedded-aletheiadb")]
        IngestAdapter::Daemon => {
            let idempotency_key =
                idempotency_key.context("--idempotency-key is required for --adapter daemon")?;
            let client = DaemonClient::from_data_dir(&data_dir)
                .with_context(|| format!("failed to load daemon for {}", data_dir.display()))?;
            // Issue #559: one request per record-ID domain, so agent
            // memory, log, and other non-code records reach the daemon too.
            let outcome = client.ingest_records_by_domain(
                &records,
                (agent_id, session_id),
                idempotency_key,
                dangling_citation_policy,
                true,
            )?;
            return finish_daemon_ingest(&outcome, graph, no_index, true);
        }
    };

    finish_ingest(&report, graph, no_index)
}

/// Records per daemon request on the batched path.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) const DAEMON_BATCH_RECORDS: usize = 20_000;

/// JSONL bytes per daemon request on the batched path. The daemon refuses a
/// body over 32 MiB, and the request envelope adds little, so 8 MiB leaves
/// room.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) const DAEMON_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// The idempotency key of batch `index` of one ingest. No batch reuses the
/// key the caller gave: a daemon that kept a receipt of a whole ingest under
/// that key would refuse a smaller payload with it as a reused key.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn batch_idempotency_key(key: &str, index: usize) -> String {
    format!("{key}:batch:{index}")
}

/// The batched form of `eg ingest --adapter daemon` (issues #513, #519).
///
/// Streams an eligible graph from disk and sends it in requests of at most
/// [`DAEMON_BATCH_RECORDS`] records and [`DAEMON_BATCH_BYTES`] bytes, in the
/// whole-batch write order. Each daemon request applies its records one by
/// one, so the split changes nothing in the store (see
/// [`crate::adapters::chunked`]). The `Repository` nodes go first, in their
/// own request, so the daemon checks the repository identity of the graph
/// before it writes any other record. Answers `false` for a graph that fits
/// one request, an ineligible graph, or one with a tombstone, which the
/// caller then sends whole, as before batching.
#[cfg(feature = "embedded-aletheiadb")]
fn ingest_daemon_batched(
    graph: &Path,
    data_dir: &Path,
    (agent_id, session_id): (&str, &str),
    idempotency_key: Option<&str>,
    (batch_records, dangling_citation_policy): (usize, DanglingCitationPolicy),
    no_index: bool,
) -> Result<bool> {
    use crate::adapters::chunked::{
        BatchError, ChunkedEligibility, for_each_batch, scan_for_daemon_batches,
        streams_after_repositories,
    };
    let scan = scan_for_daemon_batches(graph).map_err(chunked_ingest_error)?;
    // The daemon allows an identity migration only when the tombstone of
    // the old Repository comes in the request of the new one.
    // A graph that fits one request goes whole under the caller's key, so
    // a daemon receipt of an earlier whole ingest still answers its retry.
    let fits_one_request = scan.records <= batch_records && scan.bytes <= DAEMON_BATCH_BYTES;
    // A graph with records outside the code graph goes whole, one request
    // per domain (issue #559): some domains need records of the same
    // request that the stream would put in another batch.
    if fits_one_request
        || scan.eligibility != ChunkedEligibility::Eligible
        || scan.has_tombstones
        || scan.has_non_codegraph
        || scan.mixes_versions
    {
        return Ok(false);
    }
    let idempotency_key =
        idempotency_key.context("--idempotency-key is required for --adapter daemon")?;
    let client = DaemonClient::from_data_dir(data_dir)
        .with_context(|| format!("failed to load daemon for {}", data_dir.display()))?;
    let mut total = crate::daemon::DomainIngestOutcome {
        response: crate::daemon::DaemonIngestResponse::empty(),
        sent: Vec::new(),
        unsent: Vec::new(),
    };
    let mut index = 0_usize;
    let mut send = |batch: Vec<GraphRecord>| -> Result<()> {
        // Only a code-graph-only graph streams, so each batch is one
        // `codegraph` request under `<key>:batch:<n>`.
        let key = batch_idempotency_key(idempotency_key, index);
        let outcome = client
            .ingest_records_by_domain(
                &batch,
                (agent_id, session_id),
                &key,
                dangling_citation_policy,
                false,
            )
            .with_context(|| format!("daemon ingest batch {index} failed"))?;
        index += 1;
        total.response.absorb(outcome.response);
        for domain in outcome.sent {
            if !total.sent.contains(&domain) {
                total.sent.push(domain);
            }
        }
        total.unsent.extend(outcome.unsent);
        Ok(())
    };
    // The Repository nodes go first, so the daemon judges the identity of
    // the graph before any other record of it is written.
    if !scan.repositories.is_empty() {
        send(scan.repositories)?;
    }
    match for_each_batch(
        graph,
        (batch_records, DAEMON_BATCH_BYTES),
        &streams_after_repositories,
        &mut send,
    ) {
        Ok(()) => {}
        Err(BatchError::Read(error)) => return Err(chunked_ingest_error(error)),
        Err(BatchError::Send(error)) => return Err(error),
    }
    // Each batch defers its index persist, so one persist covers the ingest.
    if total.response.succeeded > 0 {
        client
            .checkpoint()
            .context("daemon ingest wrote every batch, but the checkpoint failed")?;
    }
    finish_daemon_ingest(&total, graph, no_index, index > 0)?;
    Ok(true)
}

/// Prints the summary of a daemon ingest and ends it (issue #559).
///
/// The six count lines are as before issue #559. Fails, after printing
/// each refused record and each domain left unsent, when any record was
/// refused.
#[cfg(feature = "embedded-aletheiadb")]
fn finish_daemon_ingest(
    outcome: &crate::daemon::DomainIngestOutcome,
    graph: &Path,
    no_index: bool,
    sent_any: bool,
) -> Result<()> {
    let total = &outcome.response;
    println!("attempted: {}", total.attempted);
    println!("inserted: {}", total.inserted);
    println!("unchanged: {}", total.unchanged);
    println!("succeeded: {}", total.succeeded);
    println!("failed: {}", total.failed);
    println!("idempotent: {}", total.idempotent && sent_any);
    if total.failed == 0 {
        // Producer-side sidecar build (issue #447) for the input graph.
        auto_build_sidecar_index_unless(graph, no_index);
        return Ok(());
    }
    for failure in &total.failures {
        eprintln!("{}: {}", failure.record_id, failure.message);
    }
    for (domain, records) in &outcome.unsent {
        eprintln!(
            "not sent: {records} {} records, after a refused record",
            domain.group_name()
        );
    }
    anyhow::bail!("ingest failed for {} records", total.failed);
}

/// Writes the graph's code history as versions when `--history-versions` asks
/// for it or the store has that layout (ADR 0025), and says what it wrote.
#[cfg(feature = "embedded-aletheiadb")]
fn place_history(
    sink: &mut EmbeddedAletheiaSink,
    asked: bool,
    graph: &Path,
    data_dir: &Path,
    record_count: usize,
) -> Result<()> {
    match sink.place_history_if(asked, graph) {
        Ok(None) => {}
        Ok(Some(placed)) => {
            println!("history_commits: {}", placed.commits);
            println!("history_versions: {}", placed.versions);
        }
        Err(AdapterError::CapacityExceeded { detail, .. }) => {
            refuse_ingest_capacity(data_dir, record_count, None, None, Some(&detail));
        }
        Err(error) => return Err(anyhow::Error::new(error)),
    }
    Ok(())
}

/// The chunked form of the embedded, non-embedding `eg ingest` (issue #519).
///
/// One streaming pass validates every line (same parse errors as the
/// whole-batch path) and runs the capacity preflight before the store opens;
/// then the records go to the store in
/// [`crate::adapters::chunked::DEFAULT_INGEST_CHUNK_RECORDS`]-record chunks
/// with the same bulk, encryption, and citation-policy settings. Returns
/// `None`, having opened nothing, when the graph is not eligible (see
/// [`crate::adapters::chunked`]); the caller then ingests it whole.
#[cfg(feature = "embedded-aletheiadb")]
fn ingest_embedded_chunked(
    graph: &Path,
    data_dir: &Path,
    force: bool,
    (no_bulk, bulk_batch_size): (bool, usize),
    history_versions: bool,
    enable_encryption_key_source: Option<&::aletheiadb::encryption::KeyProviderConfig>,
    dangling_citation_policy: DanglingCitationPolicy,
) -> Result<Option<crate::adapters::IngestReport>> {
    use crate::adapters::chunked::{
        ChunkedEligibility, DEFAULT_INGEST_CHUNK_RECORDS, ingest_jsonl_chunked, scan_jsonl,
    };
    let scan = scan_jsonl(graph).map_err(chunked_ingest_error)?;
    if scan.eligibility != ChunkedEligibility::Eligible {
        return Ok(None);
    }
    let record_count = scan.estimate.record_count;
    // Capacity preflight (issue #439), as on the whole-batch path.
    if let Err(refusal) = crate::adapters::preflight::check_intern_estimate(scan.estimate, force) {
        refuse_ingest_capacity(data_dir, record_count, Some(refusal.estimate), None, None);
    }
    let mut sink = EmbeddedAletheiaSink::open(data_dir)
        .map_err(|error| embedded_write_open_error(data_dir, error))?;
    sink.set_bulk_writes(!no_bulk, bulk_batch_size);
    if let Some(key_source) = enable_encryption_key_source {
        sink.enable_store_encryption(key_source)
            .map_err(|error| embedded_write_open_error(data_dir, error))?;
    }
    place_history(&mut sink, history_versions, graph, data_dir, record_count)?;
    let report = ingest_jsonl_chunked(
        graph,
        scan.phases,
        &mut sink,
        dangling_citation_policy,
        DEFAULT_INGEST_CHUNK_RECORDS,
        &report_hit_interner_cap,
    )
    .map_err(chunked_ingest_error)?;
    if let Some(failure) = report
        .failures
        .iter()
        .find(|failure| crate::adapters::is_string_interner_capacity_error(&failure.message))
    {
        refuse_ingest_capacity(
            data_dir,
            record_count,
            None,
            Some(report.succeeded),
            Some(&failure.message),
        );
    }
    if report.is_success() {
        match sink.persist_indexes() {
            Ok(()) => {}
            Err(AdapterError::CapacityExceeded { detail, .. }) => {
                refuse_ingest_capacity(
                    data_dir,
                    record_count,
                    None,
                    Some(report.succeeded),
                    Some(&detail),
                );
            }
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "failed to persist embedded store {}",
                    data_dir.display()
                )));
            }
        }
    }
    Ok(Some(report))
}

/// Prints the upsert summary, builds the input graph's sidecar index on
/// success, and fails on any per-record failure: the tail shared by the
/// whole-batch and chunked paths.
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
        // exactly what dry-run is for. The embedded store's own indexes
        // (`sink.persist_indexes()` above) are a separate mechanism.
        // Best-effort: a build failure warns, never fails an ingest whose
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
