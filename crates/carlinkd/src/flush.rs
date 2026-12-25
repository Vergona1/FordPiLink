//! Writes everything out at the moments that come before a power cut.
//!
//! The truck cuts the power of the Pi without a word, when it is switched off and also
//! when the USB link is given up. What the apps of Android have written stands only in
//! memory for some seconds, and a cut in that time can damage their files. Before such a
//! cut the truck stands still, its gear goes to P, or the link ends: then the whole file
//! system is written to the card at once. That takes a thread of its own, so the picture
//! and the sound do not wait for it.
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
/// One that takes longer is worth a line in the log.
const SLOW: Duration = Duration::from_millis(500);
/// The stop of the daemon waits no longer than this: the USB side needs its time too.
const AT_STOP: Duration = Duration::from_secs(2);

/// Decides when. The time is passed in.
#[derive(Debug, Default)]
struct Moments {
    motion: Option<MotionState>,
    session: bool,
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
        if std::mem::replace(&mut self.session, up) && !up {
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

    /// The truck is parked or the car is gone.
    fn ends(&self) -> bool {
        self.motion == Some(MotionState::Parked) || !self.session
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
        if asked || second {
            write_out(&folder).await;
        }
    }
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
