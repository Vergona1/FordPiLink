//! Remembers which way the car points.
//!
//! The car tells a course only while it moves. A position without one leaves a map
//! app nothing to turn its map by, and without a compass, as here, the app may then
//! show north at the top. So every position gets the direction of the last move, also
//! after a gap in the reports and after a start of this daemon.

use std::path::{Path, PathBuf};

use carlink_core::fsutil;

use crate::location_feed::Motion;

/// Below this speed (m/s) the car stands.
const STANDS_MPS: f64 = 0.5;
/// A direction this near to the stored one is not stored again, degrees.
const SAME_DEG: f64 = 5.0;

/// The direction of the last move, and the file that keeps it over a start.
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

    /// Takes the direction of `fix`, or gives it the last one.
    pub fn fill(&mut self, fix: &mut Motion) {
        match fix.heading_deg.filter(|h| h.is_finite()) {
            Some(heading) => self.last = Some(heading),
            None => fix.heading_deg = self.last,
        }
    }

    /// What has to be stored now: once for each stop, because the Pi may lose its
    /// power there.
    pub fn to_store(&mut self, fix: &Motion) -> Option<(PathBuf, f64)> {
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
        held.fill(&mut fix);
        assert_eq!(fix.heading_deg, None, "nothing is made up");
        held.fill(&mut at(Some(9.0), Some(0.0)));
        held.fill(&mut fix);
        assert_eq!(fix.heading_deg, Some(0.0), "north is a direction too");
        let mut bad = at(None, Some(f64::NAN));
        held.fill(&mut bad);
        assert_eq!(bad.heading_deg, Some(0.0));
    }

    #[test]
    fn the_direction_outlives_a_start_and_is_stored_once_for_each_stop() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("heading");
        let mut held = HeldHeading::new(Some(file.clone()));
        let mut drive = |speed, heading| {
            let mut fix = at(Some(speed), Some(heading));
            held.fill(&mut fix);
            let due = held.to_store(&fix);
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
        HeldHeading::new(Some(file.clone())).fill(&mut fix);
        assert_eq!(fix.heading_deg, Some(92.0));

        for bad in ["", "north", "400", "NaN"] {
            std::fs::write(&file, bad).unwrap();
            assert_eq!(read(&file), None, "{bad}");
        }
        write(&file, 359.9);
        assert_eq!(read(&file), Some(359.0));
    }
}
