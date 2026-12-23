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
use carlink_core::ipc::{CallCommand, DestinationInput, MusicCommand, VideoCommand};
use carlink_core::vehicle::MotionState;
use carlink_core::{
    AppId, AssistantPhase, CallStatus, NavAction, NavApp, NavDelivery, NavOutcome, Place,
    ServiceError, ShellCommand, ToastLevel,
};

use crate::args::{ExternalMode, Options};
use crate::demo::FakeDaemon;
use crate::inbox::{self, SharedInbox};
use crate::ipc_client::{self, Wake};
use crate::keyboard::{KeyRepeat, Keyboard};
use crate::layout::{Layout, TAP_MAX_S};
use crate::screen::{Screen, ScreenStack};
use crate::search::SearchModel;
use crate::state::{Gates, ShellInput, ShellState};
use crate::theme::{self, Palette};

/// Interval of the demo daemon's clock.
const DEMO_TICK: Duration = Duration::from_secs(1);
/// How long the assistant panel stays after a turn the user did not open, ms.
pub const ASSISTANT_LINGER_MS: u64 = 4_000;
/// Redraw interval when nothing changes but the clock, ms.
const IDLE_REPAINT_MS: u64 = 1_000;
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
    /// Open (`true`) or close the assistant overlay.
    Assistant(bool),
    /// Answer the arrival banner: Go (`true`) or Dismiss (`false`).
    ResolveArrival {
        /// `true` to navigate there.
        accept: bool,
    },
    /// Open (`true`) or close the type-into-app sheet.
    TypeSheet(bool),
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
    pub(crate) music_search: bool,
    /// Text for the type-into-app sheet, while it is open.
    pub(crate) type_sheet: Option<String>,
    /// Places of an ambiguous navigation, to pick from on the search screen.
    pub(crate) nav_choices: Vec<Place>,
    pub(crate) list_offset: usize,
    pub(crate) started: Instant,
    external_mode: ExternalMode,
    /// Strip mode: the window is currently shrunk to the dock.
    window_external: bool,
    /// The fullscreen request of `--fullscreen`, sent once.
    fullscreen: bool,
    fullscreen_pending: bool,
    last_screen_sent: Option<Screen>,
    last_display: Option<(u32, u32)>,
    seen_foreground: Option<AppId>,
    seen_call: CallStatus,
    /// `state.hello_count` as of the last pump.
    seen_hello_count: u64,
    /// When the current connection's `Hello` was seen, ms.
    hello_at_ms: u64,
    seen_passkey: bool,
    /// `--tap-slop-px`, when given.
    tap_slop_px: Option<f32>,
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
        let bench = options
            .size
            .unwrap_or((config.shell.dev_width, config.shell.dev_height));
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
            music_search: false,
            type_sheet: None,
            nav_choices: Vec::new(),
            list_offset: 0,
            started: Instant::now(),
            external_mode: options.external_mode,
            window_external: false,
            fullscreen: options.fullscreen,
            fullscreen_pending: options.fullscreen,
            last_screen_sent: None,
            last_display: None,
            seen_foreground: None,
            seen_call: CallStatus::Idle,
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
        let (mm, safe) = match &self.state.display {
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

    /// The window size we want: the car's display once known, else the bench size.
    fn full_size(&self) -> (u32, u32) {
        match self.state.display {
            Some(display) => (display.width_px, display.height_px),
            None => self.bench,
        }
    }

    /// The colours for the current theme choice and car night mode.
    pub fn palette(&self) -> Palette {
        Palette::select(self.config.shell.theme, self.state.night)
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
        }
        if screen == Screen::Search {
            self.begin_search();
        }
        self.entry_commands(screen);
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
            Screen::Settings => self.send(ShellCommand::GetSettings),
            Screen::Home | Screen::NowPlaying | Screen::Video | Screen::Pairing => {}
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

    /// Carries out one user action.
    pub fn apply(&mut self, action: UiAction) {
        match action {
            UiAction::Send(command) => self.send(command),
            UiAction::Open(screen) => self.open(screen),
            UiAction::Back => {
                if self.assistant_open {
                    self.stop_assistant_turn();
                    self.close_assistant();
                } else {
                    if self.state.external_foreground() {
                        self.leave_external();
                    }
                    self.stack.back();
                }
                self.list_offset = 0;
            }
            UiAction::Home => {
                self.stop_assistant_turn();
                self.close_assistant();
                self.type_sheet = None;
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
                self.type_sheet = open.then(String::new);
            }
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
    fn pump(&mut self, now_ms: u64) {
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
        self.state.prune_toasts(now_ms);
        // An arrival whose countdown ran out is dropped without an answer.
        if self.state.arrival.is_some() && self.state.arrival_remaining_s(now_ms).is_none() {
            self.state.arrival = None;
        }
        self.watch_state(now_ms);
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
            }
        }

        // The daemon brought an app to the front: a shell app opens its screen, the
        // assistant opens its panel, an external app is shown by the window itself.
        let foreground = self.state.foreground.clone();
        if foreground != self.seen_foreground {
            self.seen_foreground = foreground.clone();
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
            || self.state.call.status == CallStatus::Incoming
            || self.type_sheet.is_some()
            || self.state.arrival.is_some()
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
            let (w, height) = self.full_size();
            let dock = self.layout(w, height).dock_w;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                dock,
                height as f32,
            )));
            tracing::info!(dock_px = dock, "window mode: strip (external app in front)");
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
        Duration::from_millis(wait)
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

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // The layout is in window pixels: one point is one pixel.
        ctx.set_pixels_per_point(1.0);
        let now = self.now_ms();
        theme::apply(&ctx, &self.palette());
        self.pump(now);

        // Follow the car's resolution: resize the window when the display changes.
        let display = self.state.display.map(|d| (d.width_px, d.height_px));
        if display != self.last_display {
            self.last_display = display;
            if let Some(d) = self.state.display {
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
                let strip_now = self.external_mode == ExternalMode::Strip && self.window_external;
                if !strip_now {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                        d.width_px as f32,
                        d.height_px as f32,
                    )));
                }
            }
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
        let palette = self.palette();
        self.apply_tap_options(&ctx, &layout);

        // Until the daemon has said hello, only the cover is drawn: nothing
        // underneath can be tapped.
        if !self.state.ready() {
            // The cover needs the whole window, also when the link drops while the
            // window is shrunk to the dock.
            self.sync_window_mode(&ctx, false);
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(palette.background))
                .show(ui, |ui| self.draw_connecting(ui, &layout, &palette));
            ctx.request_repaint_after(Duration::from_millis(IDLE_REPAINT_MS));
            return;
        }

        // Two separate questions: does the window need its full size (an overlay or
        // one of our screens is drawn), and is the centre ours to paint (opaque) or
        // an external app's (transparent, overlays only).
        let ours = self.centre_is_ours();
        let strip = !self.window_needs_full();
        self.sync_window_mode(&ctx, strip);

        // Everything sits inside the usable area (the car's safe area, or the window).
        let mut root = ui.new_child(egui::UiBuilder::new().max_rect(layout.screen()));
        let mut actions: Vec<UiAction> = Vec::new();

        egui::Panel::left("dock")
            .exact_size(layout.dock_w)
            .frame(egui::Frame::NONE.fill(palette.dock))
            .show(&mut root, |ui| {
                self.draw_dock(ui, &layout, &palette, &mut actions);
            });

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
                }
            });

        self.draw_overlays(&mut root, &layout, &palette, &mut actions, now);

        for action in actions {
            self.apply(action);
        }
        ctx.request_repaint_after(self.next_repaint(now));
    }
}

/// Builds the application in demo mode: the fake daemon reports a display of the
/// bench size, so the layout is the one a car of that size would get.
pub fn demo_app(options: &Options, config: Arc<Config>) -> ShellApp {
    let bench = options
        .size
        .unwrap_or((config.shell.dev_width, config.shell.dev_height));
    let display = carlink_core::DisplayInfo::new(bench.0, bench.1, 30);
    ShellApp::new(options, config, ShellApp::demo_transport(display))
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
    use carlink_core::media::DisplayInfo;
    use carlink_core::{AssistantUiState, CallState, Destination, DestinationSource, ShellEvent};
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
            app.dock_buttons()
                .contains(&(crate::icons::IconKind::Search, Some(Screen::Search)))
        };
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
