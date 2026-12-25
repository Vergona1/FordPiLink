//! What the journal says when a call is over: how long it was, why it ended, and
//! what its sound and its link to the phone went through. No numbers, no names.
//!
//! `docs/ARCHITECTURE.md` names these words, and scripts look for them.

use std::time::Duration;

use tokio::time::Instant;

/// A call that ends this soon after the phone was told to end it was ended here.
const ASKED_FOR: Duration = Duration::from_secs(8);

/// Why the call is over, as far as it is known here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The phone was told from here to end it.
    HungUpHere,
    /// The link to the phone was lost, and the driver took the call off the screen. It
    /// may have gone on at the phone.
    ClosedWhileLost,
    /// The link to the phone was lost, and when it was back there was no call any more.
    OverWhenLinkWasBack,
    /// The phone said that it is over.
    PhoneSaidSo,
    /// The link to the phone was lost and did not come back in time.
    LinkLost,
}

/// What happened during one call.
#[derive(Debug, Default)]
pub(crate) struct CallLog {
    began: Option<Instant>,
    connected: Option<Instant>,
    /// The calls the phone was told to end, and when.
    hung_up: Option<(Vec<String>, Instant)>,
    /// How a call that was lost with its phone was given up.
    given_up: Option<Ended>,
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
    /// Called with every look at the calls: their ids, whether one is connected, and
    /// whether they are lost with their phone. Returns why the last one ended, once.
    pub fn see(
        &mut self,
        now: Instant,
        in_call: bool,
        connected: bool,
        lost: bool,
        ids: &[String],
    ) -> Option<Ended> {
        if in_call {
            self.given_up = None;
            // The one that was ended is gone, and another goes on.
            let gone = |(ended, _): &mut (Vec<String>, Instant)| {
                !lost && !ended.iter().any(|id| ids.contains(id))
            };
            self.hung_up.take_if(gone);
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
        let asked = |(_, at): (_, Instant)| now.saturating_duration_since(at) < ASKED_FOR;
        let why = if let Some(why) = ended.given_up {
            why
        } else if ended.hung_up.is_some_and(asked) {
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

    /// The phone is told to end these calls.
    pub fn hung_up(&mut self, ids: Vec<String>, now: Instant) {
        self.hung_up = Some((ids, now));
    }

    /// The phone did not take that.
    pub fn hang_up_failed(&mut self) {
        self.hung_up = None;
    }

    /// A lost call is about to be given up, for this reason.
    pub fn give_up(&mut self, why: Ended) {
        self.given_up = Some(why);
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
        let one = ["a".to_owned()];
        let two = ["a".to_owned(), "b".to_owned()];
        let mut log = CallLog::default();
        let over = |log: &mut CallLog, at| log.see(s(at), false, false, false, &[]);
        assert_eq!(over(&mut log, 0), None, "there was none");
        log.see(s(1), true, false, false, &one);
        log.see(s(9), true, true, false, &one);
        assert_eq!(over(&mut log, 60), Some(Ended::PhoneSaidSo));
        assert_eq!(over(&mut log, 61), None);

        log.see(s(100), true, true, false, &one);
        log.hung_up(one.to_vec(), s(130));
        log.see(s(130), true, true, false, &one);
        assert_eq!(over(&mut log, 131), Some(Ended::HungUpHere));

        // End was for another call, or the phone refused it.
        log.see(s(140), true, true, false, &two);
        log.hung_up(one.to_vec(), s(150));
        log.see(s(151), true, true, false, &two[1..]);
        assert_eq!(over(&mut log, 153), Some(Ended::PhoneSaidSo));
        log.see(s(160), true, true, false, &one);
        log.hung_up(one.to_vec(), s(161));
        log.hang_up_failed();
        assert_eq!(over(&mut log, 163), Some(Ended::PhoneSaidSo));

        // Lost and found again is no reason; lost at the end is.
        log.see(s(200), true, true, true, &[]);
        log.see(s(203), true, true, false, &one);
        assert_eq!(log.links_lost, 1);
        assert_eq!(over(&mut log, 300), Some(Ended::PhoneSaidSo));
        log.see(s(400), true, true, true, &[]);
        assert_eq!(over(&mut log, 460), Some(Ended::LinkLost));
        for why in [Ended::ClosedWhileLost, Ended::OverWhenLinkWasBack] {
            log.see(s(500), true, true, true, &[]);
            log.give_up(why);
            assert_eq!(over(&mut log, 501), Some(why));
        }
    }
}
