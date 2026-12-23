//! System instructions and the vehicle context sent with every turn.
//!
//! The model gets the compact vehicle state inside its instructions on each request,
//! so most questions need no tool call. The `get_vehicle_state` tool returns the full
//! state ([`vehicle_json_full`]). Units follow `general.units`; each value carries how old
//! it is, so the model can fail closed when a reading is stale.

use carlink_core::config::{Config, Units};
use carlink_core::time::Stamp;
use carlink_core::vehicle::VehicleState;
use serde_json::{Map, Value, json};

const KMH_PER_MPS: f32 = 3.6;
const MPH_PER_MPS: f32 = 2.236_936;
const MILES_PER_KM: f64 = 0.621_371;

/// Builds the instructions for one Responses request: the configured persona
/// with `{default_nav_app}` and `{units}` filled in, then the vehicle JSON.
pub fn instructions(
    template: &str,
    default_nav_app: &str,
    units: Units,
    vehicle: &Value,
) -> String {
    let base = template
        .replace("{default_nav_app}", default_nav_app)
        .replace("{units}", units.spoken());
    format!(
        "{base}\n\nVehicle state now (JSON; check each fix_age_s and age_s before relying on it): {vehicle}"
    )
}

/// Compact, unit-converted vehicle state. Values older than `vehicle.max_age_ms`
/// are left out, so the model can fail closed.
pub fn vehicle_json(state: &VehicleState, cfg: &Config, now: Stamp) -> Value {
    let max_age = cfg.vehicle.max_age_ms;
    let metric = cfg.general.units == Units::Metric;
    let mut out = Map::new();

    match state.position.as_ref() {
        Some(p) if p.is_fresh(now, max_age) && p.value.point.is_valid() => {
            out.insert("fix".into(), json!("ok"));
            out.insert("lat".into(), json!(round(p.value.point.lat, 6)));
            out.insert("lon".into(), json!(round(p.value.point.lon, 6)));
            out.insert("fix_age_s".into(), json!(age_s(p.at.age_ms(now))));
        }
        Some(p) => {
            out.insert("fix".into(), json!("stale"));
            out.insert("fix_age_s".into(), json!(age_s(p.at.age_ms(now))));
        }
        None => {
            out.insert("fix".into(), json!("none"));
        }
    }

    if let Some(s) = state
        .speed_mps
        .as_ref()
        .filter(|s| s.is_fresh(now, max_age))
    {
        let v = if metric {
            s.value * KMH_PER_MPS
        } else {
            s.value * MPH_PER_MPS
        };
        out.insert(
            if metric { "speed_kmh" } else { "speed_mph" }.into(),
            json!(round(f64::from(v), 1)),
        );
    }
    if let Some(h) = state
        .heading_deg
        .as_ref()
        .filter(|s| s.is_fresh(now, max_age))
    {
        out.insert("heading_deg".into(), json!(round(f64::from(h.value), 0)));
    }
    if let Some(f) = state
        .fuel_level_pct
        .as_ref()
        .filter(|s| s.is_fresh(now, max_age))
    {
        out.insert("fuel_pct".into(), json!(round(f64::from(f.value), 0)));
    }
    if let Some(r) = state.range_km.as_ref().filter(|s| s.is_fresh(now, max_age)) {
        let v = if metric {
            r.value
        } else {
            r.value * MILES_PER_KM as f32
        };
        out.insert(
            if metric { "range_km" } else { "range_miles" }.into(),
            json!(round(f64::from(v), 0)),
        );
    }
    if let Some(w) = state
        .range_warning
        .as_ref()
        .filter(|s| s.is_fresh(now, max_age))
    {
        out.insert("range_warning".into(), json!(w.value));
    }
    if let Some(t) = state
        .outside_temp_c
        .as_ref()
        .filter(|s| s.is_fresh(now, max_age))
    {
        let v = if metric {
            t.value
        } else {
            t.value * 1.8 + 32.0
        };
        out.insert(
            if metric {
                "outside_temp_c"
            } else {
                "outside_temp_f"
            }
            .into(),
            json!(round(f64::from(v), 0)),
        );
    }
    if let Some(g) = state.gear.as_ref().filter(|s| s.is_fresh(now, max_age)) {
        out.insert(
            "gear".into(),
            json!(format!("{:?}", g.value).to_lowercase()),
        );
    }
    if let Some(p) = state.parked.as_ref().filter(|s| s.is_fresh(now, max_age)) {
        out.insert("parked".into(), json!(p.value));
    }
    let motion = cfg.motion(state, now);
    out.insert("motion".into(), json!(format!("{motion:?}").to_lowercase()));
    out.insert("units".into(), json!(cfg.general.units.spoken()));
    out.insert("time_utc".into(), json!(utc_time(now.unix_ms)));
    Value::Object(out)
}

