#[cfg(feature = "embedded-aletheiadb")]
use super::engine_write::WriteStore;
#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(unused_imports))]
use super::*;

/// Implements `eg forget` (issue #231): logical, auditable retraction of one
/// persisted record from every transaction-time-current read surface.
///
/// Reads the current store view, resolves the retraction through the pure
/// [`crate::forget`] logic, persists the generated retraction-event node and
/// tombstone through the adapter, and prints a machine-readable JSON envelope.
/// Failures print a JSON envelope to stderr and exit 1 (refused or malformed)
/// or 2 (handle not found).
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn forget_cmd(
    handle: &str,
    data_dir: &Path,
    reason: String,
    retracted_by: String,
    transaction_time: Option<String>,
) -> Result<()> {
    let mut store = WriteStore::open(data_dir)?;
    let records = store.records()?;
    store.can_forget(handle)?;

    let req = crate::forget::ForgetRequest {
        handle: handle.to_owned(),
        reason,
        retracted_by,
        transaction_time,
    };
    let outcome = match crate::forget::retract_from_records(&records, &req) {
        Ok(outcome) => outcome,
        Err(error) => {
            eprintln!("{}", error.to_json());
            std::process::exit(error.exit_code());
        }
    };

    let (action, event) = match outcome {
        crate::forget::ForgetOutcome::Retracted {
            event,
            records: generated,
        } => {
            store.write(&generated, "retraction records")?;
            ("retracted", event)
        }
        crate::forget::ForgetOutcome::AlreadyRetracted { event } => ("already_retracted", event),
    };
    // Also after nothing new: an older `eg` kept the content.
    store.finish_forgetting()?;

    let envelope = serde_json::json!({
        "ok": true,
        "action": action,
        "retraction": event,
    });
    println!("{}", serde_json::to_string(&envelope)?);
    Ok(())
}
