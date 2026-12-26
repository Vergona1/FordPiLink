//! The service traits that decouple the crates.
//!
//! Implementations live in `carlink-apps` (navigation, music, video, app
//! launching), `carlink-phone` (telephony), `carlink-vehicle` (data sources)
//! and `carlink-airplay` (speech audio). Consumers (`carlink-assistant` tools,
//! the shell IPC handler and the HTTP API) hold `Arc<dyn Trait>` only.
//!
//! Every trait is object safe and `Send + Sync`; every method takes `&self`,
//! so implementations use interior mutability (usually a command channel to
//! an actor task). Methods must return within a few seconds: long work is
//! bounded by the implementation's own timeouts and reported as
//! [`ServiceError::Timeout`].

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{mpsc, watch};

use crate::apps::{
    AppId, AppInfo, CallState, Contact, MusicItem, MusicKind, MusicPage, MusicTarget, NowPlaying,
    PhoneLists, PickUp, SeekTo, TextField, VideoItem, VideoStatus, VideoTarget,
};
use crate::error::{ServiceError, ServiceResult};
use crate::media::{AudioFormat, PcmChunk};
use crate::nav::{
    Destination, FuelQuery, GeoPoint, MapTurn, NavOutcome, NavRequest, NavStatus, Place,
    PlaceQuery, PlaceSuggestion, ReportKind, RouteOption, RoutePreferences, RouteProgress,
};
use crate::shutdown::Shutdown;
use crate::vehicle::{DataSource, VehicleReading};

fn no_app_control() -> ServiceError {
    ServiceError::not_supported("the navigation app cannot be operated from here")
}

/// Navigation: Waze and Google Maps, place search, fuel stops.
#[async_trait]
pub trait Navigator: Send + Sync {
    /// Resolves the destination (geocoding when only text is known) and
    /// delivers it to the navigation app according to the arrival policy.
    async fn navigate(&self, request: NavRequest) -> ServiceResult<NavOutcome>;
    /// Searches places by text around a point (the car when `near` is `None`).
    async fn search_places(&self, query: PlaceQuery) -> ServiceResult<Vec<Place>>;
    /// Autocomplete for the on-screen and phone search boxes. `session` groups
    /// the keystrokes of one search for provider billing.
    async fn suggest(
        &self,
        text: &str,
        session: &str,
        near: Option<GeoPoint>,
    ) -> ServiceResult<Vec<PlaceSuggestion>>;
    /// Turns a chosen suggestion into a place with coordinates.
    async fn resolve_suggestion(
        &self,
        suggestion: &PlaceSuggestion,
        session: &str,
    ) -> ServiceResult<Place>;
    /// Finds fuel stations nearby or along the active route, nearest first,
    /// using the vehicle range when no radius is given.
    async fn find_fuel(&self, query: FuelQuery) -> ServiceResult<Vec<Place>>;
    /// Stops guidance.
    async fn cancel(&self) -> ServiceResult<()>;
    /// Adds a stop on the way to the active destination and keeps that
    /// destination. Fails with `NotFound` when no route is active.
    async fn add_stop(&self, _stop: Destination) -> ServiceResult<NavOutcome> {
        Err(no_app_control())
    }
    /// Takes the stops out again; the destination stays.
    async fn remove_stops(&self) -> ServiceResult<()> {
        Err(no_app_control())
    }
    /// The routes the app offers to the active destination.
    async fn route_options(&self) -> ServiceResult<Vec<RouteOption>> {
        Err(no_app_control())
    }
    /// Takes the route with this [`RouteOption::number`]; returns it.
    async fn choose_route(&self, _number: u8) -> ServiceResult<RouteOption> {
        Err(no_app_control())
    }
    /// Changes which roads are avoided. An active route is planned again.
    async fn set_route_preferences(&self, _roads: RoutePreferences) -> ServiceResult<()> {
        Err(no_app_control())
    }
    /// Makes the map of Waze turn with the car again. One step for each call: back to the
    /// car when the map was moved away, else off with its setting "north up".
    async fn turn_map_with_car(&self) -> ServiceResult<MapTurn> {
        Err(no_app_control())
    }
    /// Reports something at the car's position to other drivers. Other people
    /// see it: callers ask the driver first.
    async fn report(&self, _kind: ReportKind) -> ServiceResult<()> {
        Err(no_app_control())
    }
    /// Arrival, distance left and next turn, as far as the app shows them.
    async fn progress(&self) -> ServiceResult<RouteProgress> {
        Err(no_app_control())
    }
    /// The next turn, and the rest of the drive as far as it is known without a look
    /// at the app. Only when the turn is not known the app is looked at.
    async fn next_turn(&self) -> ServiceResult<RouteProgress> {
        self.progress().await
    }
    /// Current status.
    async fn status(&self) -> ServiceResult<NavStatus>;
    /// Names of the places where a drive at this time usually goes, the likeliest first.
    async fn usual_now(&self) -> ServiceResult<Vec<String>> {
        Err(ServiceError::not_supported("no places are learned here"))
    }
    /// Most recent destinations, newest first.
    async fn recents(&self, limit: usize) -> ServiceResult<Vec<Destination>>;
}

