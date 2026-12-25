//! Where the sound of a call belongs: in the car, unless the driver took it back
//! to the phone.
//!
//! A phone brings the audio link up by itself for a call that starts or is
//! answered on the hands-free side. For a call answered on the phone it does not,
//! so the link is asked for here.
//!
//! A link that is lost in the middle of a call looks the same as a driver who takes
//! the sound back on the phone. It is asked for again once; when the phone takes it
//! away again right after, that was the driver.
//!
//! While CarPlay is away the car plays nothing, and with the link up the phone does
//! not either. So the sound is sent to the phone for that time.

use std::time::Duration;

use tokio::time::Instant;

/// How long a connected call may be without an audio link before it is asked for.
const ASK_AFTER: Duration = Duration::from_secs(1);
/// Pause between two requests.
const ASK_RETRY: Duration = Duration::from_secs(2);
/// Requests before the audio is left where it is.
const ASK_LIMIT: u8 = 4;
/// A link that stood this long and then ends was taken away on purpose. A shorter
/// one is the phone changing over as the call is answered.
const SETTLED: Duration = Duration::from_secs(3);
/// Taken away again this soon after it was asked back, the driver wants it there.
const TAKEN_AGAIN: Duration = Duration::from_secs(20);
/// How long the car may be without call audio before the phone gets the sound.
const NOBODY_HEARS: Duration = Duration::from_secs(3);
/// Longest the link may stay up after the audio was sent to the phone.
const LEAVE_LIMIT: Duration = Duration::from_secs(12);

/// What the call looks like right now.
#[derive(Debug, Clone, Copy)]
pub struct Seen {
    /// A call is connected or on hold.
    pub in_call: bool,
    /// The current call is connected, not on hold.
    pub active: bool,
    /// The audio link to the phone is up.
    pub link: bool,
    /// The car takes call audio, so asking for it makes sense.
    pub car_ready: bool,
    /// The car should take call audio, but there is none to be had from it now.
    pub car_away: bool,
}

/// What to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Ask the phone for the audio link.
    Ask,
    /// Asked often enough: the audio stays on the phone.
    GiveUp,
    /// The driver took the audio back on the phone.
    Taken,
    /// The audio has left the car, or the call ended: let the phone bring it again.
    Welcome,
    /// The audio was sent to the phone but the link stayed.
    Stuck,
    /// Nobody hears the call: the phone is to have its sound until the car is back.
    Park,
}

/// The audio route of the current call.
#[derive(Debug, Default)]
pub struct Route {
    on_phone: bool,
    /// Sent to the phone from the car, and the link is not down yet.
    leaving: Option<Instant>,
    up_since: Option<Instant>,
    down_since: Option<Instant>,
    /// The link that ended had settled.
    dropped: bool,
    /// We closed the audio ourselves, so a link that ends is nobody's choice.
    closed_here: bool,
    asks: u8,
    next_ask: Option<Instant>,
    /// A link that was lost has been asked for, and when it came.
    asked_back: bool,
    came_back: Option<Instant>,
    /// Since when the car plays nothing although the link is up.
    unheard: Option<Instant>,
    /// The phone has the sound because the car was away.
    parked: bool,
    car_was_ready: bool,
}

impl Route {
    /// `true` while the audio is on the phone because someone chose that.
    pub fn on_phone(&self) -> bool {
        self.on_phone
    }

    /// The driver wants the audio in the car. The caller sends the first request.
    pub fn choose_car(&mut self, now: Instant) {
        *self = Self {
            up_since: self.up_since,
            car_was_ready: self.car_was_ready,
            asks: 1,
            next_ask: Some(now + ASK_RETRY),
            ..Self::default()
        };
    }

    /// The driver wants the audio on the phone.
    pub fn choose_phone(&mut self, now: Instant) {
        self.on_phone = true;
        self.parked = false;
        self.leaving = Some(now);
    }

    /// The car closed the call audio; it is not asked for again before `until`.
    pub fn closed_by_car(&mut self, until: Instant) {
        self.closed_here = true;
        self.next_ask = Some(until);
    }

    /// The car plays the call audio.
    pub fn playing(&mut self) {
        self.closed_here = false;
    }

