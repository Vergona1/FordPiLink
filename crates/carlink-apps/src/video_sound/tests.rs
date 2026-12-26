use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use carlink_core::ShutdownHandle;
use carlink_core::apps::{CallState, CallStatus, VideoStatus};
use carlink_core::services::VideoPlayer;
use tokio::sync::watch;

use super::*;
use crate::process::ChildEnv;
use crate::testkit::{FakeBrowser, RecordingHost};
use crate::tests::Tape;

/// A page with a video, and music that plays.
struct Car {
    browser: FakeBrowser,
    tape: Arc<Tape>,
    android: Arc<RecordingHost>,
    events: EventBus,
    video: Arc<YouTubePlayer>,
    wishes: Wishes,
    stop: Shutdown,
    _handle: ShutdownHandle,
}

impl Car {
    async fn new() -> Self {
        let playing = AtomicBool::new(true);
        let browser = FakeBrowser::start(Box::new(move |method, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            if script.contains("v.pause()") {
                playing.store(false, SeqCst);
            } else if script.contains("v.play()") {
                playing.store(true, SeqCst);
            }
            let value = if method != "Runtime.evaluate" {
                return json!({});
            } else if script.contains("position_s") {
                json!({"open": true, "playing": playing.load(SeqCst)})
            } else {
                json!(false)
            };
            json!({"result": {"value": value}})
        }))
        .await;
        let cfg = YouTubeConfig {
            devtools_port: browser.port(),
            ..YouTubeConfig::default()
        };
        let events = EventBus::new(64);
        let video = YouTubePlayer::new(cfg.clone(), ChildEnv::inherit(), events.clone());
        let tape = Arc::new(Tape::default());
        tape.plays.store(true, SeqCst);
        let (_handle, stop) = ShutdownHandle::new();
        let car = Self {
            browser,
            tape,
            android: Arc::new(RecordingHost::ready()),
            events,
            video: Arc::new(video),
            wishes: Wishes::default(),
            stop,
            _handle,
        };
        let sound = VideoSound {
            cfg,
            video: car.video.clone(),
            music: car.tape.clone(),
            android: car.android.clone(),
            wishes: car.wishes.clone(),
            events: car.events.clone(),
        };
        tokio::spawn(sound.run(car.stop.clone()));
        car.browser
            .wait_for(|method, params| {
                method == "Page.addScriptToEvaluateOnNewDocument" && params["worldName"] == WORLD
            })
            .await;
        car
    }

    /// The page calls the function it was given.
    fn says(&self, heard: bool) {
        let payload = if heard { "1" } else { "0" };
        let params = json!({"name": BINDING, "payload": payload, "executionContextId": 7});
        self.browser.emit("Runtime.bindingCalled", params);
    }

    fn music_plays(&self) -> bool {
        self.tape.plays.load(SeqCst)
    }

    /// How long the music went on.
    async fn until_paused(&self) -> Duration {
        let began = Instant::now();
        while self.music_plays() {
            assert!(began.elapsed() < Duration::from_secs(10), "it plays on");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        began.elapsed()
    }

    /// Waits until the page got this call so often, and not once more.
    async fn commands(&self, call: &str, count: usize) {
        let given = || {
            let calls = self.browser.calls();
            let got = calls.iter().filter(|(_, p)| p.to_string().contains(call));
            got.count()
        };
        let began = Instant::now();
        while given() < count {
            assert!(began.elapsed() < Duration::from_secs(10), "no {call}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(given(), count, "{call}");
    }
}

/// Long enough for whatever would happen by itself.
async fn a_while() {
    tokio::time::sleep(Duration::from_millis(600)).await;
}

#[tokio::test]
async fn a_tap_on_a_video_pauses_the_music_at_once_and_tells_the_car() {
    let car = Car::new().await;
    let mut events = car.events.subscribe();
    car.android.music_plays.store(true, SeqCst);
    car.says(false);
    a_while().await;
    assert!(car.music_plays() && car.android.music_plays.load(SeqCst));
    assert_eq!(car.wishes.count(), 0);
    car.says(true);
    assert!(car.until_paused().await < Duration::from_secs(1));
    // Nothing that waits to go on does so over the video.
    assert_eq!(car.wishes.count(), 1);
    // The player was not opened by this process, and the phone hears of it.
    let told = tokio::time::timeout(Duration::from_secs(5), events.recv());
    let told = told.await.unwrap().unwrap();
    assert!(matches!(told, CoreEvent::Video(v) if v.open && v.is_heard()));
    a_while().await;
    assert!(!car.android.music_plays.load(SeqCst), "nor the app there");
}

#[tokio::test]
async fn a_preview_that_is_muted_at_once_pauses_nothing() {
    let car = Car::new().await;
    for _ in 0..3 {
        car.says(true);
        car.says(false);
    }
    a_while().await;
    assert!(car.music_plays());
    assert_eq!(car.wishes.count(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_sound_that_is_over_when_the_wait_ends_pauses_nothing() {
    let events = EventBus::new(8);
    let cfg = YouTubeConfig::default();
    let video = YouTubePlayer::new(cfg.clone(), ChildEnv::inherit(), events.clone());
    let sound = VideoSound {
        cfg,
        video: Arc::new(video),
        music: Arc::new(Tape::default()),
        android: Arc::new(RecordingHost::ready()),
        wishes: Wishes::default(),
        events: events.clone(),
    };
    let wishes = sound.wishes.clone();
    let (told, reports) = mpsc::channel(16);
    let heard = events.subscribe();
    let page = async move {
        // Often, as the order would be a matter of luck.
        for _ in 0..50 {
            told.try_send(Some(true)).unwrap();
            tokio::time::sleep(SETTLE).await;
            told.try_send(Some(false)).unwrap();
            tokio::time::sleep(SETTLE).await;
        }
    };
    // In one task, the page first: at the end of the wait both are there.
    futures_util::future::join(page, sound.decide(reports, heard)).await;
    assert_eq!(wishes.count(), 0);
}

#[tokio::test]
async fn each_start_counts_and_the_end_of_a_video_starts_no_music() {
    let car = Car::new().await;
    for starts in 1..=3 {
        car.says(true);
        car.until_paused().await;
        car.says(false);
        a_while().await;
        assert!(!car.music_plays());
        assert_eq!(car.wishes.count(), starts);
        // The driver presses play before the next one.
        car.tape.plays.store(true, SeqCst);
    }
    assert_eq!(car.tape.starts.load(SeqCst), 0);
}

#[tokio::test]
async fn music_that_starts_during_a_video_wins_and_they_do_not_take_turns() {
    let car = Car::new().await;
    let (playing, on) = watch::channel(false);
    tokio::spawn(crate::focus::yield_to_local(
        on,
        car.video.clone(),
        car.wishes.clone(),
        car.stop.clone(),
    ));
    car.says(true);
    car.until_paused().await;
    a_while().await;

    car.tape.plays.store(true, SeqCst);
    playing.send_replace(true);
    car.commands("v.pause()", 1).await;
    car.says(false);
    a_while().await;
    assert!(car.music_plays());
    car.commands("v.pause()", 1).await;
    car.commands("v.play()", 0).await;
}

#[tokio::test]
async fn music_of_the_phone_that_arrives_after_the_video_does_not_stop_it() {
    let car = Car::new().await;
    let (playing, on) = watch::channel(false);
    tokio::spawn(crate::focus::yield_to_local(
        on,
        car.video.clone(),
        car.wishes.clone(),
        car.stop.clone(),
    ));
    // Spotify was asked for it, and then the driver starts a video.
    car.wishes.moves_since(Some(car.wishes.count()));
    car.says(true);
    car.until_paused().await;
    playing.send_replace(true);
    a_while().await;
    car.commands("v.pause()", 0).await;
    // Later music counts again.
    playing.send_replace(false);
    a_while().await;
    car.wishes.moves_since(None);
    playing.send_replace(true);
    car.commands("v.pause()", 1).await;
}

#[tokio::test]
async fn after_a_call_the_video_goes_on_and_the_music_does_not() {
    let car = Car::new().await;
    tokio::spawn(crate::media_guard(
        car.events.clone(),
        car.video.clone(),
        car.tape.clone(),
        car.wishes.clone(),
        car.stop.clone(),
    ));
    car.says(true);
    car.until_paused().await;
    a_while().await;
    let call = |status| {
        CoreEvent::Call(CallState {
            status,
            ..CallState::default()
        })
    };
    car.events.publish(call(CallStatus::Active));
    car.commands("v.pause()", 1).await;
    car.says(false);
    a_while().await;
    car.events.publish(call(CallStatus::Idle));
    car.commands("v.play()", 1).await;
    car.says(true);
    a_while().await;
    assert!(!car.music_plays());
    assert_eq!(car.tape.starts.load(SeqCst), 0);
    car.commands("v.pause()", 1).await;
}

#[tokio::test]
async fn a_page_that_does_not_report_is_followed_by_its_status() {
    let car = Car::new().await;
    let status = |playing, muted, volume| {
        car.events.publish(CoreEvent::Video(VideoStatus {
            open: true,
            playing,
            muted,
            volume_pct: Some(volume),
            ..VideoStatus::default()
        }));
    };
    status(true, true, 100);
    status(true, false, 0);
    status(false, false, 100);
    a_while().await;
    assert!(car.music_plays());
    status(true, false, 100);
    assert!(car.until_paused().await < Duration::from_secs(1));
    // The same video, asked again, is no new start.
    car.tape.plays.store(true, SeqCst);
    status(true, false, 100);
    a_while().await;
    assert!(car.music_plays());
    // Once the page reports, an old status does not count.
    status(false, false, 100);
    a_while().await;
    car.says(false);
    a_while().await;
    status(true, false, 100);
    a_while().await;
    assert!(car.music_plays());
    assert_eq!(car.wishes.count(), 1);
    // And it counts again when the page is gone.
    car.browser.drop_connections();
    a_while().await;
    status(true, false, 100);
    car.until_paused().await;
}

#[tokio::test]
async fn music_that_does_not_answer_is_asked_again_unless_something_else_is_wanted() {
    let car = Car::new().await;
    car.tape.fail_pauses.store(1, SeqCst);
    car.says(true);
    car.until_paused().await;
    car.says(false);
    a_while().await;

    car.tape.plays.store(true, SeqCst);
    car.tape.fail_pauses.store(1, SeqCst);
    car.says(true);
    let began = Instant::now();
    while car.tape.fail_pauses.load(SeqCst) > 0 {
        assert!(began.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    car.wishes.note();
    tokio::time::sleep(RETRIES[0] + Duration::from_millis(300)).await;
    assert!(car.music_plays());
}

#[test]
fn only_our_function_and_our_page_count() {
    let event = |method: &str, name: &str, payload: &str| cdp::Event {
        method: method.into(),
        params: json!({"name": name, "payload": payload}),
    };
    let called = "Runtime.bindingCalled";
    assert_eq!(report(&event(called, BINDING, "1")), Some(true));
    assert_eq!(report(&event(called, BINDING, "0")), Some(false));
    assert_eq!(report(&event(called, BINDING, "x")), None);
    assert_eq!(report(&event(called, "other", "1")), None);
    assert_eq!(report(&event("Page.loadEventFired", BINDING, "1")), None);
    let allowed = YouTubeConfig::default().allowed_hosts;
    assert!(is_our_page("https://www.youtube.com/shorts/x", &allowed));
    assert!(!is_our_page("https://example.com/", &allowed));
    let went = |frame: serde_json::Value| {
        let method = "Page.frameNavigated".into();
        let params = json!({ "frame": frame });
        is_elsewhere(&cdp::Event { method, params }, &allowed)
    };
    assert!(went(json!({"url": "https://accounts.example.com/"})));
    assert!(!went(json!({"url": "https://www.youtube.com/watch"})));
    assert!(!went(
        json!({"url": "https://ads.example.com/", "parentId": "1"})
    ));
    // The script and this side agree on the name.
    assert!(SCRIPT.contains(BINDING));
}

/// Makes a video of ten seconds of silence: 8 kHz, 8 bit, one channel.
const MAKE_JS: &str = r#"
window.make = (muted) => {
  const n = 80000, b = new Uint8Array(44 + n).fill(128), d = new DataView(b.buffer);
  const text = (at, t) => [...t].forEach((c, i) => { b[at + i] = c.charCodeAt(0); });
  text(0, 'RIFF'); d.setUint32(4, 36 + n, true); text(8, 'WAVEfmt ');
  d.setUint32(16, 16, true); d.setUint16(20, 1, true); d.setUint16(22, 1, true);
  d.setUint32(24, 8000, true); d.setUint32(28, 8000, true);
  d.setUint16(32, 1, true); d.setUint16(34, 8, true);
  text(36, 'data'); d.setUint32(40, n, true);
  const v = document.createElement('video');
  v.muted = muted;
  v.src = URL.createObjectURL(new Blob([b], {type: 'audio/wav'}));
  document.documentElement.append(v);
  return v;
};
true"#;

/// The scripts in a real browser. Start one without a window and without sound:
/// `chrome --headless=new --mute-audio --remote-debugging-port=9333
/// --autoplay-policy=no-user-gesture-required --user-data-dir=<new folder>
/// about:blank`, and give its port in `CARLINK_TEST_BROWSER_PORT`.
#[tokio::test]
#[ignore = "needs a Chromium that runs without a window"]
async fn a_real_page_reports_its_videos() {
    async fn run(page: &mut CdpSocket, script: &str) -> serde_json::Value {
        page.evaluate(script, BUDGET).await.unwrap()
    }
    let port = std::env::var("CARLINK_TEST_BROWSER_PORT").unwrap();
    let port: u16 = port.parse().unwrap();
    let list = cdp::http_get(port, "/json/list", BUDGET).await.unwrap();
    let ws = cdp::pick_page(&cdp::parse_targets(&list), |url| url == "about:blank").unwrap();
    let page = &mut CdpSocket::connect(&ws).await.unwrap();
    let cfg = YouTubeConfig {
        devtools_port: port,
        ..YouTubeConfig::default()
    };
    let video = YouTubePlayer::new(cfg, ChildEnv::inherit(), EventBus::new(8));
    let (told, mut reports) = mpsc::channel(16);
    let allowed = YouTubeConfig::default().allowed_hosts;
    tokio::spawn(async move { follow(&ws, &allowed, &told).await });
    let mut said = async || {
        let said = tokio::time::timeout(Duration::from_secs(5), reports.recv()).await;
        said.ok().flatten().flatten()
    };
    assert_eq!(said().await, Some(false), "it reports at once");
    let hidden = run(page, "typeof carlinkVideoSound").await;
    assert_eq!(hidden, "undefined", "the site sees nothing of it");

    run(page, MAKE_JS).await;
    let play = "(async () => { window.a = make(true); await a.play(); })()";
    run(page, play).await;
    // A muted preview says nothing: the next report is that of the sound.
    tokio::time::sleep(Duration::from_millis(500)).await;
    run(page, "a.muted = false; true").await;
    assert_eq!(said().await, Some(true), "sound that is turned on");
    run(page, "a.pause(); true").await;
    assert_eq!(said().await, Some(false), "a pause");
    let play = "(async () => { window.b = make(false); await b.play(); })()";
    run(page, play).await;
    assert_eq!(said().await, Some(true), "a second player on the page");

    // The commands of the car mean the one that is heard, and later the same.
    video.announce(true).await;
    video.pause().await.unwrap();
    assert_eq!(said().await, Some(false));
    assert_eq!(run(page, "b.paused").await, true);
    video.resume().await.unwrap();
    assert_eq!(said().await, Some(true));
    assert_eq!(run(page, "a.paused && !b.paused").await, true);
    assert!(video.status().await.unwrap().is_heard());

    run(page, "b.remove(); true").await;
    assert_eq!(said().await, Some(false), "a player that is taken away");

    // The next document has the script as well.
    let next = json!({"url": "about:blank"});
    page.call("Page.navigate", next, BUDGET).await.unwrap();
    assert_eq!(said().await, Some(false), "a new document");
    run(page, MAKE_JS).await;
    let play = "(async () => { await make(false).play(); })()";
    run(page, play).await;
    assert_eq!(said().await, Some(true), "a video in it");
}
