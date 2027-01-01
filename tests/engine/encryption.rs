//! An encrypted store (issue #54, `docs/cli/encrypted-store.md`).

use std::path::Path;
use std::process::{Command, Output};

use aletheia_egregore::encrypted_store::EncryptedStoreError;
use aletheia_egregore::engine::store::{
    Batch, NodeLabel, NodeRef, Properties, Store, StoreError, ValidTime, Value as Stored, Vector,
};
use serde_json::Value;

const SECRET: &str = "a_name_that_no_file_shows";

fn eg(words: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_eg"));
    command.args(words).output().unwrap()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn code(answer: &Output) -> String {
    let line =
        [&answer.stdout, &answer.stderr].map(|out| String::from_utf8_lossy(out).into_owned());
    let found = line.iter().flat_map(|out| out.lines()).find_map(|line| {
        let said: Value = serde_json::from_str(line).ok()?;
        let code = said.get("code").or_else(|| said["error"].get("code"))?;
        code.as_str().map(str::to_owned)
    });
    found.unwrap_or_else(|| format!("{answer:?}"))
}

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("repo")).unwrap();
        let code = format!("pub fn {SECRET}() {{}}\n");
        std::fs::write(dir.path().join("repo/lib.rs"), code).unwrap();
        for key in ["key", "other"] {
            let made = eg(&["keygen", "--out", text(&dir.path().join(key))]);
            assert!(made.status.success(), "{made:?}");
        }
        Self { dir }
    }

    fn at(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    fn init(&self, store: &str, more: &[&str]) -> Output {
        let (repo, store) = (self.at("repo"), self.at(store));
        eg(&[&["init", text(&repo), "--data-dir", text(&store)], more].concat())
    }

    fn encrypted(&self, store: &str) -> Output {
        self.init(store, &["--encrypted", "--key-file", text(&self.at("key"))])
    }

    fn finds(&self, store: &str) -> Output {
        let store = self.at(store);
        eg(&["query", "symbol", SECRET, "--data-dir", text(&store)])
    }
}

fn holds(dir: &Path, words: &str) -> bool {
    shows(dir, words.as_bytes())
}

fn shows(dir: &Path, words: &[u8]) -> bool {
    std::fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            return shows(&path, words);
        }
        let bytes = std::fs::read(&path).unwrap();
        bytes.windows(words.len()).any(|at| at == words)
    })
}

#[test]
fn an_encrypted_store_answers_and_shows_nothing_on_disk() {
    let fixture = Fixture::new();
    let made = fixture.encrypted("store");
    assert!(made.status.success(), "{made:?}");
    // Every later command finds the key by itself.
    assert!(fixture.finds("store").status.success());
    let again = fixture.init("store", &[]);
    assert_eq!(again.status.code(), Some(3), "{again:?}");
    let again = fixture.encrypted("store");
    assert_eq!(again.status.code(), Some(3), "{again:?}");
    assert!(!holds(&fixture.at("store"), SECRET));
    // The same look finds it in a plain store.
    assert!(fixture.init("plain", &[]).status.success());
    assert!(holds(&fixture.at("plain"), SECRET));
}

/// The old version of a function goes to the cold tier, under the same key.
#[test]
fn an_encrypted_store_answers_about_the_past_and_shows_none_of_it() {
    let fixture = Fixture::new();
    assert!(fixture.encrypted("store").status.success());
    let (repo, store) = (fixture.at("repo"), fixture.at("store"));
    let code = format!("/// It was not here before.\npub fn {SECRET}() {{}}\n");
    std::fs::write(repo.join("lib.rs"), code).unwrap();
    let done = eg(&["refresh", text(&repo), "--data-dir", text(&store)]);
    assert!(done.status.success(), "{done:?}");
    let cold = store.join("cold.redb.sorted");
    assert!(std::fs::read_dir(&cold).unwrap().next().is_some());
    assert!(!holds(&store, SECRET));
    assert!(!holds(&store, "It was not here before"));
    assert!(fixture.finds("store").status.success());
}

/// The store deletes the old files of its log, and opens with every version.
#[test]
fn an_encrypted_store_keeps_a_small_log() {
    let fixture = Fixture::new();
    assert!(fixture.encrypted("store").status.success());
    let dir = fixture.at("store");
    let node = NodeRef::new(NodeLabel::Symbol, "repo:a");
    let store = Store::open(&dir).unwrap();
    for turn in 0..24 {
        let mut batch = Batch::new(ValidTime::from_seconds(1_700_000_000 + turn));
        let doc = format!("{turn:08}").repeat(128 * 1024);
        let properties = Properties::from([
            ("name", Stored::from("a")),
            ("short_name", Stored::from("a")),
            ("path", Stored::from("repo/lib.rs")),
            ("doc", Stored::from(doc.as_str())),
        ]);
        batch.put(node.clone(), properties).unwrap();
        store.apply(&batch).unwrap();
        store.save().unwrap();
    }
    drop(store);
    let store = Store::open(&dir).unwrap();
    assert_eq!(store.history(&node).unwrap().len(), 24);
    drop(store);
    let log: u64 = std::fs::read_dir(dir.join("wal"))
        .unwrap()
        .map(|file| file.unwrap().metadata().unwrap().len())
        .sum();
    assert!(log < 16 << 20, "{log}");
}

