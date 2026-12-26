//! Data types for the apps: launcher, music, video, phone and the assistant UI.

use std::fmt;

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
    /// A sign-in page in the kiosk browser. Opened by the daemon only, never a
    /// launcher entry.
    Browser,
    /// The Starlink page of the shell: the state of the dish, and the way to the account.
    Starlink,
    /// The Starlink account website in a browser window of its own. Opened from the
    /// Starlink page, never a launcher entry.
    StarlinkAccount,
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
                | Self::Starlink
        )
    }

    /// `true` for a website in a window of its own, where our keyboard types into the
    /// fields of the page. YouTube has its own ways.
    pub const fn is_web_page(&self) -> bool {
        matches!(self, Self::Browser | Self::StarlinkAccount)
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
            "starlink" | "dish" => Self::Starlink,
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

/// How the user arranged the launcher. Ids that no longer exist are kept, so an
/// Android app that is not up yet does not lose its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeLayout {
    /// Apps in the order of the grid. Apps that are missing here come last.
    #[serde(deserialize_with = "known_apps")]
    pub order: Vec<AppId>,
    /// Apps in the side bar, from top to bottom; at most [`HomeLayout::MAX_PINS`].
    /// Saved as `bar`: `pins` of older files only filled up a bar of the apps used
    /// last, so it says nothing about the four fixed places.
    #[serde(rename = "bar", deserialize_with = "bar_apps")]
    pub pins: Vec<AppId>,
    /// Apps that are not in the grid.
    #[serde(deserialize_with = "known_apps")]
    pub hidden: Vec<AppId>,
}

/// Reads a list of apps and leaves out what this version does not know. `None` when
/// it is no list, or when nothing in it is known.
fn read_apps<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<Vec<AppId>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        Known(AppId),
        Unknown(serde::de::IgnoredAny),
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum List {
        Apps(Vec<Entry>),
        Other(serde::de::IgnoredAny),
    }
    let List::Apps(entries) = List::deserialize(from)? else {
        return Ok(None);
    };
    let emptied = entries.is_empty();
    let known = entries.into_iter().filter_map(|entry| match entry {
        Entry::Known(app) => Some(app),
        Entry::Unknown(_) => None,
    });
    let known: Vec<AppId> = known.collect();
    Ok((emptied || !known.is_empty()).then_some(known))
}

fn known_apps<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<AppId>, D::Error> {
    Ok(read_apps(from)?.unwrap_or_default())
}

/// A bar that cannot be read is the usual one; one that was emptied stays empty.
fn bar_apps<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<AppId>, D::Error> {
    Ok(read_apps(from)?.unwrap_or_else(|| HomeLayout::default().pins))
}

impl Default for HomeLayout {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            pins: vec![AppId::Waze, AppId::Spotify, AppId::Phone, AppId::Assistant],
            hidden: Vec::new(),
        }
    }
}

impl HomeLayout {
    /// Places in the side bar.
    pub const MAX_PINS: usize = 4;
    /// Most entries kept in a list.
    const MAX_ENTRIES: usize = 64;

    /// `true` for an app that can have an icon.
    pub const fn can_place(app: &AppId) -> bool {
        !matches!(
            app,
            AppId::Home | AppId::NowPlaying | AppId::Browser | AppId::StarlinkAccount
        )
    }

    /// `true` for an app that may be hidden: without Settings nothing could be
    /// brought back, and the phone must stay reachable.
    pub const fn can_hide(app: &AppId) -> bool {
        Self::can_place(app) && !matches!(app, AppId::Settings | AppId::Phone)
    }

    /// Drops doubles and entries that are not allowed.
    #[must_use]
    pub fn tidy(self) -> Self {
        fn clean(list: Vec<AppId>, max: usize, allowed: fn(&AppId) -> bool) -> Vec<AppId> {
            let mut out: Vec<AppId> = Vec::new();
            for app in list {
                if out.len() < max && allowed(&app) && !out.contains(&app) {
                    out.push(app);
                }
            }
            out
        }
        Self {
            order: clean(self.order, Self::MAX_ENTRIES, Self::can_place),
            pins: clean(self.pins, Self::MAX_PINS, Self::can_place),
            hidden: clean(self.hidden, Self::MAX_ENTRIES, Self::can_hide),
        }
    }

