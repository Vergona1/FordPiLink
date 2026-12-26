//! Configuration of everything on the Pi side: media pipeline, apps,
//! navigation, the phone-facing HTTP API, Bluetooth phone and vehicle data.

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};

use crate::nav::NavApp;

/// `[media]`: capture, encoder, touch injection and PipeWire audio
/// (spec 05 §3-4, spec 06 §7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    /// Wayland socket of the headless compositor (`WAYLAND_DISPLAY`).
    pub wayland_display: String,
    /// `XDG_RUNTIME_DIR` of the session user; from the environment when `None`.
    pub xdg_runtime_dir: Option<PathBuf>,
    /// Screen capture protocol.
    pub capture: CaptureBackend,
    /// H.264 encoder implementation.
    pub encoder: EncoderBackend,
    /// Pin the encoder thread to this CPU core; any core when `None`.
    pub encoder_core: Option<usize>,
    /// Encoder threads. Keep 1 for the lowest delay: the external encoder always
    /// writes one slice per frame, so more threads hold back whole frames.
    pub encoder_threads: u8,
    /// The coarsest step of the built-in encoder's quantiser, 26 to 51. Less keeps a
    /// moving map clearer, and such pictures get larger and take longer to encode. 51 is
    /// no limit.
    #[serde(deserialize_with = "encoder_max_qp")]
    pub encoder_max_qp: u8,
    /// `ffmpeg` executable of the external encoder.
    pub ffmpeg_path: PathBuf,
    /// x264 preset of the external encoder (`ultrafast` to `medium`).
    pub x264_preset: String,
    /// Name of the compositor's headless output that is captured.
    pub output_name: String,
    /// Pictures a second that the compositor and every app draw. 0: as many as the
    /// car gets. More costs computing time and makes a touch show a little sooner.
    pub output_hz: u32,
    /// Name of the uinput touch device.
    pub touch_device_name: String,
    /// Contacts advertised by the uinput device.
    pub touch_max_contacts: u8,
    /// `pw-cat` executable.
    pub pw_cat_path: PathBuf,
    /// `pw-link` executable.
    pub pw_link_path: PathBuf,
    /// `pw-cli` executable (creates the null sinks).
    pub pw_cli_path: PathBuf,
    /// Sink apps play music and video sound into.
    pub media_sink: String,
    /// Sink for navigation prompts.
    pub nav_sink: String,
    /// Sink for ringtone and chimes.
    pub alert_sink: String,
    /// Sink the phone-call downlink is played into.
    pub telephony_sink: String,
    /// Source that carries the car microphone to the call uplink.
    pub car_mic_source: String,
    /// Capture block size for `pw-cat`, ms.
    pub audio_block_ms: u32,
    /// Stop sending media audio after this much continuous digital silence, ms
    /// (0: never).
    pub silence_gate_ms: u32,
}

/// What `encoder_max_qp` may be.
const ENCODER_MAX_QP: std::ops::RangeInclusive<u8> = 26..=51;

fn encoder_max_qp<'de, D: serde::Deserializer<'de>>(de: D) -> Result<u8, D::Error> {
    let qp = u8::deserialize(de)?;
    Ok(qp.clamp(*ENCODER_MAX_QP.start(), *ENCODER_MAX_QP.end()))
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            wayland_display: "wayland-carlink".into(),
            xdg_runtime_dir: None,
            capture: CaptureBackend::Auto,
            encoder: EncoderBackend::Auto,
            encoder_core: None,
            encoder_threads: 1,
            encoder_max_qp: 42,
            ffmpeg_path: PathBuf::from("ffmpeg"),
            x264_preset: "superfast".into(),
            output_name: "HEADLESS-1".into(),
            output_hz: 0,
            touch_device_name: "carlink-touch".into(),
            touch_max_contacts: 5,
            pw_cat_path: PathBuf::from("pw-cat"),
            pw_link_path: PathBuf::from("pw-link"),
            pw_cli_path: PathBuf::from("pw-cli"),
            media_sink: "carlink_media".into(),
            nav_sink: "carlink_nav".into(),
            alert_sink: "carlink_alert".into(),
            telephony_sink: "carlink_tel_out".into(),
            car_mic_source: "carlink_car_mic".into(),
            audio_block_ms: 10,
            silence_gate_ms: 3_000,
        }
    }
}

/// Screen capture protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureBackend {
    /// `ext-image-copy-capture-v1` when offered, else `wlr-screencopy`.
    Auto,
    /// `ext-image-copy-capture-v1`.
    ExtImageCopyCapture,
    /// `wlr-screencopy-unstable-v1`.
    WlrScreencopy,
    /// A generated test pattern (bench without a compositor).
    TestPattern,
}

