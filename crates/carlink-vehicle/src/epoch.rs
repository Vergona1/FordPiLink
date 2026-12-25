//! Puts the parts of one position report back together.
//!
//! The car sends a report about every 0.6 s as `GGA`, `RMC` and `PASCD`, a few
//! milliseconds apart. A report is complete with its `PASCD`; when that does not
//! come, [`WAIT`] after its first part. A gpsd report arrives as separate readings
//! with one stamp and is always finished by the wait or by the next report.
//!
//! `GGA` and `PASCD` carry only a time of day. The date comes from `RMC`, else it
//! follows from the report before, else from the local clock.

use std::time::Duration;

use carlink_core::time::Stamp;
use carlink_core::vehicle::{
    DataSource, Epoch, GeoFix, VehicleReading, VehicleSample, WheelSample,
};

use crate::nmea::Sentence;

/// How long the rest of a report is waited for.
pub const WAIT: Duration = Duration::from_millis(50);

const DAY_MS: u64 = 86_400_000;

/// A report of which more parts may come.
#[derive(Debug)]
struct Open {
    source: DataSource,
    arrived: Stamp,
    /// The sentence types in it.
    kinds: Vec<&'static str>,
    /// Time of day of the position.
    day_ms: Option<u64>,
    /// Time of day of the wheel speeds.
    wheel_day_ms: Option<u64>,
    /// Time with its date.
    utc_ms: Option<u64>,
    position: Option<GeoFix>,
    course_deg: Option<f32>,
    heading_deg: Option<f32>,
    gps_speed_mps: Option<f32>,
    /// Time of day and speed.
    wheel: Vec<(u64, f32)>,
}

impl Open {
    fn new(source: DataSource, arrived: Stamp) -> Self {
        Self {
            source,
            arrived,
            kinds: Vec::new(),
            day_ms: None,
            wheel_day_ms: None,
            utc_ms: None,
            position: None,
            course_deg: None,
            heading_deg: None,
            gps_speed_mps: None,
            wheel: Vec::new(),
        }
    }

    fn has(&self, kind: &str) -> bool {
        self.kinds.contains(&kind)
    }

    /// Takes a value measured by GPS. The first position stays.
    fn add(&mut self, sample: &VehicleSample) {
        match sample {
            VehicleSample::Position(fix) => self.position = self.position.or(Some(*fix)),
            VehicleSample::SpeedMps(v) => self.gps_speed_mps = Some(*v),
            VehicleSample::HeadingDeg(v) => self.course_deg = Some(*v),
            VehicleSample::UtcUnixMs(v) => self.utc_ms = Some(*v),
            _ => {}
        }
    }
}

/// The reports of one source.
#[derive(Debug, Default)]
struct Assembler {
    open: Option<Open>,
    /// GPS time and arrival of the report before.
    last: Option<(u64, Stamp)>,
}

impl Assembler {
    fn is_due(&self, now: Stamp) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| open.arrived.age(now) >= WAIT)
    }

    fn finish(&mut self) -> Option<Epoch> {
        let open = self.open.take()?;
        let near = open.utc_ms.unwrap_or_else(|| match self.last {
            Some((gps_ms, arrived)) => gps_ms + arrived.age_ms(open.arrived),
            None => open.arrived.unix_ms,
        });
        // Without a fix the GPS time can stand still while the wheels go on.
        let day_ms = if open.position.is_some() {
            open.day_ms.or(open.wheel_day_ms)
        } else {
            open.wheel_day_ms.or(open.day_ms)
        };
        let gps_ms = match day_ms {
            Some(day_ms) => nearest_day(day_ms, near),
            None => open.utc_ms?,
        };
        // A sentence that came after the end of its report.
        if self.last.is_some_and(|(last, _)| last == gps_ms) {
            return None;
        }
        self.last = Some((gps_ms, open.arrived));
        Some(Epoch {
            source: open.source,
            arrived: open.arrived,
            gps_ms,
            position: open.position,
            course_deg: open.course_deg.or(open.heading_deg),
            gps_speed_mps: open.gps_speed_mps,
            wheel: open
                .wheel
                .into_iter()
                .map(|(day_ms, speed_mps)| WheelSample {
                    gps_ms: nearest_day(day_ms, gps_ms),
                    speed_mps,
                })
                .collect(),
        })
    }
}

