//! Brings an external window (Chromium, Waydroid) to the front of the
//! headless compositor.
//!
//! A new window is mapped on top by itself, but one that already exists stays
//! where it is in the stack: after YouTube was opened, going back to Waze
//! needs an explicit raise. A Wayland client cannot raise itself, so this
//! uses `wlr-foreign-toplevel-management-unstable-v1` (labwc offers it), the
//! protocol task bars use to activate a window.
//!
//! The `app_id` values are UNCONFIRMED on the Pi (spec 06 1.3.5). When no
//! window matches, the ones that exist are logged.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::NavApp;
use carlink_core::apps::AppId;
use carlink_core::config::MediaConfig;

#[cfg(target_os = "linux")]
use crate::process;
use crate::process::ChildEnv;

/// The external windows this crate shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Window {
    /// The kiosk browser with YouTube.
    YouTube,
    /// The browser window of a sign-in page.
    SignIn,
    /// The browser window with the Starlink account.
    Starlink,
    /// The Waydroid window of the app with this package: each has its own, and
    /// raising another one brings that app to the front inside Android too.
    Android(String),
    /// Our own UI (`carlink-shell`), which cannot raise itself.
    Shell,
}

impl Window {
    /// The window that shows `app`: every screen that is not an external app
    /// is drawn by the shell.
    pub fn of(app: &AppId) -> Self {
        match app {
            AppId::YouTube => Self::YouTube,
            AppId::Browser => Self::SignIn,
            AppId::StarlinkAccount => Self::Starlink,
            AppId::Waze => Self::Android(NavApp::Waze.package().to_owned()),
            AppId::GoogleMaps => Self::Android(NavApp::GoogleMaps.package().to_owned()),
            AppId::Android(package) => Self::Android(package.clone()),
            _ => Self::Shell,
        }
    }

    /// Whether a page in this window may have filled the screen: then it has to make
    /// room for the side bar again. Android's windows keep the size they have.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn may_fill(app_id: &str) -> bool {
        let id = app_id.to_ascii_lowercase();
        id != "carlink-shell" && !id.starts_with("waydroid")
    }

    /// Raising this window ends the full screen of the one with this `app_id` and
    /// title. A video that is raised again keeps it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn ends_full_screen_of(&self, app_id: &str, title: &str) -> bool {
        Self::may_fill(app_id) && !self.matches(app_id, title)
    }

    /// `true` when a window with this `app_id` and title is the one meant.
    ///
    /// Chromium names an `--app=` window after the host of its page
    /// (`chrome-www.youtube.com__-Default`); the sign-in window starts on a
    /// `data:` page, so it is the Chromium window with neither YouTube nor Starlink
    /// in it.
    pub fn matches(&self, app_id: &str, title: &str) -> bool {
        let id = app_id.to_ascii_lowercase();
        let title = title.to_ascii_lowercase();
        let browser = id.contains("chrom");
        let youtube = id.contains("youtube") || (browser && title.contains("youtube"));
        // Only the name: a video may be about Starlink.
        let starlink = browser && id.contains("starlink");
        match self {
            Self::YouTube => youtube && !starlink,
            Self::SignIn => browser && !youtube && !starlink,
            Self::Starlink => starlink,
            // Without a package it is the one window of the whole of Android.
            Self::Android(package) => match id.strip_prefix("waydroid") {
                Some("") => true,
                Some(rest) => rest.strip_prefix('.') == Some(&package.to_ascii_lowercase()),
                None => false,
            },
            Self::Shell => id == "carlink-shell",
        }
    }
}

/// Where Android's window lies. Android centres the picture of its apps in the
/// window, so the window is moved until that picture is beside the dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AndroidPlace {
    /// The window is as wide as the screen: half a dock to the right.
    Usual,
    /// The car shows the smaller part of its screen, and the window is as wide as
    /// the larger one: it begins left of the screen.
    Left,
}

/// How much further left [`AndroidPlace::Left`] is: half of what the two parts of
/// the car's screen differ, 1920 and 1334 px (`SMALL_X` in `deploy/lib/common.sh`).
const LEFT_BY: i64 = 293;

impl AndroidPlace {
    /// The place for a window and an app of these widths.
    pub fn of(dock: u32, window: u32, app: u32) -> Self {
        let x = window_x(dock, window, app);
        let usual = i64::from(dock / 2);
        let (place, at) = if (x - usual).abs() <= (x - usual + LEFT_BY).abs() {
            (Self::Usual, usual)
        } else {
            (Self::Left, usual - LEFT_BY)
        };
        if (x - at).abs() > 1 {
            tracing::warn!(x, at, "Android's window has no place that fits this screen");
        }
        place
    }

