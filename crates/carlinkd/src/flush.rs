//! Writes everything out at the moments that come before a power cut.
//!
//! The truck cuts the power of the Pi without a word, when it is switched off and also
//! when the USB link is given up. What the apps of Android have written stands only in
//! memory for some seconds, and a cut in that time can damage their files. Before such a
//! cut the truck stands still, its gear goes to P, or the link ends: then the whole file
//! system is written to the card at once. That takes a thread of its own, so the picture
//! and the sound do not wait for it.
//!
//! While the truck stays in P, after the link has ended, or when the truck tells nothing any
//! more, the cut can come at any moment and nothing announces it. Then we *brace*: it is
//! done again and again at a calm pace, as long as there is something worth it.
//!
//! While we brace the small files that hold a sign-in, a key or settings are copied as well
//! ([`keep`]), at once and again when they have changed. On the road that is done every
//! few minutes, because the power can also go there.
//!
//! P is only a hint. No app is paused or closed for it, and with the next gear it simply
//! ends. Going in and out of P many times makes nothing pile up: there are smallest pauses,
//! and one piece of work at a time.
//!
//! It makes a damage rarer and cannot rule it out: an app may write right after it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use carlink_core::config::CurrentConfig;
use carlink_core::event::LinkPhase;
use carlink_core::vehicle::{Gear, VehicleState};
use carlink_core::{CoreEvent, EventBus, MotionState, Shutdown, Stamp, VehicleBus, fsutil};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, MissedTickBehavior};

/// How often the motion is looked at. Data gets old without any event.
const LOOK: Duration = Duration::from_secs(1);
/// Pause between two of them in a traffic jam ...
const CALM: Duration = Duration::from_secs(30);
/// ... and when the end is near.
const URGENT: Duration = Duration::from_secs(3);
/// Android's apps write their last state a moment after the car stands or the link ends.
const ONCE_MORE: Duration = Duration::from_secs(4);
/// In P, and after the link has ended, the next one comes this long after the last ...
const WAITING: Duration = Duration::from_secs(6);
/// ... when so much waits in memory. Less goes to the card with the usual limits of the
/// kernel, so that a truck that stands with nothing to do does not wear it.
const WORTH_KB: u64 = 256;
/// Whoever shifts into P again within this time is manoeuvring: [`WAITING`] is enough then.
const SHIFTING: Duration = Duration::from_secs(30);
/// Good copies on the road ...
const ON_THE_ROAD: Duration = Duration::from_secs(300);
/// ... and the smallest pause before those of another stay in P.
const COPY_GAP: Duration = Duration::from_secs(10);
/// The copies of what the owner removes on the screen go this long after it. By then the
/// file itself is gone.
const REMOVED: Duration = Duration::from_secs(3);
/// Android still starts, and opens its first app, for so long after the first session of
/// a truck that has not moved yet. It writes a lot then.
const STARTS: Duration = Duration::from_secs(60);
/// One that takes longer is worth a line in the log.
const SLOW: Duration = Duration::from_millis(500);
/// The stop of the daemon waits no longer than this: the USB side needs its time too.
const AT_STOP: Duration = Duration::from_secs(2);

/// Whether the truck stands in P. One that is switched off tells no gear any more and is
/// still parked, also when its last speed is a little younger than its last gear: only
/// another gear or a drive ends the stay.
#[derive(Debug, Default)]
struct Stay(bool);

impl Stay {
    fn see(&mut self, motion: MotionState, other_gear: bool) -> bool {
        match motion {
            MotionState::Parked => self.0 = true,
            MotionState::Moving => self.0 = false,
            MotionState::Stopped | MotionState::Unknown => self.0 &= !other_gear,
        }
        self.0
    }

    fn look(&mut self, cfg: &CurrentConfig, vehicle: &VehicleBus) -> (MotionState, bool) {
        let (cfg, state, now) = (cfg.get(), vehicle.snapshot(), Stamp::now());
        let motion = cfg.motion(&state, now);
        let other = other_gear(&state, now, cfg.vehicle.max_age_ms);
        (motion, self.see(motion, other))
    }
}

