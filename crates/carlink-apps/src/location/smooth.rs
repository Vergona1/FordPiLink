//! Turns the car's position reports into a position for any moment.
//!
//! A report comes every 0.6 s and is about 0.8 s old by then, so the marker would
//! jump along behind the car. The [`Smoother`] moves the last position on with the
//! wheel speed and the turn rate and corrects it a little with each report.
//!
//! Two small Kalman filters: heading with turn rate, measured by the GPS course;
//! and the position, moved by the wheels, measured by the GPS position. There is
//! no clock in here: all times are GPS times on the scale of [`Epoch::gps_ms`].

use std::collections::VecDeque;

use carlink_core::nav::GeoPoint;
use carlink_core::vehicle::{Epoch, GeoFix};

/// Metres driven per metre counted by the wheels (measured on the truck).
const WHEEL_SCALE: f64 = 1.007;
/// How fast the turn rate changes, rad/s per root second.
const TURN_NOISE: f64 = 0.35;
/// Error of the GPS course, radians, and its part that grows at low speed (m/s).
const COURSE_ERROR: f64 = 0.008_727;
const COURSE_ERROR_SLOW: f64 = 0.15;
/// Below this speed (m/s) the course is noise.
const MIN_COURSE_MPS: f64 = 1.5;
/// Below this speed (m/s) the car does not turn.
const MIN_TURN_MPS: f64 = 0.5;
/// Fastest turn, rad/s.
const MAX_TURN: f64 = 1.0;
/// A turn dies away with this time constant (s) when nothing measures it.
const TURN_FADE_S: f64 = 2.0;
/// Variance of a heading just taken from the course, and of a turn rate of zero.
const HEADING_VAR: f64 = 0.01;
const TURN_VAR: f64 = 0.01;
/// Error of dead reckoning: metres per root second, and part of the way.
const DRIFT_M: f64 = 0.35;
const DRIFT_OF_WAY: f64 = 0.01;
/// Variance of one GPS position, m².
const FIX_VAR: f64 = 1.0;
/// A position is a jump when its squared error is above this many variances
/// (0.1 % of good ones are).
const JUMP_GATE: f64 = 13.8;
/// This many jumps in a row are the truth.
const JUMPS_BELIEVED: u32 = 5;
/// The car stands when the wheels, or GPS where there are none, show less (m/s).
const STILL_WHEEL_MPS: f64 = 0.05;
const STILL_GPS_MPS: f64 = 0.5;
/// How far (m) the reports may wander from the position of a standing car.
const STILL_LEASH_M: f64 = 20.0;
/// Largest variance collected while standing, m².
const STILL_MAX_VAR: f64 = 9.0;
/// The position goes on for this long (s) on wheel speeds alone.
const MAX_WITHOUT_FIX_S: f64 = 20.0;
/// The position goes on for this long (s) without any report.
const MAX_WITHOUT_REPORT_S: f64 = 5.0;
/// After this long (s) without a position the next one is not called a jump.
const TRUST_WITHOUT_FIX_S: f64 = 5.0;
/// Speeds kept, and used to tell the acceleration, seconds.
const KEEP_SPEEDS_S: f64 = 5.0;
const ACCELERATION_OVER_S: f64 = 0.5;
/// The acceleration fades out within this time (s) after the last speed.
const ACCELERATE_FOR_S: f64 = 0.5;
/// Longest step of the dead reckoning, seconds.
const STEP_S: f64 = 0.1;

/// The position at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Smoothed {
    /// Where the car is.
    pub point: GeoPoint,
    /// Speed over ground, m/s; `None` when the car reports none.
    pub speed_mps: Option<f64>,
    /// Direction of travel, degrees true, 0..360; that of the last move while
    /// standing, `None` before the first one.
    pub heading_deg: Option<f64>,
    /// Altitude of the last report, metres.
    pub altitude_m: Option<f32>,
    /// Accuracy of the last report, metres, when the car gave one.
    pub accuracy_m: Option<f32>,
    /// Way driven since then on wheel speeds alone, metres; 0 while each report
    /// has a position.
    pub blind_m: f64,
}

/// Predicts the position between and after the reports.
#[derive(Debug, Default)]
pub struct Smoother {
    track: Option<Track>,
    speeds: Speeds,
}

