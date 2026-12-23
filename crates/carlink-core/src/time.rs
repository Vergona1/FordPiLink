//! Timestamps.
//!
//! The Pi has no battery-backed clock and boots before Wi-Fi is up, so wall
//! time can jump. A [`Stamp`] therefore carries both a process-monotonic
//! millisecond counter (used for every age computation) and the wall clock
//! (for display and persistence only).

use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since the first call in this process. Never goes backwards.
pub fn mono_ms() -> u64 {
    let start = *PROCESS_START.get_or_init(Instant::now);
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Wall-clock milliseconds since the Unix epoch (0 if the clock is before 1970).
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// A point in time: monotonic (valid inside one process) plus wall clock.
///
/// `mono_ms` must only be compared with stamps taken in the same process; the
/// shell process uses `unix_ms` or the ages the daemon computes for it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Stamp {
    /// Milliseconds since process start.
    pub mono_ms: u64,
    /// Milliseconds since the Unix epoch.
    pub unix_ms: u64,
}

impl Stamp {
    /// The current time.
    pub fn now() -> Self {
        Self {
            mono_ms: mono_ms(),
            unix_ms: unix_ms(),
        }
    }

    /// A stamp built from explicit values (tests, replay).
    pub const fn new(mono_ms: u64, unix_ms: u64) -> Self {
        Self { mono_ms, unix_ms }
    }

    /// Age of `self` as seen at `now`, in milliseconds (0 if `now` is earlier).
    pub const fn age_ms(&self, now: Stamp) -> u64 {
        now.mono_ms.saturating_sub(self.mono_ms)
    }

    /// Age of `self` as seen at `now`.
    pub const fn age(&self, now: Stamp) -> Duration {
        Duration::from_millis(self.age_ms(now))
    }

    /// `true` when the stamp is older than `max_age_ms` at `now`.
    pub const fn is_stale(&self, now: Stamp, max_age_ms: u64) -> bool {
        self.age_ms(now) > max_age_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_is_monotonic() {
        let a = mono_ms();
        let b = mono_ms();
        assert!(b >= a);
    }

    #[test]
    fn age_saturates() {
        let old = Stamp::new(100, 0);
        let new = Stamp::new(350, 0);
        assert_eq!(old.age_ms(new), 250);
        assert_eq!(new.age_ms(old), 0);
        assert!(old.is_stale(new, 249));
        assert!(!old.is_stale(new, 250));
    }
}
