//! Private, self-reclaiming directories for read-only store copies.
//!
//! `AletheiaDB` has no read-only open: opening a store replays its WAL and
//! persists index files into the directory opened. Every read of an operator's
//! store therefore opens a private copy of it, and this module owns where those
//! copies live and how they go away.
//!
//! Two properties a plain `tempfile::TempDir` lacks:
//!
//! - **Reclaimed after `process::exit` and crashes.** The CLI ends most
//!   refusals with `std::process::exit`, which runs no destructors, so a
//!   `TempDir` guard leaked a full store copy on every such read. Here each
//!   slot is owned by an OS file lock held for the copy's lifetime. The OS
//!   drops that lock however the process ends, and every later claim deletes
//!   the directory of any slot whose lock is free.
//! - **Stable names.** `AletheiaDB` prints some load diagnostics (a skipped
//!   vector index, for one) with the opened path straight to stderr. A random
//!   path made those refusals differ run to run; a slot name is a pure
//!   function of the store path and how many reads of it are live.
//!
//! Layout, under a per-user private parent `<temp>/egregore-read-copies[-<uid>]`
//! (mode 0700 on Unix, refused if it is a symlink or someone else's):
//! `<store hash>-<slot>.lock` (kept forever, zero bytes) and
//! `<store hash>-<slot>/` (the copy, removed on drop or by the next claim).
//! `.claim.lock` serializes claims, so a reclaim probe of a slot lock never
//! collides with another claim's try-lock of the same slot. Lock files are
//! never deleted: unlinking a lock file another process has
//! open would let two claimants lock two different inodes for one slot.

use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

/// Slots tried per store before a claim gives up.
const SLOTS_PER_STORE: usize = 64;

/// A claimed private directory for one read's store copy. Removed on drop;
/// if the process ends without dropping it, the next claim (by any store)
/// removes it.
#[derive(Debug)]
pub struct ReadCopyDir {
    path: PathBuf,
    // Held (locked) for the directory's lifetime; dropped after the removal.
    _lock: File,
}

impl ReadCopyDir {
    /// Claims the lowest free slot for a copy of the store at `data_dir`,
    /// reclaiming every abandoned slot in the parent first.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the private parent cannot be created or is
    /// unsafe (a symlink, or not owned by this user / group-or-world
    /// accessible on Unix), or when every slot for this store is held by a
    /// live read.
    pub fn claim(data_dir: &Path) -> io::Result<Self> {
        Self::claim_in(&default_parent()?, data_dir)
    }

    /// [`Self::claim`] under an explicit parent directory (tests).
    pub fn claim_in(parent: &Path, data_dir: &Path) -> io::Result<Self> {
        ensure_private_parent(parent)?;
        // Every slot-lock probe happens under this parent-wide lock, so a
        // busy slot lock below always means a live read, never another
        // claimant's reclaim probe (which made a sequential read skip to a
        // higher slot and changed the path in stderr diagnostics). Held only
        // for the claim; a live read holds just its own slot lock.
        let _claiming = lock_claim_mutex(parent)?;
        reclaim_abandoned(parent);
        let stem = store_stem(data_dir);
        for slot in 0..SLOTS_PER_STORE {
            let name = format!("{stem}-{slot}");
            let Some(lock) = try_lock_slot(&parent.join(format!("{name}.lock")))? else {
                continue;
            };
            let path = parent.join(&name);
            remove_if_present(&path)?;
            fs::create_dir(&path)?;
            return Ok(Self { path, _lock: lock });
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "all {SLOTS_PER_STORE} read-copy slots for this store under {} are held by live reads",
                parent.display()
            ),
        ))
    }

    /// The claimed directory. Empty when claimed.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ReadCopyDir {
    fn drop(&mut self) {
        // The lock is still held here, so no other claimant can be reusing
        // the slot while it is removed.
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Copies the regular files and directories under `src` into `dst`.
/// Symlinks and other non-regular entries are skipped.
pub fn copy_store_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_store_tree(&entry.path(), &to)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn default_parent() -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let uid = current_uid()?;
        Ok(std::env::temp_dir().join(format!("egregore-read-copies-{uid}")))
    }
    #[cfg(not(unix))]
    {
        // The Windows temp dir is already per user.
        Ok(std::env::temp_dir().join("egregore-read-copies"))
    }
}

