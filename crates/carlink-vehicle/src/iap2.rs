//! Conversion of the car's iAP2 `VehicleStatusUpdate` (0xA101) into samples.
//!
//! `carlink-iap2` passes the raw integers through; this module applies the
//! configured units. Units are UNCONFIRMED for SYNC 4 (spec 02 §6.3), hence
//! `vehicle.iap2_range_unit`, `vehicle.iap2_temperature_divisor` and
//! `vehicle.iap2_temperature_unit` (raw / divisor first, then the unit to °C).
//!
//! Parameter 9 (`range_gasoline`, u16 in km by the schema) is used as the range
//! when parameter 3 is absent. Parameter 13 (fuel-specific range warning, one
//! byte) is used as the range warning when the plain flag is absent. Every other
//! parameter of one, two or four bytes whose id is at most [`MAX_EXTRA_ID`] is
//! published as an `Extra` sample named `iap2_status_<id>` (with readable names
//! for the ids known so far), so the assistant sees it and units can be worked
//! out from the truck. The schema ends at id 30; larger ids are never published,
//! which bounds the set of car-chosen names. The hub's first-contact log still
//! shows them.
//!
//! Sentinel and implausible values are dropped: range `0xFFFF` or above
//! [`MAX_RANGE_KM`], temperatures `0x7FFF` or, after conversion to °C, outside
//! [`MIN_TEMP_C`]..=[`MAX_TEMP_C`]. Each one is reported in
//! [`StatusConversion::dropped`] with its raw value, so the hub can log it: a
//! dropped value is the usual sign of a wrong unit knob.

use carlink_core::config::VehicleConfig;
use carlink_core::vehicle::{Iap2VehicleStatus, VehicleSample};

/// iAP2 parameter id of the gasoline range.
pub const PARAM_RANGE_GASOLINE: u16 = 9;
/// iAP2 parameter id of the fuel-specific range warning (one byte).
pub const PARAM_RANGE_WARNING_FUEL: u16 = 13;
/// Largest parameter id published as an `Extra` sample.
pub const MAX_EXTRA_ID: u16 = 63;
/// Ranges above this (after conversion to km) are treated as garbage.
pub const MAX_RANGE_KM: f32 = 3000.0;
/// Coldest plausible outside or cabin temperature, °C.
pub const MIN_TEMP_C: f32 = -60.0;
/// Hottest plausible outside or cabin temperature, °C.
pub const MAX_TEMP_C: f32 = 85.0;
/// The "no value" sentinel of a 16-bit range.
const SENTINEL_RANGE: u16 = 0xFFFF;
/// The "no value" sentinel of a signed 16-bit temperature.
const SENTINEL_TEMP: i16 = 0x7FFF;

/// A mapped parameter whose value can be dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatusField {
    /// Parameter 3, or 9 when 3 is absent.
    Range,
    /// Parameter 4.
    OutsideTemperature,
    /// Parameter 5.
    InsideTemperature,
}

impl StatusField {
    /// Name used in logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Range => "range",
            Self::OutsideTemperature => "outside_temperature",
            Self::InsideTemperature => "inside_temperature",
        }
    }

    /// Whether `sample` is what this field converts to.
    pub fn produces(self, sample: &VehicleSample) -> bool {
        matches!(
            (self, sample),
            (Self::Range, VehicleSample::RangeKm(_))
                | (Self::OutsideTemperature, VehicleSample::OutsideTempC(_))
                | (Self::InsideTemperature, VehicleSample::InsideTempC(_))
        )
    }
}

/// Why a value was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DropReason {
    /// The "no value" sentinel.
    Sentinel,
    /// Outside the plausible window after conversion.
    Implausible,
}

impl DropReason {
    /// Name used in logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sentinel => "sentinel",
            Self::Implausible => "implausible",
        }
    }
}

/// A value the car sent that did not become a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dropped {
    /// Which parameter.
    pub field: StatusField,
    /// The integer as the car sent it.
    pub raw: i32,
    /// Why.
    pub reason: DropReason,
}

/// The result of [`convert_status`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StatusConversion {
    /// The usable values.
    pub samples: Vec<VehicleSample>,
    /// The values that were present but not usable.
    pub dropped: Vec<Dropped>,
}