/// H.264 encoder implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderBackend {
    /// The best one compiled in.
    Auto,
    /// OpenH264 (cargo feature `openh264`).
    Openh264,
    /// An external encoder process fed over pipes (`encoder_command`-style
    /// fallbacks are owned by `carlink-media`).
    External,
}

/// `[shell]`: the UI process and its IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellConfig {
    /// Title of the UI window.
    pub title: String,
    /// Loopback address the daemon listens on for the shell.
    pub ipc_addr: String,
    /// Start the shell from the daemon (false when systemd starts it).
    pub spawn: bool,
    /// Shell executable.
    pub command: PathBuf,
    /// Window size on the bench, when no car display is known.
    pub dev_width: u32,
    /// See `dev_width`.
    pub dev_height: u32,
    /// Theme selection: dark until the owner chooses another.
    pub theme: ThemeMode,
    /// UI scale factor; derived from the display's physical size when `None`.
    pub scale: Option<f32>,
    /// Smallest touch target edge, in millimetres on the glass.
    pub min_touch_target_mm: f32,
    /// Show the arrival banner this long, s.
    pub arrival_banner_s: u32,
    /// How large the Android apps draw, per cent, 50 to 200.
    #[serde(deserialize_with = "app_size_pct")]
    pub app_size_pct: u16,
    /// How fine Waze and Google Maps draw.
    pub map_quality: MapQuality,
    /// Plain cuts in place of movement.
    pub reduce_motion: bool,
    /// A card over an app takes only the touches on itself; the map beside it stays
    /// usable. Not tried in the car yet.
    pub touch_beside_cards: bool,
    /// The arranged launcher. Not a key of the file: the daemon keeps it with the
    /// other choices made on the car screen.
    #[serde(skip)]
    pub home: crate::apps::HomeLayout,
}

impl ShellConfig {
    /// The part that is shown and changed on the car screen.
    pub fn look(&self) -> ShellLook {
        ShellLook {
            theme: self.theme,
            app_size_pct: self.app_size_pct,
            map_quality: self.map_quality,
            reduce_motion: self.reduce_motion,
            home: self.home.clone(),
        }
    }
}

/// What the user chose for the look of the car screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellLook {
    /// `shell.theme`.
    pub theme: ThemeMode,
    /// `shell.app_size_pct`.
    pub app_size_pct: u16,
    /// `shell.map_quality`.
    pub map_quality: MapQuality,
    /// `shell.reduce_motion`.
    pub reduce_motion: bool,
    /// The arranged launcher.
    pub home: crate::apps::HomeLayout,
}

impl Default for ShellLook {
    fn default() -> Self {
        ShellConfig::default().look()
    }
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            title: crate::PRODUCT_NAME.into(),
            ipc_addr: "127.0.0.1:8790".into(),
            spawn: true,
            command: PathBuf::from("/usr/local/bin/carlink-shell"),
            dev_width: 1280,
            dev_height: 720,
            theme: ThemeMode::default(),
            scale: None,
            min_touch_target_mm: 12.0,
            arrival_banner_s: 20,
            app_size_pct: 100,
            map_quality: MapQuality::default(),
            reduce_motion: false,
            touch_beside_cards: false,
            home: crate::apps::HomeLayout::default(),
        }
    }
}

/// Light/dark selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// Follow the car's night mode.
    Auto,
    /// Always light.
    Light,
    /// Always dark.
    #[default]
    Dark,
}

/// How fine the apps from Android draw. A finer map has fewer pictures per second:
/// the graphics chip of the Pi is the limit. The size of texts does not change.
///
/// Measured on the Pi with a moving Waze map in the usual part of the screen: 26.6
/// pictures a second at 80 per cent, 22.7 at 90. A question of Waze covered a part of the
/// map during both, so the true numbers may be lower. The wide part was not measured with
/// the scale of [`Self::Sharp`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MapQuality {
    /// Begins like [`Self::Sharp`]; `carlink_apps::sharpness` makes a map less fine
    /// that stays below 20 pictures a second.
    #[default]
    Automatic,
    /// The finest picture. It moves less smoothly than the others.
    Sharp,
    /// Between the two.
    Balanced,
    /// The softest picture and the smoothest movement.
    Smooth,
}

impl MapQuality {
    /// All of them, in the order of the settings.
    pub const ALL: [Self; 4] = [Self::Automatic, Self::Sharp, Self::Balanced, Self::Smooth];

