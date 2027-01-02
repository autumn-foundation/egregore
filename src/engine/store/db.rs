//! The store: one directory, one `AletheiaDB` database, one write function.

mod columns;
mod plan;
pub mod question;
pub mod read;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::{
    AletheiaDB, EdgeId, NodeId, PropertyMap, PropertyValue, QueryResults, StorageError, Timestamp,
};

use crate::encrypted_store::{
    AUTHORITY_FILE, STORE_MARKER_FILE, classify_encrypted_open_error, resolve_encryption_config,
};
use crate::engine::store::batch::{Batch, EdgeRef, NodeRef};
use crate::engine::store::error::StoreError;
use crate::engine::store::schema::{EdgeLabel, Index, KEY, LIVE, NodeLabel, SINCE};
use crate::engine::store::time::ValidTime;
use crate::engine::store::value::{Properties, Value};

/// The file that says which layout a directory has.
const LAYOUT_FILE: &str = "egregore-store";
/// It is written here first, so it is never half there.
const LAYOUT_DRAFT: &str = "egregore-store.new";
const LAYOUT: &str = "layout 1";

/// A store with this file has a small log. A store from before it keeps the log that it has.
const SMALL_LOG_FILE: &str = "egregore-small-log";
/// The size of one file of a small log. The database deletes whole files only, and each query
/// copies and reads the log. Its default is 64 MB.
const LOG_FILE_BYTES: usize = 4 * 1024 * 1024;
/// The full files of a small log that stay though a save has all of them. The default is 2.
const LOG_FILES_KEPT: usize = 1;

/// The most writes that `AletheiaDB` takes in one transaction. It has no
/// setting for it.
const MOST_WRITES: usize = 50_000;

/// The most memory, in bytes, that the engine takes for the rows of one query.
const MOST_QUERY_MEMORY: usize = 256 * 1024 * 1024;

/// Above this many bytes of history, current versions included, each background flush moves all
/// old versions to disk. A replay of many commits then stays small.
const MOST_HISTORY_MEMORY: usize = 64 * 1024 * 1024;

/// The time between two background flushes. One without work takes microseconds. A replay
/// writes thousands of versions in the default of 60 s.
const FLUSH_EVERY: Duration = Duration::from_secs(5);

/// One version of a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// The time from which it is true.
    pub since: ValidTime,
    /// Its content.
    pub properties: Properties,
}

/// A node that the store knows. A reader has to say what it does with a
/// deleted one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// It is there.
    Live(Version),
    /// It was deleted at `since`. The content is what it had before.
    Deleted(Version),
}

impl Found {
    const fn since(&self) -> ValidTime {
        match self {
            Self::Live(version) | Self::Deleted(version) => version.since,
        }
    }

    /// The node, unless it is deleted.
    #[must_use]
    pub fn live(self) -> Option<Version> {
        match self {
            Self::Live(version) => Some(version),
            Self::Deleted(_) => None,
        }
    }
}

/// What a write did to the nodes, or to the edges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    /// New ones.
    pub created: usize,
    /// Ones with a new version.
    pub updated: usize,
    /// Ones that are gone.
    pub deleted: usize,
    /// Ones that were already as asked. They have no new version.
    pub unchanged: usize,
}

impl Tally {
    /// How many versions the write added.
    #[must_use]
    pub const fn versions(&self) -> usize {
        self.created + self.updated + self.deleted
    }

    /// Adds what another write did.
    pub const fn add(&mut self, other: Self) {
        self.created += other.created;
        self.updated += other.updated;
        self.deleted += other.deleted;
        self.unchanged += other.unchanged;
    }
}

/// What [`Store::apply`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Receipt {
    /// To the nodes.
    pub nodes: Tally,
    /// To the edges. An edge that went with its node counts as deleted.
    pub edges: Tally,
}

/// How much is in the store now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    /// Nodes, deleted ones too.
    pub nodes: usize,
    /// Edges.
    pub edges: usize,
}

