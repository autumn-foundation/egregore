#![allow(missing_docs)]
//! `eg query semantic --tx-as-of <instant>`: semantic search answered as the
//! store knew it at a past commit-clock instant, ranked by `AletheiaDB`
//! 0.3.0's temporal vector index (rebuilt from history on a throwaway copy).
//!
//! The store is ingested `--embed` under fixture model A, then re-embedded IN
//! PLACE under model B (same dimension, a different vector space). That is the
//! case the lane exists for: the store's present answers only model B, but its
//! past — vectors AND the recorded `#104` identity — still belongs to model A.
//! Every `eg` call runs with the network dead and an isolated HF cache.

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
use super::embed_fixture::{DEAD_HF_ENDPOINT, generate_fixture_model, stage_hub_model};

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
use assert_cmd::Command;

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
const MODEL_A_ID: &str = "local/test-asof-a-384";

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn eg_isolated(hf_home: &Path) -> Command {
    let mut cmd = Command::cargo_bin("egregore").expect("binary should run");
    cmd.env("HF_HOME", hf_home);
    cmd.env("HF_ENDPOINT", DEAD_HF_ENDPOINT);
    cmd
}

/// An RFC 3339 instant strictly between two store commits: the engine commit
/// clock has microsecond resolution, so a few milliseconds either side is a
/// real gap.
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn pin_now() -> String {
    std::thread::sleep(std::time::Duration::from_millis(20));
    let pin = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    std::thread::sleep(std::time::Duration::from_millis(20));
    pin
}

