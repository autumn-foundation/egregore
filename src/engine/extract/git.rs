//! Reads commits and files from the objects of a Git repository. The checkout
//! stays as it is.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use crate::git_command::git;

use crate::engine::extract::error::ExtractError;

/// Ends a field of the log. No name or subject has it: Git removes it from
/// names, and a subject with it only loses its end.
const FIELD: char = '\u{1f}';

/// What [`Commit::read`] reads.
const FORMAT: &str = "%H%x1f%P%x1f%ct%x1f%at%x1f%an%x1f%ae%x1f%s";

/// Starts a commit in a log that lists files too. No path starts with it.
const COMMIT: char = '\u{1e}';

/// One commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub sha: String,
    /// Its parents, also when a shallow clone does not have them.
    pub parents: Vec<String>,
    /// When it was committed, in seconds.
    pub time: i64,
    /// When it was written, in seconds.
    pub authored: i64,
    pub author: String,
    pub email: String,
    pub subject: String,
}

impl Commit {
    /// Its first parent.
    pub fn parent(&self) -> Option<&str> {
        self.parents.first().map(String::as_str)
    }

    /// Reads a line of [`FORMAT`].
    fn read(line: &str) -> Result<Self, ExtractError> {
        let mut fields = line.split(FIELD);
        let mut field = || fields.next().unwrap_or_default().trim().to_owned();
        let seconds = |field: String| field.parse().map_err(|error| failed("log", error));
        let (sha, parents) = (field(), field());
        Ok(Self {
            sha,
            parents: parents.split_whitespace().map(str::to_owned).collect(),
            time: seconds(field())?,
            authored: seconds(field())?,
            author: field(),
            email: field(),
            subject: field(),
        })
    }
}

/// The files of a commit with their object IDs. A symbolic link and a submodule
/// are no files.
pub type Listing = BTreeMap<String, String>;

fn failed(what: &str, reason: impl std::fmt::Display) -> ExtractError {
    ExtractError::Git {
        what: what.to_owned(),
        reason: reason.to_string(),
    }
}

fn output(root: &Path, args: &[&str]) -> Result<Vec<u8>, ExtractError> {
    let what = args.first().copied().unwrap_or_default();
    let output = git()
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| failed(what, error))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let reason = String::from_utf8_lossy(&output.stderr);
        Err(failed(what, reason.trim()))
    }
}

/// The commits from `HEAD` along the first parents, the oldest first. `newest`
/// leaves out older ones.
pub fn commits(root: &Path, newest: Option<usize>) -> Result<Vec<Commit>, ExtractError> {
    let format = format!("--format={FORMAT}");
    let count = newest.map(|newest| format!("--max-count={newest}"));
    let mut args = vec!["log", "--first-parent", "-z", &format];
    args.extend(count.as_deref());
    // A branch named `HEAD` or a file with the name cannot take its place.
    args.extend(["HEAD", "--"]);
    let log = output(root, &args)?;
    let mut commits = Vec::new();
    for entry in log.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        commits.push(Commit::read(&String::from_utf8_lossy(entry))?);
    }
    commits.reverse();
    Ok(commits)
}

/// The other commits that `merge` brought in, the oldest first, each with its
/// `A path`, `M path` or `D path` lines against its first parent.
pub fn merged(root: &Path, merge: &Commit) -> Result<Vec<(Commit, String)>, ExtractError> {
    let [first, others @ ..] = merge.parents.as_slice() else {
        return Ok(Vec::new());
    };
    // A shallow clone does not have all of them.
    let others: Vec<&str> = others
        .iter()
        .map(String::as_str)
        .filter(|parent| has(root, parent))
        .collect();
    if others.is_empty() || !has(root, first) {
        return Ok(Vec::new());
    }
    let format = format!("--format=%x1e{FORMAT}");
    let without = format!("^{first}");
    let mut args = vec![
        "log",
        "--topo-order",
        "--reverse",
        "-z",
        "--name-status",
        "--no-renames",
        "--diff-merges=first-parent",
        &format,
    ];
    args.extend(others);
    args.extend([without.as_str(), "--"]);
    let log = output(root, &args)?;
    let mut found: Vec<(Commit, String)> = Vec::new();
    let mut entries = log
        .split(|byte| *byte == 0)
        .map(|entry| String::from_utf8_lossy(entry));
    while let Some(entry) = entries.next() {
        // A line feed is between a commit and its first file.
        let entry = entry.trim_start_matches('\n');
        if let Some(commit) = entry.strip_prefix(COMMIT) {
            found.push((Commit::read(commit)?, String::new()));
        } else if let (Some(how), Some((_, changed))) = (entry.chars().next(), found.last_mut())
            && let Some(path) = entries.next()
            && !path.contains(['\n', '\r', char::REPLACEMENT_CHARACTER])
        {
            // A file that became a link has the letter `T`.
            let how = if matches!(how, 'A' | 'D') { how } else { 'M' };
            if !changed.is_empty() {
                changed.push('\n');
            }
            changed.push(how);
            changed.push(' ');
            changed.push_str(&path);
        }
    }
    Ok(found)
}

