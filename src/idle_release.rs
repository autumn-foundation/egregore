//! Lets go of memory that a server keeps only to answer the next call faster.
//!
//! The daemon and `eg serve` keep full copies of the store between calls,
//! since agents call in bursts. After a burst the copies held gigabytes until
//! the next write, on a host that is paid by the memory in use. A server hands
//! each cache to [`release_when_idle`], which drops what no call has used for a
//! while. The next call reads the store again.

use std::{
    sync::{Arc, Mutex, PoisonError, Weak},
    thread,
    time::{Duration, Instant},
};

use crate::records_cache::RecordsCache;

/// How long a kept copy outlives the last call that used it. Longer than the
/// pauses inside a burst of agent calls, much shorter than the gap between
/// bursts.
pub const KEEP_IDLE: Duration = Duration::from_mins(2);

/// A cache that can drop what no caller has used since `cutoff`.
pub trait ReleaseIdle: Send + Sync + 'static {
    /// Drops the kept copies last used before `cutoff` that no caller holds.
    /// Never waits for a caller.
    fn release_idle(&self, cutoff: Instant);
}

/// The records of [`RecordsCache`], dropped once no tool call has run for a
/// while. A server notes each call with [`Self::call`].
#[derive(Debug)]
pub struct IdleRecords {
    records: Arc<RecordsCache>,
    calls: Mutex<Calls>,
}

#[derive(Debug, Default)]
struct Calls {
    running: usize,
    /// When the last call ended. `None` when nothing ran since the last drop.
    ended: Option<Instant>,
}

/// One tool call that runs. It ends when this is dropped, also on a panic.
#[derive(Debug)]
pub struct RunningCall<'a>(&'a IdleRecords);

impl IdleRecords {
    /// Watches over `records`, with no call so far.
    #[must_use]
    pub fn new(records: Arc<RecordsCache>) -> Self {
        Self {
            records,
            calls: Mutex::default(),
        }
    }

    /// Notes that a call runs, until the answer is dropped.
    #[must_use]
    pub fn call(&self) -> RunningCall<'_> {
        self.change(|calls| calls.running += 1);
        RunningCall(self)
    }

    fn change<T>(&self, change: impl FnOnce(&mut Calls) -> T) -> T {
        change(&mut self.calls.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Drop for RunningCall<'_> {
    fn drop(&mut self) {
        self.0.change(|calls| {
            calls.running -= 1;
            calls.ended = Some(Instant::now());
        });
    }
}

impl ReleaseIdle for IdleRecords {
    fn release_idle(&self, cutoff: Instant) {
        let idle = self.change(|calls| {
            calls.running == 0 && calls.ended.take_if(|ended| *ended < cutoff).is_some()
        });
        if idle {
            self.records.forget();
        }
    }
}

/// Starts a thread that drops the copies in `cache` within one and a quarter
/// `keep` of their last use. The thread ends after `cache` is gone.
///
/// Without a thread the cache works as before and keeps its copies, so a
/// failed start is reported and is no error.
pub fn release_when_idle<T: ReleaseIdle>(cache: &Arc<T>, keep: Duration) {
    let cache: Weak<T> = Arc::downgrade(cache);
    let started = thread::Builder::new()
        .name("idle-release".to_owned())
        .spawn(move || {
            loop {
                thread::sleep(keep / 4);
                let Some(cache) = cache.upgrade() else {
                    return;
                };
                if let Some(cutoff) = Instant::now().checked_sub(keep) {
                    cache.release_idle(cutoff);
                }
            }
        });
    if let Err(error) = started {
        eprintln!("eg: kept store copies are not released when idle: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::StoreGeneration;

    #[derive(Default)]
    struct Probe(Mutex<Vec<Instant>>);

    impl ReleaseIdle for Probe {
        fn release_idle(&self, cutoff: Instant) {
            self.0.lock().expect("lock").push(cutoff);
        }
    }

    #[test]
    fn the_cache_is_asked_again_and_again_with_a_cutoff_in_the_past() {
        let probe = Arc::new(Probe::default());
        let keep = Duration::from_millis(40);
        release_when_idle(&probe, keep);
        let deadline = Instant::now() + Duration::from_secs(20);
        while probe.0.lock().expect("lock").len() < 2 {
            assert!(Instant::now() < deadline, "the cache was never asked");
            thread::sleep(Duration::from_millis(5));
        }
        let cutoffs = probe.0.lock().expect("lock").clone();
        assert!(cutoffs.iter().all(|cutoff| cutoff.elapsed() >= keep));
        assert!(cutoffs.is_sorted());
    }

    #[test]
    fn the_thread_does_not_keep_the_cache_alive() {
        let probe = Arc::new(Probe::default());
        let seen = Arc::downgrade(&probe);
        release_when_idle(&probe, Duration::from_hours(1));
        drop(probe);
        assert!(seen.upgrade().is_none());
    }

    #[test]
    fn records_go_once_no_call_ran_for_a_while() {
        let records = Arc::new(RecordsCache::new());
        let idle = IdleRecords::new(Arc::clone(&records));
        let read = || {
            let generation = Some(StoreGeneration {
                store: "store".to_owned(),
                daemon_pid: 7,
                daemon_started_at_unix_ms: 1_000,
                writes: 3,
            });
            let answer: Result<_, ()> = records.get_or_read(generation, || Ok(Vec::new()));
            answer.expect("reads")
        };
        let call = idle.call();
        let kept = Arc::downgrade(&read());
        idle.release_idle(Instant::now());
        assert!(kept.upgrade().is_some(), "a call runs");
        let before_the_end = Instant::now();
        drop(call);
        idle.release_idle(before_the_end);
        assert!(kept.upgrade().is_some(), "a call ended since the cutoff");
        let second = idle.call();
        drop(idle.call());
        idle.release_idle(Instant::now());
        assert!(kept.upgrade().is_some(), "one of two calls still runs");
        drop(second);
        idle.release_idle(Instant::now());
        assert!(kept.upgrade().is_none(), "the memory is free");
    }
}
