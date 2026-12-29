//! Onramp clean-room harness: an agent working from the Egregore skill.
//!
//! `skills/egregore/` is the page a coding agent loads before it touches an
//! unfamiliar repository, and it copies the commands it finds there. This
//! harness is that agent. In a fresh Git repository it runs **every command in
//! every `powershell` block** of `SKILL.md` and then of
//! `references/query-patterns.md`, in document order, read from the documents
//! themselves. The fixture crate defines the names the recipes use
//! (`daemon::handle_query`, `my::module::target_fn`, …), so the commands run
//! unedited. Every command is logged to stderr
//! (`onramp skill <doc> / <section>: <command> -> <outcome>`).
//!
//! What is checked:
//!
//! 1. every command answers: exit 0, and a query prints something. The fixture
//!    holds an answer to each question, so silence is a wrong answer;
//! 2. each section that asks a structural question names the facts the fixture
//!    was built with ([`SECTION_FACTS`]);
//! 3. every line pastes into `PowerShell`, as its fence promises: no `grep`,
//!    no pipe into it, no `\` line continuation;
//! 4. a rename is committed just before the "Keeping the Index Fresh" section,
//!    so its commands have something to catch up on: afterwards the old name is
//!    not answered as live, and `--at` answers for the new commit;
//! 5. with the documented ignore list in place, the journey leaves
//!    `git status` clean.
//!
//! Deviations from the documents, recorded rather than hidden:
//!
//! - commands that need the embedding model (`pip`, `python`, and anything on
//!   the `.egregore-semantic` store) are logged as `skipped`: the model is a
//!   network download and this harness runs offline;
//! - steps the documents mark optional are skipped, as a reader without the
//!   model would, so no later recipe can lean on them unnoticed;
//! - `<sha>` becomes the fixture's previous commit, `<hex>` the handle that
//!   `protected capture` just printed, and `evidence.jsonl` is supplied, as it
//!   is the reader's own file.
//!
//! The run is unix-only because a recipe may be a shell pipeline, and needs the
//! `embeddings` feature because the skill describes that build (`eg init` has
//! no `--no-embed` flag without it). Check 3 runs everywhere.

#![allow(missing_docs)]
// The journey ingests into an embedded store, which needs the embedded adapter.
#![cfg(feature = "embedded-aletheiadb")]

const SKILL: &str = include_str!("../../skills/egregore/SKILL.md");
const PATTERNS: &str = include_str!("../../skills/egregore/references/query-patterns.md");
const DOCS: [(&str, &str); 2] = [("SKILL.md", SKILL), ("query-patterns.md", PATTERNS)];

/// One command of a fenced block, continuation lines joined.
pub struct Recipe {
    doc: &'static str,
    pub section: String,
    pub command: String,
    /// Under a `###` heading marked "optional", so later recipes cannot rely
    /// on it.
    #[cfg_attr(
        not(all(unix, feature = "embeddings")),
        expect(dead_code, reason = "only the journey reads it")
    )]
    optional: bool,
    /// Why the block's own shell cannot run the command, if it cannot.
    unportable: Option<&'static str>,
}

/// Every command of the skill, in reading order.
fn recipes() -> Vec<Recipe> {
    recipes_in(&DOCS)
}

