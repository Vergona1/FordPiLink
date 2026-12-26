//! End-to-end tests: the real service against the [`FakeCar`] over loopback.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use carlink_core::config::Config;
use carlink_core::config::link::SecurityProfile;
use carlink_core::error::ServiceError;
use carlink_core::event::{CoreEvent, EventBus, LinkPhase};
use carlink_core::input::{InputEvent, VoiceTrigger};
use carlink_core::media::{AudioFormat, EncodedVideo, PcmChunk, VideoRequest};
use carlink_core::services::{
    SpeechAudio, SpeechCloseReason, SpeechDirection, SpeechKind, SpeechRequest,
};
use carlink_core::shutdown::ShutdownHandle;
use carlink_core::transport::{CarPlayStartHint, NetLink};
use carlink_core::vehicle::VehicleBus;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;

use super::*;
use crate::pairing::{PairedCar, PairingStore, hex};
use crate::screen::avcc_record;
use crate::{CarPlayHandle, CarPlayService, LinkUp, SessionIo};

const SPS: &[u8] = &[0x67, 0x42, 0x00, 0x1f, 0xe9];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21];
/// The same slice in AVCC form, as the car must decrypt it.
const IDR_AVCC: &[u8] = &[0, 0, 0, 4, 0x65, 0x88, 0x84, 0x21];
const WAIT: Duration = Duration::from_secs(40);

struct Rig {
    dir: PathBuf,
    cfg: Arc<Config>,
    car: FakeCarHandle,
    handle: CarPlayHandle,
    video: mpsc::Sender<EncodedVideo>,
    video_requests: mpsc::Receiver<VideoRequest>,
    input: mpsc::Receiver<InputEvent>,
    events: broadcast::Receiver<CoreEvent>,
    media: mpsc::Sender<PcmChunk>,
    nav: mpsc::Sender<PcmChunk>,
    _alert: mpsc::Sender<PcmChunk>,
    shutdown: ShutdownHandle,
    runner: JoinHandle<Result<(), crate::AirPlayError>>,
    _hint: watch::Sender<Option<CarPlayStartHint>>,
    _ended: watch::Sender<bool>,
    _stuck: oneshot::Receiver<crate::LinkStuck>,
    _links: mpsc::Sender<LinkUp>,
    seen: Vec<CarReport>,
}

fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("carlink-airplay-e2e-{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn test_config(dir: &Path, port: u16) -> Config {
    let mut cfg = Config::from_toml_str("").expect("default config parses");
    cfg.general.log_dir = dir.join("log");
    cfg.carplay.identity.identity_path = dir.join("identity.json");
    cfg.carplay.pairing_store_path = dir.join("pairings.json");
    cfg.carplay.request_timeout_ms = 3_000;
    cfg.carplay.feedback_interval_ms = 500;
    cfg.carplay.keepalive_interval_ms = 1_000;
    cfg.carplay.backoff_ms = 200;
    cfg.carplay.fallback_port = port;
    cfg
}

impl Rig {
    async fn start(options: FakeCarOptions, tweak: impl FnOnce(&mut Config, &Path)) -> Rig {
        let dir = scratch_dir();
        let car = FakeCar::start_with(options).await.expect("fake car starts");
        let mut cfg = test_config(&dir, car.control_port);
        tweak(&mut cfg, &dir);
        let cfg = Arc::new(cfg);
        let (video_tx, video_rx) = mpsc::channel(16);
        let (video_req_tx, video_req_rx) = mpsc::channel(64);
        let (input_tx, input_rx) = mpsc::channel(64);
        let (media_tx, media_rx) = mpsc::channel(64);
        let (nav_tx, nav_rx) = mpsc::channel(8);
        let (alert_tx, alert_rx) = mpsc::channel(8);
        let bus = EventBus::new(256);
        let events = bus.subscribe();
        let io = SessionIo {
            video: video_rx,
            video_requests: video_req_tx,
            media_audio: media_rx,
            nav_audio: nav_rx,
            alert_audio: alert_rx,
            input: input_tx,
            events: bus,
            vehicle: VehicleBus::new(5_000),
        };
        let (service, handle) = CarPlayService::new(Arc::clone(&cfg), io);
        let (shutdown, listener) = ShutdownHandle::new();
        let (link_tx, link_rx) = mpsc::channel(1);
        let runner = tokio::spawn(service.run(link_rx, listener));
        let (hint_tx, hint_rx) = watch::channel(Some(CarPlayStartHint {
            addresses: vec!["127.0.0.1".to_owned()],
            port: Some(car.control_port),
            device_id: Some(CAR_ID.to_owned()),
            ..CarPlayStartHint::default()
        }));
        let (ended_tx, ended_rx) = watch::channel(false);
        let (stuck_tx, stuck_rx) = oneshot::channel();
        link_tx
            .send(LinkUp {
                net: NetLink {
                    ifname: "test0".to_owned(),
                    ifindex: 0,
                    mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
                },
                hint: hint_rx,
                ready: watch::channel(Some(0)).1,
                ended: ended_rx,
                stuck: stuck_tx,
            })
            .await
            .expect("link accepted");
        Rig {
            dir,
            cfg,
            car,
            handle,
            video: video_tx,
            video_requests: video_req_rx,
            input: input_rx,
            events,
            media: media_tx,
            nav: nav_tx,
            _alert: alert_tx,
            shutdown,
            runner,
            _hint: hint_tx,
            _ended: ended_tx,
            _stuck: stuck_rx,
            _links: link_tx,
            seen: Vec::new(),
        }
    }

    /// Reads car reports until one matches; everything read is kept in `seen`.
    async fn report(&mut self, what: &str, pred: impl Fn(&CarReport) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.car.reports.recv()).await {
                Ok(Some(report)) => {
                    let hit = pred(&report);
                    self.seen.push(report);
                    if hit {
                        return;
                    }
                }
                _ => {
                    let brief = |r: &&CarReport| {
                        !matches!(r, CarReport::Feedback | CarReport::ScreenHeader { .. })
                    };
                    let seen: Vec<&CarReport> = self.seen.iter().filter(brief).collect();
                    let order = self.car.observed().order;
                    let order: Vec<&String> =
                        order.iter().filter(|o| *o != "POST /feedback").collect();
                    panic!("no car report: {what}; seen {seen:?}; order {order:?}")
                }
            }
        }
    }

    /// Like [`Rig::report`], but a report already read counts too.
    async fn saw(&mut self, what: &str, pred: impl Fn(&CarReport) -> bool) {
        if !self.seen.iter().any(&pred) {
            self.report(what, pred).await;
        }
    }

    async fn streaming(&mut self) {
        self.report("screen SETUP", |r| matches!(r, CarReport::Feedback))
            .await;
        until("handle reports streaming", || self.handle.is_streaming()).await;
    }

    async fn send_idr(&self) {
        self.video
            .send(EncodedVideo::Config {
                sps: Bytes::from_static(SPS),
                pps: Bytes::from_static(PPS),
            })
            .await
            .expect("config queued");
        self.video
            .send(EncodedVideo::Frame {
                data: Bytes::from_static(IDR),
                keyframe: true,
                pts_us: 0,
            })
            .await
            .expect("frame queued");
    }

    async fn event(&mut self, what: &str, pred: impl Fn(&CoreEvent) -> bool) -> CoreEvent {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.events.recv()).await {
                Ok(Ok(event)) if pred(&event) => return event,
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                _ => panic!("no event: {what}"),
            }
        }
    }

    async fn input_event(&mut self, what: &str, pred: impl Fn(&InputEvent) -> bool) -> InputEvent {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.input.recv()).await {
                Ok(Some(event)) if pred(&event) => return event,
                Ok(Some(_)) => {}
                _ => panic!("no input event: {what}"),
            }
        }
    }

    async fn video_request(&mut self, what: &str, pred: impl Fn(&VideoRequest) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.video_requests.recv()).await {
                Ok(Some(request)) if pred(&request) => return,
                Ok(Some(_)) => {}
                _ => panic!("no video request: {what}"),
            }
        }
    }

    async fn finish(self) {
        self.shutdown.trigger();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.runner).await;
        self.car.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Polls until `cond` holds.