    /// Puts `apps` in the user's order: first those in the grid, then the hidden.
    pub fn arrange(&self, apps: &[AppId]) -> (Vec<AppId>, Vec<AppId>) {
        let place = |app: &AppId| self.order.iter().position(|o| o == app);
        let mut all = apps.to_vec();
        all.sort_by_key(|app| place(app).unwrap_or(usize::MAX));
        all.into_iter().partition(|app| !self.hidden.contains(app))
    }

    /// Moves `app` to position `index` of the grid that `apps` make up.
    pub fn move_to(&mut self, apps: &[AppId], app: &AppId, index: usize) {
        let (mut shown, hidden) = self.arrange(apps);
        shown.retain(|a| a != app);
        // Apps that are unknown right now stay behind the one they followed.
        let mut order = std::mem::take(&mut self.order);
        for a in shown.iter().chain(&hidden) {
            if !order.contains(a) {
                order.push(a.clone());
            }
        }
        order.retain(|a| a != app);
        let at = |a: &AppId| order.iter().position(|o| o == a);
        let to = match shown.get(index) {
            Some(next) => at(next),
            None => shown.last().and_then(at).map(|i| i + 1),
        };
        order.insert(to.unwrap_or(0), app.clone());
        self.order = order;
    }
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
    /// The first artist's page, of a track or an album.
    #[serde(default)]
    pub artist_uri: Option<String>,
    /// The album's page, of a track.
    #[serde(default)]
    pub album_uri: Option<String>,
}

/// What happens at the end of a list or a song.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    /// The music ends, or goes on with something like it.
    #[default]
    Off,
    /// The list starts again.
    All,
    /// The song starts again.
    One,
}

/// A page of the music screen: the start page, the library, an artist, an album or
/// a playlist. Pages are named by a URI: `spotify:artist:…`, `spotify:album:…`,
/// `spotify:playlist:…`, or one of [`MusicPage::HOME`] and [`MusicPage::LIKED`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPage {
    /// The URI that was asked for.
    pub uri: String,
    /// Name of the artist, album or playlist.
    pub title: String,
    /// Artist and year of an album, owner of a playlist.
    #[serde(default)]
    pub subtitle: Option<String>,
    /// Cover or portrait.
    #[serde(default)]
    pub image_url: Option<String>,
    /// What Play starts; `None` for a page that is no music itself.
    #[serde(default)]
    pub play_uri: Option<String>,
    /// The page has a radio: [`crate::ipc::MusicCommand::Radio`] with `uri` starts it.
    #[serde(default)]
    pub radio: bool,
    /// The artist of an album.
    #[serde(default)]
    pub artist_uri: Option<String>,
    /// The rows and shelves, top to bottom; none is empty.
    #[serde(default)]
    pub sections: Vec<MusicSection>,
}

impl MusicPage {
    /// The start page: made for you, playlists, what was played last.
    pub const HOME: &'static str = "spotify:home";
    /// The songs the owner likes.
    pub const LIKED: &'static str = "spotify:collection";
    /// The library: the owner's playlists, artists and albums, a section for each.
    pub const LIBRARY: &'static str = "spotify:library";
}

/// A titled group of items on a [`MusicPage`]. Tracks are shown as a list, anything
/// else as a shelf of covers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicSection {
    /// Heading; empty for the songs of an album.
    pub title: String,
    /// The items.
    pub items: Vec<MusicItem>,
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
    /// An item of a list, so that the rest of the list follows it.
    InContext {
        /// The album or playlist.
        context: String,
        /// The track in it.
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
    /// The phone over Bluetooth (AVRCP metadata).
    Phone,
}

/// Music that played before the power was cut.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PickUp {
    /// The item; without it the player goes on with what it remembers.
    pub uri: Option<String>,
    /// The list it played from.
    pub context_uri: Option<String>,
    /// Where in the item, ms.
    pub position_ms: u64,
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
    /// The first artist's page.
    #[serde(default)]
    pub artist_uri: Option<String>,
    /// The album's page.
    #[serde(default)]
    pub album_uri: Option<String>,
    /// Plays in random order; `None` when not known.
    #[serde(default)]
    pub shuffle: Option<bool>,
    /// Repeats; `None` when not known.
    #[serde(default)]
    pub repeat: Option<RepeatMode>,
    /// The list it plays from ("Liked Songs"), when known.
    #[serde(default)]
    pub context_title: Option<String>,
    /// The page of that list.
    #[serde(default)]
    pub context_uri: Option<String>,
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
    /// The name of the device it plays on when that is not this one.
    #[serde(default)]
    pub device: Option<String>,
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

