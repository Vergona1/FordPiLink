//! How loud a failure is that is tried again.
//!
//! While the Pi starts, everything waits for something: the sound for PipeWire,
//! Spotify for the network. That is no fault, and a log full of such warnings hides
//! the real ones. Only what lasts is a warning.

use std::time::Duration;

use tokio::time::Instant;

/// How to log a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Say {
    /// It may well come right by itself.
    Info,
    /// It lasts, or it is another one than before.
    Warn,
    /// It was said already.
    Quiet,
}

/// Follows one thing that is tried until it works.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    lasts: Duration,
    since: Option<Instant>,
    warned: bool,
}

impl Patience {
    /// Failures become a warning when they go on for this long.
    pub const fn new(lasts: Duration) -> Self {
        Self {
            lasts,
            since: None,
            warned: false,
        }
    }

    /// Another try failed. `news` when it is for another reason than the one before.
    pub fn failed(&mut self, news: bool) -> Say {
        let first = self.since.is_none();
        let since = *self.since.get_or_insert_with(Instant::now);
        let lasts = since.elapsed() >= self.lasts;
        if lasts && (news || !self.warned) {
            self.warned = true;
            Say::Warn
        } else if first || (news && !lasts) {
            Say::Info
        } else {
            Say::Quiet
        }
    }

    /// It works.
    pub fn over(&mut self) {
        (self.since, self.warned) = (None, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_what_lasts_is_a_warning() {
        let mut patience = Patience::new(Duration::from_secs(30));
        assert_eq!(patience.failed(false), Say::Info);
        tokio::time::advance(Duration::from_secs(29)).await;
        assert_eq!(patience.failed(false), Say::Quiet);
        assert_eq!(patience.failed(true), Say::Info);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(patience.failed(false), Say::Warn);
        assert_eq!(patience.failed(false), Say::Quiet, "once");
        assert_eq!(patience.failed(true), Say::Warn);
        // Later in the drive the same patience.
        patience.over();
        assert_eq!(patience.failed(false), Say::Info);
    }
}