async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn position(order: &[String], from: usize, what: &str) -> Option<usize> {
    order
        .iter()
        .enumerate()
        .skip(from)
        .find(|(_, entry)| entry.as_str() == what)
        .map(|(i, _)| i)
}

fn count(order: &[String], what: &str) -> usize {
    order.iter().filter(|entry| entry.as_str() == what).count()
}

/// `entity` of a resource in `modesChanged` params.
fn resource_entity(modes: &Value, id: i64) -> Option<i64> {
    modes
        .dict_array("resources")?
        .iter()
        .find(|r| r.dict_i64("resourceID") == Some(id))?
        .dict_i64("entity")
}

/// `(entity, speechMode)` of the speech app state.
fn speech_state(modes: &Value) -> Option<(i64, i64)> {
    let entry = modes
        .dict_array("appStates")?
        .iter()
        .find(|a| a.dict_i64("appStateID") == Some(1))?;
    Some((entry.dict_i64("entity")?, entry.dict_i64("speechMode")?))
}

#[tokio::test(flavor = "multi_thread")]
async fn profile_a_unpaired_session_streams_and_decrypts() {
    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    rig.streaming().await;
    rig.send_idr().await;
    rig.report("IDR on the screen stream", |r| {
        matches!(r, CarReport::ScreenHeader { opcode: 0, .. })
    })
    .await;
    assert!(
        rig.seen.contains(&CarReport::Setup { unpaired: true }),
        "the unpaired SETUP was accepted: {:?}",
        rig.seen
    );
    assert!(!rig.seen.contains(&CarReport::Paired));

    let seen = rig.car.observed();
    assert_eq!(seen.control_connections, 1);
    // User-Agent on every request, as configured.
    let agent = rig.cfg.carplay.identity.user_agent.clone();
    assert!(!seen.user_agents.is_empty());
    assert!(
        seen.user_agents
            .iter()
            .all(|a| a.as_deref() == Some(agent.as_str())),
        "{:?}",
        seen.user_agents
    );
    // Profile A: `et` is in the first SETUP.
    assert!(seen.first_setup_keys[0].iter().any(|k| k == "et"));
    assert!(seen.first_setup_keys[0].iter().any(|k| k == "timingPort"));
    // GET /info carries an empty dict.
    assert_eq!(
        seen.info_request_body,
        Some(Value::dict(Vec::<(String, Value)>::new()))
    );
    // Default order: RECORD, modesChanged, screen SETUP.
    let setup = position(&seen.order, 0, "SETUP /setup").expect("SETUP /setup");
    let info = position(&seen.order, setup, "GET /info").expect("GET /info");
    let record = position(&seen.order, info, "RECORD /").expect("RECORD");
    let modes = position(&seen.order, record, "POST /command modesChanged").expect("modes");
    assert!(
        position(&seen.order, modes, "SETUP /").is_some(),
        "{:?}",
        seen.order
    );
    assert_eq!(
        seen.last_modes.as_ref().and_then(|m| resource_entity(m, 1)),
        Some(1)
    );

    // The screen stream: VideoConfig, then the IDR, decrypted with AES-CTR
    // keyed by the advertised streamConnectionID and a zero session key.
    let video: Vec<&ScreenMessage> = seen
        .screen
        .iter()
        .filter(|m| matches!(m.header[4], 0 | 1))
        .collect();
    assert_eq!(video[0].header[4], 1, "VideoConfig first");
    assert_eq!(
        video[0].body,
        avcc_record(SPS, PPS).expect("avcC"),
        "the avcC record"
    );
    assert_eq!(video[0].header[6], 0x04, "minimal header form in profile A");
    assert_eq!(video[1].header[4], 0);
    assert_eq!(video[1].nal_types, vec![5], "an IDR slice");
    assert_eq!(video[1].body, IDR_AVCC.to_vec());
    assert_eq!(video[1].header[5], 0);

    // What the handle shows.
    assert_eq!(
        rig.handle.display().map(|d| (d.width_px, d.height_px)),
        Some((800, 480))
    );
    let car_info = rig.handle.car_info().expect("car info");
    assert_eq!(car_info.manufacturer.as_deref(), Some("Fake Motors"));
    assert_eq!(car_info.firmware.as_deref(), Some("1.0-fake"));
    assert!(
        !rig.dir.join("pairings.json").exists(),
        "nothing was paired"
    );
    rig.event("night mode from /info", |e| {
        matches!(e, CoreEvent::NightMode(true))
    })
    .await;

    // Media audio: plain RTP, stream id 0, never a gap, big-endian PCM.
    rig.saw("media audio SETUP", |r| {
        matches!(
            r,
            CarReport::AudioSetup {
                stream_type: 100,
                input: false,
                ..
            }
        )
    })
    .await;
    until("media RTP flows", || {
        rig.car
            .observed()
            .audio
            .first()
            .is_some_and(|a| a.packets > 5)
    })
    .await;
    let stereo = AudioFormat::new(48_000, 2);
    for _ in 0..8 {
        rig.media
            .send(PcmChunk::new(stereo, vec![0x0102; 960]))
            .await
            .expect("media queued");
    }
    until("media PCM reaches the car", || {
        rig.car.observed().audio[0].samples.contains(&0x0102)
    })
    .await;
    let audio = rig.car.observed().audio[0].clone();
    let descriptor = audio.descriptor.expect("descriptor");
    assert_eq!(descriptor.dict_str("audioType"), Some("media"));
    assert_eq!(descriptor.dict_i64("streamConnectionID"), Some(0));
    assert_eq!(descriptor.dict_i64("audioFormat"), Some(1 << 15));
    assert_eq!(
        descriptor.dict_i64("audioLatencyMs"),
        Some(i64::from(rig.cfg.carplay.audio.latency_ms))
    );
    assert!(
        descriptor.get("dataPort").is_none(),
        "no dataPort without input"
    );
    assert_eq!(audio.last_payload_len, 352 * 2 * 2);
    assert_eq!(audio.bad_packets, 0);
    assert_eq!(audio.first_seq, Some(0));

    // The first-contact log.
    let log_path = crate::first_contact::file_path(&rig.dir.join("log"), CAR_ID);
    let mut log = String::new();
    for _ in 0..100 {
        log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains("step streaming") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        log.contains("first SETUP reply (et = 1): status 200"),
        "{log}"
    );
    assert!(log.contains("enabledFeatures"));
    assert!(log.contains("/info\n"));
    assert!(log.contains("oemIcon: <data 5000 bytes>"));
    assert!(log.contains(&format!("hidDescriptor {TOUCH_UUID}")));
    assert!(log.contains("step GET /info: "));
    assert!(log.contains("step screen SETUP: "));

    // Shutdown says goodbye in order: screen, audio, modes, session.
    rig.shutdown.trigger();
    rig.report("session TEARDOWN", |r| {
        matches!(r, CarReport::Teardown(None))
    })
    .await;
    let tail: Vec<&CarReport> = rig
        .seen
        .iter()
        .filter(|r| {
            matches!(r, CarReport::Teardown(_))
                || matches!(r, CarReport::Command(kind) if kind == "modesChanged")
        })
        .collect();
    let n = tail.len();
    assert_eq!(
        &tail[n - 4..],
        &[
            &CarReport::Teardown(Some(110)),
            &CarReport::Teardown(Some(100)),
            &CarReport::Command("modesChanged".into()),
            &CarReport::Teardown(None),
        ]
    );
    let last = rig.car.observed().last_modes.expect("final modes");
    assert_eq!(resource_entity(&last, 1), Some(2), "screen released");
    assert_eq!(resource_entity(&last, 2), Some(2), "audio released");
    until("the handle forgets the session", || {
        !rig.handle.is_streaming() && rig.handle.display().is_none()
    })
    .await;
    assert!(rig.handle.car_info().is_none());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn car_that_requires_pairing_gets_a_new_connection_and_profile_b() {
    let options = FakeCarOptions {
        require_pairing: true,
        ..FakeCarOptions::default()
    };
    let mut rig = Rig::start(options, |_, _| {}).await;
    rig.streaming().await;
    rig.send_idr().await;
    rig.report("IDR on the screen stream", |r| {
        matches!(r, CarReport::ScreenHeader { opcode: 0, .. })
    })
    .await;

    // 403 on the first connection, then a new one with pairing.
    let idx = |want: &CarReport| rig.seen.iter().position(|r| r == want);
    let refused = idx(&CarReport::SetupRefused(403)).expect("403");
    let second = idx(&CarReport::Connected(2)).expect("second connection");
    let paired = idx(&CarReport::Paired).expect("pair-setup");
    let verified = idx(&CarReport::Verified).expect("pair-verify");
    let setup = idx(&CarReport::Setup { unpaired: false }).expect("paired SETUP");
    assert!(refused < second && second < paired && paired < verified && verified < setup);

    let seen = rig.car.observed();
    assert_eq!(seen.control_connections, 2);
    assert!(seen.first_setup_keys[0].iter().any(|k| k == "et"));
    assert!(
        !seen.first_setup_keys[1].iter().any(|k| k == "et"),
        "the paired SETUP omits et"
    );
    assert!(rig.dir.join("pairings.json").exists(), "pairing stored");

    // ChaCha20-Poly1305 per frame, header as AAD; the paired header variant.
    let video: Vec<&ScreenMessage> = seen
        .screen
        .iter()
        .filter(|m| matches!(m.header[4], 0 | 1))
        .collect();
    assert_eq!(video[0].header[4], 1);
    assert_eq!(video[0].body, avcc_record(SPS, PPS).expect("avcC"));
    if rig.cfg.carplay.video.extended_video_config {
        assert_eq!(video[0].header[6], 0x16);
        assert_eq!(video[0].header[7], 0x01);
        assert_eq!(video[1].header[5], 0x10);
    }
    assert!(
        video[1].authentic,
        "frame tag verified with the header as AAD"
    );
    assert_eq!(video[1].nal_types, vec![5]);
    assert_eq!(video[1].body, IDR_AVCC.to_vec());

    // Audio in profile B: random stream id, header | ct | tag | nonce.
    rig.saw("media audio SETUP", |r| {
        matches!(
            r,
            CarReport::AudioSetup {
                stream_type: 100,
                ..
            }
        )
    })
    .await;
    until("media RTP flows", || {
        rig.car
            .observed()
            .audio
            .first()
            .is_some_and(|a| a.packets > 5)
    })
    .await;
    let audio = rig.car.observed().audio[0].clone();
    let id = audio
        .descriptor
        .as_ref()
        .and_then(|d| d.dict_i64("streamConnectionID"))
        .expect("stream id");
    assert!(id > 0, "a random positive id keys the cipher");
    assert_eq!(audio.last_payload_len, 352 * 2 * 2 + 16 + 8);
    assert_eq!(audio.bad_packets, 0, "every packet authenticated");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn car_closing_the_control_socket_is_redialled_on_the_same_link() {
    let options = FakeCarOptions {
        require_pairing: true,
        ..FakeCarOptions::default()
    };
    let mut rig = Rig::start(options, |_, _| {}).await;
    rig.streaming().await;
    assert_eq!(rig.car.observed().control_connections, 2);

    rig.car.drop_connection().await;
    // The session's end is published first, then the back-off.
    rig.event("screen no longer owned", |e| {
        matches!(e, CoreEvent::ScreenOwned(false))
    })
    .await;
    let backoff = rig
        .event(
            "backoff",
            |e| matches!(e, CoreEvent::Link(s) if s.phase == LinkPhase::Backoff),
        )
        .await;
    assert!(matches!(backoff, CoreEvent::Link(s) if s.attempt == 1 && s.detail.is_some()));

    // The same LinkUp is dialled again; the stored pairing goes straight to
    // pair-verify: no unpaired SETUP, no second pair-setup.
    let before = rig.seen.len();
    rig.report("third connection", |r| matches!(r, CarReport::Connected(3)))
        .await;
    rig.report("streaming again", |r| matches!(r, CarReport::Record))
        .await;
    rig.streaming().await;
    let again = &rig.seen[before..];
    assert!(again.contains(&CarReport::Verified));
    assert!(!again.contains(&CarReport::Paired), "{again:?}");
    assert!(
        !again
            .iter()
            .any(|r| matches!(r, CarReport::SetupRefused(_)))
    );
    let seen = rig.car.observed();
    assert_eq!(seen.control_connections, 3);
    assert!(!seen.first_setup_keys[2].iter().any(|k| k == "et"));
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_stored_pairing_is_forgotten_and_renewed_on_the_same_connection() {
    let options = FakeCarOptions {
        require_pairing: true,
        ..FakeCarOptions::default()
    };
    // The store knows the car's real key, but this car has never seen us.
    let mut rig = Rig::start(options, |cfg, _| {
        let car_key = ed25519_public(&ed25519_from_seed(&CAR_SEED));
        let mut store = PairingStore::load(&cfg.carplay.pairing_store_path);
        store.put(
            CAR_ID,
            PairedCar {
                accessory_id: CAR_ID.to_owned(),
                public_key: hex(&car_key),
            },
        );
    })
    .await;
    rig.streaming().await;
    let idx = |want: &CarReport| rig.seen.iter().position(|r| r == want);
    let paired = idx(&CarReport::Paired).expect("pair-setup ran");
    let verified = idx(&CarReport::Verified).expect("pair-verify succeeded");
    assert!(paired < verified);
    assert!(
        !rig.seen
            .iter()
            .any(|r| matches!(r, CarReport::SetupRefused(_)))
    );
    let seen = rig.car.observed();
    assert_eq!(
        seen.control_connections, 1,
        "repaired on the same connection"
    );
    // pair-verify came first, before any SETUP.
    assert_eq!(seen.order[0], "POST /pair-verify");
    assert!(!seen.first_setup_keys[0].iter().any(|k| k == "et"));
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_homekit_in_the_security_order_never_sends_et() {
    let mut rig = Rig::start(FakeCarOptions::default(), |cfg, _| {
        cfg.carplay.security_order = vec![SecurityProfile::HomeKit];
        cfg.carplay.record_before_streams = false;
    })
    .await;
    rig.streaming().await;
    let seen = rig.car.observed();
    assert_eq!(seen.control_connections, 1);
    assert!(!seen.first_setup_keys[0].iter().any(|k| k == "et"));
    assert!(rig.seen.contains(&CarReport::Paired));
    // record_before_streams = false: modesChanged, screen SETUP, then RECORD.
    let modes = position(&seen.order, 0, "POST /command modesChanged").expect("modes");
    let screen = position(&seen.order, modes, "SETUP /").expect("screen SETUP");
    let record = position(&seen.order, 0, "RECORD /").expect("RECORD");
    assert!(screen < record, "{:?}", seen.order);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn initial_screen_sync_sends_two_modes_changed_before_the_screen_setup() {
    let options = FakeCarOptions {
        screen_take_in_info: true,
        ..FakeCarOptions::default()
    };
    let mut rig = Rig::start(options, |_, _| {}).await;
    rig.streaming().await;
    let seen = rig.car.observed();
    let screen = position(&seen.order, 0, "SETUP /").expect("screen SETUP");
    assert_eq!(
        count(&seen.order[..screen], "POST /command modesChanged"),
        2,
        "MainScreen 2/2, then 1/1: {:?}",
        seen.order
    );
    assert_eq!(
        seen.last_modes.as_ref().and_then(|m| resource_entity(m, 1)),
        Some(1)
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn car_commands_are_answered_first_and_reach_the_daemon() {
    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    rig.streaming().await;
    rig.send_idr().await;
    rig.report("IDR", |r| {
        matches!(r, CarReport::ScreenHeader { opcode: 0, .. })
    })
    .await;
    rig.event("screen owned at start", |e| {
        matches!(e, CoreEvent::ScreenOwned(true))
    })
    .await;

    // changeModes: the reply (status + state) first, then a modesChanged.
    let borrow_screen = Value::dict([
        ("reasonStr", Value::text("Request Screen")),
        (
            "resources",
            Value::Array(vec![Value::dict([
                ("resourceID", Value::Int(1)),
                ("transferType", Value::Int(3)),
                ("transferPriority", Value::Int(500)),
            ])]),
        ),
    ]);
    let (status, body) = rig
        .car
        .change_modes(borrow_screen)
        .await
        .expect("changeModes");
    assert_eq!(status, 200);
    let body = body.expect("plist reply");
    assert_eq!(body.dict_i64("status"), Some(0));
    assert_eq!(
        body.get("params").and_then(|p| resource_entity(p, 1)),
        Some(2)
    );
    until("modesChanged after the reply", || {
        let order = rig.car.observed().order;
        position(&order, 0, "event-reply changeModes")
            .and_then(|reply| position(&order, reply, "POST /command modesChanged"))
            .is_some()
    })
    .await;
    // The car notes the request before it has read what is in it.
    until("the car holds the screen", || {
        let modes = rig.car.observed().last_modes;
        modes.as_ref().and_then(|m| resource_entity(m, 1)) == Some(2)
    })
    .await;
    let seen = rig.car.observed();
    let reply = position(&seen.order, 0, "event-reply changeModes").expect("reply");
    assert_eq!(
        count(&seen.order[..reply], "POST /command modesChanged"),
        1,
        "only the bootstrap modesChanged precedes the reply: {:?}",
        seen.order
    );
    assert_eq!(
        seen.last_modes.as_ref().and_then(|m| resource_entity(m, 1)),
        Some(2)
    );
    rig.event("screen given to the car", |e| {
        matches!(e, CoreEvent::ScreenOwned(false))
    })
    .await;
    rig.video_request("pause", |r| matches!(r, VideoRequest::Pause))
        .await;

    // A touch while the car uses the screen is dropped.
    let touch = [0x01, 0x00, 0x40, 0x00, 0x40];
    assert_eq!(
        rig.car.hid_report(TOUCH_UUID, &touch).await.expect("hid"),
        200
    );

    // The screen comes back: resume, keyframe, and touches count again.
    let release = Value::dict([(
        "resources",
        Value::Array(vec![Value::dict([
            ("resourceID", Value::Int(1)),
            ("transferType", Value::Int(4)),
        ])]),
    )]);
    assert_eq!(
        rig.car.change_modes(release).await.expect("changeModes").0,
        200
    );
    rig.event("screen back", |e| matches!(e, CoreEvent::ScreenOwned(true)))
        .await;
    rig.video_request("resume", |r| matches!(r, VideoRequest::Resume))
        .await;
    rig.video_request("keyframe", |r| matches!(r, VideoRequest::ForceKeyframe))
        .await;
    assert!(
        rig.input.try_recv().is_err(),
        "the touch during the borrow was not forwarded"
    );
    let release_touch = [0x00, 0x00, 0x40, 0x00, 0x40];
    assert_eq!(
        rig.car
            .hid_report(TOUCH_UUID, &release_touch)
            .await
            .expect("hid"),
        200
    );
    assert_eq!(
        rig.car.hid_report(TOUCH_UUID, &touch).await.expect("hid"),
        200
    );
    rig.input_event("touch", |e| matches!(e, InputEvent::Touch(_)))
        .await;

    // The voice button: only the trigger travels; the modes stay untouched.
    let modes_before = count(&rig.car.observed().order, "POST /command modesChanged");
    assert_eq!(rig.car.request_siri(1).await.expect("siri"), 200);
    rig.input_event("prewarm", |e| {
        matches!(
            e,
            InputEvent::Voice {
                trigger: VoiceTrigger::Prewarm
            }
        )
    })
    .await;
    assert_eq!(rig.car.request_siri(2).await.expect("siri"), 200);
    rig.input_event("activate", |e| {
        matches!(
            e,
            InputEvent::Voice {
                trigger: VoiceTrigger::Activate
            }
        )
    })
    .await;
    rig.event("voice event", |e| {
        matches!(e, CoreEvent::Voice(VoiceTrigger::Activate))
    })
    .await;
    assert_eq!(rig.car.request_siri(3).await.expect("siri"), 200);
    rig.input_event("release", |e| {
        matches!(
            e,
            InputEvent::Voice {
                trigger: VoiceTrigger::Release { .. }
            }
        )
    })
    .await;
    // An action value nobody knows is still answered 200.
    assert_eq!(rig.car.request_siri(99).await.expect("siri"), 200);
    // The same button as a HID usage (Consumer 0xCF), after the debounce time.
    tokio::time::sleep(Duration::from_millis(
        rig.cfg.carplay.voice.debounce_ms + 100,
    ))
    .await;
    assert_eq!(
        rig.car.hid_report(KEYS_UUID, &[0x01]).await.expect("hid"),
        200
    );
    rig.input_event("activate by HID", |e| {
        matches!(
            e,
            InputEvent::Voice {
                trigger: VoiceTrigger::Activate
            }
        )
    })
    .await;
    assert_eq!(
        rig.car.hid_report(KEYS_UUID, &[0x00]).await.expect("hid"),
        200
    );
    rig.input_event("release by HID", |e| {
        matches!(
            e,
            InputEvent::Voice {
                trigger: VoiceTrigger::Release { .. }
            }
        )
    })
    .await;
    assert_eq!(
        count(&rig.car.observed().order, "POST /command modesChanged"),
        modes_before,
        "the voice button sends no modesChanged"
    );
    assert!(rig.handle.is_streaming(), "and never ends the session");

    // forceKeyFrame: the encoder is asked, and the next IDR carries a fresh
    // VideoConfig.
    while rig.video_requests.try_recv().is_ok() {}
    assert_eq!(rig.car.force_key_frame().await.expect("forceKeyFrame"), 200);
    rig.video_request("forced keyframe", |r| {
        matches!(r, VideoRequest::ForceKeyframe)
    })
    .await;
    rig.send_idr().await;
    until("second VideoConfig and IDR", || {
        let screen = rig.car.observed().screen;
        screen.iter().filter(|m| m.header[4] == 1).count() == 2
            && screen.iter().filter(|m| m.header[4] == 0).count() == 2
    })
    .await;
    let screen = rig.car.observed().screen;
    let video: Vec<&ScreenMessage> = screen
        .iter()
        .filter(|m| matches!(m.header[4], 0 | 1))
        .collect();
    assert_eq!(
        video.iter().map(|m| m.header[4]).collect::<Vec<_>>(),
        vec![1, 0, 1, 0]
    );
    assert_eq!(video[3].body, IDR_AVCC.to_vec(), "CTR keystream continued");

    // Night mode, unknown commands, garbage.
    assert_eq!(rig.car.set_night_mode(false).await.expect("night"), 200);
    rig.event("night mode off", |e| {
        matches!(e, CoreEvent::NightMode(false))
    })
    .await;
    let unknown = Value::dict([("type", Value::text("updateVehicleInformation"))]);
    assert_eq!(rig.car.send_event(unknown).await.expect("unknown").0, 200);

    // Timing: a 0xD2 request to timingPort is answered with 0xD3.
    let reply = rig.car.ping_timing().await.expect("timing reply");
    assert_eq!(reply.len(), 32);
    assert_eq!(&reply[..4], &[0x80, 0xD3, 0x00, 0x07]);
    assert_eq!(
        &reply[8..16],
        &0x0102_0304_0506_0708u64.to_be_bytes(),
        "origin = our transmit"
    );
    assert_eq!(&reply[16..24], &reply[24..32]);

    // requestUI from the daemon side works while streaming.
    rig.handle.request_ui().await.expect("request_ui");
    rig.finish().await;
}

async fn speech_round_trip(options: FakeCarOptions) {
    let paired = options.require_pairing;
    let mut rig = Rig::start(options, |_, _| {}).await;
    rig.streaming().await;
    rig.saw("media audio SETUP", |r| {
        matches!(
            r,
            CarReport::AudioSetup {
                stream_type: 100,
                input: false,
                ..
            }
        )
    })
    .await;
    assert!(rig.handle.is_available(SpeechKind::Assistant));
    assert!(rig.handle.is_available(SpeechKind::Telephony));
    let from = rig.car.observed().order.len();

    let mut stream = rig
        .handle
        .open(SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: 24_000,
        })
        .await
        .expect("speech stream opens");
    assert_eq!(stream.format, AudioFormat::new(24_000, 1));
    rig.event("media interrupted", |e| {
        matches!(e, CoreEvent::MediaInterrupted(true))
    })
    .await;

    // Spec 07 §4.4: TEARDOWN media, modesChanged(speech), SETUP speech.
    let seen = rig.car.observed();
    let teardown = position(&seen.order, from, "TEARDOWN /").expect("TEARDOWN media");
    let modes = position(&seen.order, teardown, "POST /command modesChanged").expect("modes");
    assert!(
        position(&seen.order, modes, "SETUP /").is_some(),
        "{:?}",
        &seen.order[from..]
    );
    assert_eq!(
        seen.last_modes.as_ref().and_then(speech_state),
        Some((1, 2)),
        "{:?}",
        &seen.order[from..]
    );
    assert_eq!(
        seen.last_modes.as_ref().and_then(|m| resource_entity(m, 2)),
        Some(1)
    );
    let speech = seen.audio.last().expect("speech stream").clone();
    let descriptor = speech.descriptor.expect("descriptor");
    assert_eq!(descriptor.dict_str("audioType"), Some("speechRecognition"));
    assert_eq!(descriptor.dict_bool("input"), Some(true));
    assert_eq!(descriptor.dict_i64("audioFormat"), Some(1 << 6));
    assert!(descriptor.dict_i64("dataPort").is_some_and(|p| p > 0));
    let id = descriptor.dict_i64("streamConnectionID").expect("id");
    assert_eq!(id > 0, paired, "0 in profile A, random in profile B");

    // A second stream of the same priority is denied while this one is open.
    let denied = rig
        .handle
        .open(SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: 16_000,
        })
        .await;
    assert!(matches!(denied, Err(ServiceError::Denied(_))), "{denied:?}");

    // Speaker: our PCM arrives at the car as big-endian RTP.
    for _ in 0..10 {
        stream
            .speaker
            .send(PcmChunk::new(stream.format, vec![0x1234; 480]))
            .await
            .expect("speaker open");
    }
    let index = seen.audio.len() - 1;
    until("speaker PCM reaches the car", || {
        rig.car.observed().audio[index].samples.contains(&0x1234)
    })
    .await;
    let heard = rig.car.observed().audio[index].clone();
    assert_eq!(heard.bad_packets, 0);
    let expected = 352 * 2 + if paired { 24 } else { 0 };
    assert_eq!(heard.last_payload_len, expected);

    // Microphone: the car's RTP arrives as PCM in the granted format.
    assert_eq!(rig.car.send_mic(&[0x0BCD; 640]).await.expect("mic sent"), 2);
    let chunk = tokio::time::timeout(WAIT, stream.mic.recv())
        .await
        .expect("mic in time")
        .expect("mic open");
    assert_eq!(chunk.format, stream.format);
    assert!(
        chunk.samples.iter().all(|s| *s == 0x0BCD),
        "{:?}",
        &chunk.samples[..4]
    );

    // Direction: speaking is speechMode 1.
    stream
        .control
        .set_direction(SpeechDirection::Speaking)
        .await
        .expect("set_direction");
    until("speechMode 1", || {
        rig.car
            .observed()
            .last_modes
            .as_ref()
            .and_then(speech_state)
            == Some((1, 1))
    })
    .await;

    // Close: TEARDOWN speech, modesChanged(idle), SETUP media.
    let from = rig.car.observed().order.len();
    let closed = stream.control.closed();
    stream.control.close().await.expect("close");
    assert_eq!(*closed.borrow(), Some(SpeechCloseReason::Done));
    rig.event("media resumes", |e| {
        matches!(e, CoreEvent::MediaInterrupted(false))
    })
    .await;
    rig.report("media SETUP again", |r| {
        matches!(
            r,
            CarReport::AudioSetup {
                stream_type: 100,
                input: false,
                ..
            }
        )
    })
    .await;
    let seen = rig.car.observed();
    let teardown = position(&seen.order, from, "TEARDOWN /").expect("TEARDOWN speech");
    let modes = position(&seen.order, teardown, "POST /command modesChanged").expect("modes");
    assert!(position(&seen.order, modes, "SETUP /").is_some());
    until("speech state idle", || {
        rig.car
            .observed()
            .last_modes
            .as_ref()
            .and_then(speech_state)
            == Some((0, -1))
    })
    .await;
    assert!(rig.handle.is_streaming());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn speech_stream_round_trip_unpaired() {
    speech_round_trip(FakeCarOptions::default()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn speech_stream_round_trip_paired() {
    speech_round_trip(FakeCarOptions {
        require_pairing: true,
        ..FakeCarOptions::default()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn car_taking_main_audio_preempts_speech_and_media_returns_later() {
    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    rig.streaming().await;
    rig.saw("media audio SETUP", |r| {
        matches!(r, CarReport::AudioSetup { .. })
    })
    .await;
    let stream = rig
        .handle
        .open(SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: 16_000,
        })
        .await
        .expect("speech stream opens");
    assert_eq!(stream.format, AudioFormat::new(16_000, 1));
    let closed = stream.control.closed();

    // The car borrows MainAudio (reverse chime, its own assistant).
    let borrow = Value::dict([(
        "resources",
        Value::Array(vec![Value::dict([
            ("resourceID", Value::Int(2)),
            ("transferType", Value::Int(3)),
            ("transferPriority", Value::Int(500)),
        ])]),
    )]);
    let setups = rig.car.observed().audio.len();
    assert_eq!(
        rig.car.change_modes(borrow).await.expect("changeModes").0,
        200
    );
    until("speech preempted", || {
        *closed.borrow() == Some(SpeechCloseReason::Preempted)
    })
    .await;
    until("the car has the sound", || rig.handle.car_has_sound()).await;
    // The turn ends on the wire with the car's audio state, not ours.
    until("speech idle, audio still the car's", || {
        let modes = rig.car.observed().last_modes;
        modes.as_ref().and_then(speech_state) == Some((0, -1))
            && modes.as_ref().and_then(|m| resource_entity(m, 2)) == Some(2)
    })
    .await;
    // No audio SETUP while the car holds MainAudio; opening is denied.
    let denied = rig
        .handle
        .open(SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: 16_000,
        })
        .await;
    assert!(matches!(denied, Err(ServiceError::Denied(_))), "{denied:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        rig.car.observed().audio.len(),
        setups,
        "no SETUP during the borrow"
    );

    // The car gives MainAudio back: media is set up again.
    let unborrow = Value::dict([(
        "resources",
        Value::Array(vec![Value::dict([
            ("resourceID", Value::Int(2)),
            ("transferType", Value::Int(4)),
        ])]),
    )]);
    assert_eq!(
        rig.car.change_modes(unborrow).await.expect("changeModes").0,
        200
    );
    until("the sound is back", || !rig.handle.car_has_sound()).await;
    rig.report("media SETUP after the borrow", |r| {
        matches!(
            r,
            CarReport::AudioSetup {
                stream_type: 100,
                input: false,
                ..
            }
        )
    })
    .await;
    assert!(rig.handle.is_streaming());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_audio_setup_does_not_end_the_session() {
    let options = FakeCarOptions {
        refuse_audio: true,
        ..FakeCarOptions::default()
    };
    let mut rig = Rig::start(options, |_, _| {}).await;
    rig.streaming().await;
    assert!(rig.handle.is_available(SpeechKind::Assistant));
    let refused = rig
        .handle
        .open(SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: 16_000,
        })
        .await;
    assert!(
        matches!(refused, Err(ServiceError::Unavailable(_))),
        "{refused:?}"
    );
    // The speech state is taken back, and the session lives on.
    until("speech state idle again", || {
        rig.car
            .observed()
            .last_modes
            .as_ref()
            .and_then(speech_state)
            == Some((0, -1))
    })
    .await;
    let feedback = rig
        .seen
        .iter()
        .filter(|r| **r == CarReport::Feedback)
        .count();
    rig.report("feedback goes on", |r| matches!(r, CarReport::Feedback))
        .await;
    rig.report("feedback goes on", |r| matches!(r, CarReport::Feedback))
        .await;
    assert!(
        rig.seen
            .iter()
            .filter(|r| **r == CarReport::Feedback)
            .count()
            > feedback
    );
    assert!(rig.handle.is_streaming());
    assert!(rig.car.observed().audio.is_empty());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_fails_fast_without_a_session_and_remembers_the_call_state() {
    // A car nobody dials: the hint points at a closed port.
    let dir = scratch_dir();
    let cfg = Arc::new(test_config(&dir, 9));
    let io = SessionIo {
        video: mpsc::channel(1).1,
        video_requests: mpsc::channel(1).0,
        media_audio: mpsc::channel(1).1,
        nav_audio: mpsc::channel(1).1,
        alert_audio: mpsc::channel(1).1,
        input: mpsc::channel(1).0,
        events: EventBus::new(8),
        vehicle: VehicleBus::new(5_000),
    };
    let (_service, handle) = CarPlayService::new(cfg, io);
    let started = Instant::now();
    assert!(matches!(
        handle.request_ui().await,
        Err(ServiceError::Unavailable(_))
    ));
    assert!(matches!(
        handle.set_phone_call_active(true).await,
        Err(ServiceError::Unavailable(_))
    ));
    assert!(matches!(
        handle.set_turn_by_turn_active(true).await,
        Err(ServiceError::Unavailable(_))
    ));
    let open = handle
        .open(SpeechRequest {
            kind: SpeechKind::Telephony,
            preferred_rate: 16_000,
        })
        .await;
    assert!(matches!(open, Err(ServiceError::Unavailable(_))));
    assert!(!handle.is_available(SpeechKind::Assistant));
    assert!(started.elapsed() < Duration::from_secs(1), "no waiting");
    // The wishes are kept for the next session.
    assert!(handle.shared.phone_call());
    assert!(handle.shared.turn_by_turn());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_starts_from_the_remembered_call_state() {
    let dir = scratch_dir();
    let car = FakeCar::start("3939").await.expect("fake car");
    let cfg = Arc::new(test_config(&dir, car.control_port));
    let (video_req_tx, _video_req_rx) = mpsc::channel(16);
    let (_video_tx, video_rx) = mpsc::channel(4);
    let (input_tx, _input_rx) = mpsc::channel(16);
    let (_media_tx, media_rx) = mpsc::channel(4);
    let (_nav_tx, nav_rx) = mpsc::channel(4);
    let (_alert_tx, alert_rx) = mpsc::channel(4);
    let io = SessionIo {
        video: video_rx,
        video_requests: video_req_tx,
        media_audio: media_rx,
        nav_audio: nav_rx,
        alert_audio: alert_rx,
        input: input_tx,
        events: EventBus::new(64),
        vehicle: VehicleBus::new(5_000),
    };
    let (service, handle) = CarPlayService::new(cfg, io);
    // Asked before any session exists.
    let _ = handle.set_phone_call_active(true).await;
    let (shutdown, listener) = ShutdownHandle::new();
    let (link_tx, link_rx) = mpsc::channel(1);
    let runner = tokio::spawn(service.run(link_rx, listener));
    let (_hint_tx, hint_rx) = watch::channel(Some(CarPlayStartHint {
        addresses: vec!["127.0.0.1".to_owned()],
        port: Some(car.control_port),
        device_id: Some(CAR_ID.to_owned()),
        ..CarPlayStartHint::default()
    }));
    let (_ended_tx, ended_rx) = watch::channel(false);
    link_tx
        .send(LinkUp {
            net: NetLink {
                ifname: "test0".to_owned(),
                ifindex: 0,
                mac: [2, 0, 0, 0, 0, 1],
            },
            hint: hint_rx,
            ready: watch::channel(Some(0)).1,
            ended: ended_rx,
            stuck: oneshot::channel().0,
        })
        .await
        .expect("link accepted");
    until("streaming", || handle.is_streaming()).await;
    let phone_call = |modes: &Value| {
        modes
            .dict_array("appStates")?
            .iter()
            .find(|a| a.dict_i64("appStateID") == Some(2))?
            .dict_i64("entity")
    };
    // The phone call (appStateID 2) is ours from the first modesChanged on.
    let modes = car.observed().last_modes.expect("modesChanged");
    assert_eq!(phone_call(&modes), Some(1), "{modes:?}");
    // Ending the call while streaming is sent at once.
    handle
        .set_phone_call_active(false)
        .await
        .expect("call ended");
    until("call state cleared", || {
        car.observed().last_modes.as_ref().and_then(phone_call) == Some(0)
    })
    .await;
    shutdown.trigger();
    let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Opens the assistant's duplex stream.
async fn open_assistant(rig: &Rig) -> carlink_core::services::SpeechStream {
    rig.handle
        .open(SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: 24_000,
        })
        .await
        .expect("speech stream opens")
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_content_length_setup_path_and_keepalive_reach_the_car() {
    let mut rig = Rig::start(
        FakeCarOptions {
            width_px: 1920,
            height_px: 720,
            max_fps: 60,
            ..FakeCarOptions::default()
        },
        |cfg, _| {
            cfg.carplay.always_content_length = true;
            cfg.carplay.setup_path = "/".into();
            cfg.carplay.keepalive_interval_ms = 50;
        },
    )
    .await;
    rig.streaming().await;
    until("UDP keepalives", || rig.car.observed().udp_keepalives >= 3).await;
    let seen = rig.car.observed();
    assert_eq!(seen.order[0], "SETUP /");
    assert!(seen.zero_content_lengths >= 1, "RECORD and /feedback");
    assert_eq!(
        rig.handle.display().map(|d| (d.width_px, d.height_px)),
        Some((1920, 720))
    );
    // The keepalive ends with the session, not with the process.
    rig.shutdown.trigger();
    rig.report("disconnect", |r| matches!(r, CarReport::Disconnected))
        .await;
    rig.finish().await;

    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    rig.streaming().await;
    assert_eq!(rig.car.observed().zero_content_lengths, 0, "the default");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_from_before_the_session_are_not_shown() {
    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    // Queued long before the encoder is asked to start.
    rig.send_idr().await;
    rig.streaming().await;
    rig.video_request("start", |r| matches!(r, VideoRequest::Start { .. }))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.car.observed().video_frames, 0);
    rig.send_idr().await;
    until("the fresh IDR", || rig.car.observed().video_frames == 1).await;
    assert_eq!(rig.car.observed().bad_video_frames, 0);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_screen_or_the_session_lifts_every_finger() {
    use carlink_core::input::TouchPhase;
    let phase = |want: TouchPhase| move |e: &InputEvent| matches!(e, InputEvent::Touch(t) if t.contacts[0].phase == want);
    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    rig.streaming().await;
    rig.car.touch(400, 240, true).await.expect("touch");
    let down = rig.input_event("down", phase(TouchPhase::Down)).await;
    let InputEvent::Touch(down) = down else {
        panic!("not a touch")
    };
    assert_eq!((down.contacts[0].x, down.contacts[0].y), (400, 240));
    // The car takes the screen with the finger still down.
    let take = Value::dict([(
        "resources",
        Value::Array(vec![Value::dict([
            ("resourceID", Value::Int(1)),
            ("transferType", Value::Int(1)),
        ])]),
    )]);
    assert_eq!(rig.car.change_modes(take).await.expect("take").0, 200);
    rig.input_event("cancel", phase(TouchPhase::Cancel)).await;
    // We take it back; the finger that never lifted is not a new touch.
    rig.handle.request_ui().await.expect("request_ui");
    rig.car.touch(10, 10, true).await.expect("touch");
    rig.car.touch(10, 10, false).await.expect("lift");
    rig.car.touch(20, 20, true).await.expect("touch");
    let next = rig.input_event("next touch", |_| true).await;
    assert!(phase(TouchPhase::Down)(&next), "{next:?}");
    // The car vanishes with a finger down and the voice button held.
    rig.car.request_siri(2).await.expect("siri");
    rig.car.drop_connection().await;
    rig.input_event("cancel at the end", phase(TouchPhase::Cancel))
        .await;
    rig.input_event("release at the end", |e| {
        matches!(
            e,
            InputEvent::Voice {
                trigger: VoiceTrigger::Release { .. }
            }
        )
    })
    .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_call_preempts_the_assistant() {
    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    rig.streaming().await;
    let stream = open_assistant(&rig).await;
    let mut closed = stream.control.closed();
    rig.handle.set_phone_call_active(true).await.expect("call");
    tokio::time::timeout(WAIT, closed.wait_for(Option::is_some))
        .await
        .expect("closed in time")
        .expect("sender alive");
    assert_eq!(*closed.borrow(), Some(SpeechCloseReason::Preempted));
    let denied = rig
        .handle
        .open(SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: 0,
        })
        .await;
    assert!(matches!(denied, Err(ServiceError::Denied(_))), "{denied:?}");
    // The call itself gets the stream.
    let call = rig
        .handle
        .open(SpeechRequest {
            kind: SpeechKind::Telephony,
            preferred_rate: 0,
        })
        .await
        .expect("telephony opens");
    drop(call);
    assert!(rig.car.observed().violations.is_empty());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prompts_are_held_back_during_a_voice_turn() {
    // AltAudio, so the prompt has a stream of its own next to the turn.
    let mut rig = Rig::start(FakeCarOptions::default(), |cfg, _| {
        cfg.carplay.audio.alt_audio_enabled = true;
    })
    .await;
    rig.streaming().await;
    let stereo = AudioFormat::new(48_000, 2);
    let say = |value: i16| PcmChunk::new(stereo, vec![value; 960]);
    let heard = |rig: &Rig, value: i16| {
        rig.car
            .observed()
            .audio
            .iter()
            .any(|a| a.stream_type == 101 && a.samples.contains(&value))
    };
    rig.nav.send(say(0x0101)).await.expect("nav");
    until("AltAudio is set up", || {
        rig.car
            .observed()
            .audio
            .iter()
            .any(|a| a.stream_type == 101 && a.packets > 2)
    })
    .await;
    let stream = open_assistant(&rig).await;
    for _ in 0..5 {
        rig.nav.send(say(0x0202)).await.expect("nav");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stream.control.close().await.expect("close");
    // The rest of that prompt stays silent too; the next prompt is heard.
    rig.nav.send(say(0x0303)).await.expect("nav");
    tokio::time::sleep(Duration::from_millis(500)).await;
    for _ in 0..5 {
        rig.nav.send(say(0x0404)).await.expect("nav");
    }
    until("the next prompt", || heard(&rig, 0x0404)).await;
    assert!(!heard(&rig, 0x0202) && !heard(&rig, 0x0303));
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_pairing_the_car_rejects_falls_back_to_the_other_profiles() {
    // The PIN does not fit, so pairing again fails as well.
    let mut rig = Rig::start(
        FakeCarOptions {
            pin: "1111".into(),
            ..FakeCarOptions::default()
        },
        |cfg, _| {
            let car_key = ed25519_public(&ed25519_from_seed(&CAR_SEED));
            let mut store = PairingStore::load(&cfg.carplay.pairing_store_path);
            store.put(
                CAR_ID,
                PairedCar {
                    accessory_id: CAR_ID.to_owned(),
                    public_key: hex(&car_key),
                },
            );
        },
    )
    .await;
    rig.streaming().await;
    assert!(rig.seen.contains(&CarReport::Setup { unpaired: true }));
    assert_eq!(rig.car.observed().control_connections, 2, "same dial");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_sent_at_once_each_get_their_own_reply() {
    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    rig.streaming().await;
    let (a, b, c) = tokio::join!(
        rig.car.set_night_mode(true),
        rig.car.force_key_frame(),
        rig.car.request_siri(1)
    );
    assert_eq!((a.ok(), b.ok(), c.ok()), (Some(200), Some(200), Some(200)));
    rig.finish().await;
}

#[test]
fn bounded_lists_keep_the_first_and_the_newest() {
    let mut list = Vec::new();
    for i in 0..100 {
        push_bounded(&mut list, i, (10, 3));
    }
    assert_eq!(list, [0, 1, 2, 93, 94, 95, 96, 97, 98, 99]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_starts_during_the_bootstrap_is_announced() {
    let options = FakeCarOptions {
        screen_setup_delay: Duration::from_millis(1_500),
        ..FakeCarOptions::default()
    };
    let mut rig = Rig::start(options, |_, _| {}).await;
    // The first modesChanged is out and the car still thinks about the screen.
    rig.report(
        "first modesChanged",
        |r| matches!(r, CarReport::Command(kind) if kind == "modesChanged"),
    )
    .await;
    assert!(!rig.handle.is_streaming());
    assert!(rig.handle.set_phone_call_active(true).await.is_err());
    assert!(rig.handle.set_turn_by_turn_active(true).await.is_err());
    until("the call and the guidance at the car", || {
        let modes = rig.car.observed().last_modes;
        let ours = |id: i64| {
            modes
                .as_ref()
                .and_then(|m| m.dict_array("appStates"))
                .unwrap_or(&[])
                .iter()
                .any(|a| a.dict_i64("appStateID") == Some(id) && a.dict_i64("entity") == Some(1))
        };
        ours(2) && ours(3)
    })
    .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_handle_works_as_soon_as_streaming_is_announced() {
    let mut rig = Rig::start(FakeCarOptions::default(), |_, _| {}).await;
    rig.event(
        "streaming",
        |e| matches!(e, CoreEvent::Link(s) if s.phase == LinkPhase::Streaming),
    )
    .await;
    assert!(rig.handle.is_streaming());
    rig.handle.request_ui().await.expect("a live session");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_screen_sync_falls_back_to_the_plain_modes() {
    let options = FakeCarOptions {
        screen_take_in_info: true,
        refuse_screen_sync: true,
        ..FakeCarOptions::default()
    };
    let mut rig = Rig::start(options, |_, _| {}).await;
    rig.streaming().await;
    let seen = rig.car.observed();
    assert_eq!(seen.control_connections, 1, "the same connection goes on");
    assert_eq!(
        seen.last_modes.as_ref().and_then(|m| resource_entity(m, 1)),
        Some(1),
        "the screen is the phone's"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_audio_setup_that_holds_up_feedback_does_not_end_the_session() {
    let options = FakeCarOptions {
        audio_setup_delay: Duration::from_secs(5),
        ..FakeCarOptions::default()
    };
    let mut rig = Rig::start(options, |_, _| {}).await;
    rig.streaming().await;
    rig.saw("the slow SETUP is answered", |r| {
        matches!(r, CarReport::AudioSetup { .. })
    })
    .await;
    rig.report("feedback goes on", |r| matches!(r, CarReport::Feedback))
        .await;
    assert!(rig.handle.is_streaming());
    assert_eq!(rig.car.observed().control_connections, 1);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_never_shows_a_picture_is_given_up() {
    let dir = scratch_dir();
    let cfg = Arc::new(test_config(&dir, 1));
    let io = SessionIo {
        video: mpsc::channel(1).1,
        video_requests: mpsc::channel(1).0,
        media_audio: mpsc::channel(1).1,
        nav_audio: mpsc::channel(1).1,
        alert_audio: mpsc::channel(1).1,
        input: mpsc::channel(1).0,
        events: EventBus::new(64),
        vehicle: VehicleBus::new(5_000),
    };
    let (mut service, _handle) = CarPlayService::new(cfg, io);
    service.stuck_after_ms = 300;
    let (shutdown, listener) = ShutdownHandle::new();
    let (links, links_rx) = mpsc::channel(1);
    let runner = tokio::spawn(service.run(links_rx, listener));
    let (ready_tx, ready) = watch::channel(None);
    let (_hint_tx, hint) = watch::channel(None);
    let (_ended_tx, ended) = watch::channel(false);
    let (stuck, mut told) = oneshot::channel();
    let net = NetLink {
        ifname: "test0".to_owned(),
        ifindex: 0,
        mac: [2, 0, 0, 0, 0, 1],
    };
    let up = LinkUp {
        net,
        hint,
        ready,
        ended,
        stuck,
    };
    links.send(up).await.expect("link accepted");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(told.try_recv().is_err(), "iAP2 is not ready yet");
    ready_tx.send_replace(Some(carlink_core::time::mono_ms()));
    let told = tokio::time::timeout(WAIT, told)
        .await
        .expect("in time")
        .expect("told");
    assert!(!told.streamed);
    assert!(
        told.reason.contains("car address unknown"),
        "{}",
        told.reason
    );
    shutdown.trigger();
    let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The wide car: our screen starts in the small area.
fn wide_car(area_requests: AreaRequests) -> FakeCarOptions {
    FakeCarOptions {
        width_px: 1920,
        height_px: 886,
        view_areas: vec![(586, 2, 1334, 882), (0, 2, 1920, 882)],
        area_requests,
        ..FakeCarOptions::default()
    }
}

/// The header of the newest VideoConfig, when a frame followed it.
fn last_config(car: &FakeCarHandle) -> Option<Vec<u8>> {
    let mut seen = car.observed().screen;
    seen.retain(|message| message.header[4] != crate::screen::opcode::KEEP_ALIVE);
    match seen.as_slice() {
        [.., config, frame] if config.header[4] == 1 && frame.header[4] == 0 => {
            Some(config.header.clone())
        }
        _ => None,
    }
}

fn floats(header: &[u8], from: usize) -> Vec<f32> {
    header[from..from + 16]
        .chunks(4)
        .map(|b| f32::from_le_bytes(b.try_into().expect("four bytes")))
        .collect()
}

/// No keepalive but the first, which comes at any moment near the start.
fn no_keepalive(cfg: &mut Config, _: &Path) {
    cfg.carplay.video.idle_frame_interval_ms = 600_000;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_car_learns_where_our_screen_is_after_every_update() {
    let mut rig = Rig::start(wide_car(AreaRequests::NotOffered), no_keepalive).await;
    rig.streaming().await;
    rig.video_request("start", |r| matches!(r, VideoRequest::Start { .. }))
        .await;
    rig.send_idr().await;
    until("the first picture", || last_config(&rig.car).is_some()).await;
    let header = last_config(&rig.car).expect("config");
    assert_eq!(floats(&header, 32), [586.0, 2.0, 1334.0, 882.0]);

    assert_eq!(rig.car.update_view_area(1).await.expect("update"), 200);
    rig.video_request(
        "a new size",
        |r| matches!(r, VideoRequest::Start { display } if display.width_px == 1920),
    )
    .await;
    rig.send_idr().await;
    until("the wide picture", || {
        last_config(&rig.car).is_some_and(|h| floats(&h, 32) == [0.0, 2.0, 1920.0, 882.0])
    })
    .await;

    // The same area again: a config and a keyframe, but no new start.
    let before = rig.car.observed().screen.len();
    assert_eq!(rig.car.update_view_area(1).await.expect("update"), 200);
    let request = tokio::time::timeout(WAIT, rig.video_requests.recv()).await;
    assert_eq!(
        request.expect("in time"),
        Some(VideoRequest::ForceKeyframe),
        "the encoder goes on"
    );
    rig.video
        .send(EncodedVideo::Frame {
            data: Bytes::from_static(IDR),
            keyframe: true,
            pts_us: 0,
        })
        .await
        .expect("frame queued");
    until("two messages", || {
        rig.car.observed().screen.len() == before + 2
    })
    .await;
    let header = last_config(&rig.car).expect("a config before the keyframe");
    assert_eq!(floats(&header, 32), [0.0, 2.0, 1920.0, 882.0]);
    rig.finish().await;
}

const REQUEST: &str = "POST /command requestViewArea";

#[tokio::test(flavor = "multi_thread")]
async fn a_tap_asks_the_car_once_and_the_size_follows_its_update() {
    let mut rig = Rig::start(wide_car(AreaRequests::Follows), no_keepalive).await;
    rig.streaming().await;
    let small = rig.handle.display().expect("display");
    assert_eq!((small.width_px, small.other_area), (1334, Some(1)));
    assert_eq!(small.largest, Some((1920, 882)));

    rig.handle
        .request_view_area()
        .await
        .expect("the car follows");
    let wide = rig.handle.display().expect("display");
    assert_eq!((wide.width_px, wide.other_area), (1920, Some(0)));
    assert_eq!(wide.largest, small.largest);
    let seen = rig.car.observed();
    assert_eq!(count(&seen.order, REQUEST), 1);
    let params = seen.last_view_request.expect("params");
    assert_eq!(params.dict_str("uuid"), Some(DISPLAY_UUID));
    assert_eq!(params.dict_i64("viewAreaIndex"), Some(1));

    // And back.
    rig.handle
        .request_view_area()
        .await
        .expect("the car follows");
    assert_eq!(rig.handle.display(), Some(small));
    assert_eq!(count(&rig.car.observed().order, REQUEST), 2);
    assert_eq!(rig.car.observed().violations, Vec::<String>::new());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_view_area_request_changes_nothing() {
    let mut rig = Rig::start(wide_car(AreaRequests::Refuses), no_keepalive).await;
    rig.streaming().await;
    rig.video_request("start", |r| matches!(r, VideoRequest::Start { .. }))
        .await;
    let before = rig.handle.display();
    let error = rig.handle.request_view_area().await.expect_err("refused");
    assert_eq!(error.kind(), "denied", "{error}");
    assert_eq!(rig.handle.display(), before);
    assert!(rig.video_requests.try_recv().is_err());
    assert!(rig.handle.is_streaming());
    // The next tap may try again.
    let _ = rig.handle.request_view_area().await;
    assert_eq!(count(&rig.car.observed().order, REQUEST), 2);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_car_gets_one_view_area_request_for_two_taps() {
    let mut rig = Rig::start(wide_car(AreaRequests::Ignores), no_keepalive).await;
    rig.streaming().await;
    rig.video_request("start", |r| matches!(r, VideoRequest::Start { .. }))
        .await;
    let before = rig.handle.display();
    let started = Instant::now();
    let (first, second) = tokio::join!(rig.handle.request_view_area(), async {
        until("the request", || {
            count(&rig.car.observed().order, REQUEST) == 1
        })
        .await;
        rig.handle.request_view_area().await
    });
    assert_eq!(first.expect_err("no update").kind(), "timeout");
    second.expect("the second tap does nothing");
    assert!(started.elapsed() >= crate::VIEW_AREA_LIMIT);
    assert_eq!(count(&rig.car.observed().order, REQUEST), 1);
    assert_eq!(rig.handle.display(), before);
    assert!(rig.video_requests.try_recv().is_err());
    // An update that comes late still counts.
    assert_eq!(rig.car.update_view_area(1).await.expect("update"), 200);
    rig.video_request(
        "a new size",
        |r| matches!(r, VideoRequest::Start { display } if display.width_px == 1920),
    )
    .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_view_areas_the_car_sees_the_plain_header_and_no_request() {
    let mut rig = Rig::start(wide_car(AreaRequests::Follows), |cfg, dir| {
        cfg.carplay.view_areas = false;
        no_keepalive(cfg, dir);
    })
    .await;
    rig.streaming().await;
    assert_eq!(rig.car.observed().phone_features, Vec::<String>::new());
    let display = rig.handle.display().expect("display");
    assert_eq!((display.width_px, display.height_px), (1920, 886));
    assert_eq!((display.largest, display.other_area), (None, None));
    rig.send_idr().await;
    until("the first picture", || last_config(&rig.car).is_some()).await;
    let header = last_config(&rig.car).expect("config");
    let mut plain = vec![0u8; HEADER_LEN];
    plain[0] = u8::try_from(avcc_record(SPS, PPS).expect("record").len()).expect("short");
    plain[4] = 1;
    plain[6] = 4;
    plain[16..20].copy_from_slice(&1920f32.to_le_bytes());
    plain[20..24].copy_from_slice(&886f32.to_le_bytes());
    assert_eq!(header, plain);
    assert!(rig.handle.request_view_area().await.is_err());
    assert_eq!(count(&rig.car.observed().order, REQUEST), 0);
    rig.finish().await;
}
