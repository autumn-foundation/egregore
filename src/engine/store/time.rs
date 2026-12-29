//! Valid time.

use aletheiadb::{Timestamp, time};

/// A moment at which something was true, in microseconds since 1970 (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValidTime(i64);

impl ValidTime {
    /// The moment `micros` microseconds after 1970-01-01 UTC.
    #[must_use]
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// The moment `seconds` seconds after 1970-01-01 UTC, as Git stores it.
    #[must_use]
    pub const fn from_seconds(seconds: i64) -> Self {
        Self(seconds.saturating_mul(1_000_000))
    }

    /// The clock.
    #[must_use]
    pub fn now() -> Self {
        Self(time::now().wallclock())
    }

    /// Microseconds since 1970-01-01 UTC.
    #[must_use]
    pub const fn micros(self) -> i64 {
        self.0
    }

    pub(in crate::engine::store) fn stamp(self) -> Timestamp {
        Timestamp::from(self.0)
    }
}
