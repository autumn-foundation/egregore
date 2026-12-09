use super::*;

/// `eg query error-owners <handle>`: route an `ErrorSignature` to the authors
/// who own the files its resolved backtrace frames land in.
///
/// Exit codes: `0` on an answer (even with zero candidate owners, which carries
/// a `no_routable_frames` / `no_owned_paths` diagnostic); `1` on an ambiguous
/// fingerprint prefix or an out-of-range threshold/limit; `2` on an unmatched
/// handle or a store with no `Commit` history to compute ownership from.
pub(crate) fn query_error_owners_cmd(
    records: &[GraphRecord],
    handle: &str,
    options: &query::ErrorOwnersOptions<'_>,
    format: OutputFormat,
) -> Result<()> {
    match query::error_owners(records, handle, options) {
        Ok(answer) => {
            match format {
                OutputFormat::Json => {
                    #[derive(serde::Serialize)]
                    struct Resp<'a> {
                        ok: bool,
                        #[serde(flatten)]
                        answer: &'a query::ErrorOwners,
                    }
                    let output = serde_json::to_string(&Resp {
                        ok: true,
                        answer: &answer,
                    })
                    .context("failed to serialize error-owners answer")?;
                    println!("{output}");
                }
                OutputFormat::Text => print_error_owners_text(&answer),
            }
            Ok(())
        }
        Err(err) => {
            let exit_code = match err {
                query::ErrorOwnersError::NoMatch { .. } | query::ErrorOwnersError::NoHistory => 2,
                _ => 1,
            };
            let envelope = serde_json::json!({ "ok": false, "error": err });
            println!("{}", serde_json::to_string(&envelope)?);
            std::process::exit(exit_code);
        }
    }
}

/// Human-readable form: ranked owners, then the per-file routing table.
fn print_error_owners_text(answer: &query::ErrorOwners) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    println!(
        "error-owners: {} candidate owner(s){} over {} routed frame(s) from {} signature(s); unowned share {:.4}",
        answer.total_candidate_owners,
        truncated,
        answer.routed_frame_count,
        answer.signature_ids.len(),
        answer.unowned_frame_share
    );
    println!("note: {}", answer.disclaimer);
    for owner in &answer.candidate_owners {
        let identity = match (owner.author_name.as_deref(), owner.author_email.as_deref()) {
            (Some(name), Some(email)) => format!("{name} <{email}>"),
            (Some(name), None) => name.to_owned(),
            (None, Some(email)) => format!("<{email}>"),
            (None, None) => "(unrecorded author)".to_owned(),
        };
        println!(
            "#{} {} score={:.4} frame_hits={}",
            owner.rank,
            crate::embeddings::bounded_identity_field(&identity),
            owner.score,
            owner.frame_hits
        );
        for file in &owner.files {
            println!(
                "  {} share={:.4} commits={} frame_hits={} ({})",
                crate::embeddings::sanitized_handle(&file.repo_relative_path),
                file.share,
                file.commits,
                file.frame_hits,
                file.file_record_id
            );
        }
    }
    for path in &answer.routed_paths {
        println!(
            "path {} frame_hits={} status={} bus_factor={}",
            crate::embeddings::sanitized_handle(&path.repo_relative_path),
            path.frame_hits,
            path.ownership_status,
            path.bus_factor
        );
    }
    let u = &answer.unrouted_frames;
    println!(
        "unrouted: ambiguous={} unresolved={} target_without_path={}",
        u.ambiguous, u.unresolved, u.target_without_path
    );
    for diagnostic in &answer.diagnostics {
        println!("diagnostic: {diagnostic}");
    }
}
