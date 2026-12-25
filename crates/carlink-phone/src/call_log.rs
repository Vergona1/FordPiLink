//! What the journal says when a call is over: how long it was, why it ended, and
//! what its sound and its link to the phone went through. No numbers, no names.
//!
//! `docs/ARCHITECTURE.md` names these words, and scripts look for them.

use std::time::Duration;

use tokio::time::Instant;

/// An end this soon after the red button was asked for here.
const ASKED_FOR: Duration = Duration::from_secs(8);

/// Why the call is over, as far as it is known here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The driver ended it in the car.
    HungUpHere,
    /// The phone said that it is over.
    PhoneSaidSo,
    /// The link to the phone was lost, and nothing was heard of the call after.
    LinkLost,
}

/// What happened during one call.
#[derive(Debug, Default)]
pub(crate) struct CallLog {
    began: Option<Instant>,
    connected: Option<Instant>,
    hung_up: Option<Instant>,
    /// The link to the phone is lost right now.
    lost: bool,
    links_lost: u32,
    audio_lost: u32,
    audio_asked: u32,
    /// The car's stream was opened, and closed by the car.
    car_opened: u32,
    car_closed: u32,
}

impl CallLog {
    /// Called with every look at the call. Returns why it ended, once.
    pub fn see(
        &mut self,
        now: Instant,
        in_call: bool,
        connected: bool,
        lost: bool,
    ) -> Option<Ended> {
        if in_call {
            self.began.get_or_insert(now);
            if connected {
                self.connected.get_or_insert(now);
            }
            self.links_lost += u32::from(lost && !self.lost);
            self.lost = lost;
            return None;
        }
        let ended = std::mem::take(self);
        let began = ended.began?;
        let asked = |at: Instant| now.saturating_duration_since(at) < ASKED_FOR;
        let why = if ended.hung_up.is_some_and(asked) {
            Ended::HungUpHere
        } else if ended.lost {
            Ended::LinkLost
        } else {
            Ended::PhoneSaidSo
        };
        let seconds = |at: Instant| now.saturating_duration_since(at).as_secs();
        tracing::info!(
            why = ?why,
            seconds = seconds(began),
            connected_seconds = ended.connected.map(seconds),
            phone_links_lost = ended.links_lost,
            audio_links_lost = ended.audio_lost,
            audio_asked = ended.audio_asked,
            car_stream_opened = ended.car_opened,
            car_stream_closed_by_car = ended.car_closed,
            "call over"
        );
        Some(why)
    }

    pub fn hung_up(&mut self, now: Instant) {
        self.hung_up = Some(now);
    }

    pub fn audio_lost(&mut self) {
        self.audio_lost += 1;
    }

    pub fn audio_asked(&mut self) {
        self.audio_asked += 1;
    }

    pub fn car_opened(&mut self) {
        self.car_opened += 1;
    }

    pub fn car_closed(&mut self) {
        self.car_closed += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_call_is_explained_once() {
        let t = Instant::now();
        let s = |s: u64| t + Duration::from_secs(s);
        let mut log = CallLog::default();
        assert_eq!(log.see(s(0), false, false, false), None, "there was none");
        log.see(s(1), true, false, false);
        log.see(s(9), true, true, false);
        assert_eq!(
            log.see(s(60), false, false, false),
            Some(Ended::PhoneSaidSo)
        );
        assert_eq!(log.see(s(61), false, false, false), None);

        log.see(s(100), true, true, false);
        log.hung_up(s(130));
        assert_eq!(
            log.see(s(131), false, false, false),
            Some(Ended::HungUpHere)
        );

        // Lost and found again is no reason; lost at the end is.
        log.see(s(200), true, true, true);
        log.see(s(203), true, true, false);
        assert_eq!(log.links_lost, 1);
        assert_eq!(
            log.see(s(300), false, false, false),
            Some(Ended::PhoneSaidSo)
        );
        log.see(s(400), true, true, true);
        assert_eq!(log.see(s(460), false, false, false), Some(Ended::LinkLost));
    }
}
