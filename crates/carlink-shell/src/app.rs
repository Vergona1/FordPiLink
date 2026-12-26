//! The egui application: owns the transport (daemon link or demo daemon), the view
//! state and the screen models, and turns what the user does into commands.
//!
//! Drawing lives in `ui::*` as `impl ShellApp` blocks; this module does the
//! per-frame pump, the actions, the window mode and the set-up.
//!
//! The pump also watches the state for changes the user did not make (the daemon
//! brings an app to the front, a call starts, the assistant speaks, the pairing
//! asks for a passkey) and moves the shell to match.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use carlink_core::config::Config;
use carlink_core::ipc::{
    CallCommand, DestinationInput, MusicCommand, SpotifyCommand, VideoCommand,
};
use carlink_core::vehicle::MotionState;
use carlink_core::{
    AndroidPhase, AppId, AssistantPhase, CallState, CallStatus, ContactsRead, DishAlert,
    DishContact, DishState, DisplayInfo, NavAction, NavApp, NavDelivery, NavOutcome, Place,
    ServiceError, ShellCommand, StarlinkStatus, TextField, ToastLevel, WaitingCall,
};

use crate::args::{ExternalMode, Options, SIZE_RANGE};
use crate::arrange;
use crate::demo::FakeDaemon;
use crate::inbox::{self, SharedInbox};
use crate::ipc_client::{self, Wake};
use crate::keyboard::{KeyRepeat, Keyboard};
use crate::layout::{Layout, TAP_MAX_S};
use crate::motion::{self, Motion, STEP};
use crate::screen::{PhoneTab, Screen, ScreenStack, SettingsPage};
use crate::search::SearchModel;
use crate::state::{Gates, ShellInput, ShellState, TOAST_TTL_MS};
use crate::theme::{self, Palette};
use crate::tiles::{self, TileAction};
use crate::ui::dock::HomePress;
use crate::ui::home::HomeView;
use crate::ui::opening::Opening;
use crate::ui::overlay::assistant_active;
use crate::ui::roll::List;

/// Where a finger is lifted that must not tap anything.
const NOWHERE: egui::Pos2 = egui::pos2(-10_000.0, -10_000.0);
/// How long and for how many frames the window may have another size than asked
/// for before it is asked again, ms.
const SIZE_GRACE_MS: u64 = 100;
const SIZE_GRACE_FRAMES: u32 = 3;
/// Interval of asking for the window size again, ms.
const SIZE_RETRY_MS: u64 = 1_000;
/// Interval of the demo daemon's clock.
const DEMO_TICK: Duration = Duration::from_secs(1);
/// How long the assistant's card stays after a turn the user did not open, ms.
pub const ASSISTANT_LINGER_MS: u64 = 4_000;
/// Redraw interval of a screen that may count something, ms.
const IDLE_REPAINT_MS: u64 = 1_000;
/// Time between two minutes on the clock, ms.
const MINUTE_MS: u64 = 60_000;
/// How long the picture of an app that opens stays once the app is in front, ms.
/// Until then the compositor may still show the window that was there before.
pub(crate) const OPENING_HOLD_MS: u64 = 250;
/// The picture of an app that opens is not shown when the app is in front within this
/// time of the tap, ms.
pub(crate) const OPENING_WAIT_MS: u64 = 150;
/// How long an app that was asked for beside another one is marked, ms, when nobody
/// says any more that it opens.
const WANTED_MS: u64 = 12_000;
/// The cover says that it takes a while after this time, ms.
const COVER_SLOW_MS: u64 = 10_000;
/// How long the arrows wait for the car to give the picture another size, ms.
const SIZE_SWITCH_MS: u64 = 2_000;
/// How long the dock stays over a fullscreen video after a touch, ms.
const DOCK_LINGER_MS: u64 = 5_000;
/// Redraw interval while a toast, a countdown, the assistant or playback is on screen, ms.
const ANIMATION_REPAINT_MS: u64 = 250;
/// Redraw interval while a key is held for repeat, ms.
const KEY_REPEAT_REPAINT_MS: u64 = 40;
/// After a `Hello`, how long the shell waits for the daemon's `Foreground` replay
/// before it reports its own screen, ms. Reporting earlier could tell a daemon
/// that has Waze in front that the launcher is.
pub const FOREGROUND_REPLAY_GRACE_MS: u64 = 500;

/// What the transport thread (or the demo daemon) hands to the UI.
pub enum Transport {
    /// The real daemon over loopback IPC.
    Daemon {
        /// Commands to the IPC thread.
        commands: tokio::sync::mpsc::Sender<ShellCommand>,
        /// Inputs from the IPC thread (bounded and coalescing, see `inbox`).
        inbox: SharedInbox,
        /// The IPC thread; kept so it lives as long as the window.
        _thread: std::thread::JoinHandle<()>,
    },
    /// The built-in fake daemon.
    Demo {
        /// The fake daemon.
        daemon: Box<FakeDaemon>,
        /// Last tick.
        last_tick: Instant,
    },
}

impl Transport {
    /// Sends a command. A full or closed queue is logged (by name) and the command dropped.
    fn send(&mut self, command: ShellCommand) {
        match self {
            Self::Daemon { commands, .. } => {
                let name = ipc_client::command_name(&command);
                if let Err(err) = commands.try_send(command) {
                    tracing::warn!(command = name, %err, "command not sent: the link is busy or closed");
                }
            }
            Self::Demo { daemon, .. } => daemon.handle(command),
        }
    }

    /// Tells the queue whether the side bar is there to show a turn. `true` when it has
    /// to be drawn again (see `Inbox::hide_bar`).
    fn hide_bar(&self, hidden: bool) -> bool {
        matches!(self, Self::Daemon { inbox, .. } if inbox::lock(inbox).hide_bar(hidden))
    }

    /// Collects everything that arrived since the last frame.
    fn drain(&mut self, unix_ms: u64, out: &mut Vec<ShellInput>) {
        match self {
            Self::Daemon { inbox, .. } => out.extend(inbox::lock(inbox).take()),
            Self::Demo { daemon, last_tick } => {
                // In a test on a busy computer a call would come in at any moment.
                if !cfg!(test) && last_tick.elapsed() >= DEMO_TICK {
                    daemon.tick(unix_ms);
                    *last_tick = Instant::now();
                }
                while let Some(event) = daemon.pop_event() {
                    out.push(ShellInput::Event(Box::new(event)));
                }
            }
        }
    }
}

/// Something the user asked for on screen.
#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    /// Send a command to the daemon.
    Send(ShellCommand),
    /// Open one of our screens (with its entry commands).
    Open(Screen),
    /// Go back one screen (or close the assistant panel).
    Back,
    /// Return to the launcher (and leave any external app in front).
    Home,
    /// Ask the car for the other size of the picture.
    SwitchSize,
    /// How large the Android apps draw, per cent.
    Zoom(u16),
    /// Open (`true`) or close the assistant overlay.
    Assistant(bool),
    /// Answer the arrival banner: Go (`true`) or Dismiss (`false`).
    ResolveArrival {
        /// `true` to navigate there.
        accept: bool,
    },
    /// Open (`true`) or close the type-into-app sheet.
    TypeSheet(bool),
    /// An app's icon was tapped.
    OpenApp(AppId),
    /// An app is to end and to open again.
    RestartApp(AppId),
    /// Open (`true`) or close "Set up with your phone". Open again: a new code.
    PhoneSetup(bool),
}

/// What the pump remembers about the assistant to open and close its panel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssistantWatch {
    /// The phase seen on the previous pump.
    pub phase: AssistantPhase,
    /// The panel was opened by a turn starting, not by the user: it closes itself.
    pub auto: bool,
    /// Since when the assistant has been idle (or failed), ms.
    pub idle_since: Option<u64>,
}

/// A window that does not have the size it should have.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SizeMiss {
    wanted: egui::Vec2,
    since_ms: u64,
    frames: u32,
    asked_ms: Option<u64>,
}

/// The application.
pub struct ShellApp {
    transport: Transport,
    pub(crate) state: ShellState,
    pub(crate) stack: ScreenStack,
    pub(crate) config: Arc<Config>,
    pub(crate) bench: (u32, u32),
    pub(crate) search: SearchModel,
    pub(crate) keyboard: Keyboard,
    pub(crate) repeat: KeyRepeat,
    pub(crate) assistant_open: bool,
    pub(crate) assistant: AssistantWatch,
    pub(crate) phone_digits: String,
    pub(crate) call_keypad: bool,
    /// Somebody is looked for to call beside the call that is up.
    pub(crate) adding_call: bool,
    /// Asks an iPhone that refuses its calls again, from its page.
    pub(crate) connect_ask: crate::ui::settings::ConnectAsk,
    /// Somebody tapped a tab of the phone: it opens there again.
    pub(crate) phone_tab_chosen: bool,
    /// The phone book in its order, and who has which number.
    pub(crate) book: crate::ui::people::Book,
    pub(crate) contact_filter: String,
    pub(crate) contact_filter_open: bool,
    /// The contact whose numbers are listed, to pick one.
    pub(crate) contact_shown: Option<carlink_core::Contact>,
    pub(crate) music_query: String,
    pub(crate) video_query: String,
    /// The music screen: where it is, and the pictures it shows.
    pub(crate) music: crate::ui::music::MusicView,
    pub(crate) covers: crate::covers::Covers,
    /// "Set up with your phone", while it is open.
    pub(crate) setup: Option<crate::ui::setup::SetupSheet>,
    /// Text for the type-into-app sheet, while it is open.
    pub(crate) type_sheet: Option<String>,
    /// The sheet belongs to a field tapped on the page: `Some(true)` for a password.
    pub(crate) sheet_field: Option<bool>,
    /// The page's focused field as of the last pump: `Some(true)` for a password.
    seen_field: Option<bool>,
    /// The dictation this shell started, and the field it writes to.
    pub(crate) mic: Option<crate::dictation::Dictation>,
    /// Places of an ambiguous navigation, to pick from on the search screen.
    pub(crate) nav_choices: Vec<Place>,
    /// The list of the screen, and how far it is moved.
    pub(crate) list: List,
    /// How far the contacts were moved when one of them was opened.
    pub(crate) contacts_at: f32,
    pub(crate) started: Instant,
    /// A time that stands still, for tests and for pictures of the demo.
    clock: Option<u64>,
    /// What moves on the screen.
    pub(crate) motion: Motion,
    /// The launcher's pages, gestures and picture.
    pub(crate) home: HomeView,
    /// An app that was started, until it is in front.
    pub(crate) opening: Option<Opening>,
    /// The app that the daemon opens, once it had its picture here or was called off.
    pub(crate) announced: Option<AppId>,
    /// The same, once a note has said that Android starts for it.
    pub(crate) noted: Option<AppId>,
    /// What changed its place or its meaning a moment ago and takes no taps.
    pub(crate) guard: crate::ui::guard::Guard,
    /// The app that was asked for beside another one, when, and
    /// `ShellState::launch_failures` then. It is marked in the side bar until it is
    /// there.
    pub(crate) wanted: Option<(AppId, u64, u64)>,
    /// Since when the cover is there, ms.
    covered_ms: Option<u64>,
    /// An external app showed through as of the last pump.
    seen_uncovered: bool,
    /// Android was changing how fine this app is drawn.
    seen_fitting: Option<AppId>,
    /// Our notice was there in place of a video as of the last pump.
    seen_gate: bool,
    /// The window is marked as see-through. It is made that way.
    see_through: bool,
    /// The cards of the last picture that lie over the screen.
    pub(crate) card_rects: Vec<egui::Rect>,
    touch_area: crate::touch_area::TouchArea,
    /// The place of the side bar that is chosen in the settings.
    pub(crate) bar_place: usize,
    /// The arrangement before it was put back in the settings, while its page is open.
    pub(crate) layout_before: Option<carlink_core::HomeLayout>,
    /// The Wi-Fi settings, and what is typed there.
    pub(crate) wifi: crate::ui::wifi::WifiView,
    /// The pages of the usual places.
    pub(crate) places: crate::ui::places::PlacesView,
    /// The device whose button was tapped once to forget it, and when, ms.
    pub(crate) forgets: Option<(String, u64)>,
    /// The finger on Home.
    pub(crate) home_press: HomePress,
    /// The next turn, while the map is not in front.
    pub(crate) turn: crate::ui::turn::TurnWatch,
    /// The colours a fade started from, the ones it goes to, and since when.
    fade: (Palette, Palette, u64),
    /// The player was in front when these colours were chosen.
    fade_player: bool,
    /// A finger is on the glass.
    touched: bool,
    external_mode: ExternalMode,
    /// Strip mode: the window is currently shrunk to the dock.
    window_external: bool,
    /// Until when the dock stays over a fullscreen video, ms; `None` without one.
    dock_until: Option<u64>,
    /// Until when the arrows wait for the car, ms.
    switching_until: u64,
    /// The window has not got the size it was asked to take.
    size_miss: Option<SizeMiss>,
    /// The fullscreen request of `--fullscreen`, sent once.
    fullscreen: bool,
    fullscreen_pending: bool,
    last_screen_sent: Option<Screen>,
    last_display: Option<(u32, u32)>,
    seen_foreground: Option<AppId>,
    seen_call: CallStatus,
    /// A call was ringing as of the last pump.
    seen_ringing: bool,
    /// `state.hello_count` as of the last pump.
    seen_hello_count: u64,
    /// When the current connection's `Hello` was seen, ms.
    hello_at_ms: u64,
    seen_passkey: bool,
    /// `--tap-slop-px`, when given.
    pub(crate) tap_slop_px: Option<f32>,
    /// `--tap-max-s`, when given.
    tap_max_s: Option<f32>,
    /// The click limits last handed to egui `(distance px, duration s)`.
    tap_applied: Option<(f32, f64)>,
    next_id: u64,
    session_seq: u64,
    /// Every command sent, for the tests.
    #[cfg(test)]
    pub(crate) sent: Vec<ShellCommand>,
}

impl ShellApp {
    /// Builds the application around a transport.
    pub fn new(options: &Options, config: Arc<Config>, transport: Transport) -> Self {
        let bench = bench_size(options, &config);
        // The motion gates start from the config until the daemon reports its own.
        let mut state = ShellState::new();
        state.gates = Gates {
            keyboard_allowed: config.safety.keyboard_allowed(MotionState::Unknown),
            video_allowed: config.safety.video_allowed(MotionState::Unknown),
        };
        let mut app = Self {
            transport,
            state,
            stack: ScreenStack::new(),
            config,
            bench,
            search: SearchModel::new("s0"),
            keyboard: Keyboard::new(),
            repeat: KeyRepeat::default(),
            assistant_open: false,
            assistant: AssistantWatch::default(),
            phone_digits: String::new(),
            call_keypad: false,
            adding_call: false,
            connect_ask: Default::default(),
            phone_tab_chosen: false,
            book: crate::ui::people::Book::default(),
            contact_filter: String::new(),
            contact_filter_open: false,
            contact_shown: None,
            music_query: String::new(),
            video_query: String::new(),
            music: crate::ui::music::MusicView::default(),
            covers: crate::covers::Covers::default(),
            setup: None,
            type_sheet: None,
            sheet_field: None,
            seen_field: None,
            mic: None,
            nav_choices: Vec::new(),
            list: List::default(),
            contacts_at: 0.0,
            started: Instant::now(),
            clock: None,
            motion: Motion::default(),
            home: HomeView::default(),
            opening: None,
            announced: None,
            noted: None,
            guard: crate::ui::guard::Guard::default(),
            wanted: None,
            covered_ms: None,
            seen_uncovered: false,
            seen_fitting: None,
            seen_gate: false,
            see_through: true,
            card_rects: Vec::new(),
            touch_area: crate::touch_area::TouchArea::default(),
            bar_place: 0,
            layout_before: None,
            wifi: crate::ui::wifi::WifiView::default(),
            places: crate::ui::places::PlacesView::default(),
            forgets: None,
            home_press: HomePress::Up,
            turn: crate::ui::turn::TurnWatch::default(),
            fade: (Palette::DARK, Palette::DARK, 0),
            fade_player: false,
            touched: false,
            external_mode: options.external_mode,
            window_external: false,
            dock_until: None,
            switching_until: 0,
            size_miss: None,
            fullscreen: options.fullscreen,
            fullscreen_pending: options.fullscreen,
            last_screen_sent: None,
            last_display: None,
            seen_foreground: None,
            seen_call: CallStatus::Idle,
            seen_ringing: false,
            seen_hello_count: 0,
            hello_at_ms: 0,
            seen_passkey: false,
            tap_slop_px: options.tap_slop_px,
            tap_max_s: options.tap_max_s,
            tap_applied: None,
            next_id: 0,
            session_seq: 0,
            #[cfg(test)]
            sent: Vec::new(),
        };
        if matches!(app.transport, Transport::Demo { .. }) {
            app.state.apply(ShellInput::Connected, 0);
        }
        app
    }

    /// Starts the real daemon link at `addr`. `wake` repaints the window.
    pub fn daemon_transport(addr: SocketAddr, wake: Wake) -> std::io::Result<Transport> {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(ipc_client::COMMAND_QUEUE);
        let inbox = inbox::shared();
        let thread = ipc_client::spawn(addr, Arc::clone(&inbox), wake, cmd_rx)?;
        Ok(Transport::Daemon {
            commands: cmd_tx,
            inbox,
            _thread: thread,
        })
    }

    /// The fake-daemon transport for `--demo`.
    pub fn demo_transport(display: carlink_core::DisplayInfo) -> Transport {
        Transport::Demo {
            daemon: Box::new(FakeDaemon::new(display, unix_ms())),
            last_tick: Instant::now(),
        }
    }

    /// Monotonic milliseconds since the window opened.
    pub fn now_ms(&self) -> u64 {
        self.clock
            .unwrap_or_else(|| self.started.elapsed().as_millis() as u64)
    }

    /// Stops the clock at `ms`, to see one moment of something that moves.
    pub fn set_clock(&mut self, ms: u64) {
        self.clock = Some(ms);
    }

    /// Nothing happens in the demo by itself. It runs by the real time, and a test on
    /// a busy PC would get its call or its drive in the middle.
    #[cfg(test)]
    pub(crate) fn still_demo(&mut self) {
        if let Transport::Demo { last_tick, .. } = &mut self.transport {
            *last_tick = Instant::now() + Duration::from_secs(86_400);
        }
    }

    /// The layout for a window of `window_w` x `window_h` pixels. The car's safe
    /// area, when it reported one, limits the layout.
    pub fn layout(&self, window_w: u32, window_h: u32) -> Layout {
        let shell = &self.config.shell;
        let (mm, safe) = match self.usable_display() {
            Some(display) => (display.width_mm, Some(display.safe_area)),
            None => (0, None),
        };
        let layout = Layout::new(
            window_w,
            window_h,
            mm,
            shell.min_touch_target_mm,
            shell.scale,
        );
        match safe {
            Some(area) => layout.with_safe_area(area),
            None => layout,
        }
    }

