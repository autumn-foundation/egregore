//! `eg daemon start`: spawns `daemon run` detached and waits for it to answer.
//!
//! The child's stderr stays closed. A pipe would break as soon as `daemon
//! start` returns, and the daemon's next `eprintln!` would then panic. So the
//! child reports a startup failure through a temporary file that the parent
//! creates and removes (issue #668).

use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};

use super::{
    DaemonConfig, DaemonMetadata, START_TIMEOUT, StoreLease, active_metadata,
    already_running_error, mark_metadata_crashed_if_store_unleased, metadata_path, run_foreground,
    store_is_unleased,
};

/// Why `eg daemon start` gave up on the daemon it spawned.
///
/// Each message starts with its stable [`code`](Self::code).
#[derive(Debug, thiserror::Error)]
pub enum DaemonStartError {
    /// The spawned daemon exited before it answered.
    #[error("{}: daemon for {} exited during startup ({status}): {}", self.code(), .data_dir.display(), .cause.as_deref().unwrap_or("it reported no error; run `eg daemon run` with the same options to see its output"))]
    Exited {
        /// Data directory the daemon was started for.
        data_dir: PathBuf,
        /// How the daemon process ended.
        status: ExitStatus,
        /// The error the daemon reported. A panic or a signal leaves none.
        cause: Option<String>,
    },
    /// The spawned daemon still runs but did not answer in time.
    #[error("{}: daemon for {} did not answer within {} s; process {pid} is still running and may finish starting, so check `eg daemon status`", self.code(), .data_dir.display(), .waited.as_secs())]
    TimedOut {
        /// Data directory the daemon was started for.
        data_dir: PathBuf,
        /// Process ID of the daemon that is still starting.
        pid: u32,
        /// How long the start waited.
        waited: Duration,
    },
}

impl DaemonStartError {
    /// Stable machine-readable code for this refusal.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Exited { .. } => "daemon_start_failed",
            Self::TimedOut { .. } => "daemon_start_timed_out",
        }
    }
}

/// Starts a daemon in the background and waits until it responds.
///
/// # Errors
///
/// Returns an error if another daemon is running or the child cannot be
/// spawned, and a [`DaemonStartError`] if the child exits or does not become
/// healthy before the startup timeout.
pub fn start_background(config: &DaemonConfig) -> Result<DaemonMetadata> {
    if let Some(metadata) = active_metadata(&config.data_dir)? {
        return Err(already_running_error(&config.data_dir, &metadata));
    }
    let metadata_path = metadata_path(&config.data_dir);
    if metadata_path.exists() {
        if !mark_metadata_crashed_if_store_unleased(&config.data_dir)? {
            return Err(anyhow!(
                "daemon metadata is unresponsive but store lease is still held for {}",
                config.data_dir.display()
            ));
        }
    } else if StoreLease::try_acquire(&config.data_dir)?.is_none() {
        return Err(anyhow!(
            "embedded store lease is still held for {}",
            config.data_dir.display()
        ));
    }

    let mut command = Command::new(crate::own_binary::own_binary()?);
    command
        .arg("daemon")
        .arg("run")
        .arg("--data-dir")
        .arg(&config.data_dir)
        .arg("--host")
        .arg(&config.host)
        .arg("--port")
        .arg(config.port.to_string())
        .arg("--write-queue-capacity")
        .arg(config.write_queue_capacity.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(token_ttl_ms) = config.token_ttl_ms {
        command.arg("--token-ttl-ms").arg(token_ttl_ms.to_string());
    }
    if config.embed {
        command.arg("--embed");
    }
    // Without a writable temp dir the daemon can still start; only the cause
    // of a failure is lost.
    let error_file = tempfile::NamedTempFile::new().ok();
    if let Some(file) = &error_file {
        command.arg("--startup-error-file").arg(file.path());
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }

    let mut child = command.spawn().context("failed to spawn egregore daemon")?;
    wait_until_running(
        &config.data_dir,
        &mut child,
        error_file.as_ref().map(tempfile::NamedTempFile::path),
    )
}

/// Runs the daemon as the child of [`start_background`], leaving the error
/// text in `error_file` when it fails.
///
/// The file is never created here: the parent removes it once the start is
/// decided, and a later failure must not bring it back.
///
/// # Errors
///
/// Returns the error of [`run_foreground`].
pub fn run_background_child(config: &DaemonConfig, error_file: &Path) -> Result<()> {
    let result = run_foreground(config);
    if let Err(error) = &result
        && let Ok(mut file) = OpenOptions::new().write(true).open(error_file)
    {
        // Best effort: the exit status still tells the parent it failed.
        let _ = write!(file, "{error:#}");
    }
    result
}

fn wait_until_running(
    data_dir: &Path,
    child: &mut Child,
    error_file: Option<&Path>,
) -> Result<DaemonMetadata> {
    let start = Instant::now();
    loop {
        if let Some(metadata) = active_metadata(data_dir)? {
            return Ok(metadata);
        }
        let exited = child
            .try_wait()
            .context("failed to inspect the spawned daemon")?;
        let timed_out = start.elapsed() > START_TIMEOUT;
        if let Some(status) = exited {
            // A held lease means the child lost the store to another process,
            // often a concurrent `daemon start`. That daemon may be about to
            // answer, so keep waiting for it.
            if timed_out || store_is_unleased(data_dir)? {
                return Err(DaemonStartError::Exited {
                    data_dir: data_dir.to_path_buf(),
                    status,
                    cause: error_file.and_then(reported_error),
                }
                .into());
            }
        } else if timed_out {
            return Err(DaemonStartError::TimedOut {
                data_dir: data_dir.to_path_buf(),
                pid: child.id(),
                waited: START_TIMEOUT,
            }
            .into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn reported_error(error_file: &Path) -> Option<String> {
    let text = fs::read_to_string(error_file).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_that_reported_nothing_points_at_daemon_run() {
        let error = DaemonStartError::Exited {
            data_dir: PathBuf::from("store"),
            status: ExitStatus::default(),
            cause: None,
        };
        let text = error.to_string();
        assert!(text.starts_with("daemon_start_failed: "), "{text}");
        assert!(text.contains("`eg daemon run`"), "{text}");
    }

    #[test]
    fn a_timeout_has_its_own_code_and_names_the_live_process() {
        let error = DaemonStartError::TimedOut {
            data_dir: PathBuf::from("store"),
            pid: 4242,
            waited: START_TIMEOUT,
        };
        let text = error.to_string();
        assert!(text.starts_with("daemon_start_timed_out: "), "{text}");
        assert!(text.contains("within 10 s"), "{text}");
        assert!(text.contains("process 4242"), "{text}");
    }

    #[test]
    fn a_failed_child_fills_the_error_file_but_never_creates_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = DaemonConfig::new(dir.path().join("store"));
        config.token_ttl_ms = Some(0);

        let present = dir.path().join("present");
        fs::write(&present, "").expect("error file");
        let error = run_background_child(&config, &present).expect_err("zero ttl is refused");
        assert_eq!(reported_error(&present), Some(format!("{error:#}")));

        let removed = dir.path().join("removed");
        run_background_child(&config, &removed).expect_err("zero ttl is refused");
        assert!(!removed.exists());
        assert_eq!(reported_error(&removed), None);
    }
}