    /// The scales Android draws with in the usual and in the wide part of the screen, per
    /// cent, from those that are configured for [`Self::Balanced`]. The wide part has
    /// more points already, so it gets a smaller step. How large that may be is a guess
    /// until it is measured.
    pub fn scales(self, usual: u16, wide: u16) -> (u16, u16) {
        let (usual, wide) = match self {
            Self::Automatic | Self::Sharp => (usual.saturating_add(10), wide.saturating_add(5)),
            Self::Balanced => (usual, wide),
            Self::Smooth => (usual.saturating_sub(10), wide.saturating_sub(10)),
        };
        let fits = |scale: u16| scale.clamp(*RENDER_SCALE_PCT.start(), *RENDER_SCALE_PCT.end());
        (fits(usual), fits(wide))
    }
}

/// `[apps]`: Waydroid, YouTube and Spotify (spec 06).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppsConfig {
    /// Android container.
    pub waydroid: WaydroidConfig,
    /// YouTube in Chromium.
    pub youtube: YouTubeConfig,
    /// Starlink: the dish and the account.
    pub starlink: StarlinkConfig,
    /// Spotify.
    pub spotify: SpotifyConfig,
}

/// `[apps.waydroid]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WaydroidConfig {
    /// Use Waydroid at all.
    pub enabled: bool,
    /// `waydroid` executable.
    pub command: PathBuf,
    /// Start the container session at boot (true) or on first use. At boot means with
    /// the first picture on the car, or 12 s after the daemon.
    pub start_at_boot: bool,
    /// Give the container this long to become ready, s.
    pub ready_timeout_s: u32,
    /// Width of the dock beside Android, px (the dock-width option of
    /// `install.sh`, and the side bar of the shell).
    pub dock_px: u32,
    /// Fire intents with `am start` through `waydroid shell` (true) or with
    /// `waydroid app intent` (false, no package targeting).
    pub use_am_start: bool,
    /// Extra Android packages shown in the launcher: `(package, title)`.
    pub extra_apps: Vec<(String, String)>,
    /// Feed our position to Android as mock location.
    pub mock_location: bool,
    /// How the mock location reaches Android.
    pub mock_location_method: MockLocationMethod,
    /// Android package of the companion location service.
    pub companion_package: String,
    /// Send Android even positions computed from the car's reports; off sends each
    /// report as it comes.
    pub smooth_location: bool,
    /// Positions per second for Android while `smooth_location` is on, 1 to 5.
    #[serde(deserialize_with = "location_hz")]
    pub location_hz: u8,
    /// How old a position of the car is when it reaches us, ms, 0 to 3000.
    #[serde(deserialize_with = "car_position_delay_ms")]
    pub car_position_delay_ms: u32,
    /// How large the picture is that Android draws, per cent of its place on the
    /// screen, 60 to 100. Android enlarges it, and everything keeps its size. Less
    /// makes maps smoother and a little softer. This is for the map quality "Balanced",
    /// and where "Automatic" begins; "Sharp" takes more and "Smooth" less, see
    /// [`MapQuality`].
    #[serde(deserialize_with = "render_scale_pct")]
    pub render_scale_pct: u16,
    /// The same while the car shows the wide part of its screen.
    #[serde(deserialize_with = "render_scale_pct")]
    pub render_scale_wide_pct: u16,
    /// No banners of notifications over the apps of Android, and no small floating map
    /// of Google Maps and Waze. The notifications still arrive. Off takes it back.
    pub quiet_apps: bool,
    /// After a change of size the map app in front is hidden and shown again inside
    /// Android, so that it draws its map anew. Android's own home screen is seen for that
    /// moment. Only for tests: the empty map of Waze it was made for came from a damaged
    /// file, and this does not help against that.
    pub redraw_after_resize: bool,
}

/// What `render_scale_pct` may be.
const RENDER_SCALE_PCT: std::ops::RangeInclusive<u16> = 60..=100;

fn render_scale_pct<'de, D: Deserializer<'de>>(from: D) -> Result<u16, D::Error> {
    let percent = u16::deserialize(from)?;
    if RENDER_SCALE_PCT.contains(&percent) {
        return Ok(percent);
    }
    Err(serde::de::Error::custom(
        "render_scale_pct and render_scale_wide_pct must be 60 to 100",
    ))
}

fn app_size_pct<'de, D: Deserializer<'de>>(from: D) -> Result<u16, D::Error> {
    let percent = u16::deserialize(from)?;
    if (50..=200).contains(&percent) {
        return Ok(percent);
    }
    Err(serde::de::Error::custom("app_size_pct must be 50 to 200"))
}

fn location_hz<'de, D: Deserializer<'de>>(from: D) -> Result<u8, D::Error> {
    let hz = u8::deserialize(from)?;
    if (1..=5).contains(&hz) {
        return Ok(hz);
    }
    Err(serde::de::Error::custom("location_hz must be 1 to 5"))
}