    /// The layout for the window as it is now, `size` large. One that is only as wide
    /// as the side bar, also for the moment until it has grown again, keeps the layout
    /// of the full size: the bar must not follow the width of the window.
    fn window_layout(&self, size: egui::Vec2) -> Layout {
        if self.window_external || size.x < self.small_size().x + 1.0 {
            let (w, h) = self.full_size();
            self.layout(w, h)
        } else {
            self.layout(size.x.round() as u32, size.y.round() as u32)
        }
    }

    /// The size of the window while an external app is in front: the side bar.
    fn small_size(&self) -> egui::Vec2 {
        let (w, h) = self.full_size();
        egui::vec2(self.layout(w, h).dock_w, h as f32)
    }

    /// The window size we want: the car's display once known, else the bench size.
    fn full_size(&self) -> (u32, u32) {
        match self.usable_display() {
            Some(display) => (display.width_px, display.height_px),
            None => self.bench,
        }
    }

    /// The car's display, unless its size is outside [`SIZE_RANGE`]. The numbers
    /// come from the car, so they must not be able to make a zero-size or giant
    /// window.
    fn usable_display(&self) -> Option<DisplayInfo> {
        self.state
            .display
            .filter(|d| SIZE_RANGE.contains(&d.width_px) && SIZE_RANGE.contains(&d.height_px))
    }

    /// Notices a changed car display and logs it once. Returns the size the window
    /// should take then.
    fn display_change(&mut self) -> Option<(u32, u32)> {
        let reported = self.state.display.map(|d| (d.width_px, d.height_px));
        if reported == self.last_display {
            return None;
        }
        self.last_display = reported;
        self.switching_until = 0;
        let d = self.state.display?;
        if self.usable_display().is_none() {
            tracing::warn!(
                width_px = d.width_px,
                height_px = d.height_px,
                bench = ?self.bench,
                "car display size is out of range; using the bench size"
            );
        } else {
            tracing::info!(
                width_px = d.width_px,
                height_px = d.height_px,
                width_mm = d.width_mm,
                height_mm = d.height_mm,
                safe_x = d.safe_area.x,
                safe_y = d.safe_area.y,
                safe_w = d.safe_area.width,
                safe_h = d.safe_area.height,
                "car display"
            );
        }
        Some(self.full_size())
    }

    /// The colours for the current theme choice and car night mode.
    pub fn palette(&self) -> Palette {
        if self.player_in_front() {
            return Palette::DARK;
        }
        Palette::select(self.look().theme, self.state.night)
    }

    /// The player is on the screen. It is dark by day too, for its cover.
    fn player_in_front(&self) -> bool {
        self.stack.current() == Screen::NowPlaying
            && (self.centre_is_ours() || self.opening.is_some())
            && self.player_shown()
    }

    /// The colours to draw with now: between day and night they cross over once,
    /// with the player they change at once. Under a finger they wait.
    fn faded_palette(&mut self, now_ms: u64) -> Palette {
        let to = self.palette();
        let player = self.player_in_front();
        let moved = std::mem::replace(&mut self.fade_player, player) != player;
        // The first colours are simply there.
        if self.fade.2 == 0 || moved {
            self.fade = (to, to, now_ms.max(1));
        } else if to != self.fade.1 && !self.touched {
            self.fade = (self.fade_at(now_ms), to, now_ms.max(1));
        }
        self.fade_at(now_ms)
    }

    /// The colours of the fade at a time.
    pub(crate) fn fade_at(&self, now_ms: u64) -> Palette {
        let (from, to, since) = self.fade;
        let t = now_ms.saturating_sub(since) as f32 / theme::FADE_MS as f32;
        if t >= 1.0 || from == to {
            to
        } else {
            from.mix(&to, t)
        }
    }

    /// How much one sees of the picture of an app that opens.
    pub(crate) fn opening_share(&self) -> f32 {
        let now = self.motion.now();
        self.opening.as_ref().map_or(0.0, |o| o.share(now))
    }

    #[cfg(test)]
    fn opening_share_at(&self, now_ms: u64) -> f32 {
        self.opening.as_ref().map_or(0.0, |o| o.share(now_ms))
    }

    /// One of our screens is drawn. It also stays until the picture of an app that
    /// opens has covered it.
    pub(crate) fn ours_drawn(&self) -> bool {
        (self.centre_is_ours() || self.opening.is_some()) && self.opening_share() < 1.0
    }

    /// The page of ours that one sees.
    fn place(&self) -> Option<motion::Place> {
        if !self.ours_drawn() || self.state.video_gate_closed() {
            return None;
        }
        let screen = self.stack.current();
        let (steps, part, tabs) = match screen {
            Screen::NowPlaying => self.music.place(),
            Screen::Wifi => {
                let (steps, part) = self.wifi.place();
                (steps, part, false)
            }
            Screen::Phone => {
                let quiet = self.state.call.status == CallStatus::Idle || self.adding_call;
                let contact = self.contact_shown.as_ref().filter(|_| quiet);
                let shown = contact.map(|c| c.name.clone());
                (
                    usize::from(shown.is_some()),
                    shown.unwrap_or_default(),
                    false,
                )
            }
            _ => (0, String::new(), false),
        };
        let page = if screen == Screen::Settings {
            self.stack.page()
        } else {
            SettingsPage::Main
        };
        let steps = steps
            + match page {
                SettingsPage::Main => 0,
                SettingsPage::Place => 2,
                SettingsPage::PlaceName => 3,
                _ => 1,
            };
        let setup = self.setup.is_some();
        Some(motion::Place {
            depth: (self.stack.depth() + usize::from(setup), steps),
            screen,
            page,
            part: if setup { "setup".into() } else { part },
            tabs: tabs && !setup,
            call: screen == Screen::Phone
                && (self.guard.dialled().is_some()
                    || (self.state.call.status != CallStatus::Idle && !self.adding_call)),
        })
    }

    /// Starts an app from its icon.
    fn open_app(&mut self, app: AppId) {
        match tiles::action_for(&app) {
            TileAction::Assistant => {
                let start = !assistant_active(self.state.assistant.phase);
                self.apply(UiAction::Assistant(start));
            }
            TileAction::Open(screen) => {
                if screen == Screen::Phone {
                    self.adding_call = false;
                }
                if screen == Screen::NowPlaying && self.player_shown() && self.phone_plays() {
                    // The icon is Spotify's, not that of the phone's player.
                    self.music.leave();
                }
                if self.stack.current() != screen || self.state.external_foreground() {
                    self.open(screen);
                }
            }
            TileAction::Launch(app) => {
                if self.state.foreground.as_ref() == Some(&app) {
                    return;
                }
                let command = ShellCommand::Launch { app: app.clone() };
                self.bring_up(app, command);
            }
        }
    }

    /// Ends an app and opens it again.
    fn restart_app(&mut self, app: AppId) {
        let command = ShellCommand::RestartApp { app: app.clone() };
        match tiles::action_for(&app) {
            // Its connection is made anew; the daemon tells when it is there.
            _ if app == AppId::Spotify => self.send(command),
            TileAction::Launch(app) => self.bring_up(app, command),
            // Its page stays, and the account behind it starts anew.
            TileAction::Open(screen @ Screen::Starlink) => {
                self.send(command);
                self.open(screen);
            }
            // A screen of ours has nothing to start anew.
            TileAction::Open(_) | TileAction::Assistant => {}
        }
    }

    /// Sends the command that brings an app to the front, and shows that it opens.
    fn bring_up(&mut self, app: AppId, command: ShellCommand) {
        let now = self.now_ms();
        if !self.centre_is_ours() {
            let failures = self.state.launch_failures;
            self.wanted = Some((app.clone(), now, failures));
        } else {
            // The picture of an app that is there already stays, for another try
            // or for the next app.
            let before = self.opening.take();
            let before = before.filter(|o| o.app == app || o.share(now) > 0.0);
            let screen = self.stack.current();
            let mut opening = Opening::new(app.clone(), now, screen, &self.state);
            if let Some(before) = before {
                opening.from = before.from;
            }
            self.opening = Some(opening);
        }
        self.send(command);
    }

    /// Keeps our own screen, or the picture of an app that opens, until the window of
    /// the app is there, tapped or not. Ends it when the app will not come.
    fn watch_opening(&mut self, now_ms: u64) {
        // With the video gate closed our notice is there instead of the app.
        let external = !self.centre_is_ours();
        let was = std::mem::replace(&mut self.seen_uncovered, external);
        let came = external && !was;
        let gated = std::mem::replace(&mut self.seen_gate, self.state.video_gate_closed());
        if came && let Some(app) = self.state.foreground.clone() {
            let (since, from) = match &self.opening {
                Some(opening) if opening.app == app => (opening.since, opening.from),
                // In place of our notice, not of the screen below it.
                _ if gated => (now_ms, now_ms.saturating_sub(motion::OPENING_MS as u64)),
                _ => (now_ms, now_ms + OPENING_WAIT_MS),
            };
            let mut opening = Opening::new(app, since, self.stack.current(), &self.state);
            (opening.from, opening.there) = (from, Some(now_ms));
            self.opening = Some(opening);
        }
        // The app in front builds its picture anew: ours is over it until that is done.
        let fitting = self.state.android.fitting.clone();
        let begins = fitting.is_some() && self.seen_fitting != fitting;
        self.seen_fitting.clone_from(&fitting);
        if let Some(app) = fitting.filter(|_| begins && external && self.opening.is_none())
            && self.state.foreground.as_ref() == Some(&app)
        {
            let mut opening = Opening::new(app, now_ms, self.stack.current(), &self.state);
            (opening.from, opening.there) = (now_ms, Some(now_ms));
            opening.blank = true;
            self.opening = Some(opening);
        }
        let (state, screen) = (&self.state, self.stack.current());
        let over = self.opening.as_mut().is_some_and(|o| {
            let called_off = o.there.is_none()
                && !o.remote
                && (state.launch_failures != o.failures || screen != o.screen);
            !state.connected
                || state.video_gate_closed()
                || called_off
                || o.is_over(state, external, now_ms)
        });
        if over {
            self.opening = None;
        }
    }

    /// The mark of an app that was asked for beside another one goes when the app is
    /// there, or will not come.
    fn watch_wanted(&mut self, now_ms: u64) {
        let Some((app, since, failures)) = &self.wanted else {
            return;
        };
        // While Android starts the daemon still opens it.
        let waits = self.state.android.opening.as_ref() == Some(app);
        if self.centre_is_ours()
            || self.state.foreground.as_ref() == Some(app)
            || self.state.launch_failures != *failures
            || (!waits && now_ms.saturating_sub(*since) >= WANTED_MS)
        {
            self.wanted = None;
        }
    }

    /// Whoever opens the phone sees the calls that were missed.
    fn watch_missed_calls(&mut self) {
        let phone = self.stack.current() == Screen::Phone && !self.state.external_foreground();
        if phone && std::mem::take(&mut self.state.missed_calls) > 0 {
            let mut actions = Vec::new();
            self.show_phone_tab(PhoneTab::Recents, &mut actions);
            self.contact_filter_open = false;
            self.repeat.release();
            self.contact_shown = None;
            self.guard.note_page(self.motion.now());
            for action in actions {
                self.apply(action);
            }
        }
    }

    /// Ends arranging when it was left alone or something else needs the screen.
    fn watch_arranging(&mut self, now_ms: u64) {
        let ready = self.state.ready();
        let ringing = ringing_call(&self.state.call).is_some();
        // A finger on icons that are gone is not meant for them when they are back,
        // nor is one that was there when a call began to ring.
        if !ready
            || (ringing && !self.seen_ringing)
            || self.stack.current() != Screen::Home
            || !self.centre_is_ours()
        {
            self.home.let_go();
        }
        self.seen_ringing = ringing;
        let Some(arranging) = &mut self.home.arranging else {
            return;
        };
        if !ready {
            // Nobody is there to save it: wait for the daemon.
            arranging.touched_ms = now_ms;
            return;
        }
        if now_ms.saturating_sub(arranging.touched_ms) >= arrange::IDLE_MS
            || self.stack.current() != Screen::Home
            || !self.centre_is_ours()
            || ringing
        {
            self.finish_arranging();
        }
    }

    /// Leaves arranging and has the daemon save what changed.
    pub(crate) fn finish_arranging(&mut self) {
        let Some(arranging) = self.home.arranging.take() else {
            return;
        };
        self.home.let_go();
        if let Some(home) = arranging.finish() {
            self.save_home(home);
        }
    }

    /// Shows another arrangement at once and has the daemon save it.
    pub(crate) fn save_home(&mut self, home: carlink_core::HomeLayout) {
        self.send(ShellCommand::SetSetting {
            key: "shell.home".to_owned(),
            value: serde_json::json!(home),
        });
        if let Some(settings) = &mut self.state.settings {
            settings.look.home = home;
        }
    }

    /// Sends a command to the daemon (or the demo daemon).
    pub fn send(&mut self, command: ShellCommand) {
        self.note_expected(&command);
        #[cfg(test)]
        self.sent.push(command.clone());
        self.transport.send(command);
    }

    /// The cover has been there for long.
    fn cover_is_slow(&mut self, now_ms: u64) -> bool {
        let since = *self.covered_ms.get_or_insert(now_ms);
        now_ms.saturating_sub(since) >= COVER_SLOW_MS
    }

    /// Records the request id of a list request, so only its answer is kept, a call
    /// that is declined, and what the player shall do.
    fn note_expected(&mut self, command: &ShellCommand) {
        if let ShellCommand::Music(command) = command {
            self.state.wish(command, self.motion.now());
        }
        if matches!(
            command,
            ShellCommand::Call(
                CallCommand::Answer | CallCommand::HangUp | CallCommand::RejectWaiting
            )
        ) && ringing_call(&self.state.call).is_some()
        {
            self.guard.note_answered(self.motion.now());
        }
        if matches!(command, ShellCommand::Call(CallCommand::HangUp)) {
            self.guard.note_ended(&self.state.call, self.motion.now());
        }
        match command {
            ShellCommand::Call(CallCommand::HangUp)
                if self.state.call.status == CallStatus::Incoming =>
            {
                self.state.declined = true;
            }
            ShellCommand::FindFuel { request_id } => {
                self.state.expected.places = Some(*request_id);
            }
            ShellCommand::Music(MusicCommand::Search { request_id, .. }) => {
                self.state.expected.music = Some(*request_id);
            }
            ShellCommand::Music(MusicCommand::Browse { request_id, uri }) => {
                let now_ms = self.now_ms();
                self.state.expect_music_page(*request_id, uri, now_ms);
            }
            ShellCommand::Video(VideoCommand::Search { request_id, .. }) => {
                self.state.expected.videos = Some(*request_id);
                self.state.no_videos = false;
            }
            ShellCommand::Call(CallCommand::FindContacts { request_id, .. }) => {
                self.state.expected.contacts = Some(*request_id);
            }
            _ => {}
        }
    }

    /// A fresh request id for a command that expects an answer.
    pub fn request_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Opens a screen, running its entry commands. Over an external app the
    /// launcher comes back first, so the screen is not hidden behind it.
    pub fn open(&mut self, screen: Screen) {
        let waits = self.call_off_announced();
        let opening = self.opening.take().is_some() || waits;
        if self.state.external_foreground() {
            self.leave_external();
        } else if opening {
            // An app that is still starting must not cover this screen later.
            self.send(ShellCommand::GoHome);
        }
        if screen == Screen::Search {
            self.begin_search();
        }
        if screen == Screen::Phone && self.stack.current() != screen {
            // The whole phone book is asked for, not what was searched last.
            self.contact_filter.clear();
            self.contact_filter_open = false;
            self.repeat.release();
            self.guard.note_page(self.motion.now());
        }
        self.entry_commands(screen);
        if screen == Screen::NowPlaying && self.stack.current() != screen {
            // The first picture decides between the player and the start page.
            self.music.leave();
        }
        self.contact_shown = None;
        self.adding_call = false;
        self.list = List::default();
        if screen == Screen::Phone && self.stack.current() != screen {
            // Whoever is called most is one tap away, and everybody can be found.
            self.choose_phone_tab();
        }
        self.stack.push(screen);
    }

    /// The commands a screen sends when it appears (or after a reconnect). They do
    /// not touch what the user typed.
    fn entry_commands(&mut self, screen: Screen) {
        match screen {
            Screen::Search => self.send(ShellCommand::GetRecents),
            Screen::Phone => {
                let request_id = self.request_id();
                let query = self.contact_filter.trim().to_owned();
                self.send(ShellCommand::Call(CallCommand::FindContacts {
                    request_id,
                    query,
                }));
            }
            // Its page tells whether there are contacts.
            Screen::Bluetooth => {
                let request_id = self.request_id();
                let query = String::new();
                self.send(ShellCommand::Call(CallCommand::FindContacts {
                    request_id,
                    query,
                }));
            }
            Screen::Settings => {
                self.send(ShellCommand::GetSettings);
                self.send(ShellCommand::Spotify(SpotifyCommand::GetStatus));
            }
            // The daemon hears that its list is open.
            Screen::Wifi => self.wifi.look_again(),
            Screen::Home
            // They ask for their pages themselves.
            | Screen::Fuel
            | Screen::NowPlaying
            | Screen::Video
            | Screen::Display
            | Screen::SideBar
            | Screen::BluetoothSwitches
            | Screen::Pairing
            | Screen::Starlink => {}
        }
    }

    /// Asks the daemon to bring the launcher back over an external app.
    fn leave_external(&mut self) {
        self.send(ShellCommand::GoHome);
        self.state.foreground = None;
    }

    /// A new, empty destination search in a new autocomplete session. The session id
    /// is unique across shell restarts too (unix milliseconds plus a counter).
    pub fn begin_search(&mut self) {
        self.session_seq += 1;
        let session = format!("s{}-{}", unix_ms(), self.session_seq);
        self.search = SearchModel::new(session);
        self.keyboard = Keyboard::new();
        self.repeat.release();
        self.nav_choices.clear();
    }

    /// The YouTube site is in front and not covered by the motion gate.
    pub(crate) fn youtube_page_visible(&self) -> bool {
        self.state.foreground == Some(AppId::YouTube) && self.state.gates.video_allowed
    }

