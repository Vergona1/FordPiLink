//! Vehicle state: everything we learn from the car, with per-field provenance.
//!
//! Producers (`carlink-iap2` location and vehicle-status messages, the CarPlay
//! `/info` reply, the optional ELM327 OBD-II adapter, optional gpsd) emit
//! [`VehicleReading`]s. `carlink-vehicle` parses, converts units and calls
//! [`VehicleBus::apply`]; consumers (navigation, assistant tools, the shell)
//! read snapshots or subscribe to the `tokio::sync::watch` channel. Whoever needs
//! whole position reports instead of merged fields reads [`VehicleBus::epochs`].
//!
//! Units are SI/metric everywhere: metres, m/s, degrees, °C, km, litres, kPa,
//! volts. Conversion to miles and °F happens only at the presentation edge.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::nav::GeoPoint;
use crate::time::Stamp;

/// Where a value came from. Order of declaration is not the priority; see
/// [`DataSource::rank`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSource {
    /// NMEA sentences from the car over iAP2 `LocationInformation` (0xFFFB).
    Iap2Location,
    /// iAP2 `VehicleStatusUpdate` (0xA101): range, temperatures, warnings.
    Iap2VehicleStatus,
    /// The CarPlay `/info` reply and mode changes (night mode, limited UI).
    CarPlayInfo,
    /// ELM327 OBD-II adapter.
    Obd2,
    /// A GNSS receiver through gpsd.
    Gpsd,
    /// Computed by us from other fields (range from fuel level, parked from speed).
    Derived,
    /// Bench replay or a test.
    Mock,
}

impl DataSource {
    /// Trust ranking used when two sources report the same field: higher wins.
    /// The car's own fused values beat OBD polling, which beats an external
    /// GNSS receiver, which beats our own estimates.
    pub const fn rank(self) -> u8 {
        match self {
            Self::Iap2Location | Self::Iap2VehicleStatus => 50,
            Self::CarPlayInfo => 45,
            Self::Obd2 => 40,
            Self::Gpsd => 30,
            Self::Derived => 10,
            Self::Mock => 1,
        }
    }

    /// Stable name used in logs, IPC and tool results.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Iap2Location => "iap2_location",
            Self::Iap2VehicleStatus => "iap2_vehicle_status",
            Self::CarPlayInfo => "carplay_info",
            Self::Obd2 => "obd2",
            Self::Gpsd => "gpsd",
            Self::Derived => "derived",
            Self::Mock => "mock",
        }
    }
}

/// A value with its source and the time it was received.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sourced<T> {
    /// The value, in the unit documented on the [`VehicleState`] field.
    pub value: T,
    /// Who reported it.
    pub source: DataSource,
    /// When we received it.
    pub at: Stamp,
}

impl<T> Sourced<T> {
    /// Builds a sourced value.
    pub const fn new(value: T, source: DataSource, at: Stamp) -> Self {
        Self { value, source, at }
    }

    /// `true` when the value is no older than `max_age_ms` at `now`.
    pub const fn is_fresh(&self, now: Stamp, max_age_ms: u64) -> bool {
        !self.at.is_stale(now, max_age_ms)
    }
}

/// Quality of a position fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixQuality {
    /// No usable position.
    #[default]
    None,
    /// Satellite fix (GGA quality 1) or gpsd 2D/3D.
    Gps,
    /// Differential / SBAS (GGA quality 2).
    Dgps,
    /// Dead reckoning or fused with wheel sensors (GGA quality 6); the usual
    /// value from a head unit.
    DeadReckoning,
    /// Any other valid quality the source reported.
    Other,
}

impl FixQuality {
    /// `true` when the position may be used.
    pub const fn is_valid(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// A position fix.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GeoFix {
    /// WGS84 position.
    pub point: GeoPoint,
    /// Altitude above mean sea level, metres.
    pub altitude_m: Option<f32>,
    /// Estimated horizontal error, metres.
    pub accuracy_m: Option<f32>,
    /// Horizontal dilution of precision.
    pub hdop: Option<f32>,
    /// Satellites used.
    pub satellites: Option<u8>,
    /// Fix quality.
    pub quality: FixQuality,
}

impl GeoFix {
    /// A fix with only a position and a quality.
    pub const fn new(point: GeoPoint, quality: FixQuality) -> Self {
        Self {
            point,
            altitude_m: None,
            accuracy_m: None,
            hdop: None,
            satellites: None,
            quality,
        }
    }
}

/// Transmission position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gear {
    /// Park.
    Park,
    /// Reverse.
    Reverse,
    /// Neutral.
    Neutral,
    /// Any forward gear.
    Drive,
    /// The source reported a value it marks as unknown (`U` in `$PASCD`).
    Unknown,
}