fn car_position_delay_ms<'de, D: Deserializer<'de>>(from: D) -> Result<u32, D::Error> {
    let ms = u32::deserialize(from)?;
    if ms <= 3_000 {
        return Ok(ms);
    }
    Err(serde::de::Error::custom(
        "car_position_delay_ms must be 0 to 3000",
    ))
}

impl Default for WaydroidConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: PathBuf::from("waydroid"),
            start_at_boot: false,
            ready_timeout_s: 60,
            dock_px: 148,
            use_am_start: true,
            extra_apps: Vec::new(),
            mock_location: true,
            mock_location_method: MockLocationMethod::Auto,
            companion_package: "org.fordpilink.location".into(),
            smooth_location: true,
            location_hz: 2,
            car_position_delay_ms: 800,
            render_scale_pct: 80,
            render_scale_wide_pct: 70,
            quiet_apps: true,
            redraw_after_resize: false,
        }
    }
}

/// How the car's position reaches Android (spec 06 §1.3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MockLocationMethod {
    /// The companion service when it is installed, else the shell commands.
    Auto,
    /// Our companion Android service (speed and bearing included).
    Companion,
    /// `cmd location` through the root helper; its syntax is UNCONFIRMED.
    Shell,
}

/// `[apps.youtube]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct YouTubeConfig {
    /// Offer YouTube.
    pub enabled: bool,
    /// Chromium executable.
    pub chromium_command: PathBuf,
    /// Extra Chromium arguments.
    pub chromium_args: Vec<String>,
    /// Chromium profile directory (on the writable data partition).
    pub profile_dir: PathBuf,
    /// DevTools port on 127.0.0.1.
    pub devtools_port: u16,
    /// Start page.
    pub home_url: String,
    /// Hosts the player may navigate to.
    pub allowed_hosts: Vec<String>,
    /// Show the site in its dark theme, day and night.
    pub dark: bool,
    /// Size of the page in percent, so that its controls suit a finger. 150 fits
    /// the 1920x720 screen; use 100 on an 800x480 one.
    pub page_scale_pct: u16,
    /// Cap playback quality at this height in pixels (software decode budget).
    pub max_height: u32,
    /// When a Short has played to its end the next one comes. Else it repeats, as on the site.
    pub shorts_autoplay: bool,
    /// DevTools command timeout, ms.
    pub command_timeout_ms: u64,
}

impl Default for YouTubeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            chromium_command: PathBuf::from("chromium"),
            chromium_args: Vec::new(),
            profile_dir: PathBuf::from("/var/lib/carlink/chromium"),
            devtools_port: 9222,
            home_url: "https://www.youtube.com/".into(),
            allowed_hosts: vec![
                "www.youtube.com".into(),
                "m.youtube.com".into(),
                "youtube.com".into(),
                "youtu.be".into(),
                "music.youtube.com".into(),
                "accounts.google.com".into(),
            ],
            dark: true,
            page_scale_pct: 150,
            max_height: 720,
            shorts_autoplay: false,
            command_timeout_ms: 4_000,
        }
    }
}

/// `[apps.starlink]`: the state of the dish, and the account website in a browser window
/// of its own. The browser itself is the one of `[apps.youtube]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StarlinkConfig {
    /// Offer Starlink.
    pub enabled: bool,
    /// Where the account opens; https.
    pub account_url: String,
    /// Chromium profile of the account. The sign-in is kept in it.
    pub profile_dir: PathBuf,
    /// Address and port of the dish in its own network.
    pub dish_addr: String,
    /// Size of the account pages in percent, so that their controls suit a finger.
    pub page_scale_pct: u16,
    /// Ask the site for its dark look.
    pub dark: bool,
    /// The account window is closed after this many minutes behind another app, which
    /// gives its memory back. The sign-in stays.
    pub close_after_min: u32,
}

impl Default for StarlinkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            account_url: "https://starlink.com/account".into(),
            profile_dir: PathBuf::from("/var/lib/carlink/chromium-starlink"),
            dish_addr: "192.168.100.1:9200".into(),
            page_scale_pct: 150,
            dark: true,
            close_after_min: 10,
        }
    }
}

/// `[apps.spotify]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpotifyConfig {
    /// Offer Spotify.
    pub enabled: bool,
    /// Client id of the owner's Spotify developer app (not a secret).
    pub client_id: String,
    /// Redirect URI registered for that app.
    pub redirect_uri: String,
    /// File holding the OAuth refresh token (mode 0600); written by the login flow.
    pub refresh_token_file: PathBuf,
    /// Web API base URL.
    pub api_base: String,
    /// Accounts service base URL.
    pub accounts_base: String,
    /// Name of the Connect device to control (the in-process librespot device
    /// or any other device with this name).
    pub device_name: String,
    /// Run the in-process librespot Connect device (needs cargo feature
    /// `librespot`).
    pub connect_device: bool,
    /// Playback bitrate for the Connect device, kbit/s (96, 160 or 320, the
    /// best that librespot 0.8 plays).
    pub bitrate_kbps: u32,
    /// Poll interval for now-playing while music plays, ms.
    pub poll_interval_ms: u64,
    /// Market for searches (ISO 3166-1 alpha-2).
    pub market: String,
}

