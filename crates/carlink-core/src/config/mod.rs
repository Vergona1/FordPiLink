//! The single configuration file (`/etc/carlink/carlink.toml`).
//!
//! * Every section and every key is optional; a missing key takes the default
//!   documented on its field. An empty file is a valid configuration.
//! * Unknown keys are tolerated when loading (so an older binary can read a
//!   newer file) and reported by [`Config::unknown_keys`] for a warning.
//! * Secrets are never stored here. Keys such as `assistant.api_key_file` name
//!   a file; [`Config::load_secret`] reads it into a [`Secret`].
//! * `Config::default().to_toml_string()` produces the reference file.

pub mod assistant;
mod forgiving;
pub mod link;
pub mod services;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

pub use assistant::{
    AssistantBackend, AssistantConfig, LiveConfig, McpConfig, PricingConfig, RealtimeConfig,
    ResponsesConfig, ToolPolicyConfig, TranscriptionConfig, TtsConfig, TtsMode, VadConfig,
};
pub use link::{
    AckSessionMode, CarPlayAudioConfig, CarPlayConfig, CarPlayIdentityConfig, CarPlayVideoConfig,
    Iap2Config, Iap2LinkParams, Iap2StartStrategy, NcmMode, PowerSupply, RoleSwitchMethod,
    SecurityProfile, SerialFormat, StartTrigger, Uac1Direction, UnknownRequestPolicy, UsbConfig,
    UsbIdentityConfig, UsbPowerConfig, VoiceButtonConfig,
};
pub use services::{
    AppsConfig, CaptureBackend, DistanceUnit, EncoderBackend, GeocoderConfig, GeocoderProvider,
    GpsdConfig, HttpConfig, LinkExpansionConfig, MapQuality, MediaConfig, MockLocationMethod,
    NavConfig, NavControlConfig, ObdConfig, PhoneConfig, ShellConfig, ShellLook, SpotifyConfig,
    StarlinkConfig, TelephonyBackend, TemperatureUnit, ThemeMode, VehicleConfig, WaydroidConfig,
    YouTubeConfig,
};

use crate::error::CoreError;
use crate::secret::{Secret, SecretError};
use crate::time::Stamp;
use crate::vehicle::{MotionState, VehicleState};

/// Default location of the configuration file.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/carlink/carlink.toml";

/// Environment variable overriding the configuration path.
pub const CONFIG_PATH_ENV: &str = "CARLINK_CONFIG";

/// First lines of the reference file.
const REFERENCE_HEADER: &str = "\
# carlink reference configuration: every key with its default value.
# Install as /etc/carlink/carlink.toml and keep only the keys you change.
# Keys that default to \"unset\" are not listed; see docs/ARCHITECTURE.md.
# Secrets never go in this file: *_file keys name files under
# /etc/carlink/secrets (mode 0600) or systemd credentials.

";

/// The whole configuration.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Paths, logging, units.
    pub general: GeneralConfig,
    /// Motion gates.
    pub safety: SafetyConfig,
    /// USB gadget, role switch, host phase.
    pub usb: UsbConfig,
    /// iAP2.
    pub iap2: Iap2Config,
    /// CarPlay session.
    pub carplay: CarPlayConfig,
    /// Capture, encoder, touch, audio.
    pub media: MediaConfig,
    /// UI process.
    pub shell: ShellConfig,
    /// Waydroid, YouTube, Spotify.
    pub apps: AppsConfig,
    /// Destinations and geocoding.
    pub nav: NavConfig,
    /// Phone-facing HTTP API.
    pub http: HttpConfig,
    /// Bluetooth phone.
    pub phone: PhoneConfig,
    /// Vehicle data.
    pub vehicle: VehicleConfig,
    /// Voice assistant.
    pub assistant: AssistantConfig,
    /// MCP tool server transports.
    pub mcp: McpConfig,
}

/// The configuration as it is at the moment: the driver changes a few settings
/// on the car screen while everything runs.
#[derive(Debug, Clone)]
pub struct CurrentConfig(watch::Receiver<Arc<Config>>);

impl CurrentConfig {
    /// The configuration with every change so far.
    pub fn get(&self) -> Arc<Config> {
        self.0.borrow().clone()
    }
}

impl From<watch::Receiver<Arc<Config>>> for CurrentConfig {
    fn from(rx: watch::Receiver<Arc<Config>>) -> Self {
        Self(rx)
    }
}

/// A configuration that never changes.
impl From<Arc<Config>> for CurrentConfig {
    fn from(cfg: Arc<Config>) -> Self {
        Self(watch::channel(cfg).1)
    }
}

/// `[general]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Writable state directory (on the data partition).
    pub data_dir: PathBuf,
    /// Volatile runtime directory.
    pub runtime_dir: PathBuf,
    /// Directory for key files named by relative `*_file` settings.
    pub secrets_dir: PathBuf,
    /// Refuse key files readable by group or others.
    pub enforce_secret_permissions: bool,
    /// Log level: trace, debug, info, warn or error.
    pub log_level: String,
    /// Directory for first-contact dumps and probe logs.
    pub log_dir: PathBuf,
    /// Units shown and spoken.
    pub units: Units,
    /// IETF language tag for the UI and prompts.
    pub locale: String,
    /// After a power cut, open the app of the last drive again and offer the route
    /// that was active.
    pub pick_up: bool,
    /// After each start of the car, go on with the last song of the built-in Spotify
    /// player.
    pub play_at_start: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("/var/lib/carlink"),
            runtime_dir: PathBuf::from("/run/carlink"),
            secrets_dir: PathBuf::from("/etc/carlink/secrets"),
            enforce_secret_permissions: true,
            log_level: "info".into(),
            log_dir: PathBuf::from("/var/lib/carlink/log"),
            units: Units::Imperial,
            locale: "en-US".into(),
            pick_up: true,
            play_at_start: true,
        }
    }
}