/// The files of a commit.
pub fn listing(root: &Path, sha: &str) -> Result<Listing, ExtractError> {
    let tree = output(root, &["ls-tree", "-r", "-z", sha])?;
    let mut files = Listing::new();
    for entry in tree.split(|byte| *byte == 0) {
        // A path that is not UTF-8 has no name in the store.
        let Ok(entry) = std::str::from_utf8(entry) else {
            continue;
        };
        // `<mode> SP <type> SP <object> TAB <path>`
        let Some((about, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut about = about.split(' ');
        let (mode, kind, object) = (about.next(), about.next(), about.next());
        if let (Some(mode), Some("blob"), Some(object)) = (mode, kind, object)
            && mode != "120000"
        {
            files.insert(path.to_owned(), object.to_owned());
        }
    }
    Ok(files)
}

/// Whether the repository has the files of a commit. A shallow clone names
/// commits that it does not have.
pub fn has(root: &Path, sha: &str) -> bool {
    output(root, &["cat-file", "-e", &format!("{sha}^{{tree}}")]).is_ok()
}

/// One `git cat-file` that gives the content of many files.
#[derive(Debug)]
pub struct Contents {
    child: Child,
    ask: Option<ChildStdin>,
    answers: BufReader<ChildStdout>,
}

impl Contents {
    pub fn open(root: &Path) -> Result<Self, ExtractError> {
        let mut child = git()
            .arg("-C")
            .arg(root)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| failed("cat-file", error))?;
        let ask = child.stdin.take();
        let answers = child
            .stdout
            .take()
            .ok_or_else(|| failed("cat-file", "it has no output"))?;
        Ok(Self {
            child,
            ask,
            answers: BufReader::new(answers),
        })
    }

    /// The content of an object. `None` when the repository does not have it.
    pub fn read(&mut self, object: &str) -> Result<Option<Vec<u8>>, ExtractError> {
        self.try_read(object)
            .map_err(|error| failed("cat-file", error))
    }

    fn try_read(&mut self, object: &str) -> std::io::Result<Option<Vec<u8>>> {
        let ended = || std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        let ask = self.ask.as_mut().ok_or_else(ended)?;
        writeln!(ask, "{object}")?;
        ask.flush()?;
        // `<object> SP <type> SP <size>` or `<object> missing`
        let mut about = String::new();
        if self.answers.read_line(&mut about)? == 0 {
            return Err(ended());
        }
        let size = about.trim_end().rsplit(' ').next().unwrap_or_default();
        let Ok(size) = size.parse::<u64>() else {
            return Ok(None);
        };
        // The content ends with one line feed that is not part of it.
        let mut content = Vec::new();
        (&mut self.answers)
            .take(size + 1)
            .read_to_end(&mut content)?;
        if content.pop() != Some(b'\n') || content.len() as u64 != size {
            return Err(ended());
        }
        Ok(Some(content))
    }
}

impl Drop for Contents {
    fn drop(&mut self) {
        // It ends when nobody can ask any more. A failure leaves nothing to do.
        drop(self.ask.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The Cargo manifests and lock files of a commit, as files.
///
/// The code that reads manifests walks a directory, because a manifest means
/// something only next to those above it. So they go into a directory of
/// their own.
#[derive(Debug)]
pub struct Manifests {
    dir: tempfile::TempDir,
}

impl Manifests {
    pub fn new() -> Result<Self, ExtractError> {
        let dir = tempfile::tempdir().map_err(|error| failed("a manifest", error))?;
        Ok(Self { dir })
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// Whether a file of a commit is one of these.
    pub fn takes(path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or_default();
        name == "Cargo.toml" || name == "Cargo.lock"
    }

    /// Where a file goes. `None` for a path that would leave the directory,
    /// which only a repository made for that has.
    fn place(&self, path: &str) -> Option<PathBuf> {
        let odd =
            |part: &str| part.is_empty() || part == "." || part == ".." || part.contains('\\');
        let inside = !path.split('/').any(odd) && !Path::new(path).is_absolute();
        inside.then(|| self.root().join(path))
    }

    /// Makes a file say `content`, or be gone.
    pub fn put(&self, path: &str, content: Option<&[u8]>) -> Result<(), ExtractError> {
        let Some(place) = self.place(path) else {
            return Ok(());
        };
        let done = match (content, place.parent()) {
            (Some(content), Some(parent)) => {
                std::fs::create_dir_all(parent).and_then(|()| std::fs::write(&place, content))
            }
            _ => match std::fs::remove_file(&place) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            },
        };
        done.map_err(|error| failed(path, error))
    }
}