/// Every file under `dir` with its byte length and BLAKE3 — proves the
/// as-of lane never writes the operator's store (it works on a copy).
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn fingerprint(dir: &Path) -> BTreeMap<PathBuf, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
        for entry in std::fs::read_dir(dir).expect("store dir should list") {
            let entry = entry.expect("entry should read");
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let bytes = std::fs::read(&path).expect("store file should read");
                out.insert(
                    path.strip_prefix(root).expect("under root").to_path_buf(),
                    blake3::hash(&bytes).to_hex().to_string(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
struct AsOfRun {
    code: i32,
    stdout: String,
    stderr: String,
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
impl AsOfRun {
    fn lines(&self) -> Vec<serde_json::Value> {
        self.stdout
            .lines()
            .map(|line| serde_json::from_str(line).expect("stdout should be JSONL"))
            .collect()
    }
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn query(hf_home: &Path, data_dir: &Path, model: &str, tx_as_of: Option<&str>) -> AsOfRun {
    let mut cmd = eg_isolated(hf_home);
    cmd.args([
        "query", "semantic", "function", "--limit", "5", "--format", "json",
    ])
    .arg("--data-dir")
    .arg(data_dir)
    .arg("--embed-model")
    .arg(model);
    if let Some(at) = tx_as_of {
        cmd.arg("--tx-as-of").arg(at);
    }
    let output = cmd.output().expect("query should run");
    AsOfRun {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Re-embeds the store in place under the fixture model at `model_dir`.
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn reembed(hf_home: &Path, data_dir: &Path, model_dir: &str) {
    let output = eg_isolated(hf_home)
        .args(["re-embed", "--format", "json", "--data-dir"])
        .arg(data_dir)
        .arg("--model")
        .arg(model_dir)
        .output()
        .expect("re-embed should run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn rows(run: &AsOfRun) -> Vec<serde_json::Value> {
    run.lines()
        .into_iter()
        .filter(|line| line.get("record_id").is_some())
        .collect()
}

/// Largest score gap allowed between an as-of row and the matching present row.
///
/// Since `AletheiaDB` 0.4.0 (upstream ADR-0072) an as-of search over a small
/// snapshot scans it exactly, while the present answer comes from the live
/// HNSW. Both compute cosine in `f32` but in a different order, so a score can
/// differ in its last bits (observed: about 2e-7). Ranking, rows, and every
/// other field must still match exactly.
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
const AS_OF_SCORE_TOLERANCE: f64 = 1e-5;

/// Asserts that two answers rank the same rows in the same order, with every
/// field equal except `score`, which may differ by [`AS_OF_SCORE_TOLERANCE`].
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
fn assert_same_ranking(as_of: &AsOfRun, present: &AsOfRun, context: &str) {
    let (as_of, present) = (rows(as_of), rows(present));
    assert_eq!(as_of.len(), present.len(), "{context}: row count differs");
    for (index, (left, right)) in as_of.iter().zip(&present).enumerate() {
        let score = |row: &serde_json::Value| {
            row["score"]
                .as_f64()
                .unwrap_or_else(|| panic!("{context}: row {index} has no numeric score"))
        };
        let gap = (score(left) - score(right)).abs();
        assert!(
            gap <= AS_OF_SCORE_TOLERANCE,
            "{context}: row {index} score gap {gap} exceeds {AS_OF_SCORE_TOLERANCE}"
        );
        let without_score = |row: &serde_json::Value| {
            let mut row = row.clone();
            if let Some(object) = row.as_object_mut() {
                object.remove("score");
            }
            row
        };
        assert_eq!(
            without_score(left),
            without_score(right),
            "{context}: row {index} differs"
        );
    }
}

#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
#[test]
#[allow(clippy::too_many_lines)] // One end-to-end story: ingest, re-embed twice, query the past.
fn tx_as_of_answers_the_stores_past_after_an_in_place_reembed() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let root = temp.path();
    let ingest_model_dir = root.join("models/a-384");
    let past_model_dir = root.join("models/b-384");
    let present_model_dir = root.join("models/c-384");
    generate_fixture_model(&ingest_model_dir, 384, 0xA11C_E254_68BA_DF00);
    generate_fixture_model(&past_model_dir, 384, 0x9E37_79B9_7F4A_7C15);
    generate_fixture_model(&present_model_dir, 384, 0x1234_5678_9ABC_DEF0);
    let hf_home = root.join("hf-home");
    stage_hub_model(&hf_home, MODEL_A_ID, &ingest_model_dir);
    let past_model = past_model_dir.to_string_lossy().into_owned();
    let present_model = present_model_dir.to_string_lossy().into_owned();

    let graph = root.join("graph.jsonl");
    eg_isolated(&hf_home)
        .arg("scan")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_basic"))
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();

    let before_ingest = pin_now();
    let data_dir = root.join("store");
    eg_isolated(&hf_home)
        .arg("ingest")
        .arg(&graph)
        .args([
            "--adapter",
            "embedded",
            "--embed",
            "--embed-model",
            MODEL_A_ID,
        ])
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // The store's past: re-embedded under model B, and queried while B was
    // the present so the as-of answer has a ground truth to match.
    reembed(&hf_home, &data_dir, &past_model);
    let while_b = pin_now();
    let present_b = query(&hf_home, &data_dir, &past_model, None);
    assert_eq!(present_b.code, 0, "{}", present_b.stderr);
    assert!(!rows(&present_b).is_empty());

    // Nothing changed since the pin, so the as-of answer ranks identically (scores
    // within `AS_OF_SCORE_TOLERANCE`) and leads with its disclosure line.
    let as_of_b = query(&hf_home, &data_dir, &past_model, Some(&while_b));
    assert_eq!(as_of_b.code, 0, "{}", as_of_b.stderr);
    let lines = as_of_b.lines();
    assert_eq!(lines[0]["as_of"]["clock"], "store_commit_clock");
    assert_eq!(lines[0]["as_of"]["tx_as_of"], while_b.as_str());
    assert!(
        lines[0]["as_of"]["temporal_snapshots"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    assert!(lines[1].get("embedding_provenance").is_some());
    assert!(lines[2].get("confidence").is_some());
    assert_same_ranking(
        &as_of_b,
        &present_b,
        "as-of with nothing changed since the pin",
    );

    // Re-embed IN PLACE under model C: the present now belongs to C.
    reembed(&hf_home, &data_dir, &present_model);
    assert_eq!(query(&hf_home, &data_dir, &present_model, None).code, 0);
    assert_eq!(
        query(&hf_home, &data_dir, &past_model, None).code,
        10,
        "the present store refuses model B after the re-embed to C"
    );

    // ...but its past still belongs to B, vectors and identity alike.
    let untouched = fingerprint(&data_dir);
    let past_b = query(&hf_home, &data_dir, &past_model, Some(&while_b));
    assert_eq!(past_b.code, 0, "{}", past_b.stderr);
    assert_same_ranking(
        &past_b,
        &present_b,
        "the temporal index must rank the vectors B wrote, overwritten in place since",
    );
    let past_c = query(&hf_home, &data_dir, &present_model, Some(&while_b));
    assert_eq!(
        past_c.code, 10,
        "model C never built the store's past: same dim, different model — {}",
        past_c.stdout
    );
    assert_eq!(
        past_c.lines()[0]["error"]["code"],
        "embedding_model_mismatch"
    );

    // Byte-identical across runs, and the operator's store is never written:
    // the temporal index's persisted sidecar lands only in the throwaway copy.
    let again = query(&hf_home, &data_dir, &past_model, Some(&while_b));
    assert_eq!(again.stdout, past_b.stdout);
    assert_eq!(fingerprint(&data_dir), untouched);
    assert!(
        untouched
            .keys()
            .all(|path| !path.to_string_lossy().contains("temporal_vector")),
        "{untouched:?}"
    );

    // Before the ingest nothing was embedded: an honest empty answer with its
    // own stable code, never the "never --embed'ed" wording.
    let empty = query(&hf_home, &data_dir, &past_model, Some(&before_ingest));
    assert_eq!(empty.code, 2, "{}", empty.stderr);
    assert!(empty.stdout.is_empty(), "{}", empty.stdout);
    assert!(
        empty.stderr.contains("semantic_index_absent_as_of"),
        "{}",
        empty.stderr
    );

    // A malformed instant is refused before any store I/O.
    let malformed = query(&hf_home, &data_dir, &past_model, Some("yesterday"));
    assert_eq!(malformed.code, 1);
    assert_eq!(malformed.lines()[0]["error"]["code"], "invalid_timestamp");
}
