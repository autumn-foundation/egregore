//! How a long-running service started and stopped, in its own log.
//!
//! zerg runs `eg serve` and `eg daemon run` on a Sprite. Before this module
//! neither one said why it stopped, so a Sprite that slept and a process
//! that was killed for its memory left the same log: one start line after
//! another. Now each service writes one JSON line to stderr when it starts
//! and one when it stops, and the start line says how the last run ended.
//!
//! A [`RunRecord`] is a small file that says `starting`, `serving` or
//! `stopped`. A process that is killed cannot write `stopped`, so the next
//! start finds the old phase and reports an unclean end. An unclean end is
//! no proof of a crash: a host that drops a suspended Sprite also kills its
//! processes with no signal. `same_boot` tells the two apart. A machine that
//! booted since then took every process with it. A machine that did not boot
//! lost this one process, as an out-of-memory kill does.
//!
//! The record is a diagnostic. No failure to read or write it stops a
//! service.

use std::{
    fs::{File, OpenOptions},
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The record of the daemon, in its runtime directory.
pub const DAEMON_RUN_FILE: &str = "egregored.run.json";

/// The record of `eg serve`, in its feeds folder.
pub const SERVE_RUN_FILE: &str = "eg-serve.run.json";

/// The most bytes read back from a record. A real one is far smaller.
const MAX_RECORD_BYTES: u64 = 4_096;

/// Why a service stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// SIGTERM, which a Sprite sends before it stops a service.
    Sigterm,
    /// SIGINT, or Ctrl-C.
    Interrupt,
    /// `eg daemon stop`, or `POST /v1/admin/shutdown`.
    ShutdownRequest,
    /// The service returned a failure.
    Failed,
}

impl StopReason {
    /// The stable name of the reason in the log.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sigterm => "sigterm",
            Self::Interrupt => "interrupt",
            Self::ShutdownRequest => "shutdown_request",
            Self::Failed => "failed",
        }
    }
}

/// How far a run got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    /// The service started and does not answer yet. The daemon restores its
    /// store in this phase.
    Starting,
    /// The service answers.
    Serving,
    /// The service stopped and said why.
    Stopped,
}

impl RunPhase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Serving => "serving",
            Self::Stopped => "stopped",
        }
    }
}

/// The content of a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Run {
    phase: RunPhase,
    started_at_unix_ms: u64,
    #[serde(default)]
    boot_id: Option<String>,
    #[serde(default)]
    reason: Option<StopReason>,
}

/// How the run before this one ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LastRun {
    /// No run left a record.
    None,
    /// It stopped and said why.
    Clean {
        /// Why it stopped.
        reason: StopReason,
    },
    /// It returned a failure.
    Failed,
    /// It ended with no word: a kill, a crash or a host that went away.
    Unclean {
        /// How far it got.
        phase: RunPhase,
        /// Whether the machine is still in the boot of that run. `None`
        /// where the host names no boot.
        same_boot: Option<bool>,
    },
    /// The record cannot be read, or another live process holds it.
    Unknown,
}

impl LastRun {
    /// Reads how `run` ended, from a machine in the boot `boot_id`.
    fn of(run: &Run, boot_id: Option<&str>) -> Self {
        match (run.phase, run.reason) {
            (RunPhase::Stopped, Some(StopReason::Failed)) => Self::Failed,
            (RunPhase::Stopped, Some(reason)) => Self::Clean { reason },
            (RunPhase::Stopped, None) => Self::Unknown,
            (phase @ (RunPhase::Starting | RunPhase::Serving), _) => Self::Unclean {
                phase,
                same_boot: run
                    .boot_id
                    .as_deref()
                    .zip(boot_id)
                    .map(|(then, now)| then == now),
            },
        }
    }

