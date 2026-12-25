//! Everything the screens draw, built only from [`ShellEvent`]s.
//!
//! The daemon sends state snapshots and replays them after `Hello`, so applying
//! events in order is enough: a restarted shell needs no history. Answers to
//! requests carry a `request_id`; the screen that asked decides whether an answer
//! is still wanted (see `search::SearchModel`).

use std::collections::VecDeque;
use std::sync::Arc;

use carlink_core::ipc::{PairingState, SettingsSnapshot};
use carlink_core::nav::Guidance;
use carlink_core::vehicle::{MotionState, VehicleState};
use carlink_core::{
    AppId, AppInfo, AssistantUiState, CallState, CallStatus, Contact, Destination, DictationPhase,
    DictationState, DisplayInfo, LinkStatus, MusicItem, MusicPage, NavOutcome, NavStatus,
    NowPlaying, Place, PlaceSuggestion, ServiceError, ShellEvent, SpotifyStatus, TextField,
    ToastLevel, VideoItem, VideoStatus,
};

/// Toasts stay this long, ms.
pub const TOAST_TTL_MS: u64 = (crate::sizes::card::MESSAGE_S * 1_000.0) as u64;
/// At most this many toasts are kept.
pub const MAX_TOASTS: usize = 4;

/// What the transport thread (or the demo daemon) hands to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum ShellInput {
    /// The TCP connection to the daemon is up.
    Connected,
    /// The connection dropped; the reason is for the log.
    Disconnected(String),
    /// A message from the daemon.
    Event(Box<ShellEvent>),
}

/// A short message on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// Severity.
    pub level: ToastLevel,
    /// Text.
    pub text: String,
    /// Monotonic time it was shown, ms.
    pub at_ms: u64,
}

/// A destination sent from the phone, waiting for Go or Dismiss.
#[derive(Debug, Clone, PartialEq)]
pub struct Arrival {
    /// The destination.
    pub destination: Destination,
    /// Seconds the banner stays, from the daemon.
    pub timeout_s: u32,
    /// Monotonic time it arrived, ms.
    pub at_ms: u64,
    /// It is the route of the last drive, not a new destination.
    pub again: bool,
}

/// Motion gates as the daemon last reported them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gates {
    /// The on-screen keyboard may be used.
    pub keyboard_allowed: bool,
    /// Video may be shown.
    pub video_allowed: bool,
}

impl Default for Gates {
    /// The owner's default: nothing is locked out until the daemon says so.
    fn default() -> Self {
        Self {
            keyboard_allowed: true,
            video_allowed: true,
        }
    }
}

/// Request ids of the newest request per list, until its answer comes. An answer is kept only when its id
/// is the one expected, so a late answer to an older request cannot overwrite a
/// newer list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Expected {
    /// Fuel stops.
    pub places: Option<u64>,
    /// Spotify search.
    pub music: Option<u64>,
    /// YouTube search.
    pub videos: Option<u64>,
    /// Contacts search.
    pub contacts: Option<u64>,
}

/// Pages of the music screen that are kept.
const MAX_PAGES: usize = 24;

/// Calls remembered for the phone screen.
const RECENT_CALLS: usize = 20;

/// A call of this drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentCall {
    /// Who, when known.
    pub name: Option<String>,
    /// The number, when known.
    pub number: Option<String>,
    /// They called.
    pub incoming: bool,
    /// Nobody answered.
    pub missed: bool,
    /// When it began, Unix milliseconds.
    pub at_unix_ms: u64,
}