/// Unit system for presentation. Internal values are always metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Units {
    /// Miles, °F, gallons.
    Imperial,
    /// Kilometres, °C, litres.
    Metric,
}

impl Units {
    /// Text for prompts ("miles and Fahrenheit").
    pub const fn spoken(self) -> &'static str {
        match self {
            Self::Imperial => "miles and Fahrenheit",
            Self::Metric => "kilometres and Celsius",
        }
    }
}

/// `[safety]`: motion gates.
///
/// Both flags default to `true` (no lockout) because a passenger uses the
/// keyboard and YouTube while the vehicle moves; this is the owner's explicit
/// requirement. Setting a flag to `false` enables the gate: the feature is
/// then available only while [`MotionState`] is `Parked`, or `Stopped`, and
/// is refused when the motion state is unknown (fail closed).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    /// Video (YouTube) may be shown while the vehicle moves.
    pub allow_video_in_motion: bool,
    /// The on-screen keyboard may be used while the vehicle moves.
    pub allow_keyboard_in_motion: bool,
    /// Speed at or above which the vehicle counts as moving, m/s.
    pub moving_threshold_mps: f32,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            allow_video_in_motion: true,
            allow_keyboard_in_motion: true,
            moving_threshold_mps: 1.5,
        }
    }
}

impl SafetyConfig {
    fn gate(allow_in_motion: bool, motion: MotionState) -> bool {
        allow_in_motion || matches!(motion, MotionState::Parked | MotionState::Stopped)
    }

    /// `true` when video may be shown in this motion state.
    pub fn video_allowed(&self, motion: MotionState) -> bool {
        Self::gate(self.allow_video_in_motion, motion)
    }

    /// `true` when the on-screen keyboard may be shown in this motion state.
    pub fn keyboard_allowed(&self, motion: MotionState) -> bool {
        Self::gate(self.allow_keyboard_in_motion, motion)
    }
}

