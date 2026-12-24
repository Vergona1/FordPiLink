//! Log-once helpers for the D-Bus clients, platform neutral.
//!
//! The Linux adapters retry every few seconds for as long as the daemon runs.
//! These two types decide when a repeated condition is news, so a service that
//! stays away does not fill the log.

use std::collections::BTreeSet;

/// Most distinct values a [`SeenOnce`] remembers.
pub const MAX_SEEN: usize = 16;

/// The reason a service is currently unreachable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outage {
    last: Option<String>,
}

impl Outage {
    /// Records a failed attempt. `true` when it is news: the first failure
    /// since [`Outage::clear`], or a reason that differs from the last one.
    pub fn is_news(&mut self, reason: &str) -> bool {
        if self.last.as_deref() == Some(reason) {
            return false;
        }
        self.last = Some(reason.to_owned());
        true
    }

    /// The service is reachable again: the next failure is news.
    pub fn clear(&mut self) {
        self.last = None;
    }
}

/// Distinct strings seen so far, at most [`MAX_SEEN`] of them. The strings
/// come from another process, so the set must not grow without bound.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeenOnce(BTreeSet<String>);

impl SeenOnce {
    /// `true` the first time `text` is passed. Once the set is full every new
    /// value answers `false`.
    pub fn first_time(&mut self, text: &str) -> bool {
        self.0.len() < MAX_SEEN && self.0.insert(text.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outage_is_news_once_per_reason() {
        let mut outage = Outage::default();
        assert!(outage.is_news("no such adapter"));
        assert!(!outage.is_news("no such adapter"));
        assert!(outage.is_news("rfkilled"));
        assert!(!outage.is_news("rfkilled"));
        outage.clear();
        assert!(outage.is_news("rfkilled"), "a later outage is news again");
    }

    #[test]
    fn seen_values_are_reported_once_and_capped() {
        let mut seen = SeenOnce::default();
        assert!(seen.first_time("parked"));
        assert!(!seen.first_time("parked"));
        for i in 0..100 {
            seen.first_time(&format!("state-{i}"));
        }
        assert_eq!(seen.0.len(), MAX_SEEN);
        assert!(!seen.first_time("one more"));
    }
}