/// Music: Spotify.
#[async_trait]
pub trait MusicPlayer: Send + Sync {
    /// Searches the catalogue. An empty `kinds` means tracks, albums and playlists.
    async fn search(
        &self,
        query: &str,
        kinds: &[MusicKind],
        limit: usize,
    ) -> ServiceResult<Vec<MusicItem>>;
    /// Starts playback of a URI or of the best match; returns what was started.
    async fn play(&self, target: MusicTarget) -> ServiceResult<MusicItem>;
    /// Pauses.
    async fn pause(&self) -> ServiceResult<()>;
    /// Resumes.
    async fn resume(&self) -> ServiceResult<()>;
    /// Whether the player has its connection to the service. One that died a moment
    /// ago may still count.
    fn is_connected(&self) -> bool {
        true
    }
    /// It is silent and will play in a moment by itself, unless it is paused.
    fn is_starting(&self) -> bool {
        false
    }
    /// Goes on with music of an earlier drive. Unlike [`MusicPlayer::play`] it
    /// leaves the screen alone. `Ok` once it plays. `Denied` only when the service
    /// answered and still played nothing: everything else may be the internet.
    async fn pick_up(&self, _music: PickUp) -> ServiceResult<()> {
        Err(ServiceError::not_supported("this player cannot do that"))
    }
    /// Starts the player itself anew and returns at once. What played is returned: it can
    /// go on with [`Self::pick_up`] as soon as [`Self::is_online`] says so.
    async fn restart(&self) -> ServiceResult<Option<PickUp>> {
        Err(ServiceError::not_supported("this player cannot do that"))
    }
    /// Whether the player itself has its connection.
    async fn is_online(&self) -> bool {
        true
    }
    /// Next track.
    async fn next(&self) -> ServiceResult<()>;
    /// Previous track.
    async fn previous(&self) -> ServiceResult<()>;
    /// Seeks inside the current track.
    async fn seek(&self, to: SeekTo) -> ServiceResult<()>;
    /// Adds an item to the queue; returns what was queued.
    async fn queue(&self, target: MusicTarget) -> ServiceResult<MusicItem>;
    /// Sets the player volume, 0..=100.
    async fn set_volume(&self, percent: u8) -> ServiceResult<()>;
    /// What is playing; `None` when nothing is loaded.
    async fn now_playing(&self) -> ServiceResult<Option<NowPlaying>>;
    /// Saves (`true`) or removes (`false`) the current track in the library.
    async fn set_liked(&self, liked: bool) -> ServiceResult<()>;
    /// Random order on or off.
    async fn set_shuffle(&self, _on: bool) -> ServiceResult<()> {
        Err(ServiceError::unavailable("this player has no shuffle"))
    }
    /// Repeats the list, the song or nothing.
    async fn set_repeat(&self, _mode: crate::apps::RepeatMode) -> ServiceResult<()> {
        Err(ServiceError::unavailable("this player has no repeat"))
    }
    /// A page of the music screen (see [`MusicPage`]).
    async fn browse(&self, _uri: &str) -> ServiceResult<MusicPage> {
        Err(ServiceError::unavailable("this player has no pages"))
    }
    /// Starts the radio of an artist, album, track or playlist.
    async fn radio(&self, _uri: &str) -> ServiceResult<()> {
        Err(ServiceError::unavailable("this player has no radio"))
    }
    /// The bytes of a cover (JPEG or PNG).
    async fn picture(&self, _url: &str) -> ServiceResult<Vec<u8>> {
        Err(ServiceError::unavailable("this player has no covers"))
    }
}

