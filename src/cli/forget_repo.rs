#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(unused_imports))]
use super::*;

/// Implements `eg forget-repo <selector>` (issue #248): logically evict every
/// record belonging to ONE repository from a shared multi-repo embedded store,
/// across every domain, leaving co-resident repositories byte-identical.
///
/// Dry-run is the DEFAULT (no `--confirm`): the command is strictly read-only,
/// never takes the write lease, reads a throwaway snapshot copy, and prints the
/// eviction PLAN. `--confirm` opens the real store (write lease → inherits the
/// `store_contended` refusal), writes one eviction event plus one tombstone per
/// attributed record, and prints the same envelope shape with an `evicted`
/// action. Selector-resolution failures print a machine-readable JSON envelope
/// on stderr and exit 2 (unknown / ambiguous); malformed request fields exit 1.
/// See `docs/cli/forget-repo.md`.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn forget_repo_cmd(
    selector: &str,
    data_dir: &Path,
    reason: String,
    evicted_by: String,
    transaction_time: Option<String>,
    confirm: bool,
) -> Result<()> {
    let req = crate::repo_evict::EvictionRequest {
        selector: selector.to_owned(),
        reason,
        evicted_by,
        transaction_time,
    };

    validate_existing_embedded_store(data_dir)?;
    engine_forget::forget_repo(&req, data_dir, confirm)
}