/// The text field that has the focus on the page in front.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TextField {
    /// A password field: its text is never reported, and it is not dictated to.
    pub secret: bool,
    /// What it holds now. Empty for a password field.
    pub text: String,
}

impl fmt::Debug for TextField {
    /// Never prints the text: it is something the user typed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextField")
            .field("secret", &self.secret)
            .finish_non_exhaustive()
    }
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
    /// The text field the user tapped on the page, if any.
    pub text_field: Option<TextField>,
}

impl VideoStatus {
    /// It plays, and with sound. A preview on the start page is muted.
    pub fn is_heard(&self) -> bool {
        self.playing && !self.muted && self.volume_pct != Some(0)
    }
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

/// A second call that rings while another one is in progress.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WaitingCall {
    /// Remote number.
    pub number: Option<String>,
    /// Remote name from the contacts.
    pub name: Option<String>,
    /// They called us, not we them.
    pub incoming: bool,
}

/// What the last read of a list of the phone (contacts, favourites, calls) brought.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactsRead {
    /// None has ended since the phone connected.
    #[default]
    NotYet,
    /// There were entries.
    Read,
    /// The phone sent an empty list.
    Empty,
    /// The service that reads them is not there.
    NotReady,
    /// The phone refused.
    Refused,
    /// The phone does not allow it.
    SwitchOff,
    /// The phone turned the link down.
    LinkTaken,
    /// No answer in time.
    Timeout,
    /// Anything else went wrong.
    Failed,
}

/// Phone and call state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CallState {
    /// A phone is connected over HFP.
    pub phone_connected: bool,
    /// Changes when another phone connects, and tells nothing else about it. 0 before
    /// the first one.
    pub phone: u64,
    /// Its Bluetooth name.
    pub phone_name: Option<String>,
    /// Call phase.
    pub status: CallStatus,
    /// Remote number.
    pub number: Option<String>,
    /// Remote name from the contacts.
    pub name: Option<String>,
    /// They called us, not we them.
    pub incoming: bool,
    /// When the call became active, ms since the Unix epoch.
    pub active_since_unix_ms: Option<u64>,
    /// Microphone muted by us.
    pub muted: bool,
    /// Cellular signal 0..=5 from HFP indicators.
    pub signal: Option<u8>,
    /// Phone battery 0..=5 from HFP indicators.
    pub battery: Option<u8>,
    /// A second call that rings while `status` describes the current one.
    pub waiting: Option<WaitingCall>,
    /// Another call, on hold behind the current one.
    pub held: Option<WaitingCall>,
    /// The phone link can hold and resume this call. Two calls can always be swapped.
    pub can_hold: bool,
    /// The phone link can dial another number during a connected call, which then goes
    /// on hold. Told of the link: whether a call allows it now is another question.
    pub can_add: bool,
    /// The sound of the connected call is in the car, not on the phone. `None` when
    /// the phone link cannot move it.
    pub audio_in_car: Option<bool>,
    /// The car's own Bluetooth seems to have the call. A guess from what the car does with
    /// its sound. Then `audio_in_car` is `Some(false)`: the sound does not come from us.
    pub car_has_call: bool,
    /// The link to the phone was lost in this call. It may go on at the phone, which
    /// is being connected again; until then it cannot be ended from here.
    pub link_lost: bool,
    /// How the last read of the contacts of this phone ended.
    pub contacts: ContactsRead,
    /// When contacts were read last since the start, ms since the Unix epoch.
    pub contacts_at_unix_ms: Option<u64>,
}

/// Spotify has two sign-ins, because it has two services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpotifyAccount {
    /// The Web API: library, search and transport commands.
    WebApi,
    /// The Connect device: the player on this Pi.
    ConnectDevice,
}

