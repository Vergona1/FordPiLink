//! Finds where drives begin and end.
//!
//! A drive begins when the car has left the spot where it stood. It ends when the car
//! stood in P for ten minutes; a shorter stop for fuel or to drop somebody off belongs to
//! the drive. Mostly the power is cut before that: then the next start decides. The drive
//! is saved in P and every few minutes, and where the car stands then is where it ended.

use std::collections::VecDeque;

use carlink_core::nav::GeoPoint;

use super::{Asked, CELLS, Open, Routine, cell};

/// The car has left when it is this far away.
const LEFT_M: f64 = 150.0;
/// A drive that ends this near its start went nowhere.
pub(super) const NO_TRIP_M: f64 = 300.0;
/// A stop is the end after this long in P, or without a known gear, s.
const PARKED_S: u64 = 600;
const STOOD_S: u64 = 1_200;
/// The car stands while it is within this distance; in P the GPS may drift further.
const STANDS_M: f64 = 60.0;
const DRIFTS_M: f64 = 300.0;
/// How often a drive is saved while the car moves, s.
const SAVE_S: u64 = 180;
/// At the next start the car is where the drive ended, if it is this near the last point
/// that was saved: in P, or up to [`SAVE_S`] before the power went. From further away it
/// was moved without us.
const SAME_SPOT_M: f64 = 400.0;
const SAME_END_M: f64 = 7_000.0;
/// A car whose gear is not known is parked after this long, not at a traffic light, s.
const WAITS_S: u64 = 90;
/// So long the right time is waited for before the end is decided without it, s.
const CLOCK_S: u64 = 120;
/// No car is faster, m/s, and GPS is allowed this much on top, m.
const FASTEST: f64 = 70.0;
const SLACK_M: f64 = 100.0;
/// So many points that agree are believed at first, and against the last one.
const FIRST: usize = 3;
const AGAINST: usize = 5;
/// The end is the middle of so many points.
const POINTS: usize = 9;

/// What is known of the car in this second.
#[derive(Clone, Copy, Default)]
pub struct Look {
    /// Seconds of a clock that only goes forward.
    pub at_s: u64,
    /// Seconds of the local clock; `None` until it is right.
    pub local_s: Option<i64>,
    /// Where the car is, by a fresh and good fix.
    pub position: Option<GeoPoint>,
    /// It is in P; `None` when the gear is not known.
    pub in_park: Option<bool>,
}

impl std::fmt::Debug for Look {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Look").finish_non_exhaustive()
    }
}

/// What a [`Look`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Step {
    /// It is worth a write.
    pub save: bool,
    /// A drive ended, and its place may want a name.
    pub ended: bool,
}

/// What is known only while this program runs.
#[derive(Default)]
pub(super) struct Drive {
    /// Asked before the car left.
    pub(super) asked: Asked,
    track: Track,
    /// The last points, for the middle of the end.
    last: VecDeque<GeoPoint>,
    /// Where the car stands, since when, and the last second it was seen there.
    stand: Option<Stand>,
    /// The drive in the file is from before this start, and was not looked at yet.
    /// Holds when the first point came.
    resumed: Option<u64>,
    /// The drive began in this run.
    pub(super) runs: bool,
    /// When it began, for a clock that gets right later.
    left_at: Option<u64>,
    saved_at: u64,
    /// It is saved as standing in P.
    saved_in_park: bool,
}

#[derive(Clone, Copy)]
struct Stand {
    at: GeoPoint,
    since: u64,
    seen: u64,
    /// The car was parked there, and not only seen on its way.
    parked: bool,
}

/// Leaves out points that a car cannot have reached.
#[derive(Default)]
struct Track {
    good: Option<(GeoPoint, u64)>,
    /// Points that do not fit, but follow each other.
    other: Vec<(GeoPoint, u64)>,
}

impl Track {
    fn follows(from: (GeoPoint, u64), to: (GeoPoint, u64)) -> bool {
        let seconds = to.1.saturating_sub(from.1) as f64;
        from.0.distance_m(&to.0) <= FASTEST * seconds + SLACK_M
    }