#[test]
fn a_store_does_not_open_without_its_key() {
    let fixture = Fixture::new();
    assert!(fixture.encrypted("store").status.success());
    let (key, away) = (fixture.at("key"), fixture.at("away"));

    std::fs::rename(&key, &away).unwrap();
    assert_eq!(
        code(&fixture.finds("store")),
        "encrypted_store_key_unavailable"
    );
    let write = fixture.init("store", &[]);
    assert_eq!(code(&write), "encrypted_store_key_unavailable");

    std::fs::copy(fixture.at("other"), &key).unwrap();
    assert_eq!(code(&fixture.finds("store")), "encrypted_store_key_error");
    let write = fixture.init("store", &[]);
    assert_eq!(code(&write), "encrypted_store_key_error");
    assert!(matches!(
        Store::open(&fixture.at("store")),
        Err(StoreError::Encryption(EncryptedStoreError::KeyError { .. }))
    ));

    // The other key did no damage.
    std::fs::rename(&away, &key).unwrap();
    assert!(fixture.finds("store").status.success());

    std::fs::remove_file(fixture.at("store/egregore-store.json")).unwrap();
    assert_eq!(code(&fixture.finds("store")), "storage_mode_mismatch");
}

#[test]
fn a_wrong_start_is_refused_before_anything_is_written() {
    let fixture = Fixture::new();
    let key = fixture.at("key");
    let missing = fixture.at("missing");
    for flags in [
        &["--encrypted"][..],
        &["--key-file", text(&key)],
        &["--encrypted", "--key-file", text(&missing)],
        &[
            "--encrypted",
            "--key-file",
            text(&key),
            "--passphrase-env",
            "EG_NOT_SET",
        ],
    ] {
        let refused = fixture.init("store", flags);
        assert_eq!(refused.status.code(), Some(2), "{flags:?}: {refused:?}");
        assert_eq!(code(&refused), "invalid_encryption_options", "{flags:?}");
        assert!(!fixture.at("store").exists(), "{flags:?}");
    }
    assert!(fixture.init("plain", &[]).status.success());
    let refused = fixture.encrypted("plain");
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(code(&refused), "storage_mode_mismatch");
    assert!(fixture.finds("plain").status.success());
}

/// A vector says what a text is about, so no file shows one.
#[test]
fn an_encrypted_store_shows_no_vector() {
    let numbers: Vec<f32> = (0..16_i16).map(|n| 0.125 + f32::from(n) / 7.0).collect();
    let words: Vec<u8> = numbers.iter().flat_map(|n| n.to_le_bytes()).collect();
    // The index keeps the vector with a length of one.
    let length = numbers.iter().map(|n| n * n).sum::<f32>().sqrt();
    let short: Vec<u8> = numbers
        .iter()
        .flat_map(|n| (n / length).to_le_bytes())
        .collect();
    let has = |dir: &Path| shows(dir, &words) || shows(dir, &short[..12]);

    let fixture = Fixture::new();
    assert!(fixture.encrypted("store").status.success());
    assert!(fixture.init("plain", &[]).status.success());
    for name in ["store", "plain"] {
        let node = NodeRef::new(NodeLabel::Vector, "1 Symbol:a");
        {
            let store = Store::open(&fixture.at(name)).unwrap();
            store.index_vectors("vector_0", numbers.len()).unwrap();
            for (time, hash) in [(1_700_000_000, "one"), (1_700_000_100, "two")] {
                let mut batch = Batch::new(ValidTime::from_seconds(time));
                let vector = Vector::new(&numbers).unwrap();
                let properties = Properties::from([
                    ("model", Stored::from("1")),
                    ("of", Stored::from("Symbol:a")),
                    ("text_hash", Stored::from(hash)),
                    ("vector_0", Stored::Vector(vector)),
                ]);
                batch.put(node.clone(), properties).unwrap();
                store.apply(&batch).unwrap();
            }
            store.save().unwrap();
        }
        // The next process finds it through the index.
        let store = Store::open(&fixture.at(name)).unwrap();
        let near = store
            .near("vector_0", &Vector::new(&numbers).unwrap(), 1)
            .unwrap();
        assert_eq!(store.read_entry(near[0]).unwrap().node(), node, "{name}");
    }
    assert!(!has(&fixture.at("store")));
    assert!(has(&fixture.at("plain")));
}
