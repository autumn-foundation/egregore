//! Reads a `scan-history` graph file commit by commit.
//!
//! A graph file is in record ID order, so the records of one commit are all
//! over it. [`HistoryFile`] notes where each record is in one pass, and
//! [`HistoryFile::read`] gets the records of a commit back, without holding
//! the file.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher},
    io::{BufRead as _, BufReader, Seek as _, SeekFrom},
    path::Path,
};

use super::{ChainStub, HistoryDeltaPayload, RecordKind, SharedShas, stub};
use crate::{
    adapters::{AdapterError, AdapterResult, record_from_jsonl_line},
    ir::{GraphRecord, NodeKind, TemporalMetadata},
};

/// The `Commit` node's ID, delta marker and Git facts.
type Marker = (String, HistoryDeltaPayload, TemporalMetadata);

/// Where a record's line starts in the file.
type Offset = u64;

/// One commit of a graph file.
#[derive(Debug)]
pub(crate) struct FileCommit {
    /// The ID of its `Commit` node.
    pub(crate) record_id: String,
    /// The commit's delta marker.
    pub(crate) marker: HistoryDeltaPayload,
    /// The commit's Git facts, which stamp each of its records.
    pub(crate) temporal: TemporalMetadata,
    /// The commit's records, the `Commit` node among them, in file order.
    pub(crate) records: Vec<Offset>,
}

/// Where the records of a graph file are.
#[derive(Debug)]
pub(crate) struct HistoryFile {
    reader: BufReader<File>,
    position: Offset,
    /// The commits with a delta marker, each after the one its delta
    /// applies to.
    pub(crate) commits: Vec<FileCommit>,
    /// The `Repository` nodes that carry no commit.
    pub(crate) repositories: Vec<Offset>,
    /// A commit whose records are here with no delta marker.
    pub(crate) without_marker: Option<String>,
    /// Whether some record has a version with a commit and one without.
    pub(crate) mixes_versions: bool,
}

fn read_error(error: &std::io::Error) -> AdapterError {
    refused(format!("failed to read the graph file: {error}"))
}

fn refused(message: String) -> AdapterError {
    AdapterError::Rejected {
        record_id: "graph-file".to_owned(),
        message,
    }
}

impl HistoryFile {
    /// Notes the records of the graph file at `path`.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read, a line is not a graph
    /// record, or two records mark the same commit.
    pub(crate) fn open(path: &Path) -> AdapterResult<Self> {
        let mut reader = BufReader::new(File::open(path).map_err(|error| read_error(&error))?);
        let mut shas = SharedShas::default();
        let mut markers: HashMap<String, Marker> = HashMap::new();
        let mut records: BTreeMap<String, Vec<Offset>> = BTreeMap::new();
        let mut repositories = Vec::new();
        let hashes = BuildHasherDefault::<DefaultHasher>::default();
        let (mut stamped, mut unstamped) = (HashSet::new(), HashSet::new());
        let mut line = String::new();
        let mut position: Offset = 0;
        for number in 1.. {
            line.clear();
            let length = reader
                .read_line(&mut line)
                .map_err(|error| read_error(&error))?;
            if length == 0 {
                break;
            }
            let offset = position;
            position += length as Offset;
            if line.trim().is_empty() {
                continue;
            }
            let stub = match stub::stub_from_line(line.trim_end(), &mut shas) {
                Some(stub) => stub,
                None => ChainStub::of(&record_from_jsonl_line(&line, number)?, &mut shas),
            };
            let id = hashes.hash_one(&*stub.id);
            let Some(commit) = stub.commit.filter(|_| stub.replay_owned) else {
                unstamped.insert(id);
                if stub.kind == RecordKind::Node(NodeKind::Repository) {
                    repositories.push(offset);
                }
                continue;
            };
            stamped.insert(id);
            if let Some(marker) = stub.marker {
                let (delta, temporal) = *marker;
                let marker = (stub.id.into(), delta, temporal);
                if markers.insert(commit.to_string(), marker).is_some() {
                    return Err(refused(format!("two records mark commit {commit}")));
                }
            }
            records.entry(commit.to_string()).or_default().push(offset);
        }
        let without_marker = records
            .keys()
            .find(|commit| !markers.contains_key(*commit))
            .cloned();
        Ok(Self {
            commits: in_replay_order(markers, records)?,
            reader,
            position,
            repositories,
            without_marker,
            mixes_versions: !stamped.is_disjoint(&unstamped),
        })
    }

    /// The record that starts at `offset`.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read or has changed.
    pub(crate) fn read(&mut self, offset: Offset) -> AdapterResult<GraphRecord> {
        // A short move forward stays in the buffer.
        match offset
            .checked_sub(self.position)
            .and_then(|by| i64::try_from(by).ok())
        {
            Some(by) => self.reader.seek_relative(by),
            None => self.reader.seek(SeekFrom::Start(offset)).map(|_| ()),
        }
        .map_err(|error| read_error(&error))?;
        let mut line = String::new();
        let length = self
            .reader
            .read_line(&mut line)
            .map_err(|error| read_error(&error))?;
        self.position = offset + length as Offset;
        record_from_jsonl_line(&line, 0)
            .map_err(|_| refused("the graph file changed while it was read".to_owned()))
    }
}

/// The marked commits, each after the one its delta applies to.
fn in_replay_order(
    mut markers: HashMap<String, Marker>,
    mut records: BTreeMap<String, Vec<Offset>>,
) -> AdapterResult<Vec<FileCommit>> {
    let mut after: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut ready: Vec<String> = Vec::new();
    for (commit, (_, marker, _)) in &markers {
        match &marker.base_commit {
            Some(base) if markers.contains_key(base) => {
                after.entry(base.clone()).or_default().push(commit.clone())
            }
            Some(_) | None => ready.push(commit.clone()),
        }
    }
    ready.sort_unstable();
    let mut ordered = Vec::with_capacity(markers.len());
    while let Some(commit) = ready.pop() {
        if let Some((record_id, marker, temporal)) = markers.remove(&commit) {
            ordered.push(FileCommit {
                record_id,
                marker,
                temporal,
                records: records.remove(&commit).unwrap_or_default(),
            });
        }
        let mut next = after.remove(&commit).unwrap_or_default();
        next.sort_unstable();
        ready.extend(next);
    }
    if markers.is_empty() {
        Ok(ordered)
    } else {
        Err(refused("the commits' delta markers form a loop".to_owned()))
    }
}