    /// Carries out one user action.
    pub fn apply(&mut self, action: UiAction) {
        match action {
            UiAction::Send(command) => self.send(command),
            UiAction::Open(screen) => self.open(screen),
            UiAction::Back => {
                // Over an app its sign is in the side bar, and Back is the app's.
                if self.assistant_open && self.centre_is_ours() {
                    self.stop_assistant_turn();
                    self.close_assistant();
                } else if self.setup.is_some() {
                    self.close_setup();
                } else if self.youtube_page_visible() {
                    // Back belongs to the site: from a video to the list. The
                    // daemon goes home when there is no page to go back to.
                    self.send(ShellCommand::Video(VideoCommand::Back));
                } else if self.state.foreground == Some(AppId::StarlinkAccount) {
                    // The same, but behind its first page is the page of the dish.
                    self.send(ShellCommand::AccountBack);
                } else if self.state.external_foreground() {
                    // Back from an app shows the shell screen it was opened from,
                    // such as Settings after a sign-in page.
                    self.leave_external();
                } else {
                    let inside = match self.stack.current() {
                        Screen::NowPlaying => self.music.back(),
                        Screen::Phone => self.phone_back(),
                        Screen::Wifi => self.wifi_back(),
                        _ => false,
                    };
                    self.list = List::default();
                    if !inside {
                        self.stack.back();
                    } else if self.stack.current() == Screen::Phone {
                        // The contacts are where they were left.
                        self.list = List::at(self.contacts_at);
                    }
                }
            }
            UiAction::SwitchSize => {
                let now_ms = self.now_ms();
                if now_ms >= self.switching_until {
                    self.switching_until = now_ms + SIZE_SWITCH_MS;
                    self.send(ShellCommand::SwitchScreenSize);
                }
            }
            UiAction::Zoom(percent) => {
                if self.look().app_size_pct != percent {
                    if let Some(settings) = &mut self.state.settings {
                        settings.look.app_size_pct = percent;
                    }
                    self.send(ShellCommand::Zoom { percent });
                }
            }
            UiAction::Home => {
                self.finish_arranging();
                let waits = self.call_off_announced();
                let opening = self.opening.take().is_some() || waits;
                if opening && !self.state.external_foreground() {
                    // It may still come up: ask for the launcher once more.
                    self.send(ShellCommand::GoHome);
                }
                self.stop_assistant_turn();
                self.close_assistant();
                self.close_type_sheet();
                if self.state.foreground.is_some() {
                    self.leave_external();
                }
                self.stack.home();
                self.list = List::default();
            }
            UiAction::Assistant(open) => {
                self.assistant_open = open;
                self.assistant.auto = false;
                self.assistant.idle_since = Some(self.now_ms());
                self.send(ShellCommand::Assistant { start: open });
            }
            UiAction::ResolveArrival { accept } => {
                if let Some(arrival) = self.state.arrival.take() {
                    self.send(ShellCommand::ResolveArrival {
                        id: arrival.destination.id,
                        accept,
                    });
                }
            }
            UiAction::TypeSheet(open) => {
                if open {
                    // It types into the page's field, so a known password stays one.
                    let field = self.page_field();
                    self.sheet_field = field.as_ref().map(|f| f.secret);
                    self.type_sheet = Some(field.map(|f| f.text).unwrap_or_default());
                } else {
                    self.close_type_sheet();
                }
            }
            UiAction::OpenApp(app) => self.open_app(app),
            UiAction::RestartApp(app) => self.restart_app(app),
            UiAction::PhoneSetup(true) => {
                let now_ms = self.now_ms();
                self.open_setup(now_ms);
            }
            UiAction::PhoneSetup(false) => self.close_setup(),
        }
    }

    /// Closes the type sheet without typing. A field tapped on the page loses the
    /// focus, so the next tap on it opens the sheet again.
    pub(crate) fn close_type_sheet(&mut self) {
        self.type_sheet = None;
        if self.sheet_field.take().is_some() {
            self.send(ShellCommand::Video(VideoCommand::LeaveField));
        }
    }

    /// The text field that has the focus on the YouTube site or on another web page.
    fn page_field(&self) -> Option<TextField> {
        if self.youtube_page_visible() {
            self.state.video.text_field.clone()
        } else if self
            .state
            .foreground
            .as_ref()
            .is_some_and(AppId::is_web_page)
        {
            self.state.sign_in_field.clone()
        } else {
            None
        }
        .filter(|_| self.state.gates.keyboard_allowed)
    }

    /// Opens the sheet when the user taps a text field on the page, and closes it
    /// when the page no longer has one.
    fn watch_page_field(&mut self) {
        let field = self.page_field();
        let secret = field.as_ref().map(|f| f.secret);
        if secret == self.seen_field {
            return;
        }
        self.seen_field = secret;
        match field {
            Some(field) => {
                self.type_sheet = Some(field.text);
                self.sheet_field = secret;
                self.keyboard = Keyboard::new();
                self.repeat.release();
            }
            None if self.sheet_field.take().is_some() => self.type_sheet = None,
            None => {}
        }
    }

    /// Cancels a running assistant turn (listening, thinking or speaking). Called
    /// when Home or Back takes its card away.
    fn stop_assistant_turn(&mut self) {
        if assistant_active(self.state.assistant.phase) {
            self.send(ShellCommand::Assistant { start: false });
        }
    }

    /// Hides the assistant's card.
    fn close_assistant(&mut self) {
        self.assistant_open = false;
        self.assistant.auto = false;
    }

    /// Navigates to a destination the user picked on screen.
    pub fn navigate_input(&mut self, input: DestinationInput, app: Option<NavApp>) {
        let request_id = self.request_id();
        self.send(ShellCommand::Navigate {
            request_id,
            input,
            app,
            action: NavAction::Navigate,
        });
    }

    /// Reacts to the answer of a navigation request.
    pub(crate) fn on_nav_result(&mut self, result: Result<NavOutcome, ServiceError>, now_ms: u64) {
        match result {
            Ok(outcome) => {
                let app = outcome.app.display_name();
                let choices = if matches!(outcome.status, NavDelivery::NeedsChoice) {
                    outcome.candidates.clone()
                } else {
                    Vec::new()
                };
                if !choices.is_empty() && self.stack.current() != Screen::Search {
                    self.open(Screen::Search);
                }
                // Only a list whose rows change goes back to its top.
                let search = self.stack.current() == Screen::Search;
                if search && !(choices.is_empty() && self.nav_choices.is_empty()) {
                    self.list = List::default();
                }
                self.nav_choices = choices;
                let (level, text) = match outcome.status {
                    NavDelivery::Started => {
                        // The daemon brings the navigation app to the front itself;
                        // going back to the launcher underneath is not a screen
                        // change to report.
                        self.stack.home();
                        self.last_screen_sent = Some(Screen::Home);
                        let text = outcome.reason;
                        let text = text.unwrap_or_else(|| format!("Navigating with {app}"));
                        (ToastLevel::Info, text)
                    }
                    NavDelivery::PendingConfirm => (
                        ToastLevel::Info,
                        "Confirm the route on the car screen".to_owned(),
                    ),
                    NavDelivery::NeedsTap => (ToastLevel::Info, format!("Pick the place in {app}")),
                    NavDelivery::Saved => (ToastLevel::Info, "Saved to recents".to_owned()),
                    NavDelivery::NeedsChoice => (
                        ToastLevel::Warning,
                        "Several matches: pick one below".to_owned(),
                    ),
                    NavDelivery::Queued => {
                        (ToastLevel::Info, format!("Starts in {app} when ready"))
                    }
                    NavDelivery::Failed => (
                        ToastLevel::Error,
                        outcome
                            .reason
                            .unwrap_or_else(|| "Navigation failed".to_owned()),
                    ),
                };
                if matches!(outcome.status, NavDelivery::Started | NavDelivery::Saved) {
                    if self.stack.current() == Screen::Search && !self.search.text().is_empty() {
                        self.list = List::default();
                    }
                    self.search.clear(now_ms);
                }
                self.state.push_toast(level, text, now_ms);
            }
            Err(error) => {
                tracing::warn!(error = error.message(), "a navigation request failed");
                let error = error.context("Could not start the navigation");
                let text = crate::words::failure(&error);
                self.state.push_toast(ToastLevel::Error, text, now_ms);
            }
        }
    }

    /// Per-frame housekeeping: inputs, answers, debounce, the watches, and the
    /// screen notification to the daemon.
    pub(crate) fn pump(&mut self, now_ms: u64) {
        self.motion.set_now(now_ms);
        let mut inputs = Vec::new();
        self.transport.drain(unix_ms(), &mut inputs);
        for input in inputs {
            self.state.apply(input, now_ms);
        }
        if !self.state.connected {
            self.search.drop_pending(now_ms);
        }
        if let Some((id, items)) = self.state.take_suggestions() {
            self.search.on_answer(id, items);
        }
        if let Some((_id, result)) = self.state.take_nav_answer() {
            self.on_nav_result(result, now_ms);
        }
        let candidate = self.next_id + 1;
        if let Some(command) = self.search.due_request(now_ms, candidate) {
            self.next_id = candidate;
            self.send(command);
        }
        for (url, data) in std::mem::take(&mut self.state.pictures) {
            self.covers.answer(url, data, now_ms);
        }
        self.ask_covers(now_ms);
        self.state.prune_toasts(now_ms);
        self.state.end_wishes(now_ms);
        // An arrival whose countdown ran out is dropped without an answer.
        if self.state.arrival.is_some() && self.state.arrival_remaining_s(now_ms).is_none() {
            self.state.arrival = None;
        }
        self.watch_place_card(now_ms);
        self.watch_places();
        self.watch_turn(now_ms);
        self.watch_state(now_ms);
        self.watch_setup(now_ms);
        if self.state.ready()
            && let Some(app) = self.state.open_again.take()
        {
            self.open_app(app);
        }
        self.watch_announced(now_ms);
        self.watch_opening(now_ms);
        self.watch_wanted(now_ms);
        self.watch_guard(now_ms);
        self.watch_missed_calls();
        if self.stack.current() != Screen::Display || !self.centre_is_ours() {
            self.layout_before = None;
        }
        let over = |since: u64| now_ms >= since + crate::ui::settings::FORGET_ASKS_MS;
        let asks = matches!(
            self.stack.current(),
            Screen::Bluetooth | Screen::Pairing | Screen::Settings | Screen::Wifi
        );
        if !asks || self.forgets.as_ref().is_some_and(|(_, s)| over(*s)) {
            self.forgets = None;
        }
        self.watch_arranging(now_ms);
        self.watch_page_field();
        self.watch_wifi(now_ms);
        self.watch_dictation(now_ms);
        self.report_screen(now_ms);
    }

    /// Tells the daemon which shell screen is visible, when that changed and the
    /// shell owns the centre.
    ///
    /// The daemon uses `ScreenChanged` to track the foreground app (audio routing,
    /// motion gates), so nothing is sent while an external app is in front: the
    /// screen underneath is not what the user sees. `last_screen_sent` is forgotten
    /// then, so the screen is reported once the shell owns the centre again. Right
    /// after a `Hello` the report waits for the daemon's `Foreground` replay (or
    /// [`FOREGROUND_REPLAY_GRACE_MS`]), so a reconnect does not claim the screen
    /// before the shell knows who has it.
    fn report_screen(&mut self, now_ms: u64) {
        if !self.state.ready() {
            return;
        }
        if self.state.external_foreground() {
            self.last_screen_sent = None;
            return;
        }
        if !self.state.foreground_known
            && now_ms.saturating_sub(self.hello_at_ms) < FOREGROUND_REPLAY_GRACE_MS
        {
            return;
        }
        let screen = self.stack.current();
        if self.last_screen_sent != Some(screen) {
            self.last_screen_sent = Some(screen);
            if let Some(app) = screen.app_id() {
                self.send(ShellCommand::ScreenChanged { app });
            }
        }
    }

    /// Moves the shell to match what the daemon and the user's phone did.
    fn watch_state(&mut self, now_ms: u64) {
        // A (re)connected daemon has none of our context: tell it the visible screen
        // and repeat the entry commands of that screen. Hellos are counted, so a
        // disconnect, connect and hello that all arrive between two frames (a
        // covered window) are still seen as a new daemon.
        let hellos = self.state.hello_count;
        if hellos != self.seen_hello_count {
            self.seen_hello_count = hellos;
            if self.state.hello {
                self.hello_at_ms = now_ms;
                self.last_screen_sent = None;
                // The old daemon's foreground died with it; start from what the
                // new one replays.
                self.seen_foreground = None;
                let screen = self.stack.current();
                self.entry_commands(screen);
                self.refresh_music();
                if self.setup.is_some() {
                    // Its code went with the old daemon.
                    self.open_setup(now_ms);
                }
            }
        }

        // The daemon brought an app to the front: a shell app opens its screen, the
        // assistant opens its card, an external app is shown by the window itself.
        let foreground = self.state.foreground.clone();
        if foreground != self.seen_foreground {
            self.seen_foreground = foreground.clone();
            // What was typed was meant for the app that was in front (it can be a
            // password for a sign-in page): it must not reach the next one, and the
            // sheet must not hide the screen that shows now.
            self.type_sheet = None;
            self.sheet_field = None;
            if let Some(app) = foreground {
                if app == AppId::Assistant {
                    self.assistant_open = true;
                    self.assistant.auto = false;
                } else if app.is_shell_screen()
                    && let Some(screen) = Screen::for_app(&app)
                    && self.stack.current() != screen
                {
                    self.open(screen);
                    self.last_screen_sent = Some(screen);
                }
            }
        }

        // A call that starts or is answered shows the phone screen; one that rings has
        // the call card over any screen instead. Over an external app nothing opens: a
        // call placed by voice while navigating must not take the map away. The dock
        // shows the call there, with a button to end it.
        let status = self.state.call.status;
        if status != self.seen_call {
            let was = self.seen_call;
            self.seen_call = status;
            if matches!(was, CallStatus::Idle | CallStatus::Incoming)
                && matches!(
                    status,
                    CallStatus::Dialing
                        | CallStatus::Alerting
                        | CallStatus::Active
                        | CallStatus::Held
                )
                && self.stack.current() != Screen::Phone
                && !self.state.external_foreground()
            {
                // Nobody chose this screen: an app that somebody else opens has its
                // picture when the call is over.
                let remote = self.opening.as_ref().is_some_and(|o| o.remote);
                let waits = self.call_off_announced() || remote;
                if remote {
                    self.opening = None;
                }
                self.open(Screen::Phone);
                if waits {
                    self.announced = None;
                }
            }
        }

        // A Bluetooth passkey to confirm needs the pairing screen.
        let passkey = self.state.pairing.bluetooth_passkey.is_some();
        if passkey && !self.seen_passkey && self.stack.current() != Screen::Pairing {
            self.open(Screen::Pairing);
        }
        self.seen_passkey = passkey;

        // The assistant's card opens when a turn starts, and closes again shortly after
        // a turn the user did not open. Over an app nobody can close it by hand.
        let phase = self.state.assistant.phase;
        if phase != self.assistant.phase {
            let was = self.assistant.phase;
            self.assistant.phase = phase;
            if was == AssistantPhase::Idle && phase != AssistantPhase::Idle && !self.assistant_open
            {
                self.assistant_open = true;
                self.assistant.auto = true;
            }
            let done = matches!(phase, AssistantPhase::Idle | AssistantPhase::Error);
            self.assistant.idle_since = done.then_some(now_ms);
        }
        let done = matches!(
            self.assistant.phase,
            AssistantPhase::Idle | AssistantPhase::Error
        );
        if self.assistant_open
            && (self.assistant.auto || !self.centre_is_ours())
            && done
            && self
                .assistant
                .idle_since
                .is_some_and(|since| now_ms.saturating_sub(since) >= ASSISTANT_LINGER_MS)
        {
            self.close_assistant();
        }
    }

    /// Whether the shell paints the centre: its own screen, opaque. `false` while
    /// an external window (Waze, Maps, the YouTube window) owns it; the centre is
    /// then transparent whatever overlay is up, so the map stays visible under a
    /// call card or an arrival banner.
    ///
    /// One exception, as a second line of defence for the video gate: with the
    /// YouTube window in front and video not allowed, the shell takes the centre
    /// and covers the video with its notice, whether or not the daemon hides it.
    pub fn centre_is_ours(&self) -> bool {
        !self.state.external_foreground() || self.state.video_gate_closed()
    }

    /// Whether the window must be at full size (strip mode): the shell paints the
    /// centre, or something has to be drawn over an external app (incoming-call
    /// card, type-into-app sheet, arrival banner). The assistant has its sign in the
    /// side bar there, so the app stays visible and takes touches.
    pub fn window_needs_full(&self) -> bool {
        self.centre_is_ours()
            || self.opening.is_some()
            || ringing_call(&self.state.call).is_some()
            || self.type_sheet.is_some()
            || self.state.arrival.is_some()
            || self.asks_about_a_place()
            // A warning beside a map must be seen; other news can wait.
            || self
                .state
                .toasts
                .iter()
                .any(|t| t.level != ToastLevel::Info)
    }

    /// An external app is uncovered, or is about to be: below its opening picture the
    /// window is see-through already.
    fn uncovers(&self) -> bool {
        self.state.ready() && (!self.centre_is_ours() || self.opening.is_some())
    }

    /// Tells the compositor whether the window lets anything through. Behind an
    /// opaque one an app that moves may cost no pictures.
    fn sync_see_through(&mut self, ctx: &egui::Context) {
        let through = self.uncovers();
        if through != self.see_through {
            self.see_through = through;
            ctx.send_viewport_cmd(egui::ViewportCommand::Transparent(through));
            // It counts from the next picture on.
            ctx.request_repaint();
        }
    }