/// Converts one status update. Absent parameters give nothing; sentinel and
/// implausible ones are listed in [`StatusConversion::dropped`].
pub fn convert_status(status: &Iap2VehicleStatus, cfg: &VehicleConfig) -> StatusConversion {
    let mut out = Vec::with_capacity(4);
    let mut dropped = Vec::new();
    if status.range == Some(SENTINEL_RANGE) {
        dropped.push(Dropped {
            field: StatusField::Range,
            raw: i32::from(SENTINEL_RANGE),
            reason: DropReason::Sentinel,
        });
    }
    let range = status
        .range
        .filter(|r| *r != SENTINEL_RANGE)
        .or_else(|| range_from_other(status));
    if let Some(r) = range {
        let km = cfg.iap2_range_unit.to_km(f32::from(r));
        if km.is_finite() && km <= MAX_RANGE_KM {
            out.push(VehicleSample::RangeKm(km));
        } else {
            dropped.push(Dropped {
                field: StatusField::Range,
                raw: i32::from(r),
                reason: DropReason::Implausible,
            });
        }
    }
    let mut take_temperature = |field, raw: Option<i16>| {
        let raw = raw?;
        match temperature(raw, cfg) {
            Ok(celsius) => Some(celsius),
            Err(reason) => {
                dropped.push(Dropped {
                    field,
                    raw: i32::from(raw),
                    reason,
                });
                None
            }
        }
    };
    if let Some(t) = take_temperature(StatusField::OutsideTemperature, status.outside_temperature) {
        out.push(VehicleSample::OutsideTempC(t));
    }
    if let Some(t) = take_temperature(StatusField::InsideTemperature, status.inside_temperature) {
        out.push(VehicleSample::InsideTempC(t));
    }
    if let Some(w) = status.range_warning.or_else(|| warning_from_other(status)) {
        out.push(VehicleSample::RangeWarning(w));
    }
    for (id, bytes) in &status.other {
        if *id > MAX_EXTRA_ID {
            continue;
        }
        let Some(value) = be_uint(bytes) else {
            continue;
        };
        if is_range_id(*id) && value == u64::from(SENTINEL_RANGE) {
            continue;
        }
        out.push(VehicleSample::Extra {
            name: extra_name(*id),
            value: value as f64,
        });
    }
    StatusConversion {
        samples: out,
        dropped,
    }
}

/// Stable snake_case name of an unmapped iAP2 status parameter.
pub fn extra_name(id: u16) -> String {
    match id {
        10 => "iap2_range_diesel_raw".into(),
        11 => "iap2_range_electric_raw".into(),
        12 => "iap2_range_cng_raw".into(),
        18 => "iap2_barometric_pressure_raw".into(),
        20 => "iap2_passenger_seat".into(),
        _ => format!("iap2_status_{id}"),
    }
}

fn is_range_id(id: u16) -> bool {
    matches!(id, PARAM_RANGE_GASOLINE | 10..=12)
}

/// Big-endian unsigned integer of a 1, 2 or 4 byte parameter.
fn be_uint(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        1 | 2 | 4 => Some(bytes.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b))),
        _ => None,
    }
}

/// Degrees Celsius of a raw temperature: divided, converted from the configured
/// unit, then checked against the plausible window.
fn temperature(raw: i16, cfg: &VehicleConfig) -> Result<f32, DropReason> {
    if raw == SENTINEL_TEMP {
        return Err(DropReason::Sentinel);
    }
    let divisor = if cfg.iap2_temperature_divisor.is_finite() && cfg.iap2_temperature_divisor > 0.0
    {
        cfg.iap2_temperature_divisor
    } else {
        1.0
    };
    let celsius = cfg
        .iap2_temperature_unit
        .to_celsius(f32::from(raw) / divisor);
    if (MIN_TEMP_C..=MAX_TEMP_C).contains(&celsius) {
        Ok(celsius)
    } else {
        Err(DropReason::Implausible)
    }
}