impl Default for SpotifyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            client_id: String::new(),
            redirect_uri: "http://127.0.0.1:8791/spotify/callback".into(),
            refresh_token_file: PathBuf::from("spotify_refresh_token"),
            api_base: "https://api.spotify.com/v1".into(),
            accounts_base: "https://accounts.spotify.com".into(),
            device_name: "Bronco".into(),
            connect_device: true,
            bitrate_kbps: 320,
            poll_interval_ms: 2_000,
            market: "US".into(),
        }
    }
}

/// `[nav]`: destination routing and geocoding (spec 09).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NavConfig {
    /// Default navigation app.
    pub default_app: NavApp,
    /// Start a destination sent from the phone at once when nothing is active.
    pub auto_start: bool,
    /// Destinations older than this are only saved, hours.
    pub stale_after_hours: u32,
    /// Where recents are stored.
    pub recents_path: PathBuf,
    /// How many recents are kept.
    pub recents_limit: usize,
    /// Home address for "take me home".
    pub home: Option<String>,
    /// Work address.
    pub work: Option<String>,
    /// Geocoding and autocomplete.
    pub geocoder: GeocoderConfig,
    /// Short-link expansion.
    pub link_expansion: LinkExpansionConfig,
    /// Default fuel search radius when the range is unknown, km.
    pub fuel_search_radius_km: f32,
    /// Share of the remaining range used as fuel search radius.
    pub fuel_range_fraction: f32,
    /// Learn on the Pi where drives usually go, and suggest that when a map opens.
    pub suggest_places: bool,
    /// Ask `nav.geocoder.nominatim_base` once for the street of a usual place that has
    /// no name. Never about Home and Work, nor about what looks like one of them. Off:
    /// what the Pi learns stays on it.
    pub look_up_streets: bool,
    /// Operating the apps by voice.
    pub control: NavControlConfig,
}

impl Default for NavConfig {
    fn default() -> Self {
        Self {
            default_app: NavApp::Waze,
            auto_start: true,
            stale_after_hours: 12,
            recents_path: PathBuf::from("/var/lib/carlink/destinations.json"),
            recents_limit: 50,
            home: None,
            work: None,
            geocoder: GeocoderConfig::default(),
            link_expansion: LinkExpansionConfig::default(),
            fuel_search_radius_km: 25.0,
            fuel_range_fraction: 0.5,
            suggest_places: true,
            look_up_streets: false,
            control: NavControlConfig::default(),
        }
    }
}

/// `[nav.control]`: reports, stops, routes and the next turn, read and pressed
/// in the navigation apps through our helper app inside Android.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NavControlConfig {
    /// Read and press the navigation apps at all.
    pub enabled: bool,
    /// Corrected names of Waze's buttons. The file need not exist, and it is
    /// read again for every task.
    pub waze_labels: PathBuf,
    /// Write what an unknown screen of Waze is made of to `waze-screen.txt` in
    /// `general.data_dir`: names, classes and flags, no addresses. For
    /// correcting the labels. With `turns` also `turn-shapes.txt`: what the
    /// notifications and Waze's turn panel are made of, without their text.
    pub diagnostic: bool,
    /// Read the next turn from the notifications of Waze and Google Maps, and
    /// from Waze's turn panel while Waze is in front. Off, because
    /// it probably conflicts with Waze's terms: the choice is the owner's.
    /// Needs `enabled`.
    pub turns: bool,
}

impl Default for NavControlConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            waze_labels: PathBuf::from("/etc/carlink/waze-labels.toml"),
            diagnostic: false,
            turns: false,
        }
    }
}

/// A geocoding provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeocoderProvider {
    /// Google Places (needs a key file).
    Google,
    /// Mapbox Search (needs a key file).
    Mapbox,
    /// Photon (OpenStreetMap, keyless).
    Photon,
}

/// `[nav.geocoder]` (spec 09 §4.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeocoderConfig {
    /// Providers in order of preference; one without a key is skipped.
    pub order: Vec<GeocoderProvider>,
    /// Wait this long after the last keystroke, ms.
    pub debounce_ms: u64,
    /// Do not query below this many characters.
    pub min_chars: usize,
    /// Request timeout, ms.
    pub timeout_ms: u64,
    /// Rows returned.
    pub max_results: u8,
    /// Language of results.
    pub language: String,
    /// Google Places key file.
    pub google_key_file: PathBuf,
    /// Google Places base URL.
    pub google_base: String,
    /// Mapbox key file.
    pub mapbox_key_file: PathBuf,
    /// Mapbox base URL.
    pub mapbox_base: String,
    /// Photon base URL.
    pub photon_base: String,
    /// Nominatim base URL: the last resort for typed addresses.
    pub nominatim_base: String,
}

