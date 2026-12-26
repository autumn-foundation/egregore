//! Reads the names that a repository's prose gives to code: the code spans
//! (`` `like_this()` ``) of its Markdown files and of its source comments.
//!
//! Only a span that is a code handle as a whole is kept: a source file path,
//! or a symbol name such as `module::name`, `Type.method` or `name()`. Other
//! prose never leaves this module. Comments are found with Tree-sitter, so a
//! backtick in a string literal is not one.
//!
//! The same walk collects the words of the code outside comments, which tells
//! a name that is gone from one the code still uses for something else.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use tree_sitter::{Node, Parser};

use crate::error::Result;
use crate::fs::{SourceFile, discover_prose_files, lowercased_extension, read_repo_file};
use crate::languages::{Language, detect, detect_path, normalize_line_endings};

/// The kind of text a mention stands in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MentionSource {
    /// A comment in a source file.
    CodeComment,
    /// A Markdown file, outside its fenced code blocks.
    Markdown,
}

impl MentionSource {
    /// The stable snake-case label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CodeComment => "code_comment",
            Self::Markdown => "markdown",
        }
    }
}

/// A code span that names code.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CodeHandle {
    /// A source file path, `/`-separated, without a `./` or a line suffix.
    File(String),
    /// A symbol name.
    Symbol {
        /// Its segments, outermost first, without `crate`, `self`, `super`.
        segments: Vec<String>,
        /// Written with a call's parentheses: `name()`.
        called: bool,
    },
}

impl CodeHandle {
    /// Reads `span` as one handle; `None` when it is anything else.
    ///
    /// Arguments in a call's parentheses are dropped, so what a handle holds
    /// is identifiers or a path, never free text.
    #[must_use]
    pub fn parse(span: &str) -> Option<Self> {
        let span = span.trim();
        if let Some(path) = file_path(span) {
            return Some(Self::File(path));
        }
        let (name, called) = match span.split_once('(') {
            Some((name, rest)) if rest.ends_with(')') => (name, true),
            Some(_) => return None,
            None => (span, false),
        };
        let mut segments: Vec<String> = name
            .split("::")
            .flat_map(|part| part.split('.'))
            .map(str::to_owned)
            .collect();
        if !segments.iter().all(|segment| is_identifier(segment)) {
            return None;
        }
        let qualifier = |segment: &String| {
            matches!(
                segment.as_str(),
                "crate" | "self" | "Self" | "super" | "this"
            )
        };
        let start = segments.iter().take_while(|s| qualifier(s)).count();
        segments.drain(..start);
        (!segments.is_empty()).then_some(Self::Symbol { segments, called })
    }

    /// The handle as text: the path, or the segments joined with `::`.
    #[must_use]
    pub fn display(&self) -> String {
        match self {
            Self::File(path) => path.clone(),
            Self::Symbol { segments, called } => {
                format!("{}{}", segments.join("::"), if *called { "()" } else { "" })
            }
        }
    }
}

fn is_identifier(text: &str) -> bool {
    text.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// `span` as a source file path, without its `:line` or `:line-line` suffix.
fn file_path(span: &str) -> Option<String> {
    let is_position = |text: &str| {
        text.starts_with(|c: char| c.is_ascii_digit())
            && text.chars().all(|c| c.is_ascii_digit() || c == '-')
    };
    let mut path = span;
    while let Some((head, position)) = path.rsplit_once(':')
        && is_position(position)
    {
        path = head;
    }
    let path = path.strip_prefix("./").unwrap_or(path);
    let plain = path
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '@' | '+'));
    let whole = path
        .split('/')
        .all(|part| !part.is_empty() && part != ".." && part != ".");
    (plain && whole && detect(path).is_some()).then(|| path.to_owned())
}

/// One handle at one place in the prose.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProseMention {
    /// The file that holds it, relative to the repository root.
    pub repo_relative_path: String,
    /// The line that holds it, from 1.
    pub line: usize,
    /// The kind of text around it.
    pub source: MentionSource,
    /// What it names.
    pub handle: CodeHandle,
}

