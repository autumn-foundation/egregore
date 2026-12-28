//! Docs command-drift check: every `eg …` / `egregore …` / `cargo run -- …`
//! invocation written in code in the reference docs must name a subcommand
//! that the real clap tree accepts, and every long flag written after it must
//! be one that command accepts.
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
pub(super) fn with_built_cli<T: Send + 'static>(
    f: impl FnOnce(&clap::Command) -> T + Send + 'static,
) -> T {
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
const ALLOWED_UNRESOLVED: &[(&str, &str, &str)] = &[(
    "docs/schema/local-project-jsonl.md",
    "inspect-tasks",
    "explicitly described as a future command",
)];

/// Flag mentions of options that do not exist yet, each with the reason it is
/// allowed, held to the same staleness rule as [`ALLOWED_UNRESOLVED`].
const ALLOWED_UNKNOWN_FLAGS: &[(&str, &str, &str)] = &[(
    "docs/schema/daemon-runtime.md",
    "daemon stop --purge",
    "explicitly described as a future flag",
)];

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
/// trailing shell `#` comment removed, and continuation lines joined) and each
/// inline code span (which may cross a single line break inside a paragraph).
fn code_snippets(text: &str) -> Vec<String> {
    let mut snippets = Vec::new();
    let mut in_fence = false;
    let mut paragraph = String::new();
    let mut continued = String::new();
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
            if !continued.is_empty() {
                snippets.push(std::mem::take(&mut continued));
            }
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            let code = if trimmed.starts_with('#') {
                ""
            } else {
                line.split(" #").next().unwrap_or(line)
            };
            // A shell (`\`) or PowerShell (`` ` ``) line continuation joins
            // the next line into the same logical command.
            let trimmed_code = code.trim_end();
            if let Some(head) = trimmed_code
                .strip_suffix('\\')
                .or_else(|| trimmed_code.strip_suffix('`'))
            {
                continued.push_str(head);
                continued.push(' ');
            } else if continued.is_empty() && wraps_synopsis(code, snippets.last()) {
                if let Some(synopsis) = snippets.last_mut() {
                    synopsis.push_str(code);
                }
            } else {
                continued.push_str(code);
                snippets.push(std::mem::take(&mut continued));
            }
        } else if trimmed.is_empty() {
            flush(&mut paragraph, &mut snippets);
        } else if trimmed.starts_with('|') {
            // A table row writes a literal `|` as `\|`, even in a code span.
            paragraph.push_str(&line.replace("\\|", "|"));
            paragraph.push('\n');
        } else {
            paragraph.push_str(line);
            paragraph.push('\n');
        }
    }
    flush(&mut paragraph, &mut snippets);
    snippets
}

/// Whether a fenced line carries on the synopsis above it without a shell
/// continuation: it is indented and opens with a `[…]` or `(…)` group, and the
/// line above names a command.
fn wraps_synopsis(code: &str, above: Option<&String>) -> bool {
    let trimmed = code.trim_start();
    trimmed.len() < code.len()
        && trimmed.starts_with(['[', '('])
        && above.is_some_and(|above| !invocations(above).is_empty())
}

