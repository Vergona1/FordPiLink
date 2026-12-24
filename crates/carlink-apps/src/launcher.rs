//! [`AppLauncher`]: brings an app to the front and tracks the screen owner.
//!
//! Shell screens (launcher, search, phone, now playing, ...) are drawn by
//! `carlink-shell`, so launching one only changes the foreground. Waze and
//! Google Maps are Android apps in Waydroid. YouTube is the kiosk browser, and
//! a sign-in page gets a browser window of its own.
//!
//! [`follow_foreground`] is the one place that raises windows: it listens to
//! [`CoreEvent::Foreground`], which the navigation and music services publish
//! as well when they bring their app to the front.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carlink_core::apps::{AppId, AppInfo, TextField};
use carlink_core::config::Config;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::nav::NavApp;
use carlink_core::services::{AppLauncher, VideoPlayer};
use carlink_core::shutdown::Shutdown;
use carlink_core::{ServiceError, ServiceResult, ToastLevel};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

use crate::navigation::NavigationService;
use crate::signin::SignInWindow;
use crate::waydroid::{AndroidHost, STORE_PACKAGE, valid_package};
use crate::windows::{RAISE_PAUSE, RAISE_TRIES, Window, WindowRaiser};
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
    sign_in: Arc<SignInWindow>,
    nav: Arc<NavigationService>,
    events: EventBus,
    state: Mutex<State>,
    windows: std::sync::OnceLock<Arc<dyn WindowRaiser>>,
}

impl Launcher {
    /// The compositor, for the size of the windows.
    pub fn attach_windows(&self, windows: Arc<dyn WindowRaiser>) {
        let _ = self.windows.set(windows);
    }

    /// Creates the launcher with the home screen in front.
    pub fn new(
        cfg: Arc<Config>,
        waydroid: Arc<dyn AndroidHost>,
        youtube: Arc<YouTubePlayer>,
        sign_in: Arc<SignInWindow>,
        nav: Arc<NavigationService>,
        events: EventBus,
    ) -> Self {
        Self {
            cfg,
            waydroid,
            youtube,
            sign_in,
            nav,
            events,
            state: Mutex::new(State {
                foreground: AppId::Home,
                running: HashSet::new(),
            }),
            windows: std::sync::OnceLock::new(),
        }
    }

    fn set_foreground(&self, app: AppId) {
        self.note_foreground(&app);
        self.events.publish(CoreEvent::Foreground(app));
    }

    /// Takes over what is in front, whoever put it there.
    fn note_foreground(&self, app: &AppId) {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if s.foreground != *app || !s.running.contains(app) {
            s.foreground = app.clone();
            s.running.insert(app.clone());
        }
    }

