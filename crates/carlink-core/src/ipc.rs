//! Daemon <-> shell IPC.
//!
//! Transport: one TCP connection on `127.0.0.1` (`shell.ipc_addr`), UTF-8
//! JSON, one message per line (`\n` terminated, no embedded newlines).
//! The shell sends [`ShellCommand`]s, the daemon sends [`ShellEvent`]s.
//!
//! Rules:
//! * The first message in each direction is `Hello`; a major version mismatch
//!   closes the connection.
//! * Events are state snapshots, not deltas: after `Hello` the daemon replays
//!   the current state, so a restarted shell needs no history.
//! * Requests that expect an answer carry a `request_id` chosen by the shell
//!   and echoed in the matching event.
//! * Unknown message types and unknown fields are ignored by both sides
//!   ([`decode_line`] returns `Ok(None)` for them), so either process can be
//!   updated first.
//! * Secrets never travel to the shell. It learns only whether a key is
//!   configured ([`SettingsSnapshot`]). One goes the other way: the password of a
//!   Wi-Fi network that is typed on the car screen ([`WifiCommand::Join`]).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::apps::{
    AppId, AppInfo, AssistantSpend, AssistantUiState, CallState, Contact, DictationState,
    MusicItem, MusicTarget, NowPlaying, PhoneLists, SeekTo, SpotifyAccount, SpotifyStatus,
    TextField, VideoItem, VideoStatus, VideoTarget,
};
use crate::config::ShellLook;
use crate::error::{CoreError, ServiceError};
use crate::event::{LinkStatus, ToastLevel};
use crate::media::DisplayInfo;
use crate::nav::{
    Destination, Guidance, NavAction, NavApp, NavOutcome, NavStatus, Place, PlaceSuggestion,
};
use crate::routine::{PlaceCard, RoutineCommand, UsualPlace};
use crate::starlink::StarlinkStatus;
use crate::vehicle::{MotionState, VehicleState};
use crate::wifi::{WifiCommand, WifiState};

/// Protocol version. Bump the major part on incompatible changes.
pub const IPC_VERSION: u32 = 1;

/// Longest accepted line in bytes; longer lines are a protocol error.
pub const MAX_LINE_BYTES: usize = 256 * 1024;

/// Music transport commands from the now-playing screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MusicCommand {
    /// Search the catalogue; answered by [`ShellEvent::MusicResults`].
    Search {
        /// Echoed in the answer.
        request_id: u64,
        /// Free text.
        query: String,
    },
    /// Play something.
    Play {
        /// What.
        target: MusicTarget,
    },
    /// Queue something.
    Queue {
        /// What.
        target: MusicTarget,
    },
    /// Pause.
    Pause,
    /// Resume.
    Resume,
    /// Next track.
    Next,
    /// Previous track.
    Previous,
    /// Seek.
    Seek {
        /// Where.
        to: SeekTo,
    },
    /// Set volume 0..=100.
    SetVolume {
        /// Percent.
        percent: u8,
    },
    /// Like or unlike the current track.
    SetLiked {
        /// New state.
        liked: bool,
    },
    /// Random order on or off.
    SetShuffle {
        /// New state.
        on: bool,
    },
    /// Repeat the list, the song or nothing.
    SetRepeat {
        /// New state.
        mode: crate::apps::RepeatMode,
    },
    /// Open a page; answered by [`ShellEvent::MusicPage`].
    Browse {
        /// Echoed in the answer.
        request_id: u64,
        /// See [`crate::apps::MusicPage`].
        uri: String,
    },
    /// Start the radio of an artist, album, track or playlist.
    Radio {
        /// Its URI.
        uri: String,
    },
    /// Fetch a cover; answered by [`ShellEvent::Picture`].
    Picture {
        /// An `image_url` of a record, item or page.
        url: String,
    },
}

/// Video commands from the shell's YouTube controls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum VideoCommand {
    /// Search; answered by [`ShellEvent::VideoResults`].
    Search {
        /// Echoed in the answer.
        request_id: u64,
        /// Free text.
        query: String,
    },
    /// Play something.
    Play {
        /// What.
        target: VideoTarget,
    },
    /// Pause.
    Pause,
    /// Resume.
    Resume,
    /// Mute or unmute.
    SetMuted {
        /// New state.
        muted: bool,
    },
    /// Set volume 0..=100.
    SetVolume {
        /// Percent.
        percent: u8,
    },
    /// Seek.
    Seek {
        /// Where.
        to: SeekTo,
    },
    /// Next video.
    Next,
    /// Previous video.
    Previous,
    /// One page back on the site (first out of fullscreen); a list keeps its
    /// place. On the first page the daemon goes to the launcher instead.
    Back,
    /// The keyboard was closed without typing: take the focus off the text
    /// field of the page in front (YouTube or a sign-in page), so the next tap
    /// on it is noticed again.
    LeaveField,
    /// Fullscreen on or off.
    SetFullscreen {
        /// New state.
        fullscreen: bool,
    },
    /// Close the player.
    Close,
}

