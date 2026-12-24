//! Where the sound of a call belongs: in the car, unless the driver took it back
//! to the phone.
//!
//! A phone brings the audio link up by itself for a call that starts or is
//! answered on the hands-free side. For a call answered on the phone it does not,
//! so the link is asked for here.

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
            asks: 1,
            next_ask: Some(now + ASK_RETRY),
            ..Self::default()
        };
    }

    /// The driver wants the audio on the phone.
    pub fn choose_phone(&mut self, now: Instant) {
        self.on_phone = true;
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
            let left = self.leaving.is_some();
            *self = Self::default();
            return left.then_some(Step::Welcome);
        }
        if seen.link {
            return self.link_is_up(now, seen.active);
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
            self.on_phone = true;
            return Some(Step::Taken);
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

    fn link_is_up(&mut self, now: Instant, active: bool) -> Option<Step> {
        self.down_since = None;
        self.dropped = false;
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
    fn audio_taken_back_on_the_phone_stays_there() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        run(&mut r, &mut now, 5000, UP);
        assert_eq!(run(&mut r, &mut now, 30_000, DOWN), [Step::Taken]);
        assert!(r.on_phone());
        // Until the phone brings it back, or the button does.
        run(&mut r, &mut now, 250, UP);
        assert!(!r.on_phone());
        run(&mut r, &mut now, 5000, UP);
        assert_eq!(run(&mut r, &mut now, 5000, DOWN), [Step::Taken]);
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