/// The complete view state.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellState {
    /// The IPC connection is up.
    pub connected: bool,
    /// The daemon sent its `Hello` on this connection.
    pub hello: bool,
    /// How many `Hello`s arrived since the shell started. A reconnect that is
    /// drained in one go (disconnect, connect and hello between two frames) still
    /// changes this, where `hello` alone would look unchanged.
    pub hello_count: u64,
    /// `launch` commands that failed.
    pub launch_failures: u64,
    /// The daemon sent a `Foreground` on this connection (its replay after `Hello`).
    pub foreground_known: bool,
    /// Why the link last went down, for the "connecting" cover. Cleared by `Hello`.
    pub last_disconnect: Option<String>,
    /// Link to the car.
    pub link: LinkStatus,
    /// The car's screen, once a session has negotiated one.
    pub display: Option<DisplayInfo>,
    /// Night mode from the car; night until it has sent one.
    pub night: bool,
    /// Vehicle data.
    pub vehicle: VehicleState,
    /// Motion state the daemon computed.
    pub motion: MotionState,
    /// Motion gates.
    pub gates: Gates,
    /// Launcher entries from the daemon (empty before the first list).
    pub apps: Vec<AppInfo>,
    /// The app that owns the screen; `None` means our launcher.
    pub foreground: Option<AppId>,
    /// Latest autocomplete answer, taken by the search screen.
    pub suggestions: Option<(u64, Vec<PlaceSuggestion>)>,
    /// A fuel-stop list that came and was not taken yet. It can be empty.
    pub places: Option<Vec<Place>>,
    /// Latest navigation answer, taken by the screen that asked.
    pub nav_answer: Option<(u64, Result<NavOutcome, ServiceError>)>,
    /// Navigation status.
    pub nav: NavStatus,
    /// The next turn, already counted down by the daemon; `None` when it is not known.
    pub turns: Option<Guidance>,
    /// Recent destinations, newest first.
    pub recents: Vec<Destination>,
    /// A destination sent from the phone, if any.
    pub arrival: Option<Arrival>,
    /// An app to open as if it was tapped, until the shell has done so.
    pub open_again: Option<AppId>,
    /// Now playing.
    pub now_playing: Option<NowPlaying>,
    /// Latest Spotify search results.
    pub music_results: Vec<MusicItem>,
    /// Pages of the music screen by URI, the newest last.
    music_pages: Vec<(String, Result<Arc<MusicPage>, String>)>,
    /// Pages on their way: request, URI, and when it was asked for.
    pages_asked: Vec<(u64, String, u64)>,
    /// Covers that arrived and were not taken yet: address and file.
    pub pictures: Vec<(String, Option<String>)>,
    /// YouTube player status.
    pub video: VideoStatus,
    /// The text field the user tapped on the sign-in page.
    pub sign_in_field: Option<TextField>,
    /// Latest YouTube search results.
    pub video_results: Vec<VideoItem>,
    /// The newest search was answered without a video.
    pub no_videos: bool,
    /// Phone and call state.
    pub call: CallState,
    /// Calls that rang and stopped without an answer since the phone was looked at.
    pub missed_calls: u32,
    /// The call that rings was declined here.
    pub declined: bool,
    /// The calls since the shell started, newest first.
    pub recent_calls: VecDeque<RecentCall>,
    /// Latest contact search results.
    pub contacts: Vec<Contact>,
    /// The newest search was answered without a contact.
    pub no_contacts: bool,
    /// Assistant overlay state.
    pub assistant: AssistantUiState,
    /// Speech for a text field.
    pub dictation: DictationState,
    /// Dictations seen starting. One that starts and ends between two frames
    /// still changes this.
    pub dictations: u64,
    /// Spotify sign-ins.
    pub spotify: SpotifyStatus,
    /// Pairing state.
    pub pairing: PairingState,
    /// Settings summary; `None` until the daemon has sent one.
    pub settings: Option<SettingsSnapshot>,
    /// Request ids the list answers must match.
    pub expected: Expected,
    /// Toasts, oldest first.
    pub toasts: VecDeque<Toast>,
}

impl Default for ShellState {
    fn default() -> Self {
        Self {
            connected: false,
            hello: false,
            hello_count: 0,
            launch_failures: 0,
            foreground_known: false,
            last_disconnect: None,
            link: LinkStatus::default(),
            display: None,
            night: true,
            vehicle: VehicleState::default(),
            motion: MotionState::Unknown,
            gates: Gates::default(),
            apps: Vec::new(),
            foreground: None,
            suggestions: None,
            places: None,
            nav_answer: None,
            nav: NavStatus::default(),
            turns: None,
            recents: Vec::new(),
            arrival: None,
            open_again: None,
            now_playing: None,
            music_results: Vec::new(),
            music_pages: Vec::new(),
            pages_asked: Vec::new(),
            pictures: Vec::new(),
            video: VideoStatus::default(),
            sign_in_field: None,
            video_results: Vec::new(),
            no_videos: false,
            call: CallState::default(),
            missed_calls: 0,
            recent_calls: VecDeque::new(),
            declined: false,
            contacts: Vec::new(),
            no_contacts: false,
            assistant: AssistantUiState::default(),
            dictation: DictationState::default(),
            dictations: 0,
            spotify: SpotifyStatus::default(),
            pairing: PairingState::default(),
            settings: None,
            expected: Expected::default(),
            toasts: VecDeque::new(),
        }
    }
}

