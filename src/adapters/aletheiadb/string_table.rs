//! Keeps string IDs append-only across restarts of one store (ADR 0018).
//!
//! `AletheiaDB` persists every string as an ID into `strings/interner.idx`,
//! and replaces that file and the files that hold the IDs one after another.
//! An open numbers the strings anew (the WAL's property keys come first), so
//! the first persist after a restart writes a string table in a new order. A
//! process killed between those renames leaves the new table beside graph and
//! temporal files that still hold the old IDs, and every later open resolves
//! them, without an error, to unrelated strings (issue #613).
//!
//! Loading the saved table into the interner BEFORE the engine opens gives
//! each saved string its saved ID again. Every later table then only extends
//! the one on disk, so either generation of the table resolves the IDs of
//! either generation of the other files.

use std::sync::Arc;

use ::aletheiadb::{
    config::AletheiaDBConfig,
    encryption::{cipher::Cipher, manager::EncryptionManager},
    storage::index_persistence::{
        IndexPersistenceManager,
        strings::{load_string_interner_with_cipher, restore_string_interner},
    },
};

/// Loads the store's saved string table into the process-wide interner at the
/// saved IDs. Returns whether the live IDs now extend the saved ones.
///
/// `false` leaves the open exactly as safe as it was without this call. It
/// means that there is no readable table (a new store, or a damaged one, which
/// the engine's own load reports), or that this process already gave the IDs
/// to another store's strings: the interner is shared by every store that a
/// process opens, so only the first one can keep its numbering.
pub(super) fn pin_string_ids(config: &AletheiaDBConfig) -> bool {
    let path = IndexPersistenceManager::new(&config.persistence.data_dir).interner_path();
    if !config.persistence.load_on_startup || !path.exists() {
        return false;
    }
    let cipher: Option<Arc<dyn Cipher>> = if config.encryption.enabled {
        match EncryptionManager::from_config(&config.encryption) {
            Ok(manager) => Some(Arc::clone(manager.index_cipher())),
            Err(_) => return false,
        }
    } else {
        None
    };
    let Ok(table) = load_string_interner_with_cipher(&path, cipher.as_ref()) else {
        return false;
    };
    let Ok(ids) = restore_string_interner(&table) else {
        return false;
    };
    (0..table.strings.len()).all(|position| {
        u32::try_from(position)
            .ok()
            .and_then(|saved| ids.resolve(saved).map(|live| live.as_u32() == saved))
            .unwrap_or(false)
    })
}
