//! Configuration of everything on the Pi side: media pipeline, apps,
//! navigation, the phone-facing HTTP API, Bluetooth phone and vehicle data.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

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
    /// Pin the encoder thread to this CPU core.
    pub encoder_core: Option<usize>,
    /// Encoder threads (1 gives one slice per frame, the safest for car decoders).
    pub encoder_threads: u8,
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

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            wayland_display: "wayland-carlink".into(),
            xdg_runtime_dir: None,
            capture: CaptureBackend::Auto,
            encoder: EncoderBackend::Auto,
            encoder_core: Some(3),
            encoder_threads: 1,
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
    /// Theme selection.
    pub theme: ThemeMode,
    /// UI scale factor; derived from the display's physical size when `None`.
    pub scale: Option<f32>,
    /// Smallest touch target edge, in millimetres on the glass.
    pub min_touch_target_mm: f32,
    /// Show the arrival banner this long, s.
    pub arrival_banner_s: u32,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            ipc_addr: "127.0.0.1:8790".into(),
            spawn: true,
            command: PathBuf::from("/usr/local/bin/carlink-shell"),
            dev_width: 1280,
            dev_height: 720,
            theme: ThemeMode::Auto,
            scale: None,
            min_touch_target_mm: 12.0,
            arrival_banner_s: 20,
        }
    }
}

/// Light/dark selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// Follow the car's night mode.
    Auto,
    /// Always light.
    Light,
    /// Always dark.
    Dark,
}

/// `[apps]`: Waydroid, YouTube and Spotify (spec 06).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppsConfig {
    /// Android container.
    pub waydroid: WaydroidConfig,
    /// YouTube in Chromium.
    pub youtube: YouTubeConfig,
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
    /// Start the container session at boot (true) or on first use.
    pub start_at_boot: bool,
    /// Give the container this long to become ready, s.
    pub ready_timeout_s: u32,
    /// Fire intents with `am start` through `waydroid shell` (true) or with
    /// `waydroid app intent` (false, no package targeting).
    pub use_am_start: bool,
    /// Extra Android packages shown in the launcher: `(package, title)`.
    pub extra_apps: Vec<(String, String)>,
    /// Feed our position to Android as mock location.
    pub mock_location: bool,
}

impl Default for WaydroidConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: PathBuf::from("waydroid"),
            start_at_boot: false,
            ready_timeout_s: 60,
            use_am_start: true,
            extra_apps: Vec::new(),
            mock_location: true,
        }
    }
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
    /// Cap playback quality at this height in pixels (software decode budget).
    pub max_height: u32,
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
            max_height: 720,
            command_timeout_ms: 4_000,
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
    /// Playback bitrate for the Connect device, kbit/s (96, 160 or 320).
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
            bitrate_kbps: 160,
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
            port: 8787,
            hostname: "car".into(),
            pairing_code_ttl_s: 120,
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
    /// Reconnect to the last phone at boot.
    pub auto_connect: bool,
    /// Reconnect interval while the phone is away, s.
    pub reconnect_interval_s: u32,
    /// Download the phone book over PBAP.
    pub pbap_enabled: bool,
    /// Where the downloaded phone book is cached.
    pub contacts_cache_path: PathBuf,
    /// Refresh the phone book at most this often, minutes.
    pub contacts_refresh_min: u32,
    /// Play a ringtone through the car on incoming calls (when the phone does
    /// not send an in-band ring).
    pub ringtone: bool,
    /// Bridge call audio to the CarPlay telephony stream. Off leaves audio on
    /// the phone (control only).
    pub bridge_audio: bool,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: TelephonyBackend::Auto,
            adapter: "hci0".into(),
            alias: "Bronco".into(),
            pairing_timeout_s: 180,
            auto_accept_pairing: false,
            auto_connect: true,
            reconnect_interval_s: 15,
            pbap_enabled: true,
            contacts_cache_path: PathBuf::from("/var/lib/carlink/contacts.json"),
            contacts_refresh_min: 720,
            ringtone: true,
            bridge_audio: true,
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
    /// The iAP2 temperatures are divided by this to get °C (1 when the car
    /// sends whole degrees, 10 for tenths).
    pub iap2_temperature_divisor: f32,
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
    /// Stop polling when the engine is off, to let the car's modules sleep.
    pub pause_when_engine_off: bool,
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
