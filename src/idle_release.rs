//! Lets go of memory that a server keeps only to answer the next call faster.
//!
//! `eg mcp` keeps a copy of the store between calls, since agents call in
//! bursts, and `eg serve` keeps its open queries. After a burst they held memory
//! until the next write, on a host that is paid by the memory in use. A server hands
//! each cache to [`release_when_idle`], which drops what no call has used for a
//! while. The next call reads the store again.

use std::{
    sync::{Arc, Weak},
    thread,
    time::{Duration, Instant},
};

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
    use std::sync::Mutex;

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
}
