//! Docs command-drift check: every `eg …` / `egregore …` / `cargo run -- …`
//! invocation written in code in the reference docs must name a subcommand
//! that the real clap tree accepts.
//!
//! A reader (usually a coding agent) copies the command it finds in
//! `docs/cli/`, `CLAUDE.md` or the skill. If the docs name `eg command-evidence`
//! while the CLI only has `eg write command-evidence`, the reader hits a usage
//! error with no way to tell that the doc is wrong. This test keeps the docs
//! and the clap tree from drifting apart.
//!
//! Scope: the reference corpus a reader lands on mid-task (`README.md`,
//! `CLAUDE.md`, `AGENTS.md`, `docs/cli/`, `docs/schema/`, `docs/controls/`,
//! `docs/feature-contracts.md`, `skills/`). Decision records and history
//! (`docs/adr/`, `docs/prd/`, `docs/plans/`, `docs/rfcs/`, `docs/design/`,
//! `docs/perf/`, `docs/prompts/`) are left out on purpose: they record what
//! was true or proposed when written, and are never rewritten.
//!
//! Only text in code (inline code spans and fenced blocks) is checked, so
//! prose such as "egregore scans detect…" is not read as a command.
//! Commands are validated through `Cli::command()` with aliases, so the check
//! needs no process spawns. The whole surface exists only with the
//! `embeddings` feature (for example `eg query similar`), so the test runs in
//! every feature configuration that has it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use clap::CommandFactory;

use super::Cli;

/// The full clap tree is deep enough to overflow the 2 MiB default stack of a
/// debug test thread while it is built, so tree work runs on a larger stack.
fn with_built_cli<T: Send + 'static>(f: impl FnOnce(&clap::Command) -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let mut root = Cli::command();
            root.build();
            f(&root)
        })
        .expect("spawn clap-tree thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Mentions of surfaces that do not exist yet, each with the reason it is
/// allowed. Every entry must still be mentioned and must still fail to
/// resolve, so a shipped command or a deleted mention retires its entry.
const ALLOWED_UNRESOLVED: &[(&str, &str, &str)] = &[
    (
        "docs/schema/span-rollup.md",
        "import span-rollups",
        "Status: Proposed with ADR spans-in-the-index; the importer is not merged yet",
    ),
    (
        "docs/schema/local-project-jsonl.md",
        "inspect-tasks",
        "explicitly described as a future command",
    ),
];

/// Directories and files of the reference corpus, relative to the crate root.
const CORPUS_ROOTS: &[&str] = &[
    "README.md",
    "CLAUDE.md",
    "AGENTS.md",
    "docs/feature-contracts.md",
    "docs/cli",
    "docs/schema",
    "docs/controls",
    "skills",
];

fn collect_markdown(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
            .unwrap_or_else(|e| panic!("read_dir {}: {e}", path.display()))
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        entries.sort();
        for entry in entries {
            collect_markdown(&entry, out);
        }
    } else if path.extension().is_some_and(|ext| ext == "md") {
        out.push(path.to_path_buf());
    }
}

/// Code snippets of one markdown file: each fenced-block line (with a
/// trailing shell `#` comment removed) and each inline code span (which may
/// cross a single line break inside a paragraph).
fn code_snippets(text: &str) -> Vec<String> {
    let mut snippets = Vec::new();
    let mut in_fence = false;
    let mut paragraph = String::new();
    let flush = |paragraph: &mut String, snippets: &mut Vec<String>| {
        // Odd-indexed pieces between backticks are inline code.
        for (index, piece) in paragraph.split('`').enumerate() {
            if index % 2 == 1 {
                snippets.push(piece.replace('\n', " "));
            }
        }
        paragraph.clear();
    };
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush(&mut paragraph, &mut snippets);
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            let code = if trimmed.starts_with('#') {
                ""
            } else {
                line.split(" #").next().unwrap_or(line)
            };
            snippets.push(code.to_string());
        } else if trimmed.is_empty() {
            flush(&mut paragraph, &mut snippets);
        } else {
            paragraph.push_str(line);
            paragraph.push('\n');
        }
    }
    flush(&mut paragraph, &mut snippets);
    snippets
}

