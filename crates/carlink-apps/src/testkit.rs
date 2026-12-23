//! Test doubles shared by the unit tests of this crate. Not compiled into the
//! service.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::ServiceError;
use carlink_core::config::Config;
use carlink_core::event::EventBus;
use carlink_core::nav::{GeoPoint, NavApp};
use carlink_core::vehicle::VehicleBus;

use crate::geocode::{self, GeocoderChain};
use crate::navigation::NavigationService;
use crate::router::DestinationRouter;
use crate::waydroid::{AndroidHost, AndroidKey};

/// Records what the container was asked to do; answers with a set result.
#[derive(Debug, Default)]
pub struct RecordingHost {
    ready: bool,
    fail_with: Mutex<Option<ServiceError>>,
    fired: Mutex<Vec<(NavApp, String)>>,
    typed: Mutex<Vec<String>>,
    located: Mutex<Vec<GeoPoint>>,
}

impl RecordingHost {
    /// A container that is up and accepts every intent.
    pub fn ready() -> Self {
        Self {
            ready: true,
            ..Self::default()
        }
    }

    /// A container that is not up and refuses intents with `error`.
    pub fn failing(error: ServiceError) -> Self {
        Self {
            ready: false,
            fail_with: Mutex::new(Some(error)),
            ..Self::default()
        }
    }

    /// Intents accepted so far, in order.
    pub fn fired(&self) -> Vec<(NavApp, String)> {
        self.fired.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Mock GPS fixes received so far, in order.
    pub fn located(&self) -> Vec<GeoPoint> {
        self.located
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Text typed so far, in order.
    pub fn typed(&self) -> Vec<String> {
        self.typed.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

#[async_trait]
impl AndroidHost for RecordingHost {
    async fn is_ready(&self) -> bool {
        self.ready
    }

    async fn launch(&self, _: &str) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn force_stop(&self, _: &str) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn fire_intent(&self, app: NavApp, uri_text: &str) -> Result<(), ServiceError> {
        if let Some(e) = self
            .fail_with
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Err(e);
        }
        self.fired
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((app, uri_text.to_string()));
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<(), ServiceError> {
        self.typed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(text.to_string());
        Ok(())
    }

    async fn press(&self, _: AndroidKey) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn set_location(&self, point: GeoPoint, _: f64) -> Result<String, ServiceError> {
        self.located
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(point);
        Ok("ok".into())
    }
}

/// Configuration with recents in `dir` and no outbound link expansion.
pub fn config_in(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.nav.recents_path = dir.join("recents.json");
    cfg.nav.link_expansion.enabled = false;
    cfg
}

/// A router over a fresh navigation service and the given host.
pub fn router_for(dir: &Path, host: Arc<RecordingHost>) -> DestinationRouter {
    let cfg = Arc::new(config_in(dir));
    let events = EventBus::new(64);
    let geo = Arc::new(GeocoderChain::new(Vec::new(), 3));
    let nav = Arc::new(NavigationService::new(
        cfg.clone(),
        VehicleBus::new(5_000),
        events.clone(),
        host.clone(),
        geo,
        None,
    ));
    let client = geocode::build_client(Duration::from_secs(1)).unwrap_or_default();
    DestinationRouter::new(cfg, nav, events, host, client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn double_records_calls_and_fails_on_demand() {
        let host = RecordingHost::ready();
        host.type_text("hello").await.unwrap();
        host.set_location(GeoPoint::new(30.0, -97.0), 5.0)
            .await
            .unwrap();
        assert_eq!(host.typed(), vec!["hello".to_string()]);
        assert_eq!(host.located().len(), 1);

        let failing = RecordingHost::failing(ServiceError::unavailable("booting"));
        assert!(
            failing
                .fire_intent(NavApp::Waze, "waze://?ll=1,2")
                .await
                .is_err()
        );
        assert!(failing.fired().is_empty());
    }
}