/// Video: YouTube in the Chromium kiosk.
///
/// Whether video may be shown while moving is decided by the caller from
/// `safety.allow_video_in_motion`; implementations do not gate on motion.
#[async_trait]
pub trait VideoPlayer: Send + Sync {
    /// Searches YouTube.
    async fn search(&self, query: &str, limit: usize) -> ServiceResult<Vec<VideoItem>>;
    /// Opens the player if needed and plays; returns what was started.
    async fn play(&self, target: VideoTarget) -> ServiceResult<VideoItem>;
    /// Pauses.
    async fn pause(&self) -> ServiceResult<()>;
    /// Resumes.
    async fn resume(&self) -> ServiceResult<()>;
    /// Mutes or unmutes.
    async fn set_muted(&self, muted: bool) -> ServiceResult<()>;
    /// Sets the player volume, 0..=100.
    async fn set_volume(&self, percent: u8) -> ServiceResult<()>;
    /// Seeks.
    async fn seek(&self, to: SeekTo) -> ServiceResult<()>;
    /// Next video.
    async fn next(&self) -> ServiceResult<()>;
    /// Previous video.
    async fn previous(&self) -> ServiceResult<()>;
    /// Leaves fullscreen, or goes one page back on the site. `false` when there is
    /// no page to go back to: the caller then shows the launcher.
    async fn back(&self) -> ServiceResult<bool>;
    /// Replaces the text of the page's focused field and submits it (a field
    /// with several lines is only filled). `NotFound` when no field has the focus.
    async fn type_text(&self, text: &str) -> ServiceResult<()>;
    /// Takes the focus off the page's text field.
    async fn leave_field(&self) -> ServiceResult<()>;
    /// Shows the picture alone on the whole screen, or the page again. `NotFound`
    /// without a video.
    async fn set_fullscreen(&self, fullscreen: bool) -> ServiceResult<()>;
    /// Whether the next Short comes by itself when one has played to its end.
    fn set_shorts_autoplay(&self, _on: bool) {}
    /// Stops playback and closes the player.
    async fn close(&self) -> ServiceResult<()>;
    /// Current status.
    async fn status(&self) -> ServiceResult<VideoStatus>;
}

