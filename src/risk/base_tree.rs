//! Scans the tree of a commit that is not checked out.
//!
//! The commit's source files, Cargo manifests and lockfiles are copied from
//! Git objects into a private temporary directory, which is then scanned as
//! the repository itself. The user's checkout is never touched, and no Git
//! filter (`smudge`, `textconv`) runs, because blobs are read as stored.

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::ir::{CallResolution, EdgeLabel, GraphRecord, NodeKind, SnapshotHead};
use crate::scan_scope::ScanScope;
use crate::{Graph, identity::RepositoryIdentity};

/// A fixed scan time: nothing `eg risk` prints depends on when it ran.
pub const SCAN_TIME: &str = "1970-01-01T00:00:00Z";

/// Scans `commit` as `identity`, reading only paths `scope` admits.
pub fn scan_commit(
    repo: &Path,
    commit: &str,
    identity: &RepositoryIdentity,
    scope: &ScanScope,
) -> Result<Graph> {
    let copy = tempfile::Builder::new()
        .prefix("eg-risk-")
        .tempdir()
        .context("could not create a temporary directory for the base commit")?;
    write_tree(repo, commit, scope, copy.path())?;
    let head = SnapshotHead::Commit {
        sha: commit.to_owned(),
    };
    Ok(crate::scan_tree(
        copy.path(),
        identity,
        (head, false),
        SCAN_TIME,
        None,
        Some(SCAN_TIME),
        is_read,
    )?)
}

/// Whether `eg risk` reads `record`.
///
/// The rest is never stored. An ambiguous call has an edge to each candidate
/// of its name, so these edges grow with the square of the repository: they
/// were most of the memory of a run on a large one. `eg risk` counts a call
/// only when its target is certain.
pub const fn is_read(record: &GraphRecord) -> bool {
    match record {
        GraphRecord::Node { kind, .. } => matches!(
            kind,
            NodeKind::Repository
                | NodeKind::File
                | NodeKind::Module
                | NodeKind::Symbol
                | NodeKind::Import
        ),
        GraphRecord::Edge {
            label: EdgeLabel::Calls,
            resolution,
            ..
        } => matches!(resolution, None | Some(CallResolution::Resolved)),
        GraphRecord::Edge { label, .. } => matches!(
            label,
            EdgeLabel::Contains | EdgeLabel::Defines | EdgeLabel::Imports
        ),
        GraphRecord::Tombstone { .. } => true,
    }
}

/// One file to copy: its object ID and where it goes.
struct Blob {
    oid: String,
    path: PathBuf,
}

fn write_tree(repo: &Path, commit: &str, scope: &ScanScope, root: &Path) -> Result<()> {
    let listing = git_bytes(repo, &["ls-tree", "-r", "-z", "--full-tree", commit], None)?;
    let blobs: Vec<Blob> = listing
        .split(|byte| *byte == 0)
        .filter_map(|entry| wanted_blob(entry, scope))
        .collect();

    let mut request = tempfile::tempfile().context("could not create a temporary file")?;
    for blob in &blobs {
        writeln!(request, "{}", blob.oid)?;
    }
    request.seek(SeekFrom::Start(0))?;
    let contents = git_bytes(repo, &["cat-file", "--batch"], Some(request))?;

    let mut rest = contents.as_slice();
    for blob in &blobs {
        let body = next_blob(&mut rest, &blob.oid)?;
        let target = root.join(&blob.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, body)
            .with_context(|| format!("could not copy {} for the scan", blob.path.display()))?;
    }
    Ok(())
}

/// The blob in one `<mode> <type> <oid>\t<path>` entry, when the scanner reads
/// such a file. Symlinks and submodules are not files here, exactly as in the
/// working-tree scan, and a path that could leave the copy is refused.
fn wanted_blob(entry: &[u8], scope: &ScanScope) -> Option<Blob> {
    let (meta, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
    let mut fields = meta.split(' ');
    let (mode, kind, oid) = (fields.next()?, fields.next()?, fields.next()?);
    if kind != "blob" || mode == "120000" || !scope.admits(path) {
        return None;
    }
    let as_path = Path::new(path);
    let name = as_path.file_name()?.to_str()?;
    let read = crate::languages::is_supported_source(as_path)
        || matches!(name, "Cargo.toml" | "Cargo.lock");
    let inside = as_path
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    (read && inside).then(|| Blob {
        oid: oid.to_owned(),
        path: as_path.to_path_buf(),
    })
}

/// Splits the next `<oid> blob <size>\n<bytes>\n` answer off `rest`.
pub fn next_blob<'a>(rest: &mut &'a [u8], oid: &str) -> Result<&'a [u8]> {
    let answer = (|| {
        let end = rest.iter().position(|byte| *byte == b'\n')?;
        let header = std::str::from_utf8(&rest[..end]).ok()?;
        let size: usize = header
            .strip_prefix(oid)?
            .strip_prefix(" blob ")?
            .parse()
            .ok()?;
        let body = rest.get(end + 1..end + 1 + size)?;
        let after = rest.get(end + 2 + size..)?;
        Some((body, after))
    })();
    let Some((body, after)) = answer else {
        bail!("git cat-file did not return object {oid}");
    };
    *rest = after;
    Ok(body)
}

fn git_bytes(repo: &Path, args: &[&str], input: Option<fs::File>) -> Result<Vec<u8>> {
    let output = crate::git_command::git()
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(input.map_or_else(std::process::Stdio::null, Into::into))
        .output()
        .context("could not run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_entry_that_leaves_the_copy_is_refused() {
        let scope = ScanScope::default();
        let wanted = |entry: &str| wanted_blob(entry.as_bytes(), &scope).is_some();
        assert!(wanted("100644 blob abc\tsrc/a.rs"));
        assert!(wanted("100644 blob abc\tCargo.lock"));
        assert!(!wanted("100644 blob abc\t../a.rs"));
        assert!(!wanted("100644 blob abc\tsrc/../../a.rs"));
        assert!(!wanted("100644 blob abc\t/etc/a.rs"));
        assert!(!wanted("120000 blob abc\tsrc/link.rs"));
        assert!(!wanted("160000 commit abc\tsrc/module.rs"));
        assert!(!wanted("100644 blob abc\tREADME.md"));
    }

    #[test]
    fn blobs_are_split_by_size_not_by_line() {
        let mut rest: &[u8] = b"aa blob 5\nx\ny\nz\nbb blob 0\n\n";
        assert_eq!(next_blob(&mut rest, "aa").expect("first"), b"x\ny\nz");
        assert_eq!(next_blob(&mut rest, "bb").expect("second"), b"");
        assert!(next_blob(&mut rest, "cc").is_err());
        let mut missing: &[u8] = b"aa missing\n";
        assert!(next_blob(&mut missing, "aa").is_err());
    }
}