    /// The parts of the window that take touches while a card lies over an app: the
    /// side bar and the cards. `None` for the whole window.
    pub(crate) fn touch_parts(&self, l: &Layout) -> Option<Vec<egui::Rect>> {
        let over_an_app = self.config.shell.touch_beside_cards
            && self.state.ready()
            && !self.centre_is_ours()
            && self.window_needs_full();
        // These fill the screen beside the side bar.
        let whole = self.opening.is_some() || self.type_sheet.is_some() || self.setup.is_some();
        if !over_an_app || whole {
            return None;
        }
        let screen = l.screen();
        let bar = egui::Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(screen.left() + l.dock_w, screen.bottom() + l.origin.y),
        );
        // A finger that just misses a card did not mean the map.
        let near = l.px(12.0);
        let cards = self.card_rects.iter().map(|card| card.expand(near));
        Some(std::iter::once(bar).chain(cards).collect())
    }

    /// Tells the window system of [`Self::touch_parts`]. It counts from this picture on.
    fn sync_touch_area(&mut self, ctx: &egui::Context, frame: &eframe::Frame, l: &Layout) {
        let parts = self.touch_parts(l);
        let scale = ctx.input(|i| i.viewport().native_pixels_per_point);
        self.touch_area
            .set(frame, parts.as_deref(), scale.unwrap_or(1.0));
    }

    /// Hands the tap limits to egui: how far a finger may move and how long it may
    /// stay down and still click. egui's defaults (6 px, 0.8 s) suit a mouse on a
    /// desk; on a car screen they drop most taps. The distance follows the layout
    /// (`--tap-slop-px` overrides it), the time is `--tap-max-s` or 5 s.
    pub(crate) fn apply_tap_options(&mut self, ctx: &egui::Context, layout: &Layout) {
        let dist = self.tap_slop_px.unwrap_or_else(|| layout.tap_slop());
        let secs = f64::from(self.tap_max_s.unwrap_or(TAP_MAX_S));
        if self.tap_applied == Some((dist, secs)) {
            return;
        }
        self.tap_applied = Some((dist, secs));
        ctx.options_mut(|o| {
            o.input_options.max_click_dist = dist;
            o.input_options.max_click_duration = secs;
        });
        tracing::info!(
            tap_slop_px = dist,
            tap_max_s = secs,
            "touch: tap limits set"
        );
    }

    /// Strip mode: while the central area belongs to an external app and no
    /// overlay is up, the window shrinks to the dock, so the external app gets the
    /// touches; the full window comes back when the shell draws there again.
    /// Transparent mode keeps the full window and does nothing here.
    fn sync_window_mode(&mut self, ctx: &egui::Context, external: bool) {
        if self.external_mode != ExternalMode::Strip || external == self.window_external {
            return;
        }
        self.window_external = external;
        if external {
            let size = self.small_size();
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
            tracing::info!(?size, "window mode: strip (external app in front)");
        } else {
            let (w, h) = self.full_size();
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                w as f32, h as f32,
            )));
            if self.fullscreen {
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
            }
            tracing::info!("window mode: full (shell screen or overlay)");
        }
    }

    /// Whether the dock makes way for a fullscreen video. It goes at once, and a touch
    /// where it was brings it back for [`DOCK_LINGER_MS`]: the window stays,
    /// see-through, to take that touch. It is there for a call, for what lies over the
    /// video, and while the assistant works, whose sign is in it.
    fn dock_hidden(&mut self, ctx: &egui::Context, now_ms: u64) -> bool {
        let covered = self.window_needs_full()
            || self.state.in_call()
            || self.assistant_open
            || self.state.assistant.phase != AssistantPhase::Idle
            || !self.youtube_page_visible()
            || !self.state.video.fullscreen;
        if covered {
            self.dock_until = None;
            return false;
        }
        let touched = ctx.input(|i| i.pointer.any_down() || i.pointer.any_released());
        let until = match self.dock_until {
            _ if touched => now_ms + DOCK_LINGER_MS,
            Some(until) => until,
            None => now_ms,
        };
        self.dock_until = Some(until);
        now_ms >= until
    }

    /// Asks for the window size again, for ever, while the window has another one:
    /// the compositor may shrink a new window to its usable area, or change it with
    /// the output. Returns when to look again, if the size is still wrong.
    fn hold_window_size(&mut self, ctx: &egui::Context, now_ms: u64) -> Option<Duration> {
        let (w, h) = self.full_size();
        let mut wanted = egui::vec2(w as f32, h as f32);
        if self.window_external {
            wanted = self.small_size();
        }
        let actual = ctx.input(|i| i.raw.screen_rect.map(|r| r.size()))?;
        // The dock's width is not always a whole number of pixels.
        if (actual - wanted).abs().max_elem() < 1.0 {
            self.size_miss = None;
            return None;
        }
        let miss = self.size_miss.get_or_insert(SizeMiss {
            wanted,
            since_ms: now_ms,
            frames: 0,
            asked_ms: None,
        });
        if miss.wanted != wanted {
            // It was asked for a moment ago.
            *miss = SizeMiss {
                wanted,
                since_ms: now_ms,
                frames: 0,
                asked_ms: None,
            };
        }
        miss.frames = miss.frames.saturating_add(1);
        let (from, wait) = match miss.asked_ms {
            None => (miss.since_ms, SIZE_GRACE_MS),
            Some(asked) => (asked, SIZE_RETRY_MS),
        };
        let due = from + wait;
        if now_ms < due || miss.frames <= SIZE_GRACE_FRAMES {
            let left = due.saturating_sub(now_ms).max(SIZE_GRACE_MS / 4);
            return Some(Duration::from_millis(left));
        }
        if miss.asked_ms.replace(now_ms).is_none() {
            tracing::info!(
                ?actual,
                ?wanted,
                "the window has another size; asking again"
            );
        }
        ctx.send_viewport_cmd(if self.fullscreen && !self.window_external {
            egui::ViewportCommand::Fullscreen(true)
        } else {
            egui::ViewportCommand::InnerSize(wanted)
        });
        Some(Duration::from_millis(SIZE_RETRY_MS))
    }

    /// Takes an event as if the daemon had sent it, for pictures of the demo.
    pub fn show_event(&mut self, event: carlink_core::ShellEvent) {
        let now = self.now_ms();
        self.state.apply(ShellInput::Event(Box::new(event)), now);
    }

    /// Opens what no `--screen` names, for pictures of the demo. `false` when it does
    /// not know `name` either.
    pub fn show_page(&mut self, name: &str) -> bool {
        let phase = match name {
            "opening" => Some(AndroidPhase::Up),
            "opening-start" => Some(AndroidPhase::Starting),
            "opening-restart" => Some(AndroidPhase::Restarting),
            "opening-stuck" => Some(AndroidPhase::Stuck),
            _ => None,
        };
        if let Some(phase) = phase {
            self.show_opening(phase);
            return true;
        }
        if self.show_places_page(name) {
            return true;
        }
        let settings = match name {
            "apps" | "apps-asks" | "apps-route" => Some(SettingsPage::Apps),
            "driving" => Some(SettingsPage::Driving),
            "spotify" => Some(SettingsPage::Spotify),
            "vehicle" => Some(SettingsPage::Vehicle),
            "about" => Some(SettingsPage::About),
            _ => None,
        };
        match (settings, name) {
            (Some(page), _) => {
                self.open(Screen::Settings);
                self.stack.open_page(page);
                if name == "apps-route" {
                    self.state.nav.navigating = true;
                    self.state.nav.app = Some(carlink_core::NavApp::Waze);
                }
                if name == "apps-asks" {
                    let all = crate::ui::settings::ALL_APPS.to_owned();
                    self.forgets = Some((all, self.now_ms()));
                }
            }
            (None, "cover") => self.state.connected = false,
            (None, "layout-reset") => {
                self.open(Screen::Display);
                self.layout_before = Some(self.look().home);
            }
            (None, "forget-asks") => {
                self.open(Screen::Pairing);
                let first = self.state.pairing.bluetooth_devices.first();
                self.forgets = first.map(|(id, _)| (id.clone(), self.now_ms()));
            }
            (None, "videos") => {
                self.open(Screen::Video);
                let video = |n: u32| carlink_core::VideoItem {
                    id: format!("demo{n}"),
                    title: format!("Made-up video {n}"),
                    channel: Some("Demo Channel".into()),
                    duration_s: Some(60 * n),
                    url: String::new(),
                };
                self.state.video_results = (1..=12).map(video).collect();
            }
            (None, "phone-numbers") => {
                self.open(Screen::Phone);
                self.stack.phone = PhoneTab::Contacts;
                let number = |n: u32| carlink_core::PhoneNumber {
                    label: format!("phone {n}"),
                    number: format!("55501{n:05}"),
                };
                self.contact_shown = Some(carlink_core::Contact {
                    name: "Demo Person".into(),
                    numbers: (1..=24).map(number).collect(),
                    address: None,
                });
            }
            (None, "iphone") => self.open(Screen::Bluetooth),
            (None, "iphone-turned-down") => {
                self.open(Screen::Bluetooth);
                self.state.call.phone_connected = false;
                self.state.pairing.bluetooth_turned_down = true;
            }
            (None, "iphone-no-contacts") => {
                self.open(Screen::Bluetooth);
                // The newest answer counts, and nobody has this name.
                let (request_id, query) = (self.request_id(), "#".to_owned());
                let find = CallCommand::FindContacts { request_id, query };
                self.send(ShellCommand::Call(find));
                self.state.call.contacts = ContactsRead::Refused;
                self.state.call.contacts_at_unix_ms = None;
                self.state.phone_lists.favourites_read = ContactsRead::Empty;
                self.state.phone_lists.calls_read = ContactsRead::Read;
            }
            (None, "phone-contacts" | "phone-letters" | "phone-contacts-waiting") => {
                self.open(Screen::Phone);
                self.stack.phone = PhoneTab::Contacts;
                if name == "phone-contacts-waiting" {
                    // An older question, so that the answer does not count.
                    self.state.contacts.clear();
                    let request_id = Some(self.request_id());
                    self.state.expected.contacts = request_id;
                }
            }
            (None, "phone-off" | "phone-no-favourites" | "phone-no-calls" | "phone-waiting") => {
                self.open(Screen::Phone);
                let lists = &mut self.state.phone_lists;
                if name != "phone-no-calls" {
                    lists.favourites.clear();
                    lists.favourites_read = ContactsRead::Empty;
                }
                if name != "phone-no-favourites" {
                    lists.calls.clear();
                    lists.calls_read = ContactsRead::Empty;
                }
                if name == "phone-no-calls" {
                    self.stack.phone = PhoneTab::Recents;
                }
                if name == "phone-waiting" {
                    lists.favourites_read = ContactsRead::NotYet;
                    lists.calls_read = ContactsRead::NotYet;
                }
            }
            (None, "starlink-off" | "starlink-new" | "starlink-asking" | "starlink-trouble") => {
                self.open(Screen::Starlink);
                self.state.starlink = match name {
                    "starlink-off" => StarlinkStatus::without_answer(DishContact::Unreachable),
                    "starlink-new" => StarlinkStatus::without_answer(DishContact::Unreadable),
                    "starlink-asking" => StarlinkStatus::default(),
                    _ => StarlinkStatus {
                        contact: DishContact::Reached,
                        state: DishState::Obstructed,
                        obstructed: Some(true),
                        obstructed_pct: Some(12.0),
                        down_bps: Some(380_000.0),
                        latency_ms: Some(1_240.0),
                        uptime_s: Some(100 * 3600),
                        alerts: vec![
                            DishAlert::UpdateWaiting,
                            DishAlert::TooHot,
                            DishAlert::NotUpright,
                        ],
                        ..StarlinkStatus::default()
                    },
                };
            }
            (None, "bluetooth-switches") => {
                self.open(Screen::Bluetooth);
                self.open(Screen::BluetoothSwitches);
            }
            (None, "side-bar") => {
                self.open(Screen::Display);
                self.open(Screen::SideBar);
            }
            (None, "phone-keypad" | "phone-number") => {
                self.open(Screen::Phone);
                self.stack.phone = PhoneTab::Keypad;
                if name == "phone-number" {
                    self.phone_digits = "5125550199".into();
                }
            }
            (None, "phone-recents" | "phone-recents-waiting") => {
                self.open(Screen::Phone);
                self.stack.phone = PhoneTab::Recents;
                if name == "phone-recents-waiting" {
                    self.state.phone_lists.calls.clear();
                    self.state.phone_lists.calls_read = ContactsRead::NotYet;
                }
            }
            (None, "phone-add") => {
                self.open(Screen::Phone);
                self.state.call.status = CallStatus::Active;
                self.state.call.can_add = true;
                self.state.call.name = Some("Alex Demo".into());
                self.adding_call = true;
            }
            (None, "phone-alone" | "phone-contacts-alone") => {
                self.open(Screen::Phone);
                self.state.call.phone_connected = false;
                self.state.phone_lists.favourites.clear();
                self.state.contacts.clear();
                if name == "phone-contacts-alone" {
                    self.stack.phone = PhoneTab::Contacts;
                    let request_id = Some(self.request_id());
                    self.state.expected.contacts = request_id;
                }
            }
            (None, "phone-contact") => {
                self.open(Screen::Phone);
                self.stack.phone = PhoneTab::Contacts;
                let number = |label: &str, number: &str| carlink_core::PhoneNumber {
                    label: label.into(),
                    number: number.into(),
                };
                self.contact_shown = Some(carlink_core::Contact {
                    name: "Alex Demo".into(),
                    numbers: vec![
                        number("mobile", "+15125550123"),
                        number("home", "+15125550124"),
                        number("work", "+15125550125"),
                    ],
                    address: None,
                });
            }
            (None, "phone-filter") => {
                self.open(Screen::Phone);
                self.contact_filter_open = true;
            }
            (None, "music-results") => {
                self.open(Screen::NowPlaying);
                self.open_music_search();
                self.music_query = "a".into();
                let (request_id, query) = (self.request_id(), "a".into());
                let search = MusicCommand::Search { request_id, query };
                self.send(ShellCommand::Music(search));
                self.show_music_results();
            }
            _ => return self.show_wifi_page(name),
        }
        true
    }

    /// Shows the picture of an app that opens, without starting the app.
    fn show_opening(&mut self, phase: AndroidPhase) {
        let now = self.now_ms();
        self.state.android.phase = phase;
        self.state.android_since = now;
        let mut opening = Opening::new(AppId::Waze, now, self.stack.current(), &self.state);
        opening.from = now;
        self.opening = Some(opening);
    }

    /// How long until the screen needs the next redraw when nothing happens: what the
    /// daemon reports and what the user does wake the window by themselves.
    fn next_repaint(&self, now_ms: u64) -> Duration {
        let ours = self.centre_is_ours();
        let still = matches!(self.transport, Transport::Daemon { .. })
            && (!ours || self.stack.current() == Screen::Home)
            && self.home.arranging.is_none()
            && self.setup.is_none();
        // A little after the minute, so that the clock has turned.
        let mut wait = if still {
            MINUTE_MS - unix_ms() % MINUTE_MS + 20
        } else {
            IDLE_REPAINT_MS
        };
        if !self.state.foreground_known {
            // The report of our screen waits for it.
            wait = wait.min(FOREGROUND_REPLAY_GRACE_MS);
        }
        if self.repeat.held_key().is_some() {
            wait = wait.min(KEY_REPEAT_REPAINT_MS);
        }
        if let Some(left) = self.search.debounce_left(now_ms) {
            wait = wait.min(left.max(1));
        }
        let playing = self.stack.current() == Screen::NowPlaying
            && self.state.now_playing.as_ref().is_some_and(|t| t.playing);
        let animating = self.state.arrival.is_some()
            || self.mic.is_some()
            || playing
            // The running time of a call, which the side bar does not show.
            || (self.state.in_call() && !still);
        if animating {
            wait = wait.min(ANIMATION_REPAINT_MS);
        }
        // The daemon reports what the assistant says; its card goes by itself.
        if self.assistant_open
            && (self.assistant.auto || !ours)
            && let Some(since) = self.assistant.idle_since
        {
            let left = (since + ASSISTANT_LINGER_MS).saturating_sub(now_ms);
            wait = wait.min(left.max(1));
        }
        // It stands still, and goes by itself.
        if let Some(card) = &self.state.place_card {
            wait = wait.min(card.left(now_ms).max(1));
        }
        for toast in &self.state.toasts {
            let left = (toast.at_ms + TOAST_TTL_MS).saturating_sub(now_ms);
            wait = wait.min(left.max(1));
        }
        let opening = self.opening.as_ref();
        if let Some(left) = opening.and_then(|o| o.next_ms(&self.state, now_ms)) {
            wait = wait.min(left.max(1));
        }
        if let Some(left) = self.turn.wait(now_ms) {
            wait = wait.min(left);
        }
        if let Some(left) = self.state.wishes.wait(now_ms) {
            wait = wait.min(left);
        }
        if let Some((_, since)) = &self.forgets {
            let left = (since + crate::ui::settings::FORGET_ASKS_MS).saturating_sub(now_ms);
            wait = wait.min(left.max(1));
        }
        if let Some((_, since, _)) = &self.wanted {
            let left = (since + WANTED_MS).saturating_sub(now_ms);
            wait = wait.min(left.max(IDLE_REPAINT_MS));
        }
        if let Some(left) = self.dock_until.and_then(|t| t.checked_sub(now_ms)) {
            wait = wait.min(left.max(1));
        }
        let mut wait = Duration::from_millis(wait);
        if let Some(soon) = self.motion.wait() {
            wait = wait.min(soon);
        }
        if self.fade.0 != self.fade.1 && now_ms.saturating_sub(self.fade.2) < theme::FADE_MS {
            wait.min(STEP)
        } else {
            wait
        }
    }
}

/// The window size without a car display: `--size`, else `shell.dev_width` and
/// `shell.dev_height`, kept inside [`SIZE_RANGE`].
pub fn bench_size(options: &Options, config: &Config) -> (u32, u32) {
    let clamp = |edge: u32| edge.clamp(*SIZE_RANGE.start(), *SIZE_RANGE.end());
    options.size.unwrap_or((
        clamp(config.shell.dev_width),
        clamp(config.shell.dev_height),
    ))
}

/// The call that rings and waits for an answer: a waiting second call, or a single
/// incoming one. The flag is `true` for a second call.
pub(crate) fn ringing_call(call: &CallState) -> Option<(WaitingCall, bool)> {
    if let Some(waiting) = &call.waiting {
        return Some((waiting.clone(), true));
    }
    (call.status == CallStatus::Incoming).then(|| {
        (
            WaitingCall {
                number: call.number.clone(),
                name: call.name.clone(),
                incoming: true,
            },
            false,
        )
    })
}