/// Phone calls through the paired iPhone (HFP) and its phone book (PBAP).
#[async_trait]
pub trait Telephony: Send + Sync {
    /// Dials a number.
    async fn dial(&self, number: &str) -> ServiceResult<()>;
    /// Answers the incoming call.
    async fn answer(&self) -> ServiceResult<()>;
    /// Ends or rejects the current call.
    async fn hang_up(&self) -> ServiceResult<()>;
    /// Rejects the waiting call ([`CallState::waiting`]) and keeps the current
    /// one. `NotSupported` when the backend cannot.
    async fn reject_waiting(&self) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this phone link cannot reject a waiting call",
        ))
    }
    /// Swaps the active and the held call; with one call, holds or resumes it.
    /// `NotSupported` when the backend cannot.
    async fn swap_calls(&self) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this phone link cannot swap calls",
        ))
    }
    /// Ends every call. `NotSupported` when the backend cannot.
    async fn hang_up_all(&self) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this phone link cannot end all calls at once",
        ))
    }
    /// Sends DTMF digits during a call.
    async fn send_dtmf(&self, digits: &str) -> ServiceResult<()>;
    /// Moves the sound of the call to the car, or to the phone. `NotSupported` when
    /// the backend cannot.
    async fn set_audio_in_car(&self, in_car: bool) -> ServiceResult<()> {
        let _ = in_car;
        Err(ServiceError::not_supported(
            "this phone link cannot move the call audio",
        ))
    }
    /// Mutes or unmutes our microphone in the call.
    async fn set_muted(&self, muted: bool) -> ServiceResult<()>;
    /// Current phone and call state.
    async fn call_state(&self) -> ServiceResult<CallState>;
    /// A receiver that always holds the latest state.
    fn watch_calls(&self) -> watch::Receiver<CallState>;
    /// Looks contacts up by name (case-insensitive, fuzzy), best match first.
    async fn find_contacts(&self, query: &str, limit: usize) -> ServiceResult<Vec<Contact>>;
    /// The whole phone book by name, without the postal addresses. A search for
    /// nothing finds nobody, so that nobody is called by mistake; this is for a list.
    async fn all_contacts(&self) -> ServiceResult<Vec<Contact>> {
        Ok(Vec::new())
    }
    /// The favourites and the call history of the phone.
    fn phone_lists(&self) -> Arc<PhoneLists> {
        Arc::default()
    }
    /// Reads contacts, favourites and calls again soon.
    async fn read_lists(&self) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this phone link reads no lists",
        ))
    }
}

/// App launching and screen ownership on the Pi.
#[async_trait]
pub trait AppLauncher: Send + Sync {
    /// Brings an app to the front, starting it if needed. An app that already
    /// runs keeps its state: YouTube goes on playing.
    async fn launch(&self, app: AppId) -> ServiceResult<()>;
    /// Opens a sign-in page in the kiosk browser and brings it to the front as
    /// [`AppId::Browser`]. `url` must be https on a host the implementation
    /// knows as a sign-in host; anything else is `Denied`. `NotSupported` when
    /// there is no browser.
    async fn open_sign_in_page(&self, url: &str) -> ServiceResult<()> {
        let _ = url;
        Err(ServiceError::not_supported("there is no browser here"))
    }
    /// One page back in the Starlink account window. `false`: this is its first page.
    async fn account_back(&self) -> ServiceResult<bool> {
        Ok(false)
    }
    /// The text field the user tapped on the web page in front (a sign-in page or the
    /// Starlink account), if any.
    async fn sign_in_field(&self) -> ServiceResult<Option<TextField>> {
        Ok(None)
    }
    /// Replaces the text of that field, and sends the form when no field of it
    /// is left empty. `NotFound` when no field has the focus. The text may be a
    /// password: it is never logged.
    async fn type_into_sign_in(&self, _text: &str) -> ServiceResult<()> {
        Err(ServiceError::not_supported("there is no browser here"))
    }
    /// Takes the focus off that field.
    async fn leave_sign_in_field(&self) -> ServiceResult<()> {
        Err(ServiceError::not_supported("there is no browser here"))
    }
    /// Closes an app (no effect on shell screens).
    async fn close(&self, app: AppId) -> ServiceResult<()>;
    /// Ends an app, opens it again and brings it to the front. A route that is known to
    /// run in it goes on.
    async fn restart(&self, app: AppId) -> ServiceResult<()> {
        self.close(app.clone()).await?;
        self.launch(app).await
    }
    /// Starts all apps anew that are no part of this daemon: Android with everything in it,
    /// and YouTube. Returns before Android is back.
    async fn restart_all(&self) -> ServiceResult<()> {
        Err(ServiceError::not_supported("there is no Android here"))
    }
    /// Makes what the app in front draws larger or smaller; 100 is the usual size.
    async fn set_zoom(&self, _percent: u16) -> ServiceResult<()> {
        Ok(())
    }
    /// Returns to the launcher.
    async fn go_home(&self) -> ServiceResult<()>;
    /// The app that owns the screen.
    async fn foreground(&self) -> ServiceResult<AppId>;
    /// All launcher entries.
    async fn list(&self) -> ServiceResult<Vec<AppInfo>>;
}

