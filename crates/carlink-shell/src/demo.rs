//! A fake daemon for `--demo`: answers the shell's commands with canned,
//! plausible data and moves the state along on a one-second tick, so every screen
//! can be tried on Windows without a Pi or a car.
//!
//! It is pure: [`FakeDaemon::handle`] and [`FakeDaemon::tick`] only queue
//! [`ShellEvent`]s, which the UI drains with [`FakeDaemon::pop_event`]. The data is
//! invented; nothing here reflects a real account, place or phone.

use std::collections::VecDeque;
use std::sync::Arc;

use carlink_core::apps::SeekTo;
use carlink_core::apps::{CallStatus, MediaSource, MusicKind};
use carlink_core::ipc::{
    CallCommand, DestinationInput, MusicCommand, PairingCommand, VideoCommand,
};
use carlink_core::ipc::{PairedDevice, PairingState, SettingsSnapshot};
use carlink_core::media::DisplayInfo;
use carlink_core::nav::NavAction;
use carlink_core::vehicle::{
    CarInfo, DataSource, FixQuality, Gear, GeoFix, MotionState, Sourced, VehicleState,
};
use carlink_core::{
    AppId, AppInfo, AssistantPhase, AssistantUiState, CallState, Contact, Destination,
    DestinationSource, GeoPoint, LinkPhase, LinkStatus, MusicItem, NavApp, NavDelivery, NavOutcome,
    NavStatus, NowPlaying, PhoneNumber, Place, PlaceSuggestion, ServiceError, ShellCommand,
    ShellEvent, Stamp, ToastLevel, VideoItem, VideoStatus, VideoTarget,
};

/// Ticks (seconds) after which the demo rings with an incoming call.
const INCOMING_CALL_TICK: u64 = 15;
/// Tick at which a phone "sends" a destination.
const ARRIVAL_TICK: u64 = 25;

/// Canned places used by autocomplete and fuel.
const PLACES: &[(&str, &str, f64, f64)] = &[
    ("Main Street Coffee", "100 Main St", 30.2672, -97.7431),
    ("Lakeside Park", "Lake Road", 30.2600, -97.7500),
    ("Riverside Diner", "12 River Rd", 30.2700, -97.7300),
    ("Airport Parking", "Terminal Drive", 30.1975, -97.6664),
    ("Green Valley Fuel", "Highway 71 exit 4", 30.2100, -97.8000),
];

/// Canned music.
const TRACKS: &[(&str, &str)] = &[
    ("Open Road", "Demo Artist"),
    ("Long Drive Home", "Demo Artist"),
    ("Morning Radio", "Sample Band"),
];

/// Canned contacts.
const CONTACTS: &[(&str, &str)] = &[
    ("Alex Demo", "+15125550123"),
    ("Sam Sample", "+15125550199"),
    ("Office", "+15125550100"),
];

/// Canned video results.
const VIDEOS: &[(&str, &str, u32)] = &[
    ("Scenic mountain drive", "Road Trips", 612),
    ("Best coffee shops in town", "Local Eats", 845),
    ("Bronco off-road basics", "Trail Notes", 1530),
    ("Relaxing lake sounds", "Calm Water", 3600),
];

/// The fake daemon.
#[derive(Debug)]
pub struct FakeDaemon {
    out: VecDeque<ShellEvent>,
    settings: SettingsSnapshot,
    pairing: PairingState,
    recents: Vec<Destination>,
    track: usize,
    playing: bool,
    position_ms: u64,
    volume: u8,
    liked: bool,
    video: VideoStatus,
    video_index: usize,
    call: CallState,
    call_ticks_left: u8,
    assistant_step: u8,
    assistant_active: bool,
    nav_app: NavApp,
    navigating: bool,
    tick_no: u64,
    arrival_sent: bool,
    incoming_sent: bool,
    unix_ms: u64,
}