/// The truck says at this moment that it is not in P.
fn other_gear(state: &VehicleState, now: Stamp, max_age_ms: u64) -> bool {
    let gear = state.gear.filter(|g| g.is_fresh(now, max_age_ms));
    let parked = state.parked.filter(|p| p.is_fresh(now, max_age_ms));
    gear.is_some_and(|g| !matches!(g.value, Gear::Park | Gear::Unknown))
        || parked.is_some_and(|p| !p.value)
}

/// Decides when. The time is passed in.
#[derive(Debug, Default)]
struct Moments {
    motion: Option<MotionState>,
    /// The truck has told its motion at some time since the start.
    told: bool,
    /// When P came last.
    parked_at: Option<Instant>,
    /// See [`Stay`].
    parked: bool,
    session: bool,
    /// There was a session, and it is over.
    lost: bool,
    /// From here on a stay in P is the end of a drive, and not its beginning.
    awake: Option<Instant>,
    due: Option<Instant>,
    last: Option<Instant>,
}

impl Moments {
    /// Never later than what is due already.
    fn want(&mut self, now: Instant, gap: Duration) {
        let at = self.last.map_or(now, |last| now.max(last + gap));
        self.due = Some(self.due.map_or(at, |due| due.min(at)));
    }

    fn see_motion(&mut self, motion: MotionState, now: Instant) {
        if motion == MotionState::Moving {
            self.awake = Some(self.awake.map_or(now, |at| at.min(now)));
        }
        let was = self.motion.replace(motion);
        if was == Some(motion) {
            return;
        }
        self.told |= motion != MotionState::Unknown;
        match motion {
            MotionState::Parked => {
                let before = self.parked_at.replace(now);
                let shifting = before.is_some_and(|at| now < at + SHIFTING);
                self.want(now, if shifting { WAITING } else { URGENT });
            }
            // The truck has stopped, or does not tell us any more.
            MotionState::Stopped | MotionState::Unknown if was == Some(MotionState::Moving) => {
                self.want(now, CALM);
            }
            _ => {}
        }
    }

    fn see_link(&mut self, link: LinkPhase, now: Instant) {
        let up = link.is_session_up();
        let ended = std::mem::replace(&mut self.session, up) && !up;
        self.lost = !up && (self.lost || ended);
        if up {
            self.awake.get_or_insert(now + STARTS);
        }
        if ended {
            self.want(now, URGENT);
        }
    }

    /// The moment has come. After an urgent one another follows, see [`ONCE_MORE`].
    fn take(&mut self, now: Instant) -> bool {
        if self.due.is_none_or(|due| due > now) {
            return false;
        }
        (self.due, self.last) = (None, Some(now));
        true
    }

    /// The cut may come at any moment: P, the end of the link, or a truck that has told
    /// where it stands and tells nothing any more. Not while Android starts, before a drive
    /// or a session: the truck was only just switched on, and it stands in P then. The one
    /// write for the gear P is made all the same.
    fn braces(&self, now: Instant) -> bool {
        self.lost || (self.stands() && self.awake.is_some_and(|at| now >= at))
    }

    /// In P, or switched off as far as we can tell.
    fn stands(&self) -> bool {
        self.parked || (self.told && self.motion == Some(MotionState::Unknown))
    }

    /// We brace, and there is enough that a cut would take.
    fn waits(&self, now: Instant, dirty_kb: impl FnOnce() -> Option<u64>) -> bool {
        self.braces(now)
            && self.last.is_none_or(|last| now >= last + WAITING)
            && dirty_kb().is_some_and(|kb| kb >= WORTH_KB)
    }

    /// The truck is parked or the car is gone.
    fn ends(&self) -> bool {
        self.stands() || self.lost || !self.session
    }
}

/// When the good copies are made. The time is passed in.
#[derive(Debug, Default)]
struct Copies {
    braced: bool,
    next: Option<Instant>,
    last: Option<Instant>,
}