    /// Takes in the present state; called regularly.
    pub fn step(&mut self, now: Instant, seen: Seen) -> Option<Step> {
        if !seen.in_call {
            let left = self.leaving.is_some() || self.parked;
            *self = Self::default();
            return left.then_some(Step::Welcome);
        }
        if seen.car_ready && !self.car_was_ready {
            // The car is back: whatever was tried before it went counts no more.
            self.asks = 0;
            self.next_ask = None;
        }
        self.car_was_ready = seen.car_ready;
        if seen.link {
            return self.link_is_up(now, seen);
        }
        self.unheard = None;
        if self.parked {
            self.up_since = None;
            self.dropped = false;
            if !seen.car_ready || !seen.active {
                return None;
            }
            // The request lets the phone bring its sound again, too.
            self.parked = false;
            self.asks = 1;
            self.next_ask = Some(now + ASK_RETRY);
            return Some(Step::Ask);
        }

        let settled = self
            .up_since
            .take()
            .is_some_and(|since| now.duration_since(since) >= SETTLED);
        if self.leaving.take().is_some() {
            return Some(Step::Welcome);
        }
        if !seen.active {
            // A phone may drop the link while a call is on hold.
            self.down_since = None;
            self.dropped = false;
            self.asks = 0;
            return None;
        }
        self.dropped |= settled && !self.closed_here;
        let since = *self.down_since.get_or_insert(now);
        if self.on_phone || now.duration_since(since) < ASK_AFTER {
            return None;
        }
        if std::mem::take(&mut self.dropped) {
            let again = |at: Instant| now.duration_since(at) < TAKEN_AGAIN + ASK_AFTER;
            if self.came_back.take().is_some_and(again) {
                self.on_phone = true;
                return Some(Step::Taken);
            }
            self.asked_back = true;
            self.asks = 0;
        }
        if !seen.car_ready || self.next_ask.is_some_and(|at| now < at) || self.asks > ASK_LIMIT {
            return None;
        }
        self.asks += 1;
        if self.asks > ASK_LIMIT {
            return Some(Step::GiveUp);
        }
        self.next_ask = Some(now + ASK_RETRY);
        Some(Step::Ask)
    }

    fn link_is_up(&mut self, now: Instant, seen: Seen) -> Option<Step> {
        let active = seen.active;
        self.down_since = None;
        self.dropped = false;
        if std::mem::take(&mut self.asked_back) {
            self.came_back = Some(now);
        }
        if self.parked {
            // The phone brought it back, or has not let go yet.
            if !seen.car_ready {
                return None;
            }
            self.parked = false;
            return Some(Step::Welcome);
        }
        if seen.car_away && active && self.leaving.is_none() {
            let since = *self.unheard.get_or_insert(now);
            if now.duration_since(since) >= NOBODY_HEARS {
                self.unheard = None;
                self.parked = true;
                return Some(Step::Park);
            }
        } else {
            self.unheard = None;
        }
        if let Some(since) = self.leaving {
            if now.duration_since(since) < LEAVE_LIMIT {
                return None;
            }
            self.leaving = None;
            self.on_phone = false;
            return Some(Step::Stuck);
        }
        // The phone brought it back.
        self.on_phone = false;
        if !active {
            self.up_since = None;
        } else if now.duration_since(*self.up_since.get_or_insert(now)) >= SETTLED {
            self.asks = 0;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Steps every quarter second for `ms` and returns what came up.
    fn run(route: &mut Route, now: &mut Instant, ms: u64, seen: Seen) -> Vec<Step> {
        let mut steps = Vec::new();
        for _ in 0..ms / 250 {
            *now += Duration::from_millis(250);
            steps.extend(route.step(*now, seen));
        }
        steps
    }

    const DOWN: Seen = Seen {
        in_call: true,
        active: true,
        link: false,
        car_ready: true,
        car_away: false,
    };
    const NO_CAR: Seen = Seen {
        car_ready: false,
        car_away: true,
        ..DOWN
    };
    const UP: Seen = Seen { link: true, ..DOWN };
    const HELD: Seen = Seen {
        active: false,
        ..DOWN
    };
    const ENDED: Seen = Seen {
        in_call: false,
        ..HELD
    };

    #[test]
    fn a_call_without_a_link_is_asked_for_a_few_times() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        assert_eq!(run(&mut r, &mut now, 1000, DOWN), []);
        assert_eq!(run(&mut r, &mut now, 500, DOWN), [Step::Ask]);
        let rest = run(&mut r, &mut now, 60_000, DOWN);
        assert_eq!(rest, [Step::Ask, Step::Ask, Step::Ask, Step::GiveUp]);
        // The next call starts afresh.
        assert_eq!(run(&mut r, &mut now, 250, ENDED), []);
        assert_eq!(run(&mut r, &mut now, 1500, DOWN), [Step::Ask]);
    }

    #[test]
    fn nothing_is_asked_while_the_link_is_up_or_the_car_takes_no_audio() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        assert_eq!(run(&mut r, &mut now, 10_000, UP), []);
        let mut r = Route::default();
        let no_car = Seen {
            car_ready: false,
            ..DOWN
        };
        assert_eq!(run(&mut r, &mut now, 10_000, no_car), []);
        assert_eq!(run(&mut r, &mut now, 250, DOWN), [Step::Ask]);
    }