impl ShellState {
    /// A fresh state (nothing known yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one input. `now_ms` is the shell's monotonic clock.
    pub fn apply(&mut self, input: ShellInput, now_ms: u64) {
        match input {
            ShellInput::Connected => {
                self.connected = true;
                self.hello = false;
                self.foreground_known = false;
            }
            ShellInput::Disconnected(reason) => {
                self.pages_asked.clear();
                self.expected.music = None;
                self.connected = false;
                self.hello = false;
                self.foreground = None;
                self.foreground_known = false;
                // The car-link status came from the daemon that is now gone; the
                // next one replays its own.
                self.link = LinkStatus::default();
                // Events and answers are not replayed: a new daemon does not know
                // this arrival, nor the requests the old one was working on.
                self.arrival = None;
                // Nobody counts it down any more.
                self.turns = None;
                self.suggestions = None;
                self.nav_answer = None;
                self.dictation = DictationState::default();
                // What had the focus on a page may have lost it meanwhile.
                self.sign_in_field = None;
                self.last_disconnect = Some(reason);
            }
            ShellInput::Event(event) => self.apply_event(*event, now_ms),
        }
    }

    fn apply_event(&mut self, event: ShellEvent, now_ms: u64) {
        match event {
            // The protocol version is checked by the transport before events flow.
            ShellEvent::Hello { .. } => {
                self.hello = true;
                self.hello_count = self.hello_count.wrapping_add(1);
                self.last_disconnect = None;
            }
            ShellEvent::Link(status) => self.link = status,
            ShellEvent::Display { display } => self.display = Some(display),
            ShellEvent::NightMode { night } => self.night = night,
            ShellEvent::Vehicle { state, motion } => {
                self.vehicle = *state;
                self.motion = motion;
            }
            ShellEvent::Gates {
                keyboard_allowed,
                video_allowed,
            } => {
                self.gates = Gates {
                    keyboard_allowed,
                    video_allowed,
                };
            }
            ShellEvent::Apps { apps } => self.apps = apps,
            ShellEvent::Foreground { app } => {
                self.foreground = if app == AppId::Home { None } else { Some(app) };
                self.foreground_known = true;
            }
            ShellEvent::Suggestions { request_id, items } => {
                self.suggestions = Some((request_id, items));
            }
            ShellEvent::Places { request_id, items } => {
                if self.expected.places == Some(request_id) {
                    self.expected.places = None;
                    self.places = Some(items);
                }
            }
            ShellEvent::NavResult { request_id, result } => {
                self.nav_answer = Some((request_id, result));
            }
            ShellEvent::Nav(status) => {
                if status.navigating && self.arrival.as_ref().is_some_and(|a| a.again) {
                    self.arrival = None;
                }
                self.nav = status;
            }
            ShellEvent::Turns { guidance } => self.turns = guidance,
            ShellEvent::OpenAgain { app } => self.open_again = Some(app),
            ShellEvent::Recents { items } => self.recents = items,
            ShellEvent::Arrival {
                destination,
                timeout_s,
            } => {
                self.arrival = Some(Arrival {
                    destination,
                    timeout_s,
                    at_ms: now_ms,
                    again: false,
                });
            }
            ShellEvent::ContinueRoute {
                destination,
                timeout_s,
            } => {
                self.arrival = Some(Arrival {
                    destination,
                    timeout_s,
                    at_ms: now_ms,
                    again: true,
                });
            }
            ShellEvent::NowPlaying { now } => self.now_playing = now,
            ShellEvent::MusicResults { request_id, items } => {
                if self.expected.music == Some(request_id) {
                    self.expected.music = None;
                    self.music_results = items;
                }
            }
            ShellEvent::MusicPage { request_id, result } => {
                self.on_music_page(request_id, result);
            }
            ShellEvent::Picture { url, data } => self.pictures.push((url, data)),
            ShellEvent::Video(status) => self.video = status,
            ShellEvent::SignInField { field } => self.sign_in_field = field,
            ShellEvent::VideoResults { request_id, items } => {
                if self.expected.videos == Some(request_id) {
                    self.expected.videos = None;
                    self.no_videos = items.is_empty();
                    self.video_results = items;
                }
            }
            ShellEvent::Call(call) => self.on_call(call),
            ShellEvent::Contacts { request_id, items } => {
                if self.expected.contacts == Some(request_id) {
                    self.expected.contacts = None;
                    self.no_contacts = items.is_empty();
                    self.contacts = items;
                }
            }
            ShellEvent::Assistant(state) => self.assistant = state,
            ShellEvent::Dictation(state) => {
                if self.dictation.phase == DictationPhase::Idle
                    && state.phase != DictationPhase::Idle
                {
                    self.dictations = self.dictations.wrapping_add(1);
                }
                self.dictation = state;
            }
            ShellEvent::Spotify(status) => self.spotify = status,
            ShellEvent::Pairing(state) => self.pairing = state,
            ShellEvent::Settings(snapshot) => self.settings = Some(snapshot),
            ShellEvent::Toast { level, text } => self.push_toast(level, text, now_ms),
            ShellEvent::CommandFailed { command, error } => {
                self.launch_failures += u64::from(command == "launch");
                tracing::warn!(command, error = error.message(), "a command failed");
                self.push_toast(ToastLevel::Error, sentence(error.message()), now_ms);
            }
            ShellEvent::Pong => {}
        }
    }