    /// The fields of this end in a start line.
    fn fields(&self) -> Value {
        match self {
            Self::None => json!({ "last_run": "none" }),
            Self::Clean { reason } => {
                json!({ "last_run": "clean", "last_reason": reason.as_str() })
            }
            Self::Failed => json!({ "last_run": "failed" }),
            Self::Unclean { phase, same_boot } => json!({
                "last_run": "unclean",
                "last_phase": phase.as_str(),
                "same_boot": same_boot,
            }),
            Self::Unknown => json!({ "last_run": "unknown" }),
        }
    }
}

/// The record of one run of a service. A drop without [`RunRecord::stop`]
/// leaves the record as it is, so the next start reports an unclean end.
#[derive(Debug)]
pub struct RunRecord {
    service: &'static str,
    run: Mutex<Run>,
    /// The locked file. `None` when it cannot be used: the service still
    /// logs its start and stop.
    file: Option<File>,
}

impl RunRecord {
    /// Opens the record at `path`, logs the start of `service` with the end
    /// of its last run, and marks this run as starting.
    #[must_use]
    pub fn start(service: &'static str, path: &Path) -> Self {
        let boot_id = boot_id();
        let (file, last) = open(path, boot_id.as_deref());
        let record = Self {
            service,
            run: Mutex::new(Run {
                phase: RunPhase::Starting,
                started_at_unix_ms: unix_ms(),
                boot_id,
                reason: None,
            }),
            file,
        };
        record.save(|_| {});
        let mut line = json!({
            "egregore_event": "service_start",
            "service": service,
            "version": env!("CARGO_PKG_VERSION"),
            "at_unix_ms": unix_ms(),
        });
        if let (Value::Object(line), Value::Object(fields)) = (&mut line, last.fields()) {
            line.extend(fields);
        }
        log_line(&line);
        record
    }

    /// Marks that the service answers.
    pub fn serving(&self) {
        self.save(|run| run.phase = RunPhase::Serving);
    }

    /// Logs that the service begins to stop for `reason`. It comes before
    /// the drain, so a kill in the middle of the drain still leaves the
    /// reason in the log.
    pub fn stopping(&self, reason: StopReason) {
        self.log("service_stopping", reason);
    }

    /// Marks this run as stopped for `reason`, and logs it.
    pub fn stop(&self, reason: StopReason) {
        self.save(|run| {
            run.phase = RunPhase::Stopped;
            run.reason = Some(reason);
        });
        self.log("service_stop", reason);
    }

    fn log(&self, event: &str, reason: StopReason) {
        log_line(&json!({
            "egregore_event": event,
            "service": self.service,
            "reason": reason.as_str(),
            "at_unix_ms": unix_ms(),
        }));
    }

    fn save(&self, change: impl FnOnce(&mut Run)) {
        let mut run = self
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        change(&mut run);
        if let Some(file) = &self.file {
            // The record is a diagnostic: a full disk must not stop a service.
            let _ = write_run(file, &run);
        }
        drop(run);
    }
}

impl Drop for RunRecord {
    /// Unlocks the file. To close it is not enough: a child process that this
    /// one is starting holds a copy until its `exec`, and the lock with it, so
    /// the next run would read [`LastRun::Unknown`].
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let _ = file.unlock();
        }
    }
}

/// Opens and locks the record at `path`, and reads how its last run ended.
/// The lock keeps a second live process of the same store from reading the
/// first one as an unclean end. The OS drops it when the process dies.
fn open(path: &Path, boot_id: Option<&str>) -> (Option<File>, LastRun) {
    let Some(parent) = path.parent() else {
        return (None, LastRun::Unknown);
    };
    if std::fs::create_dir_all(parent).is_err() {
        return (None, LastRun::Unknown);
    }
    // A link could point the write at any file of the user.
    if std::fs::symlink_metadata(path).is_ok_and(|found| !found.is_file()) {
        return (None, LastRun::Unknown);
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let Ok(file) = options.open(path) else {
        return (None, LastRun::Unknown);
    };
    if file.try_lock().is_err() {
        return (None, LastRun::Unknown);
    }
    let mut text = String::new();
    let last = match (&file).take(MAX_RECORD_BYTES).read_to_string(&mut text) {
        Ok(0) => LastRun::None,
        Ok(_) => serde_json::from_str::<Run>(&text)
            .map_or(LastRun::Unknown, |run| LastRun::of(&run, boot_id)),
        Err(_) => LastRun::Unknown,
    };
    (Some(file), last)
}

/// Replaces the content of `file` with `run`, through to the disk: a host
/// that goes away keeps nothing else.
fn write_run(mut file: &File, run: &Run) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(run)?;
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(&bytes)?;
    file.sync_data()
}

