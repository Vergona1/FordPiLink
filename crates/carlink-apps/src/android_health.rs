//! Whether Android really runs, and when it has to be started again.
//!
//! `waydroid status` says RUNNING long before Android can open an app, and goes on
//! saying so when Android has lost the screen and starts over and over. This module
//! only decides, from what [`crate::waydroid`] sees; the time is always passed in.

use std::time::{Duration, Instant};

/// How far Android is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    /// Nothing is known, or it was not started.
    #[default]
    Off,
    /// It starts.
    Booting,
    /// Apps can be opened.
    Up,
    /// It was lost and is started again, now or after a pause.
    Restarting,
    /// It did not come back. The next tap on an app tries once more.
    GaveUp,
}

/// Why Android has to start again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// The compositor was started anew. Android's window went with the old one.
    Screen,
    /// Android itself does not work.
    Android,
}

/// What Android says about itself (`carlink-intent android-state`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Look {
    /// No answer: nothing follows from it.
    Unknown,
    /// The container sleeps. An app wakes it.
    Asleep,
    /// The container does not run.
    Stopped,
    /// It runs.
    Runs(Facts),
}

/// The state of an Android that runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Facts {
    /// Android says that its start is over. It goes on saying so.
    pub booted: bool,
    /// Its opening picture is gone.
    pub picture_over: bool,
    /// The user of Android is not unlocked yet: most apps cannot be found.
    pub locked: bool,
    /// What draws, and what opens apps, is there.
    pub works: bool,
    /// How often its system was started since the container was.
    pub starts: Option<u32>,
}

impl Look {
    /// Reads the answer of the helper. One without any of the known words counts as
    /// an Android that works: nothing may be ended for a misunderstanding.
    pub fn parse(answer: &str) -> Self {
        let get = |name: &str| {
            let mut pairs = answer.lines().filter_map(|l| l.trim().split_once('='));
            pairs.find_map(|(n, value)| (n == name).then(|| value.trim()))
        };
        match get("container") {
            Some("RUNNING") => {}
            Some("FROZEN") => return Self::Asleep,
            Some("STOPPED") => return Self::Stopped,
            Some(_) => return Self::Unknown,
            None => {
                return Self::Runs(Facts {
                    booted: true,
                    picture_over: true,
                    locked: false,
                    works: true,
                    starts: None,
                });
            }
        }
        if get("boot").is_none() {
            // The shell in Android did not answer.
            return Self::Unknown;
        }
        // A name that this image does not have says nothing.
        let runs = |name| matches!(get(name), None | Some("" | "running"));
        let found = |name| get(name) == Some("found");
        Self::Runs(Facts {
            booted: get("boot") == Some("1"),
            picture_over: get("picture") == Some("over"),
            locked: get("user") == Some("locked"),
            works: runs("composer") && runs("flinger") && found("window") && found("activity"),
            starts: get("starts").and_then(|n| n.parse().ok()),
        })
    }
}

/// What changed with a look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// Nothing.
    Same,
    /// Apps can be opened now.
    Up,
    /// Android's system started anew by itself: its settings of this start are gone.
    Anew,
    /// It has to be started again, see [`Health::due`].
    Lost,
}

/// Which file the compositor's socket is.
pub type Socket = (u64, u64);

/// Pauses before the first, second, ... restart.
const PAUSES: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(90),
    Duration::from_secs(300),
];
/// Restarts of an Android that does not work, until it is left alone.
const TRIES: usize = 3;
/// After this long without trouble the count starts again.
const GOOD_AFTER: Duration = Duration::from_secs(600);
/// A start that takes longer has failed.
const BOOT_LIMIT: Duration = Duration::from_secs(180);
/// A new compositor has to stay this long.
const SOCKET_STEADY: Duration = Duration::from_secs(3);
/// Android says it is ready, but its opening picture never says it is over, or its
/// user stays locked.
const PICTURE_LIMIT: Duration = Duration::from_secs(10);
/// So many bad looks ...
const BAD_LOOKS: u32 = 3;
/// ... over so long mean that it is lost, while it was up ...
const BAD_FOR: Duration = Duration::from_secs(30);
/// ... and while it starts, when its services come one by one.
const BAD_FOR_BOOTING: Duration = Duration::from_secs(60);
/// Pause between two looks at an Android that works.
const LOOK_EVERY: Duration = Duration::from_secs(60);
/// The same when something was wrong.
const LOOK_AGAIN: Duration = Duration::from_secs(10);