impl Copies {
    /// Whether one is due, and whether it is the first since we brace.
    fn see(&mut self, braces: bool, now: Instant) -> Option<bool> {
        let anew = braces && !self.braced;
        if anew {
            // Of a stay that begins right after the last one the copies are young.
            self.next = Some(self.last.map_or(now, |last| now.max(last + COPY_GAP)));
        } else if self.braced && !braces {
            self.next = Some(self.last.unwrap_or(now) + ON_THE_ROAD);
        }
        let next = *self.next.get_or_insert(now + ON_THE_ROAD);
        let due = next <= now;
        // A first one that has to wait a little is still the first.
        self.braced = braces && (self.braced || due);
        due.then_some(anew)
    }

    /// One was made and wants this pause.
    fn made(&mut self, pause: Duration, now: Instant) {
        self.last = Some(now);
        let pause = if self.braced {
            pause
        } else {
            pause.max(ON_THE_ROAD)
        };
        self.next = Some(now + pause);
    }
}

/// Has good copies made until the daemon stops: often while we brace, which [`run`] tells,
/// and now and then on the road. `copy` tells how long to wait for the next. `removed`
/// tells that the owner has removed something, whose copies go too.
pub async fn keep<F: Future<Output = Duration>>(
    braces: watch::Receiver<bool>,
    removed: Arc<Notify>,
    copy: impl Fn(bool) -> F,
    mut stop: Shutdown,
) {
    let work = async {
        let mut tick = tokio::time::interval(LOOK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut copies = Copies::default();
        let mut gone: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = removed.notified() => {
                    gone = Some(Instant::now() + REMOVED);
                    continue;
                }
            }
            let (braces, now) = (*braces.borrow(), Instant::now());
            let due = copies.see(braces, now);
            let goes = gone.take_if(|at| *at <= now).is_some();
            if goes || due.is_some() {
                let pause = copy(goes || due == Some(true)).await;
                copies.made(pause, Instant::now());
            }
        }
    };
    tokio::select! {
        () = stop.wait() => {}
        () = work => {}
    }
}