/// A producer of vehicle data that owns its own I/O (the OBD-II adapter,
/// gpsd). Data that arrives through the CarPlay link is pushed by `carlinkd`
/// instead and needs no implementation of this trait.
#[async_trait]
pub trait VehicleDataSource: Send + Sync {
    /// Which source this is.
    fn id(&self) -> DataSource;
    /// Runs until `shutdown` fires, sending readings into `sink`. The
    /// implementation reconnects by itself; it returns `Err` only when it can
    /// never work (disabled hardware, bad configuration).
    async fn run(
        &self,
        sink: mpsc::Sender<VehicleReading>,
        shutdown: Shutdown,
    ) -> ServiceResult<()>;
}

/// Which duplex audio session to open towards the car.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpeechKind {
    /// The assistant: MainAudio, audioType `speechRecognition`.
    Assistant,
    /// A phone call: MainAudio, audioType `telephony`.
    Telephony,
}

/// Parameters of [`SpeechAudio::open`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeechRequest {
    /// Which session.
    pub kind: SpeechKind,
    /// Preferred sample rate; the car's `/info` decides, so the granted
    /// format in [`SpeechStream::format`] may differ.
    pub preferred_rate: u32,
}

/// Speaking/listening indication for the car (CarPlay `speechMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpeechDirection {
    /// We are listening to the microphone (`speechMode` 2).
    Listening,
    /// We are speaking (`speechMode` 1).
    Speaking,
}

/// Why a duplex session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpeechCloseReason {
    /// Closed by us, normally.
    Done,
    /// The car took MainAudio (reverse chime, its own assistant, a call).
    Preempted,
    /// The car refused or never answered the stream SETUP.
    OpenFailed,
    /// No microphone packet arrived.
    NoMic,
    /// The CarPlay session went away.
    SessionLost,
}

/// Control side of an open duplex session.
#[async_trait]
pub trait SpeechControl: Send + Sync {
    /// Tells the car whether we listen or speak.
    async fn set_direction(&self, direction: SpeechDirection) -> ServiceResult<()>;
    /// Drops audio queued for playout (barge-in).
    async fn flush_playout(&self) -> ServiceResult<()>;
    /// Milliseconds of audio queued and not yet sent to the car.
    fn queued_ms(&self) -> u32;
    /// Tears the stream down and restores the previous audio state. Idempotent.
    async fn close(&self) -> ServiceResult<()>;
    /// Holds `Some(reason)` once the session has ended, for whatever cause.
    fn closed(&self) -> watch::Receiver<Option<SpeechCloseReason>>;
}

/// An open duplex PCM session with the car: microphone in, speaker out.
///
/// Dropping the stream closes the session. Both directions use `format`;
/// resampling to and from the consumer's rate is the consumer's job.
pub struct SpeechStream {
    /// The granted PCM format (mono, the car's choice of rate).
    pub format: AudioFormat,
    /// Car microphone, in arrival order. Bounded; old audio is dropped when
    /// the consumer is slow.
    pub mic: mpsc::Receiver<PcmChunk>,
    /// Audio to play through the car speakers. Bounded; `send().await`
    /// provides back-pressure against the playout queue.
    pub speaker: mpsc::Sender<PcmChunk>,
    /// Session control.
    pub control: Arc<dyn SpeechControl>,
}

impl fmt::Debug for SpeechStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpeechStream")
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

/// Opens duplex PCM sessions to the car's microphone and speakers through the
/// CarPlay MainAudio stream. Implemented by `carlink-airplay`.
#[async_trait]
pub trait SpeechAudio: Send + Sync {
    /// `true` when a CarPlay session is streaming and the car lists a usable
    /// PCM format for this kind.
    fn is_available(&self, kind: SpeechKind) -> bool;
    /// `true` when the car plays its own sound right now: the radio, or a call on its
    /// own Bluetooth. Also while a stream of ours has it only for a time.
    fn car_has_sound(&self) -> bool {
        false
    }
    /// Pauses/tears down media audio, claims MainAudio, sets up the duplex
    /// stream and returns it. Fails with `Unavailable` without a session,
    /// `Denied` while a higher-priority stream is active, `NotSupported`
    /// when the car offers no usable format.
    async fn open(&self, request: SpeechRequest) -> ServiceResult<SpeechStream>;
}

