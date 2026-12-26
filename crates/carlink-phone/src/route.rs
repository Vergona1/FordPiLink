//! Where the sound of a call belongs: in the car, unless the driver took it back
//! to the phone.
//!
//! A phone brings the audio link up by itself for a call that starts or is
//! answered on the hands-free side. For a call answered on the phone it does not,
//! so the link is asked for here.
//!
//! A link that ends in the middle of a call was ended by somebody: the driver chose
//! another place for the sound on the phone, or another car kit took it. It stays
//! there. Only after a sign of a fault it is asked for again: Bluetooth was lost, the
//! link reported an error, or the car closed its stream first.
//!
//! Nothing is asked for while the phone has not opened call audio once on this link, nor
//! while another car kit has the call ([`OtherKit`]).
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
/// How long the car may be without call audio before the phone gets the sound.
pub(crate) const NOBODY_HEARS: Duration = Duration::from_secs(3);
/// Longest the link may stay up after the audio was sent to the phone.
const LEAVE_LIMIT: Duration = Duration::from_secs(12);
/// The car may take the sound for a call this long before the call is known here: for its
/// ringtone, when both get the call at once. A guess; it has not been measured.
const TAKEN_EARLY: Duration = Duration::from_secs(3);
/// A connected call that another kit had for this long and then let go was moved by
/// somebody. A shorter one is the end of its ringtone as the call is answered.
const KIT_SETTLED: Duration = Duration::from_secs(3);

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
    /// The phone may be asked for the audio. While it may not, nothing counts as asked.
    pub may_ask: bool,
}