/// The compact state plus every other fresh field: engine data, temperatures, odometer,
/// the `extra` map from the car, and `stale` naming each field older than
/// `vehicle.max_age_ms`. Used by the `get_vehicle_state` tool.
pub fn vehicle_json_full(state: &VehicleState, cfg: &Config, now: Stamp) -> Value {
    let max_age = cfg.vehicle.max_age_ms;
    let metric = cfg.general.units == Units::Metric;
    let mut out = match vehicle_json(state, cfg, now) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let mut stale: Vec<String> = Vec::new();

    let temp = |v: f32| {
        if metric {
            f64::from(v)
        } else {
            f64::from(v) * 1.8 + 32.0
        }
    };
    let temp_key = |base: &str| {
        if metric {
            format!("{base}_c")
        } else {
            format!("{base}_f")
        }
    };
    let mut put = |key: String, reading: Option<f64>, fresh: bool, name: &str| {
        if !fresh {
            stale.push(name.to_string());
        } else if let Some(v) = reading {
            out.insert(key, json!(round(v, 1)));
        }
    };

    // Each field: present in the state and fresh -> value; present but old -> stale.
    if let Some(s) = state.heading_deg.as_ref() {
        put(
            "heading_deg".into(),
            Some(f64::from(s.value)),
            s.is_fresh(now, max_age),
            "heading_deg",
        );
    }
    if let Some(s) = state.inside_temp_c.as_ref() {
        put(
            temp_key("inside_temp"),
            Some(temp(s.value)),
            s.is_fresh(now, max_age),
            "inside_temp",
        );
    }
    if let Some(s) = state.coolant_temp_c.as_ref() {
        put(
            temp_key("coolant_temp"),
            Some(temp(s.value)),
            s.is_fresh(now, max_age),
            "coolant_temp",
        );
    }
    if let Some(s) = state.intake_temp_c.as_ref() {
        put(
            temp_key("intake_temp"),
            Some(temp(s.value)),
            s.is_fresh(now, max_age),
            "intake_temp",
        );
    }
    if let Some(s) = state.engine_rpm.as_ref() {
        put(
            "engine_rpm".into(),
            Some(f64::from(s.value)),
            s.is_fresh(now, max_age),
            "engine_rpm",
        );
    }
    if let Some(s) = state.engine_load_pct.as_ref() {
        put(
            "engine_load_pct".into(),
            Some(f64::from(s.value)),
            s.is_fresh(now, max_age),
            "engine_load_pct",
        );
    }
    if let Some(s) = state.throttle_pct.as_ref() {
        put(
            "throttle_pct".into(),
            Some(f64::from(s.value)),
            s.is_fresh(now, max_age),
            "throttle_pct",
        );
    }
    if let Some(s) = state.fuel_rate_lph.as_ref() {
        put(
            "fuel_rate_lph".into(),
            Some(f64::from(s.value)),
            s.is_fresh(now, max_age),
            "fuel_rate_lph",
        );
    }
    if let Some(s) = state.battery_volts.as_ref() {
        put(
            "battery_volts".into(),
            Some(f64::from(s.value)),
            s.is_fresh(now, max_age),
            "battery_volts",
        );
    }
    if let Some(s) = state.barometric_kpa.as_ref() {
        put(
            "barometric_kpa".into(),
            Some(f64::from(s.value)),
            s.is_fresh(now, max_age),
            "barometric_kpa",
        );
    }
    if let Some(s) = state.odometer_km.as_ref() {
        let (key, v) = if metric {
            ("odometer_km", s.value)
        } else {
            ("odometer_miles", s.value * MILES_PER_KM)
        };
        put(key.into(), Some(v), s.is_fresh(now, max_age), "odometer");
    }
    if let Some(s) = state.night_mode.as_ref() {
        if s.is_fresh(now, max_age) {
            out.insert("night_mode".into(), json!(s.value));
        } else {
            stale.push("night_mode".into());
        }
    }
    if let Some(s) = state.utc_unix_ms.as_ref() {
        if s.is_fresh(now, max_age) {
            out.insert("utc_time".into(), json!(utc_time(s.value)));
        } else {
            stale.push("utc_time".into());
        }
    }
    for (key, s) in &state.extra {
        if s.is_fresh(now, max_age) {
            out.insert(format!("extra.{key}"), json!(round(s.value, 3)));
        } else {
            stale.push(format!("extra.{key}"));
        }
    }
    out.insert("stale".into(), json!(stale));
    Value::Object(out)
}

