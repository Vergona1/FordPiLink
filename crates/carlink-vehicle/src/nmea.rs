//! NMEA 0183 sentences from the car (iAP2 `LocationInformation`, 0xFFFB) or any
//! other feed.
//!
//! Supported: `GGA` (position, quality, satellites, HDOP, altitude), `RMC`
//! (UTC date and time, speed over ground, validity), `HDT` (true heading) and
//! the Ford proprietary `PASCD` (seconds of day, sensor type, gear P/R/N/D/U,
//! vehicle speed in m/s). Other valid sentences (`GSV`, `VTG`, ...) parse to an
//! empty list. Every sentence must carry a correct `*HH` XOR checksum; bad ones
//! are rejected and counted by the caller.
//!
//! The `PASCD` field layout is from `docs/spec/02-iap2.md` §6.2 and is
//! UNCONFIRMED on SYNC 4: the gear is taken from field index 3 (after the address),
//! and the speed from the newest (time offset, speed) pair, whose index follows the
//! sample count in field 5, with index 7 as the fallback. A negative speed (reverse)
//! is kept as a magnitude; speeds above 120 m/s are dropped. Check the constants
//! against the first-contact log in the truck.
//!
//! RMC also carries a position and a course over ground (used when the car sends
//! no GGA or HDT; the hub prefers those while they are fresh).

use carlink_core::nav::GeoPoint;
use carlink_core::vehicle::{FixQuality, Gear, GeoFix, VehicleSample};

use crate::VehicleError;

/// Knots to metres per second.
const KNOTS_TO_MPS: f64 = 0.514_444;
/// Below this speed (knots) an RMC course over ground is noise, not a heading.
const MIN_COURSE_KNOTS: f64 = 1.0;
/// Speeds above this (m/s, about 430 km/h) are treated as garbage, in RMC and in
/// PASCD.
const MAX_SPEED_MPS: f32 = 120.0;
/// Largest sample count accepted in a `$PASCD` sentence.
const PASCD_MAX_SAMPLES: usize = 50;

/// Fallback index of the vehicle speed (m/s) in `$PASCD`, counting the address as
/// field 0. Used when the sample-count layout does not yield a speed.
pub const PASCD_SPEED_FIELD: usize = 7;
/// Index of the gear letter in `$PASCD`.
pub const PASCD_GEAR_FIELD: usize = 3;

/// Returns the body between `$` and `*` if the checksum matches.
pub fn verify(sentence: &str) -> Result<&str, VehicleError> {
    let s = sentence.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let start = s
        .find('$')
        .ok_or_else(|| VehicleError::Nmea("no '$' start delimiter".into()))?;
    let s = &s[start..];
    let star = s
        .rfind('*')
        .ok_or_else(|| VehicleError::Nmea("no '*' checksum delimiter".into()))?;
    let body = &s[1..star];
    let want_text = s[star + 1..].trim();
    // `from_str_radix` accepts a leading '+', so the digits are checked first.
    if want_text.len() != 2 || !want_text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(VehicleError::Nmea(format!(
            "checksum field '{want_text}' is not two hex digits"
        )));
    }
    let want = u8::from_str_radix(want_text, 16)
        .map_err(|_| VehicleError::Nmea(format!("checksum '{want_text}' is not hex")))?;
    let got = body.bytes().fold(0u8, |acc, b| acc ^ b);
    if got != want {
        return Err(VehicleError::Nmea(format!(
            "checksum mismatch: computed {got:02X}, sentence has {want:02X}"
        )));
    }
    Ok(body)
}

/// The sentence without anything around it: from the first `$` through the two
/// checksum digits. `None` when the frame is not a valid one ([`verify`]) or has
/// whitespace between `*` and the digits. This is the form handed to gpsd, since
/// [`verify`] tolerates junk before `$` and NUL bytes around the sentence.
pub fn canonical(sentence: &str) -> Option<&str> {
    let body = verify(sentence).ok()?;
    let start = sentence.find('$')?;
    // '$', the body, '*' and two hex digits.
    let text = sentence.get(start..start + body.len() + 4)?;
    let digits = text.get(body.len() + 2..)?;
    digits
        .bytes()
        .all(|b| b.is_ascii_hexdigit())
        .then_some(text)
}

