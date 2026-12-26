//! Writes everything out at the moments that come before a power cut.
//!
//! The truck cuts the power of the Pi without a word, when it is switched off and also
//! when the USB link is given up. What the apps of Android have written stands only in
//! memory for some seconds, and a cut in that time can damage their files. Before such a
//! cut the truck stands still, its gear goes to P, or the link ends: then the whole file
//! system is written to the card at once. That takes a thread of its own, so the picture
//! and the sound do not wait for it.
//!
//! While the truck stays in P, or after the link has ended, the cut can come at any moment
//! and nothing announces it. Then it is done again and again at a calm pace, as long as
//! there is something worth it.
//!
//! In P the files of Waze that hold a sign-in are copied as well ([`keep`]), at once and
//! again when they have changed. No app is paused or closed for it, and with the next gear
//! it simply ends.
//!
//! It makes a damage rarer and cannot rule it out: an app may write right after it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use carlink_core::config::CurrentConfig;
use carlink_core::event::LinkPhase;
use carlink_core::{CoreEvent, EventBus, MotionState, Shutdown, Stamp, VehicleBus, fsutil};
use tokio::sync::broadcast::error::RecvError;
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
/// One that takes longer is worth a line in the log.
const SLOW: Duration = Duration::from_millis(500);
/// The stop of the daemon waits no longer than this: the USB side needs its time too.
const AT_STOP: Duration = Duration::from_secs(2);

/// Decides when. The time is passed in.
#[derive(Debug, Default)]
struct Moments {
    motion: Option<MotionState>,
    session: bool,
    /// There was a session, and it is over.
    lost: bool,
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
        let was = self.motion.replace(motion);
        if was == Some(motion) {
            return;
        }
        match motion {
            MotionState::Parked => self.want(now, URGENT),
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

    /// The cut may come at any moment, and there is enough that it would take. Not before
    /// the first session: then Android starts, and the truck was only just switched on.
    fn waits(&self, now: Instant, dirty_kb: impl FnOnce() -> Option<u64>) -> bool {
        (self.motion == Some(MotionState::Parked) || self.lost)
            && self.last.is_none_or(|last| now >= last + WAITING)
            && dirty_kb().is_some_and(|kb| kb >= WORTH_KB)
    }

    /// The truck is parked or the car is gone.
    fn ends(&self) -> bool {
        self.motion == Some(MotionState::Parked) || !self.session
    }
}

/// When the good copies are made. The time is passed in.
#[derive(Debug, Default)]
struct Copies {
    /// The next one, while the truck is parked.
    next: Option<Instant>,
}

impl Copies {
    /// Whether one is due, and whether it is the first of this stay in P.
    fn see(&mut self, motion: MotionState, now: Instant) -> Option<bool> {
        match motion {
            MotionState::Moving | MotionState::Stopped => self.next = None,
            MotionState::Parked if self.next.is_none() => {
                self.next = Some(now);
                return Some(true);
            }
            // A truck that is switched off tells no gear any more, and is still parked.
            MotionState::Parked | MotionState::Unknown => {}
        }
        self.next.is_some_and(|at| at <= now).then_some(false)
    }
}

/// Has good copies made while the truck is parked, until the daemon stops. `copy` tells
/// how long to wait for the next.
pub async fn keep<F: Future<Output = Duration>>(
    cfg: CurrentConfig,
    vehicle: VehicleBus,
    copy: impl Fn(bool) -> F,
    mut stop: Shutdown,
) {
    let work = async {
        let mut tick = tokio::time::interval(LOOK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut copies = Copies::default();
        loop {
            tick.tick().await;
            let motion = cfg.get().motion(&vehicle.snapshot(), Stamp::now());
            if let Some(anew) = copies.see(motion, Instant::now()) {
                let pause = copy(anew).await;
                copies.next = Some(Instant::now() + pause);
            }
        }
    };
    tokio::select! {
        () = stop.wait() => {}
        () = work => {}
    }
}

/// Runs until the daemon stops.
pub async fn run(
    cfg: CurrentConfig,
    vehicle: VehicleBus,
    events: EventBus,
    folder: PathBuf,
    mut stop: Shutdown,
) {
    let mut events = events.subscribe();
    let mut tick = tokio::time::interval(LOOK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut moments = Moments::default();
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
        let motion = cfg.get().motion(&vehicle.snapshot(), Stamp::now());
        let now = Instant::now();
        moments.see_motion(motion, now);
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
    fn good_copies_are_made_in_p_only_and_at_once() {
        let (mut c, start) = (Copies::default(), Instant::now());
        // Nothing is known yet, and on the road.
        for motion in [
            MotionState::Unknown,
            MotionState::Moving,
            MotionState::Stopped,
        ] {
            assert_eq!(c.see(motion, start), None);
        }
        assert_eq!(c.see(MotionState::Parked, start), Some(true));
        c.next = Some(after(start, 5));
        assert_eq!(c.see(MotionState::Parked, after(start, 4)), None);
        assert_eq!(c.see(MotionState::Parked, after(start, 5)), Some(false));
        // Switched off: the gear is not told any more.
        c.next = Some(after(start, 10));
        assert_eq!(c.see(MotionState::Unknown, after(start, 10)), Some(false));
        // He drives on, and parks again.
        assert_eq!(c.see(MotionState::Moving, after(start, 20)), None);
        assert_eq!(c.see(MotionState::Unknown, after(start, 21)), None);
        assert_eq!(c.see(MotionState::Parked, after(start, 22)), Some(true));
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
