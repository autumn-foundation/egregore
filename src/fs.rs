//! Filesystem discovery for local repository scans.

use std::{
    collections::HashSet,
    ffi::OsStr,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

use crate::languages;

use crate::{
    error::{CodegraphError, Result},
    normalize_path,
};

/// Source file discovered under a repository root.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SourceFile {
    /// Absolute or caller-relative path used for filesystem reads.
    pub path: PathBuf,
    /// Repository-relative portable path used in graph records.
    pub repo_relative_path: String,
}

/// File-level scan-coverage accounting captured during discovery (issue #135).
///
/// Computed over the same walked set discovery visits, so `eg scan` can report
/// how much of the repository it indexed without a second traversal. Excluded
/// directories (`.git`, `target`, nested Git worktrees) are never walked, so
/// they never appear in `files_walked` or `skipped_by_extension` (AC7).
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct ScanCoverageTally {
    /// Files the walk visited (never counting excluded-directory files).
    pub files_walked: usize,
    /// Files that matched the indexed-source filter.
    pub files_indexed: usize,
    /// Per-lowercased-extension count of walked-but-not-indexed files
    /// (`""` keys a file with no extension); a sorted map for stable output.
    pub skipped_by_extension: std::collections::BTreeMap<String, usize>,
    /// Repo-relative path -> lowercased extension for every walked file the
    /// source-filter skipped, retained so the scan can reclassify any that a
    /// later File-producing extractor (e.g. manifest dependency extraction,
    /// issue #180) nonetheless indexes with a `File` node — keeping
    /// `files_indexed` honest about what actually received a graph node. At
    /// discovery time this is populated with extension skips only on the
    /// complete (Git-tracked) walk; the fallback records none there. The scan
    /// loop additionally threads decode/unreadable skips (issue #438) into it
    /// via `record_unindexed_skip` on BOTH paths, so `reconcile_scan_coverage`
    /// folds those into `skipped_by_extension` even in the fallback (which still
    /// lacks a full extension-skip denominator). A sorted map for determinism.
    pub skipped_paths: std::collections::BTreeMap<String, String>,
    /// `true` only on the Git-tracked-files path, which yields a complete
    /// walked/skipped denominator. The non-Git filesystem-walk fallback sets
    /// this `false` (it enumerates only matching files, so it has no
    /// denominator) and never fabricates one.
    pub coverage_complete: bool,
}

impl ScanCoverageTally {
    /// Records a walked-and-matched source file that could not be indexed
    /// (issue #438): a non-UTF-8 or unreadable file skipped after the source
    /// filter already matched it. Threading its repo-relative path (keyed on the
    /// same lowercased extension discovery uses) into `skipped_paths` lets
    /// `reconcile_scan_coverage` count it under `skipped_by_extension` — since it
    /// never receives a `File` node — so it is honestly UNINDEXED and the AC4
    /// invariant `files_indexed + Σ skipped == files_walked` still holds.
    pub fn record_unindexed_skip(&mut self, repo_relative_path: String, extension: String) {
        self.skipped_paths.insert(repo_relative_path, extension);
    }
}

/// The canonical form of `repo_root`, or `repo_root` itself when it cannot be
/// resolved (a containment check then fails closed on any resolved path).
fn canonical_root(repo_root: &Path) -> PathBuf {
    repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf())
}

/// Whether `path`, with every symlink on it resolved, names a location inside
/// `repo_root`.
///
/// A repository's content is attacker-controlled: a committed symlink (which
/// `git clone` checks out as a symlink) or a shipped working tree whose
/// directory is a symlink can point a read at any file of the operator's
/// machine. Every read of a file the scan finds BY NAME goes through this
/// check, so no fact of a file outside the repository reaches the graph.
///
/// # Errors
///
/// Returns the I/O error of resolving `path`; a missing file keeps its
/// [`std::io::ErrorKind::NotFound`], so callers can still tell "absent" from
/// "present but refused".
pub fn resolves_within_repo(repo_root: &Path, path: &Path) -> std::io::Result<bool> {
    let resolved = path.canonicalize()?;
    Ok(resolved.starts_with(canonical_root(repo_root)))
}