/// An open store. Only one process can have a directory open.
pub struct Store {
    db: AletheiaDB,
    /// A write looks up what is there and then writes. No other write comes in
    /// between.
    writer: Mutex<()>,
    /// Goes up before and after each write.
    changes: AtomicU64,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("totals", &self.totals())
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Opens the store in `dir`, or makes one in a new or empty directory.
    ///
    /// # Errors
    ///
    /// When `dir` holds something else, another process has it open, or two of
    /// its nodes have one key.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        Self::open_with(dir, true)
    }

    /// Opens a copy of a store that nobody opens again. Its close does not
    /// write the indexes.
    ///
    /// # Errors
    ///
    /// As [`Store::open`].
    pub(crate) fn open_copy(dir: &Path) -> Result<Self, StoreError> {
        Self::open_with(dir, false)
    }

    /// Whether `dir` holds a store of this kind, in this layout or another.
    #[must_use]
    pub fn is_in(dir: &Path) -> bool {
        dir.join(LAYOUT_FILE).is_file()
    }

    /// Whether a store can begin in `dir`: it is not there, or it is empty.
    #[must_use]
    pub fn can_begin_in(dir: &Path) -> bool {
        match fs::read_dir(dir) {
            Ok(mut entries) => {
                entries.all(|entry| entry.is_ok_and(|entry| is_of_a_start(&entry.file_name())))
            }
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    }

    fn open_with(dir: &Path, save_on_close: bool) -> Result<Self, StoreError> {
        claim(dir)?;
        let mut config = durable_config_for_data_dir(dir);
        config.persistence.persist_on_shutdown = save_on_close;
        if dir.join(SMALL_LOG_FILE).is_file() {
            config.wal.segment_size = LOG_FILE_BYTES;
            config.wal.segments_to_retain = LOG_FILES_KEPT;
        }
        // A save writes what changed and not the whole store.
        config.persistence.incremental_saves = true;
        // Old versions are on disk, and the current ones in memory.
        config.historical.enable_cold_storage_in(dir);
        config.historical.auto_flush = save_on_close;
        config.historical.flush_interval = FLUSH_EVERY;
        config.historical.max_hot_history_bytes = Some(MOST_HISTORY_MEMORY);
        // A read of a past moment stops at this many nodes and gives no error.
        // The default is 50,000.
        config.historical.max_schema_as_of_entities = usize::MAX;
        // The clock of a query runs also while nobody reads its rows. A cursor
        // that an agent reads page by page needs more than the default of 30 s.
        config.query_limits.default_timeout_ms = config.query_limits.max_timeout_ms;
        config.query_limits.default_max_memory_bytes = MOST_QUERY_MEMORY;
        let resolved = resolve_encryption_config(dir)?;
        config.encryption = resolved.config;
        let db = AletheiaDB::with_unified_config(config).map_err(|error| {
            let locked = matches!(
                error,
                aletheiadb::Error::Storage(StorageError::DatabaseLocked { .. })
            );
            match &resolved.key_source {
                // The key loaded, so it is another key.
                Some(key) if !locked => {
                    classify_encrypted_open_error(dir, key, &error.to_string()).into()
                }
                _ => StoreError::from(error),
            }
        })?;
        // Backups and replicas do not carry index definitions, so each start
        // asks for all of them. That does nothing when they are there.
        for label in NodeLabel::ALL {
            db.property_index(label.name(), KEY).ordered().enable()?;
            for property in label.properties() {
                let index = db.property_index(label.name(), property.name);
                match property.index {
                    Index::None => {}
                    Index::Equal => index.enable()?,
                    Index::Ordered => index.ordered().enable()?,
                }
            }
        }
        // Each new rule is a record in the log and a look at every node, so
        // only those that are not there are asked for.
        let unique = db.list_unique_constraints();
        for label in NodeLabel::ALL {
            if !unique.contains(&(label.name().to_owned(), KEY.to_owned())) {
                db.unique_constraint(label.name(), KEY).enable()?;
            }
        }
        Ok(Self {
            db,
            writer: Mutex::new(()),
            changes: AtomicU64::new(0),
        })
    }

    /// Makes the store say what `batch` says, in one transaction.
    ///
    /// # Errors
    ///
    /// When an edge has an end that is not there, a write changes a fixed
    /// property, the batch needs more than 50,000 writes, or the database
    /// refuses. Then nothing is written.
    pub fn apply(&self, batch: &Batch) -> Result<Receipt, StoreError> {
        let _writer = self.lock();
        self.write(batch)
    }

    /// Makes a batch from what the store says, and applies it. No other write
    /// comes between the two, so `make` can add to what it reads. It must not
    /// write.
    ///
    /// # Errors
    ///
    /// As [`Store::apply`], and when `make` fails.
    pub fn apply_from<E: From<StoreError>>(
        &self,
        make: impl FnOnce() -> Result<Batch, E>,
    ) -> Result<Receipt, E> {
        let _writer = self.lock();
        Ok(self.write(&make()?)?)
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        // The lock guards no data, so a panic in another write breaks nothing.
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, batch: &Batch) -> Result<Receipt, StoreError> {
        let plan = plan::Plan::new(self, batch, ValidTime::now())?;
        let writes = plan.receipt.nodes.versions() + plan.receipt.edges.versions();
        if writes > MOST_WRITES {
            return Err(StoreError::TooLarge {
                writes,
                most: MOST_WRITES,
            });
        }
        if writes > 0 {
            // Both, because a reader can look while the write goes on.
            self.changes.fetch_add(1, Ordering::SeqCst);
            let written = self.db.write(|tx| plan.write(tx));
            self.changes.fetch_add(1, Ordering::SeqCst);
            written?;
        }
        Ok(plan.receipt)
    }

    /// A number that is another one after each write. An open query can miss a
    /// write that comes while it is read. Its reader compares this number from
    /// before the query with the one after the last row.
    #[must_use]
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }

    /// What [`Store::apply`] would do with `batch` now. It writes nothing.
    ///
    /// # Errors
    ///
    /// As [`Store::apply`], but a batch of any size is fine.
    pub fn preview(&self, batch: &Batch) -> Result<Receipt, StoreError> {
        Ok(plan::Plan::new(self, batch, ValidTime::now())?.receipt)
    }

    /// The node as it is now.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn get(&self, node: &NodeRef) -> Result<Option<Found>, StoreError> {
        let Some(id) = self.id(node)? else {
            return Ok(None);
        };
        found(node, &self.db.get_node(id)?.properties).map(Some)
    }

    /// The node as it was at a moment, by what the store knows now. `None`
    /// before its first version.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn get_at(&self, node: &NodeRef, at: ValidTime) -> Result<Option<Found>, StoreError> {
        let Some(id) = self.id(node)? else {
            return Ok(None);
        };
        match self.db.get_node_at_time(id, at.stamp(), all_known()) {
            Ok(past) => found(node, &past.properties).map(Some),
            Err(aletheiadb::Error::Storage(StorageError::NodeNotFound(_))) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Each version of the node, oldest first. A version that a
    /// [correction](Batch::correcting) replaced is not one of them.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn history(&self, node: &NodeRef) -> Result<Vec<Found>, StoreError> {
        let Some(id) = self.id(node)? else {
            return Ok(Vec::new());
        };
        let mut history: Vec<Found> = Vec::new();
        for version in &self.db.get_node_history(id)?.versions {
            let version = found(node, &version.properties)?;
            // Only a correction has the time of the version before it.
            if history
                .last()
                .is_some_and(|last| last.since() == version.since())
            {
                history.pop();
            }
            history.push(version);
        }
        Ok(history)
    }

    /// The properties of an edge that is there now.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn edge(&self, edge: &EdgeRef) -> Result<Option<Properties>, StoreError> {
        let (Some(source), Some(target)) = (self.id(&edge.source)?, self.id(&edge.target)?) else {
            return Ok(None);
        };
        let mut found = None;
        for id in self
            .db
            .get_outgoing_edges_with_label(source, edge.label.name())
        {
            if self.db.get_edge_target(id)? == target && found.replace(id).is_some() {
                return Err(StoreError::Damaged {
                    place: edge.to_string(),
                    reason: "two live edges",
                });
            }
        }
        found
            .map(|id| read(edge.label.properties(), &self.db.get_edge(id)?.properties))
            .transpose()
    }

    /// Whether each of these edges is there now, with exactly these properties.
    /// It is fast when the edges of one source come together.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn has_links<'a>(
        &self,
        links: impl IntoIterator<Item = (&'a EdgeRef, &'a Properties)>,
    ) -> Result<bool, StoreError> {
        let mut of: Option<(&NodeRef, EdgeLabel)> = None;
        let mut out = HashMap::new();
        for (edge, wanted) in links {
            if of != Some((&edge.source, edge.label)) {
                of = Some((&edge.source, edge.label));
                out = match self.id(&edge.source)? {
                    Some(source) => self.edges_out(source, edge.label)?,
                    None => return Ok(false),
                };
            }
            let id = self.id(&edge.target)?.and_then(|target| out.get(&target));
            let Some(id) = id else {
                return Ok(false);
            };
            if !plan::equal(wanted, &self.db.get_edge(*id)?.properties, 0) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The properties of an edge as it was at a moment, by what the store
    /// knows now.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn edge_at(&self, edge: &EdgeRef, at: ValidTime) -> Result<Option<Properties>, StoreError> {
        let (Some(source), Some(target)) = (self.id(&edge.source)?, self.id(&edge.target)?) else {
            return Ok(None);
        };
        let mut found = None;
        for id in self
            .db
            .get_outgoing_edges_at_time(source, at.stamp(), all_known())
        {
            let past = self.db.get_edge_at_time(id, at.stamp(), all_known())?;
            if past.target == target
                && past.has_label_str(edge.label.name())
                && found.replace(past).is_some()
            {
                return Err(StoreError::Damaged {
                    place: edge.to_string(),
                    reason: "two edges at one moment",
                });
            }
        }
        found
            .map(|past| read(edge.label.properties(), &past.properties))
            .transpose()
    }

    /// The edges out of a node now, sorted.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn links(&self, source: &NodeRef) -> Result<Vec<EdgeRef>, StoreError> {
        let Some(id) = self.id(source)? else {
            return Ok(Vec::new());
        };
        self.edge_refs(source, self.db.get_outgoing_edges(id))
    }

    /// The edges out of a node now that have one of `labels`, sorted. It does
    /// not read the others: an error has one to each hour of its past.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn links_of(
        &self,
        source: &NodeRef,
        labels: &[EdgeLabel],
    ) -> Result<Vec<EdgeRef>, StoreError> {
        let Some(id) = self.id(source)? else {
            return Ok(Vec::new());
        };
        let edges = labels
            .iter()
            .flat_map(|label| self.db.get_outgoing_edges_with_label(id, label.name()));
        self.edge_refs(source, edges)
    }

    /// The edges with these IDs, sorted. All of them are out of `source`.
    fn edge_refs(
        &self,
        source: &NodeRef,
        edges: impl IntoIterator<Item = EdgeId>,
    ) -> Result<Vec<EdgeRef>, StoreError> {
        let mut links = Vec::new();
        for id in edges {
            let edge = self.db.get_edge(id)?;
            let target = self.db.get_node(edge.target)?;
            let unknown = |reason| StoreError::Damaged {
                place: format!("an edge from {source}"),
                reason,
            };
            let label = EdgeLabel::ALL
                .into_iter()
                .find(|label| edge.has_label_str(label.name()))
                .ok_or_else(|| unknown("a label that the store never writes"))?;
            let end = NodeLabel::ALL
                .into_iter()
                .find(|label| target.has_label_str(label.name()))
                .ok_or_else(|| unknown("a target that the store never writes"))?;
            let Some(PropertyValue::String(key)) = target.properties.get(KEY) else {
                return Err(unknown("a target with no key"));
            };
            links.push(EdgeRef::new(
                source.clone(),
                label,
                NodeRef::new(end, key.to_string()),
            ));
        }
        links.sort_unstable();
        Ok(links)
    }

    /// The nodes of a label that are there now and have this value, sorted.
    /// Without an index on the property it reads the whole label.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn with(
        &self,
        label: NodeLabel,
        property: &'static str,
        value: &Value,
    ) -> Result<Vec<NodeRef>, StoreError> {
        let mut nodes = Vec::new();
        for id in self
            .db
            .find_nodes_by_property(label.name(), property, &value.to_property())
        {
            let stored = self.db.get_node(id)?.properties;
            let key = match stored.get(KEY) {
                Some(PropertyValue::String(key)) => key.to_string(),
                _ => String::new(),
            };
            let node = NodeRef::new(label, key);
            if node.key.is_empty() {
                return Err(damaged(&node, "no key"));
            }
            if state(&node, &stored)?.1 {
                nodes.push(node);
            }
        }
        nodes.sort_unstable();
        Ok(nodes)
    }

    /// Runs a query in AQL, which can only read. The rows come from an
    /// iterator that the caller can keep while writes go on.
    ///
    /// # Errors
    ///
    /// When the query is wrong.
    pub fn query(&self, aql: &str) -> Result<QueryResults, StoreError> {
        Ok(self.db.execute_aql(aql)?)
    }

    /// How much is in the store now.
    #[must_use]
    pub fn totals(&self) -> Totals {
        Totals {
            nodes: self.db.node_count(),
            edges: self.db.edge_count(),
        }
    }

    /// Moves the old versions to disk and saves the indexes. So the next open
    /// neither loads the old versions nor replays the log. A write is safe on
    /// disk without this.
    ///
    /// # Errors
    ///
    /// When the disk refuses.
    pub fn save(&self) -> Result<(), StoreError> {
        self.db.flush_history()?;
        self.db.persist_indexes()?;
        Ok(())
    }

    /// Finds a node by its key.
    fn id(&self, node: &NodeRef) -> Result<Option<NodeId>, StoreError> {
        let key = PropertyValue::from(node.key.as_str());
        let ids = self.db.find_nodes_by_property(node.label.name(), KEY, &key);
        match ids.as_slice() {
            [] => Ok(None),
            [id] => Ok(Some(*id)),
            _ => Err(damaged(node, "two nodes with one key")),
        }
    }

    /// The live edges out of a node, by where they go.
    fn edges_out(
        &self,
        source: NodeId,
        label: EdgeLabel,
    ) -> Result<HashMap<NodeId, EdgeId>, StoreError> {
        let mut edges = HashMap::new();
        for id in self.db.get_outgoing_edges_with_label(source, label.name()) {
            if edges.insert(self.db.get_edge_target(id)?, id).is_some() {
                return Err(StoreError::Damaged {
                    place: format!("{} from {source}", label.name()),
                    reason: "two live edges with one source, label and target",
                });
            }
        }
        Ok(edges)
    }
}

