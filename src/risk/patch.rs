//! Reads a change and the changes before it from Git, for `eg risk`.
//!
//! Every read is a `git` process from [`crate::git_command::git`], never
//! writes, and pins each diff option that the user's or the repository's
//! config could change, so the same commits give the same answer everywhere.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;

/// How far back past changes are read.
pub const MAX_PAST_CHANGES: usize = 1_000;

/// Diff options shared by the patch and the history read.
///
/// `--text` because a change can mark its own files binary in `.gitattributes`,
/// which would otherwise hide every line it adds.
const DIFF_OPTIONS: &[&str] = &[
    "--text",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-relative",
    "--find-renames=50%",
    "-l1000",
    "--diff-algorithm=myers",
    "--submodule=short",
    "--ignore-submodules=dirty",
];

/// A failed read of the repository.
#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    /// `git` could not run or refused.
    #[error("git {what} failed: {message}")]
    Git {
        /// The Git subcommand.
        what: String,
        /// What it reported.
        message: String,
    },
    /// `git` printed something this module cannot read.
    #[error("could not read the output of git {0}")]
    Unreadable(&'static str),
}

/// What is being reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Everything uncommitted, untracked files included, against `HEAD`.
    WorkingTree,
    /// The commit whose tree is compared with the base.
    Commit(String),
}

/// How a file changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// New file.
    Added,
    /// Changed in place.
    Modified,
    /// Removed.
    Deleted,
    /// Moved, with or without edits.
    Renamed,
}

/// One contiguous change, without context lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// First removed line, or the line an insertion follows (`0` = the top).
    pub old_start: u32,
    /// First added line, or the line a removal followed.
    pub new_start: u32,
    /// Removed lines, without the marker.
    pub removed: Vec<String>,
    /// Added lines, without the marker.
    pub added: Vec<String>,
}

impl Hunk {
    /// `true` when the hunk changes something between lines `start` and `end`
    /// (1-based, inclusive) of the old file. An insertion counts only when the
    /// lines on both sides of it are inside, so code added after an item does
    /// not count as a change to that item.
    pub fn touches_old(&self, start: u32, end: u32) -> bool {
        if self.removed.is_empty() {
            return start <= self.old_start && self.old_start < end;
        }
        let count = u32::try_from(self.removed.len()).unwrap_or(u32::MAX);
        self.old_start <= end && self.old_start.saturating_add(count - 1) >= start
    }
}

/// One changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchFile {
    /// The path after the change; the old path for a deleted file.
    pub path: String,
    /// The path before the change; `None` for a new file.
    pub old_path: Option<String>,
    /// How it changed.
    pub status: FileStatus,
    /// The changes. Empty for a pure rename or a mode change.
    pub hunks: Vec<Hunk>,
}

impl PatchFile {
    /// Lines added.
    pub fn added_lines(&self) -> u64 {
        self.hunks.iter().map(|h| h.added.len() as u64).sum()
    }
}

/// One change that landed before the base, seen from its first parent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PastChange {
    /// `(path after the change, lines added)`; binary files count 0 lines.
    pub files: Vec<(String, u64)>,
}

