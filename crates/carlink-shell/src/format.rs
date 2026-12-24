//! Text for numbers, times and units. Internal values are metric; this module
//! converts for display only (`general.units`).

use chrono::{DateTime, Local, Timelike};

const METRES_PER_MILE: f64 = 1609.344;
const METRES_PER_FOOT: f64 = 0.3048;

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
    fn phone_and_code_text() {
        assert_eq!(phone_digits("+1 (512) 555-0100"), "+15125550100");
        assert_eq!(phone_digits("*31#"), "*31#");
        assert_eq!(pairing_code("428193"), "428 193");
        assert_eq!(pairing_code("12"), "12");
    }
}