/// Everything read from one working tree.
#[derive(Debug, Clone, Default)]
pub struct ProseCorpus {
    /// Each handle once per line, sorted by path, line, then handle.
    pub mentions: Vec<ProseMention>,
    /// Every word of the source files outside their comments.
    pub code_words: HashSet<String>,
    /// The source files in the tree.
    pub source_paths: BTreeSet<String>,
    /// The Markdown files read.
    pub markdown_paths: BTreeSet<String>,
    /// Files that could not be read as UTF-8 or parsed.
    pub unread_paths: BTreeSet<String>,
}

/// Whether [`read_prose`] reads the file at `path`.
#[must_use]
pub fn is_prose_file(path: &Path) -> bool {
    is_markdown(path) || detect_path(path).is_some()
}

fn is_markdown(path: &Path) -> bool {
    matches!(lowercased_extension(path).as_str(), "md" | "markdown")
}

/// Reads the prose of the working tree at `repo_root`: the files Git tracks,
/// within the configured scan scope. A file outside the root (through a
/// symlink) is never read.
///
/// # Errors
///
/// Returns an error when the tree cannot be walked.
pub fn read_prose(repo_root: &Path) -> Result<ProseCorpus> {
    let files = discover_prose_files(repo_root)?;
    let read = crate::parallel::parallel_map_with(
        files,
        || (),
        |(), file: SourceFile| {
            let prose = read_repo_file(repo_root, &file.path).ok().and_then(|text| {
                read_file(&file.repo_relative_path, &normalize_line_endings(&text))
            });
            (file, prose)
        },
    );
    let mut corpus = ProseCorpus::default();
    for (file, prose) in read {
        let path = file.repo_relative_path;
        match prose {
            Some(prose) => {
                corpus.mentions.extend(prose.mentions);
                corpus.code_words.extend(prose.code_words);
                if is_markdown(&file.path) {
                    corpus.markdown_paths.insert(path);
                    continue;
                }
            }
            None => {
                corpus.unread_paths.insert(path.clone());
            }
        }
        if !is_markdown(&file.path) {
            corpus.source_paths.insert(path);
        }
    }
    corpus.mentions.sort();
    corpus.mentions.dedup();
    Ok(corpus)
}

#[derive(Default)]
struct FileProse {
    mentions: Vec<ProseMention>,
    code_words: HashSet<String>,
}

fn read_file(path: &str, text: &str) -> Option<FileProse> {
    let Some(language) = detect(path) else {
        let mut prose = FileProse::default();
        for (index, line) in unfenced_lines(text) {
            push_mentions(&mut prose, path, index + 1, MentionSource::Markdown, line);
        }
        return Some(prose);
    };
    let mut parser = Parser::new();
    parser.set_language(&grammar(language, path)).ok()?;
    let tree = parser.parse(text, None)?;
    let mut prose = FileProse::default();
    let mut code_from = 0;
    for comment in comments(tree.root_node()) {
        push_words(
            &mut prose.code_words,
            &text[code_from..comment.start_byte()],
        );
        code_from = comment.end_byte();
        let first = comment.start_position().row + 1;
        for (index, line) in text[comment.byte_range()].lines().enumerate() {
            push_mentions(
                &mut prose,
                path,
                first + index,
                MentionSource::CodeComment,
                line,
            );
        }
    }
    push_words(&mut prose.code_words, &text[code_from..]);
    Some(prose)
}

fn grammar(language: Language, path: &str) -> tree_sitter::Language {
    match language {
        Language::Rust => tree_sitter_rust::LANGUAGE.into(),
        Language::Python => tree_sitter_python::LANGUAGE.into(),
        Language::TypeScript if lowercased_extension(Path::new(path)) == "tsx" => {
            tree_sitter_typescript::LANGUAGE_TSX.into()
        }
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Language::Go => tree_sitter_go::LANGUAGE.into(),
    }
}