/// Runs until the daemon stops. `braces` tells [`keep`] when a cut may come.
pub async fn run(
    cfg: CurrentConfig,
    vehicle: VehicleBus,
    events: EventBus,
    folder: PathBuf,
    braces: Arc<watch::Sender<bool>>,
    mut stop: Shutdown,
) {
    let mut events = events.subscribe();
    let mut tick = tokio::time::interval(LOOK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let (mut stay, mut moments) = (Stay::default(), Moments::default());
    let mut again = None;
    loop {
        tokio::select! {
            () = stop.wait() => return,
            _ = tick.tick() => {}
            event = events.recv() => match event {
                Ok(CoreEvent::Link(link)) => moments.see_link(link.phase, Instant::now()),
                Err(RecvError::Closed) => return,
                _ => continue,
            }
        }
        let (motion, parked) = stay.look(&cfg, &vehicle);
        let now = Instant::now();
        moments.parked = parked;
        moments.see_motion(motion, now);
        let on = moments.braces(now);
        braces.send_if_modified(|was| std::mem::replace(was, on) != on);
        if !moments.ends() {
            // The drive goes on.
            again = None;
        }
        let asked = moments.take(now);
        let second = again.take_if(|at| *at <= now).is_some();
        if asked && moments.ends() {
            again = Some(now + ONCE_MORE);
        }
        if asked || second || moments.waits(now, dirty_kb) {
            write_out(&folder).await;
            // A slow card gets its pause as well.
            moments.last = Some(Instant::now());
        }
    }
}

/// What waits in memory for the card.
fn dirty_kb() -> Option<u64> {
    dirty_in(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

fn dirty_in(meminfo: &str) -> Option<u64> {
    let mut lines = meminfo.lines();
    let kb = lines.find_map(|l| l.strip_prefix("Dirty:"))?;
    kb.trim().strip_suffix("kB")?.trim().parse().ok()
}

/// Before the USB port is given back at a stop: the truck may cut the power then.
pub async fn at_stop(folder: &Path) {
    if tokio::time::timeout(AT_STOP, write_out(folder))
        .await
        .is_err()
    {
        tracing::warn!("the card was too slow to write everything before the stop");
    }
}

async fn write_out(folder: &Path) {
    let folder = folder.to_owned();
    let began = Instant::now();
    let done = tokio::task::spawn_blocking(move || fsutil::write_out(&folder)).await;
    let took = began.elapsed();
    match done {
        Ok(Ok(())) if took >= SLOW => {
            tracing::info!(took_ms = took.as_millis(), "everything is on the card");
        }
        Ok(Ok(())) => tracing::debug!(took_ms = took.as_millis(), "everything is on the card"),
        Ok(Err(e)) => tracing::warn!(error = %e, "the card did not take everything"),
        Err(_) => tracing::warn!("the card did not take everything"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::vehicle::{DataSource, VehicleReading, VehicleSample};

    fn after(start: Instant, s: u64) -> Instant {
        start + Duration::from_secs(s)
    }

    #[test]
    fn it_writes_when_the_truck_comes_to_a_stand() {
        let (mut m, start) = (Moments::default(), Instant::now());
        m.see_motion(MotionState::Moving, start);
        assert!(!m.take(start));
        m.see_motion(MotionState::Stopped, start);
        assert!(m.take(start));
        assert!(!m.take(after(start, 60)), "once for each stop");
        // Stop and go: not more often than every 30 s, and the last stop counts.
        let mut writes = 0;
        for s in 61..=120 {
            let motion = [MotionState::Moving, MotionState::Stopped][s as usize / 3 % 2];
            m.see_motion(motion, after(start, s));
            writes += u32::from(m.take(after(start, s)));
        }
        assert!((2..=3).contains(&writes), "{writes}");
    }

    #[test]
    fn parking_and_the_end_of_the_session_do_not_wait() {
        let (mut m, start) = (Moments::default(), Instant::now());
        m.see_link(LinkPhase::Streaming, start);
        m.see_motion(MotionState::Moving, start);
        m.see_motion(MotionState::Stopped, after(start, 1));
        assert!(m.take(after(start, 1)));
        assert!(!m.ends());
        m.see_motion(MotionState::Parked, after(start, 2));
        assert!(!m.take(after(start, 2)));
        m.parked = true;
        assert!(m.take(after(start, 4)));
        assert!(m.ends());
        m.see_link(LinkPhase::Backoff, after(start, 10));
        assert!(m.take(after(start, 10)));
        // A link that never was there does not end.
        m.see_link(LinkPhase::GadgetPresented, after(start, 20));
        assert!(!m.take(after(start, 100)));
    }

    /// How often it writes in ten minutes, looked at once a second as [`run`] does.
    fn writes(m: &mut Moments, start: Instant, dirty: Option<u64>) -> u32 {
        let mut writes = 0;
        for s in 0..600 {
            let now = after(start, s);
            if m.take(now) || m.waits(now, || dirty) {
                m.last = Some(now);
                writes += 1;
            }
        }
        writes
    }

    #[test]
    fn a_long_stay_in_p_goes_on_writing_while_there_is_something_to_write() {
        let start = Instant::now();
        let parked = |dirty| {
            let mut m = Moments::default();
            m.see_link(LinkPhase::Streaming, start);
            m.see_motion(MotionState::Moving, start);
            m.see_motion(MotionState::Parked, start);
            m.parked = true;
            // Switched off: no gear any more, and no end of the session yet.
            m.see_motion(MotionState::Unknown, start);
            writes(&mut m, start, dirty)
        };
        assert_eq!(parked(Some(4000)), 100);
        assert_eq!(
            parked(Some(WORTH_KB - 1)),
            1,
            "the card is not worn for nothing"
        );
        assert_eq!(parked(None), 1);
    }

    #[test]
    fn after_the_session_it_goes_on_too_but_not_on_the_road_or_before_the_first_one() {
        let start = Instant::now();
        let mut m = Moments::default();
        assert_eq!(writes(&mut m, start, Some(4000)), 0);
        m.see_link(LinkPhase::Streaming, start);
        m.see_motion(MotionState::Moving, start);
        assert_eq!(writes(&mut m, start, Some(4000)), 0);
        m.see_link(LinkPhase::Backoff, start);
        m.see_link(LinkPhase::GadgetPresented, start);
        assert_eq!(writes(&mut m, start, Some(4000)), 100);
        m.see_link(LinkPhase::Streaming, start);
        assert_eq!(writes(&mut m, start, Some(4000)), 0, "it is back");
    }

    #[test]
    fn in_p_it_waits_until_android_has_started() {
        let start = Instant::now();
        let mut m = Moments::default();
        m.see_motion(MotionState::Parked, start);
        m.parked = true;
        assert_eq!(writes(&mut m, start, Some(4000)), 1, "the gear only");
        // The car shows us now. A minute later it goes on as in every other stay.
        m.see_link(LinkPhase::Streaming, start);
        let first = (0..600).find(|s| m.waits(after(start, *s), || Some(4000)));
        assert_eq!(first, Some(STARTS.as_secs()));
        // The good copies wait with it, unless the link ends before.
        let braced = (0..600).find(|s| m.braces(after(start, *s)));
        assert_eq!(braced, Some(STARTS.as_secs()));
        m.see_link(LinkPhase::Backoff, after(start, 5));
        assert!(m.braces(after(start, 5)));
        // After a drive it does not wait.
        let mut m = Moments::default();
        m.see_motion(MotionState::Moving, start);
        m.parked = true;
        assert!(m.waits(start, || Some(4000)));
    }

    #[test]
    fn good_copies_are_made_at_once_in_p_and_now_and_then_on_the_road() {
        let (mut c, start) = (Copies::default(), Instant::now());
        assert_eq!(c.see(false, start), None);
        assert_eq!(c.see(true, after(start, 1)), Some(true));
        c.made(Duration::from_secs(5), after(start, 1));
        assert_eq!(c.see(true, after(start, 5)), None);
        assert_eq!(c.see(true, after(start, 6)), Some(false));
        // He drives on, and parks again before the next one was due.
        c.made(Duration::from_secs(200), after(start, 6));
        assert_eq!(c.see(false, after(start, 20)), None);
        assert_eq!(c.see(true, after(start, 22)), Some(true));
        c.made(Duration::from_secs(5), after(start, 22));
        // The power can go on the road as well.
        assert_eq!(c.see(false, after(start, 30)), None);
        assert_eq!(c.see(false, after(start, 321)), None);
        assert_eq!(c.see(false, after(start, 322)), Some(false));
        c.made(Duration::from_secs(5), after(start, 322));
        assert_eq!(c.see(false, after(start, 621)), None);
        assert_eq!(c.see(false, after(start, 622)), Some(false));
    }

    #[test]
    fn a_first_copy_that_has_to_wait_a_little_is_not_forgotten() {
        let (mut c, start) = (Copies::default(), Instant::now());
        assert_eq!(c.see(true, start), Some(true));
        c.made(Duration::from_secs(300), start);
        assert_eq!(c.see(false, after(start, 2)), None);
        for s in 3..10 {
            assert_eq!(c.see(true, after(start, s)), None);
        }
        assert_eq!(c.see(true, after(start, 10)), Some(true));
    }

    #[test]
    fn shifting_in_and_out_of_p_all_the_time_piles_nothing_up() {
        // Every second another gear, for ten minutes, with much to write.
        for turn in [1, 2, 3] {
            let (mut m, mut c) = (Moments::default(), Copies::default());
            let start = Instant::now();
            m.see_link(LinkPhase::Streaming, start);
            let (mut writes, mut copies) = (0, 0);
            for s in 0..600 {
                let now = after(start, s);
                m.parked = s / turn % 2 == 0;
                let motion = [MotionState::Parked, MotionState::Stopped][usize::from(!m.parked)];
                m.see_motion(motion, now);
                if m.take(now) || m.waits(now, || Some(100_000)) {
                    m.last = Some(now);
                    writes += 1;
                }
                if c.see(m.braces(now), now).is_some() {
                    c.made(Duration::from_secs(5), now);
                    copies += 1;
                }
            }
            assert!((50..=102).contains(&writes), "{turn}: {writes}");
            assert!((30..=61).contains(&copies), "{turn}: {copies}");
        }
    }

    #[test]
    fn a_truck_that_tells_nothing_any_more_may_be_off() {
        let (mut m, start) = (Moments::default(), Instant::now());
        m.see_link(LinkPhase::Streaming, start);
        m.see_motion(MotionState::Unknown, start);
        assert!(!m.braces(start), "one that never told anything");
        m.see_motion(MotionState::Moving, start);
        assert!(!m.braces(start));
        m.see_motion(MotionState::Unknown, start);
        assert!(m.braces(start));
        m.see_motion(MotionState::Moving, start);
        assert!(!m.braces(start));
        m.see_link(LinkPhase::Backoff, start);
        assert!(m.braces(start));
    }

    #[tokio::test(start_paused = true)]
    async fn the_copies_follow_the_word_and_end_with_the_daemon() {
        let (tell, braces) = watch::channel(false);
        let (stop, wait) = carlink_core::ShutdownHandle::new();
        let removed = Arc::new(Notify::new());
        let made = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = made.clone();
        let copy = move |anew| {
            seen.lock().unwrap().push(anew);
            async { Duration::from_secs(5) }
        };
        let work = tokio::spawn(keep(braces, removed.clone(), copy, wait));
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(made.lock().unwrap().is_empty());
        // Something is forgotten on the road: its copies do not wait for minutes.
        removed.notify_one();
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(*made.lock().unwrap(), [true]);
        tell.send(true).unwrap();
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(*made.lock().unwrap(), [true, true, false]);
        stop.trigger();
        work.await.unwrap();
    }

    #[test]
    fn a_truck_that_is_switched_off_in_p_stays_parked() {
        const AGE: u64 = 10_000;
        let mut state = VehicleState::default();
        let mut tell = |sample, ms| {
            let reading = VehicleReading {
                source: DataSource::Iap2Location,
                at: Stamp::new(ms, 0),
                sample,
            };
            state.apply(&reading, AGE);
            state.clone()
        };
        let see = |stay: &mut Stay, state: &VehicleState, ms| {
            let now = Stamp::new(ms, 0);
            let motion = state.motion(now, AGE, 0.5);
            (motion, stay.see(motion, other_gear(state, now, AGE)))
        };
        let mut stay = Stay::default();
        let stands = tell(VehicleSample::SpeedMps(0.0), 1_000);
        let first = see(&mut stay, &stands, 1_000);
        assert_eq!(first, (MotionState::Stopped, false));
        tell(VehicleSample::Gear(Gear::Park), 2_000);
        // The last word of the truck is a speed, half a second after the last gear.
        let last = tell(VehicleSample::SpeedMps(0.0), 2_500);
        for (ms, motion) in [
            (3_000, MotionState::Parked),
            (12_300, MotionState::Stopped),
            (60_000, MotionState::Unknown),
        ] {
            assert_eq!(see(&mut stay, &last, ms), (motion, true));
        }
        // Another gear ends it at once, before the truck moves.
        let drive = tell(VehicleSample::Gear(Gear::Drive), 61_000);
        assert!(!see(&mut stay, &drive, 61_000).1);
        assert!(!see(&mut stay, &drive, 90_000).1);
        // So does a drive without any gear.
        let mut stay = Stay(true);
        let moving = tell(VehicleSample::SpeedMps(9.0), 91_000);
        let seen = see(&mut stay, &moving, 91_000);
        assert_eq!(seen, (MotionState::Moving, false));
    }

    #[test]
    fn it_reads_how_much_waits() {
        let text = "MemTotal:  8000000 kB\nDirty:              1234 kB\nWriteback: 9 kB\n";
        assert_eq!(dirty_in(text), Some(1234));
        assert_eq!(dirty_in("Dirty: much"), None);
    }

    #[test]
    fn a_truck_that_says_nothing_any_more_counts_as_one_that_stopped() {
        let (mut m, start) = (Moments::default(), Instant::now());
        m.see_motion(MotionState::Unknown, start);
        assert!(!m.take(start), "nothing was known before either");
        m.see_motion(MotionState::Moving, start);
        m.see_motion(MotionState::Unknown, start);
        assert!(m.take(start));
    }

    #[tokio::test]
    async fn a_stop_waits_for_the_card() {
        let dir = tempfile::tempdir().unwrap();
        at_stop(dir.path()).await;
    }
}