impl Default for GeocoderConfig {
    fn default() -> Self {
        Self {
            order: vec![
                GeocoderProvider::Google,
                GeocoderProvider::Mapbox,
                GeocoderProvider::Photon,
            ],
            debounce_ms: 300,
            min_chars: 3,
            timeout_ms: 4_000,
            max_results: 6,
            language: "en".into(),
            google_key_file: PathBuf::from("google_places_key"),
            google_base: "https://places.googleapis.com/v1".into(),
            mapbox_key_file: PathBuf::from("mapbox_token"),
            mapbox_base: "https://api.mapbox.com".into(),
            photon_base: "https://photon.komoot.io".into(),
            nominatim_base: "https://nominatim.openstreetmap.org".into(),
        }
    }
}

/// `[nav.link_expansion]`: outbound fetches for shared short links (spec 09 §9.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkExpansionConfig {
    /// Expand short links at all.
    pub enabled: bool,
    /// Hosts that may be fetched (https only).
    pub allowed_hosts: Vec<String>,
    /// Redirect hops followed.
    pub max_hops: u8,
    /// Total time budget, ms.
    pub timeout_ms: u64,
    /// Body bytes read at most.
    pub max_body_bytes: usize,
}

impl Default for LinkExpansionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_hosts: [
                "maps.app.goo.gl",
                "goo.gl",
                "maps.apple.com",
                "maps.apple",
                "www.google.com",
                "google.com",
                "maps.google.com",
                "waze.com",
                "www.waze.com",
                "ul.waze.com",
            ]
            .iter()
            .map(|h| (*h).to_string())
            .collect(),
            max_hops: 5,
            timeout_ms: 3_000,
            max_body_bytes: 64 * 1024,
        }
    }
}

/// `[http]`: the phone-facing API and web page (spec 09 §5, §9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    /// Serve the API.
    pub enabled: bool,
    /// Interface whose IPv4 address is used (the Wi-Fi link); all interfaces
    /// are never bound.
    pub interface: String,
    /// Explicit bind address overriding `interface` (bench: `127.0.0.1`).
    pub bind_addr: Option<String>,
    /// Second interface, for the owner away from the car: Tailscale. Empty turns
    /// it off; an interface that is not there does no harm.
    pub tailscale_interface: String,
    /// Tailscale sign-in names whose devices may pair without the QR code.
    /// Empty: the owner of the Pi, which a Pi with a tag does not have.
    pub tailscale_users: Vec<String>,
    /// TCP port.
    pub port: u16,
    /// mDNS host name advertised for the Pi.
    pub hostname: String,
    /// Pairing code lifetime, s.
    pub pairing_code_ttl_s: u32,
    /// Wrong codes before pairing locks.
    pub pairing_max_attempts: u8,
    /// Lock duration after too many wrong codes, s.
    pub pairing_lockout_s: u32,
    /// Where hashed device tokens are stored (mode 0600).
    pub tokens_path: PathBuf,
    /// Requests per minute per token.
    pub rate_per_token: u32,
    /// Unauthenticated requests per minute per IP.
    pub rate_per_ip: u32,
    /// Largest accepted request body, bytes.
    pub max_body_bytes: usize,
    /// Longest accepted `input` text, characters.
    pub max_input_chars: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interface: "wlan0".into(),
            bind_addr: None,
            tailscale_interface: "tailscale0".into(),
            tailscale_users: Vec::new(),
            port: 8787,
            hostname: "car".into(),
            pairing_code_ttl_s: 300,
            pairing_max_attempts: 5,
            pairing_lockout_s: 300,
            tokens_path: PathBuf::from("/var/lib/carlink/phones.json"),
            rate_per_token: 30,
            rate_per_ip: 10,
            max_body_bytes: 4 * 1024,
            max_input_chars: 2_048,
        }
    }
}

