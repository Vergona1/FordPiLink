//! Fuel range from the fuel level and a consumption figure.
//!
//! * `litres = fuel_level_pct / 100 * tank_litres`
//! * consumption is the learned value (EWMA of `fuel_rate / speed` while driving
//!   at 20 km/h or more, and only when the instantaneous figure is plausible) or,
//!   until one exists, `vehicle.default_consumption_l_per_100km`.
//! * `range_km = litres / consumption * 100`
//!
//! A range the car reports itself (iAP2 `VehicleStatusUpdate`, fresh) always
//! wins; the hub publishes this estimate only when the car's value is absent or
//! stale.

use carlink_core::config::VehicleConfig;
use carlink_core::time::Stamp;
use carlink_core::vehicle::VehicleState;

/// Speed below which the instantaneous consumption is not learned.
const MIN_LEARN_SPEED_KMH: f32 = 20.0;
/// EWMA weight of a new instantaneous consumption figure.
const LEARN_ALPHA: f32 = 0.05;
/// Instantaneous figures outside this band (L/100 km) are ignored.
const PLAUSIBLE_L_PER_100KM: (f32, f32) = (2.0, 60.0);
/// Hysteresis band above the threshold before the low-range state clears.
const CLEAR_FACTOR: f32 = 1.10;

/// Where the consumption figure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumptionBasis {
    /// Learned from the car's fuel rate and speed.
    Learned,
    /// `vehicle.default_consumption_l_per_100km`, nothing learned yet.
    Configured,
}

/// A range estimate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RangeEstimate {
    /// Distance to empty, km.
    pub range_km: f32,
    /// Fuel in the tank, litres.
    pub fuel_litres: f32,
    /// Consumption used, litres per 100 km.
    pub consumption_l_per_100km: f32,
    /// Where that consumption came from.
    pub basis: ConsumptionBasis,
}

/// Keeps the learned consumption across ticks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RangeEstimator {
    learned: Option<f32>,
}

impl RangeEstimator {
    /// Nothing learned yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The learned consumption, L/100 km.
    pub fn learned(&self) -> Option<f32> {
        self.learned
    }

    /// Learns from the current speed and fuel rate when both are fresh. Returns
    /// the instantaneous figure when it was used.
    pub fn observe(&mut self, state: &VehicleState, now: Stamp, max_age_ms: u64) -> Option<f32> {
        let speed_kmh = state
            .speed_mps
            .filter(|s| s.is_fresh(now, max_age_ms))
            .map(|s| s.value * 3.6)?;
        let rate_lph = state
            .fuel_rate_lph
            .filter(|r| r.is_fresh(now, max_age_ms))
            .map(|r| r.value)?;
        if speed_kmh < MIN_LEARN_SPEED_KMH || rate_lph <= 0.0 {
            return None;
        }
        let instant = rate_lph / speed_kmh * 100.0;
        if !(PLAUSIBLE_L_PER_100KM.0..=PLAUSIBLE_L_PER_100KM.1).contains(&instant) {
            return None;
        }
        self.learned = Some(match self.learned {
            None => instant,
            Some(old) => old + LEARN_ALPHA * (instant - old),
        });
        Some(instant)
    }

    /// The range from the fuel level, or `None` without a fresh level or a usable
    /// consumption figure.
    pub fn estimate(
        &self,
        state: &VehicleState,
        now: Stamp,
        cfg: &VehicleConfig,
    ) -> Option<RangeEstimate> {
        let level = state
            .fuel_level_pct
            .filter(|f| f.is_fresh(now, cfg.max_age_ms))
            .map(|f| f.value)?;
        let (consumption, basis) = match self.learned {
            Some(c) => (c, ConsumptionBasis::Learned),
            None => (
                cfg.default_consumption_l_per_100km,
                ConsumptionBasis::Configured,
            ),
        };
        if !consumption.is_finite() || consumption <= 0.0 || cfg.tank_litres <= 0.0 {
            return None;
        }
        let fuel_litres = level / 100.0 * cfg.tank_litres;
        let range_km = fuel_litres / consumption * 100.0;
        Some(RangeEstimate {
            range_km,
            fuel_litres,
            consumption_l_per_100km: consumption,
            basis,
        })
    }
}

/// `true` when a stop for fuel is needed within `within_km`.
pub fn needs_fuel_within(range_km: f32, within_km: f32) -> bool {
    range_km <= within_km
}

/// Edge detector for the low-range warning with hysteresis.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LowRangeMonitor {
    low: bool,
}

impl LowRangeMonitor {
    /// `Some(true)` when the range first drops below the threshold, `Some(false)`
    /// when it recovers above threshold times 1.1, `None` otherwise.
    pub fn update(&mut self, range_km: f32, threshold_km: f32) -> Option<bool> {
        if !self.low && range_km < threshold_km {
            self.low = true;
            Some(true)
        } else if self.low && range_km > threshold_km * CLEAR_FACTOR {
            self.low = false;
            Some(false)
        } else {
            None
        }
    }