/// The effective uid, read off a file this process just created (the crate
/// forbids the `unsafe` a `geteuid` call needs).
#[cfg(unix)]
fn current_uid() -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(tempfile::tempfile()?.metadata()?.uid())
}

/// `blake3(store path)` prefix: the canonical path when it resolves, so two
/// spellings of one store share slots.
fn store_stem(data_dir: &Path) -> String {
    let identity = fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let digest = blake3::hash(identity.as_os_str().as_encoded_bytes()).to_hex();
    digest.as_str()[..16].to_owned()
}

fn ensure_private_parent(parent: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(parent) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(parent)?;
    let unsafe_parent = |why: &str| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("read-copy directory {} {why}", parent.display()),
        )
    };
    if !meta.is_dir() {
        return Err(unsafe_parent("is not a plain directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != current_uid()? {
            return Err(unsafe_parent("is owned by another user"));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(unsafe_parent("is accessible to other users"));
        }
    }
    Ok(())
}

/// Name of the parent-wide lock that serializes claims (never a slot: it has
/// no `<hash>-<slot>` stem, and reclaim skips it).
const CLAIM_LOCK: &str = ".claim.lock";

/// Takes the parent-wide claim lock, waiting for any other claim to finish.
fn lock_claim_mutex(parent: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(CLAIM_LOCK))?;
    file.lock()?;
    Ok(file)
}