/// `[phone]`: the iPhone over Bluetooth (spec 06 §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhoneConfig {
    /// Offer hands-free calls.
    pub enabled: bool,
    /// Call-control backend.
    pub backend: TelephonyBackend,
    /// BlueZ adapter.
    pub adapter: String,
    /// Bluetooth name shown on the phone.
    pub alias: String,
    /// Discoverable time when pairing is opened, s.
    pub pairing_timeout_s: u32,
    /// Accept "just works" pairing without a tap while pairing is open.
    pub auto_accept_pairing: bool,
    /// Bluetooth itself. Off switches the adapter off. Settings can change it.
    pub bluetooth: bool,
    /// Bluetooth is on only while CarPlay runs in the car, and for a minute after,
    /// or while a phone is being paired. Else the phone neither sees nor joins the
    /// Pi, for example at home.
    pub bluetooth_with_car: bool,
    /// Connect the paired phones by itself, the last one first. Settings can
    /// change it.
    pub auto_connect: bool,
    /// Play what the phone plays (music, videos) in the car. Off leaves it on
    /// the phone; calls are not affected. Settings can change it.
    pub play_audio: bool,
    /// Spotify on the phone moves to the player in this process while there is
    /// internet, and back before the loaded songs run out without it. Settings can
    /// change it.
    pub to_spotify: bool,
    /// Reconnect interval while the phone is away, s (the first two minutes are
    /// denser).
    pub reconnect_interval_s: u32,
    /// Download the phone book, the favourites and the newest calls over PBAP.
    pub pbap_enabled: bool,
    /// Where the downloaded phone book is cached.
    pub contacts_cache_path: PathBuf,
    /// While the phone stays connected, download the phone book again after
    /// this long, minutes (0: only when the phone connects).
    pub contacts_refresh_min: u32,
    /// Play a ringtone through the car on incoming calls (when the phone does
    /// not send an in-band ring).
    pub ringtone: bool,
    /// Bridge call audio to the CarPlay telephony stream. Off leaves audio on
    /// the phone (control only).
    pub bridge_audio: bool,
    /// PipeWire node that carries the caller's voice (phone to Pi): the first
    /// node whose name contains this text. Empty: found automatically.
    pub hfp_input_node_pattern: String,
    /// PipeWire node that takes our voice (Pi to phone), like
    /// `hfp_input_node_pattern`.
    pub hfp_output_node_pattern: String,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: TelephonyBackend::Auto,
            adapter: "hci0".into(),
            alias: crate::PRODUCT_NAME.into(),
            pairing_timeout_s: 180,
            auto_accept_pairing: false,
            bluetooth: true,
            bluetooth_with_car: false,
            auto_connect: true,
            play_audio: true,
            to_spotify: true,
            reconnect_interval_s: 10,
            pbap_enabled: true,
            contacts_cache_path: PathBuf::from("/var/lib/carlink/contacts.json"),
            contacts_refresh_min: 720,
            ringtone: true,
            bridge_audio: true,
            hfp_input_node_pattern: String::new(),
            hfp_output_node_pattern: String::new(),
        }
    }
}

/// Call-control D-Bus service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelephonyBackend {
    /// `org.pipewire.Telephony` when present, else oFono.
    Auto,
    /// PipeWire/WirePlumber native HFP.
    PipewireTelephony,
    /// oFono.
    Ofono,
}

/// `[vehicle]`: vehicle data sources and estimates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VehicleConfig {
    /// A lower-ranked source may replace a value older than this, ms.
    pub stale_after_ms: u64,
    /// Values older than this are treated as unknown by the motion gates and
    /// the assistant, ms.
    pub max_age_ms: u64,
    /// Fuel tank size, litres (2022 Bronco 4-door: 78.7 L / 20.8 gal;
    /// 2-door: about 64 L / 16.9 gal).
    pub tank_litres: f32,
    /// Consumption used for range estimates before a measured value exists,
    /// litres per 100 km.
    pub default_consumption_l_per_100km: f32,
    /// Estimate range from fuel level when the car does not report it.
    pub estimate_range: bool,
    /// Warn (toast and assistant context) below this range, km.
    pub low_range_km: f32,
    /// Step the system clock from GNSS time when it is more than this wrong
    /// and no network time exists, s (0: never).
    pub clock_step_threshold_s: u32,
    /// Unit of the iAP2 vehicle-status range value.
    pub iap2_range_unit: DistanceUnit,
    /// The iAP2 temperatures are divided by this to get degrees (1 when the
    /// car sends whole degrees, 10 for tenths).
    pub iap2_temperature_divisor: f32,
    /// Unit of the iAP2 temperatures after the divisor.
    pub iap2_temperature_unit: TemperatureUnit,
    /// Write the car's NMEA to this FIFO for gpsd (`None`: off).
    pub nmea_fifo: Option<PathBuf>,
    /// OBD-II adapter.
    pub obd: ObdConfig,
    /// gpsd client.
    pub gpsd: GpsdConfig,
}

