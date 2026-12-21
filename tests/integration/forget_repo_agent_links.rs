//! Warden: an agent's evidence link never makes `eg forget-repo` evict a record
//! that belongs to no repository, or to another agent.
//!
//! Threat model: an agent that can write agent memory (an `eg serve` MCP caller
//! with its own `Egregore-Author`, an `eg mcp` stdio agent, or an agent running
//! `eg write` in its shell) can make the operator's `eg forget-repo <A>
//! --confirm` tombstone another agent's failure records and a project task that
//! no repository owns. It writes one record of its own that cites a code record
//! of repository A and also names the victim (`--references-task <task>` on a
//! failure, or `--supersedes <record>` on an observation). The eviction walk is
//! undirected, so it reaches the victim through the agent's link and attributes
//! it to A. Nothing the operator did was outside the docs:
//! `docs/cli/forget-repo.md` promises that a record with no derivable
//! attribution is reported as `unattributable` and never evicted.
//!
//! Each test drives the real binary: `eg scan` over a crafted Git repository,
//! `eg import-local-tasks`, `eg write failure` / `eg write observation`,
//! `eg ingest --adapter embedded` into a temporary store, and
//! `eg forget-repo --confirm`.

#![allow(missing_docs)]

#[cfg(feature = "embedded-aletheiadb")]
mod embedded {
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command as StdCommand,
    };

    use aletheia_egregore::ir::GraphRecord;
    use assert_cmd::Command;

    const TX: &str = "2026-12-05T00:00:00Z";
    const TASK_SENTINEL: &str = "WardenTaskSentinel";
    const ALICE_SENTINEL: &str = "WardenAliceSentinel";

    fn eg() -> Command {
        Command::cargo_bin("eg").expect("eg binary should build")
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = StdCommand::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=Warden",
                "-c",
                "user.email=warden@example.com",
            ])
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }

    fn read_records(path: &Path) -> Vec<GraphRecord> {
        fs::read_to_string(path)
            .expect("jsonl reads")
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("every line is a GraphRecord"))
            .collect()
    }

    fn json_field(record: &GraphRecord, key: &str) -> Option<String> {
        serde_json::to_value(record)
            .ok()
            .and_then(|value| value.get(key).and_then(|v| v.as_str()).map(str::to_owned))
    }

    /// One repository (`acme/alpha`), one project task no repository owns, and
    /// alice's failure that references only that task.
    struct Fixture {
        _temp: tempfile::TempDir,
        dir: PathBuf,
        symbol_id: String,
        task_id: String,
        alice_failure_id: String,
        base: Vec<PathBuf>,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().expect("temp dir");
        let dir = temp.path().to_path_buf();

        // Repository A: a real scan of a real Git repository.
        let repo = dir.join("alpha");
        fs::create_dir_all(repo.join("src")).expect("repo dir");
        fs::write(repo.join("src/lib.rs"), "pub fn alpha_fn() -> u32 { 1 }\n").expect("source");
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &["remote", "add", "origin", "https://example.com/acme/alpha"],
        );
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let code = dir.join("alpha.jsonl");
        eg().arg("scan")
            .arg(&repo)
            .arg("--out")
            .arg(&code)
            .assert()
            .success();
        let symbol_id = read_records(&code)
            .iter()
            .find(|r| json_field(r, "name").as_deref() == Some("alpha_fn"))
            .map(|r| r.id().to_owned())
            .expect("the scan defines alpha_fn");

        // A project task of the ops team: no repository owns it.
        let tasks = dir.join("ops.jsonl");
        fs::write(
            &tasks,
            format!(
                "{{\"kind\":\"header\",\"schema_version\":1,\"project_slug\":\"ops\",\"created_at\":\"2026-12-01T00:00:00Z\"}}\n\
                 {{\"kind\":\"task\",\"local_id\":\"rotate-keys\",\"title\":\"Rotate keys {TASK_SENTINEL}\",\
                 \"body\":\"b\",\"status\":\"open\",\"priority\":\"normal\",\"assignees\":[],\"labels\":[],\
                 \"created_at\":\"2026-12-01T00:00:00Z\",\"updated_at\":\"2026-12-01T00:00:00Z\"}}\n"
            ),
        )
        .expect("tasks file");
        let project = dir.join("project.jsonl");
        eg().arg("import-local-tasks")
            .arg(&tasks)
            .arg("--out")
            .arg(&project)
            .arg("--repo-root")
            .arg(&dir)
            .args(["--transaction-time", "2026-12-01T00:00:00Z"])
            .assert()
            .success();
        let task_id = read_records(&project)
            .iter()
            .find(|r| json_field(r, "kind").as_deref() == Some("Task"))
            .map(|r| r.id().to_owned())
            .expect("the import mints a Task");

        // Alice's failure: it references the ops task, and nothing of acme/alpha.
        let alice = dir.join("alice.jsonl");
        eg().args([
            "write",
            "failure",
            "--agent-id",
            "alice",
            "--agent-kind",
            "other",
            "--session-id",
            "alice-1",
            "--observed-at",
            "2026-12-02T00:00:00Z",
            "--source-handle",
            "alice.log",
            "--failure-kind",
            "workflow_blocked",
            "--text",
            &format!("{ALICE_SENTINEL} blocked on key rotation"),
            "--references-task",
            &task_id,
            "--out",
        ])
        .arg(&alice)
        .assert()
        .success();
        let alice_failure_id = read_records(&alice)
            .iter()
            .find(|r| json_field(r, "kind").as_deref() == Some("Failure"))
            .map(|r| r.id().to_owned())
            .expect("alice's write mints a Failure");

        Fixture {
            _temp: temp,
            dir,
            symbol_id,
            task_id,
            alice_failure_id,
            base: vec![code, project, alice],
        }
    }

    /// Concatenates `parts`, ingests them into a fresh temporary store and
    /// returns its path.
    fn ingest(fixture: &Fixture, parts: &[PathBuf], name: &str) -> PathBuf {
        let mut text = String::new();
        for part in parts {
            text.push_str(&fs::read_to_string(part).expect("part reads"));
        }
        let jsonl = fixture.dir.join(format!("{name}.jsonl"));
        fs::write(&jsonl, text).expect("store jsonl");
        let store = fixture.dir.join(name);
        eg().arg("ingest")
            .arg(&jsonl)
            .args(["--adapter", "embedded", "--data-dir"])
            .arg(&store)
            .assert()
            .success();
        store
    }

    fn forget_alpha(store: &Path, confirm: bool) -> serde_json::Value {
        let mut command = eg();
        command
            .args(["forget-repo", "acme/alpha", "--reason", "offboarded"])
            .args(["--transaction-time", TX, "--data-dir"])
            .arg(store);
        if confirm {
            command.arg("--confirm");
        }
        let output = command.assert().success().get_output().stdout.clone();
        serde_json::from_slice(&output).expect("forget-repo prints one JSON envelope")
    }

    fn current_ids(store: &Path) -> Vec<String> {
        let sink =
            aletheia_egregore::adapters::EmbeddedAletheiaSink::open(store).expect("store opens");
        sink.read_all_records()
            .expect("current view reads")
            .iter()
            .map(|r| r.id().to_owned())
            .collect()
    }

    /// Asserts the victims are reported as unattributable, never planned, and
    /// survive a confirmed eviction of acme/alpha.
    fn assert_victims_survive(fixture: &Fixture, store: &Path) {
        let plan = forget_alpha(store, false);
        let planned = plan["planned"].to_string();
        for (victim, what) in [
            (&fixture.alice_failure_id, "alice's failure"),
            (&fixture.task_id, "the ops task"),
        ] {
            assert!(
                !planned.contains(victim.as_str()),
                "forget-repo acme/alpha planned to evict {what} ({victim}), which no repository owns: {plan}"
            );
        }
        assert_eq!(
            plan["planned"]["by_domain"]["project"], 0,
            "no project record belongs to acme/alpha: {plan}"
        );
        assert!(
            plan["unattributable"]["by_domain"]["project"]
                .as_u64()
                .is_some_and(|n| n > 0),
            "the ops task must stay reported as unattributable: {plan}"
        );

        forget_alpha(store, true);
        let ids = current_ids(store);
        assert!(
            ids.contains(&fixture.alice_failure_id),
            "forget-repo acme/alpha tombstoned alice's failure"
        );
        assert!(
            ids.contains(&fixture.task_id),
            "forget-repo acme/alpha tombstoned the ops task"
        );
        assert!(
            !ids.contains(&fixture.symbol_id),
            "acme/alpha's own code must still be evicted"
        );
    }

    /// Control: without any cross-link, the victims are unattributable.
    #[test]
    fn without_a_bridge_the_victims_are_unattributable() {
        let fixture = fixture();
        let store = ingest(&fixture, &fixture.base, "control");
        assert_victims_survive(&fixture, &store);
    }

    /// Mallory's failure cites `alpha_fn` and references the ops task.
    #[test]
    fn a_failure_that_references_a_task_does_not_attribute_it() {
        let fixture = fixture();
        let mallory = fixture.dir.join("mallory.jsonl");
        eg().args([
            "write",
            "failure",
            "--agent-id",
            "mallory",
            "--agent-kind",
            "other",
            "--session-id",
            "mallory-1",
            "--observed-at",
            "2026-12-03T00:00:00Z",
            "--source-handle",
            "mallory.log",
            "--failure-kind",
            "workflow_blocked",
            "--text",
            "blocked",
            "--failed-on",
            &fixture.symbol_id,
            "--references-task",
            &fixture.task_id,
            "--out",
        ])
        .arg(&mallory)
        .assert()
        .success();
        let mallory_id = read_records(&mallory)
            .iter()
            .find(|r| json_field(r, "kind").as_deref() == Some("Failure"))
            .map(|r| r.id().to_owned())
            .expect("mallory's write mints a Failure");

        let mut parts = fixture.base.clone();
        parts.push(mallory);
        let store = ingest(&fixture, &parts, "bridged");
        assert_victims_survive(&fixture, &store);
        // Mallory's own failure cites acme/alpha's code: it is acme/alpha's.
        assert!(
            !current_ids(&store).contains(&mallory_id),
            "a failure that cites acme/alpha's code is evicted with acme/alpha"
        );
    }

    /// Mallory's observation cites `alpha_fn` and claims to supersede alice's
    /// failure.
    #[test]
    fn an_observation_that_supersedes_does_not_attribute_its_target() {
        let fixture = fixture();
        let mallory = fixture.dir.join("mallory-obs.jsonl");
        let mut graph = String::new();
        for part in &fixture.base {
            graph.push_str(&fs::read_to_string(part).expect("part reads"));
        }
        let graph_path = fixture.dir.join("graph.jsonl");
        fs::write(&graph_path, graph).expect("graph");
        eg().args([
            "write",
            "observation",
            "--agent-id",
            "mallory",
            "--agent-kind",
            "other",
            "--session-id",
            "mallory-1",
            "--observed-at",
            "2026-12-03T00:00:00Z",
            "--source-handle",
            "mallory.log",
            "--text",
            "alpha_fn note",
            "--confidence",
            "0.5",
            "--evidence-target",
            &fixture.symbol_id,
            "--evidence-domain",
            "codegraph",
            "--supersedes",
            &fixture.alice_failure_id,
            "--graph",
        ])
        .arg(&graph_path)
        .arg("--out")
        .arg(&mallory)
        .assert()
        .success();

        let mut parts = fixture.base.clone();
        parts.push(mallory);
        let store = ingest(&fixture, &parts, "superseded");
        assert_victims_survive(&fixture, &store);
    }
}
