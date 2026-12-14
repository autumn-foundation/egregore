//! `eg refresh --watch`: keep an embedded store current until stopped.
//!
//! The decisions (settle, dedupe, backoff, when history moves) live in
//! [`crate::refresh_watch`]; this module runs them against the real probe and
//! the real refresh, prints one report line per refresh, and stops cleanly on
//! Ctrl-C or SIGTERM after the refresh in progress finishes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::refresh_watch::{Decision, WatchState, probe_signature};

/// How the watch loop polls.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WatchSettings {
    /// Time between two probes.
    pub(crate) poll_interval: Duration,
    /// Polls a changed signature must stay unchanged before it refreshes.
    pub(crate) settle_polls: u32,
    /// Exit after this many refreshes (successful or not).
    pub(crate) max_refreshes: Option<u64>,
}

/// Runs the watch loop. Returns when stopped by a signal or after
/// `max_refreshes` refreshes.
///
/// Exits 2, like `eg refresh`, on a refresh precondition (`no_prior_scan`,
/// `repository_identity_mismatch`), on `not_a_git_repository` and on
/// `watch_requires_repository_root`: none of them can be fixed by waiting.
pub(crate) fn refresh_watch_cmd(
    options: &RefreshOptions,
    format: OutputFormat,
    settings: &WatchSettings,
) -> Result<()> {
    if !options.data_dir.exists() {
        exit_precondition(&RefreshPrecondition::NoPriorScan {
            data_dir: options.data_dir.clone(),
        });
    }
    let cache_path = options
        .cache
        .clone()
        .unwrap_or_else(|| options.data_dir.join("codegraph-cache.json"));
    let exclusions = vec![options.data_dir.clone(), cache_path];
    if let Err(error) = probe_signature(&options.repo_path, &exclusions) {
        let diagnostic = serde_json::json!({
            "code": "not_a_git_repository",
            "message": format!(
                "--watch needs a Git working tree to watch: {}: {error}",
                options.repo_path.display()
            ),
        });
        eprintln!("{diagnostic}");
        process::exit(2);
    }

    // A subdirectory scan walks the file system (untracked and ignored
    // sources included), which the tracked-only probe cannot see, so the
    // loop would miss edits. Watch the repository root only (PR #602 review).
    if !crate::identity::is_repo_root(&options.repo_path) {
        let diagnostic = serde_json::json!({
            "code": "watch_requires_repository_root",
            "message": format!(
                "--watch needs the root of a Git working tree, not a subdirectory: {}",
                options.repo_path.display()
            ),
        });
        eprintln!("{diagnostic}");
        process::exit(2);
    }

    let stop = install_stop_flag();
    let mut state = WatchState::new(settings.settle_polls);
    let mut refreshes: u64 = 0;
    eprintln!(
        "refresh --watch: watching {} every {} ms; Ctrl-C stops after the refresh in progress",
        options.repo_path.display(),
        settings.poll_interval.as_millis()
    );
    while !stop.load(Ordering::SeqCst) {
        match probe_signature(&options.repo_path, &exclusions) {
            Ok(signature) => {
                if let Decision::Refresh { head_moved } = state.observe(signature) {
                    run_cycle(options, format, head_moved, &mut state)?;
                    refreshes += 1;
                    if settings.max_refreshes.is_some_and(|max| refreshes >= max) {
                        break;
                    }
                }
            }
            // A probe can fail transiently (a rebase holding the index, a
            // checkout in progress): report it and poll again.
            Err(error) => print_event(format, "probe_failed", &error.to_string()),
        }
        sleep_unless_stopped(settings.poll_interval, &stop);
    }
    eprintln!("refresh --watch: stopped after {refreshes} refreshes");
    Ok(())
}

fn run_cycle(
    options: &RefreshOptions,
    format: OutputFormat,
    head_moved: bool,
    state: &mut WatchState,
) -> Result<()> {
    let mut cycle = options.clone();
    cycle.history = options.history && head_moved;
    match refresh_once(&cycle) {
        Ok(mut report) => {
            if options.history && !head_moved {
                report.history = refresh_history::HistoryCatchUpReport::head_unchanged();
            }
            print_report_line(&report, format)?;
            if report.history.failed() {
                state.refresh_failed();
            } else {
                state.refresh_succeeded();
            }
        }
        Err(error) => {
            if let Some(precondition) = error.downcast_ref::<RefreshPrecondition>() {
                exit_precondition(precondition);
            }
            print_event(format, "refresh_failed", &format!("{error:#}"));
            state.refresh_failed();
        }
    }
    Ok(())
}

fn exit_precondition(precondition: &RefreshPrecondition) -> ! {
    eprintln!("{}", precondition.diagnostic());
    process::exit(2);
}

/// One line per refresh: the compact JSON report, or a one-line text summary.
fn print_report_line(report: &RefreshReport, format: OutputFormat) -> Result<()> {
    use std::io::Write as _;
    match format {
        OutputFormat::Json => {
            let line = serde_json::to_string(report).context("failed to serialize report")?;
            println!("{line}");
        }
        OutputFormat::Text => {
            let value = serde_json::to_value(report).context("failed to serialize report")?;
            let count = |key: &str| value.get(key).and_then(serde_json::Value::as_u64);
            println!(
                "refreshed: rebuilt {} reused {} tombstoned {} freshness {} history {}",
                count("rebuilt_count").unwrap_or_default(),
                count("reused_count").unwrap_or_default(),
                count("tombstoned_count").unwrap_or_default(),
                value
                    .get("freshness_after_refresh")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown"),
                report.history.status,
            );
        }
    }
    // A consumer reads lines as they come: never leave one in the buffer.
    std::io::stdout().flush().context("failed to flush stdout")
}

/// A failed probe or refresh: one line, on stdout with the reports so a
/// consumer sees the gap, and bounded like every free-text field.
fn print_event(format: OutputFormat, event: &str, message: &str) {
    use std::io::Write as _;
    let message: String = message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(400)
        .collect();
    match format {
        OutputFormat::Json => println!(
            "{}",
            serde_json::json!({ "event": event, "message": message })
        ),
        OutputFormat::Text => println!("{event}: {message}"),
    }
    let _ = std::io::stdout().flush();
}

fn sleep_unless_stopped(interval: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + interval;
    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

/// A flag set by the first Ctrl-C (and SIGTERM on Unix). The loop checks it
/// between refreshes, so a refresh is never cut off mid-write by a signal.
fn install_stop_flag() -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    spawn_signal_waiter(Arc::clone(&stop), SignalKind::Interrupt);
    #[cfg(unix)]
    spawn_signal_waiter(Arc::clone(&stop), SignalKind::Terminate);
    stop
}

#[derive(Clone, Copy)]
enum SignalKind {
    Interrupt,
    #[cfg(unix)]
    Terminate,
}

fn spawn_signal_waiter(stop: Arc<AtomicBool>, kind: SignalKind) {
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let received = runtime.block_on(async move {
            match kind {
                SignalKind::Interrupt => tokio::signal::ctrl_c().await.is_ok(),
                #[cfg(unix)]
                SignalKind::Terminate => {
                    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    {
                        Ok(mut signal) => signal.recv().await.is_some(),
                        Err(_) => false,
                    }
                }
            }
        });
        if received {
            eprintln!("refresh --watch: stopping after the refresh in progress");
            stop.store(true, Ordering::SeqCst);
        }
    });
}