/// Reads a file the scan found by name inside `repo_root`, refusing one that
/// resolves outside it ([`resolves_within_repo`]).
///
/// # Errors
///
/// Returns [`std::io::ErrorKind::NotFound`] when the file is absent,
/// [`std::io::ErrorKind::PermissionDenied`] when it resolves outside the
/// repository, and any other read error unchanged.
pub fn read_repo_file(repo_root: &Path, path: &Path) -> std::io::Result<String> {
    if !resolves_within_repo(repo_root, path)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "resolves outside the repository",
        ));
    }
    std::fs::read_to_string(path)
}

/// Replaces `path` with a regular file that holds `bytes`.
///
/// Every file `eg` writes under a name the operator did not type (a sidecar
/// index, the refresh cache, a store marker) goes through here. Its directory
/// is often a cloned repository, so its content is attacker-controlled: a
/// committed symlink at the final name, or at a predictable staging name,
/// would send a plain write to any file of the operator. The staging file has
/// a random name and is created exclusively, and the rename replaces a symlink
/// at `path` instead of following it. A reader sees the old content or the new
/// content, never a part of it.
///
/// A device or a pipe the operator named (`--state-file /dev/null`) is
/// written, not replaced. Git cannot carry one, so no repository plants it.
///
/// # Errors
///
/// Returns the I/O error of the write or the rename. `path` is unchanged then.
pub fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|found| {
        let kind = found.file_type();
        !kind.is_file() && !kind.is_symlink() && !kind.is_dir()
    }) {
        return std::fs::write(path, bytes);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(".egregore-");
    // The mode of the regular file it replaces, or of an ordinary new file (the
    // umask applies), not the private mode of a temporary file.
    #[cfg(unix)]
    let kept = std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|found| found.permissions());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = kept.as_ref().map_or(0o666, |kept| kept.mode() & 0o777);
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    let mut staged = builder.tempfile_in(parent)?;
    // The umask can only have narrowed the kept mode, so no content was exposed.
    #[cfg(unix)]
    if let Some(kept) = kept {
        staged.as_file().set_permissions(kept)?;
    }
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    Ok(())
}

/// Whether `path` is present and is not a symlink.
///
/// A file [`replace_file`] wrote is never a symlink, so a reader of such a
/// file treats one as absent instead of reading what it points at.
#[must_use]
pub fn exists_unlinked(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_symlink())
}

/// Discovers supported source files (Rust, Python, TypeScript, Go) under a repository root.
///
/// # Errors
///
/// Returns an error when directory traversal cannot read an entry or when a
/// discovered source file cannot be relativized against the repository root.
pub fn discover_source_files(repo_root: &Path) -> Result<Vec<SourceFile>> {
    Ok(discover_source_files_with_coverage(repo_root)?.0)
}

/// Discovers supported source files together with the file-level scan-coverage
/// tally (issue #135).
///
/// The coverage-returning variant of [`discover_source_files`]: the scan path
/// uses it to stamp a `ScanCoverage` node, while every other caller keeps the
/// tally-discarding [`discover_source_files`] signature.
///
/// # Errors
///
/// Returns an error when directory traversal cannot read an entry or when a
/// discovered source file cannot be relativized against the repository root.
pub fn discover_source_files_with_coverage(
    repo_root: &Path,
) -> Result<(Vec<SourceFile>, ScanCoverageTally)> {
    discover_files_matching(repo_root, &languages::is_supported_source)
}

/// Discovers `Cargo.toml` manifests under a repository root for dependency
/// extraction (issue #180), honoring the same Git-scope and ignore rules as
/// source discovery.
///
/// # Errors
///
/// Returns an error when directory traversal cannot read an entry or when a
/// discovered manifest cannot be relativized against the repository root.
pub fn discover_cargo_manifests(repo_root: &Path) -> Result<Vec<SourceFile>> {
    Ok(discover_files_matching(repo_root, &is_cargo_manifest)?.0)
}

/// Discovers the files whose prose can name code, Markdown and supported
/// source, under the same Git-scope, ignore and scan-scope rules as source
/// discovery.
///
/// # Errors
///
/// Returns an error when directory traversal cannot read an entry or when a
/// discovered file cannot be relativized against the repository root.
pub fn discover_prose_files(repo_root: &Path) -> Result<Vec<SourceFile>> {
    Ok(discover_files_matching(repo_root, &crate::prose_mentions::is_prose_file)?.0)
}