impl FakeDaemon {
    /// A daemon reporting `display` to the car, with `unix_ms` as its clock.
    pub fn new(display: DisplayInfo, unix_ms: u64) -> Self {
        let mut daemon = Self {
            out: VecDeque::new(),
            settings: SettingsSnapshot {
                default_nav_app: NavApp::Waze,
                allow_video_in_motion: true,
                allow_keyboard_in_motion: true,
                imperial_units: true,
                assistant_enabled: true,
                openai_key: Some("not used in demo mode".into()),
                spotify_account: Some("demo account".into()),
                wifi_ssid: Some("demo network".into()),
                online: true,
                version: env!("CARGO_PKG_VERSION").into(),
            },
            pairing: PairingState::default(),
            recents: vec![Destination::from_coords(
                "Lakeside Park",
                GeoPoint::new(30.2600, -97.7500),
                DestinationSource::Favourite,
            )],
            track: 0,
            playing: false,
            position_ms: 42_000,
            volume: 40,
            liked: false,
            video: VideoStatus::default(),
            video_index: 0,
            call: CallState {
                phone_connected: true,
                phone_name: Some("Demo iPhone".into()),
                signal: Some(4),
                battery: Some(3),
                ..CallState::default()
            },
            call_ticks_left: 0,
            assistant_step: 0,
            assistant_active: false,
            nav_app: NavApp::Waze,
            navigating: false,
            tick_no: 0,
            arrival_sent: false,
            incoming_sent: false,
            unix_ms,
        };
        daemon.pairing.bluetooth_devices = vec![("00:11:22:33:44:55".into(), "Demo iPhone".into())];
        daemon.pairing.http_devices = vec![PairedDevice {
            device_id: "demo-1".into(),
            name: "Demo phone".into(),
            created_unix_ms: unix_ms,
            last_used_unix_ms: None,
        }];
        daemon.push(ShellEvent::Hello {
            version: carlink_core::ipc::IPC_VERSION,
        });
        daemon.push(ShellEvent::Link(LinkStatus {
            phase: LinkPhase::Streaming,
            detail: Some("demo: no car attached".into()),
            attempt: 1,
        }));
        daemon.push(ShellEvent::Display { display });
        daemon.push(ShellEvent::NightMode { night: false });
        daemon.push(ShellEvent::Gates {
            keyboard_allowed: true,
            video_allowed: true,
        });
        daemon.push(ShellEvent::Apps { apps: demo_apps() });
        daemon.push(ShellEvent::Foreground { app: AppId::Home });
        daemon.push(ShellEvent::Settings(daemon.settings.clone()));
        daemon.push(ShellEvent::Pairing(daemon.pairing.clone()));
        daemon.push(ShellEvent::Recents {
            items: daemon.recents.clone(),
        });
        daemon.push(ShellEvent::Call(daemon.call.clone()));
        daemon.push(ShellEvent::Assistant(AssistantUiState::default()));
        daemon.push(ShellEvent::Nav(NavStatus {
            ready: true,
            app: None,
            navigating: false,
            destination: None,
        }));
        daemon.push_now_playing();
        daemon.push(ShellEvent::Vehicle {
            state: Box::new(vehicle_state(0, unix_ms)),
            motion: MotionState::Parked,
        });
        daemon
    }

    /// The next queued event, if any.
    pub fn pop_event(&mut self) -> Option<ShellEvent> {
        self.out.pop_front()
    }

    /// Number of events waiting.
    pub fn pending(&self) -> usize {
        self.out.len()
    }

    fn push(&mut self, event: ShellEvent) {
        self.out.push_back(event);
    }

    fn push_now_playing(&mut self) {
        let now = self.now_playing();
        self.push(ShellEvent::NowPlaying { now: Some(now) });
    }

    fn now_playing(&self) -> NowPlaying {
        let (title, artist) = TRACKS[self.track % TRACKS.len()];
        NowPlaying {
            source: MediaSource::Spotify,
            title: title.into(),
            artist: Some(artist.into()),
            album: Some("Demo Album".into()),
            uri: Some(format!("spotify:track:demo{}", self.track)),
            image_url: None,
            duration_ms: Some(215_000),
            position_ms: Some(self.position_ms),
            playing: self.playing,
            volume_pct: Some(self.volume),
            liked: Some(self.liked),
            updated_unix_ms: self.unix_ms,
        }
    }