/// Writes one line to stderr. A closed stderr must not panic a service, as
/// `eprintln!` would.
fn log_line(line: &Value) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

/// The ID of the current boot, on Linux.
fn boot_id() -> Option<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = text.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

/// The signals that ask a service to stop.
#[derive(Debug)]
pub struct StopSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl StopSignals {
    /// Listens for the signals. From here on they no longer end the
    /// process, so the caller must act on [`StopSignals::next`]. It needs a
    /// tokio runtime with I/O.
    ///
    /// # Errors
    ///
    /// Returns an error when the OS refuses a handler.
    pub fn listen() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                terminate: signal(SignalKind::terminate())?,
                interrupt: signal(SignalKind::interrupt())?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    /// Waits for the next signal.
    pub async fn next(&mut self) -> StopReason {
        #[cfg(unix)]
        {
            std::future::poll_fn(|cx| {
                use std::task::Poll;
                if self.terminate.poll_recv(cx).is_ready() {
                    return Poll::Ready(StopReason::Sigterm);
                }
                if self.interrupt.poll_recv(cx).is_ready() {
                    return Poll::Ready(StopReason::Interrupt);
                }
                Poll::Pending
            })
            .await
        }
        #[cfg(not(unix))]
        {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
            StopReason::Interrupt
        }
    }
}

/// The thread that waits for the stop signals of one service. A drop ends
/// it, so a waiter never outlives its service: a later signal must not end a
/// process that still runs another one.
#[derive(Debug)]
#[must_use = "the wait ends as soon as the guard drops"]
pub struct StopWaiter {
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for StopWaiter {
    fn drop(&mut self) {
        drop(self.cancel.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Runs `stop` on the first stop signal, on a thread of its own, for a
/// service with no runtime. A second signal ends the process at once. Both
/// hold until the answered guard drops.
///
/// It returns once the signals are taken over, so a stop right after the
/// service says that it runs is a clean one.
pub fn on_stop_signal(stop: impl FnOnce(StopReason) + Send + 'static) -> StopWaiter {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async move {
            let Ok(mut signals) = StopSignals::listen() else {
                return;
            };
            drop(ready_tx);
            let wait = async move {
                stop(signals.next().await);
                signals.next().await;
                exit_now();
            };
            tokio::select! {
                // The guard sends nothing: its drop closes the channel.
                _ = cancel_rx => {}
                () = wait => {}
            }
        });
    });
    // Every way out of the thread drops the sender, so this never hangs.
    let _ = ready_rx.recv();
    StopWaiter {
        cancel: Some(cancel_tx),
        thread: Some(thread),
    }
}