impl Gear {
    /// Parses the single-letter gear of the `$PASCD` sentence (P/R/N/D/U).
    pub const fn from_pascd(letter: u8) -> Self {
        match letter.to_ascii_uppercase() {
            b'P' => Self::Park,
            b'R' => Self::Reverse,
            b'N' => Self::Neutral,
            b'D' => Self::Drive,
            _ => Self::Unknown,
        }
    }
}

/// Coarse motion state derived from gear and speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionState {
    /// Gear is Park (or the parked flag is set).
    Parked,
    /// Not in Park (or gear unknown) and speed below the threshold.
    Stopped,
    /// Speed at or above the threshold.
    Moving,
    /// No fresh gear or speed information.
    Unknown,
}

impl MotionState {
    /// The car is known to stand. Not when nothing is known.
    pub const fn stands(self) -> bool {
        matches!(self, Self::Parked | Self::Stopped)
    }
}

/// What the car told us about itself (CarPlay `/info`, iAP2 identification).
/// Free-form because every head unit differs; unknown keys go to `extra`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CarInfo {
    /// Display name of the head unit (`/info.name`).
    pub name: Option<String>,
    /// Manufacturer (`/info.manufacturer`, iAP2 identification).
    pub manufacturer: Option<String>,
    /// Model (`/info.model`).
    pub model: Option<String>,
    /// Firmware revision.
    pub firmware: Option<String>,
    /// Hardware revision.
    pub hardware: Option<String>,
    /// Serial number or device id, if offered.
    pub serial: Option<String>,
    /// AirPlay source version of the receiver (`srcvers`).
    pub source_version: Option<String>,
    /// `true` for right-hand-drive (`/info.rightHandDrive`).
    pub right_hand_drive: Option<bool>,
    /// Feature strings and anything else worth showing, as text.
    pub extra: BTreeMap<String, String>,
}

/// Raw values of an iAP2 `VehicleStatusUpdate` (0xA101), exactly as the car
/// sent them. Units are unconfirmed for SYNC 4, so `carlink-iap2` passes the
/// integers through and `carlink-vehicle` converts them using
/// `vehicle.iap2_*` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Iap2VehicleStatus {
    /// Parameter 3: range.
    pub range: Option<u16>,
    /// Parameter 4: outside temperature.
    pub outside_temperature: Option<i16>,
    /// Parameter 5: inside temperature.
    pub inside_temperature: Option<i16>,
    /// Parameter 6: range warning.
    pub range_warning: Option<bool>,
    /// Every other parameter as `(id, raw big-endian bytes)`.
    pub other: Vec<(u16, Vec<u8>)>,
}

/// One measurement, already converted to the unit of the matching
/// [`VehicleState`] field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "field", content = "value", rename_all = "snake_case")]
pub enum VehicleSample {
    /// Position fix.
    Position(GeoFix),
    /// Speed over ground, m/s.
    SpeedMps(f32),
    /// Heading, degrees true, 0..360.
    HeadingDeg(f32),
    /// Fuel level, percent of tank, 0..100.
    FuelLevelPct(f32),
    /// Distance to empty, km.
    RangeKm(f32),
    /// Low-range warning from the car.
    RangeWarning(bool),
    /// Outside air temperature, °C.
    OutsideTempC(f32),
    /// Cabin temperature, °C.
    InsideTempC(f32),
    /// Transmission position.
    Gear(Gear),
    /// Explicit parked flag (parking brake or equivalent).
    Parked(bool),
    /// Engine speed, rpm.
    EngineRpm(f32),
    /// Coolant temperature, °C.
    CoolantTempC(f32),
    /// Calculated engine load, percent.
    EngineLoadPct(f32),
    /// Throttle position, percent.
    ThrottlePct(f32),
    /// Intake air temperature, °C.
    IntakeTempC(f32),
    /// Fuel rate, litres per hour.
    FuelRateLph(f32),
    /// Control-module (battery) voltage, volts.
    BatteryVolts(f32),
    /// Odometer, km.
    OdometerKm(f64),
    /// Barometric pressure, kPa.
    BarometricKpa(f32),
    /// Night mode / headlights as reported to CarPlay.
    NightMode(bool),
    /// UTC time from GNSS, milliseconds since the Unix epoch.
    UtcUnixMs(u64),
    /// Any further numeric value (extra OBD PIDs, EV data, tyre pressure).
    Extra {
        /// Stable snake_case name, e.g. `obd_fuel_pressure_kpa`.
        name: String,
        /// The value in the unit the name states.
        value: f64,
    },
}