/// The comment nodes under `root`, in source order. An explicit cursor walk,
/// so deep nesting cannot overflow the stack.
fn comments(root: Node<'_>) -> Vec<Node<'_>> {
    let mut found = Vec::new();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let is_comment = matches!(node.kind(), "comment" | "line_comment" | "block_comment");
        if is_comment {
            found.push(node);
        }
        if !is_comment && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return found;
            }
        }
    }
}

fn push_words(words: &mut HashSet<String>, code: &str) {
    for word in code.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if !word.is_empty() && !words.contains(word) {
            words.insert(word.to_owned());
        }
    }
}

fn push_mentions(
    prose: &mut FileProse,
    path: &str,
    line: usize,
    source: MentionSource,
    text: &str,
) {
    prose.mentions.extend(
        code_spans(text)
            .filter_map(CodeHandle::parse)
            .map(|handle| ProseMention {
                repo_relative_path: path.to_owned(),
                line,
                source,
                handle,
            }),
    );
}

/// The lines of a Markdown text outside its fenced code blocks, with their
/// indexes. A fence closes on a run of its own character at least as long.
fn unfenced_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut fence: Option<(char, usize)> = None;
    text.lines().enumerate().filter(move |(_, line)| {
        // A fence in a list item or a quote is indented or prefixed. Only an
        // opening fence can share its line with the item's marker.
        let line = if fence.is_none() {
            after_item_markers(line)
        } else {
            line.trim_start_matches(CONTAINER_INDENT)
        };
        let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'));
        let run = mark.map_or(0, |mark| line.chars().take_while(|c| *c == mark).count());
        match (fence, mark) {
            (None, Some(mark)) if run >= 3 && !line[run..].contains('`') => {
                fence = Some((mark, run));
                false
            }
            (Some((open, length)), Some(mark))
                if mark == open && run >= length && line[run..].trim().is_empty() =>
            {
                fence = None;
                false
            }
            (open, _) => open.is_none(),
        }
    })
}

/// What indents or quotes a line inside a list item or a block quote.
const CONTAINER_INDENT: [char; 3] = [' ', '\t', '>'];

/// The line without its indent, its quote marks and its list markers: `-`, `*`,
/// `+`, `1.` or `1)`, each followed by a blank.
fn after_item_markers(line: &str) -> &str {
    let mut line = line.trim_start_matches(CONTAINER_INDENT);
    loop {
        let unnumbered = line.trim_start_matches(|c: char| c.is_ascii_digit());
        let markers: &[char] = if unnumbered.len() == line.len() {
            &['-', '*', '+']
        } else {
            &['.', ')']
        };
        match unnumbered.strip_prefix(markers) {
            Some(rest) if rest.starts_with([' ', '\t']) => {
                line = rest.trim_start_matches(CONTAINER_INDENT);
            }
            _ => return line,
        }
    }
}

/// The code spans of one line: the text between two backtick runs of equal
/// length. An unmatched run opens nothing.
fn code_spans(line: &str) -> impl Iterator<Item = &str> {
    let mut rest = line;
    std::iter::from_fn(move || {
        loop {
            let open = rest.find('`')?;
            let run = backticks(&rest[open..]);
            let after = &rest[open + run..];
            let Some(close) = closing_run(after, run) else {
                rest = after;
                continue;
            };
            rest = &after[close + run..];
            return Some(&after[..close]);
        }
    })
}

fn backticks(text: &str) -> usize {
    text.bytes().take_while(|b| *b == b'`').count()
}