/// Formats Unix milliseconds as an RFC 3339 UTC time with millisecond precision,
/// for example `2026-12-23T15:04:05.123Z`. Pure arithmetic: no time zone database.
pub fn utc_time(unix_ms: u64) -> String {
    let total_s = unix_ms / 1000;
    let ms = unix_ms % 1000;
    let days = (total_s / 86_400) as i64;
    let secs_of_day = total_s % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{ms:03}Z",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    )
}

/// Converts days since 1970-01-01 to a proleptic Gregorian (year, month, day).
/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn age_s(ms: u64) -> f64 {
    round(ms as f64 / 1000.0, 1)
}

fn round(value: f64, decimals: i32) -> f64 {
    let factor = 10f64.powi(decimals);
    (value * factor).round() / factor
}

#[cfg(test)]
mod tests {
    use carlink_core::GeoPoint;
    use carlink_core::vehicle::{DataSource, FixQuality, GeoFix, Sourced};

    use super::*;

    #[test]
    fn instructions_fill_placeholders() {
        let text = instructions(
            "Use {default_nav_app}; units {units}.",
            "waze",
            Units::Imperial,
            &json!({"fix": "none"}),
        );
        assert!(
            text.starts_with("Use waze; units miles and Fahrenheit."),
            "{text}"
        );
        assert!(text.contains("\"fix\":\"none\""));
    }

    #[test]
    fn fresh_fix_is_reported_and_stale_fix_is_marked() {
        let cfg = Config::default();
        let now = Stamp::new(100_000, 1_700_000_000_000);
        let state = VehicleState {
            position: Some(Sourced::new(
                GeoFix::new(GeoPoint::new(30.5, -97.25), FixQuality::Gps),
                DataSource::Gpsd,
                Stamp::new(99_500, 1_699_999_999_500),
            )),
            speed_mps: Some(Sourced::new(10.0, DataSource::Gpsd, now)),
            ..VehicleState::default()
        };
        let v = vehicle_json(&state, &cfg, now);
        assert_eq!(v["fix"], "ok");
        assert_eq!(v["lat"], 30.5);
        assert!((v["fix_age_s"].as_f64().unwrap() - 0.5).abs() < 1e-9);
        assert!(v.get("speed_mph").is_some(), "{v}");

        // Same data, read 60 s later: the fix is stale and nothing is invented.
        let later = Stamp::new(160_000, 1_700_000_060_000);
        let v = vehicle_json(&state, &cfg, later);
        assert_eq!(v["fix"], "stale");
        assert!(v.get("lat").is_none());
        assert!(v.get("speed_mph").is_none());
    }

    #[test]
    fn empty_state_says_no_fix() {
        let cfg = Config::default();
        let v = vehicle_json(&VehicleState::default(), &cfg, Stamp::new(1, 1));
        assert_eq!(v["fix"], "none");
        assert_eq!(v["motion"], "unknown");
    }

    #[test]
    fn full_state_includes_fresh_engine_data_and_lists_stale_fields() {
        let cfg = Config::default();
        let now = Stamp::new(100_000, 1_700_000_000_000);
        let old = Stamp::new(10_000, 1_699_999_000_000);
        let state = VehicleState {
            engine_rpm: Some(Sourced::new(812.0, DataSource::Gpsd, now)),
            coolant_temp_c: Some(Sourced::new(90.0, DataSource::Gpsd, now)),
            battery_volts: Some(Sourced::new(12.4, DataSource::Gpsd, old)),
            heading_deg: Some(Sourced::new(270.0, DataSource::Gpsd, now)),
            ..VehicleState::default()
        };
        let v = vehicle_json_full(&state, &cfg, now);
        assert_eq!(v["engine_rpm"], json!(812.0));
        assert!(v.get("coolant_temp_f").is_some() || v.get("coolant_temp_c").is_some());
        assert!(v.get("battery_volts").is_none(), "{v}");
        assert_eq!(v["stale"], json!(["battery_volts"]));
        assert_eq!(v["heading_deg"], json!(270.0));
        assert!(v.get("time_utc").is_some());
    }

    #[test]
    fn extra_entries_pass_through_by_key() {
        let cfg = Config::default();
        let now = Stamp::new(100_000, 1_700_000_000_000);
        let mut state = VehicleState::default();
        state.extra.insert(
            "tire_pressure_fl".into(),
            Sourced::new(2.4, DataSource::Gpsd, now),
        );
        let v = vehicle_json_full(&state, &cfg, now);
        assert_eq!(v["extra.tire_pressure_fl"], json!(2.4));
    }

    #[test]
    fn rfc3339_from_unix_milliseconds() {
        assert_eq!(utc_time(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_time(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
        assert_eq!(utc_time(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }
}