    /// Answers one command from the shell.
    pub fn handle(&mut self, cmd: ShellCommand) {
        match cmd {
            ShellCommand::Hello { .. }
            | ShellCommand::ScreenChanged { .. }
            | ShellCommand::TypeText { .. } => {}
            ShellCommand::Launch { app } => self.launch(app),
            ShellCommand::GoHome => self.push(ShellEvent::Foreground { app: AppId::Home }),
            ShellCommand::Suggest {
                request_id, text, ..
            } => {
                let items = suggestions_for(&text);
                self.push(ShellEvent::Suggestions { request_id, items });
            }
            ShellCommand::Navigate {
                request_id,
                input,
                app,
                action,
            } => self.navigate(request_id, input, app, action),
            ShellCommand::CancelNavigation => {
                self.navigating = false;
                self.push(ShellEvent::Nav(self.nav_status()));
            }
            ShellCommand::FindFuel { request_id } => {
                let items = PLACES
                    .iter()
                    .take(3)
                    .map(|(name, address, lat, lon)| Place {
                        name: (*name).into(),
                        address: Some((*address).into()),
                        location: GeoPoint::new(*lat, *lon),
                        distance_m: Some(1200.0),
                        detour_m: Some(300.0),
                        category: Some("gas_station".into()),
                        place_id: None,
                        open_now: Some(true),
                        rating: Some(4.2),
                        brand: Some("Demo Fuel".into()),
                    })
                    .collect();
                self.push(ShellEvent::Places { request_id, items });
            }
            ShellCommand::GetRecents => self.push(ShellEvent::Recents {
                items: self.recents.clone(),
            }),
            ShellCommand::ResolveArrival { accept, .. } => {
                if accept {
                    self.navigating = true;
                    self.push(ShellEvent::Nav(self.nav_status()));
                }
            }
            ShellCommand::Music(cmd) => self.music(cmd),
            ShellCommand::Video(cmd) => self.video(cmd),
            ShellCommand::Call(cmd) => self.call(cmd),
            ShellCommand::Pairing(cmd) => self.pairing_cmd(cmd),
            ShellCommand::Assistant { start } => {
                if start {
                    self.assistant_active = true;
                    self.assistant_step = 0;
                    self.push_assistant(
                        AssistantPhase::Opening,
                        "",
                        "",
                        None,
                        Some("opening the microphone"),
                    );
                } else {
                    self.assistant_active = false;
                    self.push(ShellEvent::Assistant(AssistantUiState::default()));
                }
            }
            ShellCommand::SetSetting { key, value } => self.set_setting(&key, &value),
            ShellCommand::GetSettings => self.push(ShellEvent::Settings(self.settings.clone())),
            ShellCommand::Ping => self.push(ShellEvent::Pong),
        }
    }

    fn nav_status(&self) -> NavStatus {
        NavStatus {
            ready: true,
            app: Some(self.nav_app),
            navigating: self.navigating,
            destination: self.recents.first().cloned(),
        }
    }

    fn launch(&mut self, app: AppId) {
        match app {
            AppId::YouTube => {
                self.video.open = true;
                self.video.playing = true;
                self.video.title = Some(VIDEOS[self.video_index % VIDEOS.len()].0.into());
                self.video.url = Some("https://www.youtube.com/watch?v=demo".into());
                self.video.duration_s = Some(612.0);
                self.video.position_s = Some(0.0);
                self.push(ShellEvent::Video(self.video.clone()));
                self.push(ShellEvent::Foreground { app });
            }
            AppId::Waze | AppId::GoogleMaps => {
                self.nav_app = if app == AppId::Waze {
                    NavApp::Waze
                } else {
                    NavApp::GoogleMaps
                };
                self.push(ShellEvent::Foreground { app });
            }
            other => self.push(ShellEvent::Foreground { app: other }),
        }
    }

    fn navigate(
        &mut self,
        request_id: u64,
        input: DestinationInput,
        app: Option<NavApp>,
        action: NavAction,
    ) {
        let destination = match input {
            DestinationInput::Text { text } => {
                Destination::from_query(text, DestinationSource::Screen)
            }
            DestinationInput::Suggestion { suggestion, .. } => match suggestion.location {
                Some(point) => {
                    Destination::from_coords(suggestion.title, point, DestinationSource::Screen)
                }
                None => Destination::from_query(suggestion.title, DestinationSource::Screen),
            },
            DestinationInput::Place { place } => place.to_destination(DestinationSource::Screen),
            DestinationInput::Known { destination } => destination,
        };
        let app = app.unwrap_or(self.settings.default_nav_app);
        self.nav_app = app;
        let status = match action {
            NavAction::Navigate => NavDelivery::Started,
            NavAction::Preview => NavDelivery::Started,
            NavAction::Save => NavDelivery::Saved,
        };
        self.navigating = action == NavAction::Navigate;
        self.recents.retain(|d| d.label != destination.label);
        self.recents.insert(0, destination.clone());
        self.recents.truncate(50);
        self.push(ShellEvent::NavResult {
            request_id,
            result: Ok(NavOutcome {
                status,
                destination: destination.clone(),
                app,
                candidates: Vec::new(),
                reason: None,
            }),
        });
        self.push(ShellEvent::Nav(NavStatus {
            ready: true,
            app: Some(app),
            navigating: self.navigating,
            destination: Some(destination),
        }));
        self.push(ShellEvent::Recents {
            items: self.recents.clone(),
        });
    }