fn closing_run(text: &str, length: usize) -> Option<usize> {
    let mut at = 0;
    while let Some(found) = text[at..].find('`') {
        let run = backticks(&text[at + found..]);
        if run == length {
            return Some(at + found);
        }
        at += found + run;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbol(span: &str) -> Option<String> {
        match CodeHandle::parse(span)? {
            handle @ CodeHandle::Symbol { .. } => Some(handle.display()),
            CodeHandle::File(path) => Some(format!("file {path}")),
        }
    }

    #[test]
    fn a_span_is_a_handle_as_a_whole_or_not_at_all() {
        for (span, expected) in [
            ("a::b", Some("a::b")),
            ("Store.open", Some("Store::open")),
            ("crate::fs::walk()", Some("fs::walk()")),
            ("walk(root, secret)", Some("walk()")),
            ("super::super::x", Some("x")),
            ("src/fs.rs", Some("file src/fs.rs")),
            ("./src/fs.rs:12", Some("file src/fs.rs")),
            ("src/fs.rs:12-40", Some("file src/fs.rs")),
            ("src/fs.rs:12:4", Some("file src/fs.rs")),
            ("cargo test", None),
            ("Vec<Foo>", None),
            ("--flag", None),
            ("src/*.rs", None),
            ("../fs.rs", None),
            ("https://x.test/a.rs", None),
            ("docs/a.md", None),
            ("a::", None),
            ("12", None),
            ("self", None),
            ("", None),
        ] {
            assert_eq!(symbol(span).as_deref(), expected, "{span:?}");
        }
    }

    #[test]
    fn code_spans_pair_runs_of_equal_length() {
        let spans = |line| code_spans(line).collect::<Vec<_>>();
        assert_eq!(spans("a `b` c ``d ` e`` `f`"), ["b", "d ` e", "f"]);
        assert_eq!(spans("open ` only"), Vec::<&str>::new());
        assert_eq!(spans("`` x `y`"), ["y"]);
    }

    #[test]
    fn fenced_blocks_are_not_prose() {
        let text =
            "one\n```rust\n`a`\n~~~\n```\ntwo\n> ~~~~\n~~~\n~~~~\nthree\n```inline``` four\n";
        let kept: Vec<_> = unfenced_lines(text).collect();
        assert_eq!(
            kept,
            [
                (0, "one"),
                (5, "two"),
                (9, "three"),
                (10, "```inline``` four")
            ]
        );
    }

    #[test]
    fn a_fence_opened_on_a_list_item_line_is_a_fence() {
        for marker in ["-", "*", "+", "1.", "12)", "> -", "- 1."] {
            // A marker line inside the block does not close it.
            let text = format!("{marker} ```rust\n  `a`\n- ```\n  ```\ntwo\n");
            let kept: Vec<_> = unfenced_lines(&text).collect();
            assert_eq!(kept, [(4, "two")], "{marker}");
        }
        for text in ["-```\ntwo", "1```\ntwo", "a. ```\ntwo", "- `a`\ntwo"] {
            assert_eq!(unfenced_lines(text).count(), 2, "{text}");
        }
    }

    fn read(path: &str, text: &str) -> (Vec<String>, HashSet<String>) {
        let prose = read_file(path, text).expect("reads");
        let mentions = prose
            .mentions
            .iter()
            .map(|m| format!("{}:{}", m.line, m.handle.display()))
            .collect();
        (mentions, prose.code_words)
    }

    #[test]
    fn comments_give_mentions_and_the_rest_gives_words_in_every_language() {
        for (path, text) in [
            (
                "a.rs",
                "/// See `m::gone`.\nfn live() { \"`no::span`\"; }\n/* x\n `far()` */\n",
            ),
            (
                "a.py",
                "# See `m.gone`.\ndef live():\n    # `far()`\n    return '`no.span`'\n",
            ),
            (
                "a.ts",
                "// See `m.gone`.\nfunction live() { return \"`no.span`\"; }\n/* x\n `far()` */\n",
            ),
            (
                "a.tsx",
                "// See `m.gone`.\nconst live = <a>no span</a>;\n/* x\n `far()` */\n",
            ),
            (
                "a.go",
                "// See `m.gone`.\npackage live\nvar s = \"no span\"\n// `far()`\n",
            ),
        ] {
            let (mentions, words) = read(path, text);
            let line = if path == "a.py" { 3 } else { 4 };
            assert_eq!(
                mentions,
                ["1:m::gone".to_owned(), format!("{line}:far()")],
                "{path}"
            );
            assert!(words.contains("live") && words.contains("no"), "{path}");
            assert!(!words.contains("gone") && !words.contains("far"), "{path}");
        }
    }
}