fn run(repo: &Path, what: &'static str, args: &[&str]) -> Result<Vec<u8>, PatchError> {
    let output = crate::git_command::git()
        .args(["-c", "core.quotePath=false", "-c", "core.excludesFile="])
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| PatchError::Git {
            what: what.to_owned(),
            message: error.to_string(),
        })?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(PatchError::Git {
            what: what.to_owned(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// The full commit ID `rev` names, or `None` when it names no commit.
pub fn resolve_commit(repo: &Path, rev: &str) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &spec,
    ];
    one_line(&run(repo, "rev-parse", &args).ok()?)
}

/// The newest commit both sides share: what a pull request is compared with.
/// `None` when the histories are unrelated.
pub fn merge_base(repo: &Path, base: &str, head: &str) -> Option<String> {
    one_line(&run(repo, "merge-base", &["merge-base", base, head]).ok()?)
}

fn one_line(bytes: &[u8]) -> Option<String> {
    let line = String::from_utf8_lossy(bytes)
        .lines()
        .next()?
        .trim()
        .to_owned();
    (!line.is_empty()).then_some(line)
}

/// The text of `path` at `commit`, or `None` when it is absent there or is not
/// UTF-8.
pub fn file_at(repo: &Path, commit: &str, path: &str) -> Option<String> {
    let bytes = run(
        repo,
        "cat-file",
        &["cat-file", "blob", &format!("{commit}:{path}")],
    )
    .ok()?;
    String::from_utf8(bytes).ok()
}

/// Reads the change from `base` to `target`, sorted by path.
pub fn read_patch(repo: &Path, base: &str, target: &Target) -> Result<Vec<PatchFile>, PatchError> {
    let mut revisions = vec![base];
    if let Target::Commit(head) = target {
        revisions.push(head);
    }
    let diff = |format: &[&str], what| {
        let mut args = vec!["diff"];
        args.extend(DIFF_OPTIONS);
        args.extend(format);
        args.extend(&revisions);
        args.push("--");
        run(repo, what, &args)
    };
    let mut files = parse_name_status(&diff(&["--name-status", "-z"], "diff --name-status")?)
        .ok_or(PatchError::Unreadable("diff --name-status"))?;
    let patch = diff(
        &[
            "-z",
            "--patch",
            "--unified=0",
            "--inter-hunk-context=0",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ],
        "diff --patch",
    )?;
    attach_hunks(&mut files, &String::from_utf8_lossy(&patch))
        .ok_or(PatchError::Unreadable("diff --patch"))?;
    if *target == Target::WorkingTree {
        let listed = run(
            repo,
            "ls-files",
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        for path in nul_fields(&listed) {
            files.push(untracked_file(repo, path));
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// An untracked file as a new file: every line is added, decoded as the lines
/// of a tracked file are, so staging it changes nothing. One that is not a
/// regular file inside the repository carries no lines.
fn untracked_file(repo: &Path, path: String) -> PatchFile {
    let full = repo.join(&path);
    let readable = std::fs::symlink_metadata(&full).is_ok_and(|meta| meta.is_file())
        && crate::fs::resolves_within_repo(repo, &full).unwrap_or(false);
    let bytes = readable.then(|| std::fs::read(&full).ok()).flatten();
    let text = String::from_utf8_lossy(bytes.as_deref().unwrap_or_default());
    let added: Vec<String> = text.lines().map(str::to_owned).collect();
    let hunks = if added.is_empty() {
        Vec::new()
    } else {
        vec![Hunk {
            old_start: 0,
            new_start: 1,
            removed: Vec::new(),
            added,
        }]
    };
    PatchFile {
        path,
        old_path: None,
        status: FileStatus::Added,
        hunks,
    }
}

fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| String::from_utf8_lossy(field).into_owned())
}

fn parse_name_status(bytes: &[u8]) -> Option<Vec<PatchFile>> {
    let mut fields = nul_fields(bytes);
    let mut files = Vec::new();
    while let Some(code) = fields.next() {
        let first = fields.next()?;
        let (status, old_path, path) = match code.as_bytes().first()? {
            b'A' => (FileStatus::Added, None, first),
            // `T` is a type change, such as a file replaced by a symlink.
            b'M' | b'T' => (FileStatus::Modified, Some(first.clone()), first),
            b'D' => (FileStatus::Deleted, Some(first.clone()), first),
            b'R' => (FileStatus::Renamed, Some(first), fields.next()?),
            _ => return None,
        };
        files.push(PatchFile {
            path,
            old_path,
            status,
            hunks: Vec::new(),
        });
    }
    Some(files)
}

/// Adds the hunks of a `git diff -z --patch --unified=0` to `files`.
///
/// Every body line is consumed by the count in its hunk header, so a changed
/// line that looks like a header (`--- a/x`) can never be read as one. `None`
/// when the text does not have that shape.
fn attach_hunks(files: &mut [PatchFile], text: &str) -> Option<()> {
    let mut lines = text.split('\n');
    let mut old_name = None;
    let mut current = None;
    while let Some(line) = lines.next() {
        if line.starts_with("diff --git ") {
            old_name = None;
            current = None;
        } else if let Some(name) = line.strip_prefix("--- ") {
            old_name = header_path(name, "a/");
        } else if let Some(name) = line.strip_prefix("+++ ") {
            // A deleted file's new side is `/dev/null`; its path is the old one.
            let path = header_path(name, "b/").or_else(|| old_name.take())?;
            current = Some(files.iter().position(|file| file.path == path)?);
        } else if line.starts_with("@@ ") {
            let (old_start, old_count, new_start, new_count) = parse_hunk_header(line)?;
            let mut take = |count: u32, marker: char| {
                (0..count)
                    .map(|_| {
                        let mut body = lines.next()?;
                        if body.starts_with('\\') {
                            // `\ No newline at end of file` ends the old side.
                            body = lines.next()?;
                        }
                        body.strip_prefix(marker).map(str::to_owned)
                    })
                    .collect::<Option<Vec<String>>>()
            };
            let removed = take(old_count, '-')?;
            let added = take(new_count, '+')?;
            files[current?].hunks.push(Hunk {
                old_start,
                new_start,
                removed,
                added,
            });
        }
    }
    Some(())
}

/// The path in a `---`/`+++` header, or `None` for `/dev/null`. Git ends the
/// name with a tab when it contains a space, and quotes it, prefix included,
/// when it contains a quote, a backslash or a control character. `-z` does not
/// change that for a patch.
fn header_path(name: &str, prefix: &str) -> Option<String> {
    let name = name.strip_suffix('\t').unwrap_or(name);
    if let Some(quoted) = name.strip_prefix('"') {
        let path = unquote(quoted.strip_suffix('"')?)?;
        return path.strip_prefix(prefix).map(str::to_owned);
    }
    name.strip_prefix(prefix).map(str::to_owned)
}

/// Undoes Git's C-style quoting. `core.quotePath=false` keeps other bytes as
/// they are, so an octal escape is always an ASCII control character.
fn unquote(quoted: &str) -> Option<String> {
    let mut path = String::with_capacity(quoted.len());
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            path.push(c);
            continue;
        }
        path.push(match chars.next()? {
            'a' => '\u{7}',
            'b' => '\u{8}',
            't' => '\t',
            'n' => '\n',
            'v' => '\u{b}',
            'f' => '\u{c}',
            'r' => '\r',
            c @ ('"' | '\\') => c,
            first => {
                let code = [Some(first), chars.next(), chars.next()]
                    .into_iter()
                    .try_fold(0, |code, digit| Some(code * 8 + digit?.to_digit(8)?))?;
                char::from_u32(code)?
            }
        });
    }
    Some(path)
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32)> {
    let (ranges, _) = line.strip_prefix("@@ -")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let part = |text: &str| match text.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((text.parse().ok()?, 1)),
    };
    let (old_start, old_count) = part(old)?;
    let (new_start, new_count) = part(new)?;
    Some((old_start, old_count, new_start, new_count))
}

