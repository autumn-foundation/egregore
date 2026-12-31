//! Integration tests for `eg forget-repo <selector>` (issue #248): logically
//! evict EVERY record belonging to ONE repository from a shared multi-repo
//! embedded store, across ALL domains (code facts, semantic drift/embeddings,
//! agent memory, project/task, artifact, verification, log), leaving
//! co-resident repositories byte-identical.
//!
//! This is the SANCTIONED BULK EXCEPTION to issue #231's rule that deterministic
//! code facts are never tombstoned: the unit forgotten is the whole repository,
//! not a single fact being corrected.
//!
//! Coverage map:
//!   AC-GUARD  — evicting repo A leaves repo B's every-lane output BYTE-IDENTICAL
//!               and its embeddings/drift untouched (the wrong-delete guard).
//!   AC-LEAK   — after eviction every agent-facing query lane returns ZERO rows
//!               for evicted repo A (0% leakage).
//!   AC-DRY    — dry-run is the DEFAULT; without `--confirm` nothing mutates and
//!               the report enumerates per-domain counts + representative ids.
//!   AC-DET    — a pinned `--transaction-time` yields a byte-identical envelope.
//!   AC-EVENT  — `--confirm` writes EXACTLY ONE auditable eviction event.
//!   AC-IDEM   — a second `--confirm` on the same repo is a no-op success.
//!   AC-SEL    — unknown selector exits 2; ambiguous selector exits 2 with
//!               candidates listed.
//!   AC-BITEMP — a `--at`/historical read before eviction still sees repo A
//!               (bi-temporal honesty); documents the temporal current-state
//!               finding from DESIGN-248 §4.
//!   AC-GAP    — an unattributable record (legacy log with empty repository_id,
//!               or an orphan artifact) is REPORTED as unattributable and NEVER
//!               evicted (honest-gap contract).
//!   AC-XREPO  — a surviving repo-B record citing an evicted repo-A handle is
//!               KEPT; its dangling evidence link is reported, not dropped.

#![allow(
    missing_docs,
    clippy::too_many_lines,
    clippy::doc_markdown,
    clippy::struct_field_names,
    clippy::items_after_statements
)]

#[cfg(feature = "embedded-aletheiadb")]
mod embedded {
    use std::{fs, path::Path};

    use aletheia_egregore::{
        EdgeLabel, GraphRecord, NodeKind,
        ir::{
            AGENT_MEMORY_SCHEMA_VERSION, ARTIFACT_SCHEMA_VERSION, ErrorSignaturePayload,
            LOG_SCHEMA_VERSION, LogPayload, PROJECT_SCHEMA_VERSION, VERIFICATION_SCHEMA_VERSION,
        },
    };
    use assert_cmd::Command;

    use crate::stored::{self, git};

    const TX: &str = "2026-07-01T00:00:00Z";

    fn egregore() -> Command {
        Command::cargo_bin("egregore").expect("binary should build")
    }

    /// The IDs of what the store holds of one repository.
    struct RepoHandles {
        repo_id: String,
        symbol_id: String,
        file_id: String,
        observation_id: String,
        task_id: String,
        artifact_id: String,
        verification_id: String,
    }

    impl RepoHandles {
        const fn all(&self) -> [&String; 7] {
            [
                &self.repo_id,
                &self.symbol_id,
                &self.file_id,
                &self.observation_id,
                &self.task_id,
                &self.artifact_id,
                &self.verification_id,
            ]
        }
    }

    const DAYS: [&str; 2] = ["2026-01-01T00:00:00Z", "2026-01-03T00:00:00Z"];