/// The state at the time of the last report.
#[derive(Debug, Clone)]
struct Track {
    /// Seconds.
    at: f64,
    point: GeoPoint,
    /// Variance of the position, m².
    var: f64,
    /// Radians, clockwise from north.
    heading: Option<f64>,
    /// Radians per second.
    turn: f64,
    /// Variance of the heading, covariance, variance of the turn rate.
    turn_var: [f64; 3],
    still: bool,
    jumps: u32,
    /// The last report with a position, and its time.
    fix: GeoFix,
    fix_at: f64,
    /// Way driven since then, up to the last report, metres.
    blind_m: f64,
}

impl Smoother {
    /// Without a position until the first report.
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes one report. Reports older than the last one are ignored.
    pub fn update(&mut self, epoch: &Epoch) {
        let at = seconds(epoch.gps_ms);
        if let Some(track) = &self.track {
            let step = at - track.at;
            if step.abs() > MAX_WITHOUT_REPORT_S {
                // A long gap, or the GPS time itself jumped: begin again.
                self.speeds = Speeds::default();
            } else if step <= 0.0 {
                return;
            }
        }
        self.speeds.add(epoch, at);
        let course = epoch
            .course_deg
            .map(|c| f64::from(c).to_radians())
            .filter(|_| {
                self.speeds
                    .at(at)
                    .is_none_or(|speed| speed > MIN_COURSE_MPS)
            });
        let before = self.track.take();
        let heading_before = before.as_ref().and_then(|t| t.heading);
        self.track = match before {
            Some(mut track)
                if (at - track.at).abs() <= MAX_WITHOUT_REPORT_S
                    && at - track.fix_at <= MAX_WITHOUT_FIX_S =>
            {
                track.step(epoch, at, course, &self.speeds);
                Some(track)
            }
            _ => epoch
                .position
                .map(|fix| Track::start(fix, at, course.or(heading_before))),
        };
    }

    /// The position at the GPS time `gps_ms`. `None` before the first position,
    /// and when the last one is too long ago.
    pub fn predict(&self, gps_ms: u64) -> Option<Smoothed> {
        let track = self.track.as_ref()?;
        let at = seconds(gps_ms).max(track.at);
        if at - track.at > MAX_WITHOUT_REPORT_S || at - track.fix_at > MAX_WITHOUT_FIX_S {
            return None;
        }
        let (point, heading, speed) = if track.still {
            (track.point, track.heading, Some(0.0))
        } else {
            let (point, heading) = track.moved(at, &self.speeds);
            (point, heading, self.speeds.at(at))
        };
        Some(Smoothed {
            point,
            speed_mps: speed,
            heading_deg: heading.map(|h| h.to_degrees().rem_euclid(360.0)),
            altitude_m: track.fix.altitude_m,
            accuracy_m: track.fix.accuracy_m,
            blind_m: track.blind_m,
        })
    }
}

impl Track {
    fn start(fix: GeoFix, at: f64, heading: Option<f64>) -> Self {
        Self {
            at,
            point: fix.point,
            var: 4.0 * FIX_VAR,
            heading,
            turn: 0.0,
            turn_var: [HEADING_VAR, 0.0, TURN_VAR],
            still: false,
            jumps: 0,
            fix,
            fix_at: at,
            blind_m: 0.0,
        }
    }

    /// Moves on to the time of a report and corrects the state with it.
    fn step(&mut self, epoch: &Epoch, at: f64, course: Option<f64>, speeds: &Speeds) {
        let dt = at - self.at;
        let (point, heading) = self.moved(at, speeds);
        // Without speed or direction there is only the measured position.
        let reckoned = match speeds.at(at) {
            None => false,
            Some(speed) => heading.is_some() || speed < MIN_TURN_MPS,
        };
        let speed = speeds.at(at).unwrap_or(0.0);
        (self.at, self.point, self.heading) = (at, point, heading);
        self.var += DRIFT_M.powi(2) * dt + (DRIFT_OF_WAY * speed * dt).powi(2);
        self.still = is_still(epoch).unwrap_or(self.still);
        self.steer(course, speed, dt);

        let Some(fix) = epoch.position else {
            self.blind_m += speed * dt;
            return;
        };
        let hole = at - self.fix_at;
        (self.fix, self.fix_at, self.blind_m) = (fix, at, 0.0);
        let (east, north) = offset_m(self.point, fix.point);
        let far = east.hypot(north);
        let is_jump = if self.still {
            self.var = self.var.min(STILL_MAX_VAR);
            far > STILL_LEASH_M
        } else {
            far * far > JUMP_GATE * (self.var + FIX_VAR)
        };
        if !reckoned || (is_jump && hole > TRUST_WITHOUT_FIX_S) {
            self.place(fix.point);
        } else if is_jump {
            self.jumps += 1;
            if self.jumps >= JUMPS_BELIEVED {
                self.place(fix.point);
            }
        } else {
            self.jumps = 0;
            if !self.still {
                let gain = self.var / (self.var + FIX_VAR);
                self.point = shifted(self.point, gain * east, gain * north);
                self.var *= 1.0 - gain;
            }
        }
    }