/// Opens and try-locks a slot's lock file. `Ok(None)` when a live read holds it.
fn try_lock_slot(lock_path: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes the copy of every slot in `parent` whose lock is free: its read
/// ended without dropping its guard (`process::exit`, a crash, a kill).
/// Best effort; a slot that cannot be checked is left for a later claim.
fn reclaim_abandoned(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "lock")
            || path.file_name().is_some_and(|name| name == CLAIM_LOCK)
        {
            continue;
        }
        if let Ok(Some(_held)) = try_lock_slot(&path) {
            let _ = remove_if_present(&path.with_extension(""));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent(temp: &tempfile::TempDir) -> PathBuf {
        temp.path().join("copies")
    }

    /// Runs a test of this module in a child copy of this test binary, with
    /// nothing else running. `true` in that child, which then does the test.
    ///
    /// In the shared test process, other tests spawn processes. A fork shares
    /// the open lock descriptions until its `exec`, and so holds a slot lock
    /// that was just dropped for a moment.
    fn alone(test: &str) -> bool {
        const CHILD: &str = "EGREGORE_READ_COPY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("--exact")
            .arg(format!("adapters::read_copy::tests::{test}"))
            .args(["--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .expect("run the isolated child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated run failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    #[test]
    fn sequential_reads_of_one_store_reuse_the_same_slot() {
        if !alone("sequential_reads_of_one_store_reuse_the_same_slot") {
            return;
        }
        let temp = tempfile::tempdir().expect("temp");
        let store = temp.path().join("store");
        let first = ReadCopyDir::claim_in(&parent(&temp), &store).expect("claim");
        let first_path = first.path().to_path_buf();
        drop(first);
        assert!(!first_path.exists(), "drop removes the copy");
        let second = ReadCopyDir::claim_in(&parent(&temp), &store).expect("claim");
        assert_eq!(second.path(), first_path);
    }

    /// Another store's claim probes every slot lock while reclaiming. That
    /// probe must never make a sequential read of this store skip to a
    /// higher slot: the slot name reaches `AletheiaDB`'s stderr diagnostics,
    /// so a skipped slot made `semantic_index_unreadable`'s
    /// byte-identical-refusal test fail in CI (`…-0/` vs `…-1/`).
    ///
    /// Runs [`alone`], so this is about that probe and not about a fork.
    #[test]
    fn another_stores_reclaim_never_bumps_a_sequential_read_off_its_slot() {
        if !alone("another_stores_reclaim_never_bumps_a_sequential_read_off_its_slot") {
            return;
        }
        let temp = tempfile::tempdir().expect("temp");
        let copies = parent(&temp);
        let store = temp.path().join("store");
        let expected = ReadCopyDir::claim_in(&copies, &store)
            .expect("claim")
            .path()
            .to_path_buf();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let prober = {
            let (copies, other, stop) = (copies.clone(), temp.path().join("other"), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    drop(ReadCopyDir::claim_in(&copies, &other).expect("other claim"));
                }
            })
        };
        let mut bumped = 0;
        for _ in 0..2_000 {
            let read = ReadCopyDir::claim_in(&copies, &store).expect("claim");
            if read.path() != expected {
                bumped += 1;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        prober.join().expect("prober");
        assert_eq!(
            bumped,
            0,
            "sequential reads must all reuse {}",
            expected.display()
        );
    }

    #[test]
    fn concurrent_reads_of_one_store_get_distinct_slots() {
        let temp = tempfile::tempdir().expect("temp");
        let store = temp.path().join("store");
        let a = ReadCopyDir::claim_in(&parent(&temp), &store).expect("claim a");
        let b = ReadCopyDir::claim_in(&parent(&temp), &store).expect("claim b");
        assert_ne!(a.path(), b.path());
        fs::write(a.path().join("marker"), b"a").expect("write");
        assert!(a.path().join("marker").exists(), "b never touched a's slot");
    }

    #[test]
    fn different_stores_get_different_slots() {
        let temp = tempfile::tempdir().expect("temp");
        let a = ReadCopyDir::claim_in(&parent(&temp), &temp.path().join("a")).expect("a");
        let b = ReadCopyDir::claim_in(&parent(&temp), &temp.path().join("b")).expect("b");
        assert_ne!(a.path(), b.path());
    }

    /// A read that ended through `process::exit` (no destructor) leaves its
    /// slot directory behind with the lock released; the next claim of ANY
    /// store removes it, and the same store gets the same slot back.
    #[test]
    fn an_abandoned_copy_is_reclaimed_by_the_next_claim() {
        let temp = tempfile::tempdir().expect("temp");
        let parent = parent(&temp);
        let store = temp.path().join("store");
        // What a read that ended through `process::exit` leaves: its slot's
        // lock file (released by the OS) and its copy directory.
        fs::create_dir_all(&parent).expect("parent");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).expect("chmod");
        }
        let abandoned_path = parent.join(format!("{}-0", store_stem(&store)));
        fs::create_dir(&abandoned_path).expect("slot dir");
        fs::write(abandoned_path.with_extension("lock"), b"").expect("lock file");
        fs::write(abandoned_path.join("stale"), b"x").expect("write");

        let other = ReadCopyDir::claim_in(&parent, &temp.path().join("other")).expect("claim");
        assert!(
            !abandoned_path.exists(),
            "another store's claim reclaimed it"
        );
        drop(other);

        let again = ReadCopyDir::claim_in(&parent, &store).expect("claim");
        assert_eq!(again.path(), abandoned_path);
        assert!(
            !again.path().join("stale").exists(),
            "the slot starts empty"
        );
    }

    #[test]
    fn a_live_copy_is_never_reclaimed() {
        let temp = tempfile::tempdir().expect("temp");
        let parent = parent(&temp);
        let live = ReadCopyDir::claim_in(&parent, &temp.path().join("s")).expect("claim");
        fs::write(live.path().join("data"), b"x").expect("write");
        let _other = ReadCopyDir::claim_in(&parent, &temp.path().join("t")).expect("claim");
        assert!(live.path().join("data").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_or_shared_parent_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("temp");
        let target = temp.path().join("target");
        fs::create_dir(&target).expect("dir");
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let err = ReadCopyDir::claim_in(&link, &temp.path().join("s")).expect_err("symlink");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let shared = temp.path().join("shared");
        fs::create_dir(&shared).expect("dir");
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).expect("chmod");
        let err = ReadCopyDir::claim_in(&shared, &temp.path().join("s")).expect_err("shared");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn copy_store_tree_copies_nested_files() {
        let temp = tempfile::tempdir().expect("temp");
        let src = temp.path().join("src");
        fs::create_dir_all(src.join("a/b")).expect("dirs");
        fs::write(src.join("a/b/f"), b"payload").expect("write");
        let dst = temp.path().join("dst");
        copy_store_tree(&src, &dst).expect("copy");
        assert_eq!(fs::read(dst.join("a/b/f")).expect("read"), b"payload");
    }
}