/// The microphone button beside a text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationCommand {
    /// Start listening; answered by [`ShellEvent::Dictation`].
    Start,
    /// Stop listening and keep the text.
    Stop,
    /// Stop listening and drop the text.
    Cancel,
}

/// Phone commands from the call screen and keypad.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CallCommand {
    /// Dial a number.
    Dial {
        /// The number.
        number: String,
    },
    /// Answer the incoming call.
    Answer,
    /// End or reject.
    HangUp,
    /// Reject the waiting call and keep the current one.
    RejectWaiting,
    /// Swap the active and the held call.
    Swap,
    /// End every call.
    HangUpAll,
    /// Send DTMF digits.
    Dtmf {
        /// Digits 0-9, `*`, `#`.
        digits: String,
    },
    /// Mute or unmute our microphone.
    SetMuted {
        /// New state.
        muted: bool,
    },
    /// Move the sound of the call to the car or to the phone.
    SetAudio {
        /// To the car.
        in_car: bool,
    },
    /// Read the contacts, favourites and calls of the phone again now.
    ReadLists,
    /// Search contacts, or all of them without a query; answered by
    /// [`ShellEvent::Contacts`].
    FindContacts {
        /// Echoed in the answer.
        request_id: u64,
        /// Name fragment.
        query: String,
    },
}

/// Spotify sign-in commands from Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SpotifyCommand {
    /// Start a sign-in. The daemon opens the sign-in page in the kiosk browser
    /// on the Pi (the redirect goes to 127.0.0.1, so no other device can
    /// finish it) and reports progress with [`ShellEvent::Spotify`]. Starting
    /// again cancels a sign-in that still waits.
    SignIn {
        /// Which of the two.
        account: SpotifyAccount,
    },
    /// Ask for a fresh [`ShellEvent::Spotify`].
    GetStatus,
}

/// Pairing commands from Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PairingCommand {
    /// Show a pairing code for "send from iPhone" (HTTP API).
    StartHttpPairing,
    /// Hide the code and stop accepting it.
    CancelHttpPairing,
    /// Revoke a paired HTTP device.
    RevokeHttpDevice {
        /// Id from [`PairedDevice`].
        device_id: String,
    },
    /// Make the Pi discoverable and pairable over Bluetooth.
    StartBluetoothPairing,
    /// Stop being discoverable.
    CancelBluetoothPairing,
    /// Answer a Bluetooth passkey confirmation.
    ConfirmBluetoothPasskey {
        /// `true` when the code matches the phone.
        accept: bool,
    },
    /// Ask the paired phones for their hands-free link at once.
    ConnectBluetooth,
    /// Forget a Bluetooth phone.
    ForgetBluetoothDevice {
        /// Bluetooth address.
        address: String,
    },
}

/// A text destination or a chosen suggestion, as entered on screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DestinationInput {
    /// Free text typed on the keyboard.
    Text {
        /// The text.
        text: String,
    },
    /// A row picked from the autocomplete list.
    Suggestion {
        /// The row.
        suggestion: PlaceSuggestion,
        /// The autocomplete session it came from.
        session: String,
    },
    /// A place from search results or the fuel list.
    Place {
        /// The place.
        place: Place,
    },
    /// An entry from recents (or a pending arrival).
    Known {
        /// The destination.
        destination: Destination,
    },
}