fn is_word(token: &str) -> bool {
    let mut chars = token.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Command words that follow each `eg` / `egregore` / `cargo run … --` in a
/// snippet: the first word and, when present, the second.
fn invocations(snippet: &str) -> Vec<(String, Option<String>)> {
    let tokens: Vec<&str> = snippet.split_whitespace().collect();
    let mut found = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let start = match *token {
            "eg" | "egregore" => {
                // `eg` must start a command: snippet start or after a shell
                // separator / prompt, never mid-sentence inside the span.
                let prev = index.checked_sub(1).map(|i| tokens[i]);
                if prev.is_some_and(|p| !matches!(p, "$" | ">" | "|" | "&&" | ";" | "||")) {
                    continue;
                }
                index + 1
            }
            "cargo" if tokens.get(index + 1) == Some(&"run") => {
                let Some(dashes) = tokens[index + 2..].iter().position(|t| *t == "--") else {
                    continue;
                };
                index + 2 + dashes + 1
            }
            _ => continue,
        };
        let Some(first) = tokens.get(start).filter(|t| is_word(t)) else {
            continue;
        };
        let second = tokens
            .get(start + 1)
            .filter(|t| is_word(t))
            .map(ToString::to_string);
        found.push(((*first).to_string(), second));
    }
    found
}

/// Returns the unresolved mention (`"query callers"`), or `None` when the
/// clap tree accepts it.
fn unresolved(root: &clap::Command, first: &str, second: Option<&str>) -> Option<String> {
    let Some(sub) = root.find_subcommand(first) else {
        return Some(first.to_string());
    };
    let is_group = sub.get_subcommands().next().is_some();
    match second {
        Some(second) if is_group && sub.find_subcommand(second).is_none() => {
            Some(format!("{first} {second}"))
        }
        _ => None,
    }
}

#[test]
fn docs_name_only_real_subcommands() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));

    let mut files = Vec::new();
    for entry in CORPUS_ROOTS {
        collect_markdown(&crate_root.join(entry), &mut files);
    }
    assert!(
        files.len() > 100,
        "corpus walk found only {} files",
        files.len()
    );

    let mut mentions = BTreeSet::new();
    for file in &files {
        let rel = file
            .strip_prefix(crate_root)
            .expect("corpus file under crate root")
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(file).expect("read markdown");
        for snippet in code_snippets(&text) {
            for (first, second) in invocations(&snippet) {
                mentions.insert((rel.clone(), first, second));
            }
        }
    }
    let unresolved_mentions = with_built_cli(move |root| {
        mentions
            .into_iter()
            .filter_map(|(rel, first, second)| {
                unresolved(root, &first, second.as_deref()).map(|bad| (rel, bad))
            })
            .collect::<BTreeSet<_>>()
    });

    let mut drift = BTreeSet::new();
    let mut allowed_seen = BTreeSet::new();
    for (rel, bad) in unresolved_mentions {
        if ALLOWED_UNRESOLVED
            .iter()
            .any(|(path, command, _)| *path == rel && *command == bad)
        {
            allowed_seen.insert((rel.clone(), bad));
        } else {
            drift.insert(format!("{rel}: `{bad}`"));
        }
    }

    assert!(
        drift.is_empty(),
        "{} doc mention(s) name a subcommand the CLI does not have; fix the doc \
         (or, for a proposed surface, add it to ALLOWED_UNRESOLVED with a reason):\n{}",
        drift.len(),
        drift.into_iter().collect::<Vec<_>>().join("\n")
    );
    for (path, command, _) in ALLOWED_UNRESOLVED {
        assert!(
            allowed_seen.contains(&((*path).to_string(), (*command).to_string())),
            "stale ALLOWED_UNRESOLVED entry: {path} no longer mentions an unresolved `{command}`"
        );
    }
}

#[test]
fn snippet_extraction_reads_code_only() {
    let text = "egregore scans detect secrets.\n\nRun `eg query\ncallers` now.\n\n\
                ```powershell\n# eg answer cost\ncargo run -- audit token-cost # exit 0\n```\n";
    let found: Vec<_> = code_snippets(text)
        .iter()
        .flat_map(|s| invocations(s))
        .collect();
    assert_eq!(
        found,
        vec![
            ("query".to_string(), Some("callers".to_string())),
            ("audit".to_string(), Some("token-cost".to_string())),
        ]
    );
}

#[test]
fn unresolved_reports_missing_subcommands_and_accepts_aliases() {
    with_built_cli(|root| {
        assert_eq!(
            unresolved(root, "query", Some("callers")),
            Some("query callers".into())
        );
        assert_eq!(
            unresolved(root, "command-evidence", None),
            Some("command-evidence".into())
        );
        assert_eq!(unresolved(root, "write", Some("command-evidence")), None);
        // `agents` is a visible alias of `query track-record`.
        assert_eq!(unresolved(root, "query", Some("agents")), None);
        // A leaf command's next word is an argument, never a subcommand.
        assert_eq!(unresolved(root, "scan", Some("src")), None);
    });
}