    /// Takes the measured position as it is.
    fn place(&mut self, point: GeoPoint) {
        self.point = point;
        self.var = FIX_VAR;
        self.jumps = 0;
    }

    /// Corrects heading and turn rate with the course.
    fn steer(&mut self, course: Option<f64>, speed: f64, dt: f64) {
        let [h, c, t] = self.turn_var;
        let noise = TURN_NOISE.powi(2);
        let h = h + 2.0 * dt * c + dt * dt * t + noise * dt.powi(3) / 3.0;
        let c = c + dt * t + noise * dt * dt / 2.0;
        let t = t + noise * dt;
        if self.still {
            self.turn = 0.0;
            self.turn_var = [h, 0.0, TURN_VAR];
            return;
        }
        self.turn_var = [h, c, t];
        let Some(course) = course else {
            self.turn *= (-dt / TURN_FADE_S).exp();
            return;
        };
        let error = self.heading.map(|heading| half_turn(course - heading));
        match error {
            // No car turns this far between two reports: it went into reverse.
            Some(error) if error.abs() <= std::f64::consts::FRAC_PI_2 => {
                let measured = (COURSE_ERROR + COURSE_ERROR_SLOW / speed.max(1.0)).powi(2);
                let (gain, turn_gain) = (h / (h + measured), c / (h + measured));
                self.heading = Some(course - error + gain * error);
                self.turn = (self.turn + turn_gain * error).clamp(-MAX_TURN, MAX_TURN);
                self.turn_var = [(1.0 - gain) * h, (1.0 - gain) * c, t - turn_gain * c];
            }
            _ => {
                self.heading = Some(course);
                self.turn = 0.0;
                self.turn_var = [HEADING_VAR, 0.0, TURN_VAR];
            }
        }
    }

    /// Position and heading at `to`, by dead reckoning from the last report.
    fn moved(&self, to: f64, speeds: &Speeds) -> (GeoPoint, Option<f64>) {
        let Some(mut heading) = self.heading else {
            return (self.point, None);
        };
        let (mut east, mut north) = (0.0, 0.0);
        let mut at = self.at;
        while to - at > 1e-6 {
            let dt = STEP_S.min(to - at);
            let speed = speeds.at(at + dt / 2.0).unwrap_or(0.0);
            let turn = if speed < MIN_TURN_MPS {
                0.0
            } else {
                self.turn * (-(at - self.at) / TURN_FADE_S).exp()
            };
            let middle = heading + turn * dt / 2.0;
            east += speed * dt * middle.sin();
            north += speed * dt * middle.cos();
            heading += turn * dt;
            at += dt;
        }
        (shifted(self.point, east, north), Some(heading))
    }
}

/// The speeds of the last seconds, scaled to speed over ground.
#[derive(Debug, Default)]
struct Speeds(VecDeque<(f64, f64)>);

impl Speeds {
    /// Takes the wheel speeds of a report, or its GPS speed when it has none.
    fn add(&mut self, epoch: &Epoch, at: f64) {
        for sample in &epoch.wheel {
            let speed = f64::from(sample.speed_mps) * WHEEL_SCALE;
            self.push(seconds(sample.gps_ms), speed);
        }
        if epoch.wheel.is_empty()
            && let Some(speed) = epoch.gps_speed_mps
        {
            self.push(at, f64::from(speed));
        }
        while self.0.front().is_some_and(|(t, _)| at - t > KEEP_SPEEDS_S) {
            self.0.pop_front();
        }
    }

    /// Adds a speed in place of those at or after its time: the end of a report
    /// at rest can be empty slots, which the next report fills.
    fn push(&mut self, at: f64, speed: f64) {
        while self.0.back().is_some_and(|(t, _)| *t >= at) {
            self.0.pop_back();
        }
        self.0.push_back((at, speed));
    }