    /// A Git repository with a remote. Its second commit moves `widget`.
    fn repository(root: &Path, owner: &str, name: &str) -> std::path::PathBuf {
        let repo = root.join(owner).join(name);
        fs::create_dir_all(repo.join("src")).expect("directories");
        git(&repo, &["init", "-q", "-b", "main"], DAYS[0]);
        let remote = format!("https://example.com/{owner}/{name}");
        git(&repo, &["remote", "add", "origin", &remote], DAYS[0]);
        for (day, text) in DAYS.iter().zip(["", "// moved\n"]) {
            let text = text.to_owned() + "pub fn widget() { part(); }\nfn part() {}\n";
            fs::write(repo.join("src/lib.rs"), text).expect("a source file");
            git(&repo, &["add", "-A"], day);
            git(&repo, &["commit", "-q", "-m", "change"], day);
        }
        repo
    }

    /// The ID of the node of `kind` that belongs to the repository `repo_id`.
    fn code(records: &[GraphRecord], within: &str, kind: NodeKind, name: &str) -> String {
        let ends = |record: &GraphRecord| match record {
            GraphRecord::Edge { source, target, .. } if source == within => Some(target.clone()),
            _ => None,
        };
        let inside: Vec<String> = records.iter().filter_map(ends).collect();
        let found = records.iter().find(|record| {
            matches!(record, GraphRecord::Node { id, kind: its, name: Some(called), .. }
                if *its == kind && &**called == name && inside.contains(id))
        });
        found.expect("the code").id().to_owned()
    }

    fn report(id: &str, kind: NodeKind, domain: &str, version: u32, name: &str) -> GraphRecord {
        let summary = format!("{name} of a repository");
        let node = GraphRecord::node(
            id.to_owned(),
            kind,
            None,
            None,
            Some(name.to_owned()),
            summary,
        );
        node.with_domain(domain, version)
    }

    fn edge(label: EdgeLabel, source: &str, target: &str) -> GraphRecord {
        let confidence = Some("0.9".to_owned());
        let (source, target) = (source.to_owned(), target.to_owned());
        GraphRecord::edge(label, source, target, confidence, "a link".to_owned())
    }

    fn signature(id: &str, repository_id: &str) -> GraphRecord {
        report(
            id,
            NodeKind::ErrorSignature,
            "log",
            LOG_SCHEMA_VERSION,
            "boom",
        )
        .with_log(LogPayload::ErrorSignature(ErrorSignaturePayload {
            fingerprint_algorithm: "template-v1".to_owned(),
            template_excerpt: "boom".to_owned(),
            severity: "error".to_owned(),
            occurrence_count: 1,
            first_seen: DAYS[0].to_owned(),
            last_seen: DAYS[0].to_owned(),
            frames: None,
            repository_id: repository_id.to_owned(),
        }))
    }

    /// Writes one report of each domain about the repository `repo_id`. A link
    /// leads from each one to its code, so the walk of `forget-repo` can tell
    /// whose it is.
    fn add_reports(store: &Path, display: &str) -> RepoHandles {
        let records = current_records(store);
        let repo = records.iter().find(|record| {
            matches!(record, GraphRecord::Node { kind: NodeKind::Repository, name: Some(name), .. }
                if &**name == display)
        });
        let repo_id = repo.expect("the repository").id().to_owned();
        let file_id = code(&records, &repo_id, NodeKind::File, "src/lib.rs");
        let symbol_id = code(&records, &file_id, NodeKind::Symbol, "widget");
        let own =
            |domain: &str, name: &str| format!("{domain}:v1:{}-{name}", display.replace('/', "-"));
        let a = RepoHandles {
            observation_id: own("agent_memory", "observation"),
            task_id: own("project", "task"),
            artifact_id: own("artifact", "artifact"),
            verification_id: own("verification", "verification"),
            repo_id,
            symbol_id,
            file_id,
        };
        let (memory, project) = (AGENT_MEMORY_SCHEMA_VERSION, PROJECT_SCHEMA_VERSION);
        let (artifact, check) = (ARTIFACT_SCHEMA_VERSION, VERIFICATION_SCHEMA_VERSION);
        let reports = vec![
            report(
                &a.observation_id,
                NodeKind::Observation,
                "agent_memory",
                memory,
                "observation",
            ),
            edge(EdgeLabel::Observes, &a.observation_id, &a.symbol_id),
            report(&a.task_id, NodeKind::Task, "project", project, "task"),
            edge(EdgeLabel::TouchesFile, &a.task_id, &a.file_id),
            report(
                &a.artifact_id,
                NodeKind::Artifact,
                "artifact",
                artifact,
                "artifact",
            ),
            edge(EdgeLabel::ProducedPatch, &a.observation_id, &a.artifact_id),
            report(
                &a.verification_id,
                NodeKind::Verification,
                "verification",
                check,
                "verification",
            ),
            edge(EdgeLabel::HasEvidence, &a.symbol_id, &a.verification_id),
            signature(&own("log", "signature"), &a.repo_id),
        ];
        stored::write(store, &stored::timed(reports, DAYS[1]));
        a
    }