    fn take(&mut self, point: GeoPoint, at: u64) -> bool {
        let new = (point, at);
        if self.good.is_none_or(|good| !Self::follows(good, new)) {
            if self.other.last().is_some_and(|l| !Self::follows(*l, new)) {
                self.other.clear();
            }
            self.other.push(new);
            let enough = if self.good.is_some() { AGAINST } else { FIRST };
            if self.other.len() < enough {
                return false;
            }
        }
        self.other.clear();
        self.good = Some(new);
        true
    }
}

fn median(points: &VecDeque<GeoPoint>) -> Option<GeoPoint> {
    let mid = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v.get(v.len() / 2).copied()
    };
    Some(GeoPoint {
        lat: mid(points.iter().map(|p| p.lat).collect())?,
        lon: mid(points.iter().map(|p| p.lon).collect())?,
    })
}

impl Routine {
    /// Where the car is.
    pub(super) fn here(&self) -> Option<GeoPoint> {
        self.drive.track.good.map(|(at, _)| at)
    }

    /// The car has left, and has not arrived.
    pub fn is_driving(&self) -> bool {
        self.all.open.is_some() && self.drive.runs
    }

    /// The place where the car was before it left, or where it stands.
    pub(super) fn start(&self) -> Option<u32> {
        match &self.all.open {
            Some(open) if self.drive.runs => open.from,
            // Not decided yet.
            Some(_) => None,
            None => self.all.at(self.here()?),
        }
    }

    /// Learning ends at once, and the drive that goes on is forgotten. `true` when that
    /// is worth a write.
    pub fn stop(&mut self) -> bool {
        let had = self.all.open.take().is_some();
        let stood = self.all.rest.take().is_some();
        self.drive = Drive::default();
        had || stood
    }

    /// Follows the car. To be called about once a second.
    pub fn look(&mut self, look: &Look) -> Step {
        let mut step = Step::default();
        let at = look.at_s;
        let good = look.position.filter(GeoPoint::is_valid);
        let good = good.filter(|p| self.drive.track.take(*p, at));
        if let Some(point) = good {
            // In P only the drift of the GPS moves the car.
            let drift = look.in_park == Some(true) && self.drive.last.len() == POINTS;
            if !drift {
                self.drive.last.push_back(point);
                if self.drive.last.len() > POINTS {
                    self.drive.last.pop_front();
                }
            }
        }
        if self.all.open.is_some() && !self.drive.runs {
            self.take_up(look, good, &mut step);
            return step;
        }
        if let Some(point) = good {
            self.moved(look, point, &mut step);
        }
        if self.all.open.is_some() {
            self.goes_on(look, &mut step);
        }
        step
    }

    /// The drive in the file: does it go on after a short stop, or did it end?
    fn take_up(&mut self, look: &Look, good: Option<GeoPoint>, step: &mut Step) {
        let Some(point) = good else {
            return;
        };
        let first = *self.drive.resumed.get_or_insert(look.at_s);
        let Some(open) = self.all.open.clone() else {
            return;
        };
        if look.local_s.is_none() && look.at_s.saturating_sub(first) < CLOCK_S {
            return;
        }
        let gap = look.local_s.zip(open.seen).map(|(now, seen)| now - seen);
        let most = if open.in_park {
            SAME_SPOT_M
        } else {
            SAME_END_M
        };
        let same = open.last.distance_m(&point) <= most;
        let short = gap.is_some_and(|gap| (0..PARKED_S as i64).contains(&gap));
        if same && short {
            self.drive.runs = true;
            self.drive.saved_at = look.at_s;
            self.stands(point, look.at_s);
        } else {
            let end = if same { point } else { open.last };
            self.end(&open, end, open.seen, step);
            self.appears(look, point);
        }
    }

    fn stands(&mut self, at: GeoPoint, now: u64) {
        self.drive.stand = Some(Stand {
            at,
            since: now,
            seen: now,
            parked: false,
        });
    }