/// Ends the process on a second stop signal: whoever sends two does not want
/// to wait for the drain. The run stays unclean, as it is.
pub fn exit_now() -> ! {
    std::process::exit(130)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(phase: RunPhase, reason: Option<StopReason>, boot_id: Option<&str>) -> Run {
        Run {
            phase,
            started_at_unix_ms: 1,
            boot_id: boot_id.map(str::to_owned),
            reason,
        }
    }

    fn last(path: &Path) -> LastRun {
        let (file, last) = open(path, boot_id().as_deref());
        // Another test may be starting a process that holds a copy of the
        // file: see `the_lock_ends_with_the_record_though_a_child_holds_the_file`.
        if let Some(file) = file {
            file.unlock().expect("unlock");
        }
        last
    }

    #[test]
    fn each_end_of_a_run_is_told_apart() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("new/run.json");
        assert_eq!(last(&path), LastRun::None);

        let record = RunRecord::start("test", &path);
        drop(record);
        assert!(matches!(
            last(&path),
            LastRun::Unclean {
                phase: RunPhase::Starting,
                ..
            }
        ));

        let record = RunRecord::start("test", &path);
        record.serving();
        drop(record);
        assert!(matches!(
            last(&path),
            LastRun::Unclean {
                phase: RunPhase::Serving,
                ..
            }
        ));

        let record = RunRecord::start("test", &path);
        record.serving();
        record.stop(StopReason::Sigterm);
        drop(record);
        assert_eq!(
            last(&path),
            LastRun::Clean {
                reason: StopReason::Sigterm
            }
        );

        let record = RunRecord::start("test", &path);
        record.stop(StopReason::Failed);
        drop(record);
        assert_eq!(last(&path), LastRun::Failed);
    }

    /// A process that this one starts holds a copy of every open file until its
    /// `exec`. A duplicated handle shares the lock in the same way.
    #[test]
    fn the_lock_ends_with_the_record_though_a_child_holds_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("run.json");
        let record = RunRecord::start("test", &path);
        let held_by_a_child = record
            .file
            .as_ref()
            .and_then(|file| file.try_clone().ok())
            .expect("duplicate handle");
        assert_eq!(last(&path), LastRun::Unknown, "a live run holds the lock");
        record.stop(StopReason::Interrupt);
        drop(record);
        assert_eq!(
            last(&path),
            LastRun::Clean {
                reason: StopReason::Interrupt
            }
        );
        drop(held_by_a_child);
    }

    #[test]
    fn an_unclean_end_says_whether_the_machine_booted_since() {
        let same_boot = |then, now| match LastRun::of(&run(RunPhase::Serving, None, then), now) {
            LastRun::Unclean { same_boot, .. } => same_boot,
            other => panic!("not unclean: {other:?}"),
        };
        assert_eq!(same_boot(Some("a"), Some("a")), Some(true));
        assert_eq!(same_boot(Some("a"), Some("b")), Some(false));
        assert_eq!(same_boot(None, Some("b")), None);
        assert_eq!(same_boot(Some("a"), None), None);
    }

    #[test]
    fn a_torn_record_is_unknown_and_the_next_run_repairs_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("run.json");
        std::fs::write(&path, r#"{"phase":"serv"#).expect("torn record");
        assert_eq!(last(&path), LastRun::Unknown);
        let record = RunRecord::start("test", &path);
        record.stop(StopReason::Interrupt);
        drop(record);
        assert_eq!(
            last(&path),
            LastRun::Clean {
                reason: StopReason::Interrupt
            }
        );
    }

    #[test]
    fn a_live_process_is_no_unclean_end() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("run.json");
        let live = RunRecord::start("test", &path);
        assert_eq!(last(&path), LastRun::Unknown);
        // The second process leaves the record of the first alone.
        RunRecord::start("test", &path).stop(StopReason::Failed);
        live.stop(StopReason::Sigterm);
        drop(live);
        assert_eq!(
            last(&path),
            LastRun::Clean {
                reason: StopReason::Sigterm
            }
        );
    }

    #[test]
    fn a_waiter_ends_with_its_service() {
        let held = std::sync::Arc::new(());
        let inside = std::sync::Arc::clone(&held);
        let waiter = on_stop_signal(move |_| drop(inside));
        assert_eq!(std::sync::Arc::strong_count(&held), 2, "the thread waits");
        drop(waiter);
        assert_eq!(std::sync::Arc::strong_count(&held), 1, "the thread ended");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_never_written_through() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("target");
        std::fs::write(&target, "keep").expect("target");
        let path = dir.path().join("run.json");
        std::os::unix::fs::symlink(&target, &path).expect("link");
        RunRecord::start("test", &path).stop(StopReason::Sigterm);
        assert_eq!(std::fs::read_to_string(&target).expect("target"), "keep");
    }
}