/// Shell -> daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ShellCommand {
    /// First message: protocol version of the shell.
    Hello {
        /// [`IPC_VERSION`] of the sender.
        version: u32,
    },
    /// Bring an app to the front, starting it when it is not running. For
    /// YouTube this opens the player, or brings its window back over the shell
    /// without touching playback.
    Launch {
        /// Which app.
        app: AppId,
    },
    /// End an app and open it again. A route in it that is known goes on.
    RestartApp {
        /// Which app.
        app: AppId,
    },
    /// Start every app anew: Android with all apps from it, YouTube and Spotify. It takes
    /// about a minute.
    RestartAll,
    /// Make the map of Waze turn with the car again: back to the car, or off with its
    /// "north up".
    TurnMapWithCar,
    /// Return to the launcher.
    GoHome,
    /// How large the apps draw, in per cent: the car's screen knows one finger only,
    /// so nobody can pinch. The daemon keeps it (`shell.app_size_pct`).
    Zoom {
        /// 100 is the usual size.
        percent: u16,
    },
    /// Ask the car for the other size of our picture (`DisplayInfo::other_area`). The
    /// layout changes only with the [`ShellEvent::Display`] that follows.
    SwitchScreenSize,
    /// One page back on the Starlink account site; from its first page to our Starlink
    /// page.
    AccountBack,
    /// The shell switched between its own screens (the daemon keeps track of
    /// the foreground app for audio routing and the motion gates).
    ScreenChanged {
        /// The shell screen now visible.
        app: AppId,
    },
    /// Autocomplete; answered by [`ShellEvent::Suggestions`].
    Suggest {
        /// Echoed in the answer.
        request_id: u64,
        /// Text typed so far.
        text: String,
        /// Autocomplete session id (one per opened search screen).
        session: String,
    },
    /// Start navigation; answered by [`ShellEvent::NavResult`].
    Navigate {
        /// Echoed in the answer.
        request_id: u64,
        /// Where to.
        input: DestinationInput,
        /// App, or the configured default.
        #[serde(default)]
        app: Option<NavApp>,
        /// What to do.
        #[serde(default)]
        action: NavAction,
    },
    /// Stop guidance.
    CancelNavigation,
    /// Ask for fuel stops; answered by [`ShellEvent::Places`].
    FindFuel {
        /// Echoed in the answer.
        request_id: u64,
    },
    /// Ask for recents; answered by [`ShellEvent::Recents`].
    GetRecents,
    /// Answer the banner of a destination sent from the phone.
    ResolveArrival {
        /// Destination id.
        id: uuid::Uuid,
        /// `true` for Go, `false` for Dismiss.
        accept: bool,
    },
    /// Type into the focused text field of the app in front. In Android the
    /// text is inserted (keyboard fallback, spec 09 §4.5). On the YouTube site
    /// it replaces the field's text and is submitted; on a sign-in page it is
    /// submitted when no other field of the form is empty.
    TypeText {
        /// Text to insert.
        text: String,
    },
    /// Music.
    Music(MusicCommand),
    /// Video.
    Video(VideoCommand),
    /// Phone.
    Call(CallCommand),
    /// Spotify sign-in.
    Spotify(SpotifyCommand),
    /// Pairing.
    Pairing(PairingCommand),
    /// Wi-Fi.
    Wifi(WifiCommand),
    /// Usual places.
    Routine(RoutineCommand),
    /// The on-screen microphone button, or the overlay's close button.
    Assistant {
        /// `true` to open or barge in, `false` to close.
        start: bool,
    },
    /// Speech into a text field of the shell. The daemon never types it
    /// anywhere: the shell shows it and the user decides.
    Dictate {
        /// What to do.
        op: DictationCommand,
    },
    /// Change a runtime setting; the daemon validates and persists it.
    SetSetting {
        /// Dotted config key, e.g. `nav.default_app`.
        key: String,
        /// New value as JSON.
        value: serde_json::Value,
    },
    /// Ask for a fresh [`ShellEvent::Settings`].
    GetSettings,
    /// Keep-alive; answered by [`ShellEvent::Pong`].
    Ping,
}

/// An HTTP device paired for "send from iPhone".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    /// Opaque id.
    pub device_id: String,
    /// Name given at pairing.
    pub name: String,
    /// Pairing time, ms since the Unix epoch.
    pub created_unix_ms: u64,
    /// Last request, ms since the Unix epoch.
    #[serde(default)]
    pub last_used_unix_ms: Option<u64>,
}

/// Pairing state for the Settings screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PairingState {
    /// The six-digit HTTP pairing code while pairing is open.
    pub http_code: Option<String>,
    /// Seconds until the code expires.
    pub http_code_expires_s: Option<u32>,
    /// URL to show next to the code (`http://fordpilink.local:8787/`).
    pub http_url: Option<String>,
    /// Link for the QR code while pairing is open: the setup page by IP
    /// address, with the one-time secret in the fragment, so a phone camera
    /// pairs in one step. Never logged. `None` while pairing is closed or the
    /// Pi is on no network.
    pub setup_link: Option<String>,
    /// Paired HTTP devices.
    pub http_devices: Vec<PairedDevice>,
    /// Bluetooth pairing mode is on.
    pub bluetooth_discoverable: bool,
    /// Passkey waiting for confirmation.
    pub bluetooth_passkey: Option<String>,
    /// Name of the device asking to pair.
    pub bluetooth_candidate: Option<String>,
    /// Paired Bluetooth phones as `(address, name)`.
    pub bluetooth_devices: Vec<(String, String)>,
    /// A phone that is near keeps turning the hands-free link down: something else,
    /// such as the truck's own Bluetooth, may have its calls.
    pub bluetooth_turned_down: bool,
}

