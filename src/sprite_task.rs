//! A Sprite task that keeps the index Sprite running while it works.
//!
//! zerg runs `eg serve` and the daemon on a Sprite per owner (ADR 0008).
//! A Sprite pauses soon after its last inbound request, and a pause
//! freezes every process on it. A code feed answers its start request at
//! once and then runs for minutes on its own thread, so the Sprite would
//! pause in the middle of the replay or the ingest. A task on the Sprite
//! API socket keeps the Sprite running while it lives.
//!
//! A [`Keeper`] counts busy guards. While a due guard lives, it puts the
//! task, refreshes it each minute with an expiry of five minutes, and
//! deletes it when the last guard drops. A crash then costs at most five
//! minutes of compute. Each process keeps its own task, named by its base
//! name and process id, so a delete by one process never ends the hold of
//! another.
//!
//! [`Keeper::soon`] makes a guard that is due only after a grace. A quick
//! request then never calls the Sprite API. [`Keeper::busy`] makes a guard
//! that is due at once, for long work such as a feed run.
//!
//! A host with no socket holds nothing, so a laptop or a CI runner never
//! starts a keeper thread. [`install`] sets the keeper of the process; the
//! free functions [`busy`] and [`soon`] use it, and hold nothing before it.
//! The same rule binds the littleguy daemon (littleguy issue #289).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// The socket of the Sprite API inside a Sprite.
pub const SOCKET: &str = "/.sprite/api.sock";

/// The task of `eg serve`.
pub const SERVE_TASK: &str = "eg-serve";

/// The task of the daemon.
pub const DAEMON_TASK: &str = "egd";

/// How long a task lives without a refresh, in seconds.
const EXPIRE_SECS: u64 = 300;

/// How often a held task is refreshed.
const REFRESH: Duration = Duration::from_mins(1);

/// How soon a put that failed tries again. A Sprite pauses about thirty
/// seconds after it goes idle, so the retry comes well before that.
const RETRY: Duration = Duration::from_secs(5);

/// How long one call to the socket may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a request runs before it holds the Sprite. Most requests end
/// in milliseconds. A Sprite pauses about thirty seconds after it goes
/// idle, so a second of grace loses nothing.
pub const HOLD_AFTER: Duration = Duration::from_secs(1);

/// What the keeper does with its task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldStep {
    /// A due guard lives, and the keeper holds no task. It puts the task.
    Put,
    /// A due guard lives, and the keeper holds the task. It refreshes the
    /// task when the refresh is due.
    Keep,
    /// No due guard lives, and the keeper holds the task. It deletes it.
    Delete,
    /// No due guard lives, and the keeper holds no task.
    Idle,
}

/// The step of the keeper, given the due guards and whether it holds the
/// task. The keeper holds exactly while `due > 0`. It puts only a task it
/// does not hold, and deletes only a task it holds.
#[must_use]
pub const fn hold_step(due: usize, held: bool) -> HoldStep {
    match (due > 0, held) {
        (true, false) => HoldStep::Put,
        (true, true) => HoldStep::Keep,
        (false, true) => HoldStep::Delete,
        (false, false) => HoldStep::Idle,
    }
}

/// The live guards of a keeper and when each one is due.
#[derive(Debug, Default)]
struct State {
    guards: BTreeMap<u64, Instant>,
    next_id: u64,
    stopped: bool,
}

impl State {
    fn due(&self, now: Instant) -> usize {
        self.guards.values().filter(|due| **due <= now).count()
    }

    fn next_due(&self, now: Instant) -> Option<Instant> {
        self.guards.values().copied().filter(|due| *due > now).min()
    }
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// How often a keeper calls the socket.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// The refresh of a task that the last put started.
    pub every: Duration,
    /// The retry of a put that failed.
    pub retry: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            every: REFRESH,
            retry: RETRY,
        }
    }
}

/// Counts busy guards, and holds a Sprite task while a due guard lives.
#[derive(Debug, Clone, Default)]
pub struct Keeper {
    /// `None` when the keeper holds nothing.
    shared: Option<Arc<Shared>>,
}

impl Keeper {
    /// A keeper that holds nothing.
    #[must_use]
    pub const fn none() -> Self {
        Self { shared: None }
    }

    /// A keeper of the task `name` on `socket`. It holds nothing on a host
    /// with no socket.
    #[must_use]
    pub fn start_at(socket: &Path, name: &str, pace: Pace) -> Self {
        if !socket.exists() {
            return Self::none();
        }
        let shared = Arc::new(Shared::default());
        let thread_shared = Arc::clone(&shared);
        let socket = socket.to_path_buf();
        let name = name.to_owned();
        let started = thread::Builder::new()
            .name(format!("sprite-task-{name}"))
            .spawn(move || keep(&thread_shared, &socket, &name, pace));
        match started {
            Ok(_) => Self {
                shared: Some(shared),
            },
            Err(error) => {
                eprintln!("sprite task: the keeper did not start: {error}");
                Self::none()
            }
        }
    }

    /// Whether this keeper can hold the Sprite.
    #[must_use]
    pub const fn holds(&self) -> bool {
        self.shared.is_some()
    }

    /// A guard that holds the task at once, until it drops.
    pub fn busy(&self) -> Busy {
        self.guard(Duration::ZERO)
    }

    /// A guard that holds the task once `after` passes, until it drops.
    /// Work that ends sooner holds nothing.
    pub fn soon(&self, after: Duration) -> Busy {
        self.guard(after)
    }