/// What to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Ask the phone for the audio link.
    Ask,
    /// Asked often enough: the audio stays on the phone.
    GiveUp,
    /// Somebody took the audio away on the phone.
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
    /// The link was ended on the other side, and that was no fault.
    taken: bool,
    /// The link is lost, or about to be, because something broke.
    broken: bool,
    /// We closed the audio ourselves, so a link that ends is nobody's choice.
    closed_here: bool,
    asks: u8,
    next_ask: Option<Instant>,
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

    /// The phone has the sound, and nothing is tried now to change that.
    pub fn phone_has_it(&self) -> bool {
        self.on_phone || self.parked || self.asks > ASK_LIMIT
    }

    /// The sound is on its way to the car or to the phone.
    pub fn is_moving(&self) -> bool {
        let asks = self.car_was_ready && (1..=ASK_LIMIT).contains(&self.asks);
        self.parked || self.leaving.is_some() || asks
    }

    /// The link is lost because something broke, not because somebody chose that.
    pub fn broke(&mut self) {
        self.broken = true;
    }

    /// A request got no answer: the telephony service may have died of it. The phone keeps
    /// the audio of this call, unless it brings it or the driver asks.
    pub fn stop_asking(&mut self) {
        self.asks = ASK_LIMIT + 1;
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

    /// Somebody moved the call away from another kit, and not to here.
    pub fn moved_elsewhere(&mut self) {
        self.on_phone = true;
        self.parked = false;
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
            self.taken = false;
            if !seen.car_ready || !seen.active {
                return None;
            }
            // The request lets the phone bring its sound again, too.
            self.parked = false;
            if !seen.may_ask {
                return Some(Step::Welcome);
            }
            self.asks = 1;
            self.next_ask = Some(now + ASK_RETRY);
            return Some(Step::Ask);
        }

        // One that was asked for and ends at once was not wanted either.
        let stood = self
            .up_since
            .take()
            .is_some_and(|since| now.duration_since(since) >= SETTLED || self.asks > 0);
        if self.leaving.take().is_some() {
            return Some(Step::Welcome);
        }
        if !seen.active {
            // A phone may drop the link while a call is on hold.
            self.down_since = None;
            self.taken = false;
            self.asks = 0;
            return None;
        }
        if stood {
            self.taken = !self.closed_here && !self.broken;
            if !self.taken {
                self.asks = 0;
            }
        }
        let since = *self.down_since.get_or_insert(now);
        if self.on_phone || now.duration_since(since) < ASK_AFTER {
            return None;
        }
        if std::mem::take(&mut self.taken) {
            self.on_phone = true;
            return Some(Step::Taken);
        }
        if !seen.may_ask {
            return None;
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
        self.taken = false;
        self.broken = false;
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

/// Whether another car kit has the call: the truck's own Bluetooth, when the phone is
/// connected to both.
///
/// Seen by the car taking the main sound *during* a call while no call stream of ours is
/// open, or a moment before the call is known here. A car that already played the radio
/// takes nothing, so it does not count; nor is it noticed when that radio gives way to the
/// call.
#[derive(Debug, Default)]
pub struct OtherKit {
    /// Who had the sound at the last look. `None` without a CarPlay session.
    car_had_sound: Option<bool>,
    /// When the car took the sound that it has now.
    took_at: Option<Instant>,
    /// There was a call at the last look.
    was_in_call: bool,
    has_call: bool,
    /// Since when it has a call that is connected.
    talks_since: Option<Instant>,
}

/// What a look at the car's sound showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KitNews {
    /// Another kit has the call now.
    Has,
    /// It has let the call go while that went on: somebody moved it.
    LetGo,
    /// It has no call any more, and that says nothing.
    Over,
}

/// What [`OtherKit::see`] looks at.
#[derive(Debug, Clone, Copy)]
pub struct KitSeen {
    /// There is a call in any phase.
    pub in_call: bool,
    /// The current call is connected, not on hold.
    pub active: bool,
    /// Who has the car's main sound. `None` without a CarPlay session.
    pub car_has_sound: Option<bool>,
    /// A call stream of ours is open.
    pub ours: bool,
}

impl OtherKit {
    /// Takes in the present state; called regularly, also without a call.
    pub fn see(&mut self, now: Instant, seen: KitSeen) -> Option<KitNews> {
        let before = std::mem::replace(&mut self.car_had_sound, seen.car_has_sound);
        let new_call = !std::mem::replace(&mut self.was_in_call, seen.in_call) && seen.in_call;
        let took = before == Some(false) && seen.car_has_sound == Some(true);
        if seen.ours || seen.car_has_sound != Some(true) {
            self.took_at = None;
        } else if took {
            self.took_at = Some(now);
        }
        let had_call = self.has_call;
        if !seen.in_call || self.took_at.is_none() {
            self.has_call = false;
        } else if took {
            self.has_call = true;
        } else if new_call {
            let lately = |at: Instant| now.duration_since(at) <= TAKEN_EARLY;
            self.has_call = self.took_at.is_some_and(lately);
        }

        let talked = self.talks_since.take();
        if self.has_call {
            self.talks_since = seen.active.then(|| talked.unwrap_or(now));
            return (!had_call).then_some(KitNews::Has);
        }
        let settled = talked.is_some_and(|at| now.duration_since(at) >= KIT_SETTLED);
        let let_go = settled && seen.active && !seen.ours && seen.car_has_sound == Some(false);
        had_call.then_some(if let_go {
            KitNews::LetGo
        } else {
            KitNews::Over
        })
    }

    /// A stream of ours was open until now, so the car took its sound from that.
    pub fn ours_ended(&mut self, car_has_sound: Option<bool>) {
        self.car_had_sound = car_has_sound;
    }

    /// The driver wants the call here all the same.
    pub fn overrule(&mut self) {
        self.has_call = false;
        self.took_at = None;
        self.talks_since = None;
    }

    /// Another kit has the call.
    pub fn has_call(&self) -> bool {
        self.has_call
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
        may_ask: true,
    };
    const NOT_YET: Seen = Seen {
        may_ask: false,
        ..DOWN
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
    fn a_phone_that_may_not_be_asked_yet_is_asked_later_as_if_it_were_new() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        assert_eq!(run(&mut r, &mut now, 30_000, NOT_YET), []);
        assert!(!r.is_moving() && !r.phone_has_it());
        let rest = run(&mut r, &mut now, 60_000, DOWN);
        let all = [Step::Ask, Step::Ask, Step::Ask, Step::Ask, Step::GiveUp];
        assert_eq!(rest, all);

        // Parked, and the link to the phone is a new one: the phone may bring its sound.
        let mut r = Route::default();
        let up = Seen {
            link: true,
            ..NO_CAR
        };
        assert_eq!(run(&mut r, &mut now, 4_000, up), [Step::Park]);
        run(&mut r, &mut now, 1_000, NO_CAR);
        assert_eq!(run(&mut r, &mut now, 30_000, NOT_YET), [Step::Welcome]);
    }

    #[test]
    fn a_request_without_an_answer_is_not_repeated_in_this_call() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        assert_eq!(run(&mut r, &mut now, 1500, DOWN), [Step::Ask]);
        r.stop_asking();
        assert_eq!(run(&mut r, &mut now, 60_000, DOWN), []);
        assert!(r.phone_has_it() && !r.is_moving());
        run(&mut r, &mut now, 250, ENDED);
        assert_eq!(run(&mut r, &mut now, 1500, DOWN), [Step::Ask]);
    }

    const CARS: Option<bool> = Some(true);
    const NOT_CARS: Option<bool> = Some(false);
    /// A connected call that the car plays, with nothing of ours open.
    const TALKS: KitSeen = KitSeen {
        in_call: true,
        active: true,
        car_has_sound: CARS,
        ours: false,
    };

    /// Looks every quarter second for `ms` and returns what came up.
    fn look(kit: &mut OtherKit, now: &mut Instant, ms: u64, seen: KitSeen) -> Vec<KitNews> {
        let mut news = Vec::new();
        for _ in 0..ms / 250 {
            *now += Duration::from_millis(250);
            news.extend(kit.see(*now, seen));
        }
        news
    }

    fn call(car_has_sound: Option<bool>) -> KitSeen {
        KitSeen {
            car_has_sound,
            ..TALKS
        }
    }

    fn no_call(car_has_sound: Option<bool>) -> KitSeen {
        KitSeen {
            in_call: false,
            active: false,
            car_has_sound,
            ours: false,
        }
    }

    #[test]
    fn another_kit_has_the_call_when_the_car_takes_the_sound_during_it() {
        let (mut kit, mut now) = (OtherKit::default(), Instant::now());
        // Radio long before the call.
        look(&mut kit, &mut now, 250, no_call(NOT_CARS));
        look(&mut kit, &mut now, 10_000, no_call(CARS));
        assert_eq!(look(&mut kit, &mut now, 5_000, call(CARS)), []);
        assert!(!kit.has_call());
        // It is switched off and on: only the second is a take.
        assert_eq!(look(&mut kit, &mut now, 500, call(NOT_CARS)), []);
        let news = look(&mut kit, &mut now, 1_000, call(CARS));
        assert_eq!(news, [KitNews::Has], "told once");
        assert!(kit.has_call());
        let news = look(&mut kit, &mut now, 1_000, call(NOT_CARS));
        assert_eq!(news, [KitNews::Over], "back");
        // The driver asks for the call here, and that holds.
        look(&mut kit, &mut now, 250, call(CARS));
        kit.overrule();
        assert_eq!(look(&mut kit, &mut now, 5_000, call(CARS)), []);
        assert!(!kit.has_call());
        // The end of the call ends it.
        look(&mut kit, &mut now, 250, call(NOT_CARS));
        look(&mut kit, &mut now, 10_000, call(CARS));
        let news = look(&mut kit, &mut now, 1_000, no_call(CARS));
        assert_eq!(news, [KitNews::Over]);
        assert!(!kit.has_call());
    }

    #[test]
    fn the_car_may_take_the_sound_a_moment_before_the_call_is_known_here() {
        for (early, has) in [(250, true), (500, true), (1_000, true), (4_000, false)] {
            let (mut kit, mut now) = (OtherKit::default(), Instant::now());
            look(&mut kit, &mut now, 1_000, no_call(NOT_CARS));
            assert_eq!(look(&mut kit, &mut now, early, no_call(CARS)), []);
            let news = look(&mut kit, &mut now, 10_000, call(CARS));
            assert_eq!(kit.has_call(), has, "{early} ms before");
            assert_eq!(news.len(), usize::from(has));
        }
        // It gave the sound back before the call came.
        let (mut kit, mut now) = (OtherKit::default(), Instant::now());
        look(&mut kit, &mut now, 250, no_call(NOT_CARS));
        look(&mut kit, &mut now, 250, no_call(CARS));
        look(&mut kit, &mut now, 250, no_call(NOT_CARS));
        assert_eq!(look(&mut kit, &mut now, 250, call(NOT_CARS)), []);
        assert!(!kit.has_call());
    }

    #[test]
    fn a_call_another_kit_lets_go_was_moved_by_somebody() {
        let (mut kit, mut now) = (OtherKit::default(), Instant::now());
        look(&mut kit, &mut now, 250, call(NOT_CARS));
        look(&mut kit, &mut now, 20_000, call(CARS));
        let news = look(&mut kit, &mut now, 1_000, call(NOT_CARS));
        assert_eq!(news, [KitNews::LetGo]);
        // Not when it only rang there, is held, came here, or CarPlay went.
        let rings = KitSeen {
            active: false,
            ..TALKS
        };
        let held = KitSeen {
            car_has_sound: NOT_CARS,
            ..rings
        };
        let here = KitSeen {
            car_has_sound: NOT_CARS,
            ours: true,
            ..TALKS
        };
        for (before, after) in [
            (rings, call(NOT_CARS)),
            (TALKS, held),
            (TALKS, here),
            (TALKS, call(None)),
        ] {
            let mut kit = OtherKit::default();
            look(&mut kit, &mut now, 250, call(NOT_CARS));
            look(&mut kit, &mut now, 20_000, before);
            assert!(kit.has_call());
            let news = look(&mut kit, &mut now, 1_000, after);
            assert_eq!(news, [KitNews::Over], "{after:?}");
        }

        let mut r = Route::default();
        assert_eq!(run(&mut r, &mut now, 20_000, NOT_YET), []);
        r.moved_elsewhere();
        assert_eq!(run(&mut r, &mut now, 60_000, DOWN), []);
        assert!(r.on_phone() && !r.is_moving());
        // Until the phone brings it here.
        run(&mut r, &mut now, 250, UP);
        assert!(!r.on_phone());
    }

    #[test]
    fn our_own_stream_or_a_new_session_is_no_other_kit() {
        let (mut kit, mut now) = (OtherKit::default(), Instant::now());
        let ours = |car| KitSeen {
            ours: true,
            ..call(car)
        };
        look(&mut kit, &mut now, 250, ours(NOT_CARS));
        look(&mut kit, &mut now, 250, ours(CARS));
        assert_eq!(look(&mut kit, &mut now, 1_000, call(CARS)), []);
        // The car takes the sound from our stream, which ends before the next look.
        look(&mut kit, &mut now, 250, ours(NOT_CARS));
        kit.ours_ended(CARS);
        assert_eq!(look(&mut kit, &mut now, 1_000, call(CARS)), []);
        // CarPlay comes back while the radio plays.
        look(&mut kit, &mut now, 250, call(NOT_CARS));
        look(&mut kit, &mut now, 250, call(None));
        assert_eq!(look(&mut kit, &mut now, 1_000, call(CARS)), []);
        assert!(!kit.has_call());
    }

    #[test]
    fn a_link_that_breaks_is_asked_for_again() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        for _ in 0..3 {
            run(&mut r, &mut now, 60_000, UP);
            r.broke();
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
        // One tap is enough, and nothing pulls the sound back.
        let take = |r: &mut Route, now: &mut Instant| {
            run(r, now, 25_000, UP);
            assert_eq!(run(r, now, 60_000, DOWN), [Step::Taken]);
            assert!(r.on_phone() && r.phone_has_it() && !r.is_moving());
        };
        take(&mut r, &mut now);
        // Until the phone brings it back, or the button does.
        run(&mut r, &mut now, 250, UP);
        assert!(!r.on_phone());
        take(&mut r, &mut now);
        r.choose_car(now);
        assert!(!r.on_phone());
        assert_eq!(run(&mut r, &mut now, 2500, DOWN), [Step::Ask]);
        // Also right after it came: two car kits must not pull at one call.
        run(&mut r, &mut now, 1000, UP);
        assert_eq!(run(&mut r, &mut now, 30_000, DOWN), [Step::Taken]);
    }

    #[test]
    fn sound_on_its_way_is_told_from_sound_that_stays_away() {
        let (mut r, mut now) = (Route::default(), Instant::now());
        run(&mut r, &mut now, 1500, DOWN);
        assert!(r.is_moving() && !r.phone_has_it());
        run(&mut r, &mut now, 30_000, DOWN);
        assert!(!r.is_moving() && r.phone_has_it(), "asked often enough");
        run(&mut r, &mut now, 5_000, UP);
        assert!(!r.is_moving() && !r.phone_has_it());
        let up = Seen {
            link: true,
            ..NO_CAR
        };
        run(&mut r, &mut now, 4_000, up);
        assert!(r.is_moving() && r.phone_has_it(), "parked");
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