/// Read-only settings summary. Never contains a secret.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsSnapshot {
    /// Default navigation app.
    pub default_nav_app: NavApp,
    /// `safety.allow_video_in_motion`.
    pub allow_video_in_motion: bool,
    /// `safety.allow_keyboard_in_motion`.
    pub allow_keyboard_in_motion: bool,
    /// `phone.bluetooth`.
    pub bluetooth: bool,
    /// `phone.auto_connect`.
    pub phone_auto_connect: bool,
    /// `phone.play_audio`.
    pub phone_audio: bool,
    /// `phone.to_spotify`.
    pub phone_to_spotify: bool,
    /// Imperial units in the UI.
    pub imperial_units: bool,
    /// Assistant enabled.
    pub assistant_enabled: bool,
    /// OpenAI key status: `None` when missing, otherwise a hint such as
    /// "configured (ends in abcd)".
    pub openai_key: Option<String>,
    /// Estimated assistant cost; `None` when nothing is known yet.
    pub assistant_spend: Option<AssistantSpend>,
    /// Spotify account status text.
    pub spotify_account: Option<String>,
    /// Wi-Fi network name when connected.
    pub wifi_ssid: Option<String>,
    /// Internet reachable; `None` while that is not known.
    pub online: Option<bool>,
    /// Nothing has set the clock since the start of the Pi: it goes on from the last
    /// stop, and what it shows is wrong.
    pub clock_unsure: bool,
    /// Software version.
    pub version: String,
    /// `general.pick_up`.
    pub pick_up: bool,
    /// `general.play_at_start`.
    pub play_at_start: bool,
    /// `apps.youtube.shorts_autoplay`.
    pub shorts_autoplay: bool,
    /// `nav.suggest_places`.
    pub suggest_places: bool,
    /// `nav.look_up_streets`.
    pub look_up_streets: bool,
    /// Theme, movement and the arranged launcher.
    pub look: ShellLook,
    /// How fine Android draws at the moment, per cent; `None` before it has a size.
    pub map_scale_pct: Option<u16>,
}