    /// The window has a place in which the app is beside the dock.
    pub fn fits(dock: u32, window: u32, app: u32) -> bool {
        let x = window_x(dock, window, app);
        let usual = i64::from(dock / 2);
        [usual, usual - LEFT_BY]
            .iter()
            .any(|at| (x - at).abs() <= 1)
    }

    /// The key that moves it there, with Super and Ctrl (`deploy/labwc/rc.xml`).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    const fn key(self) -> &'static str {
        match self {
            Self::Usual => "m",
            Self::Left => "n",
        }
    }
}

/// The left edge of a window with the app in its middle beside the dock.
fn window_x(dock: u32, window: u32, app: u32) -> i64 {
    i64::from(dock) - (i64::from(window) - i64::from(app)) / 2
}

/// Raises windows. [`Compositor`] is the real one; tests record the calls.
#[async_trait]
pub trait WindowRaiser: Send + Sync + std::fmt::Debug {
    /// Brings `window` to the front. `false` when it was not found or the
    /// compositor cannot do it; never an error, the window may still be on top.
    async fn raise(&self, window: Window) -> bool;
}

/// How long the compositor may take to answer.
#[cfg(target_os = "linux")]
const RAISE_BUDGET: Duration = Duration::from_secs(2);

/// A window that was just started is looked for this many times ...
pub const RAISE_TRIES: u32 = 5;

/// ... with this pause in between.
pub const RAISE_PAUSE: Duration = Duration::from_millis(500);

/// The car's compositor, addressed by the configured socket.
#[derive(Debug, Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Compositor {
    display: String,
    runtime_dir: Option<PathBuf>,
    /// A request is still with the compositor.
    busy: Arc<AtomicBool>,
    /// Where Android's window belongs, and whether it still has to go there.
    android: Arc<Mutex<(Option<AndroidPlace>, bool)>>,
    env: ChildEnv,
}

impl Compositor {
    /// The compositor named in `[media]`. Nothing is contacted yet.
    pub fn new(media: &MediaConfig) -> Self {
        Self {
            display: media.wayland_display.clone(),
            runtime_dir: media.xdg_runtime_dir.clone(),
            busy: Arc::default(),
            android: Arc::default(),
            env: ChildEnv::session(media),
        }
    }

    /// The Wayland socket; `None` without any runtime directory.
    #[cfg(target_os = "linux")]
    fn socket(&self) -> Option<PathBuf> {
        let dir = self
            .runtime_dir
            .clone()
            .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))?;
        Some(dir.join(&self.display))
    }
}

#[async_trait]
impl WindowRaiser for Compositor {
    #[cfg(target_os = "linux")]
    async fn raise(&self, window: Window) -> bool {
        let android = matches!(window, Window::Android(_));
        let raised = self.request(window).await;
        // Only now there surely is a window to move.
        if android
            && raised
            && let Some(place) = self.place_to_take()
            && !self.move_android(place).await
        {
            // Tried again the next time.
            self.android
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .1 = true;
        }
        raised
    }

    #[cfg(not(target_os = "linux"))]
    async fn raise(&self, _window: Window) -> bool {
        false
    }
}

impl Compositor {
    /// Moves Android's window, now and again when it is next raised: it may not
    /// be there yet.
    pub async fn place_android(&self, place: AndroidPlace) {
        *self.android.lock().unwrap_or_else(PoisonError::into_inner) = (Some(place), true);
        #[cfg(target_os = "linux")]
        self.move_android(place).await;
    }

    /// The place a window that was just raised has to take. A new one always
    /// opens at the usual place.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn place_to_take(&self) -> Option<AndroidPlace> {
        let mut android = self.android.lock().unwrap_or_else(PoisonError::into_inner);
        let due = std::mem::take(&mut android.1);
        android.0.filter(|p| due || *p == AndroidPlace::Left)
    }
}

#[cfg(target_os = "linux")]
impl Compositor {
    /// Only a key binding of `deploy/labwc/rc.xml` can move a window.
    async fn move_android(&self, place: AndroidPlace) -> bool {
        let args = ["keyboard", "type", place.key(), "modifiers", "SUPER,CTRL"];
        let moved = process::run("wlrctl", &args, &self.env, None, RAISE_BUDGET).await;
        let moved = moved.is_ok_and(|out| out.success);
        if !moved {
            tracing::warn!(?place, "Android's window could not be moved");
        }
        moved
    }