/// The address field (for example `GPGGA` or `PASCD`) of a sentence, without
/// checksum verification. Used for first-contact logging.
pub fn address(sentence: &str) -> Option<&str> {
    let start = sentence.find('$')?;
    let rest = &sentence[start + 1..];
    let end = rest.find([',', '*']).unwrap_or(rest.len());
    rest.get(..end)
}

/// Parses one sentence into vehicle samples.
///
/// Returns `Err` only for a bad frame (no delimiters, bad checksum). A valid
/// sentence that carries nothing usable (no fix, unknown type) gives `Ok(vec![])`.
pub fn parse(sentence: &str) -> Result<Vec<VehicleSample>, VehicleError> {
    let body = verify(sentence)?;
    let fields: Vec<&str> = body.split(',').collect();
    let addr = fields[0];
    if addr == "PASCD" {
        return Ok(pascd(&fields));
    }
    // Talker ids are two characters (GP, GN, GL, ...): the type is the rest.
    let kind = addr.get(2..).unwrap_or("");
    Ok(match kind {
        "GGA" => gga(&fields),
        "RMC" => rmc(&fields),
        "HDT" => hdt(&fields),
        _ => Vec::new(),
    })
}

fn gga(f: &[&str]) -> Vec<VehicleSample> {
    // 0 addr, 1 time, 2 lat, 3 N/S, 4 lon, 5 E/W, 6 quality, 7 satellites,
    // 8 HDOP, 9 altitude, 10 M
    let quality = f.get(6).and_then(|q| q.parse::<u8>().ok()).unwrap_or(0);
    let fix_quality = match quality {
        0 => return Vec::new(),
        1 => FixQuality::Gps,
        2 => FixQuality::Dgps,
        6 => FixQuality::DeadReckoning,
        _ => FixQuality::Other,
    };
    let Some(point) = position(f.get(2), f.get(3), f.get(4), f.get(5)) else {
        return Vec::new();
    };
    let mut fix = GeoFix::new(point, fix_quality);
    fix.satellites = f.get(7).and_then(|s| s.parse::<u8>().ok());
    fix.hdop = f.get(8).and_then(|s| parse_f32(s));
    fix.altitude_m = f.get(9).and_then(|s| parse_f32(s));
    vec![VehicleSample::Position(fix)]
}

fn rmc(f: &[&str]) -> Vec<VehicleSample> {
    // 0 addr, 1 time, 2 status A/V, 3 lat, 4 N/S, 5 lon, 6 E/W, 7 speed knots,
    // 8 course over ground, 9 date ddmmyy.
    //
    // The position and course are kept here so that a car sending RMC without
    // GGA or HDT still yields a fix and a heading. The hub drops the RMC copies
    // while a GGA or HDT is fresh, so the two families do not alternate.
    let mut out = Vec::new();
    if f.get(2).copied() != Some("A") {
        return out;
    }
    let knots = f
        .get(7)
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|k| (0.0..=f64::from(MAX_SPEED_MPS)).contains(&(k * KNOTS_TO_MPS)));
    if let Some(knots) = knots {
        out.push(VehicleSample::SpeedMps((knots * KNOTS_TO_MPS) as f32));
    }
    // Course is noise when the vehicle is (nearly) stationary.
    if knots.is_some_and(|k| k >= MIN_COURSE_KNOTS)
        && let Some(course) = f.get(8).and_then(|s| parse_f32(s))
    {
        out.push(VehicleSample::HeadingDeg(course.rem_euclid(360.0)));
    }
    if let Some(point) = position(f.get(3), f.get(4), f.get(5), f.get(6)) {
        out.push(VehicleSample::Position(GeoFix::new(point, FixQuality::Gps)));
    }
    if let Some(ms) = utc_ms(
        f.get(1).copied().unwrap_or(""),
        f.get(9).copied().unwrap_or(""),
    ) {
        out.push(VehicleSample::UtcUnixMs(ms));
    }
    out
}