impl Default for VehicleConfig {
    fn default() -> Self {
        Self {
            stale_after_ms: 5_000,
            max_age_ms: 10_000,
            tank_litres: 78.7,
            default_consumption_l_per_100km: 12.4,
            estimate_range: true,
            low_range_km: 80.0,
            clock_step_threshold_s: 30,
            iap2_range_unit: DistanceUnit::Kilometres,
            iap2_temperature_divisor: 1.0,
            iap2_temperature_unit: TemperatureUnit::Celsius,
            nmea_fifo: Some(PathBuf::from("/run/carlink/nmea")),
            obd: ObdConfig::default(),
            gpsd: GpsdConfig::default(),
        }
    }
}

/// A distance unit for raw values whose unit is car specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistanceUnit {
    /// Kilometres.
    Kilometres,
    /// Statute miles.
    Miles,
}

impl DistanceUnit {
    /// Converts a value in this unit to kilometres.
    pub fn to_km(self, value: f32) -> f32 {
        match self {
            Self::Kilometres => value,
            Self::Miles => value * 1.609_344,
        }
    }
}

/// A temperature unit for raw values whose unit is car specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemperatureUnit {
    /// Degrees Celsius.
    Celsius,
    /// Degrees Fahrenheit.
    Fahrenheit,
}

impl TemperatureUnit {
    /// Converts a value in this unit to degrees Celsius.
    pub fn to_celsius(self, value: f32) -> f32 {
        match self {
            Self::Celsius => value,
            Self::Fahrenheit => (value - 32.0) * 5.0 / 9.0,
        }
    }
}

/// `[vehicle.obd]`: optional ELM327 adapter on a USB-A port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ObdConfig {
    /// Use the adapter.
    pub enabled: bool,
    /// Serial device (a udev symlink is recommended).
    pub device: PathBuf,
    /// Baud rate (38400 for most USB ELM327; 115200 for some).
    pub baud: u32,
    /// OBD protocol for `ATSP` (0 = automatic; 6 = ISO 15765-4 CAN 11/500).
    pub protocol: u8,
    /// Fast PIDs (speed, RPM) poll interval, ms.
    pub fast_interval_ms: u64,
    /// Slow PIDs (fuel level, temperatures, voltage) poll interval, ms.
    pub slow_interval_ms: u64,
    /// Reply timeout per command, ms.
    pub timeout_ms: u64,
    /// Extra mode-01 PIDs to poll slowly, published as `extra` values.
    pub extra_pids: Vec<u8>,
    /// Poll less when the engine is off, to let the car's modules sleep: no
    /// fast PIDs except RPM, and slow PIDs only every `engine_off_interval_ms`.
    pub pause_when_engine_off: bool,
    /// Slow PID interval while the engine is off, ms (0: do not poll slow PIDs
    /// at all then). Never faster than `slow_interval_ms`.
    pub engine_off_interval_ms: u64,
    /// Log raw adapter traffic.
    pub trace: bool,
}

impl Default for ObdConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            device: PathBuf::from("/dev/ttyUSB0"),
            baud: 38_400,
            protocol: 0,
            fast_interval_ms: 500,
            slow_interval_ms: 5_000,
            timeout_ms: 1_000,
            extra_pids: Vec::new(),
            pause_when_engine_off: true,
            engine_off_interval_ms: 30_000,
            trace: false,
        }
    }
}

/// `[vehicle.gpsd]`: optional gpsd client (USB GNSS receiver).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GpsdConfig {
    /// Read from gpsd.
    pub enabled: bool,
    /// gpsd address.
    pub addr: String,
    /// Reconnect interval, s.
    pub reconnect_s: u32,
}

impl Default for GpsdConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            addr: "127.0.0.1:2947".into(),
            reconnect_s: 5,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::Config;

    #[test]
    fn the_location_settings_have_limits() {
        let waydroid = |line: &str| {
            Config::from_toml_str(&format!("[apps.waydroid]\n{line}")).map(|c| c.apps.waydroid)
        };
        let usual = waydroid("").unwrap();
        assert!(usual.smooth_location);
        assert_eq!((usual.location_hz, usual.car_position_delay_ms), (2, 800));
        for good in [
            "location_hz = 1",
            "location_hz = 5",
            "car_position_delay_ms = 0",
            "car_position_delay_ms = 3000",
        ] {
            assert!(waydroid(good).is_ok(), "{good}");
        }
        for bad in [
            "location_hz = 0",
            "location_hz = 6",
            "car_position_delay_ms = 3001",
        ] {
            assert!(waydroid(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_wrong_location_setting_costs_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("carlink.toml");
        std::fs::write(&path, "[apps.waydroid]\nlocation_hz = 9\ndock_px = 150\n").unwrap();
        let (cfg, problems) = Config::load_forgiving(&path);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(cfg.apps.waydroid.location_hz, 2);
        assert_eq!(cfg.apps.waydroid.dock_px, 150);
    }
}
