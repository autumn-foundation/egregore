//! The connections to `eg serve` that have not brought the serve token yet.
//!
//! A connection takes an open file of the process, and the store needs open
//! files too. Anybody who reaches the port can open a connection, so those
//! that have shown no token are few and end soon:
//!
//! - At most [`MOST_NEWCOMERS`] are open at once. One more ends the oldest, so
//!   a caller with the token still gets in when the others fill the door.
//! - Each one ends [`NEWCOMER_TIME`] after it came.
//!
//! The first request with the token admits its connection. From then on
//! neither rule holds for it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::oneshot;

/// The most connections that have brought no token, all callers together. It
/// is far under the usual limit of 1,024 open files.
pub const MOST_NEWCOMERS: usize = 128;

/// How long a connection may take to bring the token.
pub const NEWCOMER_TIME: Duration = Duration::from_secs(10);

/// The newcomers of one server.
#[derive(Debug, Default)]
pub struct Door {
    waiting: Mutex<Waiting>,
}

#[derive(Debug, Default)]
struct Waiting {
    last: u64,
    /// By the order in which they came. A message on the channel ends the
    /// connection.
    ends: BTreeMap<u64, oneshot::Sender<()>>,
}

impl Door {
    /// A new connection. When there are too many, it ends the oldest.
    #[must_use]
    pub fn arrive(self: &Arc<Self>) -> (Newcomer, Stay) {
        let (end, stay) = oneshot::channel();
        let mut waiting = self.waiting();
        waiting.last += 1;
        let number = waiting.last;
        waiting.ends.insert(number, end);
        let oldest = (waiting.ends.len() > MOST_NEWCOMERS)
            .then(|| waiting.ends.pop_first())
            .flatten();
        drop(waiting);
        if let Some((_, end)) = oldest {
            // It fails only when that connection has just ended by itself.
            let _ = end.send(());
        }
        let door = Arc::clone(self);
        (Newcomer { door, number }, Stay(stay))
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The place of one connection at the door. It is free again when this drops.
#[derive(Debug)]
pub struct Newcomer {
    door: Arc<Door>,
    number: u64,
}

impl Newcomer {
    /// The connection brought the token.
    pub fn admit(&self) {
        // The drop of the sender tells `Stay`.
        self.door.waiting().ends.remove(&self.number);
    }

    /// Whether the connection has brought no token yet.
    #[must_use]
    pub fn is_waiting(&self) -> bool {
        self.door.waiting().ends.contains_key(&self.number)
    }
}

impl Drop for Newcomer {
    fn drop(&mut self) {
        self.admit();
    }
}

/// How long one connection may stay.
#[derive(Debug)]
pub struct Stay(oneshot::Receiver<()>);

impl Stay {
    /// Waits until the connection must end: never, once it is admitted.
    pub async fn over(self) {
        if let Ok(Err(_admitted)) = tokio::time::timeout(NEWCOMER_TIME, self.0).await {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the connection was told to end by now.
    fn must_go(stay: &mut Stay) -> bool {
        stay.0.try_recv().is_ok()
    }

    #[test]
    fn one_too_many_ends_the_oldest_and_gets_in() {
        let door = Arc::new(Door::default());
        let mut all: Vec<_> = (0..MOST_NEWCOMERS).map(|_| door.arrive()).collect();
        assert!(!all.iter_mut().any(|(_, stay)| must_go(stay)));
        for next in 0..3 {
            all.push(door.arrive());
            for (place, (newcomer, stay)) in all.iter_mut().enumerate().skip(next) {
                assert_eq!(must_go(stay), place == next, "connection {place}");
                assert_eq!(newcomer.is_waiting(), place != next, "connection {place}");
            }
        }
        assert_eq!(door.waiting().ends.len(), MOST_NEWCOMERS);
    }

    #[test]
    fn an_admitted_connection_takes_no_place_and_never_ends() {
        let door = Arc::new(Door::default());
        let (admitted, mut stay) = door.arrive();
        admitted.admit();
        assert!(!admitted.is_waiting());
        let others: Vec<_> = (0..2 * MOST_NEWCOMERS).map(|_| door.arrive()).collect();
        assert!(!must_go(&mut stay));
        drop(others);
        assert!(door.waiting().ends.is_empty());
    }
}
