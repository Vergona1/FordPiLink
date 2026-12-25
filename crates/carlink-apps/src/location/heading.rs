//! Remembers which way the car points.
//!
//! The car tells a course only while it moves. A position without one leaves a map
//! app nothing to turn its map by, and without a compass, as here, the app may then
//! show north at the top. So every position gets the direction of the last move, also
//! after a gap in the reports and after a start of this daemon.
//!
//! A course says where the car goes, and in reverse that is not where it points. The
//! gear tells the two apart. Without it a car that suddenly goes the other way slowly is
//! taken to back up.

use std::path::{Path, PathBuf};

use carlink_core::fsutil;
use carlink_core::vehicle::Gear;

use crate::location_feed::Motion;

/// Below this speed (m/s) the car stands.
const STANDS_MPS: f64 = 0.5;
/// From this speed on the course is a new one and not left over from before the stop.
const FRESH_MPS: f64 = 2.0;
/// From this speed on course and gear are believed over the last direction. After a stop
/// it is reached later than the first course of the new move.
const SURE_MPS: f64 = 4.0;
/// Nobody backs up this fast: without a gear the course is believed from here on.
const FORWARD_MPS: f64 = 6.0;
/// A direction this near to the stored one is not stored again, degrees.
const SAME_DEG: f64 = 5.0;

/// The direction the car points in, and the file that keeps it over a start.
#[derive(Debug, Default)]
pub(super) struct HeldHeading {
    last: Option<f64>,
    stored: Option<f64>,
    file: Option<PathBuf>,
}

impl HeldHeading {
    /// Starts with what the file has. It holds nothing but the direction.
    pub fn new(file: Option<PathBuf>) -> Self {
        let stored = file.as_deref().and_then(read);
        Self {
            last: stored,
            stored,
            file,
        }
    }

    /// Replaces the course of `fix` by the direction the car points in, or gives it the
    /// last one.
    pub fn fill(&mut self, fix: &mut Motion, gear: Option<Gear>) {
        let Some(course) = fix.heading_deg.filter(|h| h.is_finite()) else {
            fix.heading_deg = self.last;
            return;
        };
        let (points, sure) = self.points(course, fix.speed_mps, gear);
        fix.heading_deg = Some(points);
        if sure {
            self.last = Some(points);
        }
    }

    /// Where a car with this course points, and whether that may be kept.
    fn points(&self, course: f64, speed: Option<f64>, gear: Option<Gear>) -> (f64, bool) {
        let back = (course + 180.0).rem_euclid(360.0);
        let by_gear = if gear == Some(Gear::Reverse) {
            back
        } else {
            course
        };
        let known = matches!(gear, Some(Gear::Drive | Gear::Reverse));
        let Some(speed) = speed else {
            return (by_gear, true);
        };
        if speed >= if known { SURE_MPS } else { FORWARD_MPS } {
            return (by_gear, true);
        }
        match self.last {
            // Slowly it goes on pointing the way it did, whichever way it rolls.
            Some(last) if apart(course, last) <= 90.0 => (course, true),
            Some(_) => (back, true),
            None => (by_gear, known && speed >= FRESH_MPS),
        }
    }

    /// What has to be stored now: once for each stop, because the Pi may lose its
    /// power there.
    pub fn take_due(&mut self, fix: &Motion) -> Option<(PathBuf, f64)> {
        let file = self.file.as_ref()?;
        let last = self.last?;
        let stands = fix.speed_mps.is_some_and(|v| v < STANDS_MPS);
        if !stands || self.stored.is_some_and(|s| apart(s, last) < SAME_DEG) {
            return None;
        }
        self.stored = Some(last);
        Some((file.clone(), last))
    }
}

/// Degrees between two directions, 0 to 180.
fn apart(a: f64, b: f64) -> f64 {
    let turn = (a - b).rem_euclid(360.0);
    turn.min(360.0 - turn)
}

fn read(file: &Path) -> Option<f64> {
    let text = std::fs::read_to_string(file).ok()?;
    let heading: f64 = text.trim().parse().ok()?;
    (0.0..360.0).contains(&heading).then_some(heading)
}