    fn guard(&self, after: Duration) -> Busy {
        let Some(shared) = &self.shared else {
            return Busy { held: None };
        };
        let id = {
            let mut state = shared.lock();
            let id = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            state.guards.insert(id, Instant::now() + after);
            id
        };
        shared.changed.notify_all();
        Busy {
            held: Some((Arc::clone(shared), id)),
        }
    }

    /// Stops the keeper thread. It deletes a held task first. Guards that
    /// still live hold nothing more.
    pub fn stop(&self) {
        if let Some(shared) = &self.shared {
            shared.lock().stopped = true;
            shared.changed.notify_all();
        }
    }
}

/// One piece of work that keeps the Sprite running until it drops.
#[derive(Debug)]
#[must_use = "the Sprite may pause as soon as the guard drops"]
pub struct Busy {
    held: Option<(Arc<Shared>, u64)>,
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some((shared, id)) = self.held.take() {
            shared.lock().guards.remove(&id);
            shared.changed.notify_all();
        }
    }
}

/// The keeper of the process, once [`install`] sets it.
static PROCESS: OnceLock<Keeper> = OnceLock::new();

/// Starts the keeper of the process for the task `name` on [`SOCKET`].
///
/// Call it once, at the start of a long-lived server. A second call keeps
/// the first keeper. Returns whether this process can hold the Sprite.
pub fn install(name: &str) -> bool {
    let task = task_name(name, std::process::id());
    PROCESS
        .get_or_init(|| Keeper::start_at(Path::new(SOCKET), &task, Pace::default()))
        .holds()
}

/// The task of one process: its base name and its process id. Two daemons
/// on one Sprite serve two stores, and a delete by one must never end the
/// hold of the other.
#[must_use]
pub fn task_name(base: &str, pid: u32) -> String {
    format!("{base}-{pid}")
}

/// The keeper of the process, or one that holds nothing.
#[must_use]
pub fn process() -> Keeper {
    PROCESS.get().cloned().unwrap_or_default()
}

/// A guard on the keeper of the process that holds at once.
pub fn busy() -> Busy {
    process().busy()
}

/// A guard on the keeper of the process that holds after [`HOLD_AFTER`].
pub fn soon() -> Busy {
    process().soon(HOLD_AFTER)
}

/// The loop of a keeper thread.
fn keep(shared: &Shared, socket: &Path, name: &str, pace: Pace) {
    let mut held = false;
    let mut refresh_at: Option<Instant> = None;
    let mut state = shared.lock();
    loop {
        if state.stopped {
            drop(state);
            if held {
                end(socket, name);
            }
            return;
        }
        let now = Instant::now();
        let due = state.due(now);
        let step = hold_step(due, held);
        let refresh_due = refresh_at.is_some_and(|at| at <= now);
        if matches!(step, HoldStep::Put | HoldStep::Delete)
            || (step == HoldStep::Keep && refresh_due)
        {
            drop(state);
            match step {
                HoldStep::Put | HoldStep::Keep => {
                    // A put that fails still counts as held. The retry comes
                    // soon, and the delete at zero is harmless.
                    let wait = renew(socket, name, pace);
                    held = true;
                    refresh_at = Some(Instant::now() + wait);
                }
                HoldStep::Delete => {
                    end(socket, name);
                    held = false;
                    refresh_at = None;
                }
                HoldStep::Idle => {}
            }
            state = shared.lock();
            continue;
        }
        let wake = [state.next_due(now), refresh_at.filter(|_| held)]
            .into_iter()
            .flatten()
            .min();
        state = match wake {
            Some(at) => {
                let wait = at.saturating_duration_since(now);
                shared
                    .changed
                    .wait_timeout(state, wait)
                    .map_or_else(|poison| poison.into_inner().0, |(state, _)| state)
            }
            None => shared
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        };
    }
}

/// Puts or refreshes the task, and answers how long to wait before the
/// next put.
fn renew(socket: &Path, name: &str, pace: Pace) -> Duration {
    let body = format!("{{\"expire\":{EXPIRE_SECS}}}");
    match call(socket, "PUT", name, &body) {
        Ok(()) => pace.every,
        Err(error) => {
            eprintln!("sprite task {name}: the put failed, it tries again soon: {error}");
            pace.retry
        }
    }
}

/// Deletes the task. A delete that fails leaves the task to expire.
fn end(socket: &Path, name: &str) {
    if let Err(error) = call(socket, "DELETE", name, "") {
        eprintln!("sprite task {name}: the delete failed, the task expires: {error}");
    }
}

/// Sends one call on the socket, and fails unless it answers 2xx.
#[cfg(unix)]
fn call(socket: &Path, method: &str, name: &str, body: &str) -> std::io::Result<()> {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(CALL_TIMEOUT))?;
    stream.set_write_timeout(Some(CALL_TIMEOUT))?;
    let head = format!(
        "{method} /v1/tasks/{name} HTTP/1.1\r\nHost: sprite\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    let text = String::from_utf8_lossy(&answer);
    let status = text.split_whitespace().nth(1).unwrap_or_default();
    if status.starts_with('2') {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "the Sprite API answered {method} with `{}`",
            text.lines().next().unwrap_or_default()
        )))
    }
}

/// A host without Unix sockets has no Sprite API.
#[cfg(not(unix))]
fn call(_socket: &Path, _method: &str, _name: &str, _body: &str) -> std::io::Result<()> {
    Err(std::io::Error::other("no Sprite API on this host"))
}

#[cfg(all(test, unix))]
pub(crate) mod tests;