    /// The speed at a time; after the last one it follows the acceleration for a
    /// moment. `None` without any speed.
    fn at(&self, at: f64) -> Option<f64> {
        let (last_at, last) = *self.0.back()?;
        if at >= last_at {
            let base = self
                .0
                .iter()
                .rev()
                .find(|(t, _)| last_at - t >= ACCELERATION_OVER_S - 0.01)
                .or(self.0.front())?;
            let over = last_at - base.0;
            let acceleration = if over > 0.2 {
                (last - base.1) / over
            } else {
                0.0
            };
            let ahead = (at - last_at).min(ACCELERATE_FOR_S);
            return Some((last + acceleration * (ahead - ahead * ahead)).max(0.0));
        }
        let after = self.0.partition_point(|(t, _)| *t <= at);
        let (t1, v1) = *self.0.get(after)?;
        let Some((t0, v0)) = after.checked_sub(1).and_then(|i| self.0.get(i)) else {
            return Some(v1);
        };
        Some(v0 + (v1 - v0) * (at - t0) / (t1 - t0).max(1e-3))
    }
}

/// Whether the car stands, or `None` when the report has no speed.
fn is_still(epoch: &Epoch) -> Option<bool> {
    let gps = epoch.gps_speed_mps.map(f64::from);
    if epoch.wheel.is_empty() {
        return gps.map(|v| v < STILL_GPS_MPS);
    }
    let wheels_stand = epoch
        .wheel
        .iter()
        .rev()
        .take(4)
        .all(|w| f64::from(w.speed_mps) < STILL_WHEEL_MPS);
    Some(wheels_stand && gps.is_none_or(|v| v < STILL_GPS_MPS))
}