    /// Raises a window. A browser behind it gives up the whole screen.
    async fn request(&self, window: Window) -> bool {
        let Some(socket) = self.socket() else {
            tracing::warn!("no XDG_RUNTIME_DIR: windows cannot be raised");
            return false;
        };
        // Its own thread, one at a time: a compositor that hangs blocks the
        // request for good. On the runtime's blocking pool that would use up
        // the pool and keep the daemon from exiting.
        if self.busy.swap(true, Ordering::AcqRel) {
            tracing::debug!("an earlier window request is still running");
            return false;
        }
        let busy = Busy(self.busy.clone());
        let (answer, work) = tokio::sync::oneshot::channel();
        let started = std::thread::Builder::new()
            .name("raise-window".into())
            .spawn(move || {
                let raised = toplevel::activate(&socket, window);
                drop(busy);
                let _ = answer.send(raised);
            });
        if let Err(e) = started {
            tracing::warn!(error = %e, "no thread for a window request");
            return false;
        }
        match tokio::time::timeout(RAISE_BUDGET, work).await {
            Ok(Ok(Ok(found))) => found,
            Ok(Ok(Err(e))) => {
                tracing::warn!(error = %e, "the compositor did not raise a window");
                false
            }
            Ok(Err(_)) | Err(_) => {
                tracing::warn!("the compositor did not answer a window request");
                false
            }
        }
    }
}

/// Clears the flag when the request ends, however it ends.
#[cfg(target_os = "linux")]
struct Busy(Arc<AtomicBool>);