    fn on_call(&mut self, call: CallState) {
        let missed = self.call.status == CallStatus::Incoming
            && call.status == CallStatus::Idle
            && call.phone_connected
            && !self.declined;
        self.missed_calls = self.missed_calls.saturating_add(u32::from(missed));
        if self.call.status != CallStatus::Incoming {
            self.declined = false;
        }
        if self.call.status == CallStatus::Idle && call.status != CallStatus::Idle {
            self.recent_calls.truncate(RECENT_CALLS - 1);
            self.recent_calls.push_front(RecentCall {
                name: None,
                number: None,
                incoming: call.incoming || call.status == CallStatus::Incoming,
                missed: false,
                at_unix_ms: crate::app::unix_ms(),
            });
        }
        if let Some(last) = self.recent_calls.front_mut() {
            last.missed |= missed;
            // Who it is can come a little later; a second call is another one.
            if call.status != CallStatus::Idle {
                last.name = last.name.take().or_else(|| call.name.clone());
                last.number = last.number.take().or_else(|| call.number.clone());
            }
        }
        self.call = call;
    }

    /// The page at `uri`, or why there is none; `None` while it is not known.
    pub fn music_page(&self, uri: &str) -> Option<&Result<Arc<MusicPage>, String>> {
        self.music_pages
            .iter()
            .find(|(known, _)| known == uri)
            .map(|(_, page)| page)
    }

    /// The page at `uri` was asked for no longer than `wait_ms` ago.
    pub fn page_pending(&self, uri: &str, now_ms: u64, wait_ms: u64) -> bool {
        self.pages_asked
            .iter()
            .any(|(_, asked, at)| asked == uri && now_ms.saturating_sub(*at) < wait_ms)
    }

    /// Notes a request for a page.
    pub fn expect_music_page(&mut self, request_id: u64, uri: &str, now_ms: u64) {
        self.pages_asked.retain(|(_, asked, _)| asked != uri);
        self.pages_asked.push((request_id, uri.to_owned(), now_ms));
        // An error is no reason to show it again while the next answer is due.
        self.music_pages
            .retain(|(known, p)| known != uri || p.is_ok());
    }

    /// Drops a page, so that it is loading again.
    pub fn forget_music_page(&mut self, uri: &str) {
        self.music_pages.retain(|(known, _)| known != uri);
    }

    fn on_music_page(&mut self, request_id: u64, result: Result<Box<MusicPage>, ServiceError>) {
        let Some(at) = self
            .pages_asked
            .iter()
            .position(|(id, ..)| *id == request_id)
        else {
            return;
        };
        let (_, uri, _) = self.pages_asked.remove(at);
        let page = match result {
            Ok(page) => Ok(Arc::from(page)),
            // An old page is better than none.
            Err(_) if self.music_page(&uri).is_some() => return,
            Err(e) => Err(sentence(e.message())),
        };
        self.forget_music_page(&uri);
        if self.music_pages.len() >= MAX_PAGES {
            drop(self.music_pages.remove(0));
        }
        self.music_pages.push((uri, page));
    }

    /// Adds a toast, dropping the oldest when full.
    pub fn push_toast(&mut self, level: ToastLevel, text: String, now_ms: u64) {
        if self.toasts.len() >= MAX_TOASTS {
            self.toasts.pop_front();
        }
        self.toasts.push_back(Toast {
            level,
            text,
            at_ms: now_ms,
        });
    }

    /// Removes toasts older than [`TOAST_TTL_MS`].
    pub fn prune_toasts(&mut self, now_ms: u64) {
        while let Some(front) = self.toasts.front() {
            if now_ms.saturating_sub(front.at_ms) >= TOAST_TTL_MS {
                self.toasts.pop_front();
            } else {
                break;
            }
        }
    }

