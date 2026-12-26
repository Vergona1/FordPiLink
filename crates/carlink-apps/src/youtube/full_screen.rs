//! The picture alone on the whole screen, and only while the car stands.
//!
//! The page does the work ([`FULL_SCREEN_JS`]). It fills the screen only with a
//! leave that is renewed with each look at the page and runs out after 10 s, so
//! a page that hears nothing any more ends it by itself. The normal page has no
//! such rule: `safety.allow_video_in_motion` alone decides about that one.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::config::Config;
use carlink_core::event::ToastLevel;
use carlink_core::shutdown::Shutdown;
use carlink_core::time::Stamp;
use carlink_core::vehicle::{MotionState, VehicleBus};
use carlink_core::{ServiceError, ServiceResult};
use serde_json::Value;
use tokio::time::MissedTickBehavior;

use super::{Inner, Start, YouTubePlayer};

/// Injected into every page of the site; runs once in each.
pub const FULL_SCREEN_JS: &str = include_str!("full_screen.js");

/// Data gets old without any event, so the motion is looked at this often.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Where the speed and the gear come from.
#[derive(Debug, Clone)]
pub(super) struct Road {
    vehicle: VehicleBus,
    cfg: Arc<Config>,
}

const fn refusal(motion: MotionState) -> &'static str {
    match motion {
        MotionState::Unknown => "Full screen needs the speed, and the car does not tell it",
        _ => "Full screen works only while the car stands",
    }
}

const fn farewell(motion: MotionState) -> &'static str {
    match motion {
        MotionState::Unknown => "Full screen ended: the car does not tell its speed",
        MotionState::Moving => "Full screen ended: the car is moving",
        // It moved for a moment, or the page was not looked at for too long.
        MotionState::Parked | MotionState::Stopped => "Full screen ended. You can open it again",
    }
}

/// Tells the page whether the car stands, then reads its state with `status`, a
/// script expression that gives an object.
pub(super) fn with_leave(stands: bool, status: &str) -> String {
    format!(
        "(() => {{ const said = window.__carlinkFull?.stand({stands}) ?? null; \
         const now = {status}; \
         return {{ ...now, fullscreen: {stands} && now.fullscreen, full_screen: said }}; }})()"
    )
}

impl YouTubePlayer {
    /// Follows this car. Without one there is no full screen.
    #[must_use]
    pub fn with_vehicle(mut self, vehicle: VehicleBus, cfg: Arc<Config>) -> Self {
        self.road = Some(Road { vehicle, cfg });
        self
    }

    pub(super) fn motion(&self) -> MotionState {
        self.road.as_ref().map_or(MotionState::Unknown, |road| {
            road.vehicle.read(|s| road.cfg.motion(s, Stamp::now()))
        })
    }

    /// Tells the driver what the page did by itself since the last look.
    pub(super) fn tell(&self, status: &Value) {
        let said = &status["full_screen"];
        let text = if said["left"] == true {
            farewell(self.motion())
        } else if said["refused"] == true {
            refusal(self.motion())
        } else {
            return;
        };
        tracing::info!(motion = ?self.motion(), "{text}");
        // Less than a warning is not shown over an app.
        self.events.toast(ToastLevel::Warning, text);
    }

    /// The picture fills the screen now. Never starts a browser.
    pub(super) async fn fills(&self, inner: &mut Inner) -> bool {
        if inner.socket.is_none() {
            return false;
        }
        let full = self.script(inner, "!!document.fullscreenElement").await;
        full.is_ok_and(|v| v == true)
    }

    pub(super) async fn enter_full_screen(&self, inner: &mut Inner) -> ServiceResult<()> {
        let motion = self.motion();
        if !motion.stands() {
            return Err(ServiceError::denied(refusal(motion)));
        }
        let js = "(() => { const f = window.__carlinkFull; if (!f) { return 'refused'; } \
                  f.stand(true); return f.enter(); })()";
        match self.script(inner, js).await?.as_str() {
            Some("full") => Ok(()),
            Some("none") => Err(ServiceError::not_found("Open a video first")),
            Some("moving") => Err(ServiceError::denied(refusal(self.motion()))),
            _ => {
                tracing::warn!("the YouTube page did not fill the screen");
                Err(ServiceError::backend("Full screen did not work. Try again"))
            }
        }
    }

    pub(super) async fn leave_full_screen(&self, inner: &mut Inner) -> ServiceResult<()> {
        let js = "(async () => { if (window.__carlinkFull) { await __carlinkFull.leave(); } \
                  else if (document.fullscreenElement) { await document.exitFullscreen(); } \
                  return true; })()";
        self.script(inner, js).await.map(drop)
    }

    /// Tells the page at once when the car drives off or stands. Each look at the
    /// page says it too.
    pub async fn follow_car(self: Arc<Self>, mut stop: Shutdown) {
        let Some(road) = self.road.clone() else {
            return;
        };
        let mut car = road.vehicle.subscribe();
        let mut tick = tokio::time::interval(LOOK_EVERY);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut stood = None;
        loop {
            tokio::select! {
                () = stop.wait() => return,
                _ = tick.tick() => {}
                changed = car.changed() => if changed.is_err() {
                    return;
                },
            }
            let now = self.motion().stands();
            if stood.replace(now) == Some(now) {
                continue;
            }
            let mut inner = self.inner.lock().await;
            if inner.socket.is_some() && self.ensure(&mut inner, Start::Never).await.is_ok() {
                self.publish(&mut inner).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_moving_car_is_said_to_move() {
        use MotionState::{Moving, Parked, Stopped, Unknown};
        assert!(farewell(Moving).contains("moving"));
        for other in [Parked, Stopped, Unknown] {
            assert!(!farewell(other).contains("moving"), "{other:?}");
        }
    }
}
