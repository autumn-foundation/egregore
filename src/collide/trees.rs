//! Merges two commits and reads trees, without touching the repository.
//!
//! `git merge-tree` writes the merged tree as objects. They go into an empty
//! repository in a temporary directory that borrows the objects of the real
//! one. Its configuration and attributes are empty too, so no merge driver
//! that the real repository names can run.

use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail};

/// Settings of the user that would change what a merge gives.
const PINNED: &[&str] = &[
    "core.attributesFile=",
    "core.quotePath=false",
    "diff.renames=true",
    "diff.renameLimit=1000",
    "merge.conflictStyle=merge",
    "merge.directoryRenames=conflict",
    "merge.renameLimit=1000",
    "merge.renames=true",
    "merge.renormalize=false",
];

/// The repository that the merged trees are written to.
pub struct Scratch {
    dir: tempfile::TempDir,
}

/// Two commits, merged.
#[derive(Debug)]
pub struct Merged {
    pub tree: String,
    /// The files that Git could not merge.
    pub conflicts: Vec<String>,
}

/// A file of a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub oid: String,
}

/// This Git has no `merge-tree --write-tree`.
#[derive(Debug, thiserror::Error)]
#[error("git merge-tree cannot merge here; Git 2.38 or newer is needed")]
pub struct GitTooOld;

impl Scratch {
    /// A scratch repository that can read the objects of `repo`.
    pub fn new(repo: &Path) -> Result<Self> {
        let of_repo = |what: &str| -> Result<String> {
            let output = crate::git_command::git()
                .arg("-C")
                .arg(repo)
                .args(["rev-parse", "--path-format=absolute"])
                .args(what.split(' '))
                .stdin(Stdio::null())
                .output()
                .context("could not run git")?;
            Ok(String::from_utf8(checked("rev-parse", output)?)?
                .trim_end_matches(['\n', '\r'])
                .to_owned())
        };
        let dir = tempfile::Builder::new()
            .prefix("eg-collide-")
            .tempdir()
            .context("could not create a temporary directory for the merge")?;
        let scratch = Self { dir };
        let format = of_repo("--show-object-format")?;
        let output = scratch
            .git()
            .args(["init", "--quiet", "--bare", "--template="])
            .arg(format!("--object-format={format}"))
            .arg(scratch.dir.path())
            .output()
            .context("could not run git")?;
        checked("init", output)?;
        let objects = of_repo("--git-path objects")?;
        let info = scratch.dir.path().join("objects/info");
        std::fs::create_dir_all(&info)?;
        std::fs::write(info.join("alternates"), format!("{objects}\n"))?;
        // Where a shallow clone ends, or Git looks for parents it never got.
        let shallow = of_repo("--git-path shallow")?;
        if Path::new(&shallow).is_file() {
            std::fs::copy(&shallow, scratch.dir.path().join("shallow"))?;
        }
        Ok(scratch)
    }

    fn git(&self) -> Command {
        let mut command = crate::git_command::git();
        for pair in PINNED {
            command.args(["-c", pair]);
        }
        command.arg("--git-dir").arg(self.dir.path());
        // A hook that starts `eg` leaves these set.
        for name in ["GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY"] {
            command.env_remove(name);
        }
        command.stdin(Stdio::null());
        command
    }

    /// Merges two commits that share history.
    pub fn merge(&self, left: &str, right: &str) -> Result<Merged> {
        let output = self
            .git()
            .args(["merge-tree", "--write-tree", "-z", "--name-only"])
            .args(["--no-messages", left, right])
            .output()
            .context("could not run git")?;
        // 0 is a clean merge, 1 one with conflicts, 129 a wrong usage.
        let bytes = match output.status.code() {
            Some(0 | 1) => output.stdout,
            Some(129) => return Err(GitTooOld.into()),
            _ => checked("merge-tree", output)?,
        };
        let mut fields = bytes
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty())
            .map(|field| String::from_utf8_lossy(field).into_owned());
        let Some(tree) = fields.next() else {
            bail!("git merge-tree named no tree");
        };
        let mut conflicts: Vec<String> = fields.collect();
        conflicts.sort();
        conflicts.dedup();
        Ok(Merged { tree, conflicts })
    }

    /// The files of a commit or tree, by path. Links and submodules are left out.
    pub fn list(&self, tree: &str) -> Result<Vec<Entry>> {
        let output = self
            .git()
            .args(["ls-tree", "-r", "-z", "--full-tree", tree])
            .output()
            .context("could not run git")?;
        let listing = checked("ls-tree", output)?;
        Ok(listing
            .split(|byte| *byte == 0)
            .filter_map(|entry| {
                let (meta, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
                let mut fields = meta.split(' ');
                let (mode, kind, oid) = (fields.next()?, fields.next()?, fields.next()?);
                (kind == "blob" && mode != "120000").then(|| Entry {
                    path: path.to_owned(),
                    oid: oid.to_owned(),
                })
            })
            .collect())
    }

    /// The texts of `oids`, in their order.
    pub fn read(&self, oids: &[&str]) -> Result<Vec<String>> {
        let mut request = tempfile::tempfile().context("could not create a temporary file")?;
        for oid in oids {
            writeln!(request, "{oid}")?;
        }
        request.seek(SeekFrom::Start(0))?;
        let output = self
            .git()
            .args(["cat-file", "--batch"])
            .stdin(request)
            .output()
            .context("could not run git")?;
        let contents = checked("cat-file", output)?;
        let mut rest = contents.as_slice();
        oids.iter()
            .map(|oid| {
                let body = crate::risk::base_tree::next_blob(&mut rest, oid)?;
                Ok(String::from_utf8_lossy(body).into_owned())
            })
            .collect()
    }
}

fn checked(what: &str, output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!(
            "git {what} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}
