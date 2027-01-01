//! The vector indexes: what is near to a vector, and which node changed its
//! direction.
//!
//! `AletheiaDB` has both in one index of a property. The temporal part keeps
//! each vector that a node ever had, and its snapshots are one for each
//! transaction. [`Batch`](crate::engine::store::Batch) has a node once, so two
//! versions of a node are never in one snapshot, and no change is missed.

use aletheiadb::SimilarityQuery;
use aletheiadb::core::temporal::TimeRange;
use aletheiadb::index::vector::temporal::{
    DriftMetric, SnapshotStrategy, SnapshotTierConfig, TemporalVectorConfig,
};
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};

use super::Store;
use super::read::EntryId;
use crate::engine::store::error::StoreError;
use crate::engine::store::value::Vector;

/// The snapshots that stay in memory. The others are on disk, and only a
/// question about the past reads them. The default of 64 can hold the whole
/// first filling of a store.
const RECENT: usize = 2;

/// The snapshots that stay at all. A snapshot that goes takes the changes of
/// its time with it, so none may go.
const MOST_SNAPSHOTS: usize = 1_000_000_000;

pub(super) fn tiers() -> SnapshotTierConfig {
    SnapshotTierConfig::default().with_recent_window(RECENT)
}

impl Store {
    /// Keeps an index of the vectors of a property, now and after each open. It
    /// does nothing when the index is there.
    ///
    /// # Errors
    ///
    /// When the property has an index for another width.
    pub fn index_vectors(
        &self,
        property: &'static str,
        dimensions: usize,
    ) -> Result<(), StoreError> {
        // One byte for each number would do, because the node has the exact
        // vector. But `AletheiaDB` 0.7.0 cannot load such an index again, and
        // makes it anew at each open.
        let near = HnswConfig::new(dimensions, DistanceMetric::Cosine);
        let over_time = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            max_snapshots: MOST_SNAPSHOTS,
            ..TemporalVectorConfig::default()
        };
        self.db
            .vector_index(property)
            .hnsw(near)
            .temporal(over_time)
            .enable()?;
        Ok(())
    }

    /// About `count` nodes whose vectors are nearest to `vector`, in no order.
    /// The index can miss one. Compare the vectors of the nodes for the exact
    /// order.
    ///
    /// # Errors
    ///
    /// When the property has no index, or one for another width.
    pub fn near(
        &self,
        property: &'static str,
        vector: &Vector,
        count: usize,
    ) -> Result<Vec<EntryId>, StoreError> {
        let near = SimilarityQuery::from_embedding(vector.numbers())
            .k(count)
            .property(property);
        let found = self.db.similarity_search(near)?;
        Ok(found.into_iter().map(|(id, _)| EntryId(id)).collect())
    }

    /// The nodes with a version whose vector is at least `least` away from the
    /// one before it, as a cosine distance. Their versions say when.
    ///
    /// The index orders the vectors by when they were written, and a correction
    /// is a write too, so this can name a node that never changed in the world.
    ///
    /// # Errors
    ///
    /// When the property has no index.
    pub fn drifted(&self, property: &'static str, least: f32) -> Result<Vec<EntryId>, StoreError> {
        let ever = TimeRange::new(0.into(), i64::MAX.into()).map_err(aletheiadb::Error::from)?;
        let found = self
            .db
            .find_drift_in(property, least, ever, DriftMetric::Cosine)?;
        Ok(found.into_iter().map(|(id, _)| EntryId(id)).collect())
    }
}