fn seconds(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

/// An angle in radians as -π..π.
fn half_turn(angle: f64) -> f64 {
    use std::f64::consts::{PI, TAU};
    (angle + PI).rem_euclid(TAU) - PI
}

/// Metres per degree of latitude.
const DEGREE_M: f64 = GeoPoint::EARTH_RADIUS_M * std::f64::consts::PI / 180.0;

/// Metres per degree of longitude; never zero, also not at a pole.
fn lon_degree_m(lat: f64) -> f64 {
    DEGREE_M * lat.to_radians().cos().max(1e-6)
}

/// Metres east and north from `a` to `b`, for short ways.
fn offset_m(a: GeoPoint, b: GeoPoint) -> (f64, f64) {
    let lon = (b.lon - a.lon + 180.0).rem_euclid(360.0) - 180.0;
    (lon * lon_degree_m(a.lat), (b.lat - a.lat) * DEGREE_M)
}

/// The point some metres east and north of `a`.
fn shifted(a: GeoPoint, east: f64, north: f64) -> GeoPoint {
    if east == 0.0 && north == 0.0 {
        return a;
    }
    let lon = a.lon + east / lon_degree_m(a.lat);
    GeoPoint::new(
        (a.lat + north / DEGREE_M).clamp(-90.0, 90.0),
        (lon + 180.0).rem_euclid(360.0) - 180.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::time::Stamp;
    use carlink_core::vehicle::{DataSource, FixQuality, WheelSample};

    /// Open water; the tracks are made up.
    const ORIGIN: GeoPoint = GeoPoint::new(10.0, -140.0);
    const START_MS: u64 = 1_789_948_800_000;
    /// Age of a report when it arrives.
    const LATE_S: f64 = 0.8;

    /// Wandering error of a good receiver, metres rms.
    const WANDER_M: f64 = 1.2;

    /// Repeatable noise.
    struct Noise(u64);

    impl Noise {
        fn uniform(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }

        fn gauss(&mut self, sigma: f64) -> f64 {
            let radius = (-2.0 * (1.0 - self.uniform()).ln()).sqrt();
            sigma * radius * (std::f64::consts::TAU * self.uniform()).cos()
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct Truth {
        east: f64,
        north: f64,
        heading: f64,
        speed: f64,
    }

    /// One truth per 10 ms. A leg is seconds, m/s² and rad/s.
    fn drive(speed: f64, legs: &[(f64, f64, f64)]) -> Vec<Truth> {
        let mut now = Truth {
            east: 0.0,
            north: 0.0,
            heading: 0.0,
            speed,
        };
        let mut track = vec![now];
        for (duration, acceleration, turn) in legs {
            for _ in 0..(duration * 100.0).round() as usize {
                now.speed = (now.speed + acceleration * 0.01).max(0.0);
                if now.speed > 0.1 {
                    now.heading += turn * 0.01;
                }
                now.east += now.speed * 0.01 * now.heading.sin();
                now.north += now.speed * 0.01 * now.heading.cos();
                track.push(now);
            }
        }
        track
    }

    fn at(track: &[Truth], t: f64) -> Truth {
        track[((t * 100.0).round().max(0.0) as usize).min(track.len() - 1)]
    }

    fn gps_ms(t: f64) -> u64 {
        START_MS + (t * 1000.0).round() as u64
    }

    /// The report of a car at `t`, with an error of its position.
    fn report(track: &[Truth], t: f64, error: (f64, f64)) -> Epoch {
        let now = at(track, t);
        let mut wheel: Vec<WheelSample> = (0..10)
            .map(|i| {
                let t = t + f64::from(i) * 0.1;
                let speed = if i < 6 { at(track, t).speed } else { 0.0 };
                WheelSample {
                    gps_ms: gps_ms(t),
                    speed_mps: (speed / WHEEL_SCALE) as f32,
                }
            })
            .collect();
        if let Some(last) = wheel.iter().rposition(|w| w.speed_mps != 0.0) {
            wheel.truncate(last + 1);
        }
        let point = shifted(ORIGIN, now.east + error.0, now.north + error.1);
        Epoch {
            source: DataSource::Iap2Location,
            arrived: Stamp::new(0, 0),
            gps_ms: gps_ms(t),
            position: Some(GeoFix::new(point, FixQuality::Gps)),
            course_deg: (now.speed > 0.5)
                .then(|| now.heading.to_degrees().rem_euclid(360.0) as f32),
            gps_speed_mps: Some(now.speed as f32),
            wheel,
        }
    }

    /// Reports every 0.56 to 0.64 s with noise and, over tens of seconds, a
    /// wandering error of `wander` metres rms. No filter can see the latter.
    fn reports(track: &[Truth], seed: u64, wander: f64) -> Vec<Epoch> {
        let mut noise = Noise(0x9E37_79B9_7F4A_7C15 ^ (seed << 20));
        let keep = (-0.6f64 / 20.0).exp();
        let push = wander * (1.0 - keep * keep).sqrt();
        let (mut east, mut north) = (0.0, 0.0);
        let mut out = Vec::new();
        let mut t = 0.0;
        while t < (track.len() - 1) as f64 / 100.0 {
            east = east * keep + noise.gauss(push);
            north = north * keep + noise.gauss(push);
            let error = (east + noise.gauss(0.4), north + noise.gauss(0.4));
            let mut epoch = report(track, t, error);
            epoch.course_deg = epoch
                .course_deg
                .map(|c| (f64::from(c) + noise.gauss(0.4)).rem_euclid(360.0) as f32);
            epoch.gps_speed_mps = epoch
                .gps_speed_mps
                .map(|v| (f64::from(v) + noise.gauss(0.05)).max(0.0) as f32);
            out.push(epoch);
            t += 0.56 + 0.08 * noise.uniform();
        }
        out
    }

    #[derive(Debug, Default)]
    struct Errors {
        /// Sideways, largest, metres.
        side: f64,
        /// Along the road, largest, metres.
        along: f64,
        /// Step between two positions against the true step, rms, metres.
        step: f64,
    }

    /// Asks for a position twice a second, as the feed does, with the reports that
    /// have arrived by then.
    fn replay(track: &[Truth], reports: &[Epoch]) -> (Vec<(f64, Smoothed)>, Errors) {
        let mut smoother = Smoother::new();
        let mut waiting = reports.iter().peekable();
        let mut out = Vec::new();
        let mut errors = Errors::default();
        let mut before: Option<(Truth, (f64, f64))> = None;
        let mut steps = Vec::new();
        let end = (track.len() - 1) as f64 / 100.0;
        let mut t = LATE_S;
        while t < end {
            while let Some(e) =
                waiting.next_if(|e| e.gps_ms + (LATE_S * 1000.0) as u64 <= gps_ms(t))
            {
                smoother.update(e);
            }
            let got = smoother.predict(gps_ms(t)).expect("a position");
            out.push((t, got));
            if t > 5.0 {
                let truth = at(track, t);
                let is = offset_m(ORIGIN, got.point);
                let (dx, dy) = (is.0 - truth.east, is.1 - truth.north);
                let (sin, cos) = truth.heading.sin_cos();
                errors.side = errors.side.max((dx * cos - dy * sin).abs());
                errors.along = errors.along.max((dx * sin + dy * cos).abs());
                if let Some((last, was)) = before {
                    let real = (truth.east - last.east).hypot(truth.north - last.north);
                    steps.push((is.0 - was.0).hypot(is.1 - was.1) - real);
                }
                before = Some((truth, is));
            }
            t += 0.5;
        }
        errors.step = (steps.iter().map(|s| s * s).sum::<f64>() / steps.len() as f64).sqrt();
        (out, errors)
    }

    /// The errors with twenty different noises.
    fn runs(track: &[Truth], wander: f64, change: impl Fn(&mut Vec<Epoch>)) -> Vec<Errors> {
        (1..=20)
            .map(|seed| {
                let mut list = reports(track, seed, wander);
                change(&mut list);
                replay(track, &list).1
            })
            .collect()
    }

    /// The worst of each error.
    fn worst(runs: &[Errors]) -> Errors {
        runs.iter().fold(Errors::default(), |w, e| Errors {
            side: w.side.max(e.side),
            along: w.along.max(e.along),
            step: w.step.max(e.step),
        })
    }

    fn median_side(runs: &[Errors]) -> f64 {
        let mut sides: Vec<f64> = runs.iter().map(|e| e.side).collect();
        sides.sort_by(f64::total_cmp);
        sides[sides.len() / 2]
    }

    const STRAIGHT: &[(f64, f64, f64)] = &[(60.0, 0.0, 0.0)];
    const TURN: &[(f64, f64, f64)] = &[
        (20.0, 0.0, 0.0),
        (4.0, -1.75, 0.0),
        (std::f64::consts::PI, 0.0, 0.5),
        (5.0, 1.75, 0.0),
        (20.0, 0.0, 0.0),
    ];

    #[test]
    fn a_straight_road_is_even() {
        let e = worst(&runs(&drive(30.0, STRAIGHT), WANDER_M, |_| {}));
        assert!(e.step < 0.4 && e.along < 5.0, "{e:?}");
    }

    /// The last report is up to 1.4 s old, so the first bend of a turn cannot be
    /// seen: at 5 m/s and 0.5 rad/s that alone is up to 2.4 m to the side.
    #[test]
    fn a_right_angle_turn_stays_on_the_road() {
        let track = drive(12.0, TURN);
        let quiet = runs(&track, 0.0, |_| {});
        assert!(median_side(&quiet) < 2.0, "{quiet:?}");
        assert!(worst(&quiet).side < 2.5, "{quiet:?}");
        let e = worst(&runs(&track, WANDER_M, |_| {}));
        assert!(e.step < 0.4 && e.side < 5.0, "{e:?}");
    }

    #[test]
    fn a_roundabout_stays_a_circle() {
        let track = drive(8.0, &[(10.0, 0.0, 0.0), (12.0, 0.0, 0.5), (10.0, 0.0, 0.0)]);
        let e = worst(&runs(&track, 0.0, |_| {}));
        assert!(e.side < 4.5, "{e:?}");
        let e = worst(&runs(&track, WANDER_M, |_| {}));
        assert!(e.step < 0.4 && e.side < 7.0, "{e:?}");
    }

    #[test]
    fn hard_braking_does_not_overshoot() {
        let legs = [(20.0, 0.0, 0.0), (3.2, -8.0, 0.0), (20.0, 0.0, 0.0)];
        let e = worst(&runs(&drive(25.0, &legs), WANDER_M, |_| {}));
        assert!(e.step < 0.4 && e.along < 5.0, "{e:?}");
    }

    #[test]
    fn a_standing_car_does_not_move() {
        let legs = [
            (20.0, 0.0, 0.0),
            (4.0, -3.0, 0.0),
            (60.0, 0.0, 0.0),
            (5.0, 2.4, 0.0),
            (20.0, 0.0, 0.0),
        ];
        let track = drive(12.0, &legs);
        for seed in 1..=20 {
            let (out, e) = replay(&track, &reports(&track, seed, WANDER_M));
            assert!(e.step < 0.4, "{e:?}");
            let standing: Vec<_> = out
                .iter()
                .filter(|(t, _)| (30.0..80.0).contains(t))
                .map(|(_, s)| *s)
                .collect();
            assert_eq!(standing.len(), 100);
            for s in &standing {
                assert_eq!(s.point, standing[0].point);
                assert_eq!(s.speed_mps, Some(0.0));
                assert_eq!(s.heading_deg, standing[0].heading_deg);
            }
        }
    }

    #[test]
    fn empty_slots_of_a_standing_car_give_way_to_the_next_report() {
        let track = drive(0.0, &[(2.0, 0.0, 0.0)]);
        let mut speeds = Speeds::default();
        let rest = report(&track, 0.0, (0.0, 0.0));
        assert_eq!(rest.wheel.len(), 10, "zeros up to 0.9 s");
        speeds.add(&rest, seconds(gps_ms(0.0)));
        let off = report(&drive(2.0, &[(2.0, 0.0, 0.0)]), 0.6, (0.0, 0.0));
        speeds.add(&off, seconds(gps_ms(0.6)));
        assert!(speeds.0.iter().is_sorted_by(|a, b| a.0 < b.0));
        for t in [0.65, 0.85, 1.05] {
            let speed = speeds.at(seconds(gps_ms(t))).unwrap();
            assert!((speed - 2.0).abs() < 1e-3, "{speed} at {t}");
        }
    }

    #[test]
    fn a_short_jump_is_ignored() {
        let e = worst(&runs(&drive(20.0, STRAIGHT), WANDER_M, |list| {
            for epoch in list.iter_mut() {
                if (30_000..31_500).contains(&(epoch.gps_ms - START_MS)) {
                    let fix = epoch.position.as_mut().unwrap();
                    fix.point = shifted(fix.point, 60.0, 0.0);
                }
            }
        }));
        assert!(e.step < 0.4 && e.side < 5.0, "{e:?}");
    }

    #[test]
    fn a_lasting_jump_is_believed_at_the_fifth_report() {
        for speed in [0.0, 20.0] {
            let track = drive(speed, STRAIGHT);
            let mut s = Smoother::new();
            for i in 0..10 {
                s.update(&report(&track, f64::from(i) * 0.6, (0.0, 0.0)));
            }
            for i in 10..15 {
                let t = f64::from(i) * 0.6;
                s.update(&report(&track, t, (60.0, 0.0)));
                let (east, _) = offset_m(ORIGIN, s.predict(gps_ms(t)).unwrap().point);
                let expected = if i < 14 { 0.0 } else { 60.0 };
                assert!((east - expected).abs() < 0.5, "report {i}: {east}");
            }
        }
    }

    #[test]
    fn three_seconds_without_reports_are_bridged() {
        let e = worst(&runs(&drive(30.0, STRAIGHT), WANDER_M, |list| {
            list.retain(|e| !(30_000..33_000).contains(&(e.gps_ms - START_MS)));
        }));
        assert!(e.step < 0.4 && e.along < 5.0 && e.side < 10.0, "{e:?}");
    }

    #[test]
    fn wheels_carry_the_position_for_twenty_seconds() {
        let track = drive(20.0, &[(10.0, 0.0, 0.0), (30.0, 0.5, 0.0)]);
        let mut s = Smoother::new();
        let mut last_fix = 0.0;
        for i in 0..60 {
            let t = f64::from(i) * 0.6;
            let mut epoch = report(&track, t, (0.0, 0.0));
            if i > 10 {
                epoch.position = None;
                epoch.course_deg = None;
                epoch.gps_speed_mps = None;
            } else {
                last_fix = t;
            }
            s.update(&epoch);
            let got = s.predict(gps_ms(t));
            assert_eq!(got.is_some(), t - last_fix <= 20.0, "at {t}");
            if let Some(got) = got {
                let (_, north) = offset_m(ORIGIN, got.point);
                assert!((north - at(&track, t).north).abs() < 5.0, "at {t}");
            }
        }
    }

    #[test]
    fn the_first_position_after_a_long_hole_is_believed() {
        let track = drive(20.0, STRAIGHT);
        let mut s = Smoother::new();
        for i in 0..30 {
            let mut epoch = report(&track, f64::from(i) * 0.6, (0.0, 0.0));
            if i > 10 {
                epoch.position = None;
            }
            s.update(&epoch);
        }
        s.update(&report(&track, 18.0, (60.0, 0.0)));
        let (east, _) = offset_m(ORIGIN, s.predict(gps_ms(18.0)).unwrap().point);
        assert!((east - 60.0).abs() < 0.5, "{east}");
    }

    #[test]
    fn without_reports_it_ends_after_five_seconds() {
        let track = drive(20.0, STRAIGHT);
        let mut s = Smoother::new();
        assert_eq!(s.predict(START_MS), None);
        s.update(&report(&track, 0.0, (0.0, 0.0)));
        s.update(&report(&track, 0.6, (0.0, 0.0)));
        assert!(s.predict(gps_ms(5.5)).is_some());
        assert_eq!(s.predict(gps_ms(5.7)), None);
        // the next report is a new beginning, wherever it is
        s.update(&report(&track, 10.0, (500.0, 0.0)));
        let (east, _) = offset_m(ORIGIN, s.predict(gps_ms(10.0)).unwrap().point);
        assert!((east - 500.0).abs() < 0.1, "{east}");
        // also when the GPS time was set back
        s.update(&report(&track, 1.0, (0.0, 0.0)));
        let (east, _) = offset_m(ORIGIN, s.predict(gps_ms(1.0)).unwrap().point);
        assert!(east.abs() < 0.1, "{east}");
    }

    #[test]
    fn an_old_report_changes_nothing() {
        let track = drive(20.0, STRAIGHT);
        let mut s = Smoother::new();
        s.update(&report(&track, 0.0, (0.0, 0.0)));
        s.update(&report(&track, 0.6, (0.0, 0.0)));
        let before = s.predict(gps_ms(1.0));
        s.update(&report(&track, 0.6, (5.0, 0.0)));
        s.update(&report(&track, 0.2, (5.0, 0.0)));
        assert_eq!(s.predict(gps_ms(1.0)), before);
    }

    #[test]
    fn reverse_gear_turns_the_direction_at_once() {
        let track = drive(3.0, STRAIGHT);
        let mut s = Smoother::new();
        for i in 0..10 {
            s.update(&report(&track, f64::from(i) * 0.6, (0.0, 0.0)));
        }
        let mut back = report(&track, 6.0, (0.0, 0.0));
        back.course_deg = Some(180.0);
        s.update(&back);
        let now = s.predict(gps_ms(6.0)).unwrap();
        let later = s.predict(gps_ms(7.0)).unwrap();
        assert!((now.heading_deg.unwrap() - 180.0).abs() < 1e-6);
        let (east, north) = offset_m(now.point, later.point);
        assert!((north + 3.0).abs() < 0.1 && east.abs() < 0.1);
    }

    #[test]
    fn a_receiver_without_wheel_speeds_works_once_a_second() {
        let track = drive(12.0, TURN);
        let list: Vec<Epoch> = (0..50)
            .map(|i| {
                let mut epoch = report(&track, f64::from(i), (0.0, 0.0));
                epoch.source = DataSource::Gpsd;
                epoch.wheel.clear();
                epoch
            })
            .collect();
        let (_, e) = replay(&track, &list);
        assert!(e.side < 5.0 && e.along < 5.0, "{e:?}");
    }

    #[test]
    fn without_speed_or_course_the_positions_are_taken_as_they_are() {
        let track = drive(30.0, STRAIGHT);
        for with_wheels in [true, false] {
            let mut s = Smoother::new();
            for i in 0..20 {
                let mut epoch = report(&track, f64::from(i), (0.0, 0.0));
                if !with_wheels {
                    epoch.wheel.clear();
                }
                epoch.gps_speed_mps = None;
                epoch.course_deg = None;
                s.update(&epoch);
                let got = s.predict(epoch.gps_ms).unwrap();
                assert_eq!(Some(got.point), epoch.position.map(|p| p.point));
                assert_eq!(got.heading_deg, None);
                assert_eq!(got.speed_mps.is_some(), with_wheels);
            }
        }
    }

    #[test]
    fn the_date_line_is_no_wall() {
        let a = GeoPoint::new(10.0, 179.999_99);
        let b = shifted(a, 100.0, 50.0);
        assert!(b.lon < -179.0 && b.is_valid());
        let (east, north) = offset_m(a, b);
        assert!((east - 100.0).abs() < 1e-3 && (north - 50.0).abs() < 1e-3);
    }
}
