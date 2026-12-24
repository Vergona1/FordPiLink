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
    AppId, AssistantPhase, CallState, CallStatus, DisplayInfo, NavAction, NavApp, NavDelivery,
    NavOutcome, Place, ServiceError, ShellCommand, TextField, ToastLevel, WaitingCall,
};

use crate::args::{ExternalMode, Options, SIZE_RANGE};
use crate::arrange;
use crate::background;
use crate::demo::FakeDaemon;
use crate::dictation::Target;
use crate::inbox::{self, SharedInbox};
use crate::ipc_client::{self, Wake};
use crate::keyboard::{KeyRepeat, Keyboard};
use crate::layout::{Layout, TAP_MAX_S};
use crate::screen::{Screen, ScreenStack};
use crate::search::SearchModel;
use crate::state::{Gates, ShellInput, ShellState};
use crate::theme::{self, Palette};
use crate::tiles::{self, TileAction};
use crate::ui::home::{HomeView, Opening};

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
/// How long the assistant panel stays after a turn the user did not open, ms.
pub const ASSISTANT_LINGER_MS: u64 = 4_000;
/// Redraw interval when nothing changes but the clock, ms.
const IDLE_REPAINT_MS: u64 = 1_000;
/// How long the dock stays over a fullscreen video, ms.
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

    /// Collects everything that arrived since the last frame.
    fn drain(&mut self, unix_ms: u64, out: &mut Vec<ShellInput>) {
        match self {
            Self::Daemon { inbox, .. } => out.extend(inbox::lock(inbox).take()),
            Self::Demo { daemon, last_tick } => {
                if last_tick.elapsed() >= DEMO_TICK {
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
    /// Put the dock away (`true`), or show it again.
    FullScreen(bool),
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
    OpenApp {
        /// The app.
        app: AppId,
        /// What was tapped, for the app to grow from.
        from: Option<egui::Rect>,
    },
    /// The dock's microphone: speak into the app in front.
    Dictate,
    /// Open (`true`) or close "Set up with your phone". Open again: a new code.
    PhoneSetup(bool),
    /// Take an app out of the dock.
    Unpin(AppId),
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
    pub(crate) contact_filter: String,
    pub(crate) contact_filter_open: bool,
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
    pub(crate) list_offset: usize,
    pub(crate) started: Instant,
    /// The launcher's pages, gestures and landscape.
    pub(crate) home: HomeView,
    /// An app that was started and is not in front yet.
    pub(crate) opening: Option<Opening>,
    /// The colours a fade started from, the ones it goes to, and since when.
    fade: (Palette, Palette, u64),
    external_mode: ExternalMode,
    /// Strip mode: the window is currently shrunk to the dock.
    window_external: bool,
    /// Only the handle is left of it.
    window_handle: bool,
    /// Until when the dock stays over a fullscreen video, ms; `None` without one.
    dock_until: Option<u64>,
    /// The owner put the dock away, and what the daemon knows of it.
    dock_away: bool,
    dock_away_sent: bool,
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
    /// The last call that waited behind the connected one. Forgotten when no call is
    /// connected any more.
    seen_waiting: Option<WaitingCall>,
    /// The other side of the current call, as of the last pump.
    seen_party: Option<WaitingCall>,
    /// A waiting call was answered while another one was up, so there are two calls
    /// (the daemon reports only the current one). Cleared when the phone is idle.
    pub(crate) second_call: bool,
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
            contact_filter: String::new(),
            contact_filter_open: false,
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
            list_offset: 0,
            started: Instant::now(),
            home: HomeView::default(),
            opening: None,
            fade: (Palette::DARK, Palette::DARK, 0),
            external_mode: options.external_mode,
            window_external: false,
            window_handle: false,
            dock_until: None,
            dock_away: false,
            dock_away_sent: false,
            size_miss: None,
            fullscreen: options.fullscreen,
            fullscreen_pending: options.fullscreen,
            last_screen_sent: None,
            last_display: None,
            seen_foreground: None,
            seen_call: CallStatus::Idle,
            seen_ringing: false,
            seen_waiting: None,
            seen_party: None,
            second_call: false,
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
        self.started.elapsed().as_millis() as u64
    }

    /// The layout for a window of `window_w` x `window_h` pixels. The car's safe
    /// area, when it reported one, limits the layout.
    pub fn layout(&self, window_w: u32, window_h: u32) -> Layout {
        let shell = &self.config.shell;
        let (mm, safe) = match self.usable_display() {
            Some(display) => (display.width_mm, Some(display.safe_area)),
            None => (0, None),
        };
        let mut layout = Layout::new(
            window_w,
            window_h,
            mm,
            shell.min_touch_target_mm,
            shell.scale,
        );
        if self.full_screen() {
            layout.dock_w = layout.handle_size().x;
        }
        match safe {
            Some(area) => layout.with_safe_area(area),
            None => layout,
        }
    }

    /// Whether the dock is away. The launcher always has it.
    pub(crate) fn full_screen(&self) -> bool {
        let launcher = self.stack.current() == Screen::Home && !self.state.external_foreground();
        self.dock_away && !launcher
    }

    /// The size of the window while an external app is in front: the dock, or
    /// only the handle that brings it back.
    fn small_size(&self) -> egui::Vec2 {
        let (w, h) = self.full_size();
        let layout = self.layout(w, h);
        if self.full_screen() {
            layout.handle_size()
        } else {
            egui::vec2(layout.dock_w, h as f32)
        }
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
        // The music is dark by day too, for its covers.
        if self.stack.current() == Screen::NowPlaying && self.centre_is_ours() {
            return Palette::DARK;
        }
        Palette::select(self.look().theme, self.state.night)
    }

    /// The colours to draw with now: on a change they cross over once.
    fn faded_palette(&mut self, now_ms: u64) -> Palette {
        let to = self.palette();
        if self.fade.2 == 0 {
            // The first colours are simply there.
            self.fade = (to, to, now_ms.max(1));
        } else if to != self.fade.1 {
            self.fade = (self.fade.1, to, now_ms.max(1));
        }
        let (from, _, since) = self.fade;
        let t = now_ms.saturating_sub(since) as f32 / theme::FADE_MS as f32;
        if t >= 1.0 || from == to {
            to
        } else {
            from.mix(&to, t)
        }
    }

    /// Starts an app from its icon.
    fn open_app(&mut self, app: AppId, from: Option<egui::Rect>) {
        match tiles::action_for(&app) {
            TileAction::Assistant => {
                let open = !self.assistant_open;
                self.apply(UiAction::Assistant(open));
            }
            TileAction::Open(screen) => {
                if self.stack.current() != screen || self.state.external_foreground() {
                    self.open(screen);
                }
            }
            TileAction::Launch(app) => {
                if self.state.foreground.as_ref() == Some(&app) {
                    return;
                }
                if self.centre_is_ours() {
                    self.opening = Some(Opening {
                        app: app.clone(),
                        from,
                        since: self.now_ms(),
                        screen: self.stack.current(),
                        failures: self.state.launch_failures,
                    });
                }
                self.send(ShellCommand::Launch { app });
            }
        }
    }

    /// Ends the opening picture when the app is there, or will not come.
    fn watch_opening(&mut self) {
        let over = self.opening.as_ref().is_some_and(|o| {
            self.state.external_foreground()
                || !self.state.connected
                || self.state.launch_failures != o.failures
                || self.stack.current() != o.screen
        });
        if over {
            self.opening = None;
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
            if let Some(settings) = &mut self.state.settings {
                settings.look.home = home.clone();
            }
            self.send(ShellCommand::SetSetting {
                key: "shell.home".to_owned(),
                value: serde_json::json!(home),
            });
        }
    }

    /// Sends a command to the daemon (or the demo daemon).
    pub fn send(&mut self, command: ShellCommand) {
        self.note_expected(&command);
        #[cfg(test)]
        self.sent.push(command.clone());
        self.transport.send(command);
    }

    /// Records the request id of a list request, so only its answer is kept.
    fn note_expected(&mut self, command: &ShellCommand) {
        match command {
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
        if self.state.external_foreground() {
            self.leave_external();
        } else if self.opening.take().is_some() {
            // An app that is still starting must not cover this screen later.
            self.send(ShellCommand::GoHome);
        }
        if screen == Screen::Search {
            self.begin_search();
        }
        self.entry_commands(screen);
        if screen == Screen::NowPlaying && self.stack.current() != screen {
            // The first picture decides between the player and the start page.
            self.music.leave();
        }
        self.list_offset = 0;
        self.stack.push(screen);
    }

    /// The commands a screen sends when it appears (or after a reconnect). They do
    /// not touch what the user typed.
    fn entry_commands(&mut self, screen: Screen) {
        match screen {
            Screen::Search => self.send(ShellCommand::GetRecents),
            Screen::Fuel => {
                let request_id = self.request_id();
                self.send(ShellCommand::FindFuel { request_id });
            }
            Screen::Phone => {
                let request_id = self.request_id();
                let query = self.contact_filter.trim().to_owned();
                self.send(ShellCommand::Call(CallCommand::FindContacts {
                    request_id,
                    query,
                }));
            }
            Screen::Settings => {
                self.send(ShellCommand::GetSettings);
                self.send(ShellCommand::Spotify(SpotifyCommand::GetStatus));
            }
            Screen::Home
            // It asks for its page itself.
            | Screen::NowPlaying
            | Screen::Video
            | Screen::Display
            | Screen::Pairing => {}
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
                if self.assistant_open {
                    self.stop_assistant_turn();
                    self.close_assistant();
                } else if self.setup.is_some() {
                    self.close_setup();
                } else if self.youtube_page_visible() {
                    // Back belongs to the site: from a video to the list. The
                    // daemon goes home when there is no page to go back to.
                    self.send(ShellCommand::Video(VideoCommand::Back));
                } else if self.state.external_foreground() {
                    // Back from an app shows the shell screen it was opened from,
                    // such as Settings after a sign-in page.
                    self.leave_external();
                } else if self.stack.current() != Screen::NowPlaying || !self.music.back() {
                    self.stack.back();
                }
                self.list_offset = 0;
            }
            UiAction::FullScreen(on) => self.dock_away = on,
            UiAction::Home => {
                self.dock_away = false;
                self.finish_arranging();
                if self.opening.take().is_some() {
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
                self.list_offset = 0;
            }
            UiAction::Assistant(open) => {
                self.assistant_open = open;
                self.assistant.auto = false;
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
            UiAction::OpenApp { app, from } => self.open_app(app, from),
            UiAction::Dictate => {
                if self.type_sheet.is_none() {
                    self.apply(UiAction::TypeSheet(true));
                }
                if self.sheet_takes_speech() {
                    let text = self.type_sheet.clone().unwrap_or_default();
                    let now_ms = self.now_ms();
                    self.press_mic(Target::Sheet, &text, now_ms);
                }
            }
            UiAction::PhoneSetup(true) => {
                let now_ms = self.now_ms();
                self.open_setup(now_ms);
            }
            UiAction::PhoneSetup(false) => self.close_setup(),
            UiAction::Unpin(app) => {
                if let Some(arranging) = &mut self.home.arranging {
                    arranging.change(|l| l.pins.retain(|p| *p != app));
                }
            }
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

    /// The text field that has the focus on the YouTube site or on a sign-in page.
    fn page_field(&self) -> Option<TextField> {
        if self.youtube_page_visible() {
            self.state.video.text_field.clone()
        } else if self.state.foreground == Some(AppId::Browser) {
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
    /// before the panel is hidden by Home or Back: a turn must never keep running
    /// without its indicator and its cancel button on screen (spec 08 section 7.1).
    fn stop_assistant_turn(&mut self) {
        if crate::ui::overlay::assistant_active(self.state.assistant.phase) {
            self.send(ShellCommand::Assistant { start: false });
        }
    }

    /// Hides the assistant panel.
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
    fn on_nav_result(&mut self, result: Result<NavOutcome, ServiceError>, now_ms: u64) {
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
                self.nav_choices = choices;
                let (level, text) = match outcome.status {
                    NavDelivery::Started => {
                        // The daemon brings the navigation app to the front itself;
                        // going back to the launcher underneath is not a screen
                        // change to report.
                        self.stack.home();
                        self.last_screen_sent = Some(Screen::Home);
                        (ToastLevel::Info, format!("Navigating with {app}"))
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
                    self.search.clear(now_ms);
                }
                self.state.push_toast(level, text, now_ms);
            }
            Err(error) => {
                let text = error.message().to_owned();
                self.state.push_toast(ToastLevel::Error, text, now_ms);
            }
        }
    }

    /// Per-frame housekeeping: inputs, answers, debounce, the watches, and the
    /// screen notification to the daemon.
    pub(crate) fn pump(&mut self, now_ms: u64) {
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
        // An arrival whose countdown ran out is dropped without an answer.
        if self.state.arrival.is_some() && self.state.arrival_remaining_s(now_ms).is_none() {
            self.state.arrival = None;
        }
        self.watch_state(now_ms);
        self.watch_setup(now_ms);
        self.watch_opening();
        self.watch_arranging(now_ms);
        self.watch_page_field();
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
            // A new daemon starts with the dock.
            self.dock_away_sent = false;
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
        // assistant opens its panel, an external app is shown by the window itself.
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

        // A call that starts (dialled, ringing, answered) shows the phone screen. An
        // incoming call is shown by the call card over any screen instead. Over an
        // external app nothing opens: a call placed by voice while navigating must
        // not take the map away. The dock shows the caller and a green Phone button.
        let status = self.state.call.status;
        if status != self.seen_call {
            let was = self.seen_call;
            self.seen_call = status;
            if was == CallStatus::Idle
                && matches!(
                    status,
                    CallStatus::Dialing | CallStatus::Alerting | CallStatus::Active
                )
                && self.stack.current() != Screen::Phone
                && !self.state.external_foreground()
            {
                self.open(Screen::Phone);
            }
        }

        self.watch_second_call();

        // A Bluetooth passkey to confirm needs the pairing screen.
        let passkey = self.state.pairing.bluetooth_passkey.is_some();
        if passkey && !self.seen_passkey && self.stack.current() != Screen::Pairing {
            self.open(Screen::Pairing);
        }
        self.seen_passkey = passkey;

        // The assistant panel opens when a turn starts, and closes again shortly after
        // a turn the user did not open.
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
            && self.assistant.auto
            && done
            && self
                .assistant
                .idle_since
                .is_some_and(|since| now_ms.saturating_sub(since) >= ASSISTANT_LINGER_MS)
        {
            self.close_assistant();
        }
    }

    /// Notices that a waiting call was answered: it is now the current call, and the
    /// call before it is on hold behind it. A waiting call that rings on because the
    /// connected one ended is a single call.
    fn watch_second_call(&mut self) {
        let call = &self.state.call;
        if !matches!(call.status, CallStatus::Active | CallStatus::Held) {
            self.second_call = false;
            self.seen_waiting = None;
            self.seen_party = None;
            return;
        }
        let party = WaitingCall {
            number: call.number.clone(),
            name: call.name.clone(),
        };
        // The phone may report the answered call as connected before it reports the
        // other one as held, so the caller is remembered between the two.
        if let Some(waiting) = &call.waiting {
            self.seen_waiting = Some(waiting.clone());
        } else if let (Some(before), Some(waited)) = (&self.seen_party, &self.seen_waiting)
            && !same_party(before, &party)
            && same_party(waited, &party)
        {
            self.second_call = true;
            self.seen_waiting = None;
        }
        self.seen_party = Some(party);
    }

    /// Whether the shell paints the centre: its own screen, opaque. `false` while
    /// an external window (Waze, Maps, the YouTube window) owns it; the centre is
    /// then transparent whatever overlay is up, so the map stays visible under a
    /// call card, the assistant bar or an arrival banner.
    ///
    /// One exception, as a second line of defence for the video gate: with the
    /// YouTube window in front and video not allowed, the shell takes the centre
    /// and covers the video with its notice, whether or not the daemon hides it.
    pub fn centre_is_ours(&self) -> bool {
        !self.state.external_foreground() || self.state.video_gate_closed()
    }

    /// Whether the window must be at full size (strip mode): the shell paints the
    /// centre, or an overlay has to be drawn over an external app (incoming-call
    /// card, assistant, type-into-app sheet, arrival banner).
    pub fn window_needs_full(&self) -> bool {
        self.centre_is_ours()
            || self.assistant_open
            || ringing_call(&self.state.call).is_some()
            || self.type_sheet.is_some()
            || self.state.arrival.is_some()
            // A warning beside a map must be seen; other news can wait.
            || self
                .state
                .toasts
                .iter()
                .any(|t| t.level != ToastLevel::Info)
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
        let handle = external && self.full_screen();
        if self.external_mode != ExternalMode::Strip
            || (external, handle) == (self.window_external, self.window_handle)
        {
            return;
        }
        (self.window_external, self.window_handle) = (external, handle);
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

    /// Whether the dock makes way for a fullscreen video. It goes [`DOCK_LINGER_MS`]
    /// after the video fills the screen, and a touch where it was brings it back for
    /// as long: the window stays, see-through, to take that touch.
    fn dock_hidden(&mut self, ctx: &egui::Context, now_ms: u64) -> bool {
        let covered = self.window_needs_full()
            || !self.youtube_page_visible()
            || !self.state.video.fullscreen;
        if covered {
            self.dock_until = None;
            return false;
        }
        let touched = ctx.input(|i| i.pointer.any_down() || i.pointer.any_released());
        let until = match self.dock_until {
            Some(until) if !touched => until,
            _ => now_ms + DOCK_LINGER_MS,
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

    /// How long until the screen needs the next redraw.
    fn next_repaint(&self, now_ms: u64) -> Duration {
        let mut wait = IDLE_REPAINT_MS;
        if self.repeat.held_key().is_some() {
            wait = wait.min(KEY_REPEAT_REPAINT_MS);
        }
        if let Some(left) = self.search.debounce_left(now_ms) {
            wait = wait.min(left.max(1));
        }
        let playing = self.stack.current() == Screen::NowPlaying
            && self.state.now_playing.as_ref().is_some_and(|t| t.playing);
        let animating = !self.state.toasts.is_empty()
            || self.state.arrival.is_some()
            || self.assistant_open
            || playing;
        if animating {
            wait = wait.min(ANIMATION_REPAINT_MS);
        }
        if self.opening.is_some() {
            wait = wait.min(ANIMATION_REPAINT_MS);
        }
        if self.home.drifting && self.stack.current() == Screen::Home && self.centre_is_ours() {
            wait = wait.min(background::FRAME_MS);
        }
        if self.stack.current() == Screen::NowPlaying
            && self.centre_is_ours()
            && let Some(soon) = self.music_repaint_ms()
        {
            wait = wait.min(soon);
        }
        if let Some(left) = self.dock_until.and_then(|t| t.checked_sub(now_ms)) {
            wait = wait.min(left.max(1));
        }
        if self.fade.0 != self.fade.1 && now_ms.saturating_sub(self.fade.2) < theme::FADE_MS {
            wait = wait.min(KEY_REPEAT_REPAINT_MS);
        }
        Duration::from_millis(wait)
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
            },
            false,
        )
    })
}

/// Whether two reports are about the same caller. The name can arrive later than the
/// number (phone-book lookup), so it only counts when there is no number.
fn same_party(a: &WaitingCall, b: &WaitingCall) -> bool {
    match (&a.number, &b.number) {
        (Some(a), Some(b)) => a == b,
        (None, None) => a.name == b.name,
        _ => false,
    }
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
        if self.state.ready() && !self.centre_is_ours() {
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

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // The layout is in window pixels: one point is one pixel.
        ctx.set_pixels_per_point(1.0);
        let now = self.now_ms();
        self.pump(now);
        let palette = self.faded_palette(now);
        theme::apply(&ctx, &palette);
        self.covers.receive(&ctx, now);

        // Follow the car's resolution: resize the window when the display changes.
        if let Some((w, h)) = self.display_change() {
            // Shrunk to the dock, the window keeps the dock's width on the new display.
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

        // In strip mode the window is only dock-wide; the layout keeps the full size so
        // the dock width does not feed back into itself.
        let (w, h) = if self.window_external {
            self.full_size()
        } else {
            let size = ui.max_rect().size();
            (size.x.round() as u32, size.y.round() as u32)
        };
        let layout = self.layout(w, h);
        // The YouTube page is always dark, and so is the dock beside it.
        let dock_palette = if self.youtube_page_visible() {
            Palette::DARK
        } else {
            palette
        };
        self.apply_tap_options(&ctx, &layout);

        // Until the daemon has said hello, only the cover is drawn: nothing
        // underneath can be tapped.
        if !self.state.ready() {
            // The cover needs the whole window, also when the link drops while the
            // window is shrunk to the dock.
            self.sync_window_mode(&ctx, false);
            let size_wait = self.hold_window_size(&ctx, now);
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(palette.background))
                .show(ui, |ui| self.draw_connecting(ui, &layout, &palette));
            let idle = Duration::from_millis(IDLE_REPAINT_MS);
            ctx.request_repaint_after(size_wait.map_or(idle, |wait| wait.min(idle)));
            return;
        }

        // Two separate questions: does the window need its full size (an overlay or
        // one of our screens is drawn), and is the centre ours to paint (opaque) or
        // an external app's (transparent, overlays only).
        let ours = self.centre_is_ours();
        let strip = !self.window_needs_full();
        self.sync_window_mode(&ctx, strip);
        let size_wait = self.hold_window_size(&ctx, now);

        // Everything sits inside the usable area (the car's safe area, or the window).
        let mut root = ui.new_child(egui::UiBuilder::new().max_rect(layout.screen()));
        let mut actions: Vec<UiAction> = Vec::new();

        let full = self.full_screen();
        if full != self.dock_away_sent {
            self.dock_away_sent = full;
            self.send(ShellCommand::FullScreen { on: full });
        }
        if !full && !self.dock_hidden(&ctx, now) {
            egui::Panel::left("dock")
                .exact_size(layout.dock_w)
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
                if !ours {
                    // An external app shows through; overlays are drawn below.
                } else if self.state.video_gate_closed() {
                    crate::ui::media::draw_video_hidden(ui.painter(), &layout, &palette);
                } else {
                    self.draw_screen(ui, &layout, &palette, &mut actions, now);
                    self.draw_opening(ui, &layout, &palette, &mut actions, now);
                }
            });

        self.draw_overlays(&mut root, &layout, &palette, &mut actions, now);
        if full {
            self.draw_handle(&root, &layout, &mut actions);
        }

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

/// The navigation app behind a daemon app id, for labels in the dock.
pub fn nav_label(app: &AppId) -> Option<&'static str> {
    app.nav_app().map(NavApp::display_name)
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

    fn launch(app: &mut ShellApp, target: AppId) {
        app.apply(UiAction::Send(ShellCommand::Launch { app: target }));
        app.pump(0);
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
        let has_back =
            |app: &ShellApp| app.dock_items(6).contains(&crate::ui::dock::DockItem::Back);
        assert!(has_back(&app));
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
                app.home.drifting = false;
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
    fn the_bench_size_comes_from_the_flag_then_the_config() {
        let mut config = Config::default();
        config.shell.dev_width = 1000;
        config.shell.dev_height = 0;
        assert_eq!(bench_size(&options(), &config), (1000, 320));
        let flagged = Options::parse_from(["carlink-shell", "--size", "800x480"]).expect("options");
        assert_eq!(bench_size(&flagged, &config), (800, 480));
    }

    #[test]
    fn a_waiting_call_rings_over_an_external_app_and_becomes_a_second_call() {
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::Waze);
        let active = |number: &str, waiting: Option<&str>| {
            ShellEvent::Call(CallState {
                status: CallStatus::Active,
                number: Some(number.into()),
                waiting: waiting.map(|n| WaitingCall {
                    number: Some(n.into()),
                    name: None,
                }),
                ..CallState::default()
            })
        };
        inject(&mut app, active("1", None));
        app.pump(0);
        assert!(!app.window_needs_full());

        inject(&mut app, active("1", Some("2")));
        app.pump(0);
        assert!(app.window_needs_full(), "room for the waiting-call card");
        assert!(!app.centre_is_ours());

        // Rejected: the first call goes on, alone.
        inject(&mut app, active("1", None));
        app.pump(0);
        assert!(!app.second_call && !app.window_needs_full());

        // Answered: the second call is the current one, the first is behind it.
        inject(&mut app, active("1", Some("2")));
        app.pump(0);
        inject(&mut app, active("2", None));
        app.pump(0);
        assert!(app.second_call);
        inject(&mut app, ShellEvent::Call(CallState::default()));
        app.pump(0);
        assert!(!app.second_call);
    }

    /// A connected or ringing call with an optional waiting one, by number.
    fn call_event(status: CallStatus, number: &str, waiting: Option<&str>) -> ShellEvent {
        ShellEvent::Call(CallState {
            status,
            number: Some(number.into()),
            waiting: waiting.map(|n| WaitingCall {
                number: Some(n.into()),
                name: None,
            }),
            ..CallState::default()
        })
    }

    #[test]
    fn a_waiting_call_that_outlives_the_first_is_a_single_call() {
        let mut app = demo();
        app.pump(0);
        for event in [
            call_event(CallStatus::Active, "1", None),
            call_event(CallStatus::Active, "1", Some("2")),
            // The first side hangs up: the waiting call rings on, then is answered.
            call_event(CallStatus::Incoming, "2", None),
            call_event(CallStatus::Active, "2", None),
        ] {
            inject(&mut app, event);
            app.pump(0);
            assert!(!app.second_call);
        }
    }

    #[test]
    fn a_second_call_is_seen_through_the_phones_intermediate_reports() {
        let mut app = demo();
        app.pump(0);
        inject(&mut app, call_event(CallStatus::Active, "1", None));
        app.pump(0);
        inject(&mut app, call_event(CallStatus::Active, "1", Some("2")));
        app.pump(0);
        // Both connected for a moment: the first is still the current one.
        inject(&mut app, call_event(CallStatus::Active, "1", None));
        app.pump(0);
        assert!(!app.second_call);
        // The first is on hold now; the name of the second arrived meanwhile.
        inject(
            &mut app,
            ShellEvent::Call(CallState {
                status: CallStatus::Active,
                number: Some("2".into()),
                name: Some("Sam".into()),
                ..CallState::default()
            }),
        );
        app.pump(0);
        assert!(app.second_call);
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
                Screen::Pairing,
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
                        app.second_call = true;
                        app.state.push_toast(ToastLevel::Error, "x".into(), 0);
                    }
                    let layout = app.layout(w, h);
                    let palette = app.palette();
                    let centre = layout.screen().center();
                    let _ = crate::ui::testing::tap(&layout, centre, |ui, a| {
                        app.draw_dock(ui, &layout, &palette, a);
                        app.draw_screen(ui, &layout, &palette, a, 0);
                        app.draw_overlays(ui, &layout, &palette, a, 0);
                        app.draw_connecting(ui, &layout, &palette);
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

        // A steering-wheel voice turn: the panel opens by itself.
        inject(
            &mut app,
            ShellEvent::Assistant(AssistantUiState {
                phase: AssistantPhase::Listening,
                ..AssistantUiState::default()
            }),
        );
        app.pump(0);
        assert!(app.assistant_open);
        assert!(app.window_needs_full() && !app.centre_is_ours());
        inject(&mut app, ShellEvent::Assistant(AssistantUiState::default()));
        app.pump(10);
        app.pump(10 + ASSISTANT_LINGER_MS);
        assert!(!app.window_needs_full());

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
        app.opening = Some(Opening {
            app: AppId::Waze,
            from: None,
            since: 0,
            screen: Screen::Home,
            failures: 0,
        });
        app.open(Screen::Phone);
        assert!(app.opening.is_none() && app.sent.contains(&ShellCommand::GoHome));
    }

    #[test]
    fn the_dock_can_be_put_away_and_brought_back() {
        let mut app = demo();
        app.pump(0);
        let dock = app.layout(1920, 720).dock_w;
        app.apply(UiAction::FullScreen(true));
        assert!(!app.full_screen(), "the launcher keeps its dock");
        launch(&mut app, AppId::Waze);
        app.apply(UiAction::FullScreen(true));
        assert!(app.full_screen() && !app.window_needs_full());
        let handle = app.small_size();
        assert!(handle.x < dock && handle.x >= 48.0 && handle.y < 200.0);
        app.apply(UiAction::FullScreen(false));
        assert!(!app.full_screen() && app.small_size().y > 400.0);

        app.apply(UiAction::FullScreen(true));
        app.apply(UiAction::Home);
        app.open(Screen::Phone);
        assert!(!app.full_screen(), "Home brings the dock back for good");
        app.apply(UiAction::FullScreen(true));
        assert!(app.full_screen(), "our own screens can have it all");
    }

    #[test]
    fn the_dock_makes_way_for_a_fullscreen_video() {
        let ctx = egui::Context::default();
        let mut app = demo();
        app.pump(0);
        launch(&mut app, AppId::YouTube);
        assert!(!app.dock_hidden(&ctx, 60_000), "a page beside the dock");

        app.state.video.fullscreen = true;
        assert!(!app.dock_hidden(&ctx, 60_000), "it stays for a moment");
        assert!(!app.dock_hidden(&ctx, 60_000 + DOCK_LINGER_MS - 1));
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

        // A call needs the window, and then nothing of ours is hidden.
        app.type_sheet = Some(String::new());
        assert!(!app.dock_hidden(&egui::Context::default(), 500_000));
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
    fn the_dock_offers_search_next_to_the_map() {
        let mut app = demo();
        app.pump(0);
        let has_search = |app: &ShellApp| {
            app.dock_items(6)
                .contains(&crate::ui::dock::DockItem::App(AppId::Search))
        };
        assert!(has_search(&app), "pinned from the start");
        let settings = app.state.settings.as_mut().expect("settings");
        settings.look.home.pins.clear();
        assert!(!has_search(&app), "not on the launcher");
        launch(&mut app, AppId::Waze);
        assert!(has_search(&app));
        // One tap: the search screen opens (the launcher comes back under it).
        app.apply(UiAction::Open(Screen::Search));
        app.pump(0);
        assert_eq!(app.stack.current(), Screen::Search);
        assert!(app.sent.contains(&ShellCommand::GetRecents));
        // While guidance runs it stays, whatever is in front.
        app.state.nav.navigating = true;
        assert!(has_search(&app));
        // YouTube in front without guidance: no search button.
        app.state.nav.navigating = false;
        launch(&mut app, AppId::YouTube);
        assert!(!has_search(&app));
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
    fn the_keyboard_button_knows_a_password_field() {
        use crate::dictation::Target;
        let mut app = demo();
        app.pump(0);
        app.state.foreground = Some(AppId::Browser);
        // No field is known: it can be a password, so there is no microphone.
        app.apply(UiAction::TypeSheet(true));
        assert_eq!(app.sheet_field, None);
        assert!(!app.sheet_takes_speech());
        app.apply(UiAction::Dictate);
        assert!(!app.mic_on(Target::Sheet));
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
        app.apply(UiAction::Dictate);
        assert!(!app.mic_on(Target::Sheet));

        // Elsewhere speech is welcome.
        app.apply(UiAction::TypeSheet(false));
        app.state.foreground = Some(AppId::Waze);
        app.apply(UiAction::Dictate);
        assert!(app.mic_on(Target::Sheet));
    }

    #[test]
    fn the_first_colours_are_there_at_once_and_the_next_ones_fade_in() {
        for first in [true, false] {
            let mut app = demo();
            app.pump(0);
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
    fn repaints_slow_down_when_nothing_moves() {
        let app = demo();
        assert_eq!(app.next_repaint(0), Duration::from_millis(IDLE_REPAINT_MS));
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