/// Wall-clock milliseconds since the Unix epoch.
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl eframe::App for ShellApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.state.ready() && !self.centre_is_ours() && self.opening.is_none() {
            [0.0, 0.0, 0.0, 0.0]
        } else {
            let c = self.palette().background;
            [
                f32::from(c.r()) / 255.0,
                f32::from(c.g()) / 255.0,
                f32::from(c.b()) / 255.0,
                1.0,
            ]
        }
    }

    /// A touch can end without being lifted: the screen or the compositor took it
    /// away. egui then keeps the finger down for good, so it is lifted here, far
    /// from everything: nothing is tapped.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let mut down = ctx.input(|i| i.pointer.primary_down());
        let mut events = Vec::with_capacity(raw_input.events.len());
        for event in raw_input.events.drain(..) {
            match &event {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed,
                    ..
                } => down = *pressed,
                egui::Event::PointerGone if down => {
                    down = false;
                    self.home.let_go();
                    events.push(egui::Event::PointerMoved(NOWHERE));
                    events.push(egui::Event::PointerButton {
                        pos: NOWHERE,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                _ => {}
            }
            events.push(event);
        }
        raw_input.events = events;
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // The layout is in window pixels: one point is one pixel.
        ctx.set_pixels_per_point(1.0);
        let now = self.now_ms();
        self.pump(now);
        self.touched = ctx.input(|i| i.pointer.any_down());
        if self.state.ready() && self.stack.current() == Screen::NowPlaying && self.ours_drawn() {
            self.begin_music(now);
        }
        let palette = self.faded_palette(now);
        theme::apply(&ctx, &palette);
        self.covers.receive(&ctx, now);

        // Follow the car's resolution: resize the window when the display changes.
        if let Some((w, h)) = self.display_change() {
            // Shrunk to the side bar, the window keeps its width on the new display.
            let size = if self.window_external {
                self.small_size()
            } else {
                egui::vec2(w as f32, h as f32)
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        }
        if self.fullscreen_pending {
            self.fullscreen_pending = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        }

        let layout = self.window_layout(ui.max_rect().size());
        let reduced = self.look().reduce_motion;
        self.motion.begin(now, layout.px(1.0), reduced);
        self.motion.fit(layout.screen());
        let place = self.place().filter(|_| self.state.ready());
        self.motion.show(place);
        // Beside an app the side bar stands on a dark strip, by day too, and also
        // beside the picture of one that opens.
        let dock_palette = match self.opening_share() {
            _ if !self.ours_drawn() => Palette::DARK,
            share if share > 0.0 => palette.mix(&Palette::DARK, share),
            _ => palette,
        };
        self.apply_tap_options(&ctx, &layout);
        self.sync_see_through(&ctx);

        // Until the daemon has said hello, only the cover is drawn: nothing
        // underneath can be tapped.
        if !self.state.ready() {
            // The cover needs the whole window, also when the link drops while the
            // window is shrunk to the dock.
            self.sync_window_mode(&ctx, false);
            self.sync_touch_area(&ctx, frame, &layout);
            let size_wait = self.hold_window_size(&ctx, now);
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(palette.background))
                .show(ui, |ui| {
                    let slow = self.cover_is_slow(now);
                    self.draw_connecting(ui, &layout, &palette, slow);
                });
            let idle = Duration::from_millis(IDLE_REPAINT_MS);
            ctx.request_repaint_after(size_wait.map_or(idle, |wait| wait.min(idle)));
            return;
        }

        self.covered_ms = None;

        // Two separate questions: does the window need its full size (an overlay or
        // one of our screens is drawn), and is the centre ours to paint (opaque) or
        // an external app's (transparent, overlays only).
        let ours = self.centre_is_ours() || self.opening.is_some();
        let strip = !self.window_needs_full();
        self.sync_window_mode(&ctx, strip);
        let size_wait = self.hold_window_size(&ctx, now);

        // Everything sits inside the usable area (the car's safe area, or the window).
        let mut root = ui.new_child(egui::UiBuilder::new().max_rect(layout.screen()));
        let mut actions: Vec<UiAction> = Vec::new();

        let no_dock = self.dock_hidden(&ctx, now);
        if self.transport.hide_bar(no_dock) {
            ctx.request_repaint();
        }
        if !no_dock {
            egui::Panel::left("dock")
                .exact_size(layout.dock_w)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(dock_palette.dock))
                .show(&mut root, |ui| {
                    self.draw_dock(ui, &layout, &dock_palette, &mut actions);
                });
        }

        let central_frame = if ours {
            egui::Frame::NONE.fill(palette.background).inner_margin(0)
        } else {
            egui::Frame::NONE
        };
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(&mut root, |ui| {
                // Without a screen of ours an external app shows through; overlays
                // are drawn below.
                if self.state.video_gate_closed() {
                    crate::ui::media::draw_video_hidden(ui.painter(), &layout, &palette);
                } else if self.ours_drawn() {
                    self.draw_screen(ui, &layout, &palette, &mut actions, now);
                }
                self.draw_opening(ui, &layout, &mut actions, now);
            });

        self.draw_overlays(&mut root, &layout, &palette, &mut actions, now);
        self.sync_touch_area(&ctx, frame, &layout);

        for action in actions {
            self.apply(action);
        }
        // A keyboard that went away under the finger does not see it lifted.
        if !ctx.input(|i| i.pointer.any_down()) {
            self.repeat.release();
        }
        let next = self.next_repaint(now);
        ctx.request_repaint_after(size_wait.map_or(next, |wait| wait.min(next)));
    }
}

/// Builds the application in demo mode: the fake daemon reports a display of the
/// bench size, so the layout is the one a car of that size would get.
pub fn demo_app(options: &Options, config: Arc<Config>) -> ShellApp {
    let bench = bench_size(options, &config);
    let display = carlink_core::DisplayInfo::new(bench.0, bench.1, 30);
    let mut app = ShellApp::new(options, config, ShellApp::demo_transport(display));
    if let Some(screen) = options.screen {
        app.open(screen);
    }
    app
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Daemon { .. } => f.write_str("Transport::Daemon"),
            Self::Demo { .. } => f.write_str("Transport::Demo"),
        }
    }
}

