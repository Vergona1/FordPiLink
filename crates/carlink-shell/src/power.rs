//! Whether the Pi is too hot or short of power for movement on the screen.

use std::path::Path;

/// How often the sensors are read, ms.
const EVERY_MS: u64 = 10_000;

/// Movement stops at the first temperature and starts again below the second, in
/// thousandths of a degree Celsius. The Pi 5 slows itself down at 80 degrees.
const HOT: (i64, i64) = (78_000, 72_000);

/// The last answer of the sensors.
#[derive(Debug, Default)]
pub struct Power {
    read_ms: Option<u64>,
    strained: bool,
}

impl Power {
    /// `true` while movement should rest. Always `false` where there are no sensors.
    pub fn strained(&mut self, now_ms: u64) -> bool {
        let due = self
            .read_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= EVERY_MS);
        if due && cfg!(target_os = "linux") {
            self.read_ms = Some(now_ms);
            let sys = Path::new("/sys/class");
            let now = judge(self.strained, temperature(sys), low_voltage(sys));
            if now != self.strained {
                tracing::info!(resting = now, "background movement: heat or low voltage");
            }
            self.strained = now;
        }
        self.strained
    }
}

fn judge(was: bool, temperature: Option<i64>, low_voltage: bool) -> bool {
    let limit = if was { HOT.1 } else { HOT.0 };
    low_voltage || temperature.is_some_and(|t| t >= limit)
}

fn temperature(sys: &Path) -> Option<i64> {
    let text = std::fs::read_to_string(sys.join("thermal/thermal_zone0/temp")).ok()?;
    text.trim().parse().ok()
}

/// The firmware's under-voltage alarm (`rpi_volt`).
fn low_voltage(sys: &Path) -> bool {
    let Ok(sensors) = std::fs::read_dir(sys.join("hwmon")) else {
        return false;
    };
    let is = |path: &Path, value: &str| {
        std::fs::read_to_string(path).is_ok_and(|text| text.trim() == value)
    };
    sensors.flatten().any(|dir| {
        is(&dir.path().join("name"), "rpi_volt") && is(&dir.path().join("in0_lcrit_alarm"), "1")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heat_has_to_go_down_well_before_movement_returns() {
        assert!(!judge(false, Some(75_000), false));
        assert!(judge(false, Some(79_000), false));
        assert!(judge(true, Some(75_000), false));
        assert!(!judge(true, Some(70_000), false));
        assert!(judge(false, None, true));
        assert!(!judge(false, None, false));
    }
}
