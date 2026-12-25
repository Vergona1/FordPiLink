//! Text for numbers, times and units. Internal values are metric; this module
//! converts for display only (`general.units`).

use chrono::{DateTime, Local, NaiveDate, TimeZone, Timelike};

const METRES_PER_MILE: f64 = 1609.344;
const METRES_PER_FOOT: f64 = 0.3048;
/// "0.1 mi" of a map app, in the whole metres it comes in.
const TENTH_MILE_M: f64 = 161.0;

/// Clock text in local time, `"14:05"` or `"2:05 PM"`.
pub fn clock_text(unix_ms: u64, twelve_hour: bool) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(unix_ms as i64) else {
        return "--:--".to_owned();
    };
    let local = utc.with_timezone(&Local);
    if twelve_hour {
        let hour = local.hour() % 12;
        let hour = if hour == 0 { 12 } else { hour };
        let suffix = if local.hour() < 12 { "AM" } else { "PM" };
        format!("{hour}:{:02} {suffix}", local.minute())
    } else {
        format!("{:02}:{:02}", local.hour(), local.minute())
    }
}

/// The clock of the dock: the hour and minute alone, as large as they fit.
pub fn dock_clock(unix_ms: u64, twelve_hour: bool) -> String {
    let text = clock_text(unix_ms, twelve_hour);
    text.split(' ').next().unwrap_or(&text).to_owned()
}

/// Distance from metres: `"350 ft"`, `"1.2 mi"`, `"240 m"` or `"3.4 km"`.
pub fn distance(metres: f64, imperial: bool) -> String {
    if !metres.is_finite() || metres < 0.0 {
        return "--".to_owned();
    }
    if imperial {
        if metres < 0.1 * METRES_PER_MILE {
            let feet = (metres / METRES_PER_FOOT).round();
            format!("{feet:.0} ft")
        } else {
            format!("{:.1} mi", metres / METRES_PER_MILE)
        }
    } else if metres < 1000.0 {
        format!("{:.0} m", metres)
    } else {
        format!("{:.1} km", metres / 1000.0)
    }
}

/// A distance as a road sign has it. The unit is empty for plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadDistance {
    /// The number, or words.
    pub value: String,
    /// `"ft"`, `"mi"`, `"m"` or `"km"`.
    pub unit: &'static str,
}

impl RoadDistance {
    /// Words in place of a distance.
    pub fn words(value: String) -> Self {
        Self { value, unit: "" }
    }
}

impl std::fmt::Display for RoadDistance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let space = if self.unit.is_empty() { "" } else { " " };
        write!(f, "{}{space}{}", self.value, self.unit)
    }
}

/// A distance on the road in the steps of map apps: 50 ft below 1000 ft, else 0.1 mi;
/// 10 m below 100 m, 50 m below 1 km, else 0.1 km. From 10 mi or km on whole ones,
/// and "Now" at the place itself. What the app calls 0.1 mi stays that: in feet it
/// would look more exact than it is.
pub fn road_distance(metres: u32, imperial: bool) -> RoadDistance {
    let metres = f64::from(metres);
    let steps = |value: f64, step: f64| (value / step).round() * step;
    let (near, unit, far, far_unit) = if imperial {
        let feet = steps(metres / METRES_PER_FOOT, 50.0);
        (feet, "ft", metres / METRES_PER_MILE, "mi")
    } else {
        let step = if metres < 95.0 { 10.0 } else { 50.0 };
        (steps(metres, step), "m", metres / 1000.0, "km")
    };
    if imperial && metres == TENTH_MILE_M {
        let value = "0.1".to_owned();
        RoadDistance { value, unit: "mi" }
    } else if near < 1.0 {
        RoadDistance::words("Now".into())
    } else if near < 1000.0 {
        let value = format!("{near:.0}");
        RoadDistance { value, unit }
    } else {
        // 9.96 is 10 and not 10.0.
        let digits = usize::from(far < 9.95);
        let value = format!("{far:.digits$}");
        RoadDistance {
            value,
            unit: far_unit,
        }
    }
}

/// Speed from metres per second: `"42 mph"` or `"68 km/h"`.
pub fn speed(mps: f32, imperial: bool) -> String {
    if !mps.is_finite() {
        return "--".to_owned();
    }
    let mps = mps.max(0.0);
    if imperial {
        format!("{:.0} mph", f64::from(mps) * 2.236_936)
    } else {
        format!("{:.0} km/h", f64::from(mps) * 3.6)
    }
}