/// The changes on the first-parent line up to and including `base`, newest
/// first, at most [`MAX_PAST_CHANGES`].
///
/// Each merge or direct commit is one change. A commit with no parent is left
/// out: it is the initial import, or the cut end of a shallow clone.
pub fn past_changes(repo: &Path, base: &str) -> Result<Vec<PastChange>, PatchError> {
    let limit = format!("--max-count={MAX_PAST_CHANGES}");
    let mut args = vec!["log", "--first-parent", "-m", "--numstat", "-z"];
    args.extend([
        "--format=format:%x01%P%x01",
        "--no-notes",
        "--no-show-signature",
    ]);
    args.push(&limit);
    args.extend(DIFF_OPTIONS);
    args.extend([base, "--"]);
    parse_past_changes(&run(repo, "log", &args)?).ok_or(PatchError::Unreadable("log --numstat"))
}

/// Parses `git log -z --numstat` with each commit introduced by its parents
/// between two `\x01` bytes. Only a record that starts with one is a commit: a
/// file record starts with a count, and a path can hold any byte but NUL. A
/// rename record leaves the path of its first field empty and puts the old and
/// new paths in the next two.
fn parse_past_changes(bytes: &[u8]) -> Option<Vec<PastChange>> {
    let text = String::from_utf8_lossy(bytes);
    let mut fields = text.split('\0');
    let mut changes = Vec::new();
    // Files of a commit with no parent are read into here and dropped.
    let mut parentless = PastChange::default();
    let mut has_parent = false;
    while let Some(mut field) = fields.next() {
        if let Some(commit) = field.strip_prefix('\u{1}') {
            let (parents, rest) = commit.split_once('\u{1}')?;
            has_parent = !parents.is_empty();
            if has_parent {
                changes.push(PastChange::default());
            }
            field = rest.strip_prefix('\n').unwrap_or(rest);
        }
        if field.is_empty() {
            continue;
        }
        let mut columns = field.splitn(3, '\t');
        // `-` is a binary file.
        let added = columns.next()?.parse().unwrap_or(0);
        columns.next()?;
        let mut path = columns.next()?;
        if path.is_empty() {
            fields.next()?;
            path = fields.next()?;
        }
        let change = if has_parent {
            changes.last_mut()?
        } else {
            &mut parentless
        };
        change.files.push((path.to_owned(), added));
    }
    Some(changes)
}

