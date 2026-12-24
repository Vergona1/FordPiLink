//! Stepping the system clock from GNSS time.
//!
//! The Pi has no battery-backed clock. When the wall clock is more than
//! `vehicle.clock_step_threshold_s` behind a fresh GNSS UTC time, the hub steps it
//! forward, once per process. The GNSS date comes from the car (RMC) or from gpsd,
//! so it is treated as untrusted input:
//!
//! * the value must be plausible (2025 or later, less than 30 years on);
//! * the age of the reading is added, because the sentence time is old by then;
//! * the clock only ever moves forward, and a clock ahead of GNSS is left alone;
//! * two consecutive readings must agree on the offset (within [`AGREE_MS`]).
//!
//! The decision is pure and compiled on every platform; only the `clock_settime`
//! call is Linux-only. It needs `CAP_SYS_TIME` (the systemd unit grants it); without
//! it the step fails, is logged, and is not retried. chrony with `refclock SHM 0`
//! is the longer-term answer (spec 06 §5.4).

use crate::VehicleError;

/// 2025-01-01T00:00:00Z in milliseconds. An earlier GNSS date is a bogus receiver
/// or a boot clock, never a real time to step to.
pub const MIN_PLAUSIBLE_UNIX_MS: u64 = 1_735_689_600_000;
/// Width of the plausible window: 30 years after [`MIN_PLAUSIBLE_UNIX_MS`].
const PLAUSIBLE_SPAN_MS: u64 = 30 * 365 * 86_400_000;
/// Two consecutive offsets (GNSS minus local) closer than this confirm the time.
pub const AGREE_MS: i64 = 2_000;

/// Whether `unix_ms` lies in the plausible window.
pub fn is_plausible(unix_ms: u64) -> bool {
    (MIN_PLAUSIBLE_UNIX_MS..MIN_PLAUSIBLE_UNIX_MS + PLAUSIBLE_SPAN_MS).contains(&unix_ms)
}

/// The GNSS time to step to, or `None` when the clock should not move.
///
/// `gnss_ms` is the sentence time, `age_ms` how old that reading is; the target is
/// `gnss_ms + age_ms`. The step happens only when the target is plausible and more
/// than `threshold_s` seconds ahead of `local_ms`.
pub fn clock_step_decision(
    local_ms: u64,
    gnss_ms: u64,
    age_ms: u64,
    threshold_s: u32,
) -> Option<u64> {
    let target = gnss_ms.checked_add(age_ms)?;
    if !is_plausible(target) {
        return None;
    }
    let threshold_ms = u64::from(threshold_s) * 1000;
    (target > local_ms.saturating_add(threshold_ms)).then_some(target)
}

/// What the step gate decided on one observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateVerdict {
    /// Nothing to do yet.
    Wait,
    /// The local clock is ahead of a plausible GNSS time. Logged once.
    Ahead,
    /// Step the clock to this many Unix milliseconds now.
    Step(u64),
}

/// Two-reading confirmation of [`clock_step_decision`]. Holds one offset between
/// observations, and stops for good once a step was requested.
#[derive(Debug, Default)]
pub struct StepGate {
    previous_offset_ms: Option<i64>,
    /// Monotonic ms of the reading considered last.
    last_reading_ms: Option<u64>,
    warned_ahead: bool,
    done: bool,
}

impl StepGate {
    /// `true` once a step was requested; later observations are not needed.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Forgets the pending offset, for example when no GNSS time is fresh.
    pub fn forget(&mut self) {
        self.previous_offset_ms = None;
    }

    /// Whether the reading taken at `mono_ms` is another one than the last, and
    /// remembers it. Only new readings may go to [`StepGate::observe`]: the same
    /// one always agrees with itself.
    pub fn is_new_reading(&mut self, mono_ms: u64) -> bool {
        self.last_reading_ms.replace(mono_ms) != Some(mono_ms)
    }

    /// Considers one fresh GNSS reading against the local clock.
    pub fn observe(
        &mut self,
        local_ms: u64,
        gnss_ms: u64,
        age_ms: u64,
        threshold_s: u32,
    ) -> GateVerdict {
        if self.done {
            return GateVerdict::Wait;
        }
        let Some(target) = gnss_ms.checked_add(age_ms) else {
            self.forget();
            return GateVerdict::Wait;
        };
        if let Some(target) = clock_step_decision(local_ms, gnss_ms, age_ms, threshold_s) {
            // Both values are below 2^63 here, so the subtraction cannot overflow.
            let offset = target as i64 - local_ms as i64;
            return match self.previous_offset_ms {
                Some(previous) if (offset - previous).abs() <= AGREE_MS => {
                    self.done = true;
                    GateVerdict::Step(target)
                }
                _ => {
                    self.previous_offset_ms = Some(offset);
                    GateVerdict::Wait
                }
            };
        }
        self.forget();
        let threshold_ms = u64::from(threshold_s) * 1000;
        if is_plausible(target)
            && local_ms > target.saturating_add(threshold_ms)
            && !self.warned_ahead
        {
            self.warned_ahead = true;
            return GateVerdict::Ahead;
        }
        GateVerdict::Wait
    }
}

