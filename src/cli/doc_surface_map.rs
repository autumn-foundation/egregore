//! Docs index check: the surface map in `CLAUDE.md` must lead a reader from
//! every command to its page, and from there to every page of `docs/cli/`.
//!
//! The usual reader is a coding agent with `CLAUDE.md` in its context. If a
//! command is not in the map, that reader does not learn that it exists, and
//! greps or rebuilds the answer by hand. The page is correct, and nobody lands
//! on it.
//!
//! The map names a command by its full path (`audit accuracy`) or without its
//! group (`deps` for `query deps`), as long as only one command ends that way.
//! Its page is `docs/cli/` plus the name as written, with spaces as hyphens.
//! When the page has another name, it follows in brackets, and it then counts
//! for the whole slash-joined list before it: `` `at` / `locate` (`query.md`) ``.
//! A bracketed `--help` says that no page exists.
//!
//! The same reader follows the paths that `--help` prints, which are the doc
//! comments of the clap types, so every docs path in a Rust comment must exist.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::doc_command_drift::with_built_cli;

/// Heading of the section of `CLAUDE.md` that holds the map.
const MAP_HEADING: &str = "## Surface map";

/// Written in place of a page for a command that only its `--help` describes.
const HELP_ONLY: &str = "--help";

fn crate_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// The table rows of the surface map.
fn map_rows() -> String {
    let guide = std::fs::read_to_string(crate_root().join("CLAUDE.md")).expect("read CLAUDE.md");
    let section = guide
        .split_once(MAP_HEADING)
        .expect("CLAUDE.md has a surface map")
        .1;
    section
        .split("\n## ")
        .next()
        .unwrap_or(section)
        .lines()
        .filter(|line| line.starts_with('|'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What the map says: the page of each command name, and every page it names.
#[derive(Debug, Default, PartialEq, Eq)]
struct SurfaceMap {
    /// Command name as written, to its page (or [`HELP_ONLY`]).
    commands: BTreeMap<String, String>,
    /// Every page named, relative to `docs/cli/` unless it has a directory.
    pages: BTreeSet<String>,
}

fn is_page(span: &str) -> bool {
    Path::new(span).extension().is_some_and(|ext| ext == "md")
}

/// Reads the code spans of the map's rows.
fn parse_map(rows: &str) -> SurfaceMap {
    let mut map = SurfaceMap::default();
    // Names of the slash-joined list that a bracketed page would apply to.
    let mut group: Vec<String> = Vec::new();
    let mut before = "";
    for (index, piece) in rows.split('`').enumerate() {
        if index % 2 == 0 {
            before = piece;
            continue;
        }
        let bracketed = before.trim() == "(";
        // A page of `docs/cli/` may be written with or without its directory.
        let piece = piece.strip_prefix("docs/cli/").unwrap_or(piece);
        if is_page(piece) || piece == HELP_ONLY {
            if piece != HELP_ONLY {
                map.pages.insert(piece.to_string());
            }
            if bracketed {
                for name in group.drain(..) {
                    map.commands.insert(name, piece.to_string());
                }
            }
            continue;
        }
        if before.trim() != "/" {
            group.clear();
        }
        map.commands
            .insert(piece.to_string(), format!("{}.md", piece.replace(' ', "-")));
        group.push(piece.to_string());
    }
    map.pages.extend(
        map.commands
            .values()
            .filter(|page| *page != HELP_ONLY)
            .cloned(),
    );
    map
}

/// The path of a page from the repository root.
fn page_path(page: &str) -> PathBuf {
    if page.contains('/') {
        PathBuf::from(page)
    } else {
        Path::new("docs/cli").join(page)
    }
}

/// Full paths (`query deps`) of the visible commands that take no subcommand.
fn leaf_commands(command: &clap::Command, prefix: &str, out: &mut Vec<String>) {
    for sub in command.get_subcommands() {
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        let path = format!("{prefix}{}", sub.get_name());
        if sub.get_subcommands().any(|nested| !nested.is_hide_set()) {
            leaf_commands(sub, &format!("{path} "), out);
        } else {
            out.push(path);
        }
    }
}

/// Commands that the map does not lead to an existing page.
fn unmapped(map: &SurfaceMap, leaves: &[String], exists: impl Fn(&Path) -> bool) -> Vec<String> {
    let short = |leaf: &str| leaf.split_once(' ').map(|(_, rest)| rest.to_string());
    let mut claims: BTreeMap<String, usize> = BTreeMap::new();
    for leaf in leaves {
        for name in std::iter::once(leaf.clone()).chain(short(leaf)) {
            *claims.entry(name).or_default() += 1;
        }
    }
    leaves
        .iter()
        .filter_map(|leaf| {
            let page = map.commands.get(leaf).or_else(|| {
                short(leaf)
                    .filter(|name| claims[name] == 1)
                    .and_then(|name| map.commands.get(&name))
            });
            match page {
                None => Some(format!("`{leaf}` is not in the map")),
                Some(page) if page != HELP_ONLY && !exists(&page_path(page)) => {
                    Some(format!("`{leaf}` leads to {page}, which does not exist"))
                }
                Some(_) => None,
            }
        })
        .collect()
}

#[test]
fn surface_map_leads_every_command_to_a_page() {
    let map = parse_map(&map_rows());
    let missing = with_built_cli(move |root| {
        let mut leaves = Vec::new();
        leaf_commands(root, "", &mut leaves);
        assert!(leaves.len() > 100, "only {} commands found", leaves.len());
        unmapped(&map, &leaves, |page| crate_root().join(page).is_file())
    });
    assert!(
        missing.is_empty(),
        "{} command(s) that the surface map in CLAUDE.md does not lead to a page:\n{}",
        missing.len(),
        missing.join("\n")
    );
}

#[test]
fn surface_map_reaches_every_cli_page() {
    let map = parse_map(&map_rows());
    let mut orphans: Vec<String> = std::fs::read_dir(crate_root().join("docs/cli"))
        .expect("read docs/cli")
        .map(|entry| entry.expect("dir entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| is_page(name) && !map.pages.contains(name))
        .collect();
    orphans.sort();
    assert!(
        orphans.is_empty(),
        "{} page(s) of docs/cli that the surface map in CLAUDE.md does not reach:\n{}",
        orphans.len(),
        orphans.join("\n")
    );

    let dead: Vec<_> = map
        .pages
        .iter()
        .filter(|page| !crate_root().join(page_path(page)).is_file())
        .collect();
    assert!(
        dead.is_empty(),
        "pages in the map that do not exist: {dead:?}"
    );
}

/// Paths of the form `docs/….md` in the comments of a Rust source text.
fn doc_paths_in_comments(source: &str) -> BTreeSet<String> {
    source
        .lines()
        .filter(|line| line.trim_start().starts_with("//"))
        .flat_map(|line| {
            line.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_')))
        })
        .map(|word| word.trim_end_matches('.'))
        .filter(|word| word.starts_with("docs/") && is_page(word))
        .map(str::to_string)
        .collect()
}

fn collect_rust(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rust(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn rust_comments_name_only_real_doc_pages() {
    let mut files = Vec::new();
    collect_rust(&crate_root().join("src"), &mut files);
    let mut dead = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file).expect("read source");
        let rel = file.strip_prefix(crate_root()).unwrap_or(&file).display();
        for page in doc_paths_in_comments(&source) {
            if !crate_root().join(&page).is_file() {
                dead.push(format!("{rel}: {page}"));
            }
        }
    }
    dead.sort();
    assert!(
        dead.is_empty(),
        "{} comment(s) (and the --help made from them) name a page that does not exist:\n{}",
        dead.len(),
        dead.join("\n")
    );
}

#[test]
fn map_pages_come_from_the_name_or_the_brackets() {
    let map = parse_map(
        "| Area | Commands | Also |\n| Q (`query`) | `deps`, `at` / `locate` (`query.md`), \
         `daemon start`, `watch` (`--help`) | `docs/cli/scan.md`, `docs/schema/mcp.md` |",
    );
    let page = |name: &str| map.commands[name].as_str();
    assert_eq!(page("deps"), "deps.md");
    assert_eq!(page("at"), "query.md");
    assert_eq!(page("locate"), "query.md");
    assert_eq!(page("daemon start"), "daemon-start.md");
    assert_eq!(page("watch"), HELP_ONLY);
    assert!(map.pages.contains("scan.md") && map.pages.contains("docs/schema/mcp.md"));
    assert!(!map.pages.contains(HELP_ONLY));
}

#[test]
fn a_short_name_counts_only_when_one_command_has_it() {
    let map = parse_map("| `list`, `deps`, `schema list` (`schema.md`), `gone` |");
    let leaves = ["protected list", "schema list", "query deps", "query gone"].map(String::from);
    let missing = unmapped(&map, &leaves, |page| !page.ends_with("gone.md"));
    assert_eq!(
        missing,
        [
            "`protected list` is not in the map",
            "`query gone` leads to gone.md, which does not exist"
        ]
    );
}

#[test]
fn doc_paths_are_read_from_comments_only() {
    let source =
        "/// See `docs/cli/a.md`, docs/adr/b.md.\nlet p = \"docs/cli/c.md\";\n    // docs/x\n";
    let found: Vec<_> = doc_paths_in_comments(source).into_iter().collect();
    assert_eq!(found, ["docs/adr/b.md", "docs/cli/a.md"]);
}
