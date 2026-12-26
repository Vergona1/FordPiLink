//! How smoothly the picture on the car moves. The capture counts here, and whoever
//! decides how fine the maps are drawn reads it once a second.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Two pictures further apart than this do not belong to one movement. A map that
/// stands still was measured at a picture every 250 ms, for the dot of its position; a
/// moving one, at its slowest, at one every 90 ms, and hardly ever over 200.
const STILL: Duration = Duration::from_millis(220);
/// Up to here a gap may also be a moving map that hangs. Whoever knows that the map
/// moves can tell.
const HANGS: Duration = Duration::from_secs(1);

/// The pictures of a moving screen since the last look.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pictures {
    /// How long the screen moved.
    pub moving: Duration,
    /// Pictures in that time.
    pub drawn: u32,
    /// Those of them that a newer one replaced before the car got them.
    pub replaced: u32,
    /// The gaps that are too long for a smooth movement, and the pictures after them. A
    /// map that stands still has them as well.
    pub hanging: Duration,
    /// See `hanging`.
    pub late: u32,
}

impl Pictures {
    /// Pictures a second that the car got while the screen moved.
    pub fn fps(&self) -> f64 {
        if self.moving.is_zero() {
            return 0.0;
        }
        f64::from(self.drawn.saturating_sub(self.replaced)) / self.moving.as_secs_f64()
    }

    /// The same for a map that is known to move: what hung counts as slow.
    #[must_use]
    pub fn with_hanging(self) -> Self {
        Self {
            moving: self.moving + self.hanging,
            drawn: self.drawn + self.late,
            replaced: self.replaced,
            ..Self::default()
        }
    }

    /// Adds another look.
    pub fn add(&mut self, other: Self) {
        self.moving += other.moving;
        self.drawn += other.drawn;
        self.replaced += other.replaced;
        self.hanging += other.hanging;
        self.late += other.late;
    }
}

/// Collects [`Pictures`].
#[derive(Debug, Default)]
pub struct PictureMeter(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    last: Option<Instant>,
    seen: Pictures,
}

impl PictureMeter {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Most of the screen was drawn anew at this time. Changes of a small part, such as
    /// a clock, are not told.
    pub fn drawn(&self, at: Instant) {
        let mut state = self.lock();
        let Some(last) = state.last.replace(at) else {
            return;
        };
        let since = at.saturating_duration_since(last);
        if since <= STILL {
            state.seen.moving += since;
            state.seen.drawn += 1;
        } else if since <= HANGS {
            state.seen.hanging += since;
            state.seen.late += 1;
        }
    }

    /// A picture was replaced before the car got it.
    pub fn replaced(&self) {
        self.lock().seen.replaced += 1;
    }

    /// Nothing is captured for a while: the gap is no slow picture.
    pub fn broke_off(&self) {
        self.lock().last = None;
    }

    /// What was seen since the last call.
    pub fn take(&self) -> Pictures {
        std::mem::take(&mut self.lock().seen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(gaps_ms: &[u64]) -> Pictures {
        let meter = PictureMeter::default();
        let mut at = Instant::now();
        meter.drawn(at);
        for gap in gaps_ms {
            at += Duration::from_millis(*gap);
            meter.drawn(at);
        }
        meter.take()
    }

    #[test]
    fn a_moving_map_is_counted_and_its_pauses_are_not() {
        let smooth = seen(&[33; 30]);
        assert_eq!(smooth.moving, Duration::from_millis(990));
        assert!((smooth.fps() - 30.3).abs() < 0.1);
        // It stops at a light for a minute and goes on.
        let mut gaps = [50; 20].to_vec();
        gaps.push(60_000);
        gaps.extend([50; 20]);
        let slow = seen(&gaps);
        assert_eq!(slow.drawn, 40);
        assert!((slow.fps() - 20.0).abs() < 0.01);
    }

    #[test]
    fn a_map_that_stands_still_does_not_move() {
        for gap in [250, 1_000, 60_000] {
            let still = seen(&[gap; 20]);
            assert_eq!((still.moving, still.drawn), (Duration::ZERO, 0));
        }
        assert_eq!(seen(&[60_000; 20]), Pictures::default());
        assert_eq!(Pictures::default().fps(), 0.0);
        // The slowest movement that was measured still counts.
        assert_eq!(seen(&[90, 137, 206]).drawn, 3);
    }

    #[test]
    fn a_map_that_hangs_is_slow_for_who_knows_that_it_moves() {
        let mut gaps = [33; 10].to_vec();
        gaps.push(300);
        let seen = seen(&gaps.repeat(10));
        assert!(seen.fps() > 30.0);
        assert!((seen.with_hanging().fps() - 17.5).abs() < 0.1);
        let whole = Duration::from_millis(6_300);
        assert_eq!(seen.with_hanging().moving, whole);
    }

    #[test]
    fn what_the_car_did_not_get_does_not_count_and_a_break_is_no_gap() {
        let meter = PictureMeter::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        for n in 0..=30 {
            meter.drawn(at(n * 100));
        }
        for _ in 0..15 {
            meter.replaced();
        }
        assert!((meter.take().fps() - 5.0).abs() < 0.01);
        assert_eq!(meter.take(), Pictures::default(), "it was taken");
        meter.broke_off();
        meter.drawn(at(3_100));
        assert_eq!(meter.take().drawn, 0);
        meter.drawn(at(3_140));
        let mut sum = Pictures::default();
        sum.add(meter.take());
        sum.add(Pictures { replaced: 1, ..sum });
        assert_eq!((sum.drawn, sum.replaced), (2, 1));
        assert_eq!(sum.moving, Duration::from_millis(80));
    }
}