/// Where one sign-in stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInState {
    /// Cannot be used: turned off, not configured or not in this build.
    #[default]
    Unavailable,
    /// Nobody is signed in.
    SignedOut,
    /// The sign-in page is open and waits for the owner.
    InProgress,
    /// Signed in.
    SignedIn,
}

/// Both Spotify sign-ins, for the Settings screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SpotifyStatus {
    /// The Web API sign-in.
    pub web_api: SignInState,
    /// The sign-in of the player on this Pi.
    pub connect_device: SignInState,
    /// Why the last sign-in failed, or what is missing. Never a token or code.
    pub detail: Option<String>,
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

/// Which way a call went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallKind {
    /// The phone did not tell.
    #[default]
    Unknown,
    /// They called.
    Incoming,
    /// We called.
    Outgoing,
    /// They called and nobody answered.
    Missed,
}

/// A call from the history of the phone (PBAP). It is kept in memory only.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CallRecord {
    /// Name, from the record itself or from the contacts.
    pub name: Option<String>,
    /// The number, unless it was withheld.
    pub number: Option<String>,
    /// Which way it went.
    pub kind: CallKind,
    /// What the clock showed when it began, as milliseconds since the start of
    /// 1970 on that same clock.
    pub at_clock_ms: Option<u64>,
    /// That clock showed UTC. The iPhone's shows the time where the phone is, and
    /// does not say which zone that is.
    pub at_utc: bool,
}

/// The favourites and the newest calls of the phone, newest first. They live only
/// as long as the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PhoneLists {
    /// The favourites, in the order of the phone.
    pub favourites: Vec<Contact>,
    /// How the last read of the favourites ended.
    pub favourites_read: ContactsRead,
    /// The history.
    pub calls: Vec<CallRecord>,
    /// How the last read of the history ended.
    pub calls_read: ContactsRead,
    /// Somebody asked for the contacts by hand, and the answer is not there yet.
    pub contacts_asked: bool,
    /// The same for the favourites.
    pub favourites_asked: bool,
    /// The same for the history.
    pub calls_asked: bool,
}

impl PhoneLists {
    /// Marks all three lists as asked for, or not.
    pub const fn set_asked(&mut self, asked: bool) {
        self.contacts_asked = asked;
        self.favourites_asked = asked;
        self.calls_asked = asked;
    }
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

/// Estimated assistant cost, for the Settings screen.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AssistantSpend {
    /// Since local midnight, US dollars.
    pub today_usd: f32,
    /// Since the first of the month, US dollars.
    pub month_usd: f32,
    /// `assistant.daily_budget_usd` (0: no limit).
    pub daily_budget_usd: f32,
}

impl AssistantSpend {
    /// `true` when the budget of the day is used up.
    pub fn is_exhausted(&self) -> bool {
        self.daily_budget_usd > 0.0 && self.today_usd >= self.daily_budget_usd
    }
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

/// Where a dictation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationPhase {
    /// Not running. After a dictation the state holds its final text.
    #[default]
    Idle,
    /// Opening the microphone and the connection.
    Opening,
    /// Listening; the text grows.
    Listening,
    /// The user stopped speaking; waiting for the final text.
    Finishing,
}

/// Speech typed into a text field (the microphone button beside it).
#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationState {
    /// Phase.
    pub phase: DictationPhase,
    /// What was understood so far. Empty after a cancel.
    pub text: String,
    /// Why it failed, for the user.
    pub detail: Option<String>,
    /// Microphone level 0.0..=1.0.
    pub mic_level: f32,
}