    /// Removes the toast at `index` (as in [`Self::toasts`], oldest first) when the
    /// user taps it. An index past the end does nothing.
    pub fn dismiss_toast(&mut self, index: usize) {
        let _ = self.toasts.remove(index);
    }

    /// The daemon link is up and the daemon has said `Hello` on it.
    pub fn ready(&self) -> bool {
        self.connected && self.hello
    }

    /// `true` while the external YouTube window is in front but the motion gate
    /// forbids video: the shell covers it with its own notice.
    pub fn video_gate_closed(&self) -> bool {
        self.foreground == Some(AppId::YouTube) && !self.gates.video_allowed
    }

    /// Takes the latest autocomplete answer, if one arrived since the last call.
    pub fn take_suggestions(&mut self) -> Option<(u64, Vec<PlaceSuggestion>)> {
        self.suggestions.take()
    }

    /// Takes the latest navigation answer, if one arrived since the last call.
    pub fn take_nav_answer(&mut self) -> Option<(u64, Result<NavOutcome, ServiceError>)> {
        self.nav_answer.take()
    }

    /// Seconds left on the arrival banner, `None` when there is none or it expired.
    pub fn arrival_remaining_s(&self, now_ms: u64) -> Option<u32> {
        let arrival = self.arrival.as_ref()?;
        let elapsed_s = now_ms.saturating_sub(arrival.at_ms) / 1000;
        let left = u64::from(arrival.timeout_s).checked_sub(elapsed_s)?;
        (left > 0).then_some(left as u32)
    }

    /// The app that owns the screen (`Home` when the launcher is showing).
    pub fn foreground_app(&self) -> AppId {
        self.foreground.clone().unwrap_or(AppId::Home)
    }

    /// `true` when an external window (Waze, Maps, Chromium) owns the screen, so the
    /// shell draws only its dock and lets that window show through.
    pub fn external_foreground(&self) -> bool {
        self.foreground
            .as_ref()
            .is_some_and(|app| !app.is_shell_screen() && *app != AppId::Home)
    }

    /// Playback position of the now-playing record, ms, extrapolated with the
    /// wall clock (`unix_now_ms`) while playing.
    pub fn now_position_ms(&self, unix_now_ms: u64) -> Option<u64> {
        let np = self.now_playing.as_ref()?;
        let base = np.position_ms?;
        if np.playing && np.updated_unix_ms > 0 {
            let elapsed = unix_now_ms.saturating_sub(np.updated_unix_ms);
            let total = base.saturating_add(elapsed);
            Some(np.duration_ms.map_or(total, |d| total.min(d)))
        } else {
            Some(base)
        }
    }

    /// Phone is in a call of any kind.
    pub fn in_call(&self) -> bool {
        self.call.status.is_in_call()
    }
}