#[cfg(target_os = "linux")]
impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The protocol client. One short connection per request: raising happens a
/// few times per drive, and a kept connection would have to be drained.
#[cfg(target_os = "linux")]
mod toplevel {
    use std::os::unix::net::UnixStream;
    use std::path::Path;

    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_registry::{self, WlRegistry};
    use wayland_client::protocol::wl_seat::{self, WlSeat};
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};
    use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{
        self, ZwlrForeignToplevelHandleV1,
    };
    use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{
        self, ZwlrForeignToplevelManagerV1,
    };

    use super::Window;

    struct Toplevel {
        handle: ZwlrForeignToplevelHandleV1,
        app_id: String,
        title: String,
        full: bool,
    }

    #[derive(Default)]
    struct State {
        toplevels: Vec<Toplevel>,
    }

    /// Activates the first window that matches `window`; `Ok(false)` when none does.
    pub(super) fn activate(socket: &Path, window: Window) -> Result<bool, String> {
        let stream = UnixStream::connect(socket).map_err(|e| e.to_string())?;
        let conn = Connection::from_socket(stream).map_err(|e| e.to_string())?;
        let (globals, mut queue) =
            registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
        let qh = queue.handle();
        let seat: WlSeat = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| format!("wl_seat: {e}"))?;
        let _manager: ZwlrForeignToplevelManagerV1 = globals
            .bind(&qh, 1..=3, ())
            .map_err(|e| format!("foreign toplevel manager: {e}"))?;
        let mut state = State::default();
        // The first round trip announces the windows, the second their names.
        for _ in 0..2 {
            queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        }
        for t in &state.toplevels {
            if t.full && window.ends_full_screen_of(&t.app_id, &t.title) {
                t.handle.unset_fullscreen();
            }
        }
        let Some(found) = state
            .toplevels
            .iter()
            .find(|t| window.matches(&t.app_id, &t.title))
        else {
            // Only ids: a title can hold what the owner is watching.
            let seen: Vec<&str> = state.toplevels.iter().map(|t| t.app_id.as_str()).collect();
            tracing::info!(?window, ?seen, "no window to raise");
            return Ok(false);
        };
        found.handle.unset_minimized();
        found.handle.activate(&seat);
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        Ok(true)
    }

    impl Dispatch<WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<WlSeat, ()> for State {
        fn event(
            _: &mut Self,
            _: &WlSeat,
            _: wl_seat::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &ZwlrForeignToplevelManagerV1,
            event: zwlr_foreign_toplevel_manager_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
                state.toplevels.push(Toplevel {
                    handle: toplevel,
                    app_id: String::new(),
                    title: String::new(),
                    full: false,
                });
            }
        }

        event_created_child!(State, ZwlrForeignToplevelManagerV1, [
            zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
        ]);
    }

    impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
        fn event(
            state: &mut Self,
            handle: &ZwlrForeignToplevelHandleV1,
            event: zwlr_foreign_toplevel_handle_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use zwlr_foreign_toplevel_handle_v1::Event;
            if matches!(event, Event::Closed) {
                state.toplevels.retain(|t| t.handle.id() != handle.id());
                return;
            }
            let Some(entry) = state
                .toplevels
                .iter_mut()
                .find(|t| t.handle.id() == handle.id())
            else {
                return;
            };
            match event {
                Event::AppId { app_id } => entry.app_id = app_id,
                Event::Title { title } => entry.title = title,
                // A list of numbers of four bytes each; 3 is full screen.
                Event::State { state } => {
                    entry.full = state.as_chunks().0.contains(&3u32.to_ne_bytes());
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_apps_have_their_window_and_the_shell_has_the_rest() {
        assert_eq!(Window::of(&AppId::YouTube), Window::YouTube);
        assert_eq!(Window::of(&AppId::Browser), Window::SignIn);
        assert_eq!(Window::of(&AppId::StarlinkAccount), Window::Starlink);
        assert_eq!(Window::of(&AppId::Starlink), Window::Shell);
        assert_eq!(Window::of(&AppId::Waze), Window::Android("com.waze".into()));
        assert_eq!(
            Window::of(&AppId::Android("com.example".into())),
            Window::Android("com.example".into())
        );
        assert_eq!(Window::of(&AppId::Home), Window::Shell);
        assert_eq!(Window::of(&AppId::Spotify), Window::Shell);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_hanging_compositor_costs_one_thread_and_a_dead_one_none() {
        let dir = tempfile::tempdir().unwrap();
        let media = MediaConfig {
            wayland_display: "wayland-test".into(),
            xdg_runtime_dir: Some(dir.path().to_path_buf()),
            ..MediaConfig::default()
        };
        let compositor = Compositor::new(&media);
        // Nobody listens: an answer at once, and nothing stays behind.
        assert!(!compositor.raise(Window::Shell).await);
        assert!(!compositor.busy.load(Ordering::Acquire));
        // Connects, but never answers.
        let _socket =
            std::os::unix::net::UnixListener::bind(dir.path().join("wayland-test")).unwrap();
        assert!(!compositor.raise(Window::Shell).await);
        assert!(compositor.busy.load(Ordering::Acquire));
        let again = std::time::Instant::now();
        assert!(!compositor.raise(Window::Shell).await);
        assert!(again.elapsed() < RAISE_BUDGET);
    }

    #[test]
    fn androids_window_lies_so_that_the_app_is_beside_the_dock() {
        // Dock, window and app; where the window begins, and its place.
        for (window, app, x, place) in [
            (1334, 1186, 74, AndroidPlace::Usual),
            (1920, 1772, 74, AndroidPlace::Usual),
            (1920, 1186, -219, AndroidPlace::Left),
        ] {
            assert_eq!(window_x(148, window, app), x);
            assert_eq!(AndroidPlace::of(148, window, app), place);
        }
        assert_ne!(AndroidPlace::Usual.key(), AndroidPlace::Left.key());
    }

    #[tokio::test]
    async fn a_window_takes_its_place_when_it_is_there() {
        let compositor = Compositor::new(&MediaConfig::default());
        assert_eq!(compositor.place_to_take(), None);
        compositor.place_android(AndroidPlace::Usual).await;
        assert_eq!(compositor.place_to_take(), Some(AndroidPlace::Usual));
        assert_eq!(compositor.place_to_take(), None);
        // A window that is opened anew would be at the usual place again.
        compositor.place_android(AndroidPlace::Left).await;
        for _ in 0..2 {
            assert_eq!(compositor.place_to_take(), Some(AndroidPlace::Left));
        }
    }

    #[test]
    fn only_the_browser_gives_up_the_whole_screen() {
        assert!(Window::may_fill("chrome-www.youtube.com__-Default"));
        for id in ["Waydroid", "waydroid.com.waze", "carlink-shell"] {
            assert!(!Window::may_fill(id), "{id}");
        }
        let video = ("chrome-www.youtube.com__-Default", "YouTube");
        for other in [Window::Shell, Window::SignIn, Window::of(&AppId::Waze)] {
            assert!(other.ends_full_screen_of(video.0, video.1), "{other:?}");
        }
        assert!(!Window::YouTube.ends_full_screen_of(video.0, video.1));
    }

    #[test]
    fn each_window_is_told_apart_from_the_others() {
        let windows = [
            (
                "chrome-www.youtube.com__-Default",
                "YouTube",
                Window::YouTube,
            ),
            ("chromium", "Bronco review - YouTube", Window::YouTube),
            ("chromium", "Log in - Spotify", Window::SignIn),
            ("Waydroid", "Waydroid", Window::of(&AppId::Waze)),
            ("waydroid.com.waze", "Waze", Window::of(&AppId::Waze)),
            ("carlink-shell", "FordPiLink", Window::Shell),
        ];
        for (id, title, expected) in windows {
            for window in [
                Window::YouTube,
                Window::SignIn,
                Window::of(&AppId::Waze),
                Window::Shell,
            ] {
                assert_eq!(window.matches(id, title), window == expected, "{id}");
            }
        }
        // Google Play stays behind when Waze is wanted.
        let waze = Window::of(&AppId::Waze);
        assert!(!waze.matches("waydroid.com.android.vending", "Google Play Store"));
        assert!(!waze.matches("waydroid.com.waze.other", "Waze"));
    }
}