    fn music(&mut self, cmd: MusicCommand) {
        match cmd {
            MusicCommand::Search { request_id, .. } => {
                // The demo has a fixed catalogue; every search returns it.
                let items = TRACKS
                    .iter()
                    .map(|(title, artist)| MusicItem {
                        kind: MusicKind::Track,
                        uri: format!("spotify:track:{}", title.len()),
                        title: (*title).into(),
                        subtitle: Some((*artist).into()),
                        duration_ms: Some(215_000),
                        image_url: None,
                    })
                    .collect();
                self.push(ShellEvent::MusicResults { request_id, items });
            }
            MusicCommand::Play { target } => {
                // The demo plays the next canned track whatever was asked for.
                let _ = target;
                self.track = self.track.wrapping_add(1);
                self.playing = true;
                self.position_ms = 0;
                self.push_now_playing();
            }
            MusicCommand::Queue { .. } => {
                self.push(ShellEvent::Toast {
                    level: ToastLevel::Info,
                    text: "Added to the queue".into(),
                });
            }
            MusicCommand::Pause => {
                self.playing = false;
                self.push_now_playing();
            }
            MusicCommand::Resume => {
                self.playing = true;
                self.push_now_playing();
            }
            MusicCommand::Next => {
                self.track = self.track.wrapping_add(1);
                self.position_ms = 0;
                self.push_now_playing();
            }
            MusicCommand::Previous => {
                self.track = self.track.wrapping_sub(1);
                self.position_ms = 0;
                self.push_now_playing();
            }
            MusicCommand::Seek { to } => {
                self.position_ms = match to {
                    SeekTo::Absolute { seconds } => (seconds.max(0.0) * 1000.0) as u64,
                    SeekTo::Relative { seconds } => {
                        let delta = (seconds * 1000.0) as i64;
                        (self.position_ms as i64 + delta).max(0) as u64
                    }
                };
                self.push_now_playing();
            }
            MusicCommand::SetVolume { percent } => {
                self.volume = percent.min(100);
                self.push_now_playing();
            }
            MusicCommand::SetLiked { liked } => {
                self.liked = liked;
                self.push_now_playing();
            }
        }
    }

    fn video(&mut self, cmd: VideoCommand) {
        match cmd {
            VideoCommand::Search { request_id, .. } => {
                let items = VIDEOS
                    .iter()
                    .enumerate()
                    .map(|(i, (title, channel, duration))| VideoItem {
                        id: format!("demo{i}"),
                        title: (*title).into(),
                        channel: Some((*channel).into()),
                        duration_s: Some(*duration),
                        url: format!("https://www.youtube.com/watch?v=demo{i}"),
                    })
                    .collect();
                self.push(ShellEvent::VideoResults { request_id, items });
            }
            VideoCommand::Play { target } => {
                let title = match target {
                    VideoTarget::Id { id } => format!("Video {id}"),
                    VideoTarget::Url { url } => url,
                    VideoTarget::Search { query } => query,
                };
                self.video.open = true;
                self.video.playing = true;
                self.video.title = Some(title);
                self.video.position_s = Some(0.0);
                self.video.duration_s = Some(612.0);
                self.push(ShellEvent::Video(self.video.clone()));
                self.push(ShellEvent::Foreground {
                    app: AppId::YouTube,
                });
            }
            VideoCommand::Pause => self.set_video(|v| v.playing = false),
            VideoCommand::Resume => self.set_video(|v| v.playing = true),
            VideoCommand::SetMuted { muted } => self.set_video(|v| v.muted = muted),
            VideoCommand::SetVolume { percent } => {
                self.set_video(|v| v.volume_pct = Some(percent.min(100)))
            }
            VideoCommand::Seek { to } => {
                let target = match to {
                    SeekTo::Absolute { seconds } => seconds,
                    SeekTo::Relative { seconds } => self.video.position_s.unwrap_or(0.0) + seconds,
                };
                self.set_video(|v| v.position_s = Some(target.max(0.0)));
            }
            VideoCommand::Next => {
                self.video_index = self.video_index.wrapping_add(1);
                let title = VIDEOS[self.video_index % VIDEOS.len()].0;
                self.set_video(|v| v.title = Some(title.into()));
            }
            VideoCommand::Previous => {
                self.video_index = self.video_index.wrapping_sub(1);
                let title = VIDEOS[self.video_index % VIDEOS.len()].0;
                self.set_video(|v| v.title = Some(title.into()));
            }
            VideoCommand::SetFullscreen { fullscreen } => {
                self.set_video(|v| v.fullscreen = fullscreen)
            }
            VideoCommand::Close => {
                self.video = VideoStatus::default();
                self.push(ShellEvent::Video(self.video.clone()));
                self.push(ShellEvent::Foreground { app: AppId::Home });
            }
        }
    }

