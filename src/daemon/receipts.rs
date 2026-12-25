//! The write receipts of the daemon: the state behind idempotency keys.
//!
//! Every write leaves two receipts: `Pending` before the store changes, and
//! `Committed` after. A receipt must be on disk before the write moves on.
//! Rewriting every receipt for each new one made a write cost more the more
//! receipts there were (issue #639), so each receipt costs only its own size:
//!
//! | File | Holds |
//! |---|---|
//! | `idempotency.json` | The receipts at the last fold |
//! | `idempotency.journal.jsonl` | The commits since, one line each |
//! | `idempotency.pending.json` | The writes that have not committed |
//!
//! A fold rewrites `idempotency.json` and empties the journal. It runs when
//! the journal has grown as large as `idempotency.json`, so its cost spreads
//! over the commits before it, and when the daemon stops.
//!
//! Pending receipts hold the submitted records. They stay out of the
//! journal, so the text of a record leaves the runtime directory as soon as
//! its write commits.
//!
//! A committed receipt is dropped once it is older than [`RETENTION`]
//! (ADR 0023). A pending receipt is never dropped, however old: it holds the
//! only copy of a write that has not reached the store.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Seek, SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    DaemonIngestResponse, atomic_write, enforce_runtime_file_permissions, reject_runtime_symlink,
    reject_runtime_symlink_components,
};
use crate::ir::GraphRecord;

const JOURNAL_FILE: &str = "idempotency.journal.jsonl";
const PENDING_FILE: &str = "idempotency.pending.json";

/// The journal is not folded below this size, however small the snapshot.
const MIN_FOLD_BYTES: u64 = 1024 * 1024;

/// How long a committed receipt is kept, which is how long a retry is still
/// recognized. `docs/schema/daemon-api.md` promises clients at least 24 hours.
const RETENTION: Duration = Duration::from_hours(24);