    /// The car's own low-range warning is on: enters the low state without a
    /// threshold. `Some(true)` on the rising edge only.
    pub fn force_low(&mut self) -> Option<bool> {
        if self.low {
            None
        } else {
            self.low = true;
            Some(true)
        }
    }

    /// The current state.
    pub fn is_low(&self) -> bool {
        self.low
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::vehicle::{DataSource, Sourced, VehicleReading, VehicleSample};

    fn fresh_state(level: Option<f32>, speed: Option<f32>, rate: Option<f32>) -> VehicleState {
        let at = Stamp::new(1000, 0);
        let mut s = VehicleState::default();
        let mut put = |sample| {
            s.apply(
                &VehicleReading {
                    source: DataSource::Obd2,
                    at,
                    sample,
                },
                5000,
            );
        };
        if let Some(v) = level {
            put(VehicleSample::FuelLevelPct(v));
        }
        if let Some(v) = speed {
            put(VehicleSample::SpeedMps(v));
        }
        if let Some(v) = rate {
            put(VehicleSample::FuelRateLph(v));
        }
        s
    }

    fn now() -> Stamp {
        Stamp::new(1500, 0)
    }

    #[test]
    fn configured_consumption_before_learning() {
        let cfg = VehicleConfig::default();
        let s = fresh_state(Some(50.0), None, None);
        let e = RangeEstimator::new().estimate(&s, now(), &cfg).unwrap();
        assert_eq!(e.basis, ConsumptionBasis::Configured);
        assert!((e.fuel_litres - 39.35).abs() < 1e-3);
        // 39.35 L / 12.4 L/100 km = 317.3 km
        assert!((e.range_km - 317.3).abs() < 0.1, "{}", e.range_km);
    }

    #[test]
    fn no_fuel_level_means_no_estimate() {
        let cfg = VehicleConfig::default();
        assert!(
            RangeEstimator::new()
                .estimate(&fresh_state(None, None, None), now(), &cfg)
                .is_none()
        );
    }

    #[test]
    fn stale_fuel_level_means_no_estimate() {
        let cfg = VehicleConfig::default();
        let s = VehicleState {
            fuel_level_pct: Some(Sourced::new(50.0, DataSource::Obd2, Stamp::new(0, 0))),
            ..VehicleState::default()
        };
        let late = Stamp::new(cfg.max_age_ms + 1, 0);
        assert!(RangeEstimator::new().estimate(&s, late, &cfg).is_none());
    }

    #[test]
    fn learning_converges_towards_the_measured_figure() {
        let cfg = VehicleConfig::default();
        let mut est = RangeEstimator::new();
        // 100 km/h at 8 L/h = 8 L/100 km
        let s = fresh_state(Some(50.0), Some(100.0 / 3.6), Some(8.0));
        for _ in 0..200 {
            assert!(est.observe(&s, now(), 5000).is_some());
        }
        let learned = est.learned().unwrap();
        assert!((learned - 8.0).abs() < 0.01, "{learned}");
        let e = est.estimate(&s, now(), &cfg).unwrap();
        assert_eq!(e.basis, ConsumptionBasis::Learned);
    }

    #[test]
    fn slow_or_implausible_samples_do_not_teach() {
        let mut est = RangeEstimator::new();
        // below 20 km/h
        let slow = fresh_state(None, Some(5.0), Some(1.0));
        assert!(est.observe(&slow, now(), 5000).is_none());
        // zero fuel flow
        let idle = fresh_state(None, Some(20.0), Some(0.0));
        assert!(est.observe(&idle, now(), 5000).is_none());
        // 1 L/h at 100 km/h = 1 L/100 km, below the plausible band
        let odd = fresh_state(None, Some(100.0 / 3.6), Some(1.0));
        assert!(est.observe(&odd, now(), 5000).is_none());
        assert!(est.learned().is_none());
    }

    #[test]
    fn needs_fuel_threshold() {
        assert!(needs_fuel_within(50.0, 80.0));
        assert!(!needs_fuel_within(120.0, 80.0));
        assert!(needs_fuel_within(80.0, 80.0));
    }

    #[test]
    fn low_range_edges_have_hysteresis() {
        let mut m = LowRangeMonitor::default();
        assert_eq!(m.update(100.0, 80.0), None);
        assert_eq!(m.update(79.0, 80.0), Some(true));
        assert_eq!(m.update(78.0, 80.0), None);
        // 85 is above the threshold but inside the hysteresis band
        assert_eq!(m.update(85.0, 80.0), None);
        assert!(m.is_low());
        assert_eq!(m.update(89.0, 80.0), Some(false));
        assert_eq!(m.update(89.0, 80.0), None);
    }
}
