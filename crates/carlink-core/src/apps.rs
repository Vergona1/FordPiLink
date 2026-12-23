//! Data types for the apps: launcher, music, video, phone and the assistant UI.

use serde::{Deserialize, Serialize};

use crate::nav::NavApp;

/// Everything that can own the screen.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "app", content = "arg", rename_all = "snake_case")]
pub enum AppId {
    /// The launcher grid.
    Home,
    /// Destination search (our keyboard and autocomplete).
    Search,
    /// Waze in Waydroid.
    Waze,
    /// Google Maps in Waydroid.
    GoogleMaps,
    /// Spotify (our now-playing UI over the Web API).
    Spotify,
    /// YouTube in the Chromium kiosk.
    #[serde(rename = "youtube", alias = "you_tube")]
    YouTube,
    /// Phone: keypad, contacts, call screen.
    Phone,
    /// Assistant overlay.
    Assistant,
    /// Now playing.
    NowPlaying,
    /// Settings and pairing.
    Settings,
    /// Any other Android app by package name.
    Android(String),
}

impl AppId {
    /// The navigation app this id stands for, if any.
    pub const fn nav_app(&self) -> Option<NavApp> {
        match self {
            Self::Waze => Some(NavApp::Waze),
            Self::GoogleMaps => Some(NavApp::GoogleMaps),
            _ => None,
        }
    }

    /// The id of a navigation app.
    pub const fn from_nav_app(app: NavApp) -> Self {
        match app {
            NavApp::Waze => Self::Waze,
            NavApp::GoogleMaps => Self::GoogleMaps,
        }
    }

    /// `true` for apps that show moving video (subject to
    /// `safety.allow_video_in_motion`).
    pub const fn is_video(&self) -> bool {
        matches!(self, Self::YouTube)
    }

    /// `true` when the app is drawn by `carlink-shell` itself rather than by
    /// an external window (Waydroid, Chromium).
    pub const fn is_shell_screen(&self) -> bool {
        matches!(
            self,
            Self::Home
                | Self::Search
                | Self::Spotify
                | Self::Phone
                | Self::Assistant
                | Self::NowPlaying
                | Self::Settings
        )
    }

    /// Parses the loose names used by voice and HTTP ("google maps", "you tube").
    pub fn parse_loose(text: &str) -> Option<Self> {
        let key: String = text
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_lowercase();
        Some(match key.as_str() {
            "home" | "launcher" => Self::Home,
            "search" | "destination" | "destinationsearch" => Self::Search,
            "waze" => Self::Waze,
            "googlemaps" | "gmaps" | "maps" => Self::GoogleMaps,
            "spotify" | "music" => Self::Spotify,
            "youtube" => Self::YouTube,
            "phone" | "calls" | "dialer" => Self::Phone,
            "assistant" => Self::Assistant,
            "nowplaying" => Self::NowPlaying,
            "settings" => Self::Settings,
            _ => return None,
        })
    }
}

/// A launcher entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    /// The app.
    pub id: AppId,
    /// Title under the icon.
    pub title: String,
    /// Installed and startable.
    pub available: bool,
    /// Currently running.
    pub running: bool,
}

/// Kinds of Spotify items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MusicKind {
    /// A song.
    Track,
    /// An album.
    Album,
    /// A playlist.
    Playlist,
    /// An artist.
    Artist,
    /// A podcast show.
    Show,
    /// A podcast episode.
    Episode,
}

/// A search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicItem {
    /// What it is.
    pub kind: MusicKind,
    /// Provider URI (`spotify:track:…`).
    pub uri: String,
    /// Title.
    pub title: String,
    /// Artist, owner or publisher.
    #[serde(default)]
    pub subtitle: Option<String>,
    /// Length in milliseconds for tracks and episodes.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Cover image URL.
    #[serde(default)]
    pub image_url: Option<String>,
}

