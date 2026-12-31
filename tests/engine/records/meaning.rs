//! The lanes that search by meaning find code and memory in the new store.
//!
//! The model of the code vectors comes from the Hugging Face cache, or from
//! the Hub the first time.

#![cfg(feature = "embeddings")]

use serde_json::Value;

use super::writes::{Stores, eg};

fn rows(stores: &Stores, lane: &[&str]) -> (Option<i32>, Vec<Value>) {
    let words = [&["query"], lane].concat();
    let output = eg(&words, stores.new_store());
    let text = String::from_utf8(output.stdout).unwrap();
    let rows = serde_json::Deserializer::from_str(&text).into_iter();
    let rows = rows.map(|row| row.unwrap_or_else(|error| panic!("{error}: {text}")));
    (output.status.code(), rows.collect())
}

#[test]
fn a_question_finds_code_in_the_new_store() {
    let stores = Stores::new();
    let question = "open a file for reading";
    let (status, found) = rows(&stores, &["semantic", question, "--limit", "1"]);
    assert_eq!(status, Some(0), "{found:?}");
    let model = &found[0]["embedding_provenance"];
    assert_eq!(model["model_match"], true, "{model}");
    assert_eq!(
        model["query_model"]["name"], "minishlab/blink-code-16M-int8",
        "{model}"
    );
    let best = &found[2];
    assert_eq!(best["name"], "open", "{found:?}");
    assert_eq!(best["repository"], "demo");
    // The floors are those of this model.
    assert_eq!(best["selection_threshold"], 0.5, "{best}");
    assert_eq!(found[1]["confidence"]["confident_threshold"], 0.5);
    let named = ["semantic", question, "--limit", "1", "--embed-model"];
    let named = [&named[..], &["minishlab/blink-code-16M-int8"]].concat();
    assert_eq!(rows(&stores, &named).1, found);
    let (status, elsewhere) = rows(&stores, &["semantic", question, "--under", "docs"]);
    assert_eq!(status, Some(2), "{elsewhere:?}");

    let (status, near) = rows(&stores, &["similar", "open"]);
    assert!(matches!(status, Some(0 | 2)), "{near:?}");
    assert!(near.iter().all(|row| row["name"] != "open"), "{near:?}");
    let (status, _) = rows(&stores, &["similar", "nothing"]);
    assert_eq!(status, Some(1));
}

#[test]
fn a_question_finds_memory_in_the_new_store() {
    let stores = Stores::new();
    let lane = ["semantic-memory", "keep the reader private"];
    let (status, found) = rows(&stores, &lane);
    assert_eq!(status, Some(0));
    assert_eq!(found[0]["kind"], "Decision", "{found:?}");
    assert_eq!(found[0]["repository"], "demo", "{found:?}");
    let scoped = [&lane[..], &["--repo", "demo", "--limit", "1"]].concat();
    assert_eq!(rows(&stores, &scoped).1[0], found[0]);
    let collapsed = [&lane[..], &["--collapse"]].concat();
    let (status, clusters) = rows(&stores, &collapsed);
    assert_eq!(status, Some(0), "{clusters:?}");

    let lane = [
        "semantic-context",
        "open a file for reading",
        "--min-score",
        "0.1",
    ];
    let (status, found) = rows(&stores, &lane);
    let said = Value::from(found).to_string();
    assert_eq!(status, Some(0), "{said}");
    // The code comes with what agents said about it.
    assert!(said.contains("open reads"), "{said}");
}

#[test]
fn the_audits_of_the_search_read_the_new_store() {
    let stores = Stores::new();
    let corpus = tempfile::tempdir().unwrap();
    let file = corpus.path().join("corpus.json");
    let text = r#"{"corpus_version":"1","description":"one","queries":[{"id":"q1",
        "text":"open a file for reading","class":"concept_absent",
        "expected":[{"repo_relative_path":"src/lib.rs","symbol_name":"open"}]}]}"#;
    std::fs::write(&file, text).unwrap();
    let lane = [
        "audit",
        "semantic-relevance",
        "--corpus",
        file.to_str().unwrap(),
    ];
    let output = eg(&lane, stores.new_store());
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{said} {output:?}");

    let output = eg(&["audit", "citations"], stores.new_store());
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(!said.contains("embedded_store_unavailable"), "{said}");
}
