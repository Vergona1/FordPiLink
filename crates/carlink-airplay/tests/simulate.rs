//! `carlinkd --simulate` in small (ARCHITECTURE 5.10): a whole CarPlay session
//! against [`FakeCar`] from outside the crate, through the public API only, in
//! both security profiles.

#![allow(clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use carlink_airplay::bplist::Value;
use carlink_airplay::testing::{FakeCar, FakeCarOptions};
use carlink_airplay::{CarPlayService, LinkUp, SessionIo};
use carlink_core::config::Config;
use carlink_core::event::{CoreEvent, EventBus, LinkPhase};
use carlink_core::input::{InputEvent, TouchPhase, VoiceTrigger};
use carlink_core::media::{AudioFormat, EncodedVideo, PcmChunk, VideoRequest};
use carlink_core::services::{SpeechAudio, SpeechCloseReason, SpeechKind, SpeechRequest};
use carlink_core::shutdown::ShutdownHandle;
use carlink_core::transport::{CarPlayStartHint, NetLink};
use carlink_core::vehicle::VehicleBus;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

const WAIT: Duration = Duration::from_secs(40);

/// Removes the scratch directory whatever happens.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn next<T>(what: &str, rx: &mut mpsc::Receiver<T>, pred: impl Fn(&T) -> bool) -> T {
    tokio::time::timeout(WAIT, async {
        loop {
            match rx.recv().await {
                Some(item) if pred(&item) => return item,
                Some(_) => {}
                None => panic!("channel closed before: {what}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for: {what}"))
}

async fn event(
    what: &str,
    rx: &mut broadcast::Receiver<CoreEvent>,
    pred: impl Fn(&CoreEvent) -> bool,
) {
    tokio::time::timeout(WAIT, async {
        loop {
            match rx.recv().await {
                Ok(event) if pred(&event) => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => panic!("bus closed before: {what}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for: {what}"));
}

/// `changeModes` for one resource: 1 is the screen, 2 the main audio; transfer
/// type 1 takes it, 2 gives it back.
fn transfer(resource: i64, transfer_type: i64) -> Value {
    Value::dict([(
        "resources",
        Value::Array(vec![Value::dict([
            ("resourceID", Value::Int(resource)),
            ("transferType", Value::Int(transfer_type)),
        ])]),
    )])
}

async fn full_session(options: FakeCarOptions) {
    let whole = (options.width_px, options.height_px);
    let areas = options.view_areas.clone();
    let (left, _, width, height) = areas.first().copied().unwrap_or((0, 0, whole.0, whole.1));
    let car = FakeCar::start_with(options).await.expect("fake car");

    let dir = std::env::temp_dir().join(format!("carlink-simulate-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    let scratch = Scratch(dir);
    let mut cfg = Config::from_toml_str("").expect("defaults");
    cfg.general.log_dir = scratch.0.join("log");
    cfg.carplay.identity.identity_path = scratch.0.join("identity.json");
    cfg.carplay.pairing_store_path = scratch.0.join("pairings.json");

    let (video, video_rx) = mpsc::channel(cfg.carplay.video.queue_frames.max(2));
    let (video_requests_tx, mut video_requests) = mpsc::channel(8);
    let (media, media_rx) = mpsc::channel(64);
    let (_nav, nav_rx) = mpsc::channel(8);
    let (_alert, alert_rx) = mpsc::channel(8);
    let (input_tx, mut input) = mpsc::channel(64);
    let bus = EventBus::new(256);
    let mut events = bus.subscribe();
    let io = SessionIo {
        video: video_rx,
        video_requests: video_requests_tx,
        media_audio: media_rx,
        nav_audio: nav_rx,
        alert_audio: alert_rx,
        input: input_tx,
        events: bus.clone(),
        vehicle: VehicleBus::new(5_000),
    };
    let (service, handle) = CarPlayService::new(Arc::new(cfg), io);
    let (shutdown, listener) = ShutdownHandle::new();
    let (links, links_rx) = mpsc::channel(1);
    let runner = tokio::spawn(service.run(links_rx, listener));

    // The link comes up first; the hint follows when the fake iAP2 is ready.
    let started = Instant::now();
    let (hint_tx, hint) = watch::channel(None);
    let (ended_tx, ended) = watch::channel(false);
    links
        .send(LinkUp {
            net: NetLink {
                ifname: "sim0".to_owned(),
                ifindex: 0,
                mac: [0x02, 0, 0, 0, 0, 0x01],
            },
            hint,
            ready: watch::channel(Some(0)).1,
            ended,
            stuck: oneshot::channel().0,
        })
        .await
        .expect("the service takes the link");
    event(
        "network up",
        &mut events,
        |e| matches!(e, CoreEvent::Link(s) if s.phase == LinkPhase::NetworkUp),
    )
    .await;
    hint_tx.send_replace(Some(CarPlayStartHint {
        addresses: vec!["127.0.0.1".to_owned()],
        port: Some(car.control_port),
        ..CarPlayStartHint::default()
    }));
    event(
        "streaming",
        &mut events,
        |e| matches!(e, CoreEvent::Link(s) if s.phase == LinkPhase::Streaming),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "nothing waited for the network of a simulated link: {:?}",
        started.elapsed()
    );
    until("the handle streams", || handle.is_streaming()).await;

    // Picture.
    let start = next("encoder start", &mut video_requests, |r| {
        matches!(r, VideoRequest::Start { .. })
    })
    .await;
    let VideoRequest::Start { display } = start else {
        unreachable!("filtered above")
    };
    assert_eq!((display.width_px, display.height_px), (width, height));
    assert_eq!(display.stream_size(), whole);
    let send_idr = async || {
        let config = EncodedVideo::Config {
            sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f, 0xe9]),
            pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        };
        let frame = EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]),
            keyframe: true,
            pts_us: 0,
        };
        video.send(config).await.expect("video config");
        video.send(frame).await.expect("video frame");
    };
    send_idr().await;
    until("a decrypted frame", || car.observed().video_frames == 1).await;
    assert_eq!(car.observed().bad_video_frames, 0);

    // Touch, in display pixels both ways; we count from the corner of our part.
    assert!(handle.uses() == 0 && !handle.audio_is_cars());
    assert_eq!(car.touch(left + 123, 77, true).await.expect("touch"), 200);
    until("the driver was seen", || handle.uses() == 1).await;
    let touch = next("touch down", &mut input, |e| {
        matches!(e, InputEvent::Touch(_))
    })
    .await;
    let InputEvent::Touch(touch) = touch else {
        unreachable!("filtered above")
    };
    let finger = touch.contacts[0];
    assert_eq!(
        (finger.x, finger.y, finger.phase),
        (123, 77, TouchPhase::Down)
    );
    assert_eq!(car.touch(left + 123, 77, false).await.expect("lift"), 200);

    // The car gives us another part of its screen, at once and without a new session.
    if let Some(&(x, _, width, height)) = areas.get(1) {
        assert_eq!(car.update_view_area(1).await.expect("another area"), 200);
        let start = next("a picture of the new size", &mut video_requests, |r| {
            matches!(r, VideoRequest::Start { .. })
        })
        .await;
        let VideoRequest::Start { display } = start else {
            unreachable!("filtered above")
        };
        assert_eq!((display.width_px, display.height_px), (width, height));
        assert_eq!(display.stream_size(), whole);
        assert_eq!(car.touch(x + 700, 77, true).await.expect("touch"), 200);
        let touch = next("touch in the new part", &mut input, |e| {
            matches!(e, InputEvent::Touch(t)
                if t.contacts.iter().any(|c| c.phase == TouchPhase::Down))
        })
        .await;
        let InputEvent::Touch(touch) = touch else {
            unreachable!("filtered above")
        };
        assert_eq!((touch.contacts[0].x, touch.contacts[0].y), (700, 77));
        assert_eq!(car.touch(x + 700, 77, false).await.expect("lift"), 200);
    }

    // Media audio.
    let stereo = AudioFormat::new(48_000, 2);
    let main_audio = || {
        car.observed()
            .audio
            .iter()
            .filter(|a| a.stream_type == 100)
            .count()
    };
    until("the media stream", || main_audio() == 1).await;
    until("media at the car", || {
        let _ = media.try_send(PcmChunk::new(stereo, vec![0x0102; 960]));
        car.observed().audio[0].samples.contains(&0x0102)
    })
    .await;

    // A voice turn: button, microphone, answer.
    assert_eq!(car.request_siri(2).await.expect("button down"), 200);
    next("activate", &mut input, |e| {
        matches!(
            e,
            InputEvent::Voice {
                trigger: VoiceTrigger::Activate
            }
        )
    })
    .await;
    assert_eq!(car.request_siri(3).await.expect("button up"), 200);
    for (kind, tone) in [
        (SpeechKind::Assistant, 0x1111),
        (SpeechKind::Telephony, 0x2222),
    ] {
        assert!(handle.is_available(kind), "{kind:?}");
        let mut speech = handle
            .open(SpeechRequest {
                kind,
                preferred_rate: 24_000,
            })
            .await
            .expect("duplex stream");
        let packets = car.send_mic(&vec![tone; 3_200]).await.expect("microphone");
        assert!(packets > 0);
        next("microphone audio", &mut speech.mic, |c| {
            c.samples.contains(&tone)
        })
        .await;
        let answer = PcmChunk::new(speech.format, vec![-tone; 4_800]);
        speech.speaker.send(answer).await.expect("speaker");
        until("the answer at the car", || {
            let seen = car.observed();
            seen.audio
                .last()
                .is_some_and(|a| a.samples.contains(&-tone))
        })
        .await;
        speech.control.close().await.expect("close");
        assert_eq!(
            *speech.control.closed().borrow(),
            Some(SpeechCloseReason::Done)
        );
    }
    // Media comes back by itself after the turn and the call.
    until("media again", || {
        car.observed().audio.last().is_some_and(|a| {
            a.packets > 0
                && a.descriptor.as_ref().and_then(|d| d.dict_str("audioType")) == Some("media")
        })
    })
    .await;

    // The car takes the sound for its radio and gives it back.
    let reply = car.change_modes(transfer(2, 1)).await.expect("take");
    assert_eq!(reply.0, 200);
    until("the car's own sound", || handle.audio_is_cars()).await;
    let reply = car.change_modes(transfer(2, 2)).await.expect("give");
    assert_eq!(reply.0, 200);
    until("our sound", || !handle.audio_is_cars()).await;

    // The car takes the screen and gives it back.
    let reply = car.change_modes(transfer(1, 1)).await.expect("take");
    assert_eq!(reply.0, 200);
    next("pause", &mut video_requests, |r| {
        matches!(r, VideoRequest::Pause)
    })
    .await;
    handle.request_ui().await.expect("take it back");
    next("resume", &mut video_requests, |r| {
        matches!(r, VideoRequest::Resume)
    })
    .await;
    send_idr().await;
    until("frames again", || car.observed().video_frames == 2).await;

    // The host session ends: goodbye on the wire and nothing left behind.
    ended_tx.send_replace(true);
    event(
        "idle",
        &mut events,
        |e| matches!(e, CoreEvent::Link(s) if s.phase == LinkPhase::Idle),
    )
    .await;
    assert!(!handle.is_streaming());
    let seen = car.observed();
    assert_eq!(seen.violations, Vec::<String>::new());
    assert_eq!(seen.bad_video_frames, 0);
    assert_eq!(seen.audio.iter().map(|a| a.bad_packets).sum::<u64>(), 0);
    assert!(seen.order.iter().any(|o| o == "TEARDOWN /"));

    // A second link to the same car works too (USB reattach).
    let (_hint2, hint) = watch::channel(hint_tx.borrow().clone());
    let (ended2, ended) = watch::channel(false);
    links
        .send(LinkUp {
            net: NetLink {
                ifname: "sim0".to_owned(),
                ifindex: 0,
                mac: [0x02, 0, 0, 0, 0, 0x01],
            },
            hint,
            ready: watch::channel(Some(0)).1,
            ended,
            stuck: oneshot::channel().0,
        })
        .await
        .expect("second link");
    until("streaming again", || handle.is_streaming()).await;
    shutdown.trigger();
    tokio::time::timeout(WAIT, runner)
        .await
        .expect("the service stops on shutdown")
        .expect("no panic")
        .expect("no error");
    drop(ended2);
}

#[tokio::test(flavor = "multi_thread")]
async fn full_session_unpaired() {
    full_session(FakeCarOptions::default()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn full_session_on_a_part_of_the_screen_that_grows() {
    full_session(FakeCarOptions {
        view_areas: vec![(240, 0, 560, 480), (0, 0, 800, 480)],
        ..FakeCarOptions::default()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn full_session_paired() {
    full_session(FakeCarOptions {
        require_pairing: true,
        ..FakeCarOptions::default()
    })
    .await;
}