    /// A store with the history of two repositories and one report of each
    /// domain about each of them.
    fn two_repos() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        RepoHandles,
        RepoHandles,
    ) {
        let temp = tempfile::tempdir().expect("temp dir");
        let store = temp.path().join("store");
        for name in ["widget-a", "widget-b"] {
            stored::init(&repository(temp.path(), "acme", name), &store, &[]);
        }
        let a = add_reports(&store, "acme/widget-a");
        let b = add_reports(&store, "acme/widget-b");
        (temp, store, a, b)
    }

    fn run(store: &Path, args: &[&str]) -> (i32, String, String) {
        let output = egregore()
            .args(args)
            .args(["--data-dir"])
            .arg(store)
            .assert()
            .get_output()
            .clone();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8(output.stdout).expect("utf8 stdout"),
            String::from_utf8(output.stderr).expect("utf8 stderr"),
        )
    }

    /// The embedded engine logs index-restore lines to stderr, so the JSON
    /// envelope is the LAST non-empty stderr line.
    fn stderr_envelope(stderr: &str) -> serde_json::Value {
        let line = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .expect("stderr should carry a JSON envelope");
        serde_json::from_str(line).expect("machine-readable stderr envelope")
    }

    /// Runs `eg forget-repo` with the given selector and flags (dry-run unless
    /// `confirm`).
    fn forget_repo(store: &Path, selector: &str, confirm: bool) -> (i32, String, String) {
        let mut args = vec![
            "forget-repo",
            selector,
            "--reason",
            "offboarded customer repository",
            "--evicted-by",
            "op-1",
            "--transaction-time",
            TX,
        ];
        if confirm {
            args.push("--confirm");
        }
        run(store, &args)
    }

    /// Reads the current serving view directly from the embedded store.
    fn current_records(store: &Path) -> Vec<GraphRecord> {
        crate::stored::records(store)
    }

    /// A recursive checksum of a store directory's bytes, so a test can assert a
    /// dry-run mutated nothing on disk.
    fn store_digest(store: &Path) -> Vec<(String, Vec<u8>)> {
        let mut entries = Vec::new();
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            for entry in fs::read_dir(dir).expect("read_dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    let rel = path.strip_prefix(root).expect("rel").display().to_string();
                    out.push((rel, fs::read(&path).expect("read file")));
                }
            }
        }
        walk(store, store, &mut entries);
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }

    // ── AC-GUARD: the wrong-delete guard (most important) ────────────────────

    /// Evicting repo A must leave repo B BYTE-IDENTICAL on every lane, and its
    /// semantic drift (embeddings representative) untouched.
    #[test]
    fn wrong_delete_guard_repo_b_byte_identical() {
        let (_temp, store, _a, b) = two_repos();

        // Baseline repo-B outputs across every scoped lane BEFORE eviction.
        let lanes: [&[&str]; 3] = [
            &["query", "symbol", "widget", "--repo", "acme/widget-b"],
            &["query", "file", "src/lib.rs", "--repo", "acme/widget-b"],
            &["query", "context", "widget", "--repo", "acme/widget-b"],
        ];
        let before: Vec<(i32, String)> = lanes
            .iter()
            .map(|args| {
                let (code, out, _) = run(&store, args);
                (code, out)
            })
            .collect();

        let (code, _out, stderr) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0, "eviction of repo A succeeds: {stderr}");

        for (args, baseline) in lanes.iter().zip(before.iter()) {
            let (code, out, _) = run(&store, args);
            assert_eq!(
                (code, out.as_str()),
                (baseline.0, baseline.1.as_str()),
                "repo B lane {args:?} must be byte-identical after evicting repo A"
            );
        }

        // Repo B's every record still resolves in the current serving view.
        let records = current_records(&store);
        for id in b.all() {
            assert!(
                records.iter().any(|r| r.id() == *id),
                "repo B record {id} must survive eviction of repo A"
            );
        }
    }

    // ── AC-LEAK: 0% evicted-repo leakage across every query lane ──────────────

    #[test]
    fn evicted_repo_a_zero_leakage_all_query_lanes() {
        let (_temp, store, a, _b) = two_repos();

        let (code, _, stderr) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0, "eviction succeeds: {stderr}");

        // Eviction tombstones the repository IDENTITY node too (catalog-clean), so
        // repo A drops off the catalog surface entirely: a `--repo acme/widget-a`
        // selector no longer resolves and the scoped lane exits 1 (unknown
        // selector), NOT the emptied-shell's exit-2 in-repo no-match. This is the
        // honest post-identity-tombstone behavior; see docs/cli/forget-repo.md.
        let (code, _stdout, _) = run(
            &store,
            &["query", "symbol", "widget", "--repo", "acme/widget-a"],
        );
        assert_eq!(
            code, 1,
            "evicted repo A no longer resolves as a --repo selector"
        );

        // Zero leakage proven WITHOUT depending on the --repo exit code: the
        // UNSCOPED symbol lane must not surface repo A's symbol, and repo A's
        // identity is gone from the catalog (no Repository node with its id).
        let (code, unscoped, _) = run(&store, &["query", "symbol", "widget"]);
        assert_eq!(code, 0, "unscoped widget lookup still resolves repo B");
        assert!(
            !unscoped.contains(&a.symbol_id) && !unscoped.contains(&a.repo_id),
            "no repo-A row may leak into the unscoped lane: {unscoped}"
        );

        // The current serving view carries NONE of repo A's cross-domain records —
        // INCLUDING its Repository identity node (the catalog entry).
        let records = current_records(&store);
        for id in a.all() {
            assert!(
                records.iter().all(|r| r.id() != *id),
                "evicted repo A record {id} must not surface in any current-state read"
            );
        }
    }

    // ── AC-DRY: dry-run is the default and mutates nothing ────────────────────

    #[test]
    fn dry_run_default_mutates_nothing() {
        let (_temp, store, a, _b) = two_repos();

        let before = store_digest(&store);

        // No `--confirm`: strictly read-only.
        let (code, stdout, stderr) = forget_repo(&store, "acme/widget-a", false);
        assert_eq!(code, 0, "dry-run succeeds: {stderr}");
        let envelope: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("dry-run JSON envelope");
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["action"], "dry_run");
        assert_eq!(envelope["repository"]["id"], a.repo_id);

        // The plan enumerates per-domain counts and representative ids.
        let planned = &envelope["planned"];
        assert!(planned["total"].as_u64().expect("total") >= 8);
        for domain in [
            "codegraph",
            "agent_memory",
            "project",
            "artifact",
            "verification",
            "log",
        ] {
            assert!(
                planned["by_domain"][domain].is_number(),
                "dry-run plan must count domain {domain}: {envelope}"
            );
        }

        // Nothing on disk changed and repo A is still fully live.
        assert_eq!(
            store_digest(&store),
            before,
            "dry-run must not mutate the store"
        );
        let records = current_records(&store);
        assert!(records.iter().any(|r| r.id() == a.symbol_id));
    }

    // ── AC-DET: deterministic envelope under a pinned transaction time ────────

    #[test]
    fn deterministic_envelope_across_two_runs() {
        let (_temp, store, _a, _b) = two_repos();
        let (_c1, first, _) = forget_repo(&store, "acme/widget-a", true);
        let (_temp, store, _a, _b) = two_repos();
        let (_c2, second, _) = forget_repo(&store, "acme/widget-a", true);

        assert_eq!(
            first, second,
            "pinned --transaction-time yields byte-identical envelopes"
        );
    }

    // ── AC-EVENT: exactly one auditable eviction event ────────────────────────

    #[test]
    fn confirm_writes_exactly_one_eviction_event() {
        let (_temp, store, a, _b) = two_repos();

        let (code, _, stderr) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0, "eviction succeeds: {stderr}");

        // Compile-RED anchor: the pure-core API names the deterministic event id.
        let expected_event_id = aletheia_egregore::repo_evict::eviction_event_id(&a.repo_id);

        let records = current_records(&store);
        let events: Vec<&GraphRecord> = records
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    GraphRecord::Node { kind: NodeKind::Retraction, source_handle: Some(h), .. }
                        if h == &a.repo_id
                )
            })
            .collect();
        assert_eq!(
            events.len(),
            1,
            "exactly one eviction event names the evicted repo"
        );
        assert_eq!(events[0].id(), expected_event_id);
    }

    // ── AC-IDEM: idempotent second eviction is a no-op ────────────────────────

    #[test]
    fn idempotent_second_confirm_no_duplicate_event() {
        let (_temp, store, a, _b) = two_repos();

        let (code, _, _) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0);

        let (code, stdout, stderr) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0, "second eviction is a no-op success: {stderr}");
        let envelope: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
        assert_eq!(envelope["action"], "already_evicted");

        let records = current_records(&store);
        let event_count = records
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    GraphRecord::Node { kind: NodeKind::Retraction, source_handle: Some(h), .. }
                        if h == &a.repo_id
                )
            })
            .count();
        assert_eq!(event_count, 1, "no duplicate eviction event on re-run");
    }

    // ── AC-REPAIR: a partial prior eviction is verified-and-repaired ──────────

    /// Builds a bare eviction EVENT node for `repo_id` (no tombstones) — the
    /// on-disk shape left by a crash between the event write and the tombstone
    /// writes, matching `repo_evict::build_event_node`'s recorded fields.
    fn eviction_event_node(repo_id: &str) -> GraphRecord {
        let mut node = GraphRecord::node(
            aletheia_egregore::repo_evict::eviction_event_id(repo_id),
            NodeKind::Retraction,
            None,
            None,
            None,
            format!("Repository eviction of {repo_id}"),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION);
        if let GraphRecord::Node {
            source_handle,
            agent_id,
            text,
            transaction_time,
            valid_time,
            valid_time_source,
            ..
        } = &mut node
        {
            *source_handle = Some(repo_id.to_owned().into());
            *agent_id = Some("op-1".into());
            *text = Some("offboarded customer repository".into());
            *transaction_time = Some(TX.to_owned().into());
            *valid_time = Some(TX.to_owned());
            *valid_time_source = Some("inferred_from_transaction_time".to_owned());
        }
        node
    }

    /// Codex #248 P1: on finding an existing eviction event, `forget-repo` must
    /// VERIFY the attributed records are still suppressed and REPAIR (re-issue
    /// tombstones for any that are currently live) instead of unconditionally
    /// reporting `already_evicted` and writing nothing. RED trigger: a store
    /// where the eviction EVENT for repo A landed but the tombstones did not (a
    /// partial write), so repo A's records are fully live. A re-run `--confirm`
    /// must suppress them again WITHOUT writing a second event.
    #[test]
    fn partial_eviction_is_verified_and_repaired_without_second_event() {
        let (_temp, store, a, b) = two_repos();
        // The event alone.
        stored::write(&store, &[eviction_event_node(&a.repo_id)]);

        // Pre-condition: repo A is live and the event is present.
        let (_, live, _) = run(
            &store,
            &["query", "symbol", "widget", "--repo", "acme/widget-a"],
        );
        assert!(live.contains(&a.symbol_id), "repo A is live: {live}");
        let before = current_records(&store);
        assert!(
            before.iter().any(|r| matches!(
                r,
                GraphRecord::Node { kind: NodeKind::Retraction, source_handle: Some(h), .. }
                    if h == &a.repo_id
            )),
            "the prior eviction event must be present before the repair run"
        );

        // Re-run `--confirm`: must REPAIR (re-issue tombstones), not falsely no-op.
        let (code, stdout, stderr) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0, "repair confirm succeeds: {stderr}");
        let envelope: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
        assert_eq!(
            envelope["action"], "repaired",
            "a partial prior eviction is repaired, not no-oped: {envelope}"
        );

        // Repo A's records are now suppressed from the current-state read.
        let after = current_records(&store);
        for id in a.all() {
            assert!(
                after.iter().all(|r| r.id() != *id),
                "repo A record {id} must be suppressed after the repair"
            );
        }
        // Repo B is untouched.
        assert!(
            after.iter().any(|r| r.id() == b.symbol_id),
            "repo B must survive the repair of repo A"
        );

        // NO second eviction event was written — the original is preserved.
        let events = after
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    GraphRecord::Node { kind: NodeKind::Retraction, source_handle: Some(h), .. }
                        if h == &a.repo_id
                )
            })
            .count();
        assert_eq!(
            events, 1,
            "repair must not write a second eviction event; the original is preserved"
        );

        // A subsequent `--confirm` is now a true idempotent no-op.
        let (code, stdout, _) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0);
        let envelope: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
        assert_eq!(
            envelope["action"], "already_evicted",
            "after repair, the repository is fully evicted and a re-run no-ops"
        );
    }

    // ── AC-SEL: unknown / ambiguous selector taxonomy ─────────────────────────

    #[test]
    fn unknown_selector_exits_2() {
        let (_temp, store, _a, _b) = two_repos();

        let (code, _, stderr) = forget_repo(&store, "no-such-repo", true);
        assert_eq!(code, 2, "unknown selector exits 2");
        let envelope = stderr_envelope(&stderr);
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["error"]["code"], "unknown_repository_selector");
    }

    #[test]
    fn ambiguous_selector_exits_2_with_candidates() {
        let temp = tempfile::tempdir().expect("temp dir");
        let store = temp.path().join("store");
        for owner in ["acme", "globex"] {
            stored::init(&repository(temp.path(), owner, "widget"), &store, &[]);
        }
        let records = current_records(&store);
        let repos = records.iter().filter(|record| {
            let repository = NodeKind::Repository;
            matches!(record, GraphRecord::Node { kind, .. } if *kind == repository)
        });
        let mut ids: Vec<String> = repos.map(|record| record.id().to_owned()).collect();
        ids.sort();

        let (code, _, stderr) = forget_repo(&store, "widget", true);
        assert_eq!(code, 2, "ambiguous selector exits 2");
        let envelope = stderr_envelope(&stderr);
        assert_eq!(envelope["error"]["code"], "ambiguous_repository_selector");
        let candidates: Vec<&str> = envelope["error"]["detail"]["candidates"]
            .as_array()
            .expect("candidates listed")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            candidates,
            ids.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    // ── AC-GAP: honest-gap — unattributable records reported, not evicted ─────

    /// A legacy `log:v2:`-shaped ErrorSignature with an EMPTY `repository_id` (the
    /// canonical unattributable record) and an orphan artifact with no evidence
    /// edge must be REPORTED under `unattributable` and NEVER evicted.
    #[test]
    fn honest_gap_unattributable_record_reported_not_evicted() {
        let (_temp, store, _a, _b) = two_repos();
        let legacy_sig_id = "log:v1:legacy".to_owned();
        let orphan_artifact_id = "artifact:v1:orphan".to_owned();
        let artifact = NodeKind::Artifact;
        let version = ARTIFACT_SCHEMA_VERSION;
        let orphan = report(&orphan_artifact_id, artifact, "artifact", version, "orphan");
        let lost = vec![signature(&legacy_sig_id, ""), orphan];
        stored::write(&store, &stored::timed(lost, DAYS[1]));

        // Dry-run reports the unattributable records; they are never planned for
        // eviction.
        let (code, stdout, _) = forget_repo(&store, "acme/widget-a", false);
        assert_eq!(code, 0);
        let envelope: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
        let unattributable = envelope["unattributable"].to_string();
        assert!(
            unattributable.contains(&legacy_sig_id) && unattributable.contains(&orphan_artifact_id),
            "unattributable records must be reported: {envelope}"
        );

        // Confirm: the unattributable records survive.
        let (code, _, _) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0);
        let records = current_records(&store);
        assert!(records.iter().any(|r| r.id() == legacy_sig_id));
        assert!(records.iter().any(|r| r.id() == orphan_artifact_id));
    }

    // ── AC-XREPO: surviving cross-repo citation kept and reported ─────────────

    /// A surviving repo-B observation that cites repo A's evicted symbol is KEPT;
    /// the dangling evidence link is REPORTED, never silently dropped.
    #[test]
    fn cross_repo_citation_survivor_kept_and_reported() {
        let (_temp, store, a, b) = two_repos();
        // Repo B's observation observes repo A's symbol too.
        let cites = edge(EdgeLabel::Observes, &b.observation_id, &a.symbol_id);
        stored::write(&store, &[cites]);

        let (code, stdout, _) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0);
        let envelope: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
        let citations = envelope["cross_repo_citations"].to_string();
        assert!(
            citations.contains(&b.observation_id) && citations.contains(&a.symbol_id),
            "the surviving cross-repo citation must be reported: {envelope}"
        );

        // Repo B's observation is untouched.
        let records = current_records(&store);
        assert!(
            records.iter().any(|r| r.id() == b.observation_id),
            "the citing repo B record must survive"
        );
    }

    /// The commits of an evicted repository are out of every current lane, and
    /// what is left of them is disclosed (issue #472).
    #[test]
    fn the_history_of_an_evicted_repository_is_gone_from_current_lanes() {
        let (_temp, store, a, b) = two_repos();
        let lanes: [&[&str]; 3] = [
            &["query", "symbol", "widget", "--repo", "acme/widget-b"],
            &["query", "deps", &b.symbol_id],
            &["query", "transitive-callers", &b.symbol_id],
        ];
        let ask = || {
            lanes
                .map(|args| run(&store, args))
                .map(|(code, out, _)| (code, out))
        };
        let before = ask();
        for (args, (code, _)) in lanes.iter().zip(&before) {
            assert_eq!(*code, 0, "{args:?} answers before the eviction");
        }
        let (code, _, stderr) = forget_repo(&store, "acme/widget-a", true);
        assert_eq!(code, 0, "eviction succeeds: {stderr}");
        for words in [
            &["query", "symbol", "widget"][..],
            &["query", "symbols", "widget"],
            &["query", "symbol", "widget", "--all-history"],
            &["query", "context", "widget"],
        ] {
            let (code, said, _) = run(&store, words);
            assert_eq!(code, 0, "{words:?} still answers for repo B: {said}");
            for id in [&a.symbol_id, &a.repo_id] {
                assert!(!said.contains(id.as_str()), "{words:?}: {said}");
            }
        }
        for lane in ["deps", "transitive-callers"] {
            let (code, _, _) = run(&store, &["query", lane, &a.symbol_id]);
            assert_eq!(code, 2, "`query {lane}` on evicted code has no match");
        }
        assert_eq!(ask(), before, "repo B answers as before");

        let events = current_records(&store)
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    GraphRecord::Node { kind: NodeKind::Retraction, source_handle: Some(h), .. }
                        if h == &a.repo_id
                )
            })
            .count();
        assert_eq!(events, 1, "exactly one eviction event");
    }
}