impl fmt::Debug for DictationState {
    /// Never prints the text: dictated text is not logged.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DictationState")
            .field("phase", &self.phase)
            .field("detail", &self.detail)
            .finish_non_exhaustive()
    }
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
        // The sign-in page is an external window, and no voice command opens it.
        for page in [AppId::Browser, AppId::StarlinkAccount] {
            assert!(page.is_web_page() && !page.is_shell_screen() && !page.is_video());
            assert!(!HomeLayout::can_place(&page));
        }
        assert!(AppId::Starlink.is_shell_screen() && !AppId::Starlink.is_web_page());
        assert!(HomeLayout::can_place(&AppId::Starlink) && HomeLayout::can_hide(&AppId::Starlink));
        assert_eq!(AppId::parse_loose("Starlink"), Some(AppId::Starlink));
        assert_eq!(AppId::parse_loose("browser"), None);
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
    fn call_state_without_the_waiting_field_still_parses() {
        let s: CallState = serde_json::from_str(r#"{"status":"active"}"#).unwrap();
        assert_eq!(s.waiting, None);
    }

    #[test]
    fn budget_zero_means_no_limit() {
        let mut spend = AssistantSpend {
            today_usd: 5.0,
            month_usd: 9.0,
            daily_budget_usd: 0.0,
        };
        assert!(!spend.is_exhausted());
        spend.daily_budget_usd = 5.0;
        assert!(spend.is_exhausted());
        spend.daily_budget_usd = 5.5;
        assert!(!spend.is_exhausted());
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

    #[test]
    fn the_home_layout_keeps_places_and_refuses_nonsense() {
        let podcasts = AppId::Android("com.example.podcasts".into());
        let apps = [AppId::Search, AppId::Waze, AppId::YouTube, AppId::Settings];
        let mut layout = HomeLayout {
            order: vec![AppId::Waze, podcasts.clone(), AppId::Search],
            ..HomeLayout::default()
        };
        // Not in the list: last, in the usual order.
        let (shown, _) = layout.arrange(&apps);
        assert_eq!(
            shown,
            [AppId::Waze, AppId::Search, AppId::YouTube, AppId::Settings]
        );
        layout.move_to(&apps, &AppId::Settings, 0);
        layout.move_to(&apps, &AppId::Waze, 9);
        layout.hidden.push(AppId::YouTube);
        let (shown, hidden) = layout.arrange(&apps);
        assert_eq!(shown, [AppId::Settings, AppId::Search, AppId::Waze]);
        assert_eq!(hidden, [AppId::YouTube]);
        assert!(layout.order.contains(&podcasts), "it comes back in place");

        let wild = HomeLayout {
            order: vec![AppId::Waze, AppId::Browser, AppId::Waze],
            pins: vec![AppId::Waze; 9],
            hidden: vec![AppId::Settings, AppId::Phone, AppId::Waze],
        }
        .tidy();
        assert_eq!(wild.order, [AppId::Waze]);
        assert_eq!(wild.pins, [AppId::Waze]);
        assert_eq!(wild.hidden, [AppId::Waze]);
    }

    #[test]
    fn the_side_bar_is_read_from_old_new_and_damaged_settings() {
        let usual = HomeLayout::default().pins;
        let four = [AppId::Waze, AppId::Spotify, AppId::Phone, AppId::Assistant];
        assert_eq!(usual, four, "from top to bottom");
        let read = |text: &str| serde_json::from_str::<HomeLayout>(text).unwrap().tidy();
        // Before the places were fixed.
        let old = read(
            r#"{"order":[{"app":"waze"}],"hidden":[{"app":"youtube"}],
                "pins":[{"app":"assistant"},{"app":"phone"},{"app":"search"}]}"#,
        );
        assert_eq!(old.pins, usual);
        assert_eq!((old.order.len(), old.hidden.len()), (1, 1));
        assert_eq!(read("{}"), HomeLayout::default());
        for damaged in ["7", "null", r#""waze""#, r#"[{"app":"tetris"},3]"#] {
            let layout = read(&format!(
                r#"{{"order":[{{"app":"waze"}}],"bar":{damaged}}}"#
            ));
            assert_eq!(layout.pins, usual, "{damaged}");
            assert_eq!(layout.order, [AppId::Waze], "the rest stays");
            let layout = read(&format!(r#"{{"order":{damaged},"hidden":{damaged}}}"#));
            assert_eq!(layout, HomeLayout::default());
        }
        let part = read(r#"{"bar":[{"app":"tetris"},{"app":"phone"},{"app":"home"}]}"#);
        assert_eq!(part.pins, [AppId::Phone]);
        assert!(read(r#"{"bar":[]}"#).pins.is_empty(), "emptied on purpose");

        let player = AppId::Android("com.spotify.music".into());
        let both = HomeLayout {
            pins: vec![player, AppId::Spotify],
            ..HomeLayout::default()
        };
        let text = serde_json::to_string(&both).unwrap();
        assert_eq!(read(&text), both, "the built-in player is another entry");
    }
}