fn hdt(f: &[&str]) -> Vec<VehicleSample> {
    // 0 addr, 1 heading degrees true, 2 'T'
    match f
        .get(1)
        .and_then(|s| parse_f32(s))
        .filter(|h| (0.0..=360.0).contains(h))
    {
        Some(h) => vec![VehicleSample::HeadingDeg(h % 360.0)],
        None => Vec::new(),
    }
}

fn pascd(f: &[&str]) -> Vec<VehicleSample> {
    let mut out = Vec::new();
    if let Some(letter) = f.get(PASCD_GEAR_FIELD).and_then(|s| s.bytes().next())
        && f[PASCD_GEAR_FIELD].len() == 1
    {
        out.push(VehicleSample::Gear(Gear::from_pascd(letter)));
    }
    // Layout (UNCONFIRMED): field 5 is a sample count N, followed by N
    // (time offset, speed) pairs. The newest pair's speed is at 5 + 2N; a
    // sentence without that field falls back to the fixed index.
    let count = f
        .get(5)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, PASCD_MAX_SAMPLES);
    let speed = f
        .get(5 + 2 * count)
        .and_then(|s| parse_f32(s))
        .or_else(|| f.get(PASCD_SPEED_FIELD).and_then(|s| parse_f32(s)));
    // Reverse may be reported as a negative speed: the magnitude is kept.
    if let Some(v) = speed.map(f32::abs).filter(|v| *v <= MAX_SPEED_MPS) {
        out.push(VehicleSample::SpeedMps(v));
    }
    out
}

fn parse_f32(text: &str) -> Option<f32> {
    text.parse::<f32>().ok().filter(|v| v.is_finite())
}

/// `ddmm.mmmm` / `dddmm.mmmm` with a hemisphere letter to signed degrees.
fn coord(value: &str, hemisphere: &str, degree_digits: usize) -> Option<f64> {
    let dot = value.find('.').unwrap_or(value.len());
    let deg_len = dot.checked_sub(2)?;
    if deg_len != degree_digits {
        return None;
    }
    let degrees: f64 = value.get(..deg_len)?.parse().ok()?;
    let minutes: f64 = value.get(deg_len..)?.parse().ok()?;
    if !(0.0..60.0).contains(&minutes) {
        return None;
    }
    let magnitude = degrees + minutes / 60.0;
    match hemisphere {
        "N" | "E" => Some(magnitude),
        "S" | "W" => Some(-magnitude),
        _ => None,
    }
}

fn position(
    lat: Option<&&str>,
    ns: Option<&&str>,
    lon: Option<&&str>,
    ew: Option<&&str>,
) -> Option<GeoPoint> {
    let lat = coord(lat?, ns?, 2)?;
    let lon = coord(lon?, ew?, 3)?;
    let point = GeoPoint::new(lat, lon);
    point.is_valid().then_some(point)
}

