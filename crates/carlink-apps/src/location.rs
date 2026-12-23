//! Mock GPS for the Android container (spec 06 1.3.7, option L2).
//!
//! Google Maps shows "Searching for GPS" and Waze cannot route until Android
//! has a location. The car's own position (CarPlay iAP2 or gpsd, in the
//! vehicle state) is fed to Android once a second as a test GPS provider.
//! When the car reports no fresh position for a moment, the last fix is
//! repeated for a short while, so a stationary car keeps its marker.

use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::nav::GeoPoint;
use carlink_core::shutdown::Shutdown;
use carlink_core::time::Stamp;
use carlink_core::vehicle::VehicleBus;

use crate::waydroid::AndroidHost;

/// Time between two fixes.
pub const FIX_INTERVAL: Duration = Duration::from_secs(1);

/// The last fix is repeated for this long when the car reports nothing new.
pub const REPEAT_FOR: Duration = Duration::from_secs(30);

/// Accuracy used when the car does not report one, metres.
pub const DEFAULT_ACCURACY_M: f64 = 10.0;

/// A fix ready to send: where, and how accurate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fix {
    /// Position.
    pub point: GeoPoint,
    /// Accuracy, metres.
    pub accuracy_m: f64,
}

/// What to send this second. A fresh car position wins; otherwise the last
/// fix repeats for [`REPEAT_FOR`]; otherwise nothing is sent.
pub fn fix_to_send(fresh: Option<Fix>, last: Option<(Fix, Instant)>, now: Instant) -> Option<Fix> {
    if fresh.is_some() {
        return fresh;
    }
    last.filter(|(_, at)| now.duration_since(*at) < REPEAT_FOR)
        .map(|(fix, _)| fix)
}

/// Accuracy for a fix, falling back to [`DEFAULT_ACCURACY_M`].
pub fn accuracy_or_default(accuracy_m: Option<f32>) -> f64 {
    accuracy_m
        .filter(|a| a.is_finite() && *a > 0.0)
        .map(f64::from)
        .unwrap_or(DEFAULT_ACCURACY_M)
}

/// Starts the once-a-second feed. Stops at shutdown.
pub fn spawn(host: Arc<dyn AndroidHost>, vehicle: VehicleBus, max_age_ms: u64, mut stop: Shutdown) {
    tokio::spawn(async move {
        let mut last: Option<(Fix, Instant)> = None;
        let mut first_reply_logged = false;
        let mut first_error_logged = false;
        let mut tick = tokio::time::interval(FIX_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = stop.wait() => break,
                _ = tick.tick() => {}
            }
            if !host.is_ready().await {
                continue;
            }
            let now = Stamp::now();
            let fresh = vehicle.read(|s| {
                s.position
                    .filter(|p| p.is_fresh(now, max_age_ms))
                    .map(|p| Fix {
                        point: p.value.point,
                        accuracy_m: accuracy_or_default(p.value.accuracy_m),
                    })
            });
            if let Some(fresh) = fresh {
                last = Some((fresh, Instant::now()));
            }
            let Some(fix) = fix_to_send(fresh, last, Instant::now()) else {
                continue;
            };
            match host.set_location(fix.point, fix.accuracy_m).await {
                Ok(reply) => {
                    // A later refusal (session restart) is logged again.
                    first_error_logged = false;
                    if !first_reply_logged {
                        first_reply_logged = true;
                        let first = reply.lines().next().unwrap_or("").trim();
                        tracing::info!(reply = first, "Android accepted the mock location");
                    }
                }
                Err(e) => {
                    // First contact: the `cmd location` syntax is UNCONFIRMED,
                    // so Android's own reply goes to the log once at `warn`.
                    if !first_error_logged && matches!(e, carlink_core::ServiceError::Backend(_)) {
                        first_error_logged = true;
                        tracing::warn!(
                            kind = e.kind(),
                            detail = e.message(),
                            "Android refused the mock location"
                        );
                    } else {
                        tracing::debug!(kind = e.kind(), "mock location not sent");
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(lat: f64) -> Fix {
        Fix {
            point: GeoPoint::new(lat, -97.0),
            accuracy_m: 5.0,
        }
    }

    #[test]
    fn fresh_fix_wins_and_is_sent() {
        let t0 = Instant::now();
        assert_eq!(fix_to_send(Some(fix(30.0)), None, t0), Some(fix(30.0)));
        assert_eq!(
            fix_to_send(Some(fix(31.0)), Some((fix(30.0), t0)), t0),
            Some(fix(31.0))
        );
    }

    #[test]
    fn last_fix_repeats_then_stops() {
        let t0 = Instant::now();
        let last = Some((fix(30.0), t0));
        assert_eq!(
            fix_to_send(None, last, t0 + Duration::from_secs(10)),
            Some(fix(30.0))
        );
        assert_eq!(fix_to_send(None, last, t0 + REPEAT_FOR), None);
        assert_eq!(fix_to_send(None, None, t0), None);
    }

    #[test]
    fn accuracy_falls_back_when_missing_or_bad() {
        assert_eq!(accuracy_or_default(None), DEFAULT_ACCURACY_M);
        assert_eq!(accuracy_or_default(Some(0.0)), DEFAULT_ACCURACY_M);
        assert_eq!(accuracy_or_default(Some(f32::NAN)), DEFAULT_ACCURACY_M);
        assert_eq!(accuracy_or_default(Some(3.5)), 3.5);
    }
}
