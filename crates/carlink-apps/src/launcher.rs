//! [`AppLauncher`]: brings an app to the front and tracks the screen owner.
//!
//! Shell screens (launcher, search, phone, now playing, ...) are drawn by
//! `carlink-shell`, so launching one only changes the foreground. Waze and
//! Google Maps are Android apps in Waydroid. YouTube is the kiosk browser.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carlink_core::apps::{AppId, AppInfo};
use carlink_core::config::Config;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::nav::NavApp;
use carlink_core::services::{AppLauncher, VideoPlayer};
use carlink_core::{ServiceError, ServiceResult};

use crate::navigation::NavigationService;
use crate::waydroid::{AndroidHost, valid_package};
use crate::youtube::YouTubePlayer;

#[derive(Debug)]
struct State {
    foreground: AppId,
    running: HashSet<AppId>,
}

/// The launcher service.
#[derive(Debug)]
pub struct Launcher {
    cfg: Arc<Config>,
    waydroid: Arc<dyn AndroidHost>,
    youtube: Arc<YouTubePlayer>,
    nav: Arc<NavigationService>,
    events: EventBus,
    state: Mutex<State>,
}

impl Launcher {
    /// Creates the launcher with the home screen in front.
    pub fn new(
        cfg: Arc<Config>,
        waydroid: Arc<dyn AndroidHost>,
        youtube: Arc<YouTubePlayer>,
        nav: Arc<NavigationService>,
        events: EventBus,
    ) -> Self {
        Self {
            cfg,
            waydroid,
            youtube,
            nav,
            events,
            state: Mutex::new(State {
                foreground: AppId::Home,
                running: HashSet::new(),
            }),
        }
    }

    fn set_foreground(&self, app: AppId) {
        {
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            s.foreground = app.clone();
            s.running.insert(app.clone());
        }
        self.events.publish(CoreEvent::Foreground(app));
    }

    fn package_of(app: &AppId) -> Option<String> {
        match app {
            AppId::Waze => Some(NavApp::Waze.package().to_string()),
            AppId::GoogleMaps => Some(NavApp::GoogleMaps.package().to_string()),
            AppId::Android(pkg) => Some(pkg.clone()),
            _ => None,
        }
    }
}

#[async_trait]
impl AppLauncher for Launcher {
    async fn launch(&self, app: AppId) -> ServiceResult<()> {
        match &app {
            AppId::YouTube => self.youtube.ensure_open().await?,
            AppId::Android(pkg) => {
                if !valid_package(pkg) {
                    return Err(ServiceError::invalid("bad Android package name"));
                }
                self.waydroid.launch(pkg).await?;
            }
            AppId::Waze | AppId::GoogleMaps => {
                let pkg = Self::package_of(&app).unwrap_or_default();
                self.waydroid.launch(&pkg).await?;
            }
            _ => {}
        }
        self.set_foreground(app);
        Ok(())
    }

    async fn close(&self, app: AppId) -> ServiceResult<()> {
        match &app {
            AppId::YouTube => VideoPlayer::close(self.youtube.as_ref()).await?,
            AppId::Waze | AppId::GoogleMaps | AppId::Android(_) => {
                if let Some(pkg) = Self::package_of(&app) {
                    self.waydroid.force_stop(&pkg).await?;
                }
                if let Some(nav_app) = app.nav_app() {
                    // Closing a navigation app ends its guidance.
                    self.nav.note_app_closed(nav_app);
                }
            }
            _ => {}
        }
        let was_foreground = {
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            s.running.remove(&app);
            s.foreground == app
        };
        if was_foreground {
            self.go_home().await?;
        }
        Ok(())
    }

    async fn go_home(&self) -> ServiceResult<()> {
        self.set_foreground(AppId::Home);
        Ok(())
    }

    async fn foreground(&self) -> ServiceResult<AppId> {
        Ok(self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .foreground
            .clone())
    }

    async fn list(&self) -> ServiceResult<Vec<AppInfo>> {
        let running = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running
            .clone();
        let apps = &self.cfg.apps;
        let mut out = vec![
            entry(AppId::Home, "Home", true, &running),
            entry(AppId::Search, "Search", true, &running),
            entry(AppId::Waze, "Waze", apps.waydroid.enabled, &running),
            entry(
                AppId::GoogleMaps,
                "Google Maps",
                apps.waydroid.enabled,
                &running,
            ),
            entry(AppId::Spotify, "Spotify", apps.spotify.enabled, &running),
            entry(AppId::YouTube, "YouTube", apps.youtube.enabled, &running),
            entry(AppId::Phone, "Phone", self.cfg.phone.enabled, &running),
            entry(AppId::NowPlaying, "Now Playing", true, &running),
            entry(AppId::Assistant, "Assistant", true, &running),
            entry(AppId::Settings, "Settings", true, &running),
        ];
        for (pkg, title) in &apps.waydroid.extra_apps {
            if valid_package(pkg) {
                out.push(entry(
                    AppId::Android(pkg.clone()),
                    title,
                    apps.waydroid.enabled,
                    &running,
                ));
            }
        }
        Ok(out)
    }
}

fn entry(id: AppId, title: &str, available: bool, running: &HashSet<AppId>) -> AppInfo {
    AppInfo {
        running: running.contains(&id),
        id,
        title: title.to_string(),
        available,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_of_android_apps() {
        assert_eq!(
            Launcher::package_of(&AppId::Waze).as_deref(),
            Some("com.waze")
        );
        assert_eq!(
            Launcher::package_of(&AppId::GoogleMaps).as_deref(),
            Some("com.google.android.apps.maps")
        );
        assert_eq!(Launcher::package_of(&AppId::Home), None);
    }
}
