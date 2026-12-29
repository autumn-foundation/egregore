//! `eg serve --engine --copy-from`: the reports of an old store come along.
//!
//! The feeds read the code again from Git. What an agent recorded comes from no
//! feed, so it is copied from an export of the old store, with everything else
//! that is not code. The old store is only read.
//!
//! The copy starts before any code is there, so a claim about code first misses
//! its link. The reports that missed one are written again after each code feed,
//! until nothing is missing or [`LINKS_FOR`] is over. Code that the new store
//! never gets, such as that of a repository that nobody feeds, stays unlinked.

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::engine::extract::Copied;
use crate::engine::service::{Engine, versions};
use crate::engine::store::NodeRef;
use crate::ir::GraphRecord;
use crate::serve_feed::{FeedConfig, FeedFailure, FeedLimits, run_bounded};

/// How long after the copy a code feed can still give a report its link.
const LINKS_FOR: Duration = Duration::from_hours(14 * 24);

/// The files of one copy, in the folder of the feeds.
struct CopyFiles {
    dir: PathBuf,
    /// The export of the old store.
    all: PathBuf,
    /// Its records that are not code.
    reports: PathBuf,
    /// The reports that missed a link, one `Label:key` per line. It is there
    /// once all reports are in the store.
    unlinked: PathBuf,
    /// It is there once nothing is left to do.
    done: PathBuf,
}

impl CopyFiles {
    fn of(config: &FeedConfig) -> Self {
        let dir = config.feeds_dir.join("old-store");
        Self {
            all: dir.join("all.jsonl"),
            reports: dir.join("reports.jsonl"),
            unlinked: dir.join("unlinked"),
            done: dir.join("done"),
            dir,
        }
    }
}

/// Copies the reports of the store in `old`, once. Answers how many versions
/// are new.
///
/// A copy that stopped half way goes on. There is nothing to do when `old` is
/// not there, as on a host that never had an old store.
///
/// # Errors
///
/// When the old store cannot be read or the new one refuses a write.
pub fn copy_old_store(
    config: &FeedConfig,
    engine: &Engine,
    old: &Path,
) -> Result<usize, FeedFailure> {
    let files = CopyFiles::of(config);
    if files.done.exists() || files.unlinked.exists() || !old.is_dir() {
        return Ok(0);
    }
    std::fs::create_dir_all(&files.dir).map_err(|error| failed("folder", &error))?;
    if !files.reports.exists() {
        // The host bounds this child, and not the limit of a feed: it reads
        // the whole old store, once.
        let limits = FeedLimits {
            max_rss_bytes: u64::MAX,
            ..config.limits
        };
        let mut export = Command::new(&config.eg);
        export.arg("export").arg("--data-dir").arg(old);
        export.arg("--out").arg(&files.all);
        run_bounded(&mut export, "eg export", &limits)?;
        keep_reports(&files)?;
    }
    write(engine, &files, &Copied::All)
}

/// Writes the reports again that missed a link, now that there is more code.
/// Answers how many versions are new.
///
/// # Errors
///
/// When the new store refuses a write.
pub fn link_copied(config: &FeedConfig, engine: &Engine) -> Result<usize, FeedFailure> {
    let files = CopyFiles::of(config);
    let Ok(names) = std::fs::read_to_string(&files.unlinked) else {
        return Ok(0);
    };
    let only: BTreeSet<NodeRef> = names.lines().filter_map(named).collect();
    write(engine, &files, &Copied::Only(only))
}

fn write(engine: &Engine, files: &CopyFiles, copied: &Copied) -> Result<usize, FeedFailure> {
    let text = std::fs::read_to_string(&files.reports);
    let text = text.map_err(|error| failed("reports", &error))?;
    let records: Vec<GraphRecord> = text
        .lines()
        .filter_map(|line| GraphRecord::from_json_str(line).ok())
        .collect();
    drop(text);
    let done = engine
        .copy(&records, copied)
        .map_err(|error| FeedFailure::from(format!("copy of the old store: {error}")))?;
    if !done.no_place.is_empty() {
        eprintln!(
            "eg serve: the old store has records with no place in the new one yet: {:?}",
            done.no_place
        );
    }
    let missing: BTreeSet<String> = done
        .unlinked
        .iter()
        .map(|link| format!("{}:{}", link.from.label.name(), link.from.key))
        .collect();
    let age = std::fs::metadata(&files.reports).and_then(|file| file.modified());
    let over = age.is_ok_and(|made| made.elapsed().is_ok_and(|age| age > LINKS_FOR));
    if missing.is_empty() || over {
        put(&files.done, "")?;
        // Only the copy goes. The old store stays.
        let _ = std::fs::remove_file(&files.reports);
        let _ = std::fs::remove_file(&files.unlinked);
    } else {
        let names: Vec<String> = missing.into_iter().collect();
        put(&files.unlinked, &names.join("\n"))?;
    }
    Ok(versions(&done.receipt))
}

/// Keeps the records of the export that are not code, line by line, because the
/// code can take gigabytes.
fn keep_reports(files: &CopyFiles) -> Result<(), FeedFailure> {
    let part = files.dir.join("reports.part");
    let filter = || -> std::io::Result<()> {
        let all = BufReader::new(std::fs::File::open(&files.all)?);
        let mut kept = BufWriter::new(std::fs::File::create(&part)?);
        for line in all.lines() {
            let line = line?;
            if GraphRecord::from_json_str(&line).is_ok_and(|record| is_report(&record)) {
                writeln!(kept, "{line}")?;
            }
        }
        kept.flush()?;
        std::fs::rename(&part, &files.reports)
    };
    filter().map_err(|error| failed("export", &error))?;
    let _ = std::fs::remove_file(&files.all);
    Ok(())
}

/// Whether a record is about something that is not code. An edge belongs to the
/// record where it starts.
fn is_report(record: &GraphRecord) -> bool {
    let about = match record {
        GraphRecord::Node { id, .. } => id,
        GraphRecord::Edge { source, .. } => source,
        GraphRecord::Tombstone { deleted_id, .. } => deleted_id,
    };
    !about.starts_with("codegraph:")
}

fn named(line: &str) -> Option<NodeRef> {
    let (label, key) = line.split_once(':')?;
    let label = crate::engine::store::NodeLabel::from_name(label)?;
    Some(NodeRef::new(label, key))
}

/// Writes a file whole or not at all.
fn put(file: &Path, text: &str) -> Result<(), FeedFailure> {
    let part = file.with_extension("part");
    std::fs::write(&part, text)
        .and_then(|()| std::fs::rename(&part, file))
        .map_err(|error| failed("state", &error))
}

fn failed(what: &str, error: &std::io::Error) -> FeedFailure {
    FeedFailure::from(format!("copy of the old store, {what}: {error}"))
}
