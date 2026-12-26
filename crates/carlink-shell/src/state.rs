//! Everything the screens draw, built only from [`ShellEvent`]s.
//!
//! The daemon sends state snapshots and replays them after `Hello`, so applying
//! events in order is enough: a restarted shell needs no history. Answers to
//! requests carry a `request_id`; the screen that asked decides whether an answer
//! is still wanted (see `search::SearchModel`).

use std::collections::VecDeque;
use std::sync::Arc;

use carlink_core::ipc::{MusicCommand, PairingState, SettingsSnapshot};
use carlink_core::nav::Guidance;
use carlink_core::vehicle::{MotionState, VehicleState};
use carlink_core::{
    AndroidStatus, AppId, AppInfo, AssistantUiState, CallKind, CallState, CallStatus, Contact,
    Destination, DictationPhase, DictationState, DisplayInfo, LinkStatus, MusicItem, MusicPage,
    NavOutcome, NavStatus, NowPlaying, PhoneLists, Place, PlaceSuggestion, ServiceError,
    ShellEvent, SpotifyStatus, StarlinkStatus, TextField, ToastLevel, VideoItem, VideoStatus,
};

use crate::wish::{self, Wishes};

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

/// A call that this screen or the phone saw.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecentCall {
    /// Who, when known.
    pub name: Option<String>,
    /// The number, when known.
    pub number: Option<String>,
    /// They called.
    pub incoming: bool,
    /// Nobody answered.
    pub missed: bool,
    /// The phone did not say who called whom.
    pub unsure: bool,
    /// When it began, Unix milliseconds. The phone may not tell it.
    pub at_unix_ms: Option<u64>,
}

/// The clocks of the phone and of the car differ by this much at most, ms.
const CLOCKS_APART_MS: u64 = 2 * 60_000;
/// The phone may show the time of another zone: those are half hours apart, ms.
const ZONE_STEP_MS: i64 = 30 * 60_000;
/// 14 hours of them.
const ZONE_STEPS: i64 = 28;
/// So many of our calls must agree on another zone. One alone may be another call of
/// the same person, half an hour earlier.
const ZONE_CALLS: usize = 2;

impl RecentCall {
    /// What two records of one call have in common: the number without the code of the
    /// country, and the time.
    fn key(&self) -> (String, Option<i64>) {
        let number = self.number.as_deref().unwrap_or_default();
        let digits: String = number.chars().filter(char::is_ascii_digit).collect();
        let at = self.at_unix_ms.and_then(|at| i64::try_from(at).ok());
        (digits[digits.len().saturating_sub(10)..].to_owned(), at)
    }
}

/// The place of each of our own calls in the history, when the clock of the phone is
/// `zone` ms behind ours.
fn places(
    history: &[(String, Option<i64>)],
    own: &[(String, Option<i64>)],
    zone: i64,
) -> Vec<Option<usize>> {
    let mut free = vec![true; history.len()];
    let place = |(number, at): &(String, Option<i64>)| {
        let at = (*at)?;
        let known = history.iter().enumerate().filter(|(i, _)| free[*i]);
        let same = known.filter_map(|(i, (theirs, then))| {
            let apart = ((*then)? + zone).abs_diff(at);
            (apart <= CLOCKS_APART_MS && theirs == number).then_some((apart, i))
        });
        let (_, i) = same.min()?;
        free[i] = false;
        Some(i)
    };
    own.iter().map(place).collect()
}

/// The history of the phone with our own calls that it does not have (yet), the
/// newest first.
fn merge_calls(mut history: Vec<RecentCall>, own: &VecDeque<RecentCall>) -> Vec<RecentCall> {
    let theirs: Vec<_> = history.iter().map(RecentCall::key).collect();
    let ours: Vec<_> = own.iter().map(RecentCall::key).collect();
    let count = |found: &[Option<usize>]| found.iter().flatten().count();
    let (mut zone, mut found) = (0, places(&theirs, &ours, 0));
    if count(&found) == 0 && own.len() >= ZONE_CALLS {
        for step in (1..=ZONE_STEPS).flat_map(|n| [n, -n]) {
            let other = places(&theirs, &ours, step * ZONE_STEP_MS);
            if count(&other) >= ZONE_CALLS && count(&other) > count(&found) {
                (zone, found) = (step * ZONE_STEP_MS, other);
            }
        }
    }
    let missing: Vec<RecentCall> = own
        .iter()
        .zip(&found)
        .filter(|(_, place)| place.is_none())
        .map(|(call, _)| call.clone())
        .collect();
    for call in missing.into_iter().rev() {
        let older = |known: &RecentCall| {
            let at = known.at_unix_ms.map(|at| at.saturating_add_signed(zone));
            at <= call.at_unix_ms
        };
        let place = history.iter().position(older).unwrap_or(history.len());
        history.insert(place, call);
    }
    history
}