/// Follows one Android.
#[derive(Debug, Default)]
pub struct Health {
    phase: Phase,
    since: Option<Instant>,
    /// Ready but for the opening picture or the user since then.
    nearly: Option<Instant>,
    /// The first of the bad looks, and how many there were.
    bad: Option<(Instant, u32)>,
    starts: Option<u32>,
    tries: usize,
    due: Option<(Cause, Instant)>,
    looked: Option<Instant>,
    /// The socket Android draws on.
    socket: Option<Socket>,
    /// Another one, and since when it is there.
    other: Option<(Socket, Instant)>,
}

impl Health {
    /// How far Android is.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    fn enter(&mut self, phase: Phase, now: Instant) {
        self.phase = phase;
        self.since = Some(now);
        (self.nearly, self.bad) = (None, None);
    }

    /// A session was started on this socket.
    pub fn started(&mut self, socket: Option<Socket>, now: Instant) {
        self.enter(Phase::Booting, now);
        (self.starts, self.due, self.other) = (None, None, None);
        (self.socket, self.looked) = (socket, None);
    }

    /// A session runs that this daemon did not start.
    pub fn found(&mut self, socket: Option<Socket>, now: Instant) {
        if self.phase == Phase::Off {
            self.started(socket, now);
        }
    }

    /// The session was ended by somebody on purpose.
    pub fn ended(&mut self) {
        if matches!(self.phase, Phase::Booting | Phase::Up) {
            *self = Self {
                tries: self.tries,
                ..Self::default()
            };
        }
    }

    /// This is the compositor that Android draws on, as far as is known.
    pub fn draws_on(&self, socket: Option<Socket>) -> bool {
        self.socket.is_none() || self.socket == socket
    }

    /// The session did not even start. The first one of all is left to the caller.
    pub fn no_start(&mut self, now: Instant) {
        if self.tries > 0 {
            self.lose(Cause::Android, now);
        } else {
            self.ended();
        }
    }

    /// Whether it is time for a look.
    pub fn wants_look(&self, now: Instant) -> bool {
        let every = match self.phase {
            Phase::Booting => Duration::ZERO,
            Phase::Up if self.bad.is_none() => LOOK_EVERY,
            Phase::Up => LOOK_AGAIN,
            _ => return false,
        };
        let ago = |t| now.saturating_duration_since(t);
        self.looked.is_none_or(|t| ago(t) >= every)
    }

    /// Something did not work: the next look comes at once.
    pub fn doubt(&mut self) {
        self.looked = None;
    }

    /// Takes in a look.
    pub fn see(&mut self, look: &Look, now: Instant) -> Seen {
        self.looked = Some(now);
        if !matches!(self.phase, Phase::Booting | Phase::Up) {
            return Seen::Same;
        }
        let ago = |t| now.saturating_duration_since(t);
        let lasted = self.since.map_or(Duration::ZERO, ago);
        let booting = self.phase == Phase::Booting;
        let good = match look {
            Look::Unknown => None,
            Look::Asleep => Some(true),
            Look::Stopped => Some(false),
            Look::Runs(facts) => {
                let before = self.starts;
                self.starts = facts.starts.or(before);
                if !booting && before.is_some() && before != self.starts {
                    self.enter(Phase::Booting, now);
                    return Seen::Anew;
                }
                match (facts.booted, facts.works) {
                    (true, works) => Some(works),
                    // It is not that far yet. Once it was, it does not go back.
                    (false, _) => (!booting).then_some(false),
                }
            }
        };
        match good {
            Some(true) => {
                self.bad = None;
                if !booting {
                    if lasted >= GOOD_AFTER {
                        self.tries = 0;
                    }
                    return Seen::Same;
                }
                let over = !matches!(look, Look::Runs(f) if !f.picture_over || f.locked);
                if over || ago(*self.nearly.get_or_insert(now)) >= PICTURE_LIMIT {
                    self.enter(Phase::Up, now);
                    return Seen::Up;
                }
            }
            Some(false) => {
                self.nearly = None;
                let (first, count) = self.bad.unwrap_or((now, 0));
                self.bad = Some((first, count + 1));
                let limit = if booting { BAD_FOR_BOOTING } else { BAD_FOR };
                if count + 1 >= BAD_LOOKS && ago(first) >= limit {
                    return self.lose(Cause::Android, now);
                }
            }
            None => {}
        }
        if booting && lasted >= BOOT_LIMIT {
            return self.lose(Cause::Android, now);
        }
        Seen::Same
    }

    /// The compositor's socket as it is now. Without one its next start is awaited.
    pub fn see_socket(&mut self, socket: Option<Socket>, now: Instant) -> Seen {
        if !matches!(self.phase, Phase::Booting | Phase::Up) {
            return Seen::Same;
        }
        let Some(socket) = socket else {
            self.other = None;
            return Seen::Same;
        };
        if socket == *self.socket.get_or_insert(socket) {
            self.other = None;
            return Seen::Same;
        }
        match self.other {
            Some((other, since)) if other == socket => {
                if now.saturating_duration_since(since) >= SOCKET_STEADY {
                    return self.lose(Cause::Screen, now);
                }
            }
            _ => self.other = Some((socket, now)),
        }
        Seen::Same
    }

    /// Android has to start again, or is left alone after too many tries.
    fn lose(&mut self, cause: Cause, now: Instant) -> Seen {
        if cause == Cause::Android && self.tries >= TRIES {
            self.enter(Phase::GaveUp, now);
            self.due = None;
        } else {
            let pause = PAUSES[self.tries.min(PAUSES.len() - 1)];
            self.enter(Phase::Restarting, now);
            self.due = Some((cause, now + pause));
        }
        Seen::Lost
    }

    /// The restart that waits, and for how long.
    pub fn due(&self, now: Instant) -> Option<(Cause, Duration)> {
        let (cause, at) = self.due?;
        Some((cause, at.saturating_duration_since(now)))
    }

    /// A restart begins. It stays due until [`Health::started`], so that one that
    /// was broken off is taken up again.
    pub fn trying(&mut self) {
        self.tries += 1;
    }

    /// The restart that was tried did not even begin.
    pub fn failed(&mut self, now: Instant) {
        if let Some((cause, _)) = self.due {
            self.lose(cause, now);
        }
    }

    /// The owner wants Android to start anew, whatever it does now.
    pub fn restart(&mut self, now: Instant) {
        self.tries = 0;
        self.enter(Phase::Restarting, now);
        self.due = Some((Cause::Android, now));
    }

    /// The driver wants an app: no more waiting, and one more try.
    pub fn hurry(&mut self, now: Instant) {
        if self.phase == Phase::GaveUp {
            self.enter(Phase::Restarting, now);
            self.due = Some((Cause::Android, now));
        } else if let Some((_, at)) = &mut self.due {
            *at = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn look(booted: bool, picture_over: bool, works: bool, starts: u32) -> Look {
        Look::Runs(Facts {
            booted,
            picture_over,
            locked: false,
            works,
            starts: Some(starts),
        })
    }

    /// An Android that is up since `now`.
    fn up(now: Instant) -> Health {
        let mut h = Health::default();
        h.started(Some((1, 1)), now);
        assert_eq!(h.see(&look(true, true, true, 1), now), Seen::Up);
        h
    }

    #[test]
    fn the_owner_can_start_android_anew_at_any_time() {
        let now = Instant::now();
        for phase in [Phase::Off, Phase::Booting, Phase::Up, Phase::GaveUp] {
            let mut h = Health {
                phase,
                tries: TRIES,
                ..Health::default()
            };
            h.restart(now);
            assert_eq!(h.phase(), Phase::Restarting);
            assert_eq!(h.due(now), Some((Cause::Android, Duration::ZERO)));
            h.trying();
            h.started(None, now);
            assert_eq!((h.phase(), h.due(now)), (Phase::Booting, None));
        }
    }

    #[test]
    fn the_answer_of_the_helper_is_read() {
        let good = "container=RUNNING\nboot=1\npicture=over\ncomposer=running\n\
                    flinger=running\nstarts=2\nwindow=found\nactivity=found\n";
        assert_eq!(Look::parse(good), look(true, true, true, 2));
        for (from, to) in [
            ("composer=running", "composer=restarting"),
            ("flinger=running", "flinger=stopped"),
            ("window=found", "window="),
        ] {
            let bad = good.replace(from, to);
            assert_eq!(Look::parse(&bad), look(true, true, false, 2));
        }
        let other_name = good.replace("composer=running", "composer=");
        assert_eq!(Look::parse(&other_name), look(true, true, true, 2));
        let starting = good.replace("boot=1", "boot=");
        assert_eq!(Look::parse(&starting), look(false, true, true, 2));
        assert_eq!(Look::parse("container=FROZEN\n"), Look::Asleep);
        assert_eq!(Look::parse("container=STOPPED\n"), Look::Stopped);
        assert_eq!(Look::parse("container=RUNNING\n"), Look::Unknown);
        assert_eq!(Look::parse("container=\n"), Look::Unknown);
        assert!(matches!(Look::parse("ok\n"), Look::Runs(f) if f.works && f.booted));
    }

    #[test]
    fn android_is_up_when_its_picture_is_over() {
        let t = Instant::now();
        let mut h = Health::default();
        assert!(!h.wants_look(t));
        h.started(None, t);
        assert!(h.wants_look(t));
        assert_eq!(h.see(&look(false, false, false, 1), t), Seen::Same);
        assert_eq!(h.see(&Look::Unknown, t + secs(1)), Seen::Same);
        assert_eq!(h.see(&look(true, false, true, 1), t + secs(20)), Seen::Same);
        // This image never says that the picture is over.
        assert_eq!(h.see(&look(true, false, true, 1), t + secs(31)), Seen::Up);
        assert_eq!(h.phase(), Phase::Up);
        assert!(!h.wants_look(t + secs(60)));
        assert!(h.wants_look(t + secs(91)));
        h.doubt();
        assert!(h.wants_look(t + secs(32)));
    }

    #[test]
    fn android_is_not_up_before_its_user_is_unlocked() {
        let t = Instant::now();
        let good = "container=RUNNING\nboot=1\npicture=over\nwindow=found\nactivity=found\n";
        let locked = Look::parse(&format!("{good}user=locked\n"));
        let mut h = Health::default();
        h.started(None, t);
        assert_eq!(h.see(&locked, t + secs(20)), Seen::Same);
        assert_eq!(h.see(&Look::parse(good), t + secs(21)), Seen::Up);
        // One that never says that it is unlocked is not waited for without end.
        h.started(None, t);
        assert_eq!(h.see(&locked, t + secs(20)), Seen::Same);
        assert_eq!(h.see(&locked, t + secs(30)), Seen::Up);
        // It is no reason to end one that is up.
        assert_eq!(h.see(&locked, t + secs(90)), Seen::Same);
        assert!(!h.wants_look(t + secs(100)));
    }

    #[test]
    fn one_bad_look_or_none_ends_nothing() {
        let t = Instant::now();
        let mut h = up(t);
        let bad = look(true, true, false, 1);
        assert_eq!(h.see(&bad, t + secs(60)), Seen::Same);
        assert!(h.wants_look(t + secs(70)));
        assert_eq!(h.see(&bad, t + secs(70)), Seen::Same);
        assert_eq!(h.see(&look(true, true, true, 1), t + secs(80)), Seen::Same);
        for n in 0..100 {
            assert_eq!(h.see(&Look::Unknown, t + secs(90 + n)), Seen::Same);
        }
        assert_eq!(h.see(&Look::Asleep, t + secs(200)), Seen::Same);
        assert_eq!(h.phase(), Phase::Up);
    }

    #[test]
    fn an_android_that_stays_broken_is_given_up_after_three_restarts() {
        let mut t = Instant::now();
        let mut h = up(t);
        let bad = look(true, true, false, 1);
        for wait in [0, 10, 30] {
            let mut seen = Seen::Same;
            while seen != Seen::Lost {
                t += secs(10);
                seen = h.see(&bad, t);
            }
            assert_eq!(h.phase(), Phase::Restarting);
            assert_eq!(h.due(t), Some((Cause::Android, secs(wait))));
            t += secs(wait);
            h.trying();
            h.started(None, t);
        }
        assert_eq!(h.see(&bad, t + secs(200)), Seen::Lost);
        assert_eq!((h.phase(), h.due(t)), (Phase::GaveUp, None));
        // A tap tries once more, and once only.
        h.hurry(t);
        assert_eq!(h.due(t), Some((Cause::Android, secs(0))));
        h.trying();
        h.failed(t);
        assert_eq!(h.phase(), Phase::GaveUp);
    }

    #[test]
    fn the_count_of_restarts_is_forgotten_after_a_good_while() {
        let t = Instant::now();
        let mut h = up(t);
        h.tries = 3;
        h.see(&look(true, true, true, 1), t + secs(599));
        assert_eq!(h.tries, 3);
        h.see(&look(true, true, true, 1), t + secs(600));
        assert_eq!(h.tries, 0);
    }

    #[test]
    fn a_start_without_an_end_is_a_failure() {
        let t = Instant::now();
        let mut h = Health::default();
        h.started(None, t);
        let starting = look(false, false, false, 1);
        assert_eq!(h.see(&starting, t + secs(179)), Seen::Same);
        assert_eq!(h.see(&Look::Unknown, t + secs(180)), Seen::Lost);
    }

    #[test]
    fn a_system_that_starts_anew_is_awaited_and_one_that_loops_is_not() {
        let t = Instant::now();
        let mut h = up(t);
        assert_eq!(h.see(&look(true, true, false, 2), t + secs(60)), Seen::Anew);
        assert_eq!(h.phase(), Phase::Booting);
        assert_eq!(h.see(&look(true, true, true, 2), t + secs(80)), Seen::Up);
        let anew = h.see(&look(true, true, false, 3), t + secs(140));
        assert_eq!(anew, Seen::Anew);
        let (mut seen, mut n) = (Seen::Same, 0);
        while seen == Seen::Same {
            n += 1;
            let again = look(true, true, false, 3 + n);
            seen = h.see(&again, t + secs(140 + u64::from(n)));
        }
        assert_eq!((seen, n), (Seen::Lost, 61));
    }

    #[test]
    fn a_new_compositor_takes_android_with_it() {
        let t = Instant::now();
        let mut h = up(t);
        for (at, socket) in [(1, Some((1, 1))), (2, None), (3, Some((1, 2)))] {
            assert_eq!(h.see_socket(socket, t + secs(at)), Seen::Same);
        }
        // Still another one: the count begins again.
        assert_eq!(h.see_socket(Some((1, 3)), t + secs(5)), Seen::Same);
        assert_eq!(h.see_socket(Some((1, 3)), t + secs(7)), Seen::Same);
        assert_eq!(h.see_socket(Some((1, 3)), t + secs(8)), Seen::Lost);
        assert_eq!(h.due(t + secs(8)), Some((Cause::Screen, secs(0))));
        // This is never given up, only slower.
        for wait in [10, 30, 90, 300, 300] {
            h.trying();
            h.failed(t);
            assert_eq!(h.due(t), Some((Cause::Screen, secs(wait))));
        }
        h.hurry(t);
        assert_eq!(h.due(t), Some((Cause::Screen, secs(0))));
    }

    #[test]
    fn a_session_that_somebody_ended_stays_ended() {
        let t = Instant::now();
        let mut h = up(t);
        h.ended();
        assert_eq!((h.phase(), h.due(t)), (Phase::Off, None));
        h.found(Some((1, 9)), t);
        assert_eq!(h.phase(), Phase::Booting);
        // One that is lost is started again all the same.
        h.lose(Cause::Screen, t);
        h.ended();
        assert_eq!(h.phase(), Phase::Restarting);
    }
}
