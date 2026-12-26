//! Shared contract of the carlink workspace.
//!
//! Every other crate depends on this one and on nothing else it does not need,
//! so that crates built in parallel fit together and `carlinkd` can wire them:
//!
//! * [`config`]: the single TOML configuration file, with defaults for every knob.
//! * [`secret`]: a wrapper for API keys and tokens that never prints its value.
//! * [`error`]: error types shared across crate boundaries.
//! * [`time`]: timestamps that work before the clock is set.
//! * [`vehicle`]: [`VehicleState`] with per-field source and timestamp, and its bus.
//! * [`media`]: video and PCM audio types exchanged between capture, encoder and session.
//! * [`input`]: touch, button, knob and voice-button events coming from the car.
//! * [`nav`], [`apps`]: destinations, places, music, video, calls and app identifiers.
//! * [`starlink`]: the state of the Starlink dish as the shell shows it.
//! * [`services`]: the object-safe traits that decouple the crates.
//! * [`ipc`]: daemon <-> shell messages (JSON lines on 127.0.0.1).
//! * [`event`]: the daemon-internal event bus.
//! * [`shutdown`]: cooperative shutdown signal.
//! * [`task`]: long-running tasks that survive a panic.
//! * [`transport`]: hand-off types between USB, iAP2 and the CarPlay session.
//! * [`fsutil`]: power-cut-safe file writes.
//!
//! The crate is platform neutral and has no I/O beyond reading the config and
//! secret files and the atomic file writer.

/// The product name: what the car, the phone and the UI title show.
pub const PRODUCT_NAME: &str = "FordPiLink";

pub mod android;
pub mod apps;
pub mod config;
pub mod error;
pub mod event;
pub mod fsutil;
pub mod input;
pub mod ipc;
pub mod media;
pub mod nav;
pub mod patience;
pub mod pictures;
pub mod routine;
pub mod secret;
pub mod services;
pub mod shutdown;
pub mod starlink;
pub mod task;
pub mod time;
pub mod transport;
pub mod vehicle;
pub mod wifi;

pub use android::{AndroidPhase, AndroidStatus};
pub use apps::{
    AppId, AppInfo, AssistantPhase, AssistantSpend, AssistantUiState, CallKind, CallRecord,
    CallState, CallStatus, Contact, ContactsRead, DictationPhase, DictationState, HomeLayout,
    MediaSource, MusicItem, MusicKind, MusicPage, MusicSection, MusicTarget, NowPlaying,
    PhoneLists, PhoneNumber, PickUp, RepeatMode, SeekTo, SignInState, SpotifyAccount,
    SpotifyStatus, TextField, VideoItem, VideoStatus, VideoTarget, WaitingCall,
};
pub use config::Config;
pub use error::{CoreError, ServiceError, ServiceResult};
pub use event::{CoreEvent, EventBus, LinkPhase, LinkStatus, ToastLevel};
pub use input::{
    Button, ButtonEvent, CarCallCommand, CarHidMessage, InputEvent, KnobEvent, SiriAction,
    TouchContact, TouchEvent, TouchPhase, VoiceTrigger,
};
pub use ipc::{ShellCommand, ShellEvent};
pub use media::{
    AudioFormat, AudioStreamKind, DisplayInfo, EncodedVideo, PcmChunk, PixelFormat, VideoFrame,
    VideoRequest,
};
pub use nav::{
    Destination, DestinationSource, FuelQuery, GeoPoint, NavAction, NavApp, NavDelivery,
    NavOutcome, NavRequest, NavStatus, Place, PlaceQuery, PlaceSuggestion,
};
pub use secret::Secret;
pub use services::{
    AppLauncher, AudioNode, LocalAudio, MusicPlayer, Navigator, SpeechAudio, SpeechCloseReason,
    SpeechControl, SpeechDirection, SpeechKind, SpeechRequest, SpeechStream, Telephony,
    VehicleDataSource, VideoPlayer,
};
pub use shutdown::{Shutdown, ShutdownHandle};
pub use starlink::{DishAlert, DishContact, DishState, StarlinkStatus};
pub use time::Stamp;
pub use transport::{BytePipe, CarPlayStartHint, HostReattach, NetLink};
pub use vehicle::{
    CarInfo, DataSource, FixQuality, Gear, GeoFix, Iap2VehicleStatus, MotionState, Sourced,
    VehicleBus, VehicleReading, VehicleSample, VehicleState,
};
