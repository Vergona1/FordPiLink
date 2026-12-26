//! What the Starlink page shows: the state of the dish, read from the dish itself.
//!
//! Only what the driver has a use for. Ids, serial numbers, the position and where the
//! dish points to are never read, so there is no place for them here.

use serde::{Deserialize, Serialize};

/// Whether the dish was reached.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DishContact {
    /// It was not asked yet, or the first answer is still on its way.
    #[default]
    Asking,
    /// It answered.
    Reached,
    /// Nobody answered at its address.
    Unreachable,
    /// Somebody answered, but not with a state that this version can read.
    Unreadable,
}

/// What the dish is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DishState {
    /// It has internet.
    Online,
    /// It looks for satellites, or waits for one.
    Searching,
    /// It is starting.
    Starting,
    /// Something is in its view, and it has no internet for that.
    Obstructed,
    /// It is folded for a transport.
    Stowed,
    /// It turned itself off until it is cooler.
    TooHot,
    /// It sleeps to save power.
    Asleep,
    /// It has satellites but no internet.
    NoInternet,
    /// It did not say.
    #[default]
    #[serde(other)]
    Unknown,
}

/// What the dish complains about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DishAlert {
    /// It cannot turn itself.
    MotorsStuck,
    /// It is hot and works slower.
    Hot,
    /// It is too hot and turned itself off.
    TooHot,
    /// It does not stand upright.
    NotUpright,
    /// It is not where its plan allows it.
    WrongPlace,
    /// Its cable is slow.
    SlowCable,
    /// It is away from home.
    Roaming,
    /// An update waits for a restart.
    UpdateWaiting,
    /// It melts snow.
    Heating,
    /// Its power supply is hot.
    PowerSupplyHot,
    /// A message of a newer version.
    #[serde(other)]
    Other,
}

/// The state of the dish. A value that it did not tell is `None`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StarlinkStatus {
    /// Whether it was reached; the rest only counts when it was.
    pub contact: DishContact,
    /// What it is doing.
    pub state: DishState,
    /// Something is in its view right now.
    pub obstructed: Option<bool>,
    /// How much of the time something was in its view, percent.
    pub obstructed_pct: Option<f32>,
    /// Bits per second that arrive right now.
    pub down_bps: Option<f32>,
    /// Bits per second that leave right now.
    pub up_bps: Option<f32>,
    /// Milliseconds there and back.
    pub latency_ms: Option<f32>,
    /// Seconds since it started.
    pub uptime_s: Option<u64>,
    /// What it complains about.
    pub alerts: Vec<DishAlert>,
}

impl StarlinkStatus {
    /// A status without an answer of the dish.
    pub fn without_answer(contact: DishContact) -> Self {
        Self {
            contact,
            ..Self::default()
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_daemon_is_understood() {
        let status: StarlinkStatus = serde_json::from_str(
            r#"{"contact":"reached","state":"dancing","alerts":["hot","singing"],"extra":1}"#,
        )
        .unwrap();
        assert_eq!(status.state, DishState::Unknown);
        assert_eq!(status.alerts, [DishAlert::Hot, DishAlert::Other]);
        assert_eq!(status.down_bps, None);
    }
}