/// The time of day `day_ms` on the date that brings it closest to `near`.
fn nearest_day(day_ms: u64, near: u64) -> u64 {
    let same_day = near - near % DAY_MS + day_ms;
    if same_day > near + DAY_MS / 2 {
        same_day.saturating_sub(DAY_MS)
    } else if same_day + DAY_MS / 2 < near {
        same_day + DAY_MS
    } else {
        same_day
    }
}

/// The open reports of the car and of gpsd.
#[derive(Debug)]
pub struct Reports {
    nmea: Assembler,
    gpsd: Assembler,
    /// Monotonic ms of the last car report with a position.
    car_fix_ms: Option<u64>,
    /// gpsd is heard when the car had no position for this long.
    stale_after_ms: u64,
}

impl Reports {
    /// Without any report. `stale_after_ms` as in the vehicle bus.
    pub fn new(stale_after_ms: u64) -> Self {
        Self {
            nmea: Assembler::default(),
            gpsd: Assembler::default(),
            car_fix_ms: None,
            stale_after_ms,
        }
    }

    /// Whether a report waits for its end.
    pub fn is_open(&self) -> bool {
        self.nmea.open.is_some() || self.gpsd.open.is_some()
    }

    /// Takes one NMEA sentence; returns the reports it finished.
    pub fn sentence(&mut self, read: &Sentence<'_>, source: DataSource, at: Stamp) -> Vec<Epoch> {
        let mut done = Vec::new();
        let kind = match read.kind {
            "GGA" => "GGA",
            "RMC" => "RMC",
            "PASCD" => "PASCD",
            "HDT" => {
                // Belongs to a report, but does not make one.
                if let (Some(open), Some(VehicleSample::HeadingDeg(v))) =
                    (&mut self.nmea.open, read.samples.first())
                {
                    open.heading_deg = Some(*v);
                }
                return done;
            }
            _ => return done,
        };
        // The same sentence again starts the next report.
        let next = |open: &Open| open.has(kind) || open.source != source;
        if self.nmea.open.as_ref().is_some_and(next) {
            done.extend(self.finish_nmea());
        }
        let open = self.nmea.open.get_or_insert_with(|| Open::new(source, at));
        open.kinds.push(kind);
        if kind == "PASCD" {
            open.wheel_day_ms = read.day_ms;
            open.wheel.clone_from(&read.wheel);
        } else {
            // Time and position of the GGA win, whatever came before.
            if kind == "GGA" {
                open.day_ms = read.day_ms.or(open.day_ms);
                open.position = None;
            } else if !open.has("GGA") {
                open.day_ms = read.day_ms.or(open.day_ms);
            }
            read.samples.iter().for_each(|s| open.add(s));
        }
        if kind == "PASCD" && (open.has("GGA") || open.has("RMC")) {
            done.extend(self.finish_nmea());
        }
        done
    }

    /// Takes one reading of the sources; only gpsd reports positions there.
    pub fn reading(&mut self, reading: &VehicleReading) -> Vec<Epoch> {
        if reading.source != DataSource::Gpsd {
            return Vec::new();
        }
        let next = |open: &Open| open.arrived != reading.at;
        let done = if self.gpsd.open.as_ref().is_some_and(next) {
            self.finish_gpsd()
        } else {
            None
        };
        self.gpsd
            .open
            .get_or_insert_with(|| Open::new(reading.source, reading.at))
            .add(&reading.sample);
        done.into_iter().collect()
    }

    /// Finishes the reports that have waited for [`WAIT`].
    pub fn finish_due(&mut self, now: Stamp) -> Vec<Epoch> {
        let mut done = Vec::new();
        if self.nmea.is_due(now) {
            done.extend(self.finish_nmea());
        }
        if self.gpsd.is_due(now) {
            done.extend(self.finish_gpsd());
        }
        done
    }

