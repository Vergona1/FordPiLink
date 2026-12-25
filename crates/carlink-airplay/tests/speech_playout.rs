//! Speech and music on their way to the car: what goes in at one end is what
//! the [`FakeCar`] hears at the other, whole and in order.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_airplay::bplist::Value;
use carlink_airplay::testing::{FakeCar, FakeCarHandle, FakeCarOptions};
use carlink_airplay::{CarPlayHandle, CarPlayService, LinkUp, SessionIo};
use carlink_core::config::Config;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::media::{AudioFormat, PcmChunk};
use carlink_core::services::{SpeechAudio, SpeechKind, SpeechRequest, SpeechStream};
use carlink_core::shutdown::ShutdownHandle;
use carlink_core::transport::{CarPlayStartHint, NetLink};
use carlink_core::vehicle::VehicleBus;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

const WAIT: Duration = Duration::from_secs(40);
/// Samples of a mono packet.
const PACKET: usize = 352;

async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A session with a fake car that plays media. Dropping it ends everything.
struct Session {
    car: FakeCarHandle,
    handle: CarPlayHandle,
    media: mpsc::Sender<PcmChunk>,
    alert: mpsc::Sender<PcmChunk>,
    events: broadcast::Receiver<CoreEvent>,
    dir: PathBuf,
    shutdown: ShutdownHandle,
    /// Held open while the session lasts.
    _keep: Box<dyn std::any::Any + Send>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown.trigger();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Session {
    async fn start() -> Self {
        Self::start_on(None).await
    }

    async fn start_on(audio: Option<tokio::runtime::Handle>) -> Self {
        let car = FakeCar::start_with(FakeCarOptions::default())
            .await
            .expect("fake car");
        let dir = std::env::temp_dir().join(format!("carlink-playout-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("scratch directory");
        let mut cfg = Config::from_toml_str("").expect("defaults");
        cfg.general.log_dir = dir.join("log");
        cfg.carplay.identity.identity_path = dir.join("identity.json");
        cfg.carplay.pairing_store_path = dir.join("pairings.json");
        // No microphone in these tests.
        cfg.carplay.voice.first_mic_timeout_ms = 0;

        let (video, video_rx) = mpsc::channel(8);
        let (requests_tx, requests) = mpsc::channel(64);
        let (media, media_rx) = mpsc::channel(64);
        let (nav, nav_rx) = mpsc::channel(8);
        let (alert, alert_rx) = mpsc::channel(8);
        let (input_tx, input) = mpsc::channel(64);
        let bus = EventBus::new(256);
        let events = bus.subscribe();
        let io = SessionIo {
            video: video_rx,
            video_requests: requests_tx,
            media_audio: media_rx,
            nav_audio: nav_rx,
            alert_audio: alert_rx,
            input: input_tx,
            events: bus,
            vehicle: VehicleBus::new(5_000),
        };
        let (mut service, handle) = CarPlayService::new(Arc::new(cfg), io);
        if let Some(audio) = audio {
            service = service.audio_on(audio);
        }
        let (shutdown, listener) = ShutdownHandle::new();
        let (links, links_rx) = mpsc::channel(1);
        tokio::spawn(service.run(links_rx, listener));
        let (hint_tx, hint) = watch::channel(Some(CarPlayStartHint {
            addresses: vec!["127.0.0.1".to_owned()],
            port: Some(car.control_port),
            ..CarPlayStartHint::default()
        }));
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
        until("media packets", || {
            car.observed().audio.last().is_some_and(|a| a.packets > 0)
        })
        .await;
        Self {
            car,
            handle,
            media,
            alert,
            events,
            dir,
            shutdown,
            _keep: Box::new((video, requests, nav, input, links, hint_tx, ended_tx)),
        }
    }

    /// The car takes MainAudio for its radio, or gives it back.
    async fn radio(&mut self, on: bool) {
        let transfer = Value::dict([
            ("resourceID", Value::Int(2)),
            ("transferType", Value::Int(if on { 1 } else { 2 })),
        ]);
        let modes = Value::dict([("resources", Value::Array(vec![transfer]))]);
        let reply = self.car.change_modes(modes).await.expect("changeModes");
        assert_eq!(reply.0, 200);
        let handle = self.handle.clone();
        until("the change", || handle.audio_is_cars() == on).await;
    }

    /// Plays blocks of 10 ms of the apps in real time.
    async fn play(&self, value: i16, blocks: usize) {
        for _ in 0..blocks {
            let block = PcmChunk::new(AudioFormat::MEDIA, vec![value; 960]);
            self.media.send(block).await.expect("media open");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The samples the car heard on its second stream.
    fn heard_beside(&self, value: i16) -> usize {
        let audio = self.car.observed().audio;
        let beside = audio.iter().filter(|a| a.stream_type == 101);
        beside
            .map(|a| a.samples.iter().filter(|s| **s == value).count())
            .sum()
    }

    async fn speech(&self) -> SpeechStream {
        self.handle
            .open(SpeechRequest {
                kind: SpeechKind::Assistant,
                preferred_rate: 24_000,
            })
            .await
            .expect("speech stream opens")
    }

    /// Listens to the newest audio stream from now on.
    fn listen(&self) -> Ear<'_> {
        let audio = self.car.observed().audio;
        let index = audio.len() - 1;
        Ear {
            car: &self.car,
            index,
            packets: audio[index].packets,
            heard: Vec::new(),
        }
    }
}

/// Collects what one stream plays; the car itself keeps only a few seconds.
struct Ear<'a> {
    car: &'a FakeCarHandle,
    index: usize,
    packets: u64,
    heard: Vec<i16>,
}

impl Ear<'_> {
    /// Adds the packets that came since the last call.
    fn update(&mut self) {
        let audio = &self.car.observed().audio[self.index];
        assert_eq!(audio.bad_packets, 0);
        let packets = usize::try_from(audio.packets - self.packets).unwrap();
        let new = packets * audio.last_payload_len / 2;
        assert!(new <= audio.samples.len(), "looked too late");
        self.heard
            .extend_from_slice(&audio.samples[audio.samples.len() - new..]);
        self.packets = audio.packets;
    }

    fn sound(&mut self) -> usize {
        self.update();
        self.heard.iter().filter(|s| **s != 0).count()
    }

    /// How often this sample was played.
    fn count(&mut self, value: i16) -> usize {
        self.update();
        self.heard.iter().filter(|s| **s == value).count()
    }

    /// Everything between the first sound and the last one.
    fn played(&self) -> &[i16] {
        let first = self.heard.iter().position(|s| *s != 0).expect("sound");
        let last = self.heard.iter().rposition(|s| *s != 0).expect("sound");
        &self.heard[first..=last]
    }
}

/// Speaks a reply of numbered samples in chunks of 100 ms, faster than it can
/// be played, and expects to hear all of it without a hole.
async fn whole_reply(seconds: usize) {
    let session = Session::start().await;
    let stream = session.speech().await;
    assert_eq!(stream.format, AudioFormat::new(24_000, 1));
    let mut ear = session.listen();
    // Never zero, so that silence stands out.
    let sent: Vec<i16> = (0..seconds * 24_000)
        .map(|i| i16::try_from(i % 30_011 + 1).unwrap())
        .collect();
    let started = Instant::now();
    let speaker = stream.speaker.clone();
    let chunks: Vec<PcmChunk> = sent
        .chunks(2_400)
        .map(|c| PcmChunk::new(stream.format, c.to_vec()))
        .collect();
    let speaking = tokio::spawn(async move {
        for chunk in chunks {
            speaker.send(chunk).await.expect("speaker open");
        }
    });
    let mut most_queued = 0;
    until("the end of the reply", || {
        most_queued = most_queued.max(stream.control.queued_ms());
        ear.update();
        speaking.is_finished()
            && stream.control.queued_ms() == 0
            && ear.heard.ends_with(&[0; PACKET])
    })
    .await;
    let took = started.elapsed();
    speaking.await.expect("all chunks were taken");

    let played = ear.played();
    assert_eq!(played.len(), sent.len(), "samples lost or holes added");
    assert!(played == sent, "the samples are not in order");
    assert!(most_queued <= 600, "{most_queued} ms queued");
    let length = Duration::from_secs(seconds as u64);
    assert!(
        took > length - Duration::from_millis(300) && took < length + Duration::from_secs(2),
        "{took:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_of_5_s_is_heard_whole() {
    whole_reply(5).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_of_8_s_is_heard_whole() {
    whole_reply(8).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flush_silences_a_full_buffer_at_once() {
    let session = Session::start().await;
    let stream = session.speech().await;
    let mut ear = session.listen();
    // The buffer and the queue in front of it are both full.
    let chunk = PcmChunk::new(stream.format, vec![7_777; 2_400]);
    until("a full buffer", || {
        while stream.speaker.try_send(chunk.clone()).is_ok() {}
        stream.control.queued_ms() >= 500 && stream.speaker.capacity() == 0
    })
    .await;
    stream.control.flush_playout().await.expect("flush");
    until("the flush", || stream.control.queued_ms() == 0).await;
    let before = ear.sound();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after = ear.sound();
    // Packets already on their way may still arrive.
    assert!(
        after - before <= 3 * PACKET,
        "{} samples after the flush",
        after - before
    );

    // What is said next is heard, although it is shorter than the lead.
    let next = PcmChunk::new(stream.format, vec![1_111; 480]);
    stream.speaker.send(next).await.expect("speaker open");
    until("the next words", || {
        ear.update();
        ear.heard.iter().filter(|s| **s == 1_111).count() == 480
    })
    .await;
}

// One thread: the audio task cannot run between the flush and the next words.
#[tokio::test]
async fn words_right_after_a_flush_are_heard() {
    let session = Session::start().await;
    let stream = session.speech().await;
    let mut ear = session.listen();
    let chunk = |value| PcmChunk::new(stream.format, vec![value; 2_400]);
    stream.speaker.try_send(chunk(7_777)).expect("room");
    stream.control.flush_playout().await.expect("flush");
    stream.speaker.try_send(chunk(1_111)).expect("room");
    until("the end of the words", || {
        stream.speaker.capacity() == stream.speaker.max_capacity()
            && stream.control.queued_ms() == 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(ear.sound(), 2_400);
    assert!(ear.heard.iter().all(|s| matches!(s, 0 | 1_111)));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_queue_is_not_empty_before_the_last_sample() {
    let session = Session::start().await;
    let stream = session.speech().await;
    let mut ear = session.listen();
    // The last packet holds far less than a millisecond.
    let sent = 10 * PACKET + 5;
    let chunk = PcmChunk::new(stream.format, vec![1_111; sent]);
    stream.speaker.send(chunk).await.expect("speaker open");
    until("the start", || stream.control.queued_ms() > 0).await;
    until("the end", || stream.control.queued_ms() == 0).await;
    stream.control.flush_playout().await.expect("flush");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(ear.sound(), sent, "the end was cut off");
}

#[tokio::test(flavor = "multi_thread")]
async fn music_that_ran_out_comes_back_in_one_piece() {
    let session = Session::start().await;
    let mut ear = session.listen();
    let block = |value| PcmChunk::new(AudioFormat::MEDIA, vec![value; 960]);
    // 22 blocks are 30 packets: the buffer runs empty at the edge of a packet.
    for _ in 0..22 {
        session.media.send(block(1_000)).await.expect("media open");
    }
    until("the first piece", || {
        ear.count(1_000) == 22 * 960 && ear.heard.ends_with(&[0; PACKET])
    })
    .await;
    ear.heard.clear();
    session.media.send(block(2_000)).await.expect("media open");
    tokio::time::sleep(Duration::from_millis(80)).await;
    for _ in 1..22 {
        session.media.send(block(2_000)).await.expect("media open");
    }
    // It fades in at the start and falls at the end, 480 samples each.
    until("the second piece", || {
        ear.sound() > 960 && ear.heard.ends_with(&[0; PACKET])
    })
    .await;
    let length = ear.played().len();
    assert!(length.abs_diff(22 * 960 + 480) < 8, "a hole: {length}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_is_heard_over_the_radio_and_music_is_not() {
    let mut session = Session::start().await;
    session
        .handle
        .set_turn_by_turn_active(true)
        .await
        .expect("guidance");
    session.play(5_000, 5).await;
    session.radio(true).await;
    // The music goes on for a moment until it is paused.
    session.play(5_000, 20).await;
    session.play(0, 60).await;
    assert_eq!(session.heard_beside(5_000), 0);
    session.play(6_000, 30).await;
    until("the whole prompt", || {
        session.heard_beside(6_000) == 30 * 960
    })
    .await;
    assert_eq!(session.heard_beside(5_000), 0);
    session.radio(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_players_do_not_stop_for_a_chime_and_stay_silent_after_a_turn() {
    let mut session = Session::start().await;
    let change = |id, kind| {
        let transfer = Value::dict([
            ("resourceID", Value::Int(id)),
            ("transferType", Value::Int(kind)),
        ]);
        Value::dict([("resources", Value::Array(vec![transfer]))])
    };
    while session.events.try_recv().is_ok() {}
    session.car.change_modes(change(2, 1)).await.expect("take");
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.car.change_modes(change(2, 2)).await.expect("give");
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let told = |session: &mut Session| {
        std::iter::from_fn(|| session.events.try_recv().ok())
            .filter_map(|e| match e {
                CoreEvent::CarSound(on) => Some(on),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(told(&mut session).is_empty(), "a chime");
    session.radio(true).await;
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(told(&mut session), [true]);
    let stream = session.speech().await;
    // The car changes only the screen during the turn.
    session.car.change_modes(change(1, 1)).await.expect("take");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(session.handle.audio_is_cars());
    drop(stream);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(session.handle.audio_is_cars());
    assert!(told(&mut session).is_empty(), "the radio went on");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_guidance_nothing_is_heard_over_the_radio() {
    let mut session = Session::start().await;
    session.radio(true).await;
    session.play(6_000, 30).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let audio = session.car.observed().audio;
    assert!(audio.iter().all(|a| a.stream_type != 101));
}

#[tokio::test(flavor = "multi_thread")]
async fn silence_of_the_alert_sink_leaves_the_music_alone() {
    let mut session = Session::start().await;
    let streams = session.car.observed().audio.len();
    let block = |value| PcmChunk::new(AudioFormat::MEDIA, vec![value; 960]);
    for _ in 0..30 {
        session.alert.send(block(0)).await.expect("alert open");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(session.car.observed().audio.len(), streams);
    while let Ok(event) = session.events.try_recv() {
        assert!(!matches!(event, CoreEvent::MediaInterrupted(_)));
    }
    // A ring is one.
    session.alert.send(block(9_000)).await.expect("alert open");
    until("the ringtone", || {
        session.car.observed().audio.len() > streams
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_does_not_stay_late_after_a_stall() {
    let session = Session::start().await;
    let stream = session
        .handle
        .open(SpeechRequest {
            kind: SpeechKind::Telephony,
            preferred_rate: 16_000,
        })
        .await
        .expect("the call opens");
    let block = PcmChunk::new(stream.format, vec![5_000; stream.format.samples_for_ms(20)]);
    // 400 ms that were held up come at once, and the call goes on.
    for _ in 0..20 {
        stream.speaker.send(block.clone()).await.expect("open");
    }
    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    let started = Instant::now();
    let mut most = 0;
    while started.elapsed() < Duration::from_secs(5) {
        ticker.tick().await;
        stream.speaker.send(block.clone()).await.expect("open");
        most = most.max(stream.control.queued_ms());
    }
    assert!(most >= 300, "{most} ms");
    let now = stream.control.queued_ms();
    assert!(now <= 150, "still {now} ms late");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sound_runs_where_it_is_told_to() {
    let build = || {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        runtime.worker_threads(1).enable_all().build()
    };
    let sound = std::thread::spawn(build).join().unwrap().expect("runtime");
    let session = Session::start_on(Some(sound.handle().clone())).await;
    assert!(sound.metrics().num_alive_tasks() > 0);
    let mut ear = session.listen();
    session.play(5_000, 22).await;
    until("the music", || ear.count(5_000) == 22 * 960).await;
    drop(session);
    sound.shutdown_background();
}