/// A measurement with provenance. The unit of exchange between sources and the bus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VehicleReading {
    /// Who measured it.
    pub source: DataSource,
    /// When we received it.
    pub at: Stamp,
    /// The measurement.
    pub sample: VehicleSample,
}

impl VehicleReading {
    /// A reading stamped now.
    pub fn now(source: DataSource, sample: VehicleSample) -> Self {
        Self {
            source,
            at: Stamp::now(),
            sample,
        }
    }
}

/// One wheel speed sample of an [`Epoch`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WheelSample {
    /// GPS time of the sample, on the same scale as [`Epoch::gps_ms`].
    pub gps_ms: u64,
    /// Speed, m/s; a magnitude, also in reverse. As the car counts it, not
    /// scaled to GPS speed.
    pub speed_mps: f32,
}

/// One whole report of the car or of a GNSS receiver: what belongs to the same
/// moment, unmerged and with the time at which it was measured.
#[derive(Debug, Clone, PartialEq)]
pub struct Epoch {
    /// Who reported it.
    pub source: DataSource,
    /// When its first part was received.
    pub arrived: Stamp,
    /// GPS time of the position, ms since the Unix epoch. The date is a guess
    /// from the local clock until the source has sent one.
    pub gps_ms: u64,
    /// The position; `None` without a fix, for example in a tunnel.
    pub position: Option<GeoFix>,
    /// Course over ground, degrees true; the heading when no course came.
    pub course_deg: Option<f32>,
    /// Speed over ground measured by GPS, m/s.
    pub gps_speed_mps: Option<f32>,
    /// Wheel speeds, oldest first. They start at about `gps_ms`. The zeros at
    /// the end of a report can be empty slots, so they are left out; a report
    /// of only zeros is kept whole, and the next one replaces what it overlaps.
    pub wheel: Vec<WheelSample>,
}

/// Reports kept for a slow reader of [`VehicleBus::epochs`]; about 20 s.
const EPOCH_CHANNEL: usize = 32;

/// Receives every [`Epoch`] published after it was made.
#[derive(Debug)]
pub struct EpochReceiver(broadcast::Receiver<Epoch>);