/// A phone that was asked for its lists by hand has this long to answer, ms. A long
/// phone book, or one list without an answer, takes most of it.
const ASKED_MS: u64 = 45_000;
/// The daemon says this soon that it asks the phone, ms.
const ASKED_TOLD_MS: u64 = 8_000;

/// The lists of the phone were asked for by hand.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Asked {
    since_ms: Option<u64>,
    /// The daemon has said so.
    told: bool,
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
    /// How far Android is, and which of its apps is being opened.
    pub android: AndroidStatus,
    /// Since when Android is that far, monotonic ms.
    pub android_since: u64,
    /// `launch` commands that failed.
    pub launch_failures: u64,
    /// The same for calls that were not placed.
    pub dial_failures: u64,
    /// The same for the other call commands, such as an answer.
    pub call_failures: u64,
    /// How often the list of the contacts became another one.
    pub contacts_changed: u64,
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
    /// The question about a usual place.
    pub(crate) place_card: Option<crate::ui::places::ShownCard>,
    /// The usual places, once the settings have asked for them.
    pub usual_places: Option<Vec<carlink_core::routine::UsualPlace>>,
    /// An app to open as if it was tapped, until the shell has done so.
    pub open_again: Option<AppId>,
    /// Now playing.
    pub now_playing: Option<NowPlaying>,
    /// The same as the daemon said it last, without what was tapped since.
    told_playing: Option<NowPlaying>,
    pub(crate) wishes: Wishes,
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
    /// How the Starlink dish is. Only told while its page is open.
    pub starlink: StarlinkStatus,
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
    /// The phone that `recent_calls` are from, as [`CallState::phone`] names it.
    phone: u64,
    /// The calls since the shell started, newest first.
    pub recent_calls: VecDeque<RecentCall>,
    /// Favourites and call history of the phone.
    pub phone_lists: PhoneLists,
    asked: Asked,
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
    /// Wi-Fi: the switch, the network in use and the ones around.
    pub wifi: carlink_core::wifi::WifiState,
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
            android: AndroidStatus::default(),
            android_since: 0,
            launch_failures: 0,
            dial_failures: 0,
            call_failures: 0,
            contacts_changed: 0,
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
            place_card: None,
            usual_places: None,
            open_again: None,
            now_playing: None,
            told_playing: None,
            wishes: Wishes::default(),
            music_results: Vec::new(),
            music_pages: Vec::new(),
            pages_asked: Vec::new(),
            pictures: Vec::new(),
            video: VideoStatus::default(),
            sign_in_field: None,
            starlink: StarlinkStatus::default(),
            video_results: Vec::new(),
            no_videos: false,
            call: CallState::default(),
            missed_calls: 0,
            phone: 0,
            recent_calls: VecDeque::new(),
            phone_lists: PhoneLists::default(),
            asked: Asked::default(),
            declined: false,
            contacts: Vec::new(),
            no_contacts: false,
            assistant: AssistantUiState::default(),
            dictation: DictationState::default(),
            dictations: 0,
            spotify: SpotifyStatus::default(),
            pairing: PairingState::default(),
            wifi: carlink_core::wifi::WifiState::default(),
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
                self.place_card = None;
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
            ShellEvent::Android(status) => {
                if self.android.phase != status.phase {
                    self.android_since = now_ms;
                }
                self.android = status;
            }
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
            ShellEvent::PlaceCard { card } => {
                self.place_card = card.map(|card| crate::ui::places::ShownCard {
                    card,
                    at_ms: now_ms,
                });
            }
            ShellEvent::UsualPlaces { items } => self.usual_places = Some(items),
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
            ShellEvent::NowPlaying { now } => {
                self.told_playing = now;
                self.show_playing(true, now_ms);
            }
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
            ShellEvent::Starlink(status) => self.starlink = status,
            ShellEvent::VideoResults { request_id, items } => {
                if self.expected.videos == Some(request_id) {
                    self.expected.videos = None;
                    self.no_videos = items.is_empty();
                    self.video_results = items;
                }
            }
            ShellEvent::Call(call) => self.on_call(call),
            ShellEvent::PhoneLists(lists) => self.on_phone_lists(lists, now_ms),
            ShellEvent::Contacts { request_id, items } => {
                if self.expected.contacts == Some(request_id) {
                    self.expected.contacts = None;
                    self.no_contacts = items.is_empty();
                    // Also in place of nothing: the finger may be on the button of the
                    // empty page.
                    if self.contacts != items {
                        self.contacts_changed += 1;
                    }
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
            ShellEvent::Wifi(state) => self.wifi = state,
            ShellEvent::Settings(snapshot) => self.settings = Some(snapshot),
            ShellEvent::Toast { level, text } => self.push_toast(level, text, now_ms),
            ShellEvent::CommandFailed { command, error } => {
                if command.starts_with("music") {
                    self.wishes = Wishes::default();
                    self.show_playing(false, now_ms);
                }
                if command == "wifi" {
                    // It was not even tried.
                    self.wifi.joining = None;
                }
                self.launch_failures += u64::from(command == "launch" || command == "restart_app");
                self.dial_failures += u64::from(command == "call.dial" || command == "call");
                self.call_failures +=
                    u64::from(command.starts_with("call") && command != "call.read_lists");
                if command == "call.read_lists" {
                    self.asked = Asked::default();
                }
                tracing::warn!(command, error = error.message(), "a command failed");
                self.push_toast(ToastLevel::Error, crate::words::failure(&error), now_ms);
            }
            ShellEvent::Pong => {}
        }
    }

    fn on_phone_lists(&mut self, lists: PhoneLists, now_ms: u64) {
        if lists.contacts_asked || lists.favourites_asked || lists.calls_asked {
            self.asked.since_ms.get_or_insert(now_ms);
            self.asked.told = true;
        } else if self.asked.told {
            self.asked = Asked::default();
        }
        self.phone_lists = lists;
    }

    /// Somebody has just asked for the lists of the phone.
    pub fn ask_lists(&mut self, now_ms: u64) {
        self.asked = Asked {
            since_ms: Some(now_ms),
            told: false,
        };
    }

    /// How much longer the answer of a list is awaited, ms. `asked` is what the daemon
    /// says of it, as `PhoneLists::calls_asked`.
    pub fn awaits_list(&self, asked: bool, now_ms: u64) -> Option<u64> {
        let end = self.asked.since_ms?
            + if self.asked.told {
                ASKED_MS
            } else {
                ASKED_TOLD_MS
            };
        (asked || !self.asked.told)
            .then(|| end.saturating_sub(now_ms))
            .filter(|left| *left > 0)
    }

    fn on_call(&mut self, call: CallState) {
        // The calls of one phone are not for the owner of another.
        if call.phone != 0 && call.phone != self.phone {
            if self.phone != 0 {
                self.recent_calls.clear();
                self.missed_calls = 0;
            }
            self.phone = call.phone;
        }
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
                unsure: false,
                at_unix_ms: self.clock_known().then(crate::app::unix_ms),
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

    /// The calls to show: those the phone has, and our own until it has them too.
    pub fn calls(&self) -> Vec<RecentCall> {
        let history = self.phone_lists.calls.iter().map(|call| RecentCall {
            name: call.name.clone(),
            number: call.number.clone(),
            incoming: matches!(call.kind, CallKind::Incoming | CallKind::Missed),
            missed: call.kind == CallKind::Missed,
            unsure: call.kind == CallKind::Unknown,
            at_unix_ms: call
                .at_clock_ms
                .map(|ms| crate::format::unix_of_clock(ms, call.at_utc)),
        });
        merge_calls(history.collect(), &self.recent_calls)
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
        wish::position(self.now_playing.as_ref()?, unix_now_ms)
    }

    /// Shows what was asked of the player as if it were done already.
    pub(crate) fn wish(&mut self, command: &MusicCommand, now_ms: u64) {
        let Some(shown) = &self.now_playing else {
            return;
        };
        if self.told_playing.is_none() {
            self.told_playing = Some(shown.clone());
        }
        let unix_ms = crate::app::unix_ms();
        if self.wishes.note(command, shown, now_ms, unix_ms) {
            self.show_playing(false, now_ms);
        }
    }

    /// Works out what the player shows. `new`: the daemon has just said something.
    fn show_playing(&mut self, new: bool, now_ms: u64) {
        let unix_ms = crate::app::unix_ms();
        let shown = self.now_playing.take();
        let told = self.told_playing.as_ref();
        self.now_playing =
            told.map(|told| self.wishes.show(told, shown.as_ref(), new, now_ms, unix_ms));
    }

    /// Ends the wishes that nothing was heard of.
    pub(crate) fn end_wishes(&mut self, now_ms: u64) {
        if self.wishes.wait(now_ms) == Some(1) {
            self.show_playing(false, now_ms);
        }
    }

    /// Whether the clock can be shown.
    pub(crate) fn clock_known(&self) -> bool {
        self.settings.as_ref().is_none_or(|s| !s.clock_unsure)
    }

    /// Whether it is known that there is no internet.
    pub(crate) fn offline(&self) -> bool {
        let settings = self.settings.as_ref();
        settings.is_some_and(|s| s.online == Some(false))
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
    fn a_call_that_the_phone_has_too_is_there_once() {
        const MIN: u64 = 60_000;
        const NOON: u64 = 1_790_000_000_000;
        let call = |number: Option<&str>, at: u64| RecentCall {
            number: number.map(str::to_owned),
            at_unix_ms: Some(at),
            ..RecentCall::default()
        };
        let (ana, ana_here) = (Some("+1 (555) 010-2030"), Some("5550102030"));
        let merged = |history: Vec<RecentCall>, own: Vec<RecentCall>| -> Vec<u64> {
            let all = merge_calls(history, &own.into());
            all.iter().map(|c| c.at_unix_ms.unwrap() / MIN).collect()
        };
        let noon = NOON / MIN;
        // The clocks differ a little.
        for at in [NOON - MIN, NOON + MIN] {
            let one = merged(vec![call(ana, at)], vec![call(ana_here, NOON)]);
            assert_eq!(one, [at / MIN]);
        }
        // Or by a time zone, when more than one call says so.
        let bo = Some("5550199");
        for zone in [60, -330] {
            let there = |at: u64| at.saturating_add_signed(zone * MIN as i64);
            let history = vec![
                call(ana, there(NOON)),
                call(bo, there(NOON - 7 * MIN)),
                call(None, there(NOON - 20 * MIN)),
            ];
            let own = vec![
                call(bo, NOON - 2 * MIN),
                call(ana_here, NOON),
                call(bo, NOON - 7 * MIN),
            ];
            let all = merged(history, own);
            assert_eq!(all.len(), 4, "one that the phone does not have");
            assert!(all.contains(&(noon - 2)));
        }
        // A call from before the drive hides no new one of the same person.
        for before in [30, 60, 330] {
            let old = vec![call(ana, NOON - before * MIN)];
            let both = merged(old, vec![call(ana_here, NOON)]);
            assert_eq!(both, [noon, noon - before]);
        }
        // Another number, a call without one, or another time is another call.
        for other in [
            call(Some("5550199"), NOON),
            call(None, NOON),
            call(ana, NOON - 10 * MIN),
        ] {
            assert_eq!(merged(vec![other], vec![call(ana_here, NOON)]).len(), 2);
        }
        let unknown = merged(vec![call(None, NOON)], vec![call(None, NOON)]);
        assert_eq!(unknown.len(), 1);
        // Two calls half an hour apart: the phone has not written down the new one.
        let own = || vec![call(ana_here, NOON), call(ana_here, NOON - 30 * MIN)];
        let old = call(ana, NOON - 30 * MIN);
        assert_eq!(merged(vec![old.clone()], own()).len(), 2);
        let both = merged(vec![call(ana, NOON), old.clone()], own());
        assert_eq!(both, [noon, noon - 30]);
        // Ours goes where its time belongs.
        let between = merged(
            vec![call(None, NOON), old],
            vec![call(Some("5550199"), NOON - 7 * MIN)],
        );
        assert_eq!(between, [noon, noon - 7, noon - 30]);
    }

    #[test]
    fn another_phone_does_not_get_the_calls_of_the_first() {
        let call = |status, phone| {
            event(ShellEvent::Call(CallState {
                status,
                phone,
                phone_connected: true,
                ..CallState::default()
            }))
        };
        let mut s = ShellState::new();
        s.apply(call(CallStatus::Incoming, 7), 0);
        s.apply(call(CallStatus::Idle, 7), 0);
        // It goes away and comes back; the daemon starts anew.
        s.apply(event(ShellEvent::Call(CallState::default())), 0);
        s.apply(call(CallStatus::Idle, 7), 0);
        assert_eq!((s.calls().len(), s.missed_calls), (1, 1));
        s.apply(call(CallStatus::Idle, 8), 0);
        assert_eq!((s.calls().len(), s.missed_calls), (0, 0));
        // One that rings at once is its own.
        s.apply(call(CallStatus::Incoming, 9), 0);
        assert_eq!(s.calls().len(), 1);
    }

    #[test]
    fn a_list_asked_for_by_hand_is_awaited_until_it_is_there_but_not_for_ever() {
        let lists = |asked: bool| {
            let mut lists = PhoneLists {
                calls_read: carlink_core::ContactsRead::SwitchOff,
                ..PhoneLists::default()
            };
            lists.set_asked(asked);
            lists
        };
        let mut s = ShellState::new();
        assert_eq!(s.awaits_list(false, 1_000), None);
        s.ask_lists(1_000);
        assert!(s.awaits_list(false, 1_000).is_some(), "at once");
        assert_eq!(s.awaits_list(false, 1_000 + ASKED_TOLD_MS), None);
        s.ask_lists(1_000);
        s.apply(event(ShellEvent::PhoneLists(lists(true))), 1_100);
        assert_eq!(s.awaits_list(true, 1_000 + ASKED_MS - 1), Some(1));
        assert_eq!(s.awaits_list(true, 1_000 + ASKED_MS), None);
        assert_eq!(s.awaits_list(false, 2_000), None, "this one is there");
        s.apply(event(ShellEvent::PhoneLists(lists(false))), 30_000);
        assert_eq!(s.awaits_list(true, 30_000), None);
        // The daemon could not ask.
        s.ask_lists(40_000);
        let failed = ShellEvent::CommandFailed {
            command: "call.read_lists".into(),
            error: ServiceError::unavailable("no phone connected"),
        };
        s.apply(event(failed), 40_100);
        assert_eq!(s.awaits_list(false, 40_200), None);
    }

    #[test]
    fn the_calls_of_the_phone_show_the_time_of_its_clock() {
        let record = |kind, at| carlink_core::CallRecord {
            number: Some("5550102030".into()),
            kind,
            at_clock_ms: at,
            ..carlink_core::CallRecord::default()
        };
        // 23:59:59 and 0:00:05 on the clock of the phone.
        let midnight = 1_791_331_200_000;
        let mut s = ShellState::new();
        s.apply(
            event(ShellEvent::PhoneLists(PhoneLists {
                calls: vec![
                    record(CallKind::Missed, Some(midnight + 5_000)),
                    record(CallKind::Outgoing, Some(midnight - 1_000)),
                    record(CallKind::Unknown, None),
                ],
                ..PhoneLists::default()
            })),
            0,
        );
        let calls = s.calls();
        let shown = |i: usize| crate::format::clock_text(calls[i].at_unix_ms.unwrap(), false);
        assert_eq!([shown(0), shown(1)], ["00:00", "23:59"]);
        assert!(calls[0].missed && calls[0].incoming);
        assert!(!calls[1].missed && !calls[1].incoming);
        assert_eq!(calls[2].at_unix_ms, None);
        // They are on two days.
        let now = calls[0].at_unix_ms.unwrap();
        let at = calls[1].at_unix_ms.unwrap();
        assert_eq!(crate::format::call_time(at, now, false), "Yesterday, 23:59");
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
        assert_eq!(
            s.toasts[0].text,
            "That did not work. It needs Spotify Premium"
        );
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
            device: None,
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