    /// Starts an Android app, or opens its page in Google Play when it is not
    /// installed. Returns the package that is in front then.
    async fn launch_android(&self, package: &str) -> ServiceResult<String> {
        if self.cfg.apps.waydroid.enabled && !self.waydroid.is_ready().await {
            self.events.toast(
                ToastLevel::Info,
                "Android is starting. This can take a minute",
            );
        }
        match self.waydroid.launch(package).await {
            Err(ServiceError::NotFound(why)) if package != STORE_PACKAGE => {
                self.waydroid.open_store(package).await?;
                let text = format!("{why}. Install it from Google Play");
                self.events.toast(ToastLevel::Info, text);
                Ok(STORE_PACKAGE.to_owned())
            }
            started => started.map(|()| package.to_owned()),
        }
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
            AppId::YouTube => self.youtube.open().await?,
            // Only `open_sign_in_page` opens it; this brings it back.
            AppId::Browser if !self.sign_in.is_open() => {
                return Err(ServiceError::invalid("no sign-in page is open"));
            }
            AppId::Android(pkg) => {
                if !valid_package(pkg) {
                    return Err(ServiceError::invalid("bad Android package name"));
                }
                let front = self.launch_android(pkg).await?;
                if front != *pkg {
                    self.set_foreground(AppId::Android(front));
                    return Ok(());
                }
            }
            AppId::Waze | AppId::GoogleMaps => {
                let pkg = Self::package_of(&app).unwrap_or_default();
                let front = self.launch_android(&pkg).await?;
                if front != pkg {
                    self.set_foreground(AppId::Android(front));
                    return Ok(());
                }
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
            AppId::Browser => self.sign_in.close().await,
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

    async fn open_sign_in_page(&self, url: &str) -> ServiceResult<()> {
        self.sign_in.show(url).await?;
        self.set_foreground(AppId::Browser);
        Ok(())
    }

    async fn sign_in_field(&self) -> ServiceResult<Option<TextField>> {
        self.sign_in.field().await
    }

    async fn type_into_sign_in(&self, text: &str) -> ServiceResult<()> {
        self.sign_in.type_text(text).await
    }

    async fn leave_sign_in_field(&self) -> ServiceResult<()> {
        self.sign_in.leave_field().await
    }

    async fn set_full_screen(&self, on: bool) -> ServiceResult<()> {
        if let Some(windows) = self.windows.get() {
            windows.full_screen(on).await;
        }
        self.waydroid.set_full_screen(on).await
    }

    async fn set_zoom(&self, percent: u16) -> ServiceResult<()> {
        let percent = percent.clamp(50, 200);
        match self.foreground().await? {
            AppId::YouTube => self.youtube.set_zoom(percent).await,
            AppId::Browser => self.sign_in.set_zoom(percent).await,
            _ => self.waydroid.set_zoom(percent).await,
        }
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
        let configured = &apps.waydroid.extra_apps;
        let mut installed = self.waydroid.tiles();
        installed.retain(|(pkg, _)| !configured.iter().any(|(p, _)| p == pkg));
        for (pkg, title) in configured.iter().chain(&installed) {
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

/// Keeps the launcher's idea of the screen true and raises the window that
/// belongs in front, until shutdown. `events` must have been subscribed
/// before anything could publish. Noting and raising go on side by side: a
/// compositor that takes its time must not make the launcher act on an old
/// foreground, or show an app as running that was closed meanwhile.
pub async fn follow_foreground(
    launcher: Arc<Launcher>,
    raiser: Arc<dyn WindowRaiser>,
    events: Receiver<CoreEvent>,
    mut stop: Shutdown,
) {
    let (front, wanted) = watch::channel(Window::Shell);
    tokio::select! {
        _ = stop.wait() => {}
        _ = note_events(&launcher, events, front) => {}
        _ = keep_raised(raiser.as_ref(), wanted) => {}
    }
}

/// Takes over every published foreground and says which window it needs.
async fn note_events(
    launcher: &Launcher,
    mut events: Receiver<CoreEvent>,
    front: watch::Sender<Window>,
) {
    loop {
        match events.recv().await {
            Ok(CoreEvent::Foreground(app)) => {
                launcher.note_foreground(&app);
                front.send_replace(Window::of(&app));
            }
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return,
        }
    }
}

/// Raises the newest wanted window. One that is only just opening is looked
/// for a few times; a newer one ends that search.
async fn keep_raised(raiser: &dyn WindowRaiser, mut wanted: watch::Receiver<Window>) {
    while wanted.changed().await.is_ok() {
        let mut window = wanted.borrow_and_update().clone();
        let mut left = RAISE_TRIES;
        while !raiser.raise(window.clone()).await {
            left -= 1;
            if left == 0 {
                break;
            }
            tokio::select! {
                biased;
                changed = wanted.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    window = wanted.borrow_and_update().clone();
                    left = RAISE_TRIES;
                }
                _ = tokio::time::sleep(RAISE_PAUSE) => {}
            }
        }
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

    fn launcher(dir: &std::path::Path, events: &EventBus) -> Arc<Launcher> {
        let mut cfg = crate::testkit::config_in(dir);
        cfg.apps.youtube.chromium_command = "carlink-test-no-such-browser".into();
        let cfg = Arc::new(cfg);
        let host: Arc<dyn AndroidHost> = Arc::new(crate::testkit::RecordingHost::ready());
        let nav = Arc::new(NavigationService::new(
            cfg.clone(),
            carlink_core::vehicle::VehicleBus::new(5_000),
            events.clone(),
            host.clone(),
            Arc::new(crate::geocode::GeocoderChain::new(Vec::new(), 3)),
            None,
        ));
        let env = crate::process::ChildEnv::inherit();
        let youtube = Arc::new(YouTubePlayer::new(
            cfg.apps.youtube.clone(),
            env.clone(),
            events.clone(),
        ));
        let sign_in = Arc::new(SignInWindow::new(
            cfg.apps.youtube.clone(),
            env,
            vec![crate::signin::SPOTIFY_ACCOUNTS_HOST.into()],
            Vec::new(),
        ));
        Arc::new(Launcher::new(
            cfg,
            host,
            youtube,
            sign_in,
            nav,
            events.clone(),
        ))
    }

    #[tokio::test]
    async fn the_browser_opens_only_for_a_sign_in_page() {
        let dir = tempfile::tempdir().unwrap();
        let events = EventBus::new(16);
        let l = launcher(dir.path(), &events);
        assert!(matches!(
            l.launch(AppId::Browser).await,
            Err(ServiceError::InvalidArgument(_))
        ));
        assert!(matches!(
            l.open_sign_in_page("https://www.example.com/").await,
            Err(ServiceError::Denied(_))
        ));
        assert_eq!(l.foreground().await.unwrap(), AppId::Home);
        assert!(
            !l.list()
                .await
                .unwrap()
                .iter()
                .any(|a| a.id == AppId::Browser)
        );
    }

    /// Finds a window only at the given try, and records every call.
    #[derive(Debug)]
    struct SlowWindows {
        found_at: usize,
        raised: Mutex<Vec<Window>>,
    }

    #[async_trait]
    impl WindowRaiser for SlowWindows {
        async fn raise(&self, window: Window) -> bool {
            let mut raised = self.raised.lock().unwrap();
            raised.push(window);
            raised.len() >= self.found_at
        }
    }

    /// A compositor that needs two seconds for every request.
    #[derive(Debug)]
    struct Sluggish;

    #[async_trait]
    impl WindowRaiser for Sluggish {
        async fn raise(&self, _: Window) -> bool {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            true
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_compositor_does_not_bring_a_closed_app_back() {
        let dir = tempfile::tempdir().unwrap();
        let events = EventBus::new(16);
        let l = launcher(dir.path(), &events);
        let (_handle, stop) = carlink_core::ShutdownHandle::new();
        tokio::spawn(follow_foreground(
            l.clone(),
            Arc::new(Sluggish),
            events.subscribe(),
            stop,
        ));
        let pause = std::time::Duration::from_millis(100);
        events.publish(CoreEvent::Foreground(AppId::YouTube));
        tokio::time::sleep(pause).await;
        // While that window is being raised, Waze comes and goes.
        events.publish(CoreEvent::Foreground(AppId::Waze));
        tokio::time::sleep(pause).await;
        assert_eq!(l.foreground().await.unwrap(), AppId::Waze);
        l.close(AppId::Waze).await.unwrap();
        tokio::time::sleep(pause * 100).await;
        assert_eq!(l.foreground().await.unwrap(), AppId::Home);
        let apps = l.list().await.unwrap();
        assert!(!apps.iter().any(|a| a.id == AppId::Waze && a.running));
    }

    #[tokio::test(start_paused = true)]
    async fn windows_follow_the_foreground_of_every_service() {
        let dir = tempfile::tempdir().unwrap();
        let events = EventBus::new(16);
        let l = launcher(dir.path(), &events);
        let windows = Arc::new(SlowWindows {
            found_at: 3,
            raised: Mutex::default(),
        });
        let (handle, stop) = carlink_core::ShutdownHandle::new();
        let task = tokio::spawn(follow_foreground(
            l.clone(),
            windows.clone(),
            events.subscribe(),
            stop,
        ));
        // Published by the navigation service, not by the launcher.
        events.publish(CoreEvent::Foreground(AppId::Waze));
        tokio::time::sleep(RAISE_PAUSE * 10).await;
        assert_eq!(l.foreground().await.unwrap(), AppId::Waze);
        assert_eq!(
            *windows.raised.lock().unwrap(),
            vec![Window::of(&AppId::Waze); 3]
        );
        let apps = l.list().await.unwrap();
        assert!(apps.iter().any(|a| a.id == AppId::Waze && a.running));
        // Closing it goes home, and the shell comes to the front.
        l.close(AppId::Waze).await.unwrap();
        tokio::time::sleep(RAISE_PAUSE).await;
        assert_eq!(l.foreground().await.unwrap(), AppId::Home);
        assert_eq!(windows.raised.lock().unwrap().last(), Some(&Window::Shell));
        handle.trigger();
        task.await.unwrap();
    }
}