    /// The first point: is the car still where it was parked, or has it left already?
    fn appears(&mut self, look: &Look, point: GeoPoint) {
        self.stands(point, look.at_s);
        let left = |rest: &GeoPoint| {
            let far = rest.distance_m(&point);
            look.in_park != Some(true) && far > STANDS_M && far <= SAME_END_M
        };
        if let (Some(rest), Some(stand)) = (self.all.rest.filter(left), &mut self.drive.stand) {
            stand.at = rest;
            stand.parked = true;
        }
    }

    fn moved(&mut self, look: &Look, point: GeoPoint, step: &mut Step) {
        let now = look.at_s;
        let Some(stand) = &mut self.drive.stand else {
            self.appears(look, point);
            return;
        };
        let far = stand.at.distance_m(&point);
        if self.all.open.is_some() {
            let in_park = look.in_park == Some(true);
            if far > if in_park { DRIFTS_M } else { STANDS_M } {
                self.stands(point, now);
                self.drive.saved_in_park = false;
                // The end is the middle of where it stands, not of the way there.
                self.drive.last.clear();
                self.drive.last.push_back(point);
            }
            return;
        }
        if far <= STANDS_M {
            stand.seen = now;
            stand.parked |= look.in_park == Some(true)
                || (look.in_park.is_none() && now.saturating_sub(stand.since) >= WAITS_S);
        }
        if far <= LEFT_M || look.in_park == Some(true) {
            return;
        }
        let (from, left) = (*stand, stand.seen);
        // A drive that is first seen on the road has no start that one could learn.
        let from = if from.parked {
            Some(self.all.at_or_new(from.at))
        } else {
            self.all.at(from.at)
        };
        let ago = i64::try_from(now.saturating_sub(left)).unwrap_or(0);
        self.all.open = Some(Open {
            from,
            left: look.local_s.map(|local| local - ago),
            last: point,
            seen: look.local_s,
            in_park: false,
            cells: Vec::new(),
            asked: std::mem::take(&mut self.drive.asked),
        });
        self.drive.runs = true;
        self.drive.left_at = Some(left);
        self.drive.saved_at = now;
        self.stands(point, now);
        step.save = true;
    }

    fn goes_on(&mut self, look: &Look, step: &mut Step) {
        let now = look.at_s;
        let drive = &mut self.drive;
        let (Some(open), Some(stand)) = (&mut self.all.open, drive.stand) else {
            return;
        };
        let here = drive.track.good.map_or(open.last, |(at, _)| at);
        let square = cell(here);
        if open.cells.last() != Some(&square)
            && open.cells.len() < CELLS
            && !open.cells.contains(&square)
        {
            open.cells.push(square);
        }
        let ago = |at: u64| i64::try_from(now.saturating_sub(at)).unwrap_or(0);
        if open.left.is_none()
            && let (Some(local), Some(left)) = (look.local_s, drive.left_at)
        {
            open.left = Some(local - ago(left));
        }
        let end = median(&drive.last).unwrap_or(here);
        open.last = end;
        open.seen = look.local_s.map(|local| local - ago(stand.since));
        open.in_park = look.in_park == Some(true);

        let stood = now.saturating_sub(stand.since);
        let over = match look.in_park {
            Some(true) => stood >= PARKED_S,
            Some(false) => false,
            None => stood >= STOOD_S,
        };
        if over {
            let open = open.clone();
            self.end(&open, end, open.seen, step);
            self.stands(end, now);
            if let Some(stand) = &mut self.drive.stand {
                stand.parked = true;
            }
            return;
        }
        // The power may go any moment in P.
        let parks = look.in_park == Some(true) && !drive.saved_in_park && stood >= 2;
        let moves = stood < SAVE_S;
        if parks || (moves && now.saturating_sub(drive.saved_at) >= SAVE_S) {
            drive.saved_at = now;
            drive.saved_in_park = parks;
            step.save = true;
        }
    }

    fn end(&mut self, open: &Open, at: GeoPoint, arrived: Option<i64>, step: &mut Step) {
        self.all.open = None;
        self.all.rest = Some(at);
        self.all.arrive(open, at, arrived);
        let track = std::mem::take(&mut self.drive.track);
        self.drive = Drive {
            track,
            ..Drive::default()
        };
        *step = Step {
            save: true,
            ended: true,
        };
    }
}