/// Every command in the `powershell` blocks of `docs`, in reading order.
pub fn recipes_in(docs: &[(&'static str, &str)]) -> Vec<Recipe> {
    let mut recipes: Vec<Recipe> = Vec::new();
    for &(doc, text) in docs {
        let mut section = String::new();
        let mut optional = false;
        let mut in_block = false;
        let mut joining = false;
        for line in text.lines() {
            if let Some(fence) = line.trim_start().strip_prefix("```") {
                in_block = !in_block && fence.trim() == "powershell";
                joining = false;
            } else if let Some(heading) = line.strip_prefix("## ") {
                heading.clone_into(&mut section);
                optional = false;
            } else if let Some(heading) = line.strip_prefix("### ") {
                optional = heading.contains("optional");
            } else if in_block {
                let line = strip_comment(line).trim();
                if line.is_empty() {
                    continue;
                }
                let (body, continued) = line
                    .strip_suffix('\\')
                    .map_or((line, false), |body| (body.trim_end(), true));
                if joining && let Some(previous) = recipes.last_mut() {
                    previous.command.push(' ');
                    previous.command.push_str(body);
                } else {
                    recipes.push(Recipe {
                        doc,
                        section: section.clone(),
                        command: body.to_owned(),
                        optional,
                        unportable: None,
                    });
                }
                if let Some(recipe) = recipes.last_mut() {
                    if continued {
                        recipe.unportable = Some("`\\` does not continue a PowerShell line");
                    }
                    if body.contains("grep ") {
                        recipe.unportable = Some("PowerShell has no `grep`");
                    }
                }
                joining = continued;
            }
        }
    }
    recipes
}

/// Drops a full-line or trailing ` #` comment.
fn strip_comment(line: &str) -> &str {
    if line.trim_start().starts_with('#') {
        return "";
    }
    line.find(" #").map_or(line, |at| &line[..at])
}

#[test]
fn every_skill_command_pastes_into_the_shell_its_block_names() {
    let recipes = recipes();
    let unportable: Vec<String> = recipes
        .iter()
        .filter_map(|recipe| {
            recipe.unportable.map(|why| {
                format!(
                    "{} / {}: {} ({why})",
                    recipe.doc, recipe.section, recipe.command
                )
            })
        })
        .collect();
    assert!(
        unportable.is_empty(),
        "{} of {} commands in `powershell` blocks do not run in PowerShell:\n{}",
        unportable.len(),
        recipes.len(),
        unportable.join("\n")
    );
}

#[cfg(all(unix, feature = "embeddings"))]
mod journey {
    use std::{
        env, fs,
        path::{Path, PathBuf},
        process::{Command, Output, Stdio},
    };

    use assert_cmd::cargo::cargo_bin;

    use super::{PATTERNS, Recipe, recipes};

    /// Facts the fixture holds, by the section whose question they answer.
    const SECTION_FACTS: &[(&str, &[(&str, &str)])] = &[
        (
            "Impact Analysis",
            &[
                ("the caller", "client::send_query"),
                ("the callee", "check_query_budget"),
                ("the referenced constant", "MAX_QUERY_BYTES"),
            ],
        ),
        (
            "Refactoring Safety Check",
            &[
                ("the importing file", "src/client.rs"),
                ("a defined symbol", "daemon::handle_query"),
            ],
        ),
        (
            "Architecture Exploration",
            &[("a module", "daemon"), ("the public trait", "Transport")],
        ),
        (
            "Token-Efficient Agent Context",
            &[("the file to read", "src/my/module.rs")],
        ),
    ];

    /// The section that promises a current index.
    const FRESHNESS_SECTION: &str = "Keeping the Index Fresh";

    const DAEMON: &str = "//! Query daemon.\n\n\
        /// Largest accepted query.\npub const MAX_QUERY_BYTES: usize = 64;\n\n\
        /// Rejects an oversized query.\npub fn check_query_budget(query: &str) -> bool {\n    \
        query.len() <= MAX_QUERY_BYTES\n}\n\n\
        /// Answers one query.\npub fn handle_query(query: &str) -> usize {\n    \
        if check_query_budget(query) { query.len() } else { MAX_QUERY_BYTES }\n}\n";
    const CLIENT: &str = "//! Query client.\n\nuse crate::daemon;\n\n\
        /// Sends one query.\npub fn send_query(query: &str) -> usize {\n    \
        daemon::handle_query(query)\n}\n";
    const LIB: &str = "//! Widget.\n\npub mod client;\npub mod daemon;\npub mod my;\n\n\
        /// Carries queries.\npub trait Transport {\n    /// Sends bytes.\n    \
        fn send(&self, bytes: &[u8]);\n}\n\n\
        /// Scans a repository.\npub fn scan_repository(root: &str) -> usize {\n    root.len()\n}\n";

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-03-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-03-01T00:00:00Z")
            .stdin(Stdio::null())
            .output()
            .expect("git should execute");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("git output should be UTF-8")
            .trim()
            .to_owned()
    }

    /// The ignore list `query-patterns.md` tells the reader to add.
    fn documented_gitignore() -> &'static str {
        PATTERNS
            .split_once("```gitignore\n")
            .and_then(|(_, rest)| rest.split_once("```"))
            .map(|(block, _)| block)
            .expect("query-patterns.md should document an ignore list")
    }

    /// Seven commits of a small crate that defines every name the recipes use.
    fn fresh_repository(repo: &Path) {
        let write = |path: &str, text: &str| {
            let path = repo.join(path);
            fs::create_dir_all(path.parent().expect("file has a parent"))
                .expect("source dir should be created");
            fs::write(path, text).expect("source should be written");
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"widget\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(".gitignore", documented_gitignore());
        write("src/lib.rs", LIB);
        write("src/client.rs", CLIENT);
        write("src/my/mod.rs", "//! Nested.\n\npub mod module;\n");
        write(
            "src/my/module.rs",
            "//! Leaf.\n\n/// Target.\npub fn target_fn() -> usize {\n    7\n}\n",
        );
        git(repo, &["init", "-q"]);
        for (key, value) in [
            ("user.email", "onramp@example.invalid"),
            ("user.name", "Onramp"),
            ("commit.gpgsign", "false"),
        ] {
            git(repo, &["config", key, value]);
        }
        for size in 1..=7 {
            write(
                "src/daemon.rs",
                &DAEMON.replace("= 64;", &format!("= {};", size * 64)),
            );
            git(repo, &["add", "."]);
            git(
                repo,
                &["commit", "-q", "-m", &format!("budget step {size}")],
            );
        }
    }

    /// `PATH` with the `egregore` under test first.
    fn path_with_egregore() -> String {
        let bin: PathBuf = cargo_bin("egregore");
        let dir = bin.parent().expect("binary has a parent directory");
        format!(
            "{}:{}",
            dir.display(),
            env::var("PATH").expect("PATH should be set")
        )
    }

    fn needs_model(command: &str) -> bool {
        command.contains(".egregore-semantic")
            || command.starts_with("pip ")
            || command.starts_with("python ")
    }

    /// Why this answer would mislead the reader, or `None` when it answers.
    fn failure(command: &str, output: &Output) -> Option<String> {
        let asks = command.starts_with("grep ") || command.starts_with("egregore query ");
        if !output.status.success() {
            Some(format!("exit {}", output.status.code().unwrap_or(-1)))
        } else if asks && output.stdout.iter().all(u8::is_ascii_whitespace) {
            Some("empty answer".to_owned())
        } else {
            None
        }
    }

    /// Commits a rename of `my::module::target_fn` to `renamed_fn`.
    fn commit_a_rename(repo: &Path) {
        let path = repo.join("src/my/module.rs");
        let source = fs::read_to_string(&path).expect("source should be readable");
        fs::write(&path, source.replace("target_fn", "renamed_fn"))
            .expect("source should be written");
        git(repo, &["commit", "-q", "-a", "-m", "rename target_fn"]);
    }

    /// What the index still gets wrong after the documented refresh.
    fn staleness(repo: &Path, bin: &Path) -> Vec<String> {
        let symbol = |args: &[&str]| {
            let output = Command::new(bin)
                .args(["query", "symbol", "--data-dir", ".egregore"])
                .args(args)
                .current_dir(repo)
                .stdin(Stdio::null())
                .output()
                .expect("egregore should run");
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
            )
        };
        let mut stale = Vec::new();
        let (found, answer) = symbol(&["my::module::target_fn"]);
        if found && !answer.contains("\"status\":\"deleted\"") {
            stale.push(format!(
                "{FRESHNESS_SECTION}: the renamed `target_fn` still answers as live code"
            ));
        }
        let head = git(repo, &["rev-parse", "HEAD"]);
        if !symbol(&["my::module::renamed_fn", "--at", &head]).0 {
            stale.push(format!(
                "{FRESHNESS_SECTION}: `--at` does not know the new commit"
            ));
        }
        stale
    }

    #[test]
    fn every_skill_recipe_answers_on_a_fresh_repository() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let repo = temp.path().join("widget");
        fresh_repository(&repo);
        let previous_commit = git(&repo, &["rev-parse", "HEAD~1"]);
        let path = path_with_egregore();
        // The reader's own files, kept out of the way of the `git status` check.
        fs::write(
            repo.join(".git/info/exclude"),
            "evidence.jsonl\nnotes.txt\nretrieved.txt\n",
        )
        .expect("exclude file should be written");
        fs::write(repo.join("notes.txt"), "command output\n").expect("source should be written");
        fs::write(
            repo.join("evidence.jsonl"),
            "{\"source_path\":\"notes.txt\",\"class\":\"command_output\"}\n",
        )
        .expect("manifest should be written");

        let mut failures: Vec<String> = Vec::new();
        let mut answers: Vec<(String, String)> = Vec::new();
        let mut handle = String::new();
        let mut ran = 0;
        let mut renamed = false;
        for Recipe {
            doc,
            section,
            command,
            optional,
            ..
        } in recipes()
        {
            if !renamed && section == FRESHNESS_SECTION {
                commit_a_rename(&repo);
                renamed = true;
            }
            if optional || needs_model(&command) {
                let why = if optional {
                    "optional step"
                } else {
                    "needs the model"
                };
                eprintln!("onramp skill {doc} / {section}: {command} -> skipped ({why})");
                continue;
            }
            let runnable = command
                .replace("<sha>", &previous_commit)
                .replace("protected:v1:<hex>", &handle);
            let output = Command::new("sh")
                .args(["-c", &runnable])
                .current_dir(&repo)
                .env("PATH", &path)
                .stdin(Stdio::null())
                .output()
                .expect("sh should run");
            ran += 1;
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            if let Some(at) = stdout.find("protected:v1:") {
                handle = stdout[at..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == ':')
                    .collect();
            }
            let why = failure(&command, &output);
            eprintln!(
                "onramp skill {doc} / {section}: {command} -> {}",
                why.as_deref().unwrap_or("ok")
            );
            if let Some(why) = why {
                let stderr = String::from_utf8_lossy(&output.stderr);
                failures.push(format!(
                    "{doc} / {section}: {command} -> {why}: {}",
                    stderr.lines().last().unwrap_or("(silent)")
                ));
            }
            answers.push((section, stdout));
        }

        let unanswered = failures.len();
        for (section, facts) in SECTION_FACTS {
            let answer: String = answers
                .iter()
                .filter(|(heading, _)| heading.starts_with(section))
                .map(|(_, stdout)| stdout.as_str())
                .collect();
            for (what, fact) in *facts {
                if !answer.contains(fact) {
                    failures.push(format!("{section}: never names {what}, `{fact}`"));
                }
            }
        }
        assert!(renamed, "the skill should say how to keep the index fresh");
        failures.extend(staleness(&repo, &cargo_bin("egregore")));
        for leaked in git(&repo, &["status", "--porcelain"]).lines() {
            failures.push(format!("documented ignore list leaves {leaked}"));
        }
        assert!(
            failures.is_empty(),
            "{unanswered} of {ran} skill commands did not answer; {} failure points:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}