/// Daemon -> shell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ShellEvent {
    /// First message: protocol version of the daemon.
    Hello {
        /// [`IPC_VERSION`] of the sender.
        version: u32,
    },
    /// Link to the car.
    Link(LinkStatus),
    /// The car's screen; the shell lays out for this size. Absent on the bench.
    Display {
        /// Negotiated display.
        display: DisplayInfo,
    },
    /// Light or dark theme from the car.
    NightMode {
        /// `true` for dark.
        night: bool,
    },
    /// Vehicle state (sent at most once per second, and on motion changes).
    Vehicle {
        /// Full state.
        state: Box<VehicleState>,
        /// Motion state computed by the daemon.
        motion: MotionState,
    },
    /// The motion gates as they apply right now.
    Gates {
        /// The keyboard may be shown.
        keyboard_allowed: bool,
        /// Video may be shown.
        video_allowed: bool,
    },
    /// Launcher entries.
    Apps {
        /// The entries.
        apps: Vec<AppInfo>,
    },
    /// The app that owns the screen. For an external app (Waydroid, Chromium)
    /// the shell hides its own window content.
    Foreground {
        /// The app.
        app: AppId,
    },
    /// Answer to [`ShellCommand::Suggest`].
    Suggestions {
        /// Echo.
        request_id: u64,
        /// Rows.
        items: Vec<PlaceSuggestion>,
    },
    /// Answer to [`ShellCommand::FindFuel`].
    Places {
        /// Echo.
        request_id: u64,
        /// Rows.
        items: Vec<Place>,
    },
    /// Answer to [`ShellCommand::Navigate`].
    NavResult {
        /// Echo.
        request_id: u64,
        /// The outcome, or why it failed.
        result: Result<NavOutcome, ServiceError>,
    },
    /// Navigation status.
    Nav(NavStatus),
    /// The next turn of the navigation app, on every change: about once a second
    /// while the car drives with a route. It is only there with
    /// `nav.control.turns`.
    Turns {
        /// `None` without a route, and when the last reading is too old.
        guidance: Option<Guidance>,
    },
    /// Recent destinations, newest first.
    Recents {
        /// The list.
        items: Vec<Destination>,
    },
    /// A destination sent from the phone waits for Go / Dismiss.
    Arrival {
        /// The destination (its `sender` names the phone).
        destination: Destination,
        /// Seconds the banner stays.
        timeout_s: u32,
    },
    /// The route of the last drive can go on. Answered like [`ShellEvent::Arrival`],
    /// with [`ShellCommand::ResolveArrival`].
    ContinueRoute {
        /// Where it went.
        destination: Destination,
        /// Seconds the card stays.
        timeout_s: u32,
    },
    /// Where this drive may go, as a card over the map; `None` takes it away. After
    /// `Hello` there is none.
    PlaceCard {
        /// The card.
        card: Option<PlaceCard>,
    },
    /// Answer to [`ShellCommand::Routine`]: the places for the settings, those with the
    /// most drives first.
    UsualPlaces {
        /// Rows.
        items: Vec<UsualPlace>,
    },
    /// Android starts anew: the shell opens this app again, as if it was tapped.
    OpenAgain {
        /// The app that was in front.
        app: AppId,
    },
    /// How far Android is, and which of its apps is being opened.
    Android(crate::android::AndroidStatus),
    /// Now playing; `None` when nothing is loaded.
    NowPlaying {
        /// The record.
        now: Option<NowPlaying>,
    },
    /// Answer to [`MusicCommand::Search`].
    MusicResults {
        /// Echo.
        request_id: u64,
        /// Rows.
        items: Vec<MusicItem>,
    },
    /// Answer to [`MusicCommand::Browse`].
    MusicPage {
        /// Echo.
        request_id: u64,
        /// The page, or why there is none.
        result: Result<Box<crate::apps::MusicPage>, ServiceError>,
    },
    /// Answer to [`MusicCommand::Picture`].
    Picture {
        /// Echo.
        url: String,
        /// The image file (JPEG or PNG) in base64; `None` when it could not be had.
        data: Option<String>,
    },
    /// Video player status.
    Video(VideoStatus),
    /// The state of the Starlink dish. Only read while its page is shown.
    Starlink(StarlinkStatus),
    /// The text field the user tapped on the page of an app for which
    /// [`AppId::is_web_page`] holds.
    SignInField {
        /// The field; `None` when none has the focus.
        field: Option<TextField>,
    },
    /// Answer to [`VideoCommand::Search`].
    VideoResults {
        /// Echo.
        request_id: u64,
        /// Rows.
        items: Vec<VideoItem>,
    },
    /// Phone and call state.
    Call(CallState),
    /// Favourites and call history of the phone.
    PhoneLists(PhoneLists),
    /// Answer to [`CallCommand::FindContacts`].
    Contacts {
        /// Echo.
        request_id: u64,
        /// Rows.
        items: Vec<Contact>,
    },
    /// Assistant overlay.
    Assistant(AssistantUiState),
    /// Dictation. Not part of the replay after `Hello`.
    Dictation(DictationState),
    /// Spotify sign-ins. Part of the replay after `Hello`.
    Spotify(SpotifyStatus),
    /// Pairing state.
    Pairing(PairingState),
    /// Wi-Fi.
    Wifi(WifiState),
    /// Settings summary.
    Settings(SettingsSnapshot),
    /// A toast.
    Toast {
        /// Severity.
        level: ToastLevel,
        /// Text.
        text: String,
    },
    /// A command failed and has no dedicated answer event.
    CommandFailed {
        /// What failed, e.g. `music.play`.
        command: String,
        /// Why.
        error: ServiceError,
    },
    /// Answer to [`ShellCommand::Ping`].
    Pong,
}

/// Serialises a message as one JSON line including the trailing `\n`.
pub fn encode_line<T: Serialize>(message: &T) -> Result<String, CoreError> {
    let mut line = serde_json::to_string(message).map_err(|e| CoreError::Ipc(e.to_string()))?;
    if line.len() > MAX_LINE_BYTES {
        return Err(CoreError::Ipc(format!(
            "message of {} bytes exceeds the line limit",
            line.len()
        )));
    }
    line.push('\n');
    Ok(line)
}

/// Parses one line.
///
/// * `Ok(Some(msg))`: a known message.
/// * `Ok(None)`: an empty line, or valid JSON of a message type this build
///   does not know (ignored for forward compatibility).
/// * `Err`: not JSON, not an object, too long, or a known type with wrongly
///   typed fields.
pub fn decode_line<T: DeserializeOwned>(line: &str) -> Result<Option<T>, CoreError> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    if line.len() > MAX_LINE_BYTES {
        return Err(CoreError::Ipc("line exceeds the size limit".into()));
    }
    match serde_json::from_str::<T>(line) {
        Ok(msg) => Ok(Some(msg)),
        Err(err) => {
            let value: serde_json::Value =
                serde_json::from_str(line).map_err(|e| CoreError::Ipc(e.to_string()))?;
            if !value.is_object() {
                return Err(CoreError::Ipc("message is not a JSON object".into()));
            }
            let text = err.to_string();
            if text.contains("unknown variant") {
                Ok(None)
            } else {
                Err(CoreError::Ipc(text))
            }
        }
    }
}