fn is_word(token: &str) -> bool {
    let mut chars = token.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// One `eg` / `egregore` / `cargo run … --` invocation found in a snippet.
#[derive(Debug, PartialEq, Eq)]
struct Invocation {
    /// First command word.
    first: String,
    /// Second command word, when the next token is a word.
    second: Option<String>,
    /// Long flags (`--name`, any `=value` removed) written after the command
    /// words, up to the next shell separator.
    flags: Vec<String>,
}

/// Shell separators that end an invocation.
fn is_separator(token: &str) -> bool {
    matches!(
        token,
        "|" | "&&" | ";" | "||" | ">" | ">>" | "2>" | "2>&1" | "&"
    )
}

/// A long flag name: `--` followed by a lowercase word, so placeholders such
/// as `--<flag>`, a bare `--` and prose dashes are not read as flags.
fn long_flag(token: &str) -> Option<String> {
    let token = token.trim_end_matches([',', '.', ':']);
    let name = token.strip_prefix("--")?;
    let name = name.split('=').next().unwrap_or(name);
    is_word(name).then(|| name.to_string())
}

/// Long flags among the tokens after an invocation's first command word, up to
/// the separator or bare `--` that ends the command's own options.
///
/// Two kinds of text belong to another program and are skipped: quoted
/// argument values (`--command "cargo test --workspace"`) and command
/// substitutions (`$(git rev-parse --short HEAD)`).
fn option_flags(tokens: &[&str]) -> Vec<String> {
    let mut flags = Vec::new();
    let mut quote: Option<char> = None;
    // Open brackets, outermost first; `true` marks a `$(…)` substitution.
    // Inside a synopsis group (`[--at <C> | --as-of <T>]`, `(… | …)`,
    // `{… | …}`) a `|` is an alternation, not a pipe.
    let mut groups: Vec<bool> = Vec::new();
    for token in tokens {
        if quote.is_none() && groups.is_empty() && (is_separator(token) || *token == "--") {
            break;
        }
        // Brackets and `|` also split a token, so that alternatives written
        // without spaces (`<path>|--data-dir`) are each read.
        let mut piece = String::new();
        let mut previous = None;
        for c in token.chars() {
            match quote {
                Some(open) if c == open => quote = None,
                Some(_) => {}
                None if matches!(c, '"' | '\'') => quote = Some(c),
                None if matches!(c, '[' | '(' | '{' | ']' | ')' | '}' | '|') => {
                    flags.extend(long_flag(&std::mem::take(&mut piece)));
                    match c {
                        '|' => {}
                        '[' | '(' | '{' => groups.push(c == '(' && previous == Some('$')),
                        _ => {
                            groups.pop();
                        }
                    }
                }
                None if groups.contains(&true) => {}
                None => piece.push(c),
            }
            previous = Some(c);
        }
        flags.extend(long_flag(&piece));
    }
    flags
}

/// Invocations in a snippet: the first command word, the second when
/// present, and the long flags that follow.
fn invocations(snippet: &str) -> Vec<Invocation> {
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
        found.push(Invocation {
            first: (*first).to_string(),
            second,
            flags: option_flags(&tokens[start + 1..]),
        });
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

/// Whether `command` or, when it is still a group, any command below it
/// accepts the long flag `name` (aliases and propagated globals count).
fn accepts_flag(command: &clap::Command, name: &str) -> bool {
    command.get_arguments().any(|arg| {
        arg.get_long() == Some(name)
            || arg
                .get_all_aliases()
                .is_some_and(|aliases| aliases.contains(&name))
    }) || command.get_subcommands().any(|sub| accepts_flag(sub, name))
}

/// Long flags written after an invocation that its command does not accept,
/// formatted as `"query deps --bogus"`.
fn unknown_flags(root: &clap::Command, invocation: &Invocation) -> Vec<String> {
    let Some(sub) = root.find_subcommand(&invocation.first) else {
        return Vec::new();
    };
    let (command, path) = match invocation
        .second
        .as_deref()
        .and_then(|second| sub.find_subcommand(second).map(|nested| (nested, second)))
    {
        Some((nested, second)) => (nested, format!("{} {second}", invocation.first)),
        None => (sub, invocation.first.clone()),
    };
    invocation
        .flags
        .iter()
        .filter(|flag| !accepts_flag(command, flag))
        .map(|flag| format!("{path} --{flag}"))
        .collect()
}

/// Every invocation written in code across the reference corpus, with the
/// repo-relative path of the file it appears in.
fn corpus_invocations() -> Vec<(String, Invocation)> {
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

    let mut found = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(crate_root)
            .expect("corpus file under crate root")
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(file).expect("read markdown");
        for snippet in code_snippets(&text) {
            for invocation in invocations(&snippet) {
                found.push((rel.clone(), invocation));
            }
        }
    }
    found
}

#[test]
fn docs_name_only_real_subcommands() {
    let mentions: BTreeSet<_> = corpus_invocations()
        .into_iter()
        .map(|(rel, inv)| (rel, inv.first, inv.second))
        .collect();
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
fn docs_pass_only_real_flags() {
    let invocations = corpus_invocations();
    let unknown = with_built_cli(move |root| {
        invocations
            .iter()
            .flat_map(|(rel, inv)| {
                unknown_flags(root, inv)
                    .into_iter()
                    .map(move |bad| (rel.clone(), bad))
            })
            .collect::<BTreeSet<_>>()
    });

    let mut drift = BTreeSet::new();
    let mut allowed_seen = BTreeSet::new();
    for (rel, bad) in unknown {
        if ALLOWED_UNKNOWN_FLAGS
            .iter()
            .any(|(path, flag, _)| *path == rel && *flag == bad)
        {
            allowed_seen.insert((rel.clone(), bad));
        } else {
            drift.insert(format!("{rel}: `{bad}`"));
        }
    }

    assert!(
        drift.is_empty(),
        "{} doc mention(s) pass a long flag the command does not accept; fix the doc \
         (or, for a proposed option, add it to ALLOWED_UNKNOWN_FLAGS with a reason):\n{}",
        drift.len(),
        drift.into_iter().collect::<Vec<_>>().join("\n")
    );
    for (path, flag, _) in ALLOWED_UNKNOWN_FLAGS {
        assert!(
            allowed_seen.contains(&((*path).to_string(), (*flag).to_string())),
            "stale ALLOWED_UNKNOWN_FLAGS entry: {path} no longer mentions an unknown `{flag}`"
        );
    }
}

#[test]
fn snippet_extraction_reads_code_only() {
    let text = "egregore scans detect secrets.\n\nRun `eg query\ncallers` now.\n\n\
                ```powershell\n# eg answer cost\ncargo run -- audit token-cost --graph g.jsonl \
                --format=json | jq --raw # exit 0\n```\n";
    let found: Vec<_> = code_snippets(text)
        .iter()
        .flat_map(|s| invocations(s))
        .collect();
    assert_eq!(
        found,
        vec![
            Invocation {
                first: "query".into(),
                second: Some("callers".into()),
                flags: vec![],
            },
            Invocation {
                first: "audit".into(),
                second: Some("token-cost".into()),
                flags: vec!["graph".into(), "format".into()],
            },
        ]
    );
}

#[test]
fn flag_extraction_skips_placeholders_and_end_of_options() {
    let found = invocations("eg query deps --<flag> -- --not-a-flag");
    assert_eq!(found[0].flags, Vec::<String>::new());
    let found = invocations(r#"eg write failure --text "cargo test --workspace" --exit-code 1"#);
    assert_eq!(
        found[0].flags,
        vec!["text".to_string(), "exit-code".to_string()]
    );
    let found = invocations(
        r#"eg capture-tests --command "cargo test -p c -- --format json | tee" --bogus 1"#,
    );
    assert_eq!(
        found[0].flags,
        vec!["command".to_string(), "bogus".to_string()]
    );
    let found = invocations(
        "eg query origin <S> --graph <P> [--at <C> | --as-of <T>] [--format json|text] [--bogus]",
    );
    assert_eq!(
        found[0].flags,
        ["graph", "at", "as-of", "format", "bogus"].map(String::from)
    );
    let found = invocations("eg scan . --out g.jsonl, --watch)");
    assert_eq!(found[0].flags, vec!["out".to_string(), "watch".to_string()]);
}

/// Every flag of the only invocation in `snippet`.
fn only_flags(snippet: &str) -> Vec<String> {
    let mut found = invocations(snippet);
    assert_eq!(found.len(), 1, "one invocation in {snippet:?}");
    found.remove(0).flags
}

#[test]
fn flag_extraction_reads_past_grouped_alternatives() {
    // Parentheses, braces and nested groups are all synopsis alternations.
    assert_eq!(
        only_flags("eg brief [repo] (--graph <P> | --data-dir <D>) [--no-such-flag]"),
        ["graph", "data-dir", "no-such-flag"]
    );
    assert_eq!(
        only_flags("eg brief {--graph <P> | --data-dir <D>} --bogus"),
        ["graph", "data-dir", "bogus"]
    );
    assert_eq!(
        only_flags("eg brief ([--graph <P> | --at <C>] | --data-dir <D>) --bogus"),
        ["graph", "at", "data-dir", "bogus"]
    );
    // Alternatives written without spaces are still separate flags.
    assert_eq!(
        only_flags("eg audit x --graph <g>|--data-dir <d> {--a|--b} --c[=N]"),
        ["graph", "data-dir", "a", "b", "c"]
    );
    // After the group closes, a `|` is a pipe again.
    assert_eq!(
        only_flags("eg brief (--graph <P> | --data-dir <D>) | jq --raw-output"),
        ["graph", "data-dir"]
    );
    // An unmatched close does not hide a later pipe or group.
    assert_eq!(
        only_flags("eg brief x) --staged (--graph <P> | --at <C>) | jq --raw-output"),
        ["staged", "graph", "at"]
    );
}

#[test]
fn flag_extraction_skips_command_substitutions() {
    // Flags in `$(…)` belong to the inner command, quoted or not.
    for snippet in [
        r#"eg query symbol x --at "$(git log --oneline | head --lines 1)" --bogus"#,
        "eg query symbol x --at $(git log --oneline | head --lines 1) --bogus",
        "eg query symbol x --at $(git log -- src | (head --lines 1)) --bogus",
    ] {
        assert_eq!(only_flags(snippet), ["at", "bogus"], "{snippet}");
    }
    // Brackets inside quotes do not open a group.
    assert_eq!(
        only_flags(r#"eg query semantic "a (b" --limit 3 | jq --raw-output"#),
        ["limit"]
    );
}

#[test]
fn table_cells_unescape_pipes_in_code_spans() {
    let text = "| Command | Note |\n| --- | --- |\n\
                | `eg orient --graph g \\| head --lines 1` | pipe |\n\
                | `eg brief (--graph <P> \\| --data-dir <D>) --bogus` | alternation |\n";
    let found: Vec<_> = code_snippets(text).iter().map(|s| only_flags(s)).collect();
    assert_eq!(found, [vec!["graph"], vec!["graph", "data-dir", "bogus"]]);
}

#[test]
fn wrapped_synopsis_lines_join_into_one_invocation() {
    let text = "```\neg query orient (--graph <P> | --data-dir <D>) [--repo <id>]\n    \
                [--depth <N>] [--bogus]\n    (--at <C> | --as-of <T>)\n\
                eg query since <A>\n\n    [--not-joined]\n```\n";
    let found: Vec<_> = code_snippets(text)
        .iter()
        .flat_map(|s| invocations(s))
        .map(|inv| inv.flags)
        .collect();
    assert_eq!(
        found,
        [
            vec!["graph", "data-dir", "repo", "depth", "bogus", "at", "as-of"],
            vec![],
        ]
    );
}

#[test]
fn continuation_lines_join_into_one_invocation() {
    let text = "```sh\neg capture-bench \\\n  --input target/criterion \\\n  --bogus x\n\
                eg scan . `\n  --out g.jsonl\n```\n";
    let found: Vec<_> = code_snippets(text)
        .iter()
        .flat_map(|s| invocations(s))
        .map(|inv| inv.flags)
        .collect();
    assert_eq!(
        found,
        vec![
            vec!["input".to_string(), "bogus".to_string()],
            vec!["out".to_string()],
        ]
    );
}

#[test]
fn unknown_flags_reports_only_flags_the_command_lacks() {
    with_built_cli(|root| {
        let inv = |first: &str, second: Option<&str>, flags: &[&str]| Invocation {
            first: first.into(),
            second: second.map(Into::into),
            flags: flags.iter().map(|f| (*f).to_string()).collect(),
        };
        assert_eq!(
            unknown_flags(
                root,
                &inv("query", Some("deps"), &["graph", "no-such-flag"])
            ),
            vec!["query deps --no-such-flag".to_string()]
        );
        // `--help` is generated on every command.
        assert!(unknown_flags(root, &inv("scan", Some("src"), &["out", "help"])).is_empty());
        // An unresolved command is the subcommand check's job, not this one's.
        assert!(unknown_flags(root, &inv("no-such-command", None, &["bogus"])).is_empty());
    });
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
