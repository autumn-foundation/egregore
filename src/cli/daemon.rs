#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(unused_imports))]
use super::*;

#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn daemon(action: DaemonAction) -> Result<()> {
    match action {
        DaemonAction::Start {
            data_dir,
            host,
            port,
            write_queue_capacity,
            token_ttl_ms,
            embed,
        } => {
            let mut config = DaemonConfig::new(data_dir);
            config.host = host;
            config.port = port;
            config.write_queue_capacity = write_queue_capacity;
            config.token_ttl_ms = token_ttl_ms;
            config.embed = embed;
            let metadata = crate::daemon::start_background(&config)?;
            println!("daemon started at {}", metadata.address);
            Ok(())
        }
        DaemonAction::Run {
            data_dir,
            host,
            port,
            write_queue_capacity,
            token_ttl_ms,
            embed,
            startup_error_file,
        } => {
            let mut config = DaemonConfig::new(data_dir);
            config.host = host;
            config.port = port;
            config.write_queue_capacity = write_queue_capacity;
            config.token_ttl_ms = token_ttl_ms;
            config.embed = embed;
            // On a Sprite, calls and ingest jobs hold the Sprite running.
            crate::sprite_task::install(crate::sprite_task::DAEMON_TASK);
            startup_error_file.map_or_else(
                || crate::daemon::run_foreground(&config),
                |file| crate::daemon::run_background_child(&config, &file),
            )
        }
        DaemonAction::Status { data_dir } => {
            let Some(metadata) = crate::daemon::active_metadata(&data_dir)? else {
                anyhow::bail!("daemon not running for {}", data_dir.display());
            };
            println!("daemon running at {}", metadata.address);
            let client = crate::daemon::DaemonClient::new(metadata);
            let status = client.status()?;
            render_daemon_pressure(&status);
            Ok(())
        }
        DaemonAction::Stop { data_dir } => {
            crate::daemon::stop(&data_dir)?;
            println!("daemon stopped");
            Ok(())
        }
    }
}

/// One line for each stage of the write path that has run, in path order.
#[cfg(feature = "embedded-aletheiadb")]
fn write_stage_lines(status: &serde_json::Value) -> Vec<String> {
    [
        "queue_wait",
        "validate",
        "receipt",
        "ingest",
        "index_persist",
    ]
    .iter()
    .filter_map(|name| {
        let stage = &status["write_stages"][name];
        let count = stage["count"].as_u64().filter(|count| *count > 0)?;
        let ms = |field: &str| stage[field].as_u64().unwrap_or(0);
        Some(format!(
            "write stage {name}: {count} runs, last {} ms, max {} ms, total {} ms",
            ms("last_ms"),
            ms("max_ms"),
            ms("total_ms")
        ))
    })
    .collect()
}

/// Renders the daemon write-admission pressure block in human-readable form.
///
/// The HTTP `GET /v1/status` JSON remains the stable machine-readable contract;
/// this rendering is for operators reading the terminal.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn render_daemon_pressure(status: &serde_json::Value) {
    let pressure = &status["pressure"];
    let state = pressure["state"].as_str().unwrap_or("unknown");
    let depth = pressure["queue_depth"].as_u64().unwrap_or(0);
    let capacity = pressure["queue_capacity"].as_u64().unwrap_or(0);
    let rejections = pressure["total_rejections"].as_u64().unwrap_or(0);
    println!("pressure: {state} (write queue {depth}/{capacity}, {rejections} rejected)");
    if let Some(age_ms) = pressure["oldest_pending"]["age_ms"].as_u64() {
        println!("  oldest pending write: {age_ms} ms");
    }
    match state {
        "saturated" => {
            let retry_after_ms = pressure["retry_after_ms"].as_u64().unwrap_or(500);
            println!(
                "  daemon is alive but backpressuring: wait at least {retry_after_ms} ms, then retry the same write with its original idempotency key."
            );
            println!("  do not bypass the daemon with direct embedded writes.");
        }
        "busy" => {
            println!("  daemon is admitting writes; no retry action needed.");
        }
        _ => {
            println!("  daemon is idle and accepting writes.");
        }
    }
    for line in write_stage_lines(status) {
        println!("{line}");
    }
}

#[cfg(all(test, feature = "embedded-aletheiadb"))]
mod tests {
    use super::write_stage_lines;

    #[test]
    fn only_write_stages_that_ran_are_listed() {
        let status = serde_json::json!({ "write_stages": {
            "ingest": { "count": 2, "last_ms": 3, "max_ms": 9, "total_ms": 12 },
            "receipt": { "count": 0, "last_ms": 0, "max_ms": 0, "total_ms": 0 },
        }});
        assert_eq!(
            write_stage_lines(&status),
            ["write stage ingest: 2 runs, last 3 ms, max 9 ms, total 12 ms"]
        );
        // A daemon that predates the field lists none.
        assert!(write_stage_lines(&serde_json::json!({})).is_empty());
    }
}