/// The text with a capital at its start, as it is shown on its own.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::{DestinationSource, GeoPoint, NavApp, NavDelivery};

    fn event(e: ShellEvent) -> ShellInput {
        ShellInput::Event(Box::new(e))
    }

    #[test]
    fn a_call_that_stops_ringing_was_missed_unless_it_was_declined() {
        let call = |status, phone_connected| {
            event(ShellEvent::Call(CallState {
                status,
                phone_connected,
                ..CallState::default()
            }))
        };
        for (end, phone, declined, missed) in [
            (CallStatus::Idle, true, false, 1),
            (CallStatus::Idle, true, true, 0),
            (CallStatus::Idle, false, false, 0),
            (CallStatus::Active, true, false, 0),
        ] {
            let mut s = ShellState::new();
            s.apply(call(CallStatus::Incoming, true), 0);
            s.declined = declined;
            s.apply(call(end, phone), 0);
            assert_eq!(s.missed_calls, missed, "{end:?} {phone} {declined}");
            assert_eq!(s.recent_calls.len(), 1);
            assert_eq!(s.recent_calls[0].missed, missed == 1);
            // The next one is another call.
            s.apply(call(CallStatus::Idle, true), 0);
            s.apply(call(CallStatus::Incoming, true), 0);
            s.apply(call(CallStatus::Idle, true), 0);
            assert_eq!(s.missed_calls, missed + 1);
        }
    }

    #[test]
    fn connection_flags() {
        let mut s = ShellState::new();
        assert!(!s.connected);
        assert!(s.night, "dark until the car says otherwise");
        s.apply(ShellInput::Connected, 0);
        assert!(s.connected);
        s.apply(event(ShellEvent::Hello { version: 1 }), 0);
        assert!(s.hello);
        s.apply(
            event(ShellEvent::Arrival {
                destination: Destination::from_query("coffee", DestinationSource::Shortcut),
                timeout_s: 20,
            }),
            0,
        );
        s.apply(
            event(ShellEvent::Suggestions {
                request_id: 1,
                items: vec![],
            }),
            0,
        );
        s.apply(
            event(ShellEvent::NavResult {
                request_id: 2,
                result: Err(ServiceError::unavailable("starting")),
            }),
            0,
        );
        assert!(s.arrival.is_some() && s.suggestions.is_some() && s.nav_answer.is_some());
        let guidance = Some(Guidance::default());
        s.apply(event(ShellEvent::Turns { guidance }), 0);
        assert!(s.turns.is_some());
        s.apply(ShellInput::Disconnected("eof".into()), 0);
        assert!(s.turns.is_none(), "a turn that nobody counts down");
        assert!(!s.connected && !s.hello);
        assert!(s.arrival.is_none(), "a new daemon does not know this id");
        assert!(s.suggestions.is_none() && s.nav_answer.is_none());
    }

    #[test]
    fn spotify_status_is_kept() {
        let mut s = ShellState::new();
        let status = SpotifyStatus {
            web_api: carlink_core::SignInState::SignedIn,
            ..SpotifyStatus::default()
        };
        s.apply(event(ShellEvent::Spotify(status.clone())), 0);
        assert_eq!(s.spotify, status);
    }

    #[test]
    fn hellos_are_counted_and_the_disconnect_reason_is_kept() {
        let mut s = ShellState::new();
        assert_eq!(s.last_disconnect, None);
        s.apply(ShellInput::Connected, 0);
        s.apply(event(ShellEvent::Hello { version: 1 }), 0);
        assert_eq!(s.hello_count, 1);
        assert!(s.ready());
        s.apply(
            ShellInput::Disconnected("carlinkd speaks protocol 9, shell speaks 1".into()),
            0,
        );
        assert!(!s.ready());
        assert_eq!(
            s.last_disconnect.as_deref(),
            Some("carlinkd speaks protocol 9, shell speaks 1")
        );
        // The reason stays while the next attempt is under way.
        s.apply(ShellInput::Connected, 0);
        assert!(s.last_disconnect.is_some());
        assert!(!s.ready(), "connected, but no hello yet");
        // A session that gets its hello clears it.
        s.apply(event(ShellEvent::Hello { version: 1 }), 0);
        assert_eq!(s.last_disconnect, None);
        assert_eq!(s.hello_count, 2);
    }

    #[test]
    fn the_foreground_replay_is_tracked_per_connection() {
        let mut s = ShellState::new();
        s.apply(ShellInput::Connected, 0);
        assert!(!s.foreground_known);
        s.apply(event(ShellEvent::Foreground { app: AppId::Waze }), 0);
        let field = Some(TextField::default());
        s.apply(event(ShellEvent::SignInField { field }), 0);
        assert!(s.foreground_known);
        s.apply(ShellInput::Disconnected("eof".into()), 0);
        assert!(!s.foreground_known);
        assert_eq!(s.foreground, None);
        assert_eq!(s.sign_in_field, None, "a field of the old connection");
    }

    #[test]
    fn a_tapped_toast_is_dismissed() {
        let mut s = ShellState::new();
        for name in ["a", "b", "c"] {
            s.push_toast(ToastLevel::Info, name.into(), 0);
        }
        s.dismiss_toast(1);
        let left: Vec<&str> = s.toasts.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(left, ["a", "c"]);
        s.dismiss_toast(7);
        assert_eq!(s.toasts.len(), 2, "an index past the end does nothing");
        s.dismiss_toast(0);
        s.dismiss_toast(0);
        assert!(s.toasts.is_empty());
    }

    #[test]
    fn the_video_gate_covers_only_the_external_youtube_window() {
        let mut s = ShellState::new();
        s.apply(
            event(ShellEvent::Foreground {
                app: AppId::YouTube,
            }),
            0,
        );
        assert!(!s.video_gate_closed());
        s.apply(
            event(ShellEvent::Gates {
                keyboard_allowed: true,
                video_allowed: false,
            }),
            0,
        );
        assert!(s.video_gate_closed());
        s.apply(event(ShellEvent::Foreground { app: AppId::Waze }), 0);
        assert!(!s.video_gate_closed());
    }

    #[test]
    fn default_gates_allow_everything() {
        let s = ShellState::new();
        assert!(s.gates.keyboard_allowed && s.gates.video_allowed);
        assert_eq!(s.foreground_app(), AppId::Home);
        assert!(!s.external_foreground());
    }

    #[test]
    fn external_foreground_detection() {
        let mut s = ShellState::new();
        s.apply(event(ShellEvent::Foreground { app: AppId::Waze }), 0);
        assert!(s.external_foreground());
        s.apply(
            event(ShellEvent::Foreground {
                app: AppId::YouTube,
            }),
            0,
        );
        assert!(s.external_foreground());
        s.apply(
            event(ShellEvent::Foreground {
                app: AppId::Spotify,
            }),
            0,
        );
        assert!(!s.external_foreground());
        s.apply(event(ShellEvent::Foreground { app: AppId::Home }), 0);
        assert_eq!(s.foreground, None);
    }

    #[test]
    fn stale_answers_are_kept_until_taken() {
        let mut s = ShellState::new();
        let items = vec![PlaceSuggestion {
            title: "Main Street Coffee".into(),
            subtitle: None,
            location: None,
            place_id: None,
            distance_m: None,
        }];
        s.apply(
            event(ShellEvent::Suggestions {
                request_id: 7,
                items: items.clone(),
            }),
            0,
        );
        assert_eq!(s.take_suggestions(), Some((7, items)));
        assert_eq!(s.take_suggestions(), None);
    }

    #[test]
    fn nav_answer_and_failures_become_toasts() {
        let mut s = ShellState::new();
        let dest = Destination::from_coords(
            "Cafe",
            GeoPoint::new(30.0, -97.0),
            DestinationSource::Screen,
        );
        s.apply(
            event(ShellEvent::NavResult {
                request_id: 3,
                result: Ok(NavOutcome {
                    status: NavDelivery::Started,
                    destination: dest,
                    app: NavApp::Waze,
                    candidates: vec![],
                    reason: None,
                }),
            }),
            0,
        );
        let (id, result) = s.take_nav_answer().expect("answer");
        assert_eq!(id, 3);
        assert!(result.is_ok());
        s.apply(
            event(ShellEvent::CommandFailed {
                command: "music.play".into(),
                error: ServiceError::denied("no premium account"),
            }),
            100,
        );
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].text, "No premium account");
        assert_eq!(s.toasts[0].level, ToastLevel::Error);
    }

    #[test]
    fn toasts_are_capped_and_expire() {
        let mut s = ShellState::new();
        for i in 0..10 {
            s.push_toast(ToastLevel::Info, format!("t{i}"), i * 10);
        }
        assert_eq!(s.toasts.len(), MAX_TOASTS);
        assert_eq!(s.toasts.front().map(|t| t.text.as_str()), Some("t6"));
        s.prune_toasts(TOAST_TTL_MS + 100);
        assert_eq!(s.toasts.len(), 0);
    }

    #[test]
    fn the_card_about_the_last_route_goes_when_a_route_runs() {
        let mut s = ShellState::new();
        let ask = ShellEvent::ContinueRoute {
            destination: Destination::from_query("Camp", DestinationSource::Shortcut),
            timeout_s: 60,
        };
        s.apply(event(ask), 0);
        assert!(s.arrival.as_ref().is_some_and(|a| a.again));
        s.apply(event(ShellEvent::Nav(NavStatus::default())), 0);
        assert!(s.arrival.is_some());
        let on_the_way = NavStatus {
            navigating: true,
            ..NavStatus::default()
        };
        s.apply(event(ShellEvent::Nav(on_the_way)), 0);
        assert!(s.arrival.is_none());
    }

    #[test]
    fn arrival_countdown() {
        let mut s = ShellState::new();
        let dest = Destination::from_query("coffee", DestinationSource::Shortcut);
        s.apply(
            event(ShellEvent::Arrival {
                destination: dest,
                timeout_s: 20,
            }),
            1_000,
        );
        assert_eq!(s.arrival_remaining_s(1_000), Some(20));
        assert_eq!(s.arrival_remaining_s(11_500), Some(10));
        assert_eq!(s.arrival_remaining_s(21_000), None);
    }

    #[test]
    fn position_extrapolates_only_while_playing() {
        let mut s = ShellState::new();
        let np = NowPlaying {
            source: carlink_core::MediaSource::Spotify,
            title: "Song".into(),
            artist: None,
            album: None,
            uri: None,
            artist_uri: None,
            album_uri: None,
            shuffle: None,
            repeat: None,
            context_title: None,
            context_uri: None,
            image_url: None,
            duration_ms: Some(200_000),
            position_ms: Some(10_000),
            playing: true,
            volume_pct: None,
            liked: None,
            updated_unix_ms: 1_000_000,
        };
        s.apply(
            event(ShellEvent::NowPlaying {
                now: Some(np.clone()),
            }),
            0,
        );
        assert_eq!(s.now_position_ms(1_005_000), Some(15_000));
        assert_eq!(s.now_position_ms(9_999_999_999), Some(200_000));
        let mut paused = np;
        paused.playing = false;
        s.apply(event(ShellEvent::NowPlaying { now: Some(paused) }), 0);
        assert_eq!(s.now_position_ms(1_005_000), Some(10_000));
        s.apply(event(ShellEvent::NowPlaying { now: None }), 0);
        assert_eq!(s.now_position_ms(1), None);
    }

    #[test]
    fn call_state_tracks_phase() {
        let mut s = ShellState::new();
        assert!(!s.in_call());
        s.apply(
            event(ShellEvent::Call(CallState {
                status: CallStatus::Incoming,
                ..CallState::default()
            })),
            0,
        );
        assert!(s.in_call());
    }

    #[test]
    fn settings_and_display_are_stored() {
        let mut s = ShellState::new();
        s.apply(
            event(ShellEvent::Display {
                display: DisplayInfo::new(1920, 720, 30),
            }),
            0,
        );
        assert_eq!(s.display.map(|d| d.width_px), Some(1920));
        assert!(
            s.settings.is_none(),
            "no settings until the daemon sends them"
        );
        s.apply(
            event(ShellEvent::Settings(SettingsSnapshot {
                imperial_units: false,
                ..SettingsSnapshot::default()
            })),
            0,
        );
        assert_eq!(s.settings.as_ref().map(|x| x.imperial_units), Some(false));
        s.apply(event(ShellEvent::Pong), 0);
    }

    #[test]
    fn list_answers_must_match_the_expected_request() {
        let mut s = ShellState::new();
        s.expected.places = Some(9);
        let place = |name: &str| Place {
            name: name.into(),
            address: None,
            location: GeoPoint::new(30.0, -97.0),
            distance_m: None,
            detour_m: None,
            category: None,
            place_id: None,
            open_now: None,
            rating: None,
            brand: None,
        };
        // An answer to an older request arrives after the newer one was asked for.
        s.apply(
            event(ShellEvent::Places {
                request_id: 8,
                items: vec![place("old")],
            }),
            0,
        );
        assert_eq!(s.places, None);
        assert_eq!(s.expected.places, Some(9));
        s.apply(
            event(ShellEvent::Places {
                request_id: 9,
                items: vec![place("new")],
            }),
            0,
        );
        let places = s.places.take().expect("a list");
        assert_eq!(places.first().map(|p| p.name.as_str()), Some("new"));
        assert_eq!(s.expected.places, None);
    }

    #[test]
    fn an_empty_answer_is_an_answer() {
        let mut s = ShellState::new();
        (s.expected.places, s.expected.videos) = (Some(1), Some(2));
        s.expected.contacts = Some(3);
        let (request_id, items) = (1, vec![]);
        s.apply(event(ShellEvent::Places { request_id, items }), 0);
        let (request_id, items) = (2, vec![]);
        s.apply(event(ShellEvent::VideoResults { request_id, items }), 0);
        let (request_id, items) = (3, vec![]);
        s.apply(event(ShellEvent::Contacts { request_id, items }), 0);
        assert_eq!(s.expected, Expected::default());
        assert_eq!(s.places, Some(vec![]));
        assert!(s.no_videos && s.no_contacts);
    }

    #[test]
    fn unexpected_list_answers_are_ignored() {
        let mut s = ShellState::new();
        s.apply(
            event(ShellEvent::Contacts {
                request_id: 1,
                items: vec![],
            }),
            0,
        );
        s.expected.music = Some(3);
        s.apply(
            event(ShellEvent::MusicResults {
                request_id: 2,
                items: vec![MusicItem {
                    kind: carlink_core::MusicKind::Track,
                    uri: "spotify:track:x".into(),
                    title: "Stale".into(),
                    subtitle: None,
                    duration_ms: None,
                    image_url: None,
                    artist_uri: None,
                    album_uri: None,
                }],
            }),
            0,
        );
        assert!(s.music_results.is_empty(), "a stale id must not overwrite");
    }
}