/// The pause between two sweeps for expired receipts.
const SWEEP_EVERY: Duration = Duration::from_hours(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum IdempotencyEntry {
    Pending {
        payload_hash: String,
        record_ids: Vec<String>,
        records: Vec<GraphRecord>,
    },
    Committed {
        payload_hash: String,
        response: DaemonIngestResponse,
        /// `None` when an older daemon or `eg repair` wrote the receipt. The
        /// first sweep then sets it, so the receipt gets a full retention.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committed_at_unix_ms: Option<u64>,
    },
}

impl IdempotencyEntry {
    pub(super) fn payload_hash(&self) -> &str {
        match self {
            Self::Pending { payload_hash, .. } | Self::Committed { payload_hash, .. } => {
                payload_hash
            }
        }
    }

    const fn is_pending(&self) -> bool {
        matches!(self, Self::Pending { .. })
    }

    /// Whether this is a receipt committed before `oldest`.
    const fn committed_before(&self, oldest: u64) -> bool {
        matches!(
            self,
            Self::Committed {
                committed_at_unix_ms: Some(at),
                ..
            } if *at < oldest
        )
    }

    /// Dates a committed receipt `now` if it has no date, or one in the
    /// future (the clock was set back), which would keep it too long.
    /// Returns whether it changed.
    fn date(&mut self, now: u64) -> bool {
        let Self::Committed {
            committed_at_unix_ms,
            ..
        } = self
        else {
            return false;
        };
        if committed_at_unix_ms.is_some_and(|at| at <= now) {
            return false;
        }
        *committed_at_unix_ms = Some(now);
        true
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct IdempotencyFile {
    pub(super) entries: BTreeMap<String, IdempotencyEntry>,
}

/// [`IdempotencyFile`] over borrowed receipts.
#[derive(Serialize)]
struct IdempotencyFileRef<'a> {
    entries: BTreeMap<&'a str, &'a IdempotencyEntry>,
}

#[derive(Deserialize)]
struct JournalLine {
    key: String,
    entry: IdempotencyEntry,
}

#[derive(Serialize)]
struct JournalLineRef<'a> {
    key: &'a str,
    entry: &'a IdempotencyEntry,
}

/// Every receipt on disk, and what a store needs to go on writing them.
struct Loaded {
    entries: BTreeMap<String, IdempotencyEntry>,
    snapshot_bytes: u64,
    /// The length of the whole lines of the journal.
    journal_bytes: u64,
    snapshot_has_pending: bool,
}

/// Reads the receipts at `path` (`idempotency.json`) with the two files
/// beside it, and writes nothing. `None` when none of the three exists.
pub(super) fn read(path: &Path) -> Result<Option<IdempotencyFile>> {
    Ok(load_files(path)?.map(|loaded| IdempotencyFile {
        entries: loaded.entries,
    }))
}

fn load_files(path: &Path) -> Result<Option<Loaded>> {
    let snapshot = read_optional(path)?;
    let journal = read_optional(&path.with_file_name(JOURNAL_FILE))?;
    let pending = read_optional(&path.with_file_name(PENDING_FILE))?;
    if snapshot.is_none() && journal.is_none() && pending.is_none() {
        return Ok(None);
    }
    let mut entries = parse_file(path, snapshot.as_deref())?;
    let snapshot_has_pending = entries.values().any(IdempotencyEntry::is_pending);

    let journal = journal.unwrap_or_default();
    // A crash can leave the last line short. Its write never got an answer,
    // and its receipt is still pending, so the line is dropped.
    let whole = journal
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    let lines = journal[..whole].split_inclusive(|byte| *byte == b'\n');
    for (number, line) in lines.enumerate() {
        let line: JournalLine = serde_json::from_slice(line).with_context(|| {
            format!(
                "failed to parse line {} of {}",
                number + 1,
                path.with_file_name(JOURNAL_FILE).display()
            )
        })?;
        entries.insert(line.key, line.entry);
    }
    // A committed receipt is final: a crash between a commit and the
    // clean-up of its pending receipt leaves both.
    for (key, entry) in parse_file(&path.with_file_name(PENDING_FILE), pending.as_deref())? {
        if entries.get(&key).is_none_or(IdempotencyEntry::is_pending) {
            entries.insert(key, entry);
        }
    }
    Ok(Some(Loaded {
        entries,
        snapshot_bytes: snapshot.map_or(0, |json| json.len() as u64),
        journal_bytes: whole as u64,
        snapshot_has_pending,
    }))
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn parse_file(path: &Path, json: Option<&[u8]>) -> Result<BTreeMap<String, IdempotencyEntry>> {
    let Some(json) = json else {
        return Ok(BTreeMap::new());
    };
    serde_json::from_slice::<IdempotencyFile>(json)
        .map(|file| file.entries)
        .with_context(|| format!("failed to parse {}", path.display()))
}

pub(super) struct IdempotencyStore {
    path: PathBuf,
    entries: BTreeMap<String, IdempotencyEntry>,
    snapshot_bytes: u64,
    journal_bytes: u64,
    /// A receipt of `idempotency.json` was pending when it was read, so the
    /// next commit folds: a committed write leaves no records behind.
    snapshot_has_pending: bool,
}

impl IdempotencyStore {
    pub(super) fn load(path: PathBuf) -> Result<Self> {
        for file in [
            path.clone(),
            path.with_file_name(JOURNAL_FILE),
            path.with_file_name(PENDING_FILE),
        ] {
            reject_runtime_symlink_components(&file, "runtime file")?;
            // On Windows, enforce a private ACL on any pre-existing receipt
            // file before reading it. A new file gets the correct
            // permissions as it is created.
            #[cfg(windows)]
            if file.exists() {
                enforce_runtime_file_permissions(&file)?;
            }
        }
        let loaded = load_files(&path)?;
        let created = loaded.is_none();
        let mut store = Self::with_entries(path, BTreeMap::new());
        if let Some(loaded) = loaded {
            store.entries = loaded.entries;
            store.snapshot_bytes = loaded.snapshot_bytes;
            store.journal_bytes = loaded.journal_bytes;
            store.snapshot_has_pending = loaded.snapshot_has_pending;
        }
        if created {
            store.fold()?;
        }
        Ok(store)
    }

    /// A store at `path` that holds `entries`, before it writes any file.
    pub(super) const fn with_entries(
        path: PathBuf,
        entries: BTreeMap<String, IdempotencyEntry>,
    ) -> Self {
        Self {
            path,
            entries,
            snapshot_bytes: 0,
            journal_bytes: 0,
            snapshot_has_pending: false,
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<&IdempotencyEntry> {
        self.entries.get(key)
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Records a receipt. It is on disk when this returns `Ok`, and the
    /// store is unchanged when it returns an error.
    pub(super) fn set_entry_durably(&mut self, key: String, entry: IdempotencyEntry) -> Result<()> {
        if entry.is_pending() {
            let mut pending = self.pending();
            pending.insert(&key, &entry);
            write_receipts(&self.path.with_file_name(PENDING_FILE), pending)?;
            self.entries.insert(key, entry);
            return Ok(());
        }
        self.append_to_journal(&key, &entry)?;
        let was_pending = self
            .entries
            .insert(key, entry)
            .is_some_and(|before| before.is_pending());
        // The commit is durable. What follows only tidies up, so a failure
        // is logged and never fails the write.
        if was_pending && let Err(error) = self.write_pending() {
            log_tidy_failure("pending_receipts", &error);
        }
        if (self.snapshot_has_pending
            || self.journal_bytes >= self.snapshot_bytes.max(MIN_FOLD_BYTES))
            && let Err(error) = self.fold()
        {
            log_tidy_failure("receipt_fold", &error);
        }
        Ok(())
    }

    /// Moves the journal into `idempotency.json`.
    ///
    /// A crash after the first step leaves a journal whose every line
    /// `idempotency.json` already holds, and reading it again changes nothing.
    pub(super) fn fold(&mut self) -> Result<()> {
        self.fold_since(0)
    }

    /// Folds, and leaves the receipts committed before `oldest` out of the
    /// files. They stay in memory.
    fn fold_since(&mut self, oldest: u64) -> Result<()> {
        let committed = self
            .entries
            .iter()
            .filter(|(_, entry)| !entry.is_pending() && !entry.committed_before(oldest))
            .map(|(key, entry)| (key.as_str(), entry))
            .collect();
        // Pending receipts read from an older `idempotency.json` must be in
        // their own file before the new one leaves them out.
        if self.snapshot_has_pending {
            self.write_pending()?;
        }
        self.snapshot_bytes = write_receipts(&self.path, committed)?;
        self.snapshot_has_pending = false;
        let journal = self.path.with_file_name(JOURNAL_FILE);
        remove_if_present(&journal)?;
        self.journal_bytes = 0;
        Ok(())
    }

    /// Folds the journal if it holds anything.
    pub(super) fn fold_journal(&mut self) -> Result<()> {
        if self.journal_bytes == 0 {
            return Ok(());
        }
        self.fold()
    }

    /// Drops the committed receipts older than [`RETENTION`] at `now`, and
    /// returns how many.
    ///
    /// They leave the files before they leave memory. The other way round, a
    /// key could be used again while a file still holds its old receipt, and
    /// a crash would then restore that receipt over the new pending one.
    pub(super) fn drop_expired(&mut self, now: u64) -> Result<usize> {
        let mut dated = false;
        for entry in self.entries.values_mut() {
            dated |= entry.date(now);
        }
        let oldest = oldest_kept(now);
        let expired = self
            .entries
            .values()
            .filter(|entry| entry.committed_before(oldest))
            .count();
        if dated || expired > 0 {
            // A crash can leave the pending receipt of a committed write
            // behind. Without its commit it would read as a pending write.
            self.write_pending()?;
            self.fold_since(oldest)?;
            self.entries
                .retain(|_, entry| !entry.committed_before(oldest));
        }
        Ok(expired)
    }

    fn pending(&self) -> BTreeMap<&str, &IdempotencyEntry> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.is_pending())
            .map(|(key, entry)| (key.as_str(), entry))
            .collect()
    }

    fn write_pending(&self) -> Result<()> {
        let path = self.path.with_file_name(PENDING_FILE);
        let pending = self.pending();
        if pending.is_empty() {
            return remove_if_present(&path);
        }
        write_receipts(&path, pending).map(|_| ())
    }

    fn append_to_journal(&mut self, key: &str, entry: &IdempotencyEntry) -> Result<()> {
        let mut line = serde_json::to_vec(&JournalLineRef { key, entry })?;
        line.push(b'\n');
        let path = self.path.with_file_name(JOURNAL_FILE);
        reject_runtime_symlink(&path, "runtime file")?;
        let created = !path.exists();
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        if created {
            enforce_runtime_file_permissions(&path)?;
        }
        // Drops the short line that a crash or a failed append left.
        file.set_len(self.journal_bytes)
            .and_then(|()| file.seek(SeekFrom::Start(self.journal_bytes)))
            .and_then(|_| file.write_all(&line))
            .and_then(|()| file.sync_all())
            .with_context(|| format!("failed to append to {}", path.display()))?;
        self.journal_bytes += line.len() as u64;
        Ok(())
    }
}

/// The earliest commit that is still kept at `now`.
pub(super) fn oldest_kept(now: u64) -> u64 {
    now.saturating_sub(u64::try_from(RETENTION.as_millis()).unwrap_or(u64::MAX))
}

/// Runs [`IdempotencyStore::drop_expired`] at startup and then hourly.
pub(super) struct ReceiptSweep {
    next: Instant,
}

impl ReceiptSweep {
    /// A sweep that is due at `now`.
    pub(super) const fn due_at(now: Instant) -> Self {
        Self { next: now }
    }

    /// Sweeps if a sweep is due, and returns whether it was. A failure is logged and never stops the
    /// daemon: the receipts stay as they were until the next sweep.
    pub(super) fn run_if_due(
        &mut self,
        store: &Mutex<IdempotencyStore>,
        now: Instant,
        now_unix_ms: u64,
    ) -> bool {
        if now < self.next {
            return false;
        }
        self.next = now + SWEEP_EVERY;
        // A poisoned store already refuses every write.
        if let Ok(mut store) = store.lock()
            && let Err(error) = store.drop_expired(now_unix_ms)
        {
            log_tidy_failure("receipt_expiry", &error);
        }
        true
    }
}

fn write_receipts(path: &Path, entries: BTreeMap<&str, &IdempotencyEntry>) -> Result<u64> {
    let json = serde_json::to_vec_pretty(&IdempotencyFileRef { entries })?;
    atomic_write(path, &json)?;
    Ok(json.len() as u64)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("failed to remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Logs a tidy-up that failed: a step name and the file error, never a
/// receipt.
fn log_tidy_failure(step: &str, error: &anyhow::Error) {
    eprintln!(
        "{}",
        serde_json::json!({
            "egregore_event": "receipt_tidy_failed",
            "step": step,
            "message": format!("{error:#}"),
        })
    );
}

#[cfg(test)]
mod tests;