/// Keeps the direction for the next start.
pub(super) fn write(file: &Path, heading: f64) {
    // Rounded up it could be 360.
    let text = format!("{:.0}\n", heading.rem_euclid(360.0).floor());
    if let Err(e) = fsutil::write_atomic_private(file, text.as_bytes()) {
        tracing::debug!(error = %e, "the direction of the car was not stored");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(speed: Option<f64>, heading: Option<f64>) -> Motion {
        Motion {
            lat: 30.0,
            lon: -97.0,
            accuracy_m: 5.0,
            altitude_m: None,
            speed_mps: speed,
            heading_deg: heading,
        }
    }

    #[test]
    fn a_position_without_a_course_keeps_the_last_one() {
        let mut held = HeldHeading::default();
        let mut fix = at(None, None);
        held.fill(&mut fix, None);
        assert_eq!(fix.heading_deg, None, "nothing is made up");
        held.fill(&mut at(Some(9.0), Some(0.0)), None);
        held.fill(&mut fix, None);
        assert_eq!(fix.heading_deg, Some(0.0), "north is a direction too");
        let mut bad = at(None, Some(f64::NAN));
        held.fill(&mut bad, None);
        assert_eq!(bad.heading_deg, Some(0.0));
    }

    #[test]
    fn a_car_that_backs_up_does_not_turn_round() {
        for gear in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("heading");
            let mut held = HeldHeading::new(Some(file.clone()));
            let mut drive = |speed, course, of: Gear| {
                let mut fix = at(Some(speed), Some(course));
                held.fill(&mut fix, gear.then_some(of));
                if let Some((file, heading)) = held.take_due(&fix) {
                    write(&file, heading);
                }
                fix.heading_deg.unwrap()
            };
            assert_eq!(drive(12.0, 90.0, Gear::Drive), 90.0);
            // It rolls back a little faster than a walk, first with the old course.
            assert_eq!(drive(1.0, 90.0, Gear::Reverse), 90.0);
            assert_eq!(drive(2.5, 270.0, Gear::Reverse), 90.0);
            // ... round a corner ...
            assert_eq!(drive(2.5, 220.0, Gear::Reverse), 40.0);
            assert_eq!(drive(2.5, 170.0, Gear::Reverse), 350.0);
            // ... and stands. The course is that of the last move.
            assert_eq!(drive(0.0, 170.0, Gear::Reverse), 350.0);
            assert_eq!(drive(0.0, 170.0, Gear::Park), 350.0);
            // The next start of the daemon, and the first metres forward.
            let mut fix = at(Some(0.0), None);
            let mut next = HeldHeading::new(Some(file));
            next.fill(&mut fix, None);
            assert_eq!(fix.heading_deg, Some(350.0), "gear {gear}");
            assert_eq!(drive(1.0, 170.0, Gear::Drive), 350.0);
            assert_eq!(drive(3.0, 350.0, Gear::Drive), 350.0);
        }
    }

    #[test]
    fn a_wrong_direction_from_before_is_put_right_on_the_road() {
        let wrong = || HeldHeading {
            last: Some(180.0),
            ..HeldHeading::default()
        };
        let sent = |held: &mut HeldHeading, speed, gear| {
            let mut fix = at(Some(speed), Some(10.0));
            held.fill(&mut fix, gear);
            fix.heading_deg.unwrap()
        };
        let drive = Some(Gear::Drive);
        assert_eq!(sent(&mut wrong(), 3.0, drive), 190.0);
        assert_eq!(sent(&mut wrong(), 5.0, drive), 10.0);
        assert_eq!(sent(&mut wrong(), 5.0, None), 190.0);
        assert_eq!(sent(&mut wrong(), 7.0, None), 10.0);
    }

    #[test]
    fn the_first_slow_move_is_kept_only_when_the_gear_is_known() {
        for (gear, sent, kept) in [
            (None, 90.0, None),
            (Some(Gear::Drive), 90.0, Some(90.0)),
            (Some(Gear::Reverse), 270.0, Some(270.0)),
        ] {
            let mut held = HeldHeading::default();
            let mut fix = at(Some(2.5), Some(90.0));
            held.fill(&mut fix, gear);
            assert_eq!((fix.heading_deg, held.last), (Some(sent), kept));
        }
    }

    #[test]
    fn the_direction_outlives_a_start_and_is_stored_once_for_each_stop() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("heading");
        let mut held = HeldHeading::new(Some(file.clone()));
        let mut drive = |speed, heading| {
            let mut fix = at(Some(speed), Some(heading));
            held.fill(&mut fix, None);
            let due = held.take_due(&fix);
            if let Some((file, heading)) = &due {
                write(file, *heading);
            }
            due.is_some()
        };
        assert!(!drive(12.0, 359.7), "not while it moves");
        assert!(drive(0.0, 359.7));
        assert!(!drive(0.0, 359.7));
        assert!(!drive(0.0, 2.0), "over north it is the same direction");
        assert!(drive(0.0, 92.0));
        let mut fix = at(Some(0.0), None);
        HeldHeading::new(Some(file.clone())).fill(&mut fix, None);
        assert_eq!(fix.heading_deg, Some(92.0));

        for bad in ["", "north", "400", "NaN"] {
            std::fs::write(&file, bad).unwrap();
            assert_eq!(read(&file), None, "{bad}");
        }
        write(&file, 359.9);
        assert_eq!(read(&file), Some(359.0));
    }
}