/// Splits a byte stream into lines without tying the protocol to an I/O type.
///
/// Feed whatever the socket returned with [`LineBuffer::push`], then drain
/// complete lines with [`LineBuffer::next_line`].
#[derive(Debug, Default)]
pub struct LineBuffer {
    buf: Vec<u8>,
    scanned: usize,
}

impl LineBuffer {
    /// An empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends received bytes.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete line without its terminator, `Ok(None)` when more
    /// bytes are needed. An over-long or non-UTF-8 line is an error and is
    /// discarded so the stream can continue.
    pub fn next_line(&mut self) -> Result<Option<String>, CoreError> {
        match self.buf[self.scanned..].iter().position(|b| *b == b'\n') {
            Some(offset) => {
                let end = self.scanned + offset;
                let mut line: Vec<u8> = self.buf.drain(..=end).collect();
                self.scanned = 0;
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.len() > MAX_LINE_BYTES {
                    return Err(CoreError::Ipc("line exceeds the size limit".into()));
                }
                String::from_utf8(line)
                    .map(Some)
                    .map_err(|_| CoreError::Ipc("line is not UTF-8".into()))
            }
            None => {
                self.scanned = self.buf.len();
                if self.buf.len() > MAX_LINE_BYTES {
                    self.buf.clear();
                    self.scanned = 0;
                    return Err(CoreError::Ipc("line exceeds the size limit".into()));
                }
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::{SignInState, WaitingCall};
    use crate::nav::{DestinationSource, GeoPoint, NavDelivery, Turn, TurnKind};

    #[test]
    fn commands_have_a_stable_wire_form() {
        let line = encode_line(&ShellCommand::Hello {
            version: IPC_VERSION,
        })
        .unwrap();
        assert_eq!(line, "{\"cmd\":\"hello\",\"version\":1}\n");
        let line = encode_line(&ShellCommand::Music(MusicCommand::Pause)).unwrap();
        assert_eq!(line, "{\"cmd\":\"music\",\"op\":\"pause\"}\n");
        let line = encode_line(&ShellCommand::Launch { app: AppId::Waze }).unwrap();
        assert_eq!(line, "{\"cmd\":\"launch\",\"app\":{\"app\":\"waze\"}}\n");
        let line = encode_line(&ShellCommand::Spotify(SpotifyCommand::SignIn {
            account: SpotifyAccount::ConnectDevice,
        }))
        .unwrap();
        assert_eq!(
            line.trim_end(),
            r#"{"cmd":"spotify","op":"sign_in","account":"connect_device"}"#
        );
        let parsed: ShellCommand = decode_line(r#"{"cmd":"assistant","start":true}"#)
            .unwrap()
            .unwrap();
        assert_eq!(parsed, ShellCommand::Assistant { start: true });
        let line = encode_line(&ShellCommand::SwitchScreenSize).unwrap();
        assert_eq!(line, "{\"cmd\":\"switch_screen_size\"}\n");
    }

    #[test]
    fn every_command_round_trips() {
        let dest = Destination::from_coords(
            "Franklin Barbecue",
            GeoPoint::new(30.2701, -97.7313),
            DestinationSource::Screen,
        );
        let commands = vec![
            ShellCommand::RestartApp {
                app: AppId::Android("org.example.app".into()),
            },
            ShellCommand::RestartAll,
            ShellCommand::TurnMapWithCar,
            ShellCommand::GoHome,
            ShellCommand::Zoom { percent: 125 },
            ShellCommand::SwitchScreenSize,
            ShellCommand::ScreenChanged { app: AppId::Search },
            ShellCommand::Suggest {
                request_id: 1,
                text: "fra".into(),
                session: "s".into(),
            },
            ShellCommand::Navigate {
                request_id: 2,
                input: DestinationInput::Known {
                    destination: dest.clone(),
                },
                app: Some(NavApp::GoogleMaps),
                action: NavAction::Navigate,
            },
            ShellCommand::Navigate {
                request_id: 3,
                input: DestinationInput::Text {
                    text: "home".into(),
                },
                app: None,
                action: NavAction::Preview,
            },
            ShellCommand::CancelNavigation,
            ShellCommand::FindFuel { request_id: 4 },
            ShellCommand::GetRecents,
            ShellCommand::ResolveArrival {
                id: dest.id,
                accept: true,
            },
            ShellCommand::TypeText { text: "abc".into() },
            ShellCommand::Video(VideoCommand::Seek {
                to: SeekTo::Relative { seconds: 30.0 },
            }),
            ShellCommand::Video(VideoCommand::Play {
                target: VideoTarget::Search {
                    query: "trail".into(),
                },
            }),
            ShellCommand::Call(CallCommand::Dial {
                number: "+15125550100".into(),
            }),
            ShellCommand::Call(CallCommand::RejectWaiting),
            ShellCommand::Call(CallCommand::Swap),
            ShellCommand::Call(CallCommand::SetAudio { in_car: true }),
            ShellCommand::Call(CallCommand::HangUpAll),
            ShellCommand::Call(CallCommand::ReadLists),
            ShellCommand::Spotify(SpotifyCommand::SignIn {
                account: SpotifyAccount::WebApi,
            }),
            ShellCommand::Spotify(SpotifyCommand::GetStatus),
            ShellCommand::Launch {
                app: AppId::YouTube,
            },
            ShellCommand::AccountBack,
            ShellCommand::Pairing(PairingCommand::ConfirmBluetoothPasskey { accept: true }),
            ShellCommand::Wifi(WifiCommand::Look),
            ShellCommand::Wifi(WifiCommand::SetOn { on: false }),
            ShellCommand::Wifi(WifiCommand::Join {
                name: "Truck \"5\"".into(),
                password: Some(crate::wifi::WifiPassword::new(" [p] \\ \"q\" ")),
                hidden: true,
            }),
            ShellCommand::Wifi(WifiCommand::Forget {
                name: "Truck".into(),
            }),
            ShellCommand::SetSetting {
                key: "nav.default_app".into(),
                value: serde_json::json!("waze"),
            },
            ShellCommand::GetSettings,
            ShellCommand::Ping,
        ];
        for c in commands {
            let line = encode_line(&c).unwrap();
            assert!(line.ends_with('\n') && !line[..line.len() - 1].contains('\n'));
            assert_eq!(decode_line::<ShellCommand>(&line).unwrap().unwrap(), c);
        }
    }

    #[test]
    fn events_round_trip() {
        let dest = Destination::from_query("coffee", DestinationSource::Shortcut);
        let events = vec![
            ShellEvent::Wifi(WifiState {
                available: true,
                on: true,
                joined: Some("Truck".into()),
                failed: Some(("Home".into(), crate::wifi::WifiTrouble::OutOfRange)),
                networks: vec![crate::wifi::WifiNetwork {
                    name: "Truck".into(),
                    bars: 3,
                    known: true,
                    ..Default::default()
                }],
                ..WifiState::default()
            }),
            ShellEvent::Hello {
                version: IPC_VERSION,
            },
            ShellEvent::Link(LinkStatus::default()),
            ShellEvent::Display {
                display: DisplayInfo::new(1920, 720, 30),
            },
            ShellEvent::Display {
                display: DisplayInfo {
                    largest: Some((1920, 882)),
                    other_area: Some(1),
                    ..DisplayInfo::new(1334, 882, 30)
                },
            },
            ShellEvent::Vehicle {
                state: Box::default(),
                motion: MotionState::Unknown,
            },
            ShellEvent::Gates {
                keyboard_allowed: true,
                video_allowed: true,
            },
            ShellEvent::Foreground {
                app: AppId::YouTube,
            },
            ShellEvent::NavResult {
                request_id: 9,
                result: Ok(NavOutcome {
                    status: NavDelivery::Started,
                    destination: dest.clone(),
                    app: NavApp::Waze,
                    candidates: vec![],
                    reason: None,
                }),
            },
            ShellEvent::NavResult {
                request_id: 10,
                result: Err(ServiceError::unavailable("Waydroid is starting")),
            },
            ShellEvent::Arrival {
                destination: dest.clone(),
                timeout_s: 20,
            },
            ShellEvent::ContinueRoute {
                destination: dest,
                timeout_s: 60,
            },
            ShellEvent::Turns { guidance: None },
            ShellEvent::Turns {
                guidance: Some(Guidance {
                    turns: vec![Turn {
                        kind: TurnKind::Roundabout { exit: 2 },
                        road: Some("Main St".into()),
                        metres: None,
                    }],
                    metres_to_turn: Some(300),
                    arrival: Some(1_800_000_000),
                    ..Guidance::default()
                }),
            },
            ShellEvent::OpenAgain { app: AppId::Waze },
            ShellEvent::Starlink(StarlinkStatus {
                contact: crate::starlink::DishContact::Reached,
                state: crate::starlink::DishState::Online,
                latency_ms: Some(31.5),
                alerts: vec![crate::starlink::DishAlert::Roaming],
                ..StarlinkStatus::default()
            }),
            ShellEvent::Android(crate::android::AndroidStatus {
                phase: crate::android::AndroidPhase::Restarting,
                opening: Some(AppId::Waze),
                drawing: Some(AppId::Android("com.spotify.music".into())),
                fitting: Some(AppId::GoogleMaps),
            }),
            ShellEvent::NowPlaying { now: None },
            ShellEvent::Call(CallState::default()),
            ShellEvent::PhoneLists(PhoneLists {
                calls: vec![crate::apps::CallRecord {
                    number: Some("+15125550100".into()),
                    kind: crate::apps::CallKind::Missed,
                    at_clock_ms: Some(1),
                    ..crate::apps::CallRecord::default()
                }],
                ..PhoneLists::default()
            }),
            ShellEvent::Call(CallState {
                waiting: Some(WaitingCall {
                    number: Some("+15125550101".into()),
                    incoming: true,
                    ..WaitingCall::default()
                }),
                held: Some(WaitingCall::default()),
                can_hold: true,
                can_add: true,
                ..CallState::default()
            }),
            ShellEvent::Spotify(SpotifyStatus {
                web_api: SignInState::SignedIn,
                connect_device: SignInState::InProgress,
                detail: None,
            }),
            ShellEvent::Assistant(AssistantUiState::default()),
            ShellEvent::Pairing(PairingState::default()),
            ShellEvent::Settings(SettingsSnapshot {
                assistant_spend: Some(AssistantSpend {
                    today_usd: 0.25,
                    month_usd: 3.5,
                    daily_budget_usd: 2.0,
                }),
                ..SettingsSnapshot::default()
            }),
            ShellEvent::Toast {
                level: ToastLevel::Warning,
                text: "x".into(),
            },
            ShellEvent::CommandFailed {
                command: "music.play".into(),
                error: ServiceError::denied("no premium account"),
            },
            ShellEvent::Pong,
        ];
        for e in events {
            let line = encode_line(&e).unwrap();
            assert_eq!(decode_line::<ShellEvent>(&line).unwrap().unwrap(), e);
        }
    }

    #[test]
    fn unknown_messages_are_ignored_but_garbage_is_an_error() {
        assert!(decode_line::<ShellCommand>("").unwrap().is_none());
        assert!(
            decode_line::<ShellCommand>(r#"{"cmd":"from_the_future","x":1}"#)
                .unwrap()
                .is_none()
        );
        assert!(
            decode_line::<ShellEvent>(r#"{"event":"hologram"}"#)
                .unwrap()
                .is_none()
        );
        // Unknown extra fields on a known message are fine.
        assert_eq!(
            decode_line::<ShellCommand>(r#"{"cmd":"ping","extra":true}"#).unwrap(),
            Some(ShellCommand::Ping)
        );
        assert!(decode_line::<ShellCommand>("not json").is_err());
        assert!(decode_line::<ShellCommand>("[1,2]").is_err());
        assert!(decode_line::<ShellCommand>(r#"{"cmd":"hello","version":"one"}"#).is_err());
    }

    #[test]
    fn line_buffer_reassembles_fragments() {
        let mut lb = LineBuffer::new();
        lb.push(b"{\"cmd\":\"pi");
        assert!(lb.next_line().unwrap().is_none());
        lb.push(b"ng\"}\r\n{\"cmd\":\"go_home\"}\n{\"cmd\"");
        assert_eq!(lb.next_line().unwrap().unwrap(), r#"{"cmd":"ping"}"#);
        assert_eq!(lb.next_line().unwrap().unwrap(), r#"{"cmd":"go_home"}"#);
        assert!(lb.next_line().unwrap().is_none());
        lb.push(b":\"ping\"}\n");
        let line = lb.next_line().unwrap().unwrap();
        assert_eq!(
            decode_line::<ShellCommand>(&line).unwrap(),
            Some(ShellCommand::Ping)
        );
    }

    #[test]
    fn line_buffer_rejects_runaway_and_bad_utf8() {
        let mut lb = LineBuffer::new();
        lb.push(&vec![b'a'; MAX_LINE_BYTES + 1]);
        assert!(lb.next_line().is_err());
        lb.push(b"{\"cmd\":\"ping\"}\n");
        assert_eq!(lb.next_line().unwrap().unwrap(), r#"{"cmd":"ping"}"#);
        lb.push(&[0xff, 0xfe, b'\n']);
        assert!(lb.next_line().is_err());
        assert!(lb.next_line().unwrap().is_none());
    }
}
