#![allow(missing_docs)]
//! One model, one identity: an `--embed` write and a semantic query that name
//! the SAME non-default model must record and declare the SAME `#104`
//! embedding-model identity.
//!
//! Before this fix the write side always recorded the built-in identity scheme
//! (provider `aletheiadb_re_export`, `content_hash: unknown`) under whatever
//! name it was given, while `eg query semantic --embed-model` declared the
//! resolved scheme (provider `huggingface`/`local` plus the BLAKE3 of the
//! weights) — so querying a store with the exact model that built it was
//! refused with `embedding_model_mismatch` (exit 10). Every `eg` call here runs
//! with an isolated HF cache and a dead `HF_ENDPOINT`: nothing is downloaded.

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
use std::path::{Path, PathBuf};

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
use super::embed_fixture::{DEAD_HF_ENDPOINT, generate_fixture_model, stage_hub_model};

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
use assert_cmd::Command;

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn eg_isolated(hf_home: &Path) -> Command {
    let mut cmd = Command::cargo_bin("egregore").expect("binary should run");
    cmd.env("HF_HOME", hf_home);
    cmd.env("HF_ENDPOINT", DEAD_HF_ENDPOINT);
    cmd
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn scanned_graph(hf_home: &Path, out: &Path) {
    eg_isolated(hf_home)
        .arg("scan")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_basic"))
        .arg("--out")
        .arg(out)
        .assert()
        .success();
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn ingest(hf_home: &Path, graph: &Path, data_dir: &Path, model: &str) -> std::process::Output {
    eg_isolated(hf_home)
        .arg("ingest")
        .arg(graph)
        .args(["--adapter", "embedded", "--embed", "--embed-model", model])
        .arg("--data-dir")
        .arg(data_dir)
        .output()
        .expect("ingest should run")
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn query(hf_home: &Path, data_dir: &Path, model: &str) -> std::process::Output {
    eg_isolated(hf_home)
        .args(["query", "semantic", "function", "--format", "json"])
        .arg("--data-dir")
        .arg(data_dir)
        .args(["--embed-model", model])
        .output()
        .expect("query should run")
}

/// The single recorded vector-index identity of a store.
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn recorded_identity(data_dir: &Path) -> aletheia_egregore::ir::EmbeddingModel {
    use aletheia_egregore::{adapters::EmbeddedAletheiaSink, embeddings::indexed_identities};
    let sink = EmbeddedAletheiaSink::open(data_dir).expect("store reopens");
    let records = sink.read_all_records().expect("store reads back");
    let mut identities = indexed_identities(&records);
    assert_eq!(identities.len(), 1, "{identities:?}");
    identities.remove(0)
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn weights_hash(model_dir: &Path) -> String {
    let bytes = std::fs::read(model_dir.join("model.safetensors")).expect("weights should read");
    blake3::hash(&bytes).to_hex().to_string()
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn assert_rows(output: &std::process::Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let rows = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains("\"record_id\""))
        .count();
    assert!(rows > 0, "{}", String::from_utf8_lossy(&output.stdout));
}

/// The reported bug: ingest and query with the same cached hub model.
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
#[test]
fn ingest_and_query_with_the_same_hub_model_agree() {
    let temp = tempfile::tempdir().expect("temp dir");
    let model_dir = temp.path().join("models/hub-384");
    generate_fixture_model(&model_dir, 384, 0x5EED_0000_0000_0261);
    let hf_home = temp.path().join("hf-home");
    let hub_id = "local/identity-hub-384";
    stage_hub_model(&hf_home, hub_id, &model_dir);
    let graph = temp.path().join("graph.jsonl");
    scanned_graph(&hf_home, &graph);
    let data_dir = temp.path().join("store");

    let ingested = ingest(&hf_home, &graph, &data_dir, hub_id);
    assert!(
        ingested.status.success(),
        "{}",
        String::from_utf8_lossy(&ingested.stderr)
    );
    let identity = recorded_identity(&data_dir);
    assert_eq!(identity.provider, "huggingface");
    assert_eq!(identity.name, hub_id);
    assert_eq!(identity.dim, 384);
    assert_eq!(
        identity.content_hash,
        weights_hash(&model_dir),
        "the write side must record the weights it actually embedded with"
    );

    assert_rows(&query(&hf_home, &data_dir, hub_id));
}

/// A local model directory works end to end too: the write side used to hand
/// the raw path to the Hub loader, which cannot read a directory.
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
#[test]
fn ingest_and_query_with_the_same_local_directory_agree() {
    let temp = tempfile::tempdir().expect("temp dir");
    let model_dir = temp.path().join("models/dir-384");
    generate_fixture_model(&model_dir, 384, 0x5EED_0000_0000_0262);
    let hf_home = temp.path().join("hf-home");
    std::fs::create_dir_all(&hf_home).expect("hf home");
    let graph = temp.path().join("graph.jsonl");
    scanned_graph(&hf_home, &graph);
    let data_dir = temp.path().join("store");
    let model = model_dir.to_string_lossy().into_owned();

    let ingested = ingest(&hf_home, &graph, &data_dir, &model);
    assert!(
        ingested.status.success(),
        "{}",
        String::from_utf8_lossy(&ingested.stderr)
    );
    let identity = recorded_identity(&data_dir);
    assert_eq!(identity.provider, "local");
    assert!(identity.name.starts_with("local/"), "{}", identity.name);
    assert_eq!(identity.content_hash, weights_hash(&model_dir));

    assert_rows(&query(&hf_home, &data_dir, &model));
}

/// A non-default model is never downloaded on the write side either: one that
/// is not available locally refuses with the same stable envelope and exit
/// code as `eg re-embed` and `eg query semantic --embed-model`, before any
/// store is created.
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
#[test]
fn ingest_refuses_a_non_default_model_that_is_not_available_locally() {
    let temp = tempfile::tempdir().expect("temp dir");
    let hf_home = temp.path().join("hf-home");
    std::fs::create_dir_all(&hf_home).expect("hf home");
    let graph = temp.path().join("graph.jsonl");
    scanned_graph(&hf_home, &graph);
    let data_dir = temp.path().join("store");

    let refused = ingest(&hf_home, &graph, &data_dir, "nobody/missing-model");
    assert_eq!(
        refused.status.code(),
        Some(12),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    let envelope: serde_json::Value = serde_json::from_str(
        String::from_utf8_lossy(&refused.stdout)
            .lines()
            .next()
            .expect("an envelope line"),
    )
    .expect("the refusal is a JSON envelope");
    assert_eq!(
        envelope["error"]["code"],
        "embedding_model_unavailable_locally"
    );
    assert!(
        !data_dir.exists(),
        "a refused --embed ingest must not create the store"
    );
}