fn range_from_other(status: &Iap2VehicleStatus) -> Option<u16> {
    status
        .other
        .iter()
        .find(|(id, _)| *id == PARAM_RANGE_GASOLINE)
        .and_then(|(_, bytes)| match bytes.as_slice() {
            [hi, lo] => Some(u16::from_be_bytes([*hi, *lo])),
            _ => None,
        })
        .filter(|r| *r != SENTINEL_RANGE)
}

fn warning_from_other(status: &Iap2VehicleStatus) -> Option<bool> {
    status
        .other
        .iter()
        .find(|(id, _)| *id == PARAM_RANGE_WARNING_FUEL)
        .and_then(|(_, bytes)| match bytes.as_slice() {
            [b] => Some(*b != 0),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::config::{DistanceUnit, TemperatureUnit};

    fn status_samples(status: &Iap2VehicleStatus, cfg: &VehicleConfig) -> Vec<VehicleSample> {
        convert_status(status, cfg).samples
    }

    fn dropped(field: StatusField, raw: i32, reason: DropReason) -> Dropped {
        Dropped { field, raw, reason }
    }

    #[test]
    fn fahrenheit_is_converted_after_the_divisor() {
        let status = Iap2VehicleStatus {
            outside_temperature: Some(95),
            inside_temperature: Some(-40),
            ..Iap2VehicleStatus::default()
        };
        // 95 is above the Celsius window but a normal Fahrenheit day
        assert_eq!(
            status_samples(&status, &VehicleConfig::default()),
            vec![VehicleSample::InsideTempC(-40.0)]
        );
        let fahrenheit = VehicleConfig {
            iap2_temperature_unit: TemperatureUnit::Fahrenheit,
            ..VehicleConfig::default()
        };
        assert_eq!(
            status_samples(&status, &fahrenheit),
            vec![
                VehicleSample::OutsideTempC(35.0),
                VehicleSample::InsideTempC(-40.0),
            ]
        );
        // tenths of a degree Fahrenheit: 500 is 50 F, 10 C
        let tenths = VehicleConfig {
            iap2_temperature_divisor: 10.0,
            ..fahrenheit
        };
        let status = Iap2VehicleStatus {
            outside_temperature: Some(500),
            // 200 F is 93 C: the window applies to the Celsius result
            inside_temperature: Some(2000),
            ..Iap2VehicleStatus::default()
        };
        let got = convert_status(&status, &tenths);
        assert_eq!(got.samples, vec![VehicleSample::OutsideTempC(10.0)]);
        assert_eq!(
            got.dropped,
            vec![dropped(
                StatusField::InsideTemperature,
                2000,
                DropReason::Implausible
            )]
        );
    }

    #[test]
    fn dropped_values_are_reported_with_their_raw_integer() {
        let status = Iap2VehicleStatus {
            range: Some(0xFFFF),
            outside_temperature: Some(0x7FFF),
            inside_temperature: Some(250),
            ..Iap2VehicleStatus::default()
        };
        let got = convert_status(&status, &VehicleConfig::default());
        assert!(got.samples.is_empty());
        assert_eq!(
            got.dropped,
            vec![
                dropped(StatusField::Range, 0xFFFF, DropReason::Sentinel),
                dropped(
                    StatusField::OutsideTemperature,
                    0x7FFF,
                    DropReason::Sentinel
                ),
                dropped(StatusField::InsideTemperature, 250, DropReason::Implausible),
            ]
        );
        let huge = Iap2VehicleStatus {
            range: Some(5000),
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            convert_status(&huge, &VehicleConfig::default()).dropped,
            vec![dropped(StatusField::Range, 5000, DropReason::Implausible)]
        );
    }

    #[test]
    fn range_and_temperatures_with_default_units() {
        let status = Iap2VehicleStatus {
            range: Some(420),
            outside_temperature: Some(-3),
            inside_temperature: Some(21),
            range_warning: Some(false),
            other: vec![],
        };
        let s = status_samples(&status, &VehicleConfig::default());
        assert_eq!(
            s,
            vec![
                VehicleSample::RangeKm(420.0),
                VehicleSample::OutsideTempC(-3.0),
                VehicleSample::InsideTempC(21.0),
                VehicleSample::RangeWarning(false),
            ]
        );
    }

    #[test]
    fn configured_units_and_divisor_apply() {
        let cfg = VehicleConfig {
            iap2_range_unit: DistanceUnit::Miles,
            iap2_temperature_divisor: 10.0,
            ..VehicleConfig::default()
        };
        let status = Iap2VehicleStatus {
            range: Some(100),
            outside_temperature: Some(-35),
            ..Iap2VehicleStatus::default()
        };
        let s = status_samples(&status, &cfg);
        assert!(matches!(s[0], VehicleSample::RangeKm(v) if (v - 160.934).abs() < 0.01));
        assert_eq!(s[1], VehicleSample::OutsideTempC(-3.5));
    }

    #[test]
    fn zero_or_nan_divisor_falls_back_to_one() {
        let cfg = VehicleConfig {
            iap2_temperature_divisor: 0.0,
            ..VehicleConfig::default()
        };
        let status = Iap2VehicleStatus {
            outside_temperature: Some(7),
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&status, &cfg),
            vec![VehicleSample::OutsideTempC(7.0)]
        );
        let cfg = VehicleConfig {
            iap2_temperature_divisor: f32::NAN,
            ..VehicleConfig::default()
        };
        assert_eq!(
            status_samples(&status, &cfg),
            vec![VehicleSample::OutsideTempC(7.0)]
        );
    }

    #[test]
    fn gasoline_range_is_used_when_the_plain_range_is_missing() {
        let status = Iap2VehicleStatus {
            other: vec![(9, vec![0x01, 0xA4])],
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&status, &VehicleConfig::default()),
            vec![
                VehicleSample::RangeKm(420.0),
                VehicleSample::Extra {
                    name: "iap2_status_9".into(),
                    value: 420.0,
                },
            ]
        );
        // a plain range wins over the gasoline one
        let both = Iap2VehicleStatus {
            range: Some(300),
            other: vec![(9, vec![0x01, 0xA4])],
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&both, &VehicleConfig::default())[0],
            VehicleSample::RangeKm(300.0)
        );
        // wrong length is ignored (no range, no extra)
        let odd = Iap2VehicleStatus {
            other: vec![(9, vec![0x01, 0x02, 0x03])],
            ..Iap2VehicleStatus::default()
        };
        assert!(status_samples(&odd, &VehicleConfig::default()).is_empty());
    }

    #[test]
    fn empty_update_gives_nothing() {
        assert!(
            status_samples(&Iap2VehicleStatus::default(), &VehicleConfig::default()).is_empty()
        );
    }

    #[test]
    fn range_sentinel_is_dropped_and_gasoline_takes_over() {
        let cfg = VehicleConfig::default();
        let sentinel = Iap2VehicleStatus {
            range: Some(0xFFFF),
            ..Iap2VehicleStatus::default()
        };
        assert!(status_samples(&sentinel, &cfg).is_empty());
        let fallback = Iap2VehicleStatus {
            range: Some(0xFFFF),
            other: vec![(9, vec![0x00, 0x64])],
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&fallback, &cfg)[0],
            VehicleSample::RangeKm(100.0)
        );
        // a gasoline sentinel is not published as an extra either
        let raw_sentinel = Iap2VehicleStatus {
            other: vec![(9, vec![0xFF, 0xFF])],
            ..Iap2VehicleStatus::default()
        };
        assert!(status_samples(&raw_sentinel, &cfg).is_empty());
    }

    #[test]
    fn implausible_range_is_dropped() {
        let cfg = VehicleConfig::default();
        let huge = Iap2VehicleStatus {
            range: Some(3001),
            ..Iap2VehicleStatus::default()
        };
        assert!(status_samples(&huge, &cfg).is_empty());
        let ok = Iap2VehicleStatus {
            range: Some(3000),
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&ok, &cfg),
            vec![VehicleSample::RangeKm(3000.0)]
        );
    }

    #[test]
    fn temperature_sentinel_and_out_of_range_are_dropped() {
        let cfg = VehicleConfig::default();
        let sentinel = Iap2VehicleStatus {
            outside_temperature: Some(0x7FFF),
            inside_temperature: Some(90),
            ..Iap2VehicleStatus::default()
        };
        assert!(status_samples(&sentinel, &cfg).is_empty());
        let edge = Iap2VehicleStatus {
            outside_temperature: Some(-60),
            inside_temperature: Some(85),
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&edge, &cfg),
            vec![
                VehicleSample::OutsideTempC(-60.0),
                VehicleSample::InsideTempC(85.0),
            ]
        );
    }

    #[test]
    fn temperature_plausibility_uses_the_divisor() {
        // raw 500 with divisor 10 is 50 C; raw 500 with divisor 1 is implausible
        let scaled = VehicleConfig {
            iap2_temperature_divisor: 10.0,
            ..VehicleConfig::default()
        };
        let status = Iap2VehicleStatus {
            outside_temperature: Some(500),
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&status, &scaled),
            vec![VehicleSample::OutsideTempC(50.0)]
        );
        assert!(status_samples(&status, &VehicleConfig::default()).is_empty());
    }

    #[test]
    fn fuel_range_warning_byte_is_used_when_the_flag_is_missing() {
        let cfg = VehicleConfig::default();
        let on = Iap2VehicleStatus {
            other: vec![(13, vec![1])],
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&on, &cfg),
            vec![
                VehicleSample::RangeWarning(true),
                VehicleSample::Extra {
                    name: "iap2_status_13".into(),
                    value: 1.0,
                },
            ]
        );
        let flag = Iap2VehicleStatus {
            range_warning: Some(false),
            other: vec![(13, vec![1])],
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&flag, &cfg)[0],
            VehicleSample::RangeWarning(false)
        );
        let two_bytes = Iap2VehicleStatus {
            other: vec![(13, vec![0, 1])],
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&two_bytes, &cfg),
            vec![VehicleSample::Extra {
                name: "iap2_status_13".into(),
                value: 1.0,
            }]
        );
    }

    #[test]
    fn unmapped_parameters_become_named_extras() {
        let status = Iap2VehicleStatus {
            other: vec![
                (10, vec![0x00, 0x2A]),
                (11, vec![0x00, 0x07]),
                (12, vec![0x01]),
                (18, vec![0x00, 0x00, 0x03, 0xE8]),
                (20, vec![0x02]),
                (21, vec![0x00, 0x09]),
                (22, vec![1, 2, 3]),
            ],
            ..Iap2VehicleStatus::default()
        };
        let names: Vec<(String, f64)> = status_samples(&status, &VehicleConfig::default())
            .into_iter()
            .filter_map(|s| match s {
                VehicleSample::Extra { name, value } => Some((name, value)),
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            vec![
                ("iap2_range_diesel_raw".to_string(), 42.0),
                ("iap2_range_electric_raw".to_string(), 7.0),
                ("iap2_range_cng_raw".to_string(), 1.0),
                ("iap2_barometric_pressure_raw".to_string(), 1000.0),
                ("iap2_passenger_seat".to_string(), 2.0),
                ("iap2_status_21".to_string(), 9.0),
            ]
        );
    }

    #[test]
    fn ids_beyond_the_schema_are_not_published() {
        let status = Iap2VehicleStatus {
            other: vec![
                (63, vec![0x05]),
                (64, vec![0x06]),
                (0x1234, vec![0x00, 0x07]),
                (u16::MAX, vec![0x08]),
            ],
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&status, &VehicleConfig::default()),
            vec![VehicleSample::Extra {
                name: "iap2_status_63".into(),
                value: 5.0,
            }]
        );
        // 200 distinct ids give at most MAX_EXTRA_ID + 1 names
        let many = Iap2VehicleStatus {
            other: (0..200u16).map(|id| (id, vec![1])).collect(),
            ..Iap2VehicleStatus::default()
        };
        assert_eq!(
            status_samples(&many, &VehicleConfig::default()).len(),
            usize::from(MAX_EXTRA_ID) + 1 + 1 // + the fuel range warning from id 13
        );
    }

    #[test]
    fn extra_range_sentinels_are_not_published() {
        let status = Iap2VehicleStatus {
            other: vec![(10, vec![0xFF, 0xFF]), (11, vec![0xFF, 0xFF])],
            ..Iap2VehicleStatus::default()
        };
        assert!(status_samples(&status, &VehicleConfig::default()).is_empty());
    }
}