/// Temperature from Celsius: `"72°F"` or `"22°C"`.
pub fn temperature(celsius: f32, imperial: bool) -> String {
    if !celsius.is_finite() {
        return "--".to_owned();
    }
    if imperial {
        format!("{:.0}°F", f64::from(celsius) * 9.0 / 5.0 + 32.0)
    } else {
        format!("{:.0}°C", celsius)
    }
}

/// Driving range from kilometres: `"240 mi"` or `"380 km"`.
pub fn range(km: f32, imperial: bool) -> String {
    if !km.is_finite() || km < 0.0 {
        return "--".to_owned();
    }
    if imperial {
        format!("{:.0} mi", f64::from(km) / 1.609_344)
    } else {
        format!("{:.0} km", km)
    }
}

/// Track or media position: `"3:05"` or `"1:02:09"`.
pub fn duration_ms(ms: u64) -> String {
    let total_s = ms / 1000;
    let (h, m, s) = (total_s / 3600, (total_s / 60) % 60, total_s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// How long a call has run: `"00:10"` or `"1:02:09"`.
pub fn call_length(ms: u64) -> String {
    let total_s = ms / 1000;
    let (h, m, s) = (total_s / 3600, (total_s / 60) % 60, total_s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Video position in seconds with the same rules as [`duration_ms`].
pub fn duration_s(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "0:00".to_owned();
    }
    duration_ms((seconds * 1000.0) as u64)
}

/// Percentage 0..=100 for display.
pub fn percent(value: f32) -> String {
    if !value.is_finite() {
        return "--".to_owned();
    }
    format!("{:.0}%", value.clamp(0.0, 100.0))
}

/// Phone number as typed, with no reformatting that could hide digits.
pub fn phone_digits(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, '+' | '*' | '#'))
        .collect()
}

/// A phone number for reading: `"(512) 555-0123"` for one of ten digits, with or
/// without the 1 before it. Any other stays as it is.
pub fn phone_number(input: &str) -> String {
    // A pause or an extension must stay to be seen.
    if input.contains(|c: char| matches!(c, ',' | ';') || c.is_alphabetic()) {
        return input.trim().to_owned();
    }
    let digits = phone_digits(input);
    let ten = digits.strip_prefix("+1").unwrap_or(&digits);
    let ten = ten
        .strip_prefix('1')
        .filter(|d| d.len() == 10)
        .unwrap_or(ten);
    if ten.len() == 10 && ten.bytes().all(|b| b.is_ascii_digit()) {
        format!("({}) {}-{}", &ten[..3], &ten[3..6], &ten[6..])
    } else {
        input.trim().to_owned()
    }
}

/// When a call was: `"6:12 PM"` today, `"Yesterday, 6:12 PM"`, `"Dec 3, 6:12 PM"`.
pub fn call_time(unix_ms: u64, now_ms: u64, twelve_hour: bool) -> String {
    let clock = clock_text(unix_ms, twelve_hour);
    let day = |ms: u64| -> Option<NaiveDate> {
        let utc = DateTime::from_timestamp_millis(ms as i64)?;
        Some(utc.with_timezone(&Local).date_naive())
    };
    let (Some(then), Some(today)) = (day(unix_ms), day(now_ms)) else {
        return clock;
    };
    match (today - then).num_days() {
        0 => clock,
        1 => format!("Yesterday, {clock}"),
        _ => format!("{}, {clock}", then.format("%b %-d")),
    }
}

/// The same, short: `"6:12 PM"` today, then `"Yesterday"`, `"Monday"`, and `"Dec 3"`
/// from a week on.
pub fn call_day(unix_ms: u64, now_ms: u64, twelve_hour: bool) -> String {
    let day = |ms: u64| -> Option<NaiveDate> {
        let utc = DateTime::from_timestamp_millis(ms as i64)?;
        Some(utc.with_timezone(&Local).date_naive())
    };
    let days = day(unix_ms).zip(day(now_ms));
    match days.map(|(then, today)| ((today - then).num_days(), then)) {
        None | Some((0, _)) => clock_text(unix_ms, twelve_hour),
        Some((1, _)) => "Yesterday".to_owned(),
        Some((2..7, then)) => then.format("%A").to_string(),
        Some((_, then)) => then.format("%b %-d").to_string(),
    }
}

/// The Unix time at which a clock showed `clock_ms`, counted from the start of 1970 on
/// that clock: one with our time, or with UTC. An hour that our clock skipped is
/// taken as the next one.
pub fn unix_of_clock(clock_ms: u64, utc: bool) -> u64 {
    const HOUR: i64 = 3_600_000;
    let ms = i64::try_from(clock_ms).unwrap_or(0);
    if utc {
        return clock_ms;
    }
    let ours = |ms: i64| {
        let shown = DateTime::from_timestamp_millis(ms)?.naive_utc();
        Local.from_local_datetime(&shown).earliest()
    };
    let at = ours(ms).or_else(|| ours(ms + HOUR));
    at.map_or(clock_ms, |at| at.timestamp_millis().max(0).unsigned_abs())
}

/// How old something is: `"Updated just now"`, `"Updated 2 min ago"`.
pub fn updated_ago(age_ms: u64) -> String {
    match age_ms / 60_000 {
        0 => "Updated just now".to_owned(),
        min @ 1..60 => format!("Updated {min} min ago"),
        min => format!("Updated {} h ago", min / 60),
    }
}

/// Six-digit pairing code grouped for reading aloud: `"428 193"`.
pub fn pairing_code(code: &str) -> String {
    if code.len() == 6 && code.chars().all(|c| c.is_ascii_digit()) {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_has_two_figures_for_the_minutes() {
        for (ms, text) in [
            (0, "00:00"),
            (10_900, "00:10"),
            (754_000, "12:34"),
            (3_729_000, "1:02:09"),
        ] {
            assert_eq!(call_length(ms), text);
        }
    }

    #[test]
    fn distances_in_both_systems() {
        assert_eq!(distance(1609.344, true), "1.0 mi");
        assert_eq!(distance(80.0, true), "262 ft");
        assert_eq!(distance(240.0, false), "240 m");
        assert_eq!(distance(3400.0, false), "3.4 km");
        assert_eq!(distance(f64::NAN, true), "--");
        assert_eq!(distance(-5.0, false), "--");
    }

    #[test]
    fn speed_temperature_range() {
        assert_eq!(speed(10.0, false), "36 km/h");
        assert_eq!(speed(10.0, true), "22 mph");
        assert_eq!(temperature(0.0, true), "32°F");
        assert_eq!(temperature(22.4, false), "22°C");
        assert_eq!(range(160.9, true), "100 mi");
        assert_eq!(range(-1.0, false), "--");
    }

    #[test]
    fn durations_and_percent() {
        assert_eq!(duration_ms(185_000), "3:05");
        assert_eq!(duration_ms(3_729_000), "1:02:09");
        assert_eq!(duration_s(-3.0), "0:00");
        assert_eq!(percent(120.0), "100%");
        assert_eq!(percent(f32::NAN), "--");
    }

    #[test]
    fn clock_has_expected_shape() {
        let text = clock_text(1_700_000_000_000, false);
        assert_eq!(text.len(), 5);
        assert_eq!(text.as_bytes()[2], b':');
        let twelve = clock_text(1_700_000_000_000, true);
        assert!(twelve.ends_with("AM") || twelve.ends_with("PM"));
        assert_eq!(clock_text(u64::MAX / 2, false), "--:--");
    }

    #[test]
    fn numbers_and_ages_for_reading() {
        for number in ["+15125550123", "15125550123", "512-555-0123"] {
            assert_eq!(phone_number(number), "(512) 555-0123");
        }
        for other in ["911", "+445555550123", "*31#", "Unknown"] {
            assert_eq!(phone_number(other), other);
        }
        assert_eq!(updated_ago(59_000), "Updated just now");
        assert_eq!(updated_ago(150_000), "Updated 2 min ago");
        assert_eq!(updated_ago(7_300_000), "Updated 2 h ago");
    }

    #[test]
    fn a_call_says_its_day_when_it_was_not_today() {
        use chrono::TimeZone;
        let at = |day, hour, minute| {
            let time = Local.with_ymd_and_hms(2026, 3, day, hour, minute, 0);
            time.single().expect("a time").timestamp_millis() as u64
        };
        let now = at(20, 0, 5);
        assert_eq!(call_time(at(20, 0, 1), now, true), "12:01 AM");
        // Minutes ago, and yesterday all the same.
        assert_eq!(call_time(at(19, 23, 59), now, true), "Yesterday, 11:59 PM");
        assert_eq!(call_time(at(3, 18, 12), now, true), "Mar 3, 6:12 PM");
    }

    #[test]
    fn phone_and_code_text() {
        assert_eq!(phone_digits("+1 (512) 555-0100"), "+15125550100");
        assert_eq!(phone_digits("*31#"), "*31#");
        assert_eq!(phone_number("+1 512 555 0,204"), "+1 512 555 0,204");
        assert_eq!(pairing_code("428193"), "428 193");
        assert_eq!(pairing_code("12"), "12");
    }
}