    fn set_video(&mut self, change: impl FnOnce(&mut VideoStatus)) {
        if self.video.open {
            change(&mut self.video);
            self.push(ShellEvent::Video(self.video.clone()));
        } else {
            self.push(ShellEvent::CommandFailed {
                command: "video".into(),
                error: ServiceError::unavailable("no video is open"),
            });
        }
    }

    fn call(&mut self, cmd: CallCommand) {
        match cmd {
            CallCommand::Dial { number } => {
                self.call.status = CallStatus::Dialing;
                self.call.number = Some(number);
                self.call.name = None;
                self.call_ticks_left = 2;
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::Answer => {
                if self.call.status == CallStatus::Incoming {
                    self.begin_active();
                }
            }
            CallCommand::HangUp => {
                self.call.status = CallStatus::Idle;
                self.call.number = None;
                self.call.name = None;
                self.call.active_since_unix_ms = None;
                self.call.muted = false;
                self.call_ticks_left = 0;
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::Dtmf { digits } => self.push(ShellEvent::Toast {
                level: ToastLevel::Info,
                text: format!("sent {digits}"),
            }),
            CallCommand::SetMuted { muted } => {
                self.call.muted = muted;
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::FindContacts { request_id, query } => {
                let q = query.to_lowercase();
                let items = CONTACTS
                    .iter()
                    .filter(|(name, _)| q.is_empty() || name.to_lowercase().contains(&q))
                    .map(|(name, number)| Contact {
                        name: (*name).into(),
                        numbers: vec![PhoneNumber {
                            label: "mobile".into(),
                            number: (*number).into(),
                        }],
                        address: None,
                    })
                    .collect();
                self.push(ShellEvent::Contacts { request_id, items });
            }
        }
    }

    fn begin_active(&mut self) {
        self.call.status = CallStatus::Active;
        self.call.active_since_unix_ms = Some(self.unix_ms);
        self.push(ShellEvent::Call(self.call.clone()));
    }

    fn pairing_cmd(&mut self, cmd: PairingCommand) {
        match cmd {
            PairingCommand::StartHttpPairing => {
                self.pairing.http_code = Some("428193".into());
                self.pairing.http_code_expires_s = Some(120);
                self.pairing.http_url = Some("http://car.local:8787/".into());
            }
            PairingCommand::CancelHttpPairing => {
                self.pairing.http_code = None;
                self.pairing.http_code_expires_s = None;
            }
            PairingCommand::RevokeHttpDevice { device_id } => {
                self.pairing
                    .http_devices
                    .retain(|d| d.device_id != device_id);
            }
            PairingCommand::StartBluetoothPairing => {
                self.pairing.bluetooth_discoverable = true;
                self.pairing.bluetooth_candidate = Some("Demo phone".into());
                self.pairing.bluetooth_passkey = Some("123456".into());
            }
            PairingCommand::CancelBluetoothPairing => {
                self.pairing.bluetooth_discoverable = false;
                self.pairing.bluetooth_candidate = None;
                self.pairing.bluetooth_passkey = None;
            }
            PairingCommand::ConfirmBluetoothPasskey { .. } => {
                self.pairing.bluetooth_passkey = None;
                self.pairing.bluetooth_candidate = None;
            }
            PairingCommand::ForgetBluetoothDevice { address } => {
                self.pairing
                    .bluetooth_devices
                    .retain(|(a, _)| *a != address);
            }
        }
        self.push(ShellEvent::Pairing(self.pairing.clone()));
    }

    fn set_setting(&mut self, key: &str, value: &serde_json::Value) {
        let applied = match key {
            "safety.allow_video_in_motion" | "safety.allow_keyboard_in_motion" => {
                match value.as_bool() {
                    Some(v) if key == "safety.allow_video_in_motion" => {
                        self.settings.allow_video_in_motion = v;
                        true
                    }
                    Some(v) => {
                        self.settings.allow_keyboard_in_motion = v;
                        true
                    }
                    None => false,
                }
            }
            "general.units" => match value.as_str() {
                Some(v) => {
                    self.settings.imperial_units = v == "imperial";
                    true
                }
                None => false,
            },
            "nav.default_app" => match serde_json::from_value::<NavApp>(value.clone()) {
                Ok(app) => {
                    self.settings.default_nav_app = app;
                    true
                }
                Err(_) => false,
            },
            _ => {
                self.push(ShellEvent::CommandFailed {
                    command: "set_setting".into(),
                    error: ServiceError::invalid(format!("unknown setting {key}")),
                });
                return;
            }
        };
        if !applied {
            self.push(ShellEvent::CommandFailed {
                command: "set_setting".into(),
                error: ServiceError::invalid(format!("bad value for {key}")),
            });
            return;
        }
        self.push(ShellEvent::Settings(self.settings.clone()));
        if key.starts_with("safety.") {
            self.push(ShellEvent::Gates {
                keyboard_allowed: self.settings.allow_keyboard_in_motion,
                video_allowed: self.settings.allow_video_in_motion,
            });
        }
    }

    fn push_assistant(
        &mut self,
        phase: AssistantPhase,
        user: &str,
        reply: &str,
        tool: Option<&str>,
        detail: Option<&str>,
    ) {
        self.push(ShellEvent::Assistant(AssistantUiState {
            phase,
            user_text: user.into(),
            assistant_text: reply.into(),
            active_tool: tool.map(str::to_owned),
            detail: detail.map(str::to_owned),
            mic_level: 0.0,
        }));
    }

    /// Advances the demo by one second of wall time (`unix_ms` is the new clock).
    pub fn tick(&mut self, unix_ms: u64) {
        self.unix_ms = unix_ms;
        self.tick_no += 1;
        let t = self.tick_no;

        // Vehicle: parked for a minute, then driving for a minute.
        let moving = (t / 60) % 2 == 1;
        let speed = if moving {
            13.0 + (t as f32 / 4.0).sin() * 4.0
        } else {
            0.0
        };
        let state = Box::new(vehicle_state_with(speed, moving, unix_ms));
        let motion = if moving {
            MotionState::Moving
        } else {
            MotionState::Parked
        };
        self.push(ShellEvent::Vehicle { state, motion });

        if self.playing {
            self.position_ms = self.position_ms.saturating_add(1000);
            if t.is_multiple_of(5) {
                self.push_now_playing();
            }
        }
        if self.video.open && self.video.playing {
            let next = self.video.position_s.unwrap_or(0.0) + 1.0;
            self.video.position_s = Some(next);
            if t.is_multiple_of(5) {
                self.push(ShellEvent::Video(self.video.clone()));
            }
        }

        if self.call_ticks_left > 0 {
            self.call_ticks_left -= 1;
            if self.call_ticks_left == 0 {
                match self.call.status {
                    CallStatus::Dialing => {
                        self.call.status = CallStatus::Alerting;
                        self.call_ticks_left = 2;
                        self.push(ShellEvent::Call(self.call.clone()));
                    }
                    CallStatus::Alerting => self.begin_active(),
                    _ => {}
                }
            }
        }
        if t == INCOMING_CALL_TICK && !self.incoming_sent && !self.call.status.is_in_call() {
            self.incoming_sent = true;
            self.call.status = CallStatus::Incoming;
            self.call.number = Some("+15125550123".into());
            self.call.name = Some("Alex Demo".into());
            self.push(ShellEvent::Call(self.call.clone()));
        }
        self.after_tick(t, unix_ms);
    }

    fn after_tick(&mut self, t: u64, unix_ms: u64) {
        if t == ARRIVAL_TICK && !self.arrival_sent {
            self.arrival_sent = true;
            let mut dest =
                Destination::from_query("Coffee near the lake", DestinationSource::Shortcut);
            dest.sender = Some("Demo iPhone".into());
            dest.received_unix_ms = unix_ms;
            self.push(ShellEvent::Arrival {
                destination: dest,
                timeout_s: 20,
            });
        }
        if self.assistant_active {
            self.advance_assistant();
        }
    }

    fn advance_assistant(&mut self) {
        self.assistant_step = self.assistant_step.saturating_add(1);
        match self.assistant_step {
            1 => self.push_assistant(AssistantPhase::Listening, "", "", None, None),
            2..=3 => self.push_assistant(
                AssistantPhase::Listening,
                if self.assistant_step == 3 {
                    "how far can I drive"
                } else {
                    "how"
                },
                "",
                None,
                None,
            ),
            4 => self.push_assistant(
                AssistantPhase::Thinking,
                "how far can I drive",
                "",
                Some("get_vehicle_state"),
                None,
            ),
            5 => self.push_assistant(
                AssistantPhase::Speaking,
                "how far can I drive",
                "About 240 miles, and the tank is about two-thirds full.",
                None,
                None,
            ),
            _ => {
                self.assistant_active = false;
                self.push(ShellEvent::Assistant(AssistantUiState::default()));
            }
        }
    }
}

fn demo_apps() -> Vec<AppInfo> {
    let entries = [
        (AppId::Search, "Destination"),
        (AppId::Waze, "Waze"),
        (AppId::GoogleMaps, "Google Maps"),
        (AppId::Spotify, "Spotify"),
        (AppId::YouTube, "YouTube"),
        (AppId::Phone, "Phone"),
        (AppId::Assistant, "Assistant"),
        (AppId::Settings, "Settings"),
    ];
    entries
        .into_iter()
        .map(|(id, title)| AppInfo {
            id,
            title: title.into(),
            available: true,
            running: false,
        })
        .collect()
}

fn suggestions_for(text: &str) -> Vec<PlaceSuggestion> {
    let needle = text.trim().to_lowercase();
    let mut items: Vec<PlaceSuggestion> = PLACES
        .iter()
        .filter(|(name, _, _, _)| name.to_lowercase().contains(&needle))
        .map(|(name, address, lat, lon)| PlaceSuggestion {
            title: (*name).into(),
            subtitle: Some((*address).into()),
            location: Some(GeoPoint::new(*lat, *lon)),
            place_id: Some(format!("demo:{name}")),
            distance_m: Some(2000.0),
        })
        .collect();
    if items.len() < 5 && !needle.is_empty() {
        items.push(PlaceSuggestion {
            title: format!("{} Avenue", text.trim()),
            subtitle: Some("Demo city".into()),
            location: None,
            place_id: None,
            distance_m: None,
        });
    }
    items.truncate(5);
    items
}

fn vehicle_state(speed: u32, unix_ms: u64) -> VehicleState {
    vehicle_state_with(speed as f32, speed > 0, unix_ms)
}

fn vehicle_state_with(speed: f32, moving: bool, unix_ms: u64) -> VehicleState {
    let at = Stamp::new(0, unix_ms);
    let gear = if moving { Gear::Drive } else { Gear::Park };
    let mut state = VehicleState {
        speed_mps: Some(Sourced::new(speed.max(0.0), DataSource::Iap2Location, at)),
        gear: Some(Sourced::new(gear, DataSource::Iap2Location, at)),
        parked: Some(Sourced::new(!moving, DataSource::Derived, at)),
        fuel_level_pct: Some(Sourced::new(62.0, DataSource::Obd2, at)),
        range_km: Some(Sourced::new(385.0, DataSource::Iap2VehicleStatus, at)),
        outside_temp_c: Some(Sourced::new(24.0, DataSource::Iap2VehicleStatus, at)),
        battery_volts: Some(Sourced::new(13.9, DataSource::Obd2, at)),
        car: Some(Arc::new(CarInfo {
            name: Some("Demo head unit".into()),
            manufacturer: Some("Demo".into()),
            model: Some("Demo model".into()),
            ..CarInfo::default()
        })),
        ..VehicleState::default()
    };
    state.position = Some(Sourced::new(
        GeoFix::new(GeoPoint::new(30.2672, -97.7431), FixQuality::DeadReckoning),
        DataSource::Iap2Location,
        at,
    ));
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon() -> FakeDaemon {
        FakeDaemon::new(DisplayInfo::new(1920, 720, 30), 1_700_000_000_000)
    }

    fn drain(d: &mut FakeDaemon) -> Vec<ShellEvent> {
        std::iter::from_fn(|| d.pop_event()).collect()
    }

    #[test]
    fn starts_with_hello_display_and_launcher() {
        let mut d = daemon();
        let events = drain(&mut d);
        assert!(matches!(events[0], ShellEvent::Hello { .. }));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ShellEvent::Display { display } if display.width_px == 1920))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ShellEvent::Foreground { app: AppId::Home }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ShellEvent::Apps { apps } if apps.len() == 8))
        );
        assert_eq!(d.pending(), 0);
    }

    #[test]
    fn suggestions_echo_the_request_id() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Suggest {
            request_id: 42,
            text: "lake".into(),
            session: "s".into(),
        });
        match d.pop_event() {
            Some(ShellEvent::Suggestions { request_id, items }) => {
                assert_eq!(request_id, 42);
                assert_eq!(items[0].title, "Lakeside Park");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn navigation_starts_and_cancels() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Navigate {
            request_id: 5,
            input: DestinationInput::Text {
                text: "airport".into(),
            },
            app: None,
            action: NavAction::Navigate,
        });
        let events = drain(&mut d);
        assert!(events.iter().any(|e| matches!(
            e,
            ShellEvent::NavResult { request_id: 5, result: Ok(o) } if o.status == NavDelivery::Started
        )));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ShellEvent::Nav(s) if s.navigating))
        );
        d.handle(ShellCommand::CancelNavigation);
        assert!(matches!(d.pop_event(), Some(ShellEvent::Nav(s)) if !s.navigating));
    }

    #[test]
    fn dial_rings_then_connects() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Call(CallCommand::Dial {
            number: "+15125550100".into(),
        }));
        assert_eq!(d.call.status, CallStatus::Dialing);
        for second in 1..=5 {
            d.tick(1_700_000_000_000 + second * 1000);
        }
        assert_eq!(d.call.status, CallStatus::Active);
        d.handle(ShellCommand::Call(CallCommand::HangUp));
        assert_eq!(d.call.status, CallStatus::Idle);
    }

    #[test]
    fn incoming_call_is_answered() {
        let mut d = daemon();
        drain(&mut d);
        for second in 1..=INCOMING_CALL_TICK {
            d.tick(1_700_000_000_000 + second * 1000);
        }
        assert_eq!(d.call.status, CallStatus::Incoming);
        d.handle(ShellCommand::Call(CallCommand::Answer));
        assert_eq!(d.call.status, CallStatus::Active);
    }

    #[test]
    fn pairing_code_round_trip() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Pairing(PairingCommand::StartHttpPairing));
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::Pairing(p)) if p.http_code.as_deref() == Some("428193")
        ));
        d.handle(ShellCommand::Pairing(PairingCommand::RevokeHttpDevice {
            device_id: "demo-1".into(),
        }));
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::Pairing(p)) if p.http_devices.is_empty()
        ));
    }

    #[test]
    fn unknown_setting_is_a_failure_not_a_panic() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::SetSetting {
            key: "no.such.key".into(),
            value: serde_json::json!(true),
        });
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::CommandFailed { .. })
        ));
        d.handle(ShellCommand::SetSetting {
            key: "safety.allow_keyboard_in_motion".into(),
            value: serde_json::json!(false),
        });
        let events = drain(&mut d);
        assert!(events.iter().any(|e| matches!(
            e,
            ShellEvent::Gates {
                keyboard_allowed: false,
                ..
            }
        )));
    }

    #[test]
    fn assistant_script_runs_to_completion() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Assistant { start: true });
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::Assistant(a)) if a.phase == AssistantPhase::Opening
        ));
        let mut saw_speaking = false;
        for second in 1..=10 {
            d.tick(1_700_000_000_000 + second * 1000);
            for event in drain(&mut d) {
                if let ShellEvent::Assistant(a) = event {
                    saw_speaking |= a.phase == AssistantPhase::Speaking;
                }
            }
        }
        assert!(saw_speaking);
        assert!(!d.assistant_active);
    }

    #[test]
    fn vehicle_ticks_alternate_parked_and_moving() {
        let mut d = daemon();
        drain(&mut d);
        d.tick(1_700_000_001_000);
        let first = drain(&mut d);
        assert!(first.iter().any(|e| matches!(
            e,
            ShellEvent::Vehicle {
                motion: MotionState::Parked,
                ..
            }
        )));
        for second in 2..=61 {
            d.tick(1_700_000_000_000 + second * 1000);
        }
        let moving = drain(&mut d);
        assert!(moving.iter().any(|e| matches!(
            e,
            ShellEvent::Vehicle {
                motion: MotionState::Moving,
                ..
            }
        )));
    }

    #[test]
    fn music_transport_updates_now_playing() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Music(MusicCommand::Next));
        match d.pop_event() {
            Some(ShellEvent::NowPlaying { now: Some(np) }) => assert_eq!(np.title, TRACKS[1].0),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn video_needs_an_open_player_for_controls() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Video(VideoCommand::Pause));
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::CommandFailed { .. })
        ));
        d.handle(ShellCommand::Video(VideoCommand::Play {
            target: VideoTarget::Search {
                query: "trail".into(),
            },
        }));
        let events = drain(&mut d);
        assert!(events.iter().any(|e| matches!(
            e,
            ShellEvent::Foreground {
                app: AppId::YouTube
            }
        )));
    }

    #[test]
    fn arrival_from_the_phone_appears_once() {
        let mut d = daemon();
        drain(&mut d);
        let mut arrivals = 0;
        for second in 1..=40 {
            d.tick(1_700_000_000_000 + second * 1000);
            arrivals += drain(&mut d)
                .iter()
                .filter(|e| matches!(e, ShellEvent::Arrival { .. }))
                .count();
        }
        assert_eq!(arrivals, 1);
    }

    #[test]
    fn suggestion_list_is_capped() {
        assert!(suggestions_for("a").len() <= 5);
        assert!(suggestions_for("").len() <= 5);
        let s = suggestions_for("Main Street Coffee shop");
        assert!(s.len() <= 5);
    }

    #[test]
    fn places_have_locations() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::FindFuel { request_id: 1 });
        match d.pop_event() {
            Some(ShellEvent::Places { items, .. }) => {
                assert_eq!(items.len(), 3);
                assert!(items.iter().all(|p| p.location.is_valid()));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