/// What to play.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MusicTarget {
    /// A known URI.
    Uri {
        /// Provider URI.
        uri: String,
    },
    /// The best match for a search.
    Search {
        /// Free text ("Tom Petty Wildflowers").
        query: String,
        /// Restrict the kind; best match of any kind when `None`.
        #[serde(default)]
        kind: Option<MusicKind>,
    },
}

/// Which player a now-playing record describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSource {
    /// Spotify.
    Spotify,
    /// YouTube in Chromium.
    #[serde(rename = "youtube")]
    YouTube,
    /// The iPhone over Bluetooth (AVRCP metadata), if ever bridged.
    Phone,
}

/// What is playing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NowPlaying {
    /// The player.
    pub source: MediaSource,
    /// Title.
    pub title: String,
    /// Artist or channel.
    #[serde(default)]
    pub artist: Option<String>,
    /// Album.
    #[serde(default)]
    pub album: Option<String>,
    /// Provider URI or URL.
    #[serde(default)]
    pub uri: Option<String>,
    /// Cover image URL.
    #[serde(default)]
    pub image_url: Option<String>,
    /// Length in milliseconds.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Position in milliseconds at `updated_unix_ms`.
    #[serde(default)]
    pub position_ms: Option<u64>,
    /// Playing (true) or paused.
    pub playing: bool,
    /// Player volume 0..=100.
    #[serde(default)]
    pub volume_pct: Option<u8>,
    /// Saved to the library.
    #[serde(default)]
    pub liked: Option<bool>,
    /// When this record was taken, ms since the Unix epoch.
    #[serde(default)]
    pub updated_unix_ms: u64,
}

/// A YouTube search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoItem {
    /// Video id.
    pub id: String,
    /// Title.
    pub title: String,
    /// Channel.
    #[serde(default)]
    pub channel: Option<String>,
    /// Length in seconds.
    #[serde(default)]
    pub duration_s: Option<u32>,
    /// Watch URL.
    pub url: String,
}

/// What to play in the video player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VideoTarget {
    /// A video id.
    Id {
        /// The id.
        id: String,
    },
    /// A watch or playlist URL (YouTube hosts only; the player checks).
    Url {
        /// The URL.
        url: String,
    },
    /// The first result of a search.
    Search {
        /// Free text.
        query: String,
    },
}

/// A seek request.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SeekTo {
    /// Jump to a position.
    Absolute {
        /// Seconds from the start.
        seconds: f64,
    },
    /// Skip forward (positive) or back (negative).
    Relative {
        /// Seconds.
        seconds: f64,
    },
}

/// State of the video player.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoStatus {
    /// The player window exists.
    pub open: bool,
    /// Title of the current video.
    pub title: Option<String>,
    /// Current URL.
    pub url: Option<String>,
    /// Playing (true) or paused.
    pub playing: bool,
    /// Muted.
    pub muted: bool,
    /// Volume 0..=100.
    pub volume_pct: Option<u8>,
    /// Position in seconds.
    pub position_s: Option<f64>,
    /// Length in seconds.
    pub duration_s: Option<f64>,
    /// Fullscreen.
    pub fullscreen: bool,
}

/// Phase of the phone call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStatus {
    /// No call.
    #[default]
    Idle,
    /// Ringing in.
    Incoming,
    /// Outgoing, not yet ringing.
    Dialing,
    /// Outgoing, remote is ringing.
    Alerting,
    /// Connected.
    Active,
    /// On hold.
    Held,
}

impl CallStatus {
    /// `true` when a call exists in any phase (blocks the assistant, pauses media).
    pub const fn is_in_call(self) -> bool {
        !matches!(self, Self::Idle)
    }

    /// `true` when call audio should flow (the telephony stream is wanted).
    pub const fn wants_audio(self) -> bool {
        matches!(self, Self::Active | Self::Alerting | Self::Dialing)
    }
}