/// The transaction time that sees every record. A commit can stamp its record
/// a tick after the clock that a read sees. One second covers it.
fn all_known() -> Timestamp {
    ValidTime::from_micros(ValidTime::now().micros().saturating_add(1_000_000)).stamp()
}

/// Checks that `dir` is a store of this layout, or makes it one.
fn claim(dir: &Path) -> Result<(), StoreError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| StoreError::Io { path, source }
    };
    fs::create_dir_all(dir).map_err(io(dir))?;
    let file = dir.join(LAYOUT_FILE);
    match fs::read_to_string(&file) {
        Ok(found) if found.trim_end() == LAYOUT => return Ok(()),
        Ok(found) => {
            return Err(StoreError::Layout {
                path: dir.to_path_buf(),
                found: found.trim_end().chars().take(80).collect(),
                expected: LAYOUT,
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io(&file)(error)),
    }
    for entry in fs::read_dir(dir).map_err(io(dir))? {
        if !is_of_a_start(&entry.map_err(io(dir))?.file_name()) {
            return Err(StoreError::NotAStore(dir.to_path_buf()));
        }
    }
    // Before the layout: a start that stops between the two goes on as a new store.
    let small = dir.join(SMALL_LOG_FILE);
    fs::write(&small, "").map_err(io(&small))?;
    let draft = dir.join(LAYOUT_DRAFT);
    fs::write(&draft, format!("{LAYOUT}\n")).map_err(io(&draft))?;
    fs::rename(&draft, &file).map_err(io(&file))
}

/// Whether a store that nobody wrote to yet can have this file: the draft of a
/// start that stopped half way, or what says that the store is encrypted.
fn is_of_a_start(name: &OsStr) -> bool {
    [
        LAYOUT_DRAFT,
        SMALL_LOG_FILE,
        AUTHORITY_FILE,
        STORE_MARKER_FILE,
    ]
    .iter()
    .any(|file| name == *file)
}

fn damaged(node: &NodeRef, reason: &'static str) -> StoreError {
    StoreError::Damaged {
        place: node.to_string(),
        reason,
    }
}

/// The time and state that the store keeps on each node.
fn state(node: &NodeRef, stored: &PropertyMap) -> Result<(ValidTime, bool), StoreError> {
    match (stored.get(SINCE), stored.get(LIVE)) {
        (Some(PropertyValue::Int(since)), Some(PropertyValue::Bool(live))) => {
            Ok((ValidTime::from_micros(*since), *live))
        }
        _ => Err(damaged(node, "no time or no state")),
    }
}

fn found(node: &NodeRef, stored: &PropertyMap) -> Result<Found, StoreError> {
    let (since, live) = state(node, stored)?;
    let version = Version {
        since,
        properties: read(node.label.properties(), stored)?,
    };
    Ok(if live {
        Found::Live(version)
    } else {
        Found::Deleted(version)
    })
}

fn read(
    schema: &'static [crate::engine::store::schema::Property],
    stored: &PropertyMap,
) -> Result<Properties, StoreError> {
    let mut properties = Properties::new();
    for property in schema {
        if let Some(value) = stored.get(property.name) {
            let value = Value::from_property(value).ok_or_else(|| StoreError::Damaged {
                place: property.name.to_owned(),
                reason: "a type that the store never writes",
            })?;
            properties.insert(property.name, value);
        }
    }
    Ok(properties)
}