/// A node of the local audio graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AudioNode {
    /// `node.name`: what [`LocalAudio::capture`] and
    /// [`LocalAudio::playback`] take.
    pub name: String,
    /// `media.class` (`Audio/Source`, `Audio/Sink`, `Stream/Input/Audio`, ...),
    /// empty when the node has none.
    pub media_class: String,
}

/// PCM access to the local PipeWire graph. Implemented by `carlink-media`
/// (it spawns `pw-cat`); used by the phone call bridge and by `carlinkd`.
#[async_trait]
pub trait LocalAudio: Send + Sync {
    /// Captures from a node (a sink's monitor or a source) by name. The
    /// stream ends when the receiver is dropped.
    async fn capture(
        &self,
        node: &str,
        format: AudioFormat,
    ) -> ServiceResult<mpsc::Receiver<PcmChunk>>;
    /// Plays into a node by name. The stream ends when the sender is dropped.
    async fn playback(
        &self,
        node: &str,
        format: AudioFormat,
    ) -> ServiceResult<mpsc::Sender<PcmChunk>>;
    /// Names of nodes whose name contains `pattern` (finding the BlueZ HFP
    /// source and sink of the connected phone).
    async fn find_nodes(&self, pattern: &str) -> ServiceResult<Vec<String>>;
    /// Nodes whose property `key` equals `value`, ignoring ASCII case, for
    /// example `api.bluez5.address`. `NotSupported` when the implementation
    /// cannot read properties; callers then fall back to
    /// [`LocalAudio::find_nodes`].
    async fn find_nodes_by_property(
        &self,
        key: &str,
        value: &str,
    ) -> ServiceResult<Vec<AudioNode>> {
        let _ = (key, value);
        Err(ServiceError::not_supported(
            "node properties are not readable here",
        ))
    }
}