impl EpochReceiver {
    /// Waits for the next report. A reader that fell behind continues with the
    /// oldest one still kept. `None` when every bus handle is gone. Safe to
    /// cancel, so it can stand in a `select!`.
    pub async fn next(&mut self) -> Option<Epoch> {
        loop {
            match self.0.recv().await {
                Ok(epoch) => return Some(epoch),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// The next report if one is waiting.
    pub fn try_next(&mut self) -> Option<Epoch> {
        loop {
            match self.0.try_recv() {
                Ok(epoch) => return Some(epoch),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => return None,
            }
        }
    }
}

/// Everything known about the vehicle right now.
///
/// Every field is optional: `None` means no source has reported it since boot.
/// A reported field stays until replaced; consumers decide how old is too old
/// with [`Sourced::is_fresh`] or the helper methods taking `max_age_ms`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VehicleState {
    /// Position fix.
    pub position: Option<Sourced<GeoFix>>,
    /// Speed over ground, m/s.
    pub speed_mps: Option<Sourced<f32>>,
    /// Heading, degrees true.
    pub heading_deg: Option<Sourced<f32>>,
    /// Fuel level, percent.
    pub fuel_level_pct: Option<Sourced<f32>>,
    /// Distance to empty, km.
    pub range_km: Option<Sourced<f32>>,
    /// Low-range warning.
    pub range_warning: Option<Sourced<bool>>,
    /// Outside temperature, °C.
    pub outside_temp_c: Option<Sourced<f32>>,
    /// Cabin temperature, °C.
    pub inside_temp_c: Option<Sourced<f32>>,
    /// Transmission position.
    pub gear: Option<Sourced<Gear>>,
    /// Explicit parked flag.
    pub parked: Option<Sourced<bool>>,
    /// Engine speed, rpm.
    pub engine_rpm: Option<Sourced<f32>>,
    /// Coolant temperature, °C.
    pub coolant_temp_c: Option<Sourced<f32>>,
    /// Engine load, percent.
    pub engine_load_pct: Option<Sourced<f32>>,
    /// Throttle, percent.
    pub throttle_pct: Option<Sourced<f32>>,
    /// Intake air temperature, °C.
    pub intake_temp_c: Option<Sourced<f32>>,
    /// Fuel rate, L/h.
    pub fuel_rate_lph: Option<Sourced<f32>>,
    /// Battery voltage, V.
    pub battery_volts: Option<Sourced<f32>>,
    /// Odometer, km.
    pub odometer_km: Option<Sourced<f64>>,
    /// Barometric pressure, kPa.
    pub barometric_kpa: Option<Sourced<f32>>,
    /// Night mode.
    pub night_mode: Option<Sourced<bool>>,
    /// GNSS UTC time, ms since the Unix epoch.
    pub utc_unix_ms: Option<Sourced<u64>>,
    /// Further numeric values by name.
    pub extra: BTreeMap<String, Sourced<f64>>,
    /// What the car told us about itself.
    pub car: Option<Arc<CarInfo>>,
}

fn merge<T: PartialEq>(
    slot: &mut Option<Sourced<T>>,
    value: T,
    source: DataSource,
    at: Stamp,
    stale_after_ms: u64,
) -> bool {
    if let Some(current) = slot {
        let outranked = source.rank() < current.source.rank();
        if outranked && current.is_fresh(at, stale_after_ms) {
            return false;
        }
        let changed = current.value != value || current.source != source;
        *current = Sourced::new(value, source, at);
        // A refreshed timestamp alone is not reported as a change, so watchers
        // are not woken at 1 Hz by an unchanged temperature.
        changed
    } else {
        *slot = Some(Sourced::new(value, source, at));
        true
    }
}

fn finite(value: f32) -> Option<f32> {
    value.is_finite().then_some(value)
}

fn clamp_pct(value: f32) -> Option<f32> {
    finite(value).map(|v| v.clamp(0.0, 100.0))
}

impl VehicleState {
    /// Merges one reading. Returns `true` when a value or its source changed.
    ///
    /// Rule: a reading replaces the stored value unless the stored value comes
    /// from a higher-ranked source ([`DataSource::rank`]) and is still fresher
    /// than `stale_after_ms`. Non-finite numbers and out-of-range coordinates
    /// are dropped; percentages are clamped; headings are wrapped to 0..360.
    pub fn apply(&mut self, reading: &VehicleReading, stale_after_ms: u64) -> bool {
        let (src, at, stale) = (reading.source, reading.at, stale_after_ms);
        match &reading.sample {
            VehicleSample::Position(fix) => {
                if !fix.point.is_valid() || !fix.quality.is_valid() {
                    return false;
                }
                merge(&mut self.position, *fix, src, at, stale)
            }
            VehicleSample::SpeedMps(v) => match finite(*v) {
                Some(v) => merge(&mut self.speed_mps, v.max(0.0), src, at, stale),
                None => false,
            },
            VehicleSample::HeadingDeg(v) => match finite(*v) {
                Some(v) => merge(&mut self.heading_deg, v.rem_euclid(360.0), src, at, stale),
                None => false,
            },
            VehicleSample::FuelLevelPct(v) => match clamp_pct(*v) {
                Some(v) => merge(&mut self.fuel_level_pct, v, src, at, stale),
                None => false,
            },
            VehicleSample::RangeKm(v) => match finite(*v) {
                Some(v) => merge(&mut self.range_km, v.max(0.0), src, at, stale),
                None => false,
            },
            VehicleSample::RangeWarning(v) => merge(&mut self.range_warning, *v, src, at, stale),
            VehicleSample::OutsideTempC(v) => match finite(*v) {
                Some(v) => merge(&mut self.outside_temp_c, v, src, at, stale),
                None => false,
            },
            VehicleSample::InsideTempC(v) => match finite(*v) {
                Some(v) => merge(&mut self.inside_temp_c, v, src, at, stale),
                None => false,
            },
            VehicleSample::Gear(v) => merge(&mut self.gear, *v, src, at, stale),
            VehicleSample::Parked(v) => merge(&mut self.parked, *v, src, at, stale),
            VehicleSample::EngineRpm(v) => match finite(*v) {
                Some(v) => merge(&mut self.engine_rpm, v.max(0.0), src, at, stale),
                None => false,
            },
            VehicleSample::CoolantTempC(v) => match finite(*v) {
                Some(v) => merge(&mut self.coolant_temp_c, v, src, at, stale),
                None => false,
            },
            VehicleSample::EngineLoadPct(v) => match clamp_pct(*v) {
                Some(v) => merge(&mut self.engine_load_pct, v, src, at, stale),
                None => false,
            },
            VehicleSample::ThrottlePct(v) => match clamp_pct(*v) {
                Some(v) => merge(&mut self.throttle_pct, v, src, at, stale),
                None => false,
            },
            VehicleSample::IntakeTempC(v) => match finite(*v) {
                Some(v) => merge(&mut self.intake_temp_c, v, src, at, stale),
                None => false,
            },
            VehicleSample::FuelRateLph(v) => match finite(*v) {
                Some(v) => merge(&mut self.fuel_rate_lph, v.max(0.0), src, at, stale),
                None => false,
            },
            VehicleSample::BatteryVolts(v) => match finite(*v) {
                Some(v) => merge(&mut self.battery_volts, v, src, at, stale),
                None => false,
            },
            VehicleSample::OdometerKm(v) => {
                if v.is_finite() && *v >= 0.0 {
                    merge(&mut self.odometer_km, *v, src, at, stale)
                } else {
                    false
                }
            }
            VehicleSample::BarometricKpa(v) => match finite(*v) {
                Some(v) => merge(&mut self.barometric_kpa, v, src, at, stale),
                None => false,
            },
            VehicleSample::NightMode(v) => merge(&mut self.night_mode, *v, src, at, stale),
            VehicleSample::UtcUnixMs(v) => merge(&mut self.utc_unix_ms, *v, src, at, stale),
            VehicleSample::Extra { name, value } => {
                if !value.is_finite() || name.is_empty() || name.len() > 64 {
                    return false;
                }
                let mut slot = self.extra.remove(name);
                let changed = merge(&mut slot, *value, src, at, stale);
                if let Some(v) = slot {
                    self.extra.insert(name.clone(), v);
                }
                changed
            }
        }
    }

    /// The current position if it is fresh.
    pub fn fresh_position(&self, now: Stamp, max_age_ms: u64) -> Option<GeoPoint> {
        self.position
            .filter(|p| p.is_fresh(now, max_age_ms))
            .map(|p| p.value.point)
    }

    /// Coarse motion state.
    ///
    /// Gear Park or a set parked flag wins; otherwise speed decides. Stale
    /// inputs are ignored, and with nothing fresh the answer is `Unknown`.
    pub fn motion(&self, now: Stamp, max_age_ms: u64, moving_threshold_mps: f32) -> MotionState {
        let gear = self
            .gear
            .filter(|g| g.is_fresh(now, max_age_ms))
            .map(|g| g.value);
        let parked = self
            .parked
            .filter(|p| p.is_fresh(now, max_age_ms))
            .map(|p| p.value);
        let speed = self
            .speed_mps
            .filter(|s| s.is_fresh(now, max_age_ms))
            .map(|s| s.value);
        if gear == Some(Gear::Park) || parked == Some(true) {
            return MotionState::Parked;
        }
        match speed {
            Some(v) if v >= moving_threshold_mps => MotionState::Moving,
            Some(_) => MotionState::Stopped,
            None => match gear {
                Some(Gear::Drive | Gear::Reverse) => MotionState::Stopped,
                _ => MotionState::Unknown,
            },
        }
    }

    /// Number of fields that hold a value (diagnostics and the settings page).
    pub fn populated_fields(&self) -> usize {
        let fixed = [
            self.position.is_some(),
            self.speed_mps.is_some(),
            self.heading_deg.is_some(),
            self.fuel_level_pct.is_some(),
            self.range_km.is_some(),
            self.range_warning.is_some(),
            self.outside_temp_c.is_some(),
            self.inside_temp_c.is_some(),
            self.gear.is_some(),
            self.parked.is_some(),
            self.engine_rpm.is_some(),
            self.coolant_temp_c.is_some(),
            self.engine_load_pct.is_some(),
            self.throttle_pct.is_some(),
            self.intake_temp_c.is_some(),
            self.fuel_rate_lph.is_some(),
            self.battery_volts.is_some(),
            self.odometer_km.is_some(),
            self.barometric_kpa.is_some(),
            self.night_mode.is_some(),
            self.utc_unix_ms.is_some(),
        ];
        fixed.iter().filter(|set| **set).count() + self.extra.len()
    }
}

/// Default age after which a lower-ranked source may replace a value.
pub const DEFAULT_STALE_AFTER_MS: u64 = 5_000;

/// The shared, watchable vehicle state.
///
/// Cloning is cheap; all clones publish to and read from the same state.
#[derive(Debug, Clone)]
pub struct VehicleBus {
    tx: Arc<watch::Sender<VehicleState>>,
    epochs: broadcast::Sender<Epoch>,
    stale_after_ms: u64,
}

impl Default for VehicleBus {
    fn default() -> Self {
        Self::new(DEFAULT_STALE_AFTER_MS)
    }
}

impl VehicleBus {
    /// Creates an empty bus. `stale_after_ms` is the source-override age used
    /// by [`VehicleState::apply`].
    pub fn new(stale_after_ms: u64) -> Self {
        let (tx, _rx) = watch::channel(VehicleState::default());
        Self {
            tx: Arc::new(tx),
            epochs: broadcast::channel(EPOCH_CHANNEL).0,
            stale_after_ms,
        }
    }

    /// A receiver that is notified whenever a value or source changes.
    pub fn subscribe(&self) -> watch::Receiver<VehicleState> {
        self.tx.subscribe()
    }

    /// A receiver of whole position reports, from now on.
    pub fn epochs(&self) -> EpochReceiver {
        EpochReceiver(self.epochs.subscribe())
    }

    /// Hands one report to every [`VehicleBus::epochs`] receiver. The merged
    /// state is not touched.
    pub fn publish_epoch(&self, epoch: Epoch) {
        // Without a reader there is nobody to tell.
        let _ = self.epochs.send(epoch);
    }

    /// A copy of the current state.
    pub fn snapshot(&self) -> VehicleState {
        self.tx.borrow().clone()
    }

    /// Reads from the current state without cloning all of it.
    pub fn read<R>(&self, f: impl FnOnce(&VehicleState) -> R) -> R {
        f(&self.tx.borrow())
    }

    /// Merges one reading; subscribers are woken only when something changed.
    pub fn apply(&self, reading: &VehicleReading) -> bool {
        let stale = self.stale_after_ms;
        self.tx
            .send_if_modified(|state| state.apply(reading, stale))
    }

    /// Merges several readings with a single notification.
    pub fn apply_all<'a>(&self, readings: impl IntoIterator<Item = &'a VehicleReading>) -> bool {
        let stale = self.stale_after_ms;
        self.tx.send_if_modified(|state| {
            let mut changed = false;
            for reading in readings {
                changed |= state.apply(reading, stale);
            }
            changed
        })
    }

    /// Stores what the car told us about itself.
    pub fn set_car_info(&self, info: CarInfo) {
        self.tx.send_if_modified(|state| {
            if state.car.as_deref() == Some(&info) {
                false
            } else {
                state.car = Some(Arc::new(info));
                true
            }
        });
    }

    /// Forgets everything from one source (the adapter was unplugged, the
    /// CarPlay session ended). The car description is kept.
    pub fn clear_source(&self, source: DataSource) {
        self.tx.send_if_modified(|s| {
            let before = s.populated_fields();
            macro_rules! drop_from {
                ($($field:ident),+) => {
                    $( if s.$field.is_some_and(|v| v.source == source) { s.$field = None; } )+
                };
            }
            drop_from!(
                position,
                speed_mps,
                heading_deg,
                fuel_level_pct,
                range_km,
                range_warning,
                outside_temp_c,
                inside_temp_c,
                gear,
                parked,
                engine_rpm,
                coolant_temp_c,
                engine_load_pct,
                throttle_pct,
                intake_temp_c,
                fuel_rate_lph,
                battery_volts,
                odometer_km,
                barometric_kpa,
                night_mode,
                utc_unix_ms
            );
            s.extra.retain(|_, v| v.source != source);
            s.populated_fields() != before
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(source: DataSource, mono: u64, sample: VehicleSample) -> VehicleReading {
        VehicleReading {
            source,
            at: Stamp::new(mono, 0),
            sample,
        }
    }

    #[test]
    fn higher_rank_wins_while_fresh() {
        let mut s = VehicleState::default();
        assert!(s.apply(
            &reading(DataSource::Gpsd, 0, VehicleSample::SpeedMps(10.0)),
            5000
        ));
        assert!(s.apply(
            &reading(DataSource::Iap2Location, 100, VehicleSample::SpeedMps(12.0)),
            5000
        ));
        // gpsd may not replace the fresh car value...
        assert!(!s.apply(
            &reading(DataSource::Gpsd, 200, VehicleSample::SpeedMps(11.0)),
            5000
        ));
        assert_eq!(s.speed_mps.unwrap().value, 12.0);
        assert_eq!(s.speed_mps.unwrap().source, DataSource::Iap2Location);
        // ...until it is stale.
        assert!(s.apply(
            &reading(DataSource::Gpsd, 5200, VehicleSample::SpeedMps(11.0)),
            5000
        ));
        assert_eq!(s.speed_mps.unwrap().source, DataSource::Gpsd);
    }

    #[test]
    fn unchanged_value_refreshes_timestamp_without_reporting_change() {
        let mut s = VehicleState::default();
        assert!(s.apply(
            &reading(DataSource::Obd2, 0, VehicleSample::FuelLevelPct(55.0)),
            5000
        ));
        assert!(!s.apply(
            &reading(DataSource::Obd2, 900, VehicleSample::FuelLevelPct(55.0)),
            5000
        ));
        assert_eq!(s.fuel_level_pct.unwrap().at.mono_ms, 900);
    }

    #[test]
    fn bad_input_is_dropped_or_normalised() {
        let mut s = VehicleState::default();
        assert!(!s.apply(
            &reading(DataSource::Obd2, 0, VehicleSample::SpeedMps(f32::NAN)),
            5000
        ));
        assert!(!s.apply(
            &reading(
                DataSource::Gpsd,
                0,
                VehicleSample::Position(GeoFix::new(GeoPoint::new(91.0, 0.0), FixQuality::Gps))
            ),
            5000
        ));
        assert!(!s.apply(
            &reading(
                DataSource::Gpsd,
                0,
                VehicleSample::Position(GeoFix::new(GeoPoint::new(30.0, -97.0), FixQuality::None))
            ),
            5000
        ));
        assert!(s.apply(
            &reading(DataSource::Obd2, 0, VehicleSample::FuelLevelPct(140.0)),
            5000
        ));
        assert_eq!(s.fuel_level_pct.unwrap().value, 100.0);
        assert!(s.apply(
            &reading(DataSource::Gpsd, 0, VehicleSample::HeadingDeg(-90.0)),
            5000
        ));
        assert_eq!(s.heading_deg.unwrap().value, 270.0);
        assert!(!s.apply(
            &reading(
                DataSource::Obd2,
                0,
                VehicleSample::Extra {
                    name: String::new(),
                    value: 1.0
                }
            ),
            5000
        ));
        assert!(s.position.is_none());
    }

    #[test]
    fn extras_merge_by_name() {
        let mut s = VehicleState::default();
        let sample = |v| VehicleSample::Extra {
            name: "obd_fuel_pressure_kpa".into(),
            value: v,
        };
        assert!(s.apply(&reading(DataSource::Obd2, 0, sample(300.0)), 5000));
        assert!(s.apply(&reading(DataSource::Obd2, 10, sample(310.0)), 5000));
        assert_eq!(s.extra["obd_fuel_pressure_kpa"].value, 310.0);
        assert_eq!(s.populated_fields(), 1);
    }

    #[test]
    fn motion_state_rules() {
        let now = Stamp::new(1000, 0);
        let mut s = VehicleState::default();
        assert_eq!(s.motion(now, 3000, 1.5), MotionState::Unknown);
        assert!(!MotionState::Unknown.stands() && !MotionState::Moving.stands());
        assert!(MotionState::Parked.stands() && MotionState::Stopped.stands());
        s.apply(
            &reading(DataSource::Iap2Location, 900, VehicleSample::SpeedMps(0.2)),
            5000,
        );
        assert_eq!(s.motion(now, 3000, 1.5), MotionState::Stopped);
        s.apply(
            &reading(DataSource::Iap2Location, 950, VehicleSample::SpeedMps(20.0)),
            5000,
        );
        assert_eq!(s.motion(now, 3000, 1.5), MotionState::Moving);
        s.apply(
            &reading(
                DataSource::Iap2Location,
                960,
                VehicleSample::Gear(Gear::Park),
            ),
            5000,
        );
        assert_eq!(s.motion(now, 3000, 1.5), MotionState::Parked);
        // Everything stale: unknown again.
        assert_eq!(
            s.motion(Stamp::new(60_000, 0), 3000, 1.5),
            MotionState::Unknown
        );
    }

    #[test]
    fn gear_letters() {
        assert_eq!(Gear::from_pascd(b'P'), Gear::Park);
        assert_eq!(Gear::from_pascd(b'd'), Gear::Drive);
        assert_eq!(Gear::from_pascd(b'?'), Gear::Unknown);
    }

    #[tokio::test]
    async fn bus_notifies_only_on_change() {
        let bus = VehicleBus::new(5000);
        let mut rx = bus.subscribe();
        rx.borrow_and_update();
        assert!(bus.apply(&reading(
            DataSource::Obd2,
            0,
            VehicleSample::EngineRpm(800.0)
        )));
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        assert!(!bus.apply(&reading(
            DataSource::Obd2,
            5,
            VehicleSample::EngineRpm(800.0)
        )));
        assert!(!rx.has_changed().unwrap());
        assert_eq!(bus.read(|s| s.engine_rpm.map(|v| v.value)), Some(800.0));

        let batch = [
            reading(
                DataSource::Iap2VehicleStatus,
                10,
                VehicleSample::RangeKm(420.0),
            ),
            reading(
                DataSource::Iap2VehicleStatus,
                10,
                VehicleSample::OutsideTempC(-3.0),
            ),
        ];
        assert!(bus.apply_all(&batch));
        let snap = bus.snapshot();
        assert_eq!(snap.range_km.unwrap().value, 420.0);
        assert_eq!(snap.populated_fields(), 3);

        bus.clear_source(DataSource::Iap2VehicleStatus);
        assert_eq!(bus.snapshot().populated_fields(), 1);

        bus.set_car_info(CarInfo {
            name: Some("SYNC".into()),
            ..CarInfo::default()
        });
        assert_eq!(bus.snapshot().car.unwrap().name.as_deref(), Some("SYNC"));
    }

    #[tokio::test]
    async fn a_slow_epoch_reader_goes_on_with_the_oldest_kept() {
        let epoch = |gps_ms| Epoch {
            source: DataSource::Mock,
            arrived: Stamp::new(0, 0),
            gps_ms,
            position: None,
            course_deg: None,
            gps_speed_mps: None,
            wheel: Vec::new(),
        };
        let bus = VehicleBus::new(5000);
        bus.publish_epoch(epoch(0));
        let (mut slow, mut second) = (bus.epochs(), bus.clone().epochs());
        assert_eq!(slow.try_next(), None, "only what comes after subscribing");
        let count = EPOCH_CHANNEL as u64 + 5;
        for i in 1..=count {
            bus.publish_epoch(epoch(i));
        }
        assert_eq!(slow.next().await.map(|e| e.gps_ms), Some(6));
        assert_eq!(second.try_next().map(|e| e.gps_ms), Some(6));
        for i in 7..=count {
            assert_eq!(slow.next().await.map(|e| e.gps_ms), Some(i));
        }
        assert_eq!(slow.try_next(), None);
        drop(bus);
        assert_eq!(slow.next().await, None);
    }

    #[test]
    fn state_round_trips_as_json() {
        let mut s = VehicleState::default();
        s.apply(
            &reading(
                DataSource::Iap2Location,
                5,
                VehicleSample::Position(GeoFix::new(
                    GeoPoint::new(30.2672, -97.7431),
                    FixQuality::DeadReckoning,
                )),
            ),
            5000,
        );
        s.apply(
            &reading(
                DataSource::Iap2Location,
                5,
                VehicleSample::Gear(Gear::Drive),
            ),
            5000,
        );
        let json = serde_json::to_string(&s).unwrap();
        let back: VehicleState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
        assert!(json.contains(r#""source":"iap2_location""#));
    }
}