impl Config {
    /// The configuration path: `$CARLINK_CONFIG` or [`DEFAULT_CONFIG_PATH`].
    pub fn default_path() -> PathBuf {
        std::env::var_os(CONFIG_PATH_ENV)
            .map_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH), PathBuf::from)
    }

    /// Loads and validates a file. A missing file is an error; use
    /// [`Config::load_or_default`] to fall back to defaults.
    pub fn load(path: &Path) -> Result<Self, CoreError> {
        let text = std::fs::read_to_string(path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&text)
    }

    /// Like [`Config::load`], but a missing file gives the defaults, and so
    /// does every broken part of a damaged one (see [`Config::load_forgiving`]):
    /// nobody can log in to the Pi in the truck, so it must start with any file.
    pub fn load_or_default(path: &Path) -> Result<Self, CoreError> {
        let (config, problems) = Self::load_forgiving(path);
        for problem in problems {
            tracing::error!("configuration: {problem}; using the default");
        }
        Ok(config)
    }

    fn last_screen_path(&self) -> PathBuf {
        self.general.data_dir.join("last_screen")
    }

    /// Without a car the screen has the size of the last one, so that nothing
    /// has to change its size when that car is connected again.
    pub fn use_last_screen(&mut self) {
        let Ok(text) = std::fs::read_to_string(self.last_screen_path()) else {
            return;
        };
        let edge = |t: &str| t.parse().ok().filter(|n| (320..=4096).contains(n));
        let size = text.trim().split_once('x');
        if let Some((Some(w), Some(h))) = size.map(|(w, h)| (edge(w), edge(h))) {
            self.shell.dev_width = w;
            self.shell.dev_height = h;
        }
    }

    /// Keeps the size of the car's screen for the next start.
    pub fn remember_screen(&self, width: u32, height: u32) -> Result<(), CoreError> {
        let text = format!("{width}x{height}");
        let path = self.last_screen_path();
        if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
            return Ok(());
        }
        crate::fsutil::write_atomic(&path, text.as_bytes())
    }

    /// Parses and validates TOML text.
    pub fn from_toml_str(text: &str) -> Result<Self, CoreError> {
        let config: Self =
            toml::from_str(text).map_err(|e| CoreError::ConfigParse(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Serialises to TOML (the reference file when called on the default).
    pub fn to_toml_string(&self) -> Result<String, CoreError> {
        toml::to_string_pretty(self).map_err(|e| CoreError::ConfigParse(e.to_string()))
    }

    /// The text of `deploy/carlink.example.toml`: a header and every key of
    /// this configuration.
    pub fn to_reference_file(&self) -> Result<String, CoreError> {
        Ok(format!("{REFERENCE_HEADER}{}", self.to_toml_string()?))
    }

    /// Keys present in `text` that this build does not know, as dotted paths.
    /// Typos land here; callers log them as warnings.
    pub fn unknown_keys(text: &str) -> Result<Vec<String>, CoreError> {
        let given: toml::Value =
            toml::from_str(text).map_err(|e| CoreError::ConfigParse(e.to_string()))?;
        let known = toml::Value::try_from(Self::full_template())
            .map_err(|e| CoreError::ConfigParse(e.to_string()))?;
        let mut unknown = Vec::new();
        collect_unknown(&given, &known, String::new(), &mut unknown);
        Ok(unknown)
    }

    /// A configuration with every optional key set, so that the key set used
    /// by [`Config::unknown_keys`] is complete (`None` values do not
    /// serialise to TOML).
    fn full_template() -> Self {
        let mut c = Self::default();
        c.usb.udc = Some(String::new());
        c.usb.role_switch_path = Some(PathBuf::new());
        c.usb.identity.serial = Some(String::new());
        c.iap2.usb_transport_identifier = Some(String::new());
        c.iap2.bluetooth_address = Some(String::new());
        c.iap2.device_uuid = Some(String::new());
        c.carplay.video.force_width = Some(0);
        c.carplay.video.force_height = Some(0);
        c.media.xdg_runtime_dir = Some(PathBuf::new());
        c.media.encoder_core = Some(0);
        c.shell.scale = Some(1.0);
        c.nav.home = Some(String::new());
        c.nav.work = Some(String::new());
        c.http.bind_addr = Some(String::new());
        c.vehicle.nmea_fifo = Some(PathBuf::new());
        c.assistant.organization = Some(String::new());
        c.assistant.project = Some(String::new());
        c
    }

    /// Checks values that cannot work. All problems are reported at once.
    pub fn validate(&self) -> Result<(), CoreError> {
        let mut issues: Vec<String> = Vec::new();
        let mut check = |ok: bool, msg: &str| {
            if !ok {
                issues.push(msg.to_string());
            }
        };

        check(
            matches!(
                self.general.log_level.as_str(),
                "trace" | "debug" | "info" | "warn" | "error"
            ),
            "general.log_level must be trace, debug, info, warn or error",
        );
        check(
            self.safety.moving_threshold_mps.is_finite() && self.safety.moving_threshold_mps >= 0.0,
            "safety.moving_threshold_mps must be a non-negative number",
        );

        check(
            self.usb.role_switch_grace_ms >= 500,
            "usb.role_switch_grace_ms must be at least 500",
        );
        check(
            self.usb.ack_to_host_delay_ms <= 2_000,
            "usb.ack_to_host_delay_ms must be at most 2000",
        );
        check(
            self.usb.car_enum_poll_ms >= 1,
            "usb.car_enum_poll_ms must be at least 1",
        );
        check(
            !self.usb.gadget_name.is_empty(),
            "usb.gadget_name must not be empty",
        );
        check(
            !self.usb.tap_name.is_empty() && self.usb.tap_name.len() <= 15,
            "usb.tap_name must be 1 to 15 characters",
        );
        check(
            self.usb.role_switch != RoleSwitchMethod::Path || self.usb.role_switch_path.is_some(),
            "usb.role_switch = \"path\" needs usb.role_switch_path",
        );
        if let Some(serial) = &self.usb.identity.serial {
            check(
                !serial.is_empty() && serial.len() <= 126 && serial.is_ascii(),
                "usb.identity.serial must be 1 to 126 ASCII characters",
            );
        }
        check(
            self.usb.identity.max_power_ma <= 500,
            "usb.identity.max_power_ma must be at most 500",
        );
        check(
            self.usb.power.probe_sample_ms >= 1,
            "usb.power.probe_sample_ms must be at least 1",
        );
        check(
            (100..=10_000).contains(&self.usb.reattach_wait_ms),
            "usb.reattach_wait_ms must be 100 to 10000",
        );
        check(
            self.usb.transfer_retries >= 1,
            "usb.transfer_retries must be at least 1",
        );

        check(
            self.iap2.fake_battery_percent <= 100,
            "iap2.fake_battery_percent must be 0 to 100",
        );
        check(
            self.iap2.link.max_outstanding >= 1,
            "iap2.link.max_outstanding must be at least 1",
        );
        check(
            self.iap2.link.max_packet_len >= 24,
            "iap2.link.max_packet_len must be at least 24",
        );
        check(
            !self.iap2.device_name.trim().is_empty(),
            "iap2.device_name must not be empty",
        );
        check(
            self.iap2.advertised_window >= 1,
            "iap2.advertised_window must be at least 1",
        );
        check(
            self.iap2.advertised_max_len >= 24,
            "iap2.advertised_max_len must be at least 24",
        );
        check(
            (-720..=840).contains(&self.iap2.tz_offset_minutes),
            "iap2.tz_offset_minutes must be -720 to 840",
        );
        check(
            !self.iap2.challenge_ladder_rsa.is_empty()
                && self
                    .iap2
                    .challenge_ladder_rsa
                    .iter()
                    .all(|len| (1..=128).contains(len)),
            "iap2.challenge_ladder_rsa must list lengths from 1 to 128",
        );
        if let Some(uuid) = &self.iap2.device_uuid {
            check(
                uuid::Uuid::try_parse(uuid).is_ok(),
                "iap2.device_uuid must be a UUID",
            );
        }

        check(
            !self.carplay.security_order.is_empty(),
            "carplay.security_order must not be empty",
        );
        check(
            matches!(self.carplay.setup_path.as_str(), "/setup" | "/"),
            "carplay.setup_path must be \"/setup\" or \"/\"",
        );
        check(
            (1..=60).contains(&self.carplay.video.max_fps),
            "carplay.video.max_fps must be 1 to 60",
        );
        check(
            !self.carplay.identity.name.trim().is_empty(),
            "carplay.identity.name must not be empty",
        );
        check(
            self.carplay.video.bitrate_kbps >= 100,
            "carplay.video.bitrate_kbps must be at least 100",
        );
        check(
            self.carplay.video.queue_frames >= 1,
            "carplay.video.queue_frames must be at least 1",
        );
        check(
            self.carplay.video.force_width.is_some() == self.carplay.video.force_height.is_some(),
            "carplay.video.force_width and force_height must be set together",
        );
        check(
            (64..=4096).contains(&self.carplay.audio.frames_per_packet),
            "carplay.audio.frames_per_packet must be 64 to 4096",
        );
        check(
            self.carplay.audio.jitter_target_ms <= self.carplay.audio.jitter_max_ms,
            "carplay.audio.jitter_target_ms must not exceed jitter_max_ms",
        );

        check(
            (1..=crate::input::MAX_TOUCH_CONTACTS)
                .contains(&usize::from(self.media.touch_max_contacts)),
            "media.touch_max_contacts must be 1 to 10",
        );
        check(
            (1..=100).contains(&self.media.audio_block_ms),
            "media.audio_block_ms must be 1 to 100",
        );
        check(
            !self.media.ffmpeg_path.as_os_str().is_empty(),
            "media.ffmpeg_path must not be empty",
        );
        check(
            matches!(
                self.media.x264_preset.as_str(),
                "ultrafast" | "superfast" | "veryfast" | "faster" | "fast" | "medium"
            ),
            "media.x264_preset must be ultrafast, superfast, veryfast, faster, fast or medium",
        );
        check(
            !self.media.output_name.is_empty(),
            "media.output_name must not be empty",
        );
        check(
            self.media.output_hz <= 120,
            "media.output_hz must be 0 to 120",
        );
        check(
            is_android_package(&self.apps.waydroid.companion_package),
            "apps.waydroid.companion_package must be an Android package name",
        );

        check(
            is_loopback_addr(&self.shell.ipc_addr),
            "shell.ipc_addr must be a loopback socket address",
        );
        check(
            !self.mcp.http_enabled || is_loopback_addr(&self.mcp.http_bind),
            "mcp.http_bind must be a loopback socket address",
        );
        check(self.http.port != 0, "http.port must not be 0");
        check(
            (30..=3600).contains(&self.http.pairing_code_ttl_s),
            "http.pairing_code_ttl_s must be 30 to 3600",
        );
        check(
            self.http.pairing_max_attempts >= 1,
            "http.pairing_max_attempts must be at least 1",
        );

        check(
            (50..=200).contains(&self.shell.app_size_pct),
            "shell.app_size_pct must be 50 to 200",
        );
        check(
            (1..=5).contains(&self.apps.waydroid.location_hz),
            "apps.waydroid.location_hz must be 1 to 5",
        );
        check(
            self.apps.waydroid.car_position_delay_ms <= 3_000,
            "apps.waydroid.car_position_delay_ms must be 0 to 3000",
        );
        check(
            self.nav.recents_limit >= 1,
            "nav.recents_limit must be at least 1",
        );
        check(
            matches!(url_host(&self.nav.geocoder.nominatim_base), Some((true, _))),
            "nav.geocoder.nominatim_base must be an https URL",
        );
        check(
            self.nav.fuel_range_fraction > 0.0 && self.nav.fuel_range_fraction <= 1.0,
            "nav.fuel_range_fraction must be in (0, 1]",
        );

        check(
            self.vehicle.tank_litres > 0.0 && self.vehicle.tank_litres < 500.0,
            "vehicle.tank_litres must be a plausible tank size",
        );
        check(
            self.vehicle.default_consumption_l_per_100km > 0.0,
            "vehicle.default_consumption_l_per_100km must be positive",
        );
        check(
            self.vehicle.obd.baud >= 9_600,
            "vehicle.obd.baud must be at least 9600",
        );
        check(
            self.vehicle.obd.fast_interval_ms >= 50,
            "vehicle.obd.fast_interval_ms must be at least 50",
        );
        check(
            matches!(self.vehicle.obd.engine_off_interval_ms, 0 | 1_000..),
            "vehicle.obd.engine_off_interval_ms must be 0 or at least 1000",
        );
        check(
            self.vehicle.iap2_temperature_divisor.is_finite()
                && self.vehicle.iap2_temperature_divisor > 0.0,
            "vehicle.iap2_temperature_divisor must be positive",
        );

        check(
            matches!(self.assistant.sample_rate, 16_000 | 24_000),
            "assistant.sample_rate must be 16000 or 24000",
        );
        check(
            !self.assistant.allowed_hosts.is_empty(),
            "assistant.allowed_hosts must name at least one host",
        );
        check(
            self.assistant.daily_budget_usd.is_finite() && self.assistant.daily_budget_usd >= 0.0,
            "assistant.daily_budget_usd must be 0 or a positive amount",
        );
        let pricing = &self.assistant.pricing;
        check(
            [
                pricing.live_usd_per_min,
                pricing.responses_input_usd_per_mtok,
                pricing.responses_output_usd_per_mtok,
                pricing.transcription_usd_per_min,
                pricing.speech_usd_per_min,
            ]
            .iter()
            .all(|price| price.is_finite() && *price >= 0.0),
            "assistant.pricing values must not be negative",
        );
        check(
            matches!(
                self.assistant.live.speech_eagerness.as_str(),
                "low" | "medium" | "high"
            ),
            "assistant.live.speech_eagerness must be low, medium or high",
        );
        check(
            (500..=30_000).contains(&self.assistant.live.start_timeout_ms),
            "assistant.live.start_timeout_ms must be 500 to 30000",
        );
        check(
            (200..=10_000).contains(&self.assistant.vad.end_silence_ms),
            "assistant.vad.end_silence_ms must be 200 to 10000",
        );
        for (key, url) in [
            (
                "assistant.transcription.url",
                &self.assistant.transcription.url,
            ),
            ("assistant.responses.url", &self.assistant.responses.url),
            (
                "assistant.tts.realtime_url",
                &self.assistant.tts.realtime_url,
            ),
            ("assistant.tts.speech_url", &self.assistant.tts.speech_url),
            ("assistant.live.url", &self.assistant.live.url),
            ("assistant.realtime.url", &self.assistant.realtime.url),
        ] {
            match url_host(url) {
                Some((secure, host)) => {
                    if !secure {
                        issues.push(format!("{key} must use https or wss"));
                    }
                    if !self
                        .assistant
                        .allowed_hosts
                        .iter()
                        .any(|h| h.eq_ignore_ascii_case(host))
                    {
                        issues.push(format!(
                            "{key} points at a host that is not in assistant.allowed_hosts"
                        ));
                    }
                }
                None => issues.push(format!("{key} is not a valid URL")),
            }
        }
        for (key, value) in [
            (
                "assistant.transcription.model",
                &self.assistant.transcription.model,
            ),
            ("assistant.responses.model", &self.assistant.responses.model),
            ("assistant.tts.voice", &self.assistant.tts.voice),
            ("assistant.live.model", &self.assistant.live.model),
            ("assistant.live.voice", &self.assistant.live.voice),
        ] {
            if value.trim().is_empty() {
                issues.push(format!("{key} must not be empty"));
            }
        }
        if self.assistant.responses.max_tool_rounds == 0 {
            issues.push("assistant.responses.max_tool_rounds must be at least 1".into());
        }
        let vad = &self.assistant.vad;
        if vad.end_threshold.is_nan()
            || vad.start_threshold.is_nan()
            || vad.end_threshold > vad.start_threshold
        {
            issues.push("assistant.vad.end_threshold must not exceed start_threshold".into());
        }

        if issues.is_empty() {
            Ok(())
        } else {
            Err(CoreError::ConfigInvalid(issues))
        }
    }

    /// Resolves the name of a key file: absolute paths are used as they are;
    /// relative names are looked up under `$CREDENTIALS_DIRECTORY` (systemd
    /// `LoadCredential=`) when that holds the file, else under
    /// `general.secrets_dir`.
    pub fn resolve_secret_path(&self, file: &Path) -> PathBuf {
        if file.is_absolute() {
            return file.to_path_buf();
        }
        if let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
            let candidate = PathBuf::from(dir).join(file);
            if candidate.is_file() {
                return candidate;
            }
        }
        self.general.secrets_dir.join(file)
    }

    /// Loads the secret a `*_file` setting names.
    pub fn load_secret(&self, file: &Path) -> Result<Secret, SecretError> {
        let path = self.resolve_secret_path(file);
        Secret::from_file(&path, self.general.enforce_secret_permissions)
    }

    /// Loads the OpenAI API key.
    pub fn load_openai_key(&self) -> Result<Secret, SecretError> {
        self.load_secret(&self.assistant.api_key_file)
    }

    /// The motion state as the gates and the assistant should see it.
    pub fn motion(&self, state: &VehicleState, now: Stamp) -> MotionState {
        state.motion(
            now,
            self.vehicle.max_age_ms,
            self.safety.moving_threshold_mps,
        )
    }
}

fn is_loopback_addr(text: &str) -> bool {
    text.parse::<SocketAddr>()
        .is_ok_and(|a| a.ip().is_loopback())
}

fn is_android_package(text: &str) -> bool {
    text.contains('.')
        && text.split('.').all(|part| {
            part.starts_with(|c: char| c.is_ascii_alphabetic())
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// Splits `scheme://host[:port]/...` into (is the scheme TLS-protected, host).
fn url_host(url: &str) -> Option<(bool, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "https" | "wss" => true,
        "http" | "ws" => false,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') {
        return None;
    }
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => authority,
    };
    (!host.is_empty()).then_some((secure, host))
}

fn collect_unknown(
    given: &toml::Value,
    known: &toml::Value,
    prefix: String,
    out: &mut Vec<String>,
) {
    let (toml::Value::Table(given), toml::Value::Table(known)) = (given, known) else {
        return;
    };
    for (key, value) in given {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match known.get(key) {
            Some(known_value) => collect_unknown(value, known_value, path, out),
            None => out.push(path),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nav::NavApp;
    use crate::vehicle::{DataSource, VehicleReading, VehicleSample};

    #[test]
    fn the_last_screen_is_the_standby_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.general.data_dir = dir.path().into();
        c.use_last_screen();
        assert_eq!((c.shell.dev_width, c.shell.dev_height), (1280, 720));
        c.remember_screen(1920, 721).unwrap();
        c.use_last_screen();
        assert_eq!((c.shell.dev_width, c.shell.dev_height), (1920, 721));
        std::fs::write(dir.path().join("last_screen"), "9x99999").unwrap();
        c.use_last_screen();
        assert_eq!((c.shell.dev_width, c.shell.dev_height), (1920, 721));
    }

    #[test]
    fn empty_file_is_the_default() {
        let c = Config::from_toml_str("").unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn defaults_match_the_owner_requirements() {
        let c = Config::default();
        assert!(c.safety.allow_video_in_motion);
        assert!(c.safety.allow_keyboard_in_motion);
        assert_eq!(c.assistant.transcription.model, "gpt-live-transcribe");
        assert_eq!(c.assistant.responses.model, "gpt-6-luna");
        assert!(c.assistant.responses.web_search);
        assert_eq!(c.assistant.backend, AssistantBackend::Live);
        assert!(c.assistant.live.fallback_to_pipeline);
        assert!(c.assistant.live.hold_reply_until_quiet);
        assert_eq!(c.assistant.vad.end_silence_ms, 2_000);
        assert_eq!(c.iap2.device_name, "FordPiLink");
        assert_eq!(c.carplay.identity.name, "FordPiLink");
        assert_eq!(c.phone.alias, "FordPiLink");
        assert_eq!(c.shell.title, "FordPiLink");
        assert_eq!(c.usb.identity.product, "iPhone");
        assert_eq!(c.carplay.pairing_pin, "3939");
        assert_eq!(c.usb.identity.vendor_id, 0x05AC);
        assert_eq!(c.usb.identity.product_id, 0x12A8);
        assert_eq!(c.usb.ncm, NcmMode::Userspace);
        assert_eq!(c.nav.default_app, NavApp::Waze);
        assert_eq!(c.http.port, 8787);
        assert!(!c.vehicle.obd.enabled);
        c.validate().unwrap();
    }

    #[test]
    fn default_round_trips_through_toml() {
        let c = Config::default();
        let text = c.to_toml_string().unwrap();
        let back = Config::from_toml_str(&text).unwrap();
        assert_eq!(back, c);
        // The reference file never contains a key value, only file names.
        assert!(text.contains("api_key_file = \"openai_api_key\""));
        assert!(!text.contains("sk-"));
        assert!(Config::unknown_keys(&text).unwrap().is_empty());
    }

    #[test]
    fn partial_overrides_and_hex_literals() {
        let c = Config::from_toml_str(
            r#"
            [safety]
            allow_video_in_motion = false

            [usb]
            ncm = "kernel"
            car_device_ids = [[0x0fb8, 0x0001]]

            [usb.identity]
            bcd_device = 0x1602
            serial = "00008130001A2B3C4D5E6F70"

            [nav]
            default_app = "gmaps"

            [assistant.tts]
            mode = "speech_endpoint"

            [vehicle.obd]
            enabled = true
            device = "/dev/serial/by-id/usb-obd"
            extra_pids = [0x0A, 0x33]
            "#,
        )
        .unwrap();
        assert!(!c.safety.allow_video_in_motion);
        assert!(c.safety.allow_keyboard_in_motion);
        assert_eq!(c.usb.ncm, NcmMode::Kernel);
        assert_eq!(c.usb.car_device_ids, vec![(0x0fb8, 0x0001)]);
        assert_eq!(c.usb.identity.bcd_device, 0x1602);
        assert_eq!(c.usb.identity.product, "iPhone");
        assert_eq!(c.nav.default_app, NavApp::GoogleMaps);
        assert_eq!(c.assistant.tts.mode, TtsMode::SpeechEndpoint);
        assert!(c.vehicle.obd.enabled);
        assert_eq!(c.vehicle.obd.extra_pids, vec![0x0A, 0x33]);
    }

    #[test]
    fn unknown_keys_are_tolerated_and_reported() {
        let text = "[safety]\nallow_vidoe_in_motion = false\n[nonsense]\nx = 1\n[usb.identity]\nserial = \"abc\"\n";
        let c = Config::from_toml_str(text).unwrap();
        assert!(c.safety.allow_video_in_motion);
        let unknown = Config::unknown_keys(text).unwrap();
        assert_eq!(
            unknown,
            vec![
                "nonsense".to_string(),
                "safety.allow_vidoe_in_motion".to_string()
            ]
        );
    }

    #[test]
    fn wrong_types_and_bad_values_are_rejected() {
        assert!(matches!(
            Config::from_toml_str("[http]\nport = \"eighty\"\n"),
            Err(CoreError::ConfigParse(_))
        ));
        let err = Config::from_toml_str(
            "[shell]\nipc_addr = \"0.0.0.0:8790\"\n[assistant]\nsample_rate = 44100\n[carplay]\nsetup_path = \"/x\"\n",
        )
        .unwrap_err();
        match err {
            CoreError::ConfigInvalid(issues) => {
                assert_eq!(issues.len(), 3, "{issues:?}");
                assert!(issues.iter().any(|i| i.contains("shell.ipc_addr")));
                assert!(issues.iter().any(|i| i.contains("assistant.sample_rate")));
                assert!(issues.iter().any(|i| i.contains("carplay.setup_path")));
            }
            other => panic!("unexpected error {other}"),
        }
    }

    #[test]
    fn new_knobs_are_validated() {
        for (table, line, key) in [
            ("usb", "reattach_wait_ms = 0", "usb.reattach_wait_ms"),
            ("usb", "transfer_retries = 0", "usb.transfer_retries"),
            ("iap2", "device_name = ' '", "iap2.device_name"),
            ("iap2", "advertised_window = 0", "iap2.advertised_window"),
            ("iap2", "advertised_max_len = 8", "iap2.advertised_max_len"),
            ("iap2", "tz_offset_minutes = 900", "iap2.tz_offset_minutes"),
            ("iap2", "device_uuid = 'abc'", "iap2.device_uuid"),
            ("iap2", "challenge_ladder_rsa = []", "iap2.challenge_ladder"),
            (
                "iap2",
                "challenge_ladder_rsa = [0]",
                "iap2.challenge_ladder",
            ),
            ("carplay.identity", "name = ''", "carplay.identity.name"),
            ("media", "ffmpeg_path = ''", "media.ffmpeg_path"),
            ("media", "x264_preset = 'warp'", "media.x264_preset"),
            ("media", "output_name = ''", "media.output_name"),
            ("media", "output_hz = 500", "media.output_hz"),
            (
                "apps.waydroid",
                "companion_package = 'a; b.c'",
                "apps.waydroid.companion_package",
            ),
            (
                "nav.geocoder",
                "nominatim_base = 'http://x.example'",
                "nav.geocoder.nominatim_base",
            ),
            (
                "vehicle.obd",
                "engine_off_interval_ms = 10",
                "vehicle.obd.engine_off_interval_ms",
            ),
            (
                "vehicle",
                "iap2_temperature_divisor = 0.0",
                "vehicle.iap2_temperature_divisor",
            ),
            (
                "assistant",
                "daily_budget_usd = -1.0",
                "assistant.daily_budget_usd",
            ),
            (
                "assistant.pricing",
                "live_usd_per_min = nan",
                "assistant.pricing",
            ),
            (
                "assistant.live",
                "speech_eagerness = 'eager'",
                "assistant.live.speech_eagerness",
            ),
            (
                "assistant.live",
                "start_timeout_ms = 10",
                "assistant.live.start_timeout_ms",
            ),
            ("assistant.live", "voice = ''", "assistant.live.voice"),
            (
                "assistant.vad",
                "end_silence_ms = 0",
                "assistant.vad.end_silence_ms",
            ),
        ] {
            let text = format!("[{table}]\n{line}\n");
            match Config::from_toml_str(&text) {
                Err(CoreError::ConfigInvalid(issues)) => {
                    assert_eq!(issues.len(), 1, "{text}: {issues:?}");
                    assert!(issues[0].starts_with(key), "{text}: {issues:?}");
                }
                other => panic!("{text}: {other:?}"),
            }
        }
        // Zero switches these off.
        for text in [
            "[assistant]\ndaily_budget_usd = 0.0",
            "[vehicle.obd]\nengine_off_interval_ms = 0",
            "[phone]\ncontacts_refresh_min = 0",
        ] {
            Config::from_toml_str(text).unwrap();
        }
    }

    #[test]
    fn values_that_only_the_reader_limits_are_checked_when_set_in_code_too() {
        let mut c = Config::default();
        c.shell.app_size_pct = 20;
        c.apps.waydroid.location_hz = 0;
        c.apps.waydroid.car_position_delay_ms = 3_001;
        match c.validate() {
            Err(CoreError::ConfigInvalid(issues)) => assert_eq!(issues.len(), 3, "{issues:?}"),
            other => panic!("{other:?}"),
        }
        assert!(Config::from_toml_str("[shell]\napp_size_pct = 20\n").is_err());
    }

    #[test]
    fn android_draws_at_a_size_that_is_still_sharp() {
        let android = Config::default().apps.waydroid;
        assert_eq!(
            (android.render_scale_pct, android.render_scale_wide_pct),
            (80, 70)
        );
        for name in ["render_scale_pct", "render_scale_wide_pct"] {
            let with = |percent: &str| {
                Config::from_toml_str(&format!("[apps.waydroid]\n{name} = {percent}\n"))
            };
            assert!(with("60").is_ok() && with("100").is_ok());
            for bad in ["59", "101", "0", "-70", "\"70\""] {
                assert!(with(bad).is_err(), "{name} {bad}");
            }
        }
    }

    #[test]
    fn optional_iap2_keys_are_known() {
        let text = r#"
            [iap2]
            ack_session_mode = "acked_session"
            usb_transport_identifier = "u"
            bluetooth_address = "b"
            device_uuid = "6F9619FF-8B86-D011-B42D-00C04FC964FF"
        "#;
        let c = Config::from_toml_str(text).unwrap();
        assert_eq!(c.iap2.ack_session_mode, AckSessionMode::AckedSession);
        assert!(Config::unknown_keys(text).unwrap().is_empty());
    }

    #[test]
    fn the_reference_file_is_up_to_date() {
        // Regenerate it with
        // `cargo run -p carlink-core --example default_config > deploy/carlink.example.toml`.
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/carlink.example.toml");
        let text = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
        assert_eq!(text, Config::default().to_reference_file().unwrap());
        assert_eq!(Config::from_toml_str(&text).unwrap(), Config::default());
    }

    #[test]
    fn temperature_units() {
        assert_eq!(TemperatureUnit::Celsius.to_celsius(21.0), 21.0);
        assert_eq!(TemperatureUnit::Fahrenheit.to_celsius(212.0), 100.0);
        assert_eq!(TemperatureUnit::Fahrenheit.to_celsius(-40.0), -40.0);
    }

    #[test]
    fn the_key_only_goes_to_allowed_tls_hosts() {
        let plain = Config::from_toml_str(
            "[assistant.responses]\nurl = \"http://api.openai.com/v1/responses\"\n",
        );
        assert!(matches!(plain, Err(CoreError::ConfigInvalid(_))));
        let elsewhere = Config::from_toml_str(
            "[assistant.tts]\nspeech_url = \"https://evil.example/v1/audio/speech\"\n",
        );
        assert!(matches!(elsewhere, Err(CoreError::ConfigInvalid(_))));
        let userinfo = Config::from_toml_str(
            "[assistant.responses]\nurl = \"https://api.openai.com@evil.example/v1/responses\"\n",
        );
        assert!(matches!(userinfo, Err(CoreError::ConfigInvalid(_))));
        let proxy = Config::from_toml_str(
            "[assistant]\nallowed_hosts = [\"api.openai.com\", \"proxy.example\"]\n[assistant.responses]\nurl = \"https://proxy.example:8443/v1/responses\"\n",
        );
        assert!(proxy.is_ok());
        assert_eq!(
            url_host("wss://api.openai.com/v1/realtime?intent=transcription"),
            Some((true, "api.openai.com"))
        );
        assert_eq!(url_host("nonsense"), None);
    }

    #[test]
    fn secrets_load_from_the_secrets_dir() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.general.secrets_dir = dir.path().to_path_buf();
        c.general.enforce_secret_permissions = false;
        assert!(matches!(c.load_openai_key(), Err(SecretError::Missing(_))));
        std::fs::write(
            dir.path().join("openai_api_key"),
            "sk-test-0123456789abcdef\n",
        )
        .unwrap();
        let key = c.load_openai_key().unwrap();
        assert_eq!(key.expose(), "sk-test-0123456789abcdef");
        let abs = dir.path().join("other");
        assert_eq!(c.resolve_secret_path(&abs), abs);
    }

    /// The owner's rule: nothing is limited by motion unless somebody asked for it.
    #[test]
    fn without_a_word_in_the_file_no_motion_limits_anything() {
        for text in ["", "[safety]", "[safety]\nmoving_threshold_mps = 0.1"] {
            let safety = Config::from_toml_str(text).unwrap().safety;
            for m in [
                MotionState::Moving,
                MotionState::Unknown,
                MotionState::Parked,
                MotionState::Stopped,
            ] {
                assert!(safety.video_allowed(m), "{text:?} {m:?}");
                assert!(safety.keyboard_allowed(m), "{text:?} {m:?}");
            }
        }
        // One that is asked for leaves the other alone.
        let text = "[safety]\nallow_video_in_motion = false";
        let safety = Config::from_toml_str(text).unwrap().safety;
        assert!(!safety.video_allowed(MotionState::Moving));
        assert!(safety.keyboard_allowed(MotionState::Moving));
    }

    #[test]
    fn motion_gates() {
        let open = SafetyConfig::default();
        for m in [
            MotionState::Moving,
            MotionState::Unknown,
            MotionState::Parked,
            MotionState::Stopped,
        ] {
            assert!(open.video_allowed(m));
            assert!(open.keyboard_allowed(m));
        }
        let gated = SafetyConfig {
            allow_video_in_motion: false,
            allow_keyboard_in_motion: false,
            ..SafetyConfig::default()
        };
        assert!(gated.video_allowed(MotionState::Parked));
        assert!(gated.keyboard_allowed(MotionState::Stopped));
        assert!(!gated.video_allowed(MotionState::Moving));
        assert!(!gated.keyboard_allowed(MotionState::Unknown));

        let c = Config::default();
        let mut state = VehicleState::default();
        let now = Stamp::new(1_000, 0);
        state.apply(
            &VehicleReading {
                source: DataSource::Iap2Location,
                at: now,
                sample: VehicleSample::SpeedMps(13.0),
            },
            c.vehicle.stale_after_ms,
        );
        assert_eq!(c.motion(&state, now), MotionState::Moving);
    }

    #[test]
    fn tool_policy_lookup() {
        let p = ToolPolicyConfig::default();
        assert_eq!(p.timeout_ms("get_vehicle_state"), 300);
        assert_eq!(p.timeout_ms("spotify_play"), 5_000);
        assert!(p.is_enabled("spotify_play"));
    }

    #[test]
    fn load_or_default_handles_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("carlink.toml");
        assert_eq!(Config::load_or_default(&path).unwrap(), Config::default());
        assert!(matches!(Config::load(&path), Err(CoreError::Io { .. })));
        std::fs::write(&path, "[general]\nlog_level = \"debug\"\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().general.log_level, "debug");
    }
}