    #[test]
    fn a_link_that_is_lost_is_asked_for_again() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        for _ in 0..3 {
            run(&mut r, &mut now, 60_000, UP);
            assert_eq!(run(&mut r, &mut now, 1500, DOWN), [Step::Ask]);
            assert!(!r.on_phone());
        }
        // The phone does not bring it: not for ever.
        let rest = run(&mut r, &mut now, 60_000, DOWN);
        assert_eq!(rest, [Step::Ask, Step::Ask, Step::Ask, Step::GiveUp]);
    }

    #[test]
    fn without_the_car_the_phone_gets_the_sound_until_it_is_back() {
        let up = Seen {
            link: true,
            ..NO_CAR
        };
        let (mut r, mut now) = (Route::default(), Instant::now());
        run(&mut r, &mut now, 30_000, UP);
        assert_eq!(run(&mut r, &mut now, 2_000, up), [], "a short loss");
        run(&mut r, &mut now, 1_000, UP);
        assert_eq!(run(&mut r, &mut now, 6_000, up), [Step::Park]);
        assert_eq!(run(&mut r, &mut now, 90_000, NO_CAR), []);
        assert_eq!(run(&mut r, &mut now, 250, DOWN), [Step::Ask]);
        run(&mut r, &mut now, 30_000, UP);
        assert!(!r.on_phone());

        // The car is back before the phone let go.
        assert_eq!(run(&mut r, &mut now, 4_000, up), [Step::Park]);
        assert_eq!(run(&mut r, &mut now, 1_000, UP), [Step::Welcome]);
        // The call ends meanwhile: the phone must not stay locked out.
        assert_eq!(run(&mut r, &mut now, 4_000, up), [Step::Park]);
        assert_eq!(run(&mut r, &mut now, 500, ENDED), [Step::Welcome]);
    }

    #[test]
    fn requests_that_were_used_up_come_back_with_the_car() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        run(&mut r, &mut now, 60_000, DOWN);
        assert_eq!(run(&mut r, &mut now, 10_000, NO_CAR), []);
        assert_eq!(run(&mut r, &mut now, 250, DOWN), [Step::Ask]);
    }

    #[test]
    fn audio_taken_back_on_the_phone_stays_there() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        // Once it may be a mishap; the second time right after is a wish.
        let take = |r: &mut Route, now: &mut Instant| {
            run(r, now, 25_000, UP);
            assert_eq!(run(r, now, 1500, DOWN), [Step::Ask]);
            run(r, now, 5000, UP);
            assert_eq!(run(r, now, 30_000, DOWN), [Step::Taken]);
            assert!(r.on_phone());
        };
        take(&mut r, &mut now);
        // Until the phone brings it back, or the button does.
        run(&mut r, &mut now, 250, UP);
        assert!(!r.on_phone());
        take(&mut r, &mut now);
        r.choose_car(now);
        assert!(!r.on_phone());
        assert_eq!(run(&mut r, &mut now, 2500, DOWN), [Step::Ask]);
    }

    #[test]
    fn a_link_that_ends_as_the_call_is_answered_on_the_phone_is_asked_for() {
        // The phone rings through the link and drops it when answered there.
        let (mut r, mut now) = (Route::default(), Instant::now());
        let ringing = Seen {
            in_call: false,
            active: false,
            ..UP
        };
        run(&mut r, &mut now, 10_000, ringing);
        run(&mut r, &mut now, 1000, UP);
        assert_eq!(run(&mut r, &mut now, 1500, DOWN), [Step::Ask]);
    }

    #[test]
    fn a_link_that_ends_on_hold_or_through_the_car_is_not_a_choice() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        run(&mut r, &mut now, 5000, UP);
        // The link goes just before the call is reported as held.
        run(&mut r, &mut now, 500, DOWN);
        assert_eq!(run(&mut r, &mut now, 9000, HELD), []);
        assert_eq!(run(&mut r, &mut now, 1500, DOWN), [Step::Ask]);

        let mut r = Route::default();
        run(&mut r, &mut now, 5000, UP);
        r.closed_by_car(now + Duration::from_secs(10));
        assert_eq!(run(&mut r, &mut now, 9500, DOWN), []);
        assert_eq!(run(&mut r, &mut now, 1000, DOWN), [Step::Ask]);
    }

    #[test]
    fn audio_sent_to_the_phone_leaves_or_is_reported() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        run(&mut r, &mut now, 5000, UP);
        r.choose_phone(now);
        assert_eq!(run(&mut r, &mut now, 5000, UP), []);
        assert_eq!(run(&mut r, &mut now, 20_000, DOWN), [Step::Welcome]);
        assert!(r.on_phone());

        let mut r = Route::default();
        r.choose_phone(now);
        assert_eq!(run(&mut r, &mut now, 12_250, UP), [Step::Stuck]);
        assert!(!r.on_phone());

        // A call that ends meanwhile must not leave the phone locked out.
        r.choose_phone(now);
        assert_eq!(run(&mut r, &mut now, 500, ENDED), [Step::Welcome]);
    }
}