/// Sets the realtime clock to `unix_ms`. Needs `CAP_SYS_TIME`.
#[cfg(target_os = "linux")]
pub fn step_to(unix_ms: u64) -> Result<(), VehicleError> {
    use rustix::time::{ClockId, Timespec, clock_settime};

    let secs = i64::try_from(unix_ms / 1000)
        .map_err(|_| VehicleError::Config("GNSS time out of range".into()))?;
    let nanos = i64::try_from((unix_ms % 1000) * 1_000_000).unwrap_or(0);
    let ts = Timespec {
        tv_sec: secs,
        tv_nsec: nanos,
    };
    clock_settime(ClockId::Realtime, ts).map_err(|e| VehicleError::Io {
        context: "clock_settime".into(),
        source: std::io::Error::from(e),
    })
}

/// Clock stepping exists only on Linux; elsewhere the request fails with a clear
/// error. The hub does not ask on other platforms.
#[cfg(not(target_os = "linux"))]
pub fn step_to(_unix_ms: u64) -> Result<(), VehicleError> {
    Err(VehicleError::Io {
        context: "clock_settime".into(),
        source: std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "clock stepping needs Linux",
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: u64 = 86_400_000;
    // 2026-12-23T12:00:00Z, a plausible present
    const NOW: u64 = 1_803_000_000_000;

    #[test]
    fn backward_steps_are_refused() {
        // GNSS says an hour before the local clock
        assert_eq!(clock_step_decision(NOW, NOW - 3_600_000, 0, 30), None);
    }

    #[test]
    fn pre_2025_dates_are_refused() {
        // a receiver with a rolled-over or bogus date
        let bogus = MIN_PLAUSIBLE_UNIX_MS - DAY_MS;
        assert_eq!(clock_step_decision(0, bogus, 0, 30), None);
        assert_eq!(
            clock_step_decision(0, MIN_PLAUSIBLE_UNIX_MS, 0, 30),
            Some(MIN_PLAUSIBLE_UNIX_MS)
        );
    }

    #[test]
    fn dates_far_in_the_future_are_refused() {
        let far = MIN_PLAUSIBLE_UNIX_MS + PLAUSIBLE_SPAN_MS;
        assert_eq!(clock_step_decision(NOW, far, 0, 30), None);
    }

    #[test]
    fn within_the_threshold_is_refused() {
        assert_eq!(clock_step_decision(NOW, NOW + 20_000, 0, 30), None);
        assert_eq!(
            clock_step_decision(NOW, NOW + 31_000, 0, 30),
            Some(NOW + 31_000)
        );
    }

    #[test]
    fn the_age_of_the_reading_is_added() {
        // 25 s ahead on the sentence alone is within the threshold ...
        assert_eq!(clock_step_decision(NOW, NOW + 25_000, 0, 30), None);
        // ... but the sentence is 10 s old, so the target is 35 s ahead
        assert_eq!(
            clock_step_decision(NOW, NOW + 25_000, 10_000, 30),
            Some(NOW + 35_000)
        );
    }

    #[test]
    fn forward_steps_are_accepted() {
        assert_eq!(
            clock_step_decision(NOW, NOW + 3_600_000, 0, 30),
            Some(NOW + 3_600_000)
        );
        assert_eq!(
            clock_step_decision(MIN_PLAUSIBLE_UNIX_MS - DAY_MS * 400, NOW, 0, 30),
            Some(NOW)
        );
    }

    #[test]
    fn overflowing_age_is_refused() {
        assert_eq!(clock_step_decision(0, u64::MAX, 1, 0), None);
    }

    #[test]
    fn gate_needs_two_agreeing_ticks() {
        let mut gate = StepGate::default();
        let target = NOW + 3_600_000;
        assert_eq!(gate.observe(NOW, target, 0, 30), GateVerdict::Wait);
        assert!(!gate.is_done());
        // next tick, same offset within AGREE_MS: step
        assert_eq!(
            gate.observe(NOW + 1000, target + 1000, 0, 30),
            GateVerdict::Step(target + 1000)
        );
        assert!(gate.is_done());
        assert_eq!(gate.observe(NOW + 2000, target, 0, 30), GateVerdict::Wait);
    }

    #[test]
    fn gate_restarts_when_the_offset_jumps() {
        let mut gate = StepGate::default();
        assert_eq!(gate.observe(NOW, NOW + 3_600_000, 0, 30), GateVerdict::Wait);
        // the offset changes by much more than AGREE_MS: not confirmed yet
        assert_eq!(gate.observe(NOW, NOW + 7_200_000, 0, 30), GateVerdict::Wait);
        assert!(!gate.is_done());
    }

    #[test]
    fn gate_reports_an_ahead_clock_once() {
        let mut gate = StepGate::default();
        let gnss = NOW - 3_600_000;
        assert_eq!(gate.observe(NOW, gnss, 0, 30), GateVerdict::Ahead);
        assert_eq!(gate.observe(NOW, gnss, 0, 30), GateVerdict::Wait);
        assert!(!gate.is_done());
    }

    #[test]
    fn gate_ignores_implausible_dates_without_warning() {
        let mut gate = StepGate::default();
        assert_eq!(gate.observe(NOW, 0, 0, 30), GateVerdict::Wait);
    }
}