impl std::fmt::Debug for ShellApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellApp")
            .field("transport", &self.transport)
            .field("screen", &self.stack.current())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::widgets::{self, KeyboardOutput};
    use carlink_core::{AssistantUiState, Destination, DestinationSource, ShellEvent};
    use eframe::App as _;

    fn options() -> Options {
        Options::parse_from(["carlink-shell", "--demo"]).expect("options")
    }

    fn demo() -> ShellApp {
        demo_app(&options(), Arc::new(Config::default()))
    }

    /// Hands an event to the state as if the daemon had sent it.
    fn inject(app: &mut ShellApp, event: ShellEvent) {
        let now = app.now_ms();
        app.state.apply(ShellInput::Event(Box::new(event)), now);
    }

    #[test]
    fn beside_a_card_over_a_map_the_touches_go_to_the_map() {
        use carlink_core::{CallState, CallStatus, ToastLevel};
        let l = Layout::new(1334, 882, 200, 12.0, None);
        let palette = Palette::DARK;
        let draw = |app: &mut ShellApp| {
            let ctx = egui::Context::default();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.draw_overlays(ui, &l, &palette, &mut Vec::new(), 0);
            });
            out.textures_delta.clear();
            app.touch_parts(&l)
        };
        let over_a_map = |on: bool| {
            let mut config = Config::default();
            config.shell.touch_beside_cards = on;
            let mut app = demo_app(&options(), Arc::new(config));
            app.pump(0);
            app.state.foreground = Some(AppId::Waze);
            app.state.toasts.clear();
            app
        };
        let ring = |app: &mut ShellApp| {
            app.state.call = CallState {
                status: CallStatus::Incoming,
                ..CallState::default()
            };
        };
        let mut app = over_a_map(true);
        assert_eq!(draw(&mut app), None, "the window is the side bar");
        ring(&mut app);
        let parts = draw(&mut app).expect("the bar and the card");
        let card = app.call_card(&l).expect("a card").rect;
        let ours = |at: egui::Pos2| parts.iter().any(|part| part.contains(at));
        assert_eq!(parts.len(), 2);
        assert!(ours(card.center()) && ours(egui::pos2(5.0, 5.0)) && ours(egui::pos2(5.0, 880.0)));
        assert!(!ours(egui::pos2(1_300.0, 860.0)) && !ours(egui::pos2(card.right() + 40.0, 440.0)));
        // A warning is a part of its own.
        app.state.call = CallState::default();
        app.state.push_toast(ToastLevel::Warning, "x".into(), 0);
        assert_eq!(draw(&mut app).map(|parts| parts.len()), Some(2));
        // What fills the screen takes everything, and so do our own screens.
        app.type_sheet = Some(String::new());
        assert_eq!(app.touch_parts(&l), None);
        app.type_sheet = None;
        app.state.foreground = Some(AppId::Home);
        assert_eq!(draw(&mut app), None);
        // It is off until it was tried in the car.
        assert!(!Config::default().shell.touch_beside_cards);
        let mut app = over_a_map(false);
        ring(&mut app);
        assert_eq!(draw(&mut app), None);
    }

    fn launch(app: &mut ShellApp, target: AppId) {
        app.apply(UiAction::Send(ShellCommand::Launch { app: target }));
        app.pump(0);
        app.pump(OPENING_HOLD_MS);
    }

    #[test]
    fn home_leaves_an_external_app() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        assert!(app.state.external_foreground());
        assert!(!app.centre_is_ours(), "Waze shows through the centre");
        assert!(!app.window_needs_full(), "strip mode: only the dock");

        app.apply(UiAction::Home);
        app.pump(0);
        assert!(app.sent.contains(&ShellCommand::GoHome));
        assert!(app.centre_is_ours());
        assert!(app.window_needs_full());
        assert_eq!(app.stack.current(), Screen::Home);
    }

    #[test]
    fn opening_a_shell_screen_over_an_external_app_goes_home_first() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        app.apply(UiAction::Open(Screen::Phone));
        app.pump(0);
        assert!(app.sent.contains(&ShellCommand::GoHome));
        assert_eq!(app.stack.current(), Screen::Phone);
        assert!(app.centre_is_ours());
    }

    #[test]
    fn back_over_an_external_app_goes_home() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Settings);
        launch(&mut app, AppId::Waze);
        app.apply(UiAction::Back);
        app.pump(0);
        assert!(app.sent.contains(&ShellCommand::GoHome));
        assert!(app.centre_is_ours());
    }

    #[test]
    fn back_over_youtube_goes_back_on_the_site() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::YouTube);
        assert_eq!(app.dock_slot(), Some(crate::ui::dock::Slot::Back));
        app.apply(UiAction::Back);
        assert!(app.sent.contains(&ShellCommand::Video(VideoCommand::Back)));
        assert!(
            !app.sent.contains(&ShellCommand::GoHome),
            "the daemon decides when to go home"
        );
        // The page is covered by the motion gate: Back leaves it.
        launch(&mut app, AppId::YouTube);
        app.state.gates.video_allowed = false;
        app.apply(UiAction::Back);
        assert!(app.sent.contains(&ShellCommand::GoHome));
    }

    #[test]
    fn back_from_an_app_shows_the_screen_it_was_opened_from() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Settings);
        app.pump(0);
        // The sign-in page is an external window like Waze: the shell keeps the dock.
        inject(
            &mut app,
            ShellEvent::Foreground {
                app: AppId::Browser,
            },
        );
        app.pump(0);
        app.pump(OPENING_HOLD_MS);
        assert!(app.state.external_foreground());
        assert!(!app.centre_is_ours() && !app.window_needs_full());
        app.apply(UiAction::Back);
        app.pump(0);
        assert!(app.sent.contains(&ShellCommand::GoHome));
        assert!(app.centre_is_ours());
        assert_eq!(app.stack.current(), Screen::Settings);
        // The next Back leaves Settings.
        app.apply(UiAction::Back);
        assert_eq!(app.stack.current(), Screen::Home);
    }

    #[test]
    fn opening_settings_asks_for_the_spotify_status() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Settings);
        assert!(app.sent.contains(&ShellCommand::GetSettings));
        assert!(
            app.sent
                .contains(&ShellCommand::Spotify(SpotifyCommand::GetStatus))
        );
    }

    #[test]
    fn a_car_display_outside_the_size_range_is_refused() {
        let mut app = demo();
        app.pump(0);
        assert_eq!(app.display_change(), Some(app.bench));
        let good = app.layout(1280, 720);
        for (w, h) in [(0, 0), (100_000, 100_000), (1920, 0), (4097, 720)] {
            let mut display = DisplayInfo::new(w, h, 30);
            display.width_mm = 25;
            inject(&mut app, ShellEvent::Display { display });
            assert_eq!(app.full_size(), app.bench, "{w}x{h}");
            assert_eq!(app.display_change(), Some(app.bench), "{w}x{h}");
            assert_eq!(app.display_change(), None, "reported once");
            assert_eq!(app.layout(1280, 720), good, "nor its millimetres");
        }
        let display = DisplayInfo::new(1920, 720, 30);
        inject(&mut app, ShellEvent::Display { display });
        assert_eq!(app.display_change(), Some((1920, 720)));
    }

    /// The sizes the window is asked to take in one frame at `now_ms`.
    fn size_requests(app: &mut ShellApp, size: (f32, f32), now_ms: u64) -> Vec<egui::Vec2> {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(size.0, size.1),
            )),
            ..egui::RawInput::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            app.hold_window_size(ui.ctx(), now_ms);
        });
        out.textures_delta.clear();
        out.viewport_output
            .values()
            .flat_map(|v| &v.commands)
            .filter_map(|c| match c {
                egui::ViewportCommand::InnerSize(size) => Some(*size),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_window_of_the_wrong_size_is_asked_for_the_right_one_until_it_has_it() {
        let mut app = demo();
        let full = egui::vec2(1280.0, 720.0);
        let mut asked = Vec::new();
        // 60 frames a second for ten seconds, in a window without the dock's margin.
        for now in (0..10_000).step_by(16) {
            for size in size_requests(&mut app, (1164.0, 720.0), now) {
                assert_eq!(size, full);
                asked.push(now);
            }
        }
        assert!(asked[0] >= SIZE_GRACE_MS && asked[0] < 200, "{asked:?}");
        assert_eq!(asked.len(), 10, "once a second: {asked:?}");
        // Right again: silence, and a new grace the next time.
        assert!(size_requests(&mut app, (1280.0, 720.0), 10_000).is_empty());
        assert_eq!(app.size_miss, None);
        assert!(size_requests(&mut app, (1000.0, 600.0), 20_000).is_empty());

        // The car reports the size that is wanted already.
        app.pump(0);
        app.display_change();
        let display = DisplayInfo::new(1280, 720, 30);
        inject(&mut app, ShellEvent::Display { display });
        assert_eq!(app.display_change(), None);
        let again = (20_016..20_300)
            .step_by(16)
            .flat_map(|now| size_requests(&mut app, (1164.0, 720.0), now))
            .count();
        assert_eq!(again, 1);

        // Strip mode: the dock's width, whatever its fraction is rounded to.
        app.window_external = true;
        let dock = app.layout(1280, 720).dock_w;
        for width in [dock.floor(), dock.ceil()] {
            size_requests(&mut app, (width, 720.0), 30_000);
            assert_eq!(app.size_miss, None);
        }
        let strip = (30_000..30_300)
            .step_by(16)
            .flat_map(|now| size_requests(&mut app, (1280.0, 720.0), now))
            .collect::<Vec<_>>();
        assert_eq!(strip, [egui::vec2(dock, 720.0)]);
    }

    #[test]
    fn a_wrong_size_does_not_make_a_repaint_storm() {
        for ready in [true, false] {
            let mut app = demo();
            app.pump(0);
            if !ready {
                app.state.hello = false;
            }
            let ctx = egui::Context::default();
            let mut frame = eframe::Frame::_new_kittest();
            let mut asked = 0;
            let mut last_wait = Duration::ZERO;
            for i in 0..12 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1164.0, 720.0),
                    )),
                    time: Some(f64::from(i) * 0.02),
                    ..egui::RawInput::default()
                };
                let mut out = ctx.run_ui(input, |ui| app.ui(ui, &mut frame));
                out.textures_delta.clear();
                for v in out.viewport_output.values() {
                    let resize = |c: &&egui::ViewportCommand| {
                        matches!(c, egui::ViewportCommand::InnerSize(_))
                    };
                    // The first frame applies the display's size.
                    asked += if i == 0 {
                        0
                    } else {
                        v.commands.iter().filter(resize).count()
                    };
                    last_wait = v.repaint_delay;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(asked, 1, "ready: {ready}");
            if !ready {
                assert!(last_wait > Duration::from_millis(500), "{last_wait:?}");
            }
        }
    }

    #[test]
    fn a_new_daemon_without_a_car_brings_its_own_size() {
        let mut app = demo();
        let mut wide = DisplayInfo::new(1920, 882, 30);
        wide.other_area = Some(0);
        inject(&mut app, ShellEvent::Display { display: wide });
        assert_eq!(app.display_change(), Some((1920, 882)));
        app.state.apply(ShellInput::Disconnected("eof".into()), 1);
        app.state.apply(ShellInput::Connected, 2);
        let display = DisplayInfo::new(1334, 882, 30);
        inject(&mut app, ShellEvent::Display { display });
        assert_eq!(app.display_change(), Some((1334, 882)));
        assert_eq!(app.full_size(), (1334, 882));
        // The car of that size changes nothing.
        inject(&mut app, ShellEvent::Display { display });
        assert_eq!(app.display_change(), None);
    }

    #[test]
    fn the_bench_size_comes_from_the_flag_then_the_config() {
        let mut config = Config::default();
        config.shell.dev_width = 1000;
        config.shell.dev_height = 0;
        assert_eq!(bench_size(&options(), &config), (1000, 320));
        let flagged = Options::parse_from(["carlink-shell", "--size", "800x480"]).expect("options");
        assert_eq!(bench_size(&flagged, &config), (800, 480));
    }

    #[test]
    fn a_waiting_call_rings_over_an_external_app() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        for (waiting, needs_full) in [(None, false), (Some("2"), true), (None, false)] {
            inject(&mut app, call_event(CallStatus::Active, "1", waiting));
            app.pump(0);
            assert_eq!(app.window_needs_full(), needs_full, "room for the card");
            assert!(!app.centre_is_ours());
        }
    }

    fn party(number: &str) -> WaitingCall {
        WaitingCall {
            number: Some(number.into()),
            ..WaitingCall::default()
        }
    }

    /// A connected or ringing call with an optional waiting one, by number.
    fn call_event(status: CallStatus, number: &str, waiting: Option<&str>) -> ShellEvent {
        ShellEvent::Call(CallState {
            status,
            number: Some(number.into()),
            waiting: waiting.map(party),
            ..CallState::default()
        })
    }

    #[test]
    fn a_call_that_is_answered_opens_the_phone_screen() {
        let mut app = demo();
        app.pump(0);
        inject(&mut app, call_event(CallStatus::Incoming, "1", None));
        app.pump(0);
        assert_ne!(app.stack.current(), Screen::Phone, "the card is enough");
        inject(&mut app, call_event(CallStatus::Active, "1", None));
        app.pump(0);
        assert_eq!(app.stack.current(), Screen::Phone);
        // Held and resumed does not bring it back.
        app.apply(UiAction::Home);
        for status in [CallStatus::Held, CallStatus::Active] {
            inject(&mut app, call_event(status, "1", None));
            app.pump(0);
        }
        assert_ne!(app.stack.current(), Screen::Phone);
    }

    #[test]
    fn the_type_sheet_closes_when_its_app_leaves_the_front() {
        for next in [AppId::Home, AppId::Waze] {
            let mut app = demo();
            app.pump(0);
            app.open(Screen::Settings);
            let browser = AppId::Browser;
            inject(&mut app, ShellEvent::Foreground { app: browser });
            app.pump(0);
            app.apply(UiAction::TypeSheet(true));
            app.type_sheet = Some("half a password".into());
            app.pump(0);
            assert!(app.type_sheet.is_some(), "stays while the page is in front");
            inject(&mut app, ShellEvent::Foreground { app: next.clone() });
            app.pump(0);
            assert_eq!(app.type_sheet, None, "{next:?} is in front now");
        }
    }

    /// Car-derived sizes and safe areas must never panic the drawing code.
    #[test]
    fn every_screen_draws_at_extreme_sizes() {
        use carlink_core::media::Rect as StreamRect;
        let safe = |x, y, width, height| StreamRect {
            x,
            y,
            width,
            height,
        };
        let cases = [
            (320, 320, 20, StreamRect::default()),
            (4096, 320, 0, StreamRect::default()),
            (800, 480, 40, StreamRect::default()),
            (800, 480, 0, safe(799, 479, 1, 1)),
            (1920, 720, 288, safe(100, 100, 60, 60)),
            (1920, 720, 288, safe(100, 100, 200, 200)),
        ];
        for (w, h, mm, safe_area) in cases {
            for screen in [
                Screen::Home,
                Screen::Search,
                Screen::Fuel,
                Screen::NowPlaying,
                Screen::Video,
                Screen::Phone,
                Screen::Settings,
                Screen::Bluetooth,
                Screen::BluetoothSwitches,
                Screen::Pairing,
                Screen::Wifi,
                Screen::Starlink,
            ] {
                for busy in [false, true] {
                    let mut app = demo();
                    app.open(screen);
                    let mut display = DisplayInfo::new(w, h, 30);
                    display.width_mm = mm;
                    display.safe_area = safe_area;
                    inject(&mut app, ShellEvent::Display { display });
                    if busy {
                        app.open_music_search();
                        app.assistant_open = true;
                        app.call_keypad = true;
                        app.state.video.open = true;
                        inject(&mut app, call_event(CallStatus::Active, "1", Some("2")));
                        app.state.call.held = Some(party("3"));
                        app.state.push_toast(ToastLevel::Error, "x".into(), 0);
                    }
                    let layout = app.layout(w, h);
                    let palette = app.palette();
                    let centre = layout.screen().center();
                    let _ = crate::ui::testing::tap(&layout, centre, |ui, a| {
                        app.draw_dock(ui, &layout, &palette, a);
                        app.draw_screen(ui, &layout, &palette, a, 0);
                        app.draw_overlays(ui, &layout, &palette, a, 0);
                        app.draw_connecting(ui, &layout, &palette, false);
                    });
                }
            }
        }
    }

    #[test]
    fn go_on_an_arrival_navigates_and_clears_the_banner() {
        let mut app = demo();
        app.pump(0);
        let destination = Destination::from_query("coffee", DestinationSource::Shortcut);
        let id = destination.id;
        inject(
            &mut app,
            ShellEvent::Arrival {
                destination,
                timeout_s: 20,
            },
        );
        app.pump(0);
        assert!(app.state.arrival.is_some());

        app.apply(UiAction::ResolveArrival { accept: true });
        app.pump(0);
        assert!(app.sent.iter().any(|c| matches!(
            c,
            ShellCommand::ResolveArrival { id: sent, accept: true } if *sent == id
        )));
        assert!(app.state.nav.navigating, "the demo daemon starts guidance");
        assert!(app.state.arrival.is_none());
    }

    #[test]
    fn an_app_opens_again_as_if_it_was_tapped() {
        let mut app = demo();
        app.pump(0);
        inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
        app.pump(1_000);
        app.sent.clear();
        inject(&mut app, ShellEvent::Foreground { app: AppId::Home });
        inject(&mut app, ShellEvent::OpenAgain { app: AppId::Waze });
        // The demo daemon opens it at the next step.
        app.pump(2_000);
        let launch = ShellCommand::Launch { app: AppId::Waze };
        let launches = |app: &ShellApp| app.sent.iter().filter(|c| **c == launch).count();
        assert!(app.opening.as_ref().is_some_and(|o| o.app == AppId::Waze));
        assert_eq!(launches(&app), 1);
        app.pump(3_000);
        assert_eq!(launches(&app), 1);
    }

    #[test]
    fn the_route_of_the_last_drive_waits_for_a_tap() {
        let mut app = demo();
        app.pump(0);
        let destination = Destination::from_query("Camp", DestinationSource::Shortcut);
        inject(
            &mut app,
            ShellEvent::ContinueRoute {
                destination,
                timeout_s: 60,
            },
        );
        app.pump(0);
        assert!(app.state.arrival.as_ref().is_some_and(|a| a.again));
        let running = app.state.nav.navigating;
        app.apply(UiAction::ResolveArrival { accept: false });
        app.pump(0);
        assert!(app.state.arrival.is_none());
        assert_eq!(app.state.nav.navigating, running);
    }

    #[test]
    fn an_arrival_times_out_without_an_answer() {
        let mut app = demo();
        app.pump(0);
        let destination = Destination::from_query("coffee", DestinationSource::Shortcut);
        inject(
            &mut app,
            ShellEvent::Arrival {
                destination,
                timeout_s: 5,
            },
        );
        app.pump(0);
        let before = app.sent.len();
        app.pump(6_000);
        assert!(app.state.arrival.is_none());
        assert_eq!(app.sent.len(), before, "nothing is sent on expiry");
    }

    #[test]
    fn the_assistant_opens_on_a_listening_turn_without_a_tap() {
        let mut app = demo();
        app.pump(0);
        assert!(!app.assistant_open);
        inject(
            &mut app,
            ShellEvent::Assistant(AssistantUiState {
                phase: AssistantPhase::Listening,
                ..AssistantUiState::default()
            }),
        );
        app.pump(0);
        assert!(app.assistant_open);

        // The turn ends: the panel closes after the linger.
        inject(&mut app, ShellEvent::Assistant(AssistantUiState::default()));
        app.pump(1_000);
        assert!(app.assistant_open);
        app.pump(1_000 + ASSISTANT_LINGER_MS);
        assert!(!app.assistant_open);
    }

    #[test]
    fn the_demo_daemon_opens_the_assistant_when_a_turn_starts() {
        let mut app = demo();
        app.pump(0);
        app.send(ShellCommand::Assistant { start: true });
        app.pump(0);
        assert!(app.assistant_open);
    }

    #[test]
    fn a_user_opened_assistant_stays_open() {
        let mut app = demo();
        app.pump(0);
        app.apply(UiAction::Assistant(true));
        inject(
            &mut app,
            ShellEvent::Assistant(AssistantUiState {
                phase: AssistantPhase::Idle,
                ..AssistantUiState::default()
            }),
        );
        app.pump(0);
        app.pump(60_000);
        assert!(app.assistant_open);
    }

    #[test]
    fn an_incoming_call_is_shown_over_an_external_app() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        inject(
            &mut app,
            ShellEvent::Call(CallState {
                status: CallStatus::Incoming,
                ..CallState::default()
            }),
        );
        app.pump(0);
        assert!(app.state.external_foreground());
        assert!(
            app.window_needs_full(),
            "the window grows so the call card can be drawn"
        );
        assert!(
            !app.centre_is_ours(),
            "the centre stays transparent: the card sits over the map, not instead of it"
        );
        assert_eq!(app.clear_color(&egui::Visuals::dark())[3], 0.0);
        assert!(
            !app.sent.contains(&ShellCommand::GoHome),
            "a ringing call does not send the navigation app away"
        );
        // Once the call is no longer ringing the window shrinks back to the dock.
        inject(&mut app, ShellEvent::Call(CallState::default()));
        app.pump(0);
        assert!(!app.window_needs_full());
        assert!(!app.centre_is_ours());
    }

    #[test]
    fn overlays_grow_the_window_but_keep_the_map_visible() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        assert!(!app.window_needs_full());

        // A steering-wheel voice turn, or a tap on the clock: only the sign in the
        // side bar. The map stays as it is and takes touches.
        for tapped in [false, true] {
            if tapped {
                app.apply(UiAction::Assistant(true));
            }
            inject(
                &mut app,
                ShellEvent::Assistant(AssistantUiState {
                    phase: AssistantPhase::Listening,
                    ..AssistantUiState::default()
                }),
            );
            app.pump(0);
            assert!(app.assistant_open);
            assert!(!app.window_needs_full() && !app.centre_is_ours());
            inject(&mut app, ShellEvent::Assistant(AssistantUiState::default()));
            app.pump(10);
            app.pump(10 + ASSISTANT_LINGER_MS);
            assert!(!app.assistant_open, "tapped: {tapped}");
        }

        // A destination sent from the phone.
        inject(
            &mut app,
            ShellEvent::Arrival {
                destination: Destination::from_query("coffee", DestinationSource::Shortcut),
                timeout_s: 20,
            },
        );
        app.pump(10 + ASSISTANT_LINGER_MS);
        assert!(app.window_needs_full() && !app.centre_is_ours());
        app.apply(UiAction::ResolveArrival { accept: false });
        assert!(!app.window_needs_full());

        // News waits for the launcher, a warning does not.
        app.state.push_toast(ToastLevel::Info, "Saved".into(), 0);
        assert!(!app.window_needs_full());
        app.state
            .push_toast(ToastLevel::Warning, "Low range".into(), 0);
        assert!(app.window_needs_full() && !app.centre_is_ours());
        app.state.toasts.clear();

        // The type-into-app sheet.
        app.apply(UiAction::TypeSheet(true));
        assert!(app.window_needs_full() && !app.centre_is_ours());
        app.apply(UiAction::TypeSheet(false));
        assert!(!app.window_needs_full());
        assert!(
            !app.sent.contains(&ShellCommand::GoHome),
            "no overlay sends the navigation app away"
        );
        assert!(app.state.external_foreground());
    }

    #[test]
    fn another_screen_calls_off_an_app_that_is_still_starting() {
        let mut app = demo();
        app.opening = Some(Opening::new(AppId::Waze, 0, Screen::Home, &app.state));
        app.open(Screen::Phone);
        assert!(app.opening.is_none() && app.sent.contains(&ShellCommand::GoHome));
    }

    #[test]
    fn an_app_opened_from_the_player_keeps_its_dark_colours_until_it_is_there() {
        for tapped in [true, false] {
            let mut app = demo();
            app.pump(0);
            let look = app.state.settings.as_mut().expect("settings");
            look.look.theme = carlink_core::config::ThemeMode::Light;
            app.open(Screen::NowPlaying);
            app.pump(0);
            assert!(app.player_shown());
            assert_eq!(app.faded_palette(0), Palette::DARK);
            if tapped {
                app.apply(UiAction::OpenApp(AppId::Waze));
                assert_eq!(app.palette(), Palette::DARK);
            }
            inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
            app.pump(1_000);
            assert!(app.opening.is_some());
            assert_eq!(app.palette(), Palette::DARK, "{tapped}");
            app.pump(1_000 + OPENING_HOLD_MS);
            assert!(app.opening.is_none());
            assert_eq!(app.palette(), Palette::LIGHT);
        }
    }

    #[test]
    fn an_app_that_comes_to_the_front_has_its_picture_until_its_window_is_there() {
        for tapped in [true, false] {
            let mut app = demo();
            app.pump(0);
            if tapped {
                let app_id = AppId::Waze;
                app.apply(UiAction::OpenApp(app_id));
                assert!(app.opening.as_ref().is_some_and(|o| o.there.is_none()));
            } else {
                // By voice.
                inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
            }
            app.pump(1_000);
            assert_eq!(app.opening.as_ref().map(|o| &o.app), Some(&AppId::Waze));
            assert!(app.window_needs_full(), "no strip yet");
            assert_eq!(app.clear_color(&egui::Visuals::dark())[3], 1.0);
            assert!(app.next_repaint(1_100) <= Duration::from_millis(150));
            app.pump(1_000 + OPENING_HOLD_MS - 1);
            assert!(app.opening.is_some());
            app.pump(1_000 + OPENING_HOLD_MS);
            assert!(app.opening.is_none() && !app.window_needs_full());
            assert_eq!(app.clear_color(&egui::Visuals::dark())[3], 0.0);
            // From one app to the next the window stays as it is.
            let next = AppId::GoogleMaps;
            inject(&mut app, ShellEvent::Foreground { app: next });
            app.pump(2_000);
            assert!(app.opening.is_none() && !app.window_needs_full());
        }
    }

    fn android(app: &mut ShellApp, opening: Option<AppId>, drawing: Option<AppId>) {
        let status = carlink_core::AndroidStatus {
            phase: AndroidPhase::Up,
            opening,
            drawing,
            fitting: None,
        };
        inject(app, ShellEvent::Android(status));
    }

    #[test]
    fn an_app_that_somebody_else_opens_has_its_picture_too() {
        let mut app = demo();
        app.pump(0);
        app.sent.clear();
        android(&mut app, Some(AppId::Waze), None);
        app.pump(1_000);
        assert!(app.opening.as_ref().is_some_and(|o| o.app == AppId::Waze));
        let launch = ShellCommand::Launch { app: AppId::Waze };
        assert!(!app.sent.contains(&launch), "it is on its way already");
        app.pump(2_000);
        assert_eq!(app.opening_share_at(2_000), 1.0);
        // It is over in the daemon a moment before the app is in front.
        android(&mut app, None, Some(AppId::Waze));
        app.pump(2_100);
        assert!(app.opening.is_some());
        inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
        app.pump(2_200);
        // The app has not drawn yet.
        app.pump(3_000);
        assert!(app.opening.is_some() && app.window_needs_full());
        android(&mut app, None, None);
        app.pump(3_010);
        assert!(app.opening.is_none() && !app.window_needs_full());
    }

    #[test]
    fn a_map_that_gets_another_sharpness_is_covered_meanwhile() {
        let fits = |app: &mut ShellApp, fitting| {
            let status = carlink_core::AndroidStatus {
                phase: AndroidPhase::Up,
                fitting,
                ..carlink_core::AndroidStatus::default()
            };
            inject(app, ShellEvent::Android(status));
        };
        let mut app = demo();
        app.pump(0);
        // Not when another screen is in front, or another app.
        fits(&mut app, Some(AppId::Waze));
        app.pump(500);
        assert!(app.opening.is_none());
        fits(&mut app, None);
        inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
        for now in [1_000, 2_000, 5_000] {
            app.pump(now);
        }
        fits(&mut app, Some(AppId::GoogleMaps));
        app.pump(5_500);
        assert!(app.opening.is_none());
        fits(&mut app, Some(AppId::Waze));
        app.pump(6_000);
        assert!(app.opening.is_some() && app.window_needs_full());
        app.pump(7_500);
        assert_eq!(app.opening_share_at(7_500), 1.0);
        fits(&mut app, None);
        app.pump(8_000);
        app.pump(8_010);
        assert!(app.opening.is_none() && !app.window_needs_full());
        // Word that it is over got lost: it does not stay, and does not come back.
        fits(&mut app, Some(AppId::Waze));
        app.pump(9_000);
        assert!(app.opening.is_some());
        app.pump(40_000);
        app.pump(41_000);
        assert!(app.opening.is_none());
    }

    #[test]
    fn home_and_a_call_come_before_an_app_that_somebody_else_opens() {
        let mut app = demo();
        app.pump(0);
        android(&mut app, Some(AppId::Waze), None);
        app.pump(1_000);
        app.apply(UiAction::Home);
        assert!(app.sent.contains(&ShellCommand::GoHome));
        app.pump(2_000);
        assert!(app.opening.is_none(), "it does not come back");
        android(&mut app, None, None);
        app.open(Screen::Phone);
        app.pump(3_000);
        app.state.call.status = CallStatus::Active;
        let starts = carlink_core::AndroidStatus {
            phase: AndroidPhase::Starting,
            opening: Some(AppId::Waze),
            drawing: None,
            fitting: None,
        };
        let notes = |app: &ShellApp| {
            let toasts = app.state.toasts.iter();
            toasts.filter(|t| t.text.contains("getting ready")).count()
        };
        inject(&mut app, ShellEvent::Android(starts));
        app.pump(4_000);
        app.pump(4_100);
        assert!(app.opening.is_none(), "the call stays");
        assert_eq!(notes(&app), 1, "a note says it once");
        // The app still opens when the call is over.
        app.state.call.status = CallStatus::Idle;
        app.pump(5_000);
        assert!(app.opening.as_ref().is_some_and(|o| o.remote));
    }

    #[test]
    fn a_call_that_begins_only_hides_an_app_that_somebody_else_opens() {
        let mut app = demo();
        app.pump(0);
        android(&mut app, Some(AppId::Waze), None);
        app.pump(1_000);
        assert!(app.opening.is_some());
        app.sent.clear();
        inject(&mut app, call_event(CallStatus::Active, "1", None));
        app.pump(2_000);
        assert_eq!(app.stack.current(), Screen::Phone);
        assert!(app.opening.is_none() && !app.sent.contains(&ShellCommand::GoHome));
        inject(&mut app, call_event(CallStatus::Idle, "1", None));
        app.pump(3_000);
        assert!(app.opening.is_some());
    }

    #[test]
    fn an_app_that_opens_behind_another_one_has_its_picture_when_that_goes() {
        let mut app = demo();
        app.pump(0);
        for home in [false, true] {
            inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
            app.pump(1_000);
            app.pump(2_000);
            android(&mut app, Some(AppId::Spotify), None);
            app.pump(3_000);
            assert!(app.opening.is_none(), "Waze stays");
            if home {
                app.apply(UiAction::Home);
                assert!(app.sent.contains(&ShellCommand::GoHome));
            }
            // Android is lost, or Home was tapped.
            inject(&mut app, ShellEvent::Foreground { app: AppId::Home });
            app.pump(4_000);
            app.pump(5_000);
            let shown = app.opening.as_ref().map(|o| &o.app);
            assert_eq!(shown, (!home).then_some(&AppId::Spotify));
            android(&mut app, None, None);
            app.pump(6_000);
            app.pump(9_000);
            assert!(app.opening.is_none());
        }
    }

    #[test]
    fn the_opening_picture_ends_every_time_an_app_is_opened() {
        let mut app = demo();
        app.pump(0);
        for round in 1..=3 {
            let now = round * 10_000;
            app.apply(UiAction::OpenApp(AppId::Waze));
            app.pump(now);
            assert!(app.opening.is_some(), "{round}");
            app.pump(now + OPENING_HOLD_MS);
            assert!(app.opening.is_none(), "{round}: Waze shows");
            app.apply(UiAction::Home);
            app.pump(now + 5_000);
        }
    }

    #[test]
    fn home_and_back_leave_the_size_of_the_apps_alone() {
        let mut app = demo();
        app.pump(0);
        for leave in [UiAction::Home, UiAction::Back] {
            launch(&mut app, AppId::Waze);
            app.apply(leave);
            app.pump(0);
        }
        assert!(app.sent.contains(&ShellCommand::GoHome));
        let zoomed = |c: &ShellCommand| matches!(c, ShellCommand::Zoom { .. });
        assert!(!app.sent.iter().any(zoomed));
    }

    #[test]
    fn the_arrows_ask_once_until_the_picture_has_its_new_size() {
        let mut app = demo();
        app.pump(0);
        app.display_change();
        let asked = |app: &ShellApp| {
            let switch = |c: &&ShellCommand| **c == ShellCommand::SwitchScreenSize;
            app.sent.iter().filter(switch).count()
        };
        app.apply(UiAction::SwitchSize);
        app.apply(UiAction::SwitchSize);
        assert_eq!(asked(&app), 1);
        // The same size with another part to switch to is not the answer.
        let mut display = DisplayInfo::new(1280, 720, 30);
        display.other_area = Some(1);
        inject(&mut app, ShellEvent::Display { display });
        assert_eq!(app.display_change(), None);
        app.apply(UiAction::SwitchSize);
        assert_eq!(asked(&app), 1);
        let display = DisplayInfo::new(1920, 720, 30);
        inject(&mut app, ShellEvent::Display { display });
        assert_eq!(app.display_change(), Some((1920, 720)));
        app.apply(UiAction::SwitchSize);
        assert_eq!(asked(&app), 2);
        // Without an answer they work again after a while.
        app.switching_until = 0;
        app.apply(UiAction::SwitchSize);
        assert_eq!(asked(&app), 3);
    }

    #[test]
    fn the_window_takes_the_new_size_of_the_picture() {
        let mut app = demo();
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut sizes = |app: &mut ShellApp| -> Vec<egui::Vec2> {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.ui(ui, &mut frame));
            out.textures_delta.clear();
            let commands = out.viewport_output.values().flat_map(|v| &v.commands);
            let size = |c: &egui::ViewportCommand| match c {
                egui::ViewportCommand::InnerSize(size) => Some(*size),
                _ => None,
            };
            commands.filter_map(size).collect()
        };
        sizes(&mut app);
        let display = DisplayInfo::new(1334, 882, 30);
        inject(&mut app, ShellEvent::Display { display });
        assert_eq!(sizes(&mut app), [egui::vec2(1334.0, 882.0)]);
        // Beside an app only the side bar gets the new height.
        app.window_external = true;
        app.state.foreground = Some(AppId::Waze);
        app.seen_uncovered = true;
        let display = DisplayInfo::new(1920, 882, 30);
        inject(&mut app, ShellEvent::Display { display });
        assert_eq!(sizes(&mut app), [egui::vec2(148.0, 882.0)]);
    }

    #[test]
    fn the_side_bar_never_moves_by_itself_and_knows_the_app_in_front() {
        let mut app = demo();
        app.pump(0);
        let bar = |app: &ShellApp| app.places(&app.look().home);
        let four = [AppId::Waze, AppId::Spotify, AppId::Phone, AppId::Assistant].map(Some);
        assert_eq!((bar(&app), app.front_app()), (four.clone(), None));
        for front in [
            AppId::Waze,
            AppId::YouTube,
            AppId::Android("com.spotify.music".into()),
            AppId::GoogleMaps,
        ] {
            launch(&mut app, front.clone());
            assert_eq!(app.front_app(), Some(front));
            assert_eq!(bar(&app), four);
        }
        // A call beside the map moves nothing either.
        inject(&mut app, call_event(CallStatus::Dialing, "1", None));
        app.pump(0);
        assert!(!app.centre_is_ours());
        assert_eq!(bar(&app), four);
        app.apply(UiAction::Home);
        app.pump(0);
        assert_eq!((bar(&app), app.front_app()), (four.clone(), None));
        for (screen, front) in [
            (Screen::NowPlaying, AppId::Spotify),
            (Screen::Fuel, AppId::Search),
            (Screen::Pairing, AppId::Settings),
            (Screen::Wifi, AppId::Settings),
            (Screen::Starlink, AppId::Starlink),
        ] {
            app.open(screen);
            app.pump(0);
            assert_eq!((bar(&app), app.front_app()), (four.clone(), Some(front)));
        }
    }

    #[test]
    fn missed_calls_show_until_the_phone_was_opened() {
        let mut app = demo();
        app.pump(0);
        let ring = |app: &mut ShellApp| {
            inject(app, call_event(CallStatus::Incoming, "1", None));
            app.pump(0);
        };
        let stop = |app: &mut ShellApp| {
            let call = CallState {
                phone_connected: true,
                ..CallState::default()
            };
            inject(app, ShellEvent::Call(call));
            app.pump(0);
        };
        ring(&mut app);
        stop(&mut app);
        assert_eq!(app.news(&AppId::Phone), 1);
        ring(&mut app);
        app.send(ShellCommand::Call(CallCommand::HangUp));
        stop(&mut app);
        assert_eq!(app.news(&AppId::Phone), 1, "that one was declined");
        app.open(Screen::Phone);
        app.pump(0);
        assert_eq!(app.news(&AppId::Phone), 0);
    }

    #[test]
    fn the_dock_makes_way_for_a_fullscreen_video() {
        let ctx = egui::Context::default();
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::YouTube);
        assert!(!app.dock_hidden(&ctx, 60_000), "a page beside the dock");

        app.state.video.fullscreen = true;
        assert!(
            app.dock_hidden(&ctx, 60_000),
            "the picture is whole at once"
        );
        assert!(app.dock_hidden(&ctx, 60_000 + DOCK_LINGER_MS));

        // A finger on the place where it was.
        let touch = egui::RawInput {
            events: vec![egui::Event::PointerButton {
                pos: egui::pos2(20.0, 300.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            ..egui::RawInput::default()
        };
        let mut full = ctx.run_ui(touch, |ui| {
            assert!(!app.dock_hidden(&ui.ctx().clone(), 80_000));
        });
        full.textures_delta.clear();
        // The finger is gone.
        let ctx = egui::Context::default();
        assert!(!app.dock_hidden(&ctx, 80_000 + DOCK_LINGER_MS - 1));
        assert!(app.dock_hidden(&ctx, 80_000 + DOCK_LINGER_MS));

        // A call needs the window, and then nothing of ours is hidden.
        app.type_sheet = Some(String::new());
        assert!(!app.dock_hidden(&egui::Context::default(), 500_000));
        // Then the picture is whole again at once.
        app.type_sheet = None;
        assert!(app.dock_hidden(&ctx, 500_100));
        // The assistant has its sign in the dock.
        app.state.assistant.phase = AssistantPhase::Listening;
        assert!(!app.dock_hidden(&ctx, 500_200));
        app.state.assistant.phase = AssistantPhase::Idle;
        assert!(app.dock_hidden(&ctx, 500_300));
        // A warning is seen over the video.
        app.state.push_toast(ToastLevel::Warning, "x".into(), 0);
        assert!(app.window_needs_full() && !app.dock_hidden(&ctx, 500_400));
    }

    #[test]
    fn a_closed_video_gate_covers_the_external_youtube_window() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::YouTube);
        assert!(app.state.external_foreground());
        assert!(
            !app.centre_is_ours(),
            "video allowed: the window shows through"
        );
        assert_eq!(app.clear_color(&egui::Visuals::dark())[3], 0.0);

        inject(
            &mut app,
            ShellEvent::Gates {
                keyboard_allowed: true,
                video_allowed: false,
            },
        );
        app.pump(0);
        assert!(app.centre_is_ours(), "the shell covers the video");
        assert!(app.window_needs_full());
        assert_eq!(app.clear_color(&egui::Visuals::dark())[3], 1.0);

        // Waze is not video: its centre stays transparent with the gate closed.
        launch(&mut app, AppId::Waze);
        assert!(!app.centre_is_ours());

        // The gate opens again (the car stopped): YouTube shows through.
        launch(&mut app, AppId::YouTube);
        assert!(app.centre_is_ours());
        inject(
            &mut app,
            ShellEvent::Gates {
                keyboard_allowed: true,
                video_allowed: true,
            },
        );
        app.pump(0);
        assert!(!app.centre_is_ours());
    }

    fn started(app: NavApp) -> ShellEvent {
        ShellEvent::NavResult {
            request_id: 1,
            result: Ok(NavOutcome {
                status: NavDelivery::Started,
                destination: Destination::from_query("coffee", DestinationSource::Screen),
                app,
                candidates: vec![],
                reason: None,
            }),
        }
    }

    #[test]
    fn started_guidance_is_not_reported_as_the_launcher() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Search);
        app.pump(0);
        assert!(
            app.sent
                .contains(&ShellCommand::ScreenChanged { app: AppId::Search })
        );
        let before = app.sent.len();

        inject(&mut app, started(NavApp::Waze));
        inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
        app.pump(0);
        app.pump(0);
        assert_eq!(app.stack.current(), Screen::Home);
        assert!(
            !app.sent[before..]
                .iter()
                .any(|c| matches!(c, ShellCommand::ScreenChanged { .. })),
            "the daemon just put Waze in front: {:?}",
            &app.sent[before..]
        );
    }

    #[test]
    fn a_navigation_app_that_is_still_opening_is_called_so() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Search);
        let mut answer = started(NavApp::Waze);
        if let ShellEvent::NavResult {
            result: Ok(out), ..
        } = &mut answer
        {
            out.reason = Some("Waze is still opening".into());
        }
        inject(&mut app, answer);
        app.pump(0);
        let toasts = &app.state.toasts;
        assert!(toasts.iter().any(|t| t.text == "Waze is still opening"));
        // Nothing bare is uncovered meanwhile.
        assert!(app.centre_is_ours());
    }

    #[test]
    fn a_missed_call_opens_the_list_of_calls() {
        let mut app = demo();
        app.pump(0);
        for status in [CallStatus::Incoming, CallStatus::Idle] {
            let call = CallState {
                phone_connected: true,
                status,
                ..CallState::default()
            };
            inject(&mut app, ShellEvent::Call(call));
            app.pump(0);
        }
        app.open(Screen::Phone);
        app.pump(0);
        assert_eq!(app.stack.phone, PhoneTab::Recents);
        assert_eq!(app.state.missed_calls, 0);
    }

    #[test]
    fn started_guidance_is_not_reported_before_the_foreground_arrives_either() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Search);
        app.pump(0);
        let before = app.sent.len();
        // The answer and the foreground change arrive in different frames.
        inject(&mut app, started(NavApp::GoogleMaps));
        app.pump(0);
        inject(
            &mut app,
            ShellEvent::Foreground {
                app: AppId::GoogleMaps,
            },
        );
        app.pump(0);
        assert!(
            !app.sent[before..]
                .iter()
                .any(|c| matches!(c, ShellCommand::ScreenChanged { .. }))
        );
    }

    #[test]
    fn nothing_is_reported_while_an_external_app_is_in_front() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        let before = app.sent.len();
        // The stack changes underneath (the dock's Back, a pairing passkey).
        app.stack.push(Screen::Settings);
        app.pump(0);
        app.stack.back();
        app.pump(0);
        assert!(
            !app.sent[before..]
                .iter()
                .any(|c| matches!(c, ShellCommand::ScreenChanged { .. }))
        );
        // Once the shell owns the centre again, its screen is reported.
        app.apply(UiAction::Home);
        app.pump(0);
        assert!(app.sent[before..].contains(&ShellCommand::ScreenChanged { app: AppId::Home }));
    }

    #[test]
    fn a_reconnect_over_an_external_app_reports_no_screen_until_go_home() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        assert!(app.state.external_foreground());

        app.state.apply(ShellInput::Disconnected("eof".into()), 0);
        app.pump(0);
        let before = app.sent.len();
        // The new daemon says hello; its replay arrives a frame later.
        app.state.apply(ShellInput::Connected, 0);
        inject(&mut app, ShellEvent::Hello { version: 1 });
        app.pump(1_000);
        inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
        app.pump(1_010);
        app.pump(1_000 + FOREGROUND_REPLAY_GRACE_MS * 4);
        assert!(
            !app.sent[before..]
                .iter()
                .any(|c| matches!(c, ShellCommand::ScreenChanged { .. })),
            "Waze is in front on the new daemon too: {:?}",
            &app.sent[before..]
        );

        app.apply(UiAction::Home);
        app.pump(1_000 + FOREGROUND_REPLAY_GRACE_MS * 4);
        let after = &app.sent[before..];
        let go_home = after.iter().position(|c| *c == ShellCommand::GoHome);
        let screen = after
            .iter()
            .position(|c| *c == ShellCommand::ScreenChanged { app: AppId::Home });
        assert!(go_home.is_some() && screen.is_some());
        assert!(go_home < screen, "GoHome first, then the screen");
    }

    #[test]
    fn a_reconnect_drained_in_one_pump_is_still_a_new_daemon() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Settings);
        app.pump(0);
        let before = app.sent.len();
        // The window was covered: all three arrive before the next frame.
        app.state.apply(ShellInput::Disconnected("eof".into()), 0);
        app.state.apply(ShellInput::Connected, 0);
        inject(&mut app, ShellEvent::Hello { version: 1 });
        inject(&mut app, ShellEvent::Foreground { app: AppId::Home });
        app.pump(0);
        let after = &app.sent[before..];
        assert!(after.contains(&ShellCommand::GetSettings), "{after:?}");
        assert!(after.contains(&ShellCommand::ScreenChanged {
            app: AppId::Settings
        }));
        // And only once.
        let before = app.sent.len();
        app.pump(0);
        assert_eq!(app.sent.len(), before);
    }

    #[test]
    fn the_screen_report_waits_for_the_foreground_replay() {
        let mut app = demo();
        app.pump(0);
        app.state.apply(ShellInput::Disconnected("eof".into()), 0);
        app.state.apply(ShellInput::Connected, 0);
        inject(&mut app, ShellEvent::Hello { version: 1 });
        let before = app.sent.len();
        app.pump(2_000);
        assert!(
            !app.sent[before..]
                .iter()
                .any(|c| matches!(c, ShellCommand::ScreenChanged { .. })),
            "no replay yet"
        );
        // A daemon that never replays a foreground still gets the report.
        app.pump(2_000 + FOREGROUND_REPLAY_GRACE_MS);
        assert!(app.sent[before..].contains(&ShellCommand::ScreenChanged { app: AppId::Home }));
    }

    #[test]
    fn home_and_back_stop_a_running_assistant_turn() {
        for action in [UiAction::Home, UiAction::Back] {
            let mut app = demo();
            app.pump(0);
            inject(
                &mut app,
                ShellEvent::Assistant(AssistantUiState {
                    phase: AssistantPhase::Listening,
                    ..AssistantUiState::default()
                }),
            );
            app.pump(0);
            assert!(app.assistant_open);
            let before = app.sent.len();
            app.apply(action.clone());
            assert!(
                app.sent[before..].contains(&ShellCommand::Assistant { start: false }),
                "{action:?} must cancel the turn it hides"
            );
            assert!(!app.assistant_open);
        }
    }

    #[test]
    fn home_does_not_send_a_stop_when_no_turn_is_running() {
        for phase in [AssistantPhase::Idle, AssistantPhase::Error] {
            let mut app = demo();
            app.pump(0);
            app.assistant_open = true;
            app.state.assistant.phase = phase;
            let before = app.sent.len();
            app.apply(UiAction::Home);
            assert!(
                !app.sent[before..]
                    .iter()
                    .any(|c| matches!(c, ShellCommand::Assistant { .. }))
            );
        }
    }

    #[test]
    fn a_call_started_elsewhere_keeps_the_navigation_app_in_front() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        let before = app.sent.len();
        inject(
            &mut app,
            ShellEvent::Call(CallState {
                status: CallStatus::Dialing,
                ..CallState::default()
            }),
        );
        app.pump(0);
        app.pump(0);
        assert!(!app.sent[before..].contains(&ShellCommand::GoHome));
        assert!(app.state.external_foreground());
        assert!(!app.centre_is_ours());
        assert_ne!(app.stack.current(), Screen::Phone);
    }

    #[test]
    fn tap_limits_follow_the_layout_and_the_flags() {
        let ctx = egui::Context::default();
        let mut app = demo();
        let layout = app.layout(1920, 720);
        app.apply_tap_options(&ctx, &layout);
        let (dist, secs) = ctx.options(|o| {
            (
                o.input_options.max_click_dist,
                o.input_options.max_click_duration,
            )
        });
        assert!((dist - layout.tap_slop()).abs() < 1e-3);
        assert!(dist > 15.0, "far above egui's 6 px: {dist}");
        assert!((secs - 5.0).abs() < 1e-6);

        let options = Options::parse_from([
            "carlink-shell",
            "--demo",
            "--tap-slop-px",
            "40",
            "--tap-max-s",
            "2",
        ])
        .expect("options");
        let mut app = demo_app(&options, Arc::new(Config::default()));
        app.apply_tap_options(&ctx, &layout);
        let (dist, secs) = ctx.options(|o| {
            (
                o.input_options.max_click_dist,
                o.input_options.max_click_duration,
            )
        });
        assert_eq!(dist, 40.0);
        assert_eq!(secs, 2.0);
    }

    #[test]
    fn a_call_started_elsewhere_opens_the_phone_screen_once() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Search);
        inject(
            &mut app,
            ShellEvent::Call(CallState {
                status: CallStatus::Dialing,
                ..CallState::default()
            }),
        );
        app.pump(0);
        assert_eq!(app.stack.current(), Screen::Phone);
        let depth = app.stack.depth();
        app.pump(0);
        assert_eq!(app.stack.depth(), depth, "pushed once, not on every frame");
    }

    #[test]
    fn a_shell_app_brought_forward_by_the_daemon_opens_its_screen() {
        let mut app = demo();
        app.pump(0);
        inject(
            &mut app,
            ShellEvent::Foreground {
                app: AppId::Spotify,
            },
        );
        app.pump(0);
        assert_eq!(app.stack.current(), Screen::NowPlaying);
        assert!(
            !app.sent.contains(&ShellCommand::ScreenChanged {
                app: AppId::NowPlaying
            }),
            "the daemon's own change is not echoed back"
        );
    }

    #[test]
    fn the_youtube_controls_do_not_claim_the_external_youtube_app() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Video);
        app.pump(0);
        assert!(!app.sent.contains(&ShellCommand::ScreenChanged {
            app: AppId::YouTube
        }));
    }

    #[test]
    fn a_pairing_passkey_opens_the_pairing_screen() {
        let mut app = demo();
        app.pump(0);
        inject(
            &mut app,
            ShellEvent::Pairing(carlink_core::ipc::PairingState {
                bluetooth_passkey: Some("123456".into()),
                ..Default::default()
            }),
        );
        app.pump(0);
        assert_eq!(app.stack.current(), Screen::Pairing);
    }

    #[test]
    fn reconnect_resends_the_screen_and_its_entry_commands() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Settings);
        app.pump(0);
        app.state.apply(ShellInput::Disconnected("eof".into()), 0);
        app.pump(0);
        app.state.apply(ShellInput::Connected, 0);
        inject(&mut app, ShellEvent::Hello { version: 1 });
        // The daemon replays its state after the hello: the launcher is in front.
        inject(&mut app, ShellEvent::Foreground { app: AppId::Home });
        let before = app.sent.len();
        app.pump(0);
        let after = &app.sent[before..];
        assert!(after.contains(&ShellCommand::GetSettings));
        assert!(after.contains(&ShellCommand::ScreenChanged {
            app: AppId::Settings
        }));
    }

    #[test]
    fn opening_search_asks_for_recents() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Search);
        assert!(app.sent.contains(&ShellCommand::GetRecents));
    }

    #[test]
    fn search_sessions_are_unique_across_visits() {
        let mut app = demo();
        app.begin_search();
        let first = app.search.session().to_owned();
        app.begin_search();
        assert_ne!(first, app.search.session());
    }

    #[test]
    fn the_type_sheet_go_sends_one_text_command() {
        let mut app = demo();
        app.pump(0);
        app.apply(UiAction::TypeSheet(true));
        if let Some(text) = app.type_sheet.as_mut() {
            text.push_str("hello");
        }
        app.go_type_sheet();
        let typed = app
            .sent
            .iter()
            .filter(|c| matches!(c, ShellCommand::TypeText { .. }))
            .count();
        assert_eq!(typed, 1);
        assert_eq!(app.type_sheet.as_deref(), Some(""), "the field is cleared");
        // Go on an empty field sends nothing.
        app.go_type_sheet();
        assert_eq!(
            app.sent
                .iter()
                .filter(|c| matches!(c, ShellCommand::TypeText { .. }))
                .count(),
            1
        );
    }

    fn heard(app: &mut ShellApp, phase: carlink_core::DictationPhase, text: &str) {
        let state = carlink_core::DictationState {
            phase,
            text: text.into(),
            ..Default::default()
        };
        app.state.apply(
            ShellInput::Event(Box::new(ShellEvent::Dictation(state))),
            10,
        );
    }

    #[test]
    fn dictation_fills_the_field_and_never_submits() {
        use crate::dictation::Target;
        use carlink_core::DictationPhase::{Idle, Listening, Opening};
        let mut app = demo();
        app.pump(0);
        app.apply(UiAction::TypeSheet(true));
        app.type_sheet = Some("bronco".into());
        app.press_mic(Target::Sheet, "bronco", 0);
        heard(&mut app, Opening, "");
        heard(&mut app, Listening, "trail");
        app.watch_dictation(10);
        assert_eq!(app.type_sheet.as_deref(), Some("bronco trail"));
        assert!(app.mic_on(Target::Sheet));
        heard(&mut app, Idle, "trail videos");
        app.watch_dictation(20);
        assert_eq!(app.type_sheet.as_deref(), Some("bronco trail videos"));
        assert!(!app.mic_on(Target::Sheet));
        assert!(
            !app.sent
                .iter()
                .any(|c| matches!(c, ShellCommand::TypeText { .. }))
        );

        // A cancelled one leaves the field as it was, even within one frame.
        app.press_mic(Target::Sheet, "bronco trail videos", 30);
        heard(&mut app, Opening, "");
        heard(&mut app, Idle, "");
        app.watch_dictation(40);
        assert_eq!(app.type_sheet.as_deref(), Some("bronco trail videos"));
        assert!(!app.mic_on(Target::Sheet));
    }

    #[test]
    fn typing_or_closing_the_field_ends_the_dictation() {
        use crate::dictation::Target;
        use carlink_core::ipc::DictationCommand;
        for change in [Some("typed".to_string()), None] {
            let mut app = demo();
            app.pump(0);
            app.apply(UiAction::TypeSheet(true));
            app.press_mic(Target::Sheet, "", 0);
            app.type_sheet = change.clone();
            app.watch_dictation(10);
            assert!(!app.mic_on(Target::Sheet));
            assert_eq!(app.type_sheet, change);
            assert_eq!(
                app.sent.last(),
                Some(&ShellCommand::Dictate {
                    op: DictationCommand::Cancel
                })
            );
        }
        // Without an answer the button gives up by itself.
        let mut app = demo();
        app.pump(0);
        app.apply(UiAction::TypeSheet(true));
        app.press_mic(Target::Sheet, "", 0);
        app.watch_dictation(2_999);
        assert!(app.mic_on(Target::Sheet));
        app.watch_dictation(3_000);
        assert!(!app.mic_on(Target::Sheet));
    }

    #[test]
    fn tapping_a_field_on_the_page_opens_the_keyboard_once() {
        let mut app = demo();
        app.pump(0);
        app.state.foreground = Some(AppId::YouTube);
        let field = |secret, text: &str| {
            Some(carlink_core::TextField {
                secret,
                text: text.into(),
            })
        };
        app.state.video.text_field = field(false, "old");
        app.watch_page_field();
        assert_eq!(app.type_sheet.as_deref(), Some("old"));

        // Go types it and closes; the page still reports the field for a moment.
        app.go_type_sheet();
        app.watch_page_field();
        assert_eq!(app.type_sheet, None);

        // The page moves on to a password: a new sheet, without a microphone.
        app.state.video.text_field = field(true, "");
        app.watch_page_field();
        assert_eq!(app.type_sheet.as_deref(), Some(""));
        assert_eq!(app.sheet_field, Some(true));

        // Close gives the field up, so the next tap counts again.
        app.apply(UiAction::TypeSheet(false));
        assert_eq!(
            app.sent.last(),
            Some(&ShellCommand::Video(VideoCommand::LeaveField))
        );
        app.watch_page_field();
        assert_eq!(app.type_sheet, None);
        app.state.video.text_field = None;
        app.watch_page_field();
        app.state.video.text_field = field(false, "");
        app.watch_page_field();
        assert!(app.type_sheet.is_some());

        // The page dropped the field: so does the sheet.
        app.state.video.text_field = None;
        app.watch_page_field();
        assert_eq!(app.type_sheet, None);
    }

    #[test]
    fn a_field_of_the_sign_in_page_opens_the_keyboard() {
        let mut app = demo();
        app.pump(0);
        app.state.sign_in_field = Some(carlink_core::TextField {
            secret: true,
            text: String::new(),
        });
        app.watch_page_field();
        assert_eq!(app.type_sheet, None, "the page is not in front");
        app.state.foreground = Some(AppId::Browser);
        app.watch_page_field();
        assert_eq!(app.sheet_field, Some(true));
        app.type_sheet = Some("hunter2".into());
        app.go_type_sheet();
        let typed = ShellCommand::TypeText {
            text: "hunter2".into(),
        };
        assert_eq!(app.sent.last(), Some(&typed));
        assert_eq!(app.type_sheet, None);
    }

    #[test]
    fn the_starlink_account_has_the_keyboard_and_its_own_way_back() {
        let mut app = demo();
        app.pump(0);
        app.open(Screen::Starlink);
        app.state.foreground = Some(AppId::StarlinkAccount);
        assert_eq!(app.front_app(), Some(AppId::Starlink));
        assert!(!app.sheet_takes_speech(), "it can be a password");
        app.state.sign_in_field = Some(TextField::default());
        app.watch_page_field();
        assert_eq!(app.sheet_field, Some(false));
        assert!(app.sheet_takes_speech());
        app.apply(UiAction::TypeSheet(false));
        app.apply(UiAction::Back);
        assert_eq!(app.sent.last(), Some(&ShellCommand::AccountBack));
        // A new start leads to the page of the dish.
        app.apply(UiAction::RestartApp(AppId::Starlink));
        assert_eq!(app.stack.current(), Screen::Starlink);
        let restart = ShellCommand::RestartApp {
            app: AppId::Starlink,
        };
        assert!(app.sent.contains(&restart));
    }

    #[test]
    fn the_type_sheet_knows_a_password_field() {
        let mut app = demo();
        app.pump(0);
        app.state.foreground = Some(AppId::Browser);
        // No field is known: it can be a password, so there is no microphone.
        app.apply(UiAction::TypeSheet(true));
        assert_eq!(app.sheet_field, None);
        assert!(!app.sheet_takes_speech());
        app.apply(UiAction::TypeSheet(false));

        // The page still reports the password field after Close.
        app.state.sign_in_field = Some(TextField {
            secret: true,
            text: String::new(),
        });
        app.watch_page_field();
        app.apply(UiAction::TypeSheet(false));
        app.watch_page_field();
        assert_eq!(app.type_sheet, None, "nothing opens by itself");
        app.apply(UiAction::TypeSheet(true));
        assert_eq!(app.sheet_field, Some(true), "shown as dots");
        assert!(!app.sheet_takes_speech());

        // Elsewhere speech is welcome.
        app.apply(UiAction::TypeSheet(false));
        app.state.foreground = Some(AppId::Waze);
        app.apply(UiAction::TypeSheet(true));
        assert!(app.sheet_takes_speech());
    }

    /// The owner chose the colours the car asks for.
    fn follow_the_car(app: &mut ShellApp) {
        let settings = app.state.settings.as_mut().expect("the demo has some");
        settings.look.theme = carlink_core::config::ThemeMode::Auto;
    }

    #[test]
    fn the_colours_are_dark_by_day_too_until_the_owner_chooses_others() {
        let mut app = demo();
        app.state.night = false;
        assert_eq!(app.palette(), Palette::DARK, "before the daemon says more");
        app.pump(0);
        app.state.night = false;
        assert_eq!(app.palette(), Palette::DARK);
        follow_the_car(&mut app);
        assert_eq!(app.palette(), Palette::LIGHT);
    }

    #[test]
    fn the_first_colours_are_there_at_once_and_the_next_ones_fade_in() {
        for first in [true, false] {
            let mut app = demo();
            app.pump(0);
            follow_the_car(&mut app);
            app.state.night = first;
            let from = app.palette();
            assert_eq!(app.faded_palette(0), from);
            app.state.night = !first;
            let to = app.palette();
            assert_eq!(app.faded_palette(1_000), from);
            assert_ne!(app.faded_palette(1_200), to);
            assert_eq!(app.faded_palette(1_000 + theme::FADE_MS), to);
        }
    }

    #[test]
    fn by_day_only_the_player_is_dark_and_it_changes_at_once() {
        let mut app = demo();
        app.pump(0);
        follow_the_car(&mut app);
        app.state.night = false;
        let day = app.faded_palette(1);
        assert_ne!(day, Palette::DARK);
        app.open(Screen::NowPlaying);
        assert!(app.player_shown());
        assert_eq!(app.faded_palette(1_000), Palette::DARK);
        app.open_music_page(carlink_core::MusicPage::HOME);
        assert_eq!(app.faded_palette(2_000), day, "beside a list too");
        // The evening comes slowly.
        app.state.night = true;
        assert_eq!(app.faded_palette(3_000), day);
        assert_ne!(app.faded_palette(3_200), day);
    }

    #[test]
    fn a_closed_keyboard_gate_blocks_the_keyboard() {
        let mut config = Config::default();
        config.safety.allow_keyboard_in_motion = false;
        let app = ShellApp::new(
            &options(),
            Arc::new(config),
            ShellApp::demo_transport(DisplayInfo::new(800, 480, 30)),
        );
        assert!(!app.state.gates.keyboard_allowed);
        assert!(app.state.gates.video_allowed);

        // Drawn with the gate closed, the keyboard reports no input and keeps the text.
        let ctx = egui::Context::default();
        let layout = app.layout(800, 480);
        let palette = app.palette();
        let rect = layout.search(layout.content_rect()).keyboard;
        let mut keyboard = Keyboard::new();
        let mut repeat = KeyRepeat::default();
        let mut text = String::from("abc");
        let mut out = KeyboardOutput::default();
        let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
            out = widgets::gated_keyboard(
                ui,
                rect,
                &layout,
                &palette,
                false,
                &mut keyboard,
                &mut repeat,
                &mut text,
                0,
            );
        });
        // The font upload is not needed here; it must still be consumed before drop.
        full.textures_delta.clear();
        assert_eq!(out, KeyboardOutput::default());
        assert_eq!(text, "abc");
    }

    #[test]
    fn a_turn_does_not_wake_a_fullscreen_video() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::YouTube);
        let (commands, _queue) = tokio::sync::mpsc::channel(8);
        let queue = inbox::shared();
        app.transport = Transport::Daemon {
            commands,
            inbox: Arc::clone(&queue),
            _thread: std::thread::spawn(|| {}),
        };
        app.state.video.fullscreen = true;
        let ctx = egui::Context::default();
        let draw_with = |app: &mut ShellApp, now, events| {
            app.set_clock(now);
            let mut frame = eframe::Frame::_new_kittest();
            let input = egui::RawInput {
                events,
                ..egui::RawInput::default()
            };
            let mut out = ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame));
            out.textures_delta.clear();
        };
        let draw = |app: &mut ShellApp, now| draw_with(app, now, vec![]);
        let finger = |pressed| egui::Event::PointerButton {
            pos: egui::pos2(20.0, 5.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let turn = |metres| {
            let mut guidance = crate::demo::turn("turn");
            guidance.as_mut().expect("a turn").metres_to_turn = Some(metres);
            ShellInput::Event(Box::new(ShellEvent::Turns { guidance }))
        };
        // A finger on the left edge brings the bar.
        draw_with(&mut app, 60_000, vec![finger(true), finger(false)]);
        draw(&mut app, 60_000);
        assert!(inbox::lock(&queue).is_news(&turn(1_500)), "the bar lingers");
        draw(&mut app, 60_000 + DOCK_LINGER_MS);
        assert!(!inbox::lock(&queue).is_news(&turn(300)));
        app.state.video.fullscreen = false;
        draw(&mut app, 61_000 + DOCK_LINGER_MS);
        assert!(inbox::lock(&queue).is_news(&turn(150)));
    }

    #[test]
    fn repaints_slow_down_when_nothing_moves() {
        let mut app = demo();
        app.pump(0);
        assert_eq!(app.next_repaint(0), Duration::from_millis(IDLE_REPAINT_MS));
        // With the real daemon the launcher waits for the clock.
        let (commands, _queue) = tokio::sync::mpsc::channel(1);
        app.transport = Transport::Daemon {
            commands,
            inbox: inbox::shared(),
            _thread: std::thread::spawn(|| {}),
        };
        app.state.foreground_known = true;
        let left = MINUTE_MS - unix_ms() % MINUTE_MS;
        let wait = app.next_repaint(0).as_millis() as u64;
        assert!(wait <= left + 20 && wait + 1_000 >= left, "{wait} {left}");
        // The card of a turn that is over goes in time, and nothing moves on it before.
        app.assistant_open = true;
        assert!(app.next_repaint(0).as_millis() as u64 + 1_000 >= left);
        app.assistant.auto = true;
        app.assistant.idle_since = Some(1_000);
        let wait = app.next_repaint(1_000 + ASSISTANT_LINGER_MS - 5);
        assert_eq!(wait, Duration::from_millis(5));
        app.assistant_open = false;
        // A message goes away in time, a call counts where its time is shown.
        app.state.push_toast(ToastLevel::Info, "x".into(), 0);
        let soon = app.next_repaint(TOAST_TTL_MS - 5);
        assert_eq!(soon, Duration::from_millis(5));
        app.state.toasts.clear();
        app.state.call.status = CallStatus::Active;
        assert!(app.next_repaint(0).as_millis() as u64 + 1_000 >= left);
        app.stack.push(Screen::Phone);
        assert_eq!(
            app.next_repaint(0),
            Duration::from_millis(ANIMATION_REPAINT_MS)
        );
    }

    /// What the window is told and when it wants its next picture.
    fn window_frame(
        app: &mut ShellApp,
        ctx: &egui::Context,
        time: f64,
    ) -> (Vec<bool>, Duration, f32) {
        let mut frame = eframe::Frame::_new_kittest();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 720.0),
            )),
            time: Some(time),
            ..egui::RawInput::default()
        };
        let mut out = ctx.run_ui(input, |ui| app.ui(ui, &mut frame));
        out.textures_delta.clear();
        let window = out.viewport_output.into_values().next().expect("a window");
        let through = window.commands.iter().filter_map(|c| match c {
            egui::ViewportCommand::Transparent(through) => Some(*through),
            _ => None,
        });
        let clear = app.clear_color(&egui::Visuals::dark())[3];
        (through.collect(), window.repaint_delay, clear)
    }

    #[test]
    fn the_window_is_opaque_until_an_app_is_about_to_show_through() {
        let mut app = demo();
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let mut told = |app: &mut ShellApp| {
            time += 0.05;
            window_frame(app, &ctx, time)
        };
        assert_eq!(told(&mut app).0, [false], "home");
        for screen in [Screen::NowPlaying, Screen::Phone, Screen::Settings] {
            app.open(screen);
            for _ in 0..3 {
                assert!(told(&mut app).0.is_empty(), "{screen:?}");
            }
        }
        app.apply(UiAction::Home);
        told(&mut app);
        for by_voice in [true, false] {
            if by_voice {
                inject(&mut app, ShellEvent::Foreground { app: AppId::Waze });
            } else {
                app.apply(UiAction::OpenApp(AppId::Waze));
            }
            let (through, next, clear) = told(&mut app);
            assert_eq!(through, [true]);
            assert_eq!(clear, 1.0, "the opening picture still covers the app");
            assert_eq!(next, Duration::ZERO, "it counts from the next picture on");
            told(&mut app);
            std::thread::sleep(Duration::from_millis(OPENING_HOLD_MS + 20));
            let (through, _, clear) = told(&mut app);
            assert_eq!((through, clear), (vec![], 0.0), "told once, before");
            app.apply(UiAction::Home);
            assert_eq!(told(&mut app).0, [false]);
        }
    }

    #[test]
    fn a_video_that_may_be_seen_again_is_uncovered_like_an_app_that_opens() {
        let mut app = demo();
        app.pump(0);
        let gates = |video_allowed| ShellEvent::Gates {
            keyboard_allowed: true,
            video_allowed,
        };
        inject(&mut app, gates(false));
        app.apply(UiAction::OpenApp(AppId::YouTube));
        inject(
            &mut app,
            ShellEvent::Foreground {
                app: AppId::YouTube,
            },
        );
        app.state.gates.video_allowed = false;
        app.pump(1_000);
        assert!(app.opening.is_none(), "the notice is there instead");
        assert!(app.centre_is_ours() && !app.uncovers());
        app.state.gates.video_allowed = true;
        app.pump(2_000);
        assert!(app.opening.is_some() && app.uncovers());
        app.pump(2_000 + OPENING_HOLD_MS);
        assert!(app.opening.is_none() && app.uncovers());
    }

    #[test]
    fn an_idle_home_asks_for_no_picture_for_five_seconds() {
        let mut app = demo();
        app.pump(0);
        let (commands, _queue) = tokio::sync::mpsc::channel(8);
        app.transport = Transport::Daemon {
            commands,
            inbox: inbox::shared(),
            _thread: std::thread::spawn(|| {}),
        };
        let ctx = egui::Context::default();
        for i in 0..5 {
            window_frame(&mut app, &ctx, f64::from(i));
        }
        // Only the clock may turn before that.
        let minute = Duration::from_millis(MINUTE_MS - unix_ms() % MINUTE_MS);
        let (_, next, _) = window_frame(&mut app, &ctx, 5.0);
        assert!(next >= minute.min(Duration::from_secs(5)), "{next:?}");
    }

    #[test]
    fn day_turns_into_night_in_steps_of_a_thirtieth_of_a_second() {
        let mut app = demo();
        app.pump(0);
        follow_the_car(&mut app);
        app.state.night = false;
        app.faded_palette(1);
        app.state.night = true;
        app.faded_palette(1_000);
        assert_eq!(app.next_repaint(1_010), STEP);
        assert!((STEP.as_secs_f64() - 1.0 / 30.0).abs() < 1e-6);
        assert!(app.next_repaint(1_000 + theme::FADE_MS) > STEP);
    }

    #[test]
    fn nav_candidates_are_offered_on_the_search_screen() {
        let mut app = demo();
        app.pump(0);
        let place = Place {
            name: "Lakeside Park".into(),
            address: None,
            location: carlink_core::GeoPoint::new(30.0, -97.7),
            distance_m: None,
            detour_m: None,
            category: None,
            place_id: None,
            open_now: None,
            rating: None,
            brand: None,
        };
        app.on_nav_result(
            Ok(NavOutcome {
                status: NavDelivery::NeedsChoice,
                destination: Destination::from_query("park", DestinationSource::Screen),
                app: NavApp::Waze,
                candidates: vec![place],
                reason: None,
            }),
            0,
        );
        assert_eq!(app.stack.current(), Screen::Search);
        assert_eq!(app.nav_choices.len(), 1);
    }
}