/// Phone and call state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CallState {
    /// A phone is connected over HFP.
    pub phone_connected: bool,
    /// Its Bluetooth name.
    pub phone_name: Option<String>,
    /// Call phase.
    pub status: CallStatus,
    /// Remote number.
    pub number: Option<String>,
    /// Remote name from the contacts.
    pub name: Option<String>,
    /// When the call became active, ms since the Unix epoch.
    pub active_since_unix_ms: Option<u64>,
    /// Microphone muted by us.
    pub muted: bool,
    /// Cellular signal 0..=5 from HFP indicators.
    pub signal: Option<u8>,
    /// Phone battery 0..=5 from HFP indicators.
    pub battery: Option<u8>,
}

/// One number of a contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneNumber {
    /// "mobile", "home", "work" or empty.
    #[serde(default)]
    pub label: String,
    /// The number as stored.
    pub number: String,
}

/// A contact from the phone book (PBAP).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    /// Display name.
    pub name: String,
    /// Numbers.
    pub numbers: Vec<PhoneNumber>,
    /// Postal address, when the phone book has one (a navigation target).
    #[serde(default)]
    pub address: Option<String>,
}

/// Phase of the assistant, for the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPhase {
    /// Closed.
    #[default]
    Idle,
    /// Opening the audio stream and the network session.
    Opening,
    /// Listening to the car microphone.
    Listening,
    /// Waiting for the model or running tools.
    Thinking,
    /// Speaking the reply.
    Speaking,
    /// Failed; `detail` says why.
    Error,
}

/// What the assistant overlay shows.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AssistantUiState {
    /// Phase.
    pub phase: AssistantPhase,
    /// Live transcript of the user.
    pub user_text: String,
    /// Reply text so far.
    pub assistant_text: String,
    /// Tool currently running ("spotify_play"), for the activity line.
    pub active_tool: Option<String>,
    /// Short status or error text.
    pub detail: Option<String>,
    /// Microphone level 0.0..=1.0 for the animation.
    pub mic_level: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_ids() {
        assert_eq!(AppId::parse_loose("Google Maps"), Some(AppId::GoogleMaps));
        assert_eq!(AppId::parse_loose("you-tube"), Some(AppId::YouTube));
        assert_eq!(AppId::parse_loose("tetris"), None);
        assert_eq!(AppId::Waze.nav_app(), Some(NavApp::Waze));
        assert_eq!(AppId::from_nav_app(NavApp::GoogleMaps), AppId::GoogleMaps);
        assert!(AppId::YouTube.is_video());
        assert!(!AppId::Waze.is_shell_screen());
        let json = serde_json::to_string(&AppId::Android("com.example".into())).unwrap();
        assert_eq!(json, r#"{"app":"android","arg":"com.example"}"#);
        assert_eq!(
            serde_json::to_string(&AppId::Home).unwrap(),
            r#"{"app":"home"}"#
        );
        assert_eq!(
            serde_json::from_str::<AppId>(r#"{"app":"youtube"}"#).unwrap(),
            AppId::YouTube
        );
    }

    #[test]
    fn call_status_helpers() {
        assert!(!CallStatus::Idle.is_in_call());
        assert!(CallStatus::Incoming.is_in_call());
        assert!(!CallStatus::Incoming.wants_audio());
        assert!(CallStatus::Active.wants_audio());
    }

    #[test]
    fn targets_round_trip() {
        let t = MusicTarget::Search {
            query: "Wildflowers".into(),
            kind: Some(MusicKind::Album),
        };
        let json = serde_json::to_string(&t).unwrap();
        assert_eq!(serde_json::from_str::<MusicTarget>(&json).unwrap(), t);
        let v: VideoTarget = serde_json::from_str(r#"{"type":"search","query":"bronco"}"#).unwrap();
        assert_eq!(
            v,
            VideoTarget::Search {
                query: "bronco".into()
            }
        );
        let s: SeekTo = serde_json::from_str(r#"{"type":"relative","seconds":-10}"#).unwrap();
        assert_eq!(s, SeekTo::Relative { seconds: -10.0 });
    }
}