/// `hhmmss[.sss]` and `ddmmyy` to milliseconds since the Unix epoch.
pub fn utc_ms(time: &str, date: &str) -> Option<u64> {
    if time.len() < 6 || date.len() != 6 {
        return None;
    }
    let hh: u64 = time.get(0..2)?.parse().ok()?;
    let mm: u64 = time.get(2..4)?.parse().ok()?;
    let ss: f64 = time.get(4..)?.parse().ok()?;
    if hh > 23 || mm > 59 || !(0.0..61.0).contains(&ss) {
        return None;
    }
    let day: u32 = date.get(0..2)?.parse().ok()?;
    let month: u32 = date.get(2..4)?.parse().ok()?;
    let year: i64 = 2000 + date.get(4..6)?.parse::<i64>().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs_of_day = (hh * 3600 + mm * 60) as f64 + ss;
    let day_ms = u64::try_from(days).ok()?.checked_mul(86_400_000)?;
    Some(day_ms + (secs_of_day * 1000.0).round() as u64)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// algorithm). Valid for month 1..=12 and day 1..=31.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = i64::from(if month > 2 { month - 3 } else { month + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a sentence with a correct checksum around `body` (without `$`).
    fn with_checksum(body: &str) -> String {
        let sum = body.bytes().fold(0u8, |a, b| a ^ b);
        format!("${body}*{sum:02X}")
    }

    #[test]
    fn checksum_accepts_good_and_rejects_bad() {
        let good =
            with_checksum("GPGGA,120000.00,4851.402000,N,00221.102000,E,6,17,0.8,35.0,M,44.8,M,,");
        assert!(verify(&good).is_ok());
        let bad = good.replacen("120000", "120001", 1);
        assert!(matches!(verify(&bad), Err(VehicleError::Nmea(_))));
        assert!(verify("$GPGGA,1,2,3").is_err());
        assert!(verify("GPGGA,1*00").is_err());
        assert!(verify("$GPGGA,1*G0").is_err());
        assert!(verify("$GPGGA,1*0").is_err());
        // 'A' ^ 'D' is 0x05: a signed checksum field must not pass as 0x05
        assert_eq!(verify("$AD*05").unwrap(), "AD");
        assert!(matches!(verify("$AD*+5"), Err(VehicleError::Nmea(_))));
        assert!(verify("$AD*-5").is_err());
        assert!(verify("$AD* 5").is_err());
    }

    #[test]
    fn accepts_trailing_crlf_and_leading_junk() {
        let s = with_checksum("GPHDT,123.4,T");
        assert!(verify(&format!("{s}\r\n")).is_ok());
        assert!(verify(&format!("\u{0}{s}")).is_ok());
    }

    #[test]
    fn spec_sample_sentences_checksum() {
        // Sample lines from docs/spec/02-iap2.md §6.2. If one of these fails the
        // spec's printed checksum is wrong, which the report must mention.
        for s in [
            "$GPGGA,120000.00,4851.402000,N,00221.102000,E,6,17,0.8,35.0,M,44.8,M,,*54",
            "$GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E*50",
            "$PASCD,43200.000,C,D,1,1,0.00,10.556*42",
        ] {
            assert!(verify(s).is_ok(), "checksum failed for {s}");
        }
    }

    #[test]
    fn gga_position_and_quality() {
        let s =
            with_checksum("GPGGA,120000.00,4851.402000,N,00221.102000,E,6,17,0.8,35.0,M,44.8,M,,");
        let samples = parse(&s).unwrap();
        assert_eq!(samples.len(), 1);
        let VehicleSample::Position(fix) = &samples[0] else {
            panic!("expected position, got {samples:?}");
        };
        assert!((fix.point.lat - (48.0 + 51.402 / 60.0)).abs() < 1e-9);
        assert!((fix.point.lon - (2.0 + 21.102 / 60.0)).abs() < 1e-9);
        assert_eq!(fix.quality, FixQuality::DeadReckoning);
        assert_eq!(fix.satellites, Some(17));
        assert_eq!(fix.hdop, Some(0.8));
        assert_eq!(fix.altitude_m, Some(35.0));
    }

    #[test]
    fn gga_without_fix_gives_nothing() {
        let s = with_checksum("GPGGA,120000.00,,,,,0,00,99.9,,,,,,");
        assert!(parse(&s).unwrap().is_empty());
    }

    #[test]
    fn southern_and_western_hemispheres_are_negative() {
        let s =
            with_checksum("GNGGA,120000.00,3352.000000,S,15112.000000,W,1,08,1.0,10.0,M,0.0,M,,");
        let VehicleSample::Position(fix) = parse(&s).unwrap().remove(0) else {
            panic!("expected position");
        };
        assert!(fix.point.lat < 0.0 && fix.point.lon < 0.0);
        assert_eq!(fix.quality, FixQuality::Gps);
    }

    #[test]
    fn bad_hemisphere_or_degree_width_is_rejected() {
        // lon with two degree digits is malformed
        let s =
            with_checksum("GPGGA,120000.00,4851.402000,N,0221.102000,E,1,08,1.0,10.0,M,0.0,M,,");
        assert!(parse(&s).unwrap().is_empty());
        let s =
            with_checksum("GPGGA,120000.00,4851.402000,X,00221.102000,E,1,08,1.0,10.0,M,0.0,M,,");
        assert!(parse(&s).unwrap().is_empty());
    }

    #[test]
    fn rmc_gives_position_speed_heading_and_utc_when_valid() {
        let s = with_checksum(
            "GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E",
        );
        let samples = parse(&s).unwrap();
        assert!(samples.contains(&VehicleSample::SpeedMps(21.208 * KNOTS_TO_MPS as f32)));
        assert!(samples.contains(&VehicleSample::HeadingDeg(218.18)));
        assert!(
            samples
                .iter()
                .any(|v| matches!(v, VehicleSample::UtcUnixMs(_)))
        );
        let VehicleSample::Position(fix) = samples
            .iter()
            .find(|v| matches!(v, VehicleSample::Position(_)))
            .cloned()
            .expect("RMC position")
        else {
            panic!("not a position");
        };
        assert_eq!(fix.quality, FixQuality::Gps);
        assert!((fix.point.lat - (48.0 + 51.402 / 60.0)).abs() < 1e-9);
        let void = with_checksum("GPRMC,120000.00,V,,,,,21.208,218.18,210926,,,N");
        assert!(parse(&void).unwrap().is_empty());
    }

    #[test]
    fn rmc_course_is_noise_when_stationary() {
        let s =
            with_checksum("GPRMC,120000.00,A,4851.402000,N,00221.102000,E,0.2,218.18,210926,,,A");
        let samples = parse(&s).unwrap();
        assert!(
            !samples
                .iter()
                .any(|v| matches!(v, VehicleSample::HeadingDeg(_)))
        );
        assert!(
            samples
                .iter()
                .any(|v| matches!(v, VehicleSample::Position(_)))
        );
    }

    #[test]
    fn rmc_course_is_normalised() {
        let s = with_checksum("GPRMC,120000.00,A,,,,,21.0,-90.0,210926,,,A");
        assert!(
            parse(&s)
                .unwrap()
                .contains(&VehicleSample::HeadingDeg(270.0))
        );
    }

    #[test]
    fn utc_conversion() {
        // 2021-09-26 12:00:00 UTC
        assert_eq!(utc_ms("120000.00", "260921"), Some(1_632_657_600_000));
        assert_eq!(utc_ms("120000.50", "260921"), Some(1_632_657_600_500));
        assert_eq!(utc_ms("", "260921"), None);
        assert_eq!(utc_ms("126000", "260921"), None);
        assert_eq!(utc_ms("120000", "261321"), None);
    }

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1) * 86_400, 946_684_800);
        assert_eq!(
            days_from_civil(2024, 3, 1) - days_from_civil(2024, 2, 28),
            2
        );
    }

    #[test]
    fn hdt_heading() {
        let s = with_checksum("GPHDT,359.5,T");
        assert_eq!(parse(&s).unwrap(), vec![VehicleSample::HeadingDeg(359.5)]);
    }

    #[test]
    fn hdt_out_of_range_is_dropped_and_360_is_north() {
        for bad in ["720.0", "360.1", "-1.0", "nan", ""] {
            let s = with_checksum(&format!("GPHDT,{bad},T"));
            assert!(parse(&s).unwrap().is_empty(), "{bad}");
        }
        let s = with_checksum("GPHDT,360.0,T");
        assert_eq!(parse(&s).unwrap(), vec![VehicleSample::HeadingDeg(0.0)]);
    }

    #[test]
    fn rmc_implausible_speed_is_dropped_and_the_position_kept() {
        let s =
            with_checksum("GPRMC,120000.00,A,4851.402000,N,00221.102000,E,99999,218.18,210926,,,E");
        let samples = parse(&s).unwrap();
        assert!(
            !samples
                .iter()
                .any(|v| matches!(v, VehicleSample::SpeedMps(_) | VehicleSample::HeadingDeg(_))),
            "{samples:?}"
        );
        assert!(
            samples
                .iter()
                .any(|v| matches!(v, VehicleSample::Position(_)))
        );
    }

    #[test]
    fn canonical_strips_everything_around_the_sentence() {
        let clean = with_checksum("GPHDT,1.0,T");
        for dirty in [
            clean.clone(),
            format!("\u{0}junk{clean}\u{0}"),
            format!("xx{clean}\r\n"),
            format!(" \u{0}{clean} \u{0} "),
        ] {
            assert_eq!(canonical(&dirty), Some(clean.as_str()), "{dirty:?}");
        }
        assert_eq!(canonical("$GPHDT,1.0,T*00"), None);
        assert_eq!(canonical("no frame"), None);
        // a gap before the digits passes the checksum but is not a clean frame
        assert!(verify("$AD* 05").is_ok());
        assert_eq!(canonical("$AD* 05"), None);
    }

    #[test]
    fn pascd_gear_and_speed() {
        let samples = parse("$PASCD,43200.000,C,D,1,1,0.00,10.556*42").unwrap();
        assert_eq!(
            samples,
            vec![
                VehicleSample::Gear(Gear::Drive),
                VehicleSample::SpeedMps(10.556)
            ]
        );
        let s = with_checksum("PASCD,43200.000,C,P,1,1,0.00,0.000");
        assert_eq!(
            parse(&s).unwrap(),
            vec![
                VehicleSample::Gear(Gear::Park),
                VehicleSample::SpeedMps(0.0)
            ]
        );
        let s = with_checksum("PASCD,43200.000,C,X,1,1,0.00,nan");
        assert_eq!(parse(&s).unwrap(), vec![VehicleSample::Gear(Gear::Unknown)]);
    }

    #[test]
    fn pascd_takes_the_newest_pair_of_a_multi_sample_sentence() {
        // count 2: pairs (0.00, 5.0) and (0.50, 6.0); the newest speed is 6.0
        let s = with_checksum("PASCD,1.0,C,D,0,2,0.00,5.0,0.50,6.0");
        assert_eq!(
            parse(&s).unwrap(),
            vec![
                VehicleSample::Gear(Gear::Drive),
                VehicleSample::SpeedMps(6.0)
            ]
        );
    }

    #[test]
    fn pascd_reverse_is_a_magnitude_and_implausible_speed_is_dropped() {
        let s = with_checksum("PASCD,43200.000,C,R,1,1,0.00,-2.0");
        assert_eq!(
            parse(&s).unwrap(),
            vec![
                VehicleSample::Gear(Gear::Reverse),
                VehicleSample::SpeedMps(2.0)
            ]
        );
        let s = with_checksum("PASCD,43200.000,C,D,1,1,0.00,1e30");
        assert_eq!(parse(&s).unwrap(), vec![VehicleSample::Gear(Gear::Drive)]);
    }

    #[test]
    fn pascd_sample_count_is_clamped() {
        // a huge count falls back to the fixed index instead of panicking
        let s = with_checksum("PASCD,1,C,D,0,999999999,0.00,7.5");
        assert_eq!(
            parse(&s).unwrap(),
            vec![
                VehicleSample::Gear(Gear::Drive),
                VehicleSample::SpeedMps(7.5)
            ]
        );
    }

    #[test]
    fn unknown_types_are_ok_and_empty() {
        let s = with_checksum("GPGSV,1,1,00");
        assert!(parse(&s).unwrap().is_empty());
        let s = with_checksum("GP");
        assert!(parse(&s).unwrap().is_empty());
    }

    #[test]
    fn address_field() {
        assert_eq!(address("$GPGGA,1,2*00"), Some("GPGGA"));
        assert_eq!(address("junk$PASCD,1*00"), Some("PASCD"));
        assert_eq!(address("no dollar"), None);
    }

    #[test]
    fn never_panics_on_garbage() {
        for s in [
            "",
            "$",
            "*",
            "$*",
            "$,,,,*",
            "$GPGGA,,,,,,,,*00",
            "\u{1F600}$é*é",
        ] {
            let _ = parse(s);
        }
    }
}
