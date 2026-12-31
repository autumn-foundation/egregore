//! What a store holds, and a way to fill one, through the commands of `eg`.

use std::{fs, path::Path};

use aletheia_egregore::ir::GraphRecord;
use assert_cmd::Command;

/// Runs `eg` and answers whether it succeeded, with what it said.
fn eg(args: &[&str]) -> (bool, String) {
    let done = Command::cargo_bin("eg")
        .expect("binary builds")
        .args(args)
        .output();
    let done = done.expect("eg runs");
    (done.status.success(), format!("{args:?}: {done:?}"))
}

/// Writes reports to a store, and makes the store when there is none.
pub fn write(data_dir: &Path, records: &[GraphRecord]) {
    let temp = tempfile::tempdir().expect("a directory");
    let graph = temp.path().join("reports.jsonl");
    let lines = records.iter().map(|record| {
        let line = serde_json::to_string(record).expect("a JSON line");
        line + "\n"
    });
    fs::write(&graph, lines.collect::<String>()).expect("a graph file");
    let (graph, dir) = (graph.to_str().unwrap(), data_dir.to_str().unwrap());
    let args = ["ingest", graph, "--adapter", "embedded", "--data-dir", dir];
    let (done, said) = eg(&args);
    assert!(done, "{said}");
}

/// Every record that a store has now.
pub fn records(data_dir: &Path) -> Vec<GraphRecord> {
    let temp = tempfile::tempdir().expect("a directory");
    let graph = temp.path().join("export.jsonl");
    let (out, dir) = (graph.to_str().unwrap(), data_dir.to_str().unwrap());
    let (done, said) = eg(&["export", "--data-dir", dir, "--out", out]);
    assert!(done, "{said}");
    let text = fs::read_to_string(&graph).expect("an export");
    let records = text.lines().map(serde_json::from_str);
    records.map(|record| record.expect("a record")).collect()
}

/// Makes the store of `repo` with `eg init` and its `flags`.
pub fn init(repo: &Path, data_dir: &Path, flags: &[&str]) {
    let (repo, dir) = (repo.to_str().unwrap(), data_dir.to_str().unwrap());
    let args = [&["init", repo, "--data-dir", dir], flags].concat();
    let (done, said) = eg(&args);
    assert!(done, "{said}");
}

/// A repository without Git and its store, made by `eg init`.
pub struct Code {
    temp: tempfile::TempDir,
}

impl Code {
    /// The files are `(path, text)`.
    pub fn new(files: &[(&str, &str)]) -> Self {
        Self::with(files, |_| {})
    }

    /// As [`Self::new`], in one commit of Git. Answers its SHA too.
    pub fn in_git(files: &[(&str, &str)]) -> (Self, String) {
        let mut sha = String::new();
        let code = Self::with(files, |repo| {
            let run = |args: &[&str]| git(repo, args, "2026-05-01T00:00:00Z");
            run(&["init", "-q"]);
            run(&["add", "."]);
            run(&["commit", "-qm", "one"]);
            sha = run(&["rev-parse", "HEAD"]);
        });
        (code, sha)
    }

    fn with(files: &[(&str, &str)], prepare: impl FnOnce(&Path)) -> Self {
        let code = Self {
            temp: tempfile::tempdir().expect("a directory"),
        };
        let repo = code.temp.path().join("demo");
        for (path, text) in files {
            let file = repo.join(path);
            fs::create_dir_all(file.parent().expect("a parent")).expect("directories");
            fs::write(file, text).expect("a source file");
        }
        prepare(&repo);
        init(&repo, &code.dir(), &[]);
        code
    }

    /// The data directory of the store.
    pub fn dir(&self) -> std::path::PathBuf {
        self.temp.path().join("store")
    }

    /// The ID of the file or symbol called `name` in the file `path`.
    pub fn id(&self, path: &str, name: &str) -> String {
        id(&self.dir(), path, name)
    }
}

/// The ID of the file or symbol called `name` in the file `path` of a store.
pub fn id(data_dir: &Path, path: &str, name: &str) -> String {
    let stored = records(data_dir);
    let found = stored.iter().find(|record| {
        matches!(record, GraphRecord::Node { repo_relative_path: Some(at), name: Some(called), .. }
            if &**at == path && &**called == name)
    });
    let found = found.unwrap_or_else(|| panic!("no {name} in {path}"));
    found.id().to_owned()
}

/// Gives each report without a time the time `at`.
pub fn timed(mut records: Vec<GraphRecord>, at: &str) -> Vec<GraphRecord> {
    for record in &mut records {
        if let GraphRecord::Node { valid_time, .. } = record {
            valid_time.get_or_insert_with(|| at.to_owned());
        }
    }
    records
}

/// Writes the reports of a graph file to a store, each one with a time.
pub fn ingest(graph: &Path, data_dir: &Path) {
    let text = fs::read_to_string(graph).expect("a graph file");
    let records = text.lines().filter(|line| !line.trim().is_empty());
    let records = records.map(|line| serde_json::from_str(line).expect("a record"));
    write(data_dir, &timed(records.collect(), "2026-06-01T00:00:00Z"));
}

/// Runs Git in `repo` as one fixed person at the time `date`.
pub fn git(repo: &Path, args: &[&str], date: &str) -> String {
    let done = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("git runs");
    assert!(done.status.success(), "git {args:?}: {done:?}");
    let said = String::from_utf8(done.stdout).expect("UTF-8");
    said.trim().to_owned()
}