fn is_cargo_manifest(path: &Path) -> bool {
    path.file_name().and_then(OsStr::to_str) == Some("Cargo.toml")
}

fn discover_files_matching(
    repo_root: &Path,
    matcher: &dyn Fn(&Path) -> bool,
) -> Result<(Vec<SourceFile>, ScanCoverageTally)> {
    discover_files_matching_in_scope(repo_root, matcher, crate::scan_scope::current())
}

/// [`discover_files_matching`] under an explicit [`ScanScope`]: an out-of-scope
/// path is never walked, exactly like a path under `target/` or `.git/`, so it
/// stays out of the coverage tally as well as the result.
fn discover_files_matching_in_scope(
    repo_root: &Path,
    matcher: &dyn Fn(&Path) -> bool,
    scope: &crate::scan_scope::ScanScope,
) -> Result<(Vec<SourceFile>, ScanCoverageTally)> {
    let mut files = Vec::new();
    let mut tally = ScanCoverageTally::default();

    if crate::identity::is_repo_root(repo_root) {
        if let Some(tracked) = git_tracked_files(repo_root) {
            // Memoizes, per directory, whether it carries a nested `.git`
            // sentinel, so the ancestor scan below stats each directory at most
            // once across the whole tracked-file list (issue #404).
            let mut nested_git_cache = std::collections::HashMap::new();
            // Per parent directory: does it resolve inside the repository?
            // The index can list `vendor/lib.rs` while the working tree's
            // `vendor` is a symlink out of it (a shipped checkout); Git never
            // tracks a path beneath a symlink, so such a path is skipped like
            // a symlinked file, and nothing outside the repository is read.
            let root = canonical_root(repo_root);
            let mut parent_inside: std::collections::HashMap<PathBuf, bool> =
                std::collections::HashMap::new();
            for path in tracked {
                let is_file = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
                if !is_file {
                    continue;
                }
                let inside = path.parent().is_some_and(|parent| {
                    *parent_inside
                        .entry(parent.to_path_buf())
                        .or_insert_with(|| {
                            parent
                                .canonicalize()
                                .is_ok_and(|resolved| resolved.starts_with(&root))
                        })
                });
                if !inside {
                    continue;
                }
                let Ok(rel) = repo_relative_path(repo_root, &path) else {
                    continue;
                };
                // Excluded directories (issue #135 AC7): files under `.git`,
                // `target`, or a nested Git worktree are never walked, so they
                // never dilute the coverage denominator or the skip tally.
                let has_target_or_git = rel
                    .split('/')
                    .any(|part| part == "target" || part == ".git");
                if has_target_or_git {
                    continue;
                }
                // Excluded nested Git checkouts (issue #404): after a tracked
                // directory becomes its own checkout, `git ls-files` still lists
                // its files, but the superproject cannot verify their spans.
                // Mirror the filesystem-walk fallback's `should_descend`
                // ancestor-sentinel guard here so both branches exclude nested
                // checkouts identically, with the same excluded-directory
                // accounting (never walked, never indexed).
                if is_under_nested_git(repo_root, &path, &mut nested_git_cache) {
                    continue;
                }
                if !scope.admits(&rel) {
                    crate::scan_scope::record_exclusion();
                    continue;
                }
                // The tracked-files walk visits every non-excluded file, so it
                // yields a complete indexed-vs-skipped accounting (AC4).
                tally.files_walked += 1;
                if matcher(&path) {
                    files.push(path);
                } else {
                    let ext = lowercased_extension(&path);
                    *tally.skipped_by_extension.entry(ext.clone()).or_default() += 1;
                    tally.skipped_paths.insert(rel.clone(), ext);
                }
            }
            tally.coverage_complete = true;
        } else {
            // Git command failed, fallback
            let ignored_dirs = git_ignored_dir_prefixes(repo_root);
            collect_matching_files(
                repo_root,
                repo_root,
                matcher,
                &ignored_dirs,
                scope,
                &mut files,
            )?;
            filter_git_ignored(repo_root, &mut files);
        }
    } else {
        // Fallback to pure filesystem walk for non-Git trees
        let ignored_dirs = HashSet::new();
        collect_matching_files(
            repo_root,
            repo_root,
            matcher,
            &ignored_dirs,
            scope,
            &mut files,
        )?;
    }
    if !scope.is_unscoped() && !tally.coverage_complete {
        // The fallback walks enumerate matching files only; drop the
        // out-of-scope ones here (the tracked walk skipped them inline).
        files.retain(|path| {
            let admitted = repo_relative_path(repo_root, path).is_ok_and(|rel| scope.admits(&rel));
            if !admitted {
                crate::scan_scope::record_exclusion();
            }
            admitted
        });
    }

    // `files_indexed` is exactly the count of matched files collected, on both
    // the tracked-files walk and the fallback branches, so set it once here
    // rather than track a parallel counter (issue #135).
    tally.files_indexed = files.len();
    // The fallback branches (non-Git tree, or a failed `git ls-files`) enumerate
    // only matching files, so they carry no walked/skipped denominator. Report a
    // best-effort `files_walked == files_indexed` with `coverage_complete` left
    // `false` rather than fabricate a skip tally (issue #135).
    if !tally.coverage_complete {
        tally.files_walked = files.len();
    }

    let mut source_files: Vec<SourceFile> = files
        .into_iter()
        .map(|path| {
            let repo_relative_path = repo_relative_path(repo_root, &path)?;
            Ok(SourceFile {
                path,
                repo_relative_path,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    source_files.sort_by(|left, right| left.repo_relative_path.cmp(&right.repo_relative_path));
    Ok((source_files, tally))
}

/// The lowercased file extension of `path`, or `""` when it has none.
///
/// The single source of truth for the `skipped_by_extension` tally key, shared
/// by discovery's extension-skip classification and the decode/read-skip
/// reclassification path (issue #438) so a decode-skipped `.rs` and an
/// extension-skipped `.md` are keyed identically.
pub(crate) fn lowercased_extension(path: &Path) -> String {
    path.extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn git_tracked_files(repo_root: &Path) -> Option<Vec<PathBuf>> {
    let output = crate::git_command::git()
        .args(["-c", "core.excludesFile="])
        .args(["-c", "core.quotePath=false"])
        .arg("-C")
        .arg(repo_root)
        .args(["ls-files", "-z"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for chunk in output.stdout.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let rel_path = bytes_to_path(chunk);
        let path = repo_root.join(rel_path);
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    Some(paths)
}

fn collect_matching_files(
    repo_root: &Path,
    directory: &Path,
    matcher: &dyn Fn(&Path) -> bool,
    ignored_dirs: &HashSet<PathBuf>,
    scope: &crate::scan_scope::ScanScope,
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    let entries = std::fs::read_dir(directory).map_err(|source| CodegraphError::ReadDirectory {
        path: directory.to_path_buf(),
        source,
    })?;

    for entry in entries {
        let entry = entry.map_err(|source| CodegraphError::ReadDirectoryEntry {
            path: directory.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|source| CodegraphError::InspectPath {
                path: path.clone(),
                source,
            })?;

        if file_type.is_dir() {
            // A directory the scan scope excludes wholesale is never read, so
            // an unreadable or huge excluded tree costs nothing, like `target/`.
            let scoped_out =
                repo_relative_path(repo_root, &path).is_ok_and(|rel| scope.excludes_dir(&rel));
            if scoped_out {
                crate::scan_scope::record_exclusion();
            }
            if should_descend(&path) && !ignored_dirs.contains(&path) && !scoped_out {
                collect_matching_files(repo_root, &path, matcher, ignored_dirs, scope, files)?;
            }
        } else if file_type.is_file() && matcher(&path) {
            files.push(path);
        }
    }

    Ok(())
}

/// Returns `true` when `path` lies inside a nested Git working tree — a
/// directory strictly below `repo_root` that carries its own `.git` sentinel
/// (dir or file). This is the Git-tracked-files-branch analog of the
/// filesystem-walk fallback's `should_descend` ancestor guard (issue #404):
/// `git ls-files` keeps enumerating a directory's files after it becomes its own
/// checkout, so the superproject would otherwise index spans it cannot verify.
///
/// `repo_root`'s own `.git` is never treated as nested (the ancestor scan stops
/// at, and excludes, `repo_root`). Per-directory results are memoized in `cache`
/// so each ancestor directory is stat'd at most once across the tracked-file
/// list, keeping the check deterministic and bounded.
fn is_under_nested_git(
    repo_root: &Path,
    path: &Path,
    cache: &mut std::collections::HashMap<PathBuf, bool>,
) -> bool {
    let mut current = path.parent();
    while let Some(dir) = current {
        // Stop at (and never inspect) the scan root: its `.git` is the
        // superproject's own, not a nested checkout. Also stop defensively if we
        // somehow walked above the root.
        if dir == repo_root || !dir.starts_with(repo_root) {
            break;
        }
        let is_nested = *cache
            .entry(dir.to_path_buf())
            .or_insert_with(|| dir.join(".git").exists());
        if is_nested {
            return true;
        }
        current = dir.parent();
    }
    false
}

fn should_descend(path: &Path) -> bool {
    if path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| matches!(name, ".git" | "target"))
    {
        return false;
    }
    // Don't descend into any nested Git working tree, whose files belong to a
    // different repository and are invisible to the superproject's `git status`:
    // - submodules and linked worktrees store `.git` as a FILE (EE1); without this
    //   guard their paths also reach `git check-ignore --stdin` and can trigger a
    //   fatal exit 128 that disables gitignore filtering for the whole scan;
    // - an untracked nested clone (e.g. `vendor/`) has a `.git` DIRECTORY. Git
    //   reports it only as one untracked directory and emits no per-file status, so
    //   indexing its sources would create spans the freshness probe cannot verify
    //   (FFF2 / PR #186 follow-up).
    !path.join(".git").exists()
}

/// Runs `git ls-files --others --ignored --directory --exclude-standard -z` to
/// obtain the set of gitignored top-level directories.  Returns their absolute
/// paths so callers can skip them during traversal without descending into
/// potentially unreadable or very large subtrees.
///
/// Returns an empty set when Git is unavailable or `repo_root` is not a Git
/// work tree, preserving the filesystem-local behavior for non-Git trees.
fn git_ignored_dir_prefixes(repo_root: &Path) -> HashSet<PathBuf> {
    let Ok(output) = crate::git_command::git()
        // Override core.excludesFile to suppress user/system-level global gitignore
        // patterns (PR #186 follow-up AA1): scans must be reproducible across
        // different developer environments and must only honour repository-controlled
        // ignore rules (.gitignore, .git/info/exclude), not operator-specific globals.
        .args(["-c", "core.excludesFile="])
        .args(["-c", "core.quotePath=false"])
        .arg("-C")
        .arg(repo_root)
        .args([
            "ls-files",
            "--others",
            "--ignored",
            "--directory",
            "--exclude-standard",
            "-z",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return HashSet::new();
    };
    if !output.status.success() {
        return HashSet::new();
    }
    let mut dirs = HashSet::new();
    for chunk in output.stdout.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let rel_path = bytes_to_path(chunk);
        let mut path = repo_root.to_path_buf();
        for component in rel_path.components() {
            if let std::path::Component::Normal(part) = component {
                path.push(part);
            }
        }
        dirs.insert(path);
    }
    dirs
}

fn repo_relative_path(repo_root: &Path, path: &Path) -> Result<String> {
    let relative =
        path.strip_prefix(repo_root)
            .map_err(|_| CodegraphError::PathOutsideRepository {
                path: path.to_path_buf(),
                root: repo_root.to_path_buf(),
            })?;
    Ok(normalize_path(relative))
}

/// Removes candidate files that Git ignores at `repo_root` (issue #82 / PR #186).
///
/// Feeds the candidate paths to `git check-ignore` (read-only) and drops any it
/// reports as ignored. A no-op when Git is unavailable or `repo_root` is not in a
/// Git work tree, so non-Git trees keep their pure filesystem-local behavior.
fn filter_git_ignored(repo_root: &Path, files: &mut Vec<PathBuf>) {
    if files.is_empty() {
        return;
    }
    // Gate to the actual Git repository root (PR #186): scanning an in-repo
    // sub-directory (e.g. a test fixture inside a larger checkout) is treated as
    // `no_git` everywhere else, and applying a parent repository's `.gitignore`
    // here would let the surrounding checkout silently drop files from the graph.
    if !crate::identity::is_repo_root(repo_root) {
        return;
    }
    let rels: Vec<PathBuf> = files
        .iter()
        .map(|file| {
            let rel = file.strip_prefix(repo_root).unwrap_or(file);
            rel.components().collect()
        })
        .collect();
    let Some(ignored) = git_check_ignored(repo_root, &rels) else {
        return;
    };
    if ignored.is_empty() {
        return;
    }
    let mut idx = 0;
    files.retain(|_| {
        let keep = !ignored.contains(&rels[idx]);
        idx += 1;
        keep
    });
}

/// Runs `git check-ignore -z --stdin` for `rels` under `repo_root`, returning the
/// set of ignored relative paths.
///
/// Returns `None` when Git is unavailable or `repo_root` is not a Git work tree
/// (exit code 128), in which case no filtering is applied. Exit code 1 ("nothing
/// ignored") is a normal, non-error result. The probe is strictly read-only.
fn git_check_ignored(repo_root: &Path, rels: &[PathBuf]) -> Option<HashSet<PathBuf>> {
    let mut child = crate::git_command::git()
        // Suppress user/system-level global gitignore (core.excludesFile) so the
        // scan is reproducible across developer environments; only honour
        // repository-controlled rules (.gitignore, .git/info/exclude) (AA1).
        .args(["-c", "core.excludesFile="])
        .args(["-c", "core.quotePath=false"])
        .arg("-C")
        .arg(repo_root)
        .args(["check-ignore", "-z", "--stdin"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    // Write the NUL-separated paths from a dedicated thread so a large stdin
    // cannot deadlock against a filling stdout pipe.
    let mut stdin = child.stdin.take()?;
    let mut payload = Vec::new();
    for rel in rels {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            payload.extend_from_slice(rel.as_os_str().as_bytes());
        }
        #[cfg(not(unix))]
        {
            payload.extend_from_slice(rel.to_string_lossy().as_bytes());
        }
        payload.push(0);
    }
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
    });

    let output = child.wait_with_output().ok();
    let _ = writer.join();
    let output = output?;

    let code = output.status.code();
    if code != Some(0) && code != Some(1) {
        return None;
    }
    let mut ignored = HashSet::new();
    for chunk in output.stdout.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let path = bytes_to_path(chunk);
        ignored.insert(path.components().collect());
    }
    Some(ignored)
}

#[cfg(all(test, unix))]
mod containment_tests {
    use super::{read_repo_file, resolves_within_repo};

    #[test]
    fn a_plain_file_and_an_inner_symlink_stay_inside() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join("a")).expect("mkdir");
        std::fs::write(repo.join("a/Cargo.lock"), "inside").expect("write");
        std::os::unix::fs::symlink("a/Cargo.lock", repo.join("Cargo.lock")).expect("symlink");
        assert!(resolves_within_repo(&repo, &repo.join("a/Cargo.lock")).expect("resolve"));
        assert_eq!(
            read_repo_file(&repo, &repo.join("Cargo.lock")).expect("read"),
            "inside"
        );
    }

    #[test]
    fn a_link_out_is_refused_and_a_missing_file_stays_not_found() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir");
        std::fs::write(temp.path().join("secret"), "outside").expect("write");
        std::os::unix::fs::symlink("../secret", repo.join("Cargo.lock")).expect("symlink");
        // `repo-evil` shares the prefix `repo` but is a sibling, not a child.
        std::fs::create_dir_all(temp.path().join("repo-evil")).expect("mkdir sibling");
        std::fs::write(temp.path().join("repo-evil/x"), "sibling").expect("write");
        std::os::unix::fs::symlink("../repo-evil/x", repo.join("x")).expect("symlink");

        assert!(!resolves_within_repo(&repo, &repo.join("Cargo.lock")).expect("resolve"));
        assert!(!resolves_within_repo(&repo, &repo.join("x")).expect("resolve"));
        assert_eq!(
            read_repo_file(&repo, &repo.join("Cargo.lock"))
                .expect_err("refused")
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            read_repo_file(&repo, &repo.join("absent"))
                .expect_err("absent")
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn a_relative_root_resolves_like_an_absolute_one() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join("sub")).expect("mkdir");
        std::fs::write(repo.join("sub/f"), "x").expect("write");
        let dotted = repo.join("sub").join("..");
        assert!(resolves_within_repo(&dotted, &repo.join("sub/f")).expect("resolve"));
    }
}