/// `true` when older history was never fetched, so the rank sees only part.
pub fn is_shallow(repo: &Path) -> bool {
    run(repo, "rev-parse", &["rev-parse", "--is-shallow-repository"])
        .is_ok_and(|out| out.starts_with(b"true"))
}

/// Which of `paths` exist at `commit`.
pub fn existing_paths(repo: &Path, commit: &str) -> Result<BTreeSet<String>, PatchError> {
    let out = run(
        repo,
        "ls-tree",
        &["ls-tree", "-r", "-z", "--name-only", "--full-tree", commit],
    )?;
    Ok(nul_fields(&out).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modified(path: &str) -> PatchFile {
        PatchFile {
            path: path.to_owned(),
            old_path: Some(path.to_owned()),
            status: FileStatus::Modified,
            hunks: Vec::new(),
        }
    }

    #[test]
    fn body_lines_that_look_like_headers_stay_body_lines() {
        let mut files = vec![modified("a.sql"), modified("b c.rs")];
        let text = "diff --git a/a.sql b/a.sql\n--- a/a.sql\n+++ b/a.sql\n\
                    @@ -3,2 +3 @@ ctx\n--- a/b c.rs\n-diff --git a/x b/x\n+++ b/b c.rs\n\
                    diff --git a/b c.rs b/b c.rs\n--- a/b c.rs\t\n+++ b/b c.rs\t\n\
                    @@ -7,0 +8,2 @@\n+one\n+@@ -1 +1 @@\n";
        attach_hunks(&mut files, text).expect("well-formed diff");
        assert_eq!(files[0].hunks.len(), 1);
        assert_eq!(
            files[0].hunks[0].removed,
            ["-- a/b c.rs", "diff --git a/x b/x"]
        );
        assert_eq!(files[0].hunks[0].added, ["++ b/b c.rs"]);
        assert_eq!(files[1].hunks[0].added, ["one", "@@ -1 +1 @@"]);
        assert_eq!(
            (files[1].hunks[0].old_start, files[1].hunks[0].new_start),
            (7, 8)
        );
    }

    #[test]
    fn a_missing_final_newline_is_not_a_line() {
        let mut files = vec![modified("a.rs")];
        let text = "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n\\ No newline at end of file\n\
                    +new\n\\ No newline at end of file\n";
        attach_hunks(&mut files, text).expect("well-formed diff");
        assert_eq!(files[0].hunks[0].removed, ["old"]);
        assert_eq!(files[0].hunks[0].added, ["new"]);
    }

    #[test]
    fn a_truncated_hunk_is_refused() {
        let mut files = vec![modified("a.rs")];
        let text = "--- a/a.rs\n+++ b/a.rs\n@@ -1,0 +1,3 @@\n+one\n";
        assert_eq!(attach_hunks(&mut files, text), None);
    }

    #[test]
    fn an_insertion_touches_only_what_surrounds_it() {
        let insert = |old_start| Hunk {
            old_start,
            new_start: 1,
            removed: vec![],
            added: vec!["x".to_owned()],
        };
        assert!(insert(5).touches_old(5, 9), "after the first line");
        assert!(insert(8).touches_old(5, 9), "before the last line");
        assert!(!insert(9).touches_old(5, 9), "after the last line");
        assert!(!insert(4).touches_old(5, 9), "before the first line");
        let remove = Hunk {
            old_start: 9,
            new_start: 8,
            removed: vec!["x".to_owned(); 3],
            added: vec![],
        };
        assert!(remove.touches_old(5, 9));
        assert!(remove.touches_old(11, 20));
        assert!(!remove.touches_old(12, 20));
    }

    #[test]
    fn past_changes_read_renames_binaries_and_empty_merges() {
        let log = b"\x01p1 p2\x01\n3\t1\tsrc/a.rs\0-\t-\tlogo.png\0\0\x01p3\x01\n\
                    7\t0\t\0src/old.rs\0\x01odd\nname.rs\0\0\x01p4\x01\0\x01\x01\n900\t0\tsrc/a.rs\0";
        let changes = parse_past_changes(log).expect("well-formed log");
        assert_eq!(changes.len(), 3, "the commit with no parent is left out");
        assert_eq!(
            changes[0].files,
            [("src/a.rs".to_owned(), 3), ("logo.png".to_owned(), 0)]
        );
        assert_eq!(changes[1].files, [("\u{1}odd\nname.rs".to_owned(), 7)]);
        assert!(changes[2].files.is_empty());
    }
}