    fn finish_nmea(&mut self) -> Option<Epoch> {
        let epoch = self.nmea.finish()?;
        if epoch.position.is_some() {
            self.car_fix_ms = Some(epoch.arrived.mono_ms);
        }
        Some(epoch)
    }

    /// The gpsd report, unless the car itself has a position: gpsd may only be
    /// repeating the car, and two sources would make the position jump.
    fn finish_gpsd(&mut self) -> Option<Epoch> {
        let epoch = self.gpsd.finish()?;
        let car_has_one = self
            .car_fix_ms
            .is_some_and(|at| epoch.arrived.mono_ms.saturating_sub(at) <= self.stale_after_ms);
        (epoch.position.is_some() && !car_has_one).then_some(epoch)
    }

    /// The source is gone: its open report and its date are void.
    pub fn forget(&mut self, source: DataSource) {
        match source {
            DataSource::Iap2Location | DataSource::Iap2VehicleStatus => {
                self.nmea = Assembler::default();
                self.car_fix_ms = None;
            }
            DataSource::Gpsd => self.gpsd = Assembler::default(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nmea;
    use carlink_core::nav::GeoPoint;
    use carlink_core::vehicle::FixQuality;

    const CAR: DataSource = DataSource::Iap2Location;
    /// 2026-09-21T00:00:00Z
    const DAY: u64 = 1_789_948_800_000;

    fn feed(reports: &mut Reports, mono_ms: u64, body: &str) -> Vec<Epoch> {
        let sum = body.bytes().fold(0u8, |a, b| a ^ b);
        let sentence = format!("${body}*{sum:02X}");
        // The local clock is hours off, but shows the right date.
        let at = Stamp::new(mono_ms, DAY + 20 * 3_600_000 + mono_ms);
        reports.sentence(&nmea::read(&sentence).unwrap(), CAR, at)
    }

    fn gga(time: &str) -> String {
        format!("GPGGA,{time},4851.402000,N,00221.102000,E,1,30,0.5,35.0,M,,M,,")
    }

    fn at(mono_ms: u64) -> Stamp {
        Stamp::new(mono_ms, 0)
    }

    #[test]
    fn the_date_carries_over_midnight() {
        let mut r = Reports::new(5_000);
        assert!(feed(&mut r, 0, &gga("235959.80")).is_empty());
        let rmc = "GPRMC,235959.80,A,,,,,58.3,071.6,210926,,,A";
        assert!(feed(&mut r, 1, rmc).is_empty());
        let pascd = "PASCD,86399.809,C,D,0,3,0.00,30.0,0.30,30.1,0.60,0.000";
        let done = feed(&mut r, 2, pascd);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].gps_ms, DAY + DAY_MS - 200);
        let wheel: Vec<u64> = done[0].wheel.iter().map(|w| w.gps_ms).collect();
        assert_eq!(wheel, [DAY + DAY_MS - 191, DAY + DAY_MS + 109]);
        // the next report has no date of its own
        feed(&mut r, 600, &gga("000000.40"));
        let done = feed(&mut r, 601, "PASCD,0.409,C,D,0,1,0.00,30.0");
        assert_eq!(done[0].gps_ms, DAY + DAY_MS + 400);
    }

    #[test]
    fn the_first_date_comes_from_the_local_clock() {
        let mut r = Reports::new(5_000);
        feed(&mut r, 0, &gga("120000.00"));
        assert_eq!(r.finish_due(at(50))[0].gps_ms, DAY + DAY_MS / 2);
        assert_eq!(nearest_day(DAY_MS - 5, DAY + 5), DAY - 5);
        assert_eq!(nearest_day(5, DAY - 5), DAY + 5);
        assert_eq!(nearest_day(DAY_MS - 5, 5), 0, "no time before 1970");
    }

    #[test]
    fn a_missing_end_is_waited_for_and_then_given_up() {
        let mut r = Reports::new(5_000);
        feed(&mut r, 100, &gga("120000.00"));
        assert!(r.is_open());
        assert!(r.finish_due(at(149)).is_empty());
        assert_eq!(r.finish_due(at(150)).len(), 1);
        assert!(!r.is_open());
        // without the timer the next report ends it
        feed(&mut r, 700, &gga("120000.60"));
        assert_eq!(feed(&mut r, 1_300, &gga("120001.20")).len(), 1);
    }

    #[test]
    fn without_a_fix_the_wheel_speeds_still_come() {
        let mut r = Reports::new(5_000);
        feed(&mut r, 0, "GPGGA,120000.00,,,,,0,00,99.9,,,,,,");
        let done = feed(&mut r, 1, "PASCD,43200.009,C,D,0,1,0.00,30.0");
        assert_eq!(done[0].position, None);
        assert_eq!(done[0].wheel.len(), 1);
        // no other sentence at all
        assert!(feed(&mut r, 600, "PASCD,43200.609,C,D,0,1,0.00,30.0").is_empty());
        let done = r.finish_due(at(650));
        assert_eq!((done.len(), done[0].wheel.len()), (1, 1));
    }

    #[test]
    fn a_gps_time_that_stands_still_without_a_fix_loses_no_wheel_speeds() {
        let mut r = Reports::new(5_000);
        for i in 0..3u64 {
            feed(&mut r, i * 600, "GPGGA,120000.00,,,,,0,00,99.9,,,,,,");
            let day_s = 43_200.009 + i as f64 * 0.6;
            let pascd = format!("PASCD,{day_s:.3},C,D,0,1,0.00,30.0");
            let done = feed(&mut r, i * 600 + 1, &pascd);
            assert_eq!(done.len(), 1, "report {i}");
            assert_eq!(done[0].gps_ms, DAY + DAY_MS / 2 + 9 + i * 600);
        }
    }

    #[test]
    fn the_order_of_the_sentences_does_not_matter() {
        let rmc = "GPRMC,120000.00,A,,,,,58.3,071.6,210926,,,A";
        let mut r = Reports::new(5_000);
        feed(&mut r, 0, "PASCD,43200.009,C,D,0,1,0.00,30.0");
        feed(&mut r, 1, &gga("120000.00"));
        feed(&mut r, 2, "GPHDT,80.0,T");
        assert!(feed(&mut r, 3, rmc).is_empty());
        let done = r.finish_due(at(50));
        assert_eq!(done[0].gps_ms, DAY + DAY_MS / 2);
        assert_eq!(
            done[0].course_deg,
            Some(71.6),
            "the course, not the heading"
        );
        assert!(done[0].position.is_some() && done[0].wheel.len() == 1);
        // a straggler does not make a second report of the same moment
        feed(&mut r, 60, rmc);
        assert!(r.finish_due(at(110)).is_empty());
    }

    #[test]
    fn gpsd_reports_count_only_without_a_car_position() {
        let fix = GeoFix::new(GeoPoint::new(10.0, -140.0), FixQuality::Gps);
        let tpv = |r: &mut Reports, mono: u64| {
            for sample in [
                VehicleSample::UtcUnixMs(DAY + mono),
                VehicleSample::Position(fix),
                VehicleSample::SpeedMps(12.0),
                VehicleSample::HeadingDeg(90.0),
            ] {
                let reading = VehicleReading {
                    source: DataSource::Gpsd,
                    at: at(mono),
                    sample,
                };
                assert!(r.reading(&reading).is_empty());
            }
            r.finish_due(at(mono + 50))
        };
        let mut r = Reports::new(5_000);
        let done = tpv(&mut r, 100);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].source, DataSource::Gpsd);
        assert_eq!(done[0].gps_ms, DAY + 100);
        assert_eq!(done[0].gps_speed_mps, Some(12.0));
        assert_eq!(done[0].course_deg, Some(90.0));

        feed(&mut r, 1_000, &gga("120000.00"));
        feed(&mut r, 1_001, "PASCD,43200.009,C,D,0,1,0.00,30.0");
        assert!(tpv(&mut r, 1_100).is_empty());
        assert_eq!(tpv(&mut r, 6_100).len(), 1);
    }
}