/// Compile-time proof that every trait stays object safe and `Send + Sync`.
#[allow(dead_code, clippy::too_many_arguments)]
fn assert_object_safe(
    _: &Arc<dyn Navigator>,
    _: &Arc<dyn MusicPlayer>,
    _: &Arc<dyn VideoPlayer>,
    _: &Arc<dyn Telephony>,
    _: &Arc<dyn AppLauncher>,
    _: &Arc<dyn VehicleDataSource>,
    _: &Arc<dyn SpeechAudio>,
    _: &Arc<dyn SpeechControl>,
    _: &Arc<dyn LocalAudio>,
) {
    fn send_sync<T: Send + Sync + ?Sized>() {}
    send_sync::<dyn Navigator>();
    send_sync::<dyn MusicPlayer>();
    send_sync::<dyn VideoPlayer>();
    send_sync::<dyn Telephony>();
    send_sync::<dyn AppLauncher>();
    send_sync::<dyn VehicleDataSource>();
    send_sync::<dyn SpeechAudio>();
    send_sync::<dyn SpeechControl>();
    send_sync::<dyn LocalAudio>();
    send_sync::<SpeechStream>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vehicle::VehicleSample;

    struct FakeObd;

    #[async_trait]
    impl VehicleDataSource for FakeObd {
        fn id(&self) -> DataSource {
            DataSource::Obd2
        }
        async fn run(
            &self,
            sink: mpsc::Sender<VehicleReading>,
            mut shutdown: Shutdown,
        ) -> ServiceResult<()> {
            sink.send(VehicleReading::now(
                DataSource::Obd2,
                VehicleSample::EngineRpm(750.0),
            ))
            .await
            .map_err(|_| ServiceError::unavailable("sink closed"))?;
            shutdown.wait().await;
            Ok(())
        }
    }

    struct FakeControl {
        closed: watch::Sender<Option<SpeechCloseReason>>,
    }

    #[async_trait]
    impl SpeechControl for FakeControl {
        async fn set_direction(&self, _direction: SpeechDirection) -> ServiceResult<()> {
            Ok(())
        }
        async fn flush_playout(&self) -> ServiceResult<()> {
            Ok(())
        }
        fn queued_ms(&self) -> u32 {
            0
        }
        async fn close(&self) -> ServiceResult<()> {
            self.closed.send_replace(Some(SpeechCloseReason::Done));
            Ok(())
        }
        fn closed(&self) -> watch::Receiver<Option<SpeechCloseReason>> {
            self.closed.subscribe()
        }
    }

    /// Loops the speaker back into the microphone.
    struct LoopbackSpeech;

    #[async_trait]
    impl SpeechAudio for LoopbackSpeech {
        fn is_available(&self, _kind: SpeechKind) -> bool {
            true
        }
        async fn open(&self, request: SpeechRequest) -> ServiceResult<SpeechStream> {
            let (speaker, mut from_consumer) = mpsc::channel::<PcmChunk>(8);
            let (to_consumer, mic) = mpsc::channel::<PcmChunk>(8);
            tokio::spawn(async move {
                while let Some(chunk) = from_consumer.recv().await {
                    if to_consumer.send(chunk).await.is_err() {
                        break;
                    }
                }
            });
            let (closed, _) = watch::channel(None);
            Ok(SpeechStream {
                format: AudioFormat::new(request.preferred_rate, 1),
                mic,
                speaker,
                control: Arc::new(FakeControl { closed }),
            })
        }
    }

    struct OldAudio;

    #[async_trait]
    impl LocalAudio for OldAudio {
        async fn capture(
            &self,
            _node: &str,
            _format: AudioFormat,
        ) -> ServiceResult<mpsc::Receiver<PcmChunk>> {
            Err(ServiceError::not_found("no node"))
        }
        async fn playback(
            &self,
            _node: &str,
            _format: AudioFormat,
        ) -> ServiceResult<mpsc::Sender<PcmChunk>> {
            Err(ServiceError::not_found("no node"))
        }
        async fn find_nodes(&self, _pattern: &str) -> ServiceResult<Vec<String>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn an_implementation_without_property_lookup_says_so() {
        // "Not supported" and "no such node" must differ: callers fall back
        // to the name patterns only on the first.
        let audio: Box<dyn LocalAudio> = Box::new(OldAudio);
        assert!(matches!(
            audio
                .find_nodes_by_property("api.bluez5.address", "x")
                .await,
            Err(ServiceError::NotSupported(_))
        ));
    }

    #[tokio::test]
    async fn data_source_as_trait_object() {
        let source: Arc<dyn VehicleDataSource> = Arc::new(FakeObd);
        let (tx, mut rx) = mpsc::channel(4);
        let (handle, shutdown) = crate::shutdown::ShutdownHandle::new();
        let task = tokio::spawn({
            let source = Arc::clone(&source);
            async move { source.run(tx, shutdown).await }
        });
        let reading = rx.recv().await.unwrap();
        assert_eq!(reading.source, DataSource::Obd2);
        handle.trigger();
        assert!(task.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn speech_stream_is_duplex() {
        let audio: Arc<dyn SpeechAudio> = Arc::new(LoopbackSpeech);
        assert!(audio.is_available(SpeechKind::Assistant));
        let mut stream = audio
            .open(SpeechRequest {
                kind: SpeechKind::Assistant,
                preferred_rate: 24_000,
            })
            .await
            .unwrap();
        assert_eq!(stream.format, AudioFormat::SPEECH_24K);
        stream
            .speaker
            .send(PcmChunk::silence(stream.format, 480))
            .await
            .unwrap();
        assert_eq!(stream.mic.recv().await.unwrap().frames(), 480);
        let closed = stream.control.closed();
        stream.control.close().await.unwrap();
        assert_eq!(*closed.borrow(), Some(SpeechCloseReason::Done));
        assert!(format!("{stream:?}").contains("SpeechStream"));
    }
}
