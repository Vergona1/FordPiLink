//! The full screen in a real browser, without a window and without the network:
//! the player drives made-up pages from `tests/web/video`. Skipped where there is no
//! Chromium; `CARLINK_TEST_BROWSER` names one, `CARLINK_TEST_PICTURES` a folder for
//! pictures to look at.

use std::path::PathBuf;
use std::sync::Arc;

use carlink_core::config::Config;
use carlink_core::event::ToastLevel;
use carlink_core::shutdown::ShutdownHandle;
use carlink_core::time::Stamp;
use carlink_core::vehicle::{DataSource, VehicleBus, VehicleReading, VehicleSample};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

use super::*;

const BUDGET: Duration = Duration::from_secs(10);
/// The page is 1.5 times as large as its own pixels.
const SCALE: f64 = 1.5;

/// One browser at a time: a busy computer makes the clock of a page jump.
static ALONE: Mutex<()> = Mutex::const_new(());

const WATCH: &[u8] = include_bytes!("../../tests/web/video/watch.html");
const SHORTS: &[u8] = include_bytes!("../../tests/web/video/shorts.html");
const WIDE: &[u8] = include_bytes!("../../tests/web/video/wide.mp4");
const TALL: &[u8] = include_bytes!("../../tests/web/video/tall.mp4");
const SQUARE: &[u8] = include_bytes!("../../tests/web/video/square.mp4");

fn browser() -> Option<PathBuf> {
    let known = [
        "/usr/bin/chromium",
        "/usr/bin/google-chrome",
        "C:/Program Files/Google/Chrome/Application/chrome.exe",
        "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
    ];
    let found = match std::env::var_os("CARLINK_TEST_BROWSER") {
        Some(named) => Some(PathBuf::from(named)).filter(|p| p.exists()),
        None => known.iter().map(PathBuf::from).find(|p| p.exists()),
    };
    if found.is_none() {
        eprintln!("skipped: no Chromium is installed");
    }
    found
}

/// Serves the made-up site.
async fn site() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = vec![0_u8; 8192];
                let Ok(n) = stream.read(&mut request).await else {
                    return;
                };
                let text = String::from_utf8_lossy(&request[..n]).into_owned();
                let path = text.split(' ').nth(1).unwrap_or("/").to_owned();
                let path = path.split('?').next().unwrap_or("/");
                let (kind, body) = match path {
                    "/wide.mp4" => ("video/mp4", WIDE),
                    "/tall.mp4" => ("video/mp4", TALL),
                    "/square.mp4" => ("video/mp4", SQUARE),
                    p if p.starts_with("/shorts/") => ("text/html", SHORTS),
                    _ => ("text/html", WATCH),
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
            });
        }
    });
    port
}

struct Bench {
    player: Arc<YouTubePlayer>,
    page: CdpSocket,
    car: VehicleBus,
    told: broadcast::Receiver<CoreEvent>,
    site: u16,
    _stop: ShutdownHandle,
    _dir: tempfile::TempDir,
    _alone: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Bench {
    /// A test that fails leaves no browser behind.
    fn drop(&mut self) {
        if let Ok(mut inner) = self.player.inner.try_lock()
            && let Some(child) = inner.child.as_mut()
        {
            let _ = child.start_kill();
        }
    }
}

impl Bench {
    async fn start(program: PathBuf, path: &str) -> Self {
        let alone = ALONE.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let site = site().await;
        let port = {
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            free.local_addr().unwrap().port()
        };
        let cfg = YouTubeConfig {
            chromium_command: program,
            devtools_port: port,
            profile_dir: dir.path().join("profile"),
            home_url: format!("http://127.0.0.1:{site}{path}"),
            command_timeout_ms: 5_000,
            chromium_args: [
                "--headless=new",
                "--screen-info={1334x882}",
                // As the window beside the side bar: 1186x882.
                "--window-size=790,588",
                "--mute-audio",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                // Nothing of a test may leave this computer.
                "--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1",
            ]
            .map(String::from)
            .to_vec(),
            ..YouTubeConfig::default()
        };
        let events = EventBus::new(64);
        let told = events.subscribe();
        let car = VehicleBus::default();
        let player = YouTubePlayer::new(cfg, ChildEnv::inherit(), events)
            .with_vehicle(car.clone(), Arc::new(Config::default()));
        let player = Arc::new(player);
        player.open().await.unwrap();
        let (stop, shutdown) = ShutdownHandle::new();
        tokio::spawn(player.clone().follow_car(shutdown));
        let list = cdp::http_get(port, "/json/list", BUDGET).await.unwrap();
        let ws = cdp::pick_page(&cdp::parse_targets(&list), |_| true).unwrap();
        let page = CdpSocket::connect(&ws).await.unwrap();
        let mut bench = Self {
            player,
            page,
            car,
            told,
            site,
            _stop: stop,
            _dir: dir,
            _alone: alone,
        };
        bench.until("window.ready !== undefined").await;
        bench.js("window.ready").await;
        bench
    }

    async fn js(&mut self, script: &str) -> Value {
        match self.page.evaluate(script, BUDGET).await {
            Ok(v) => v,
            Err(e) => panic!("{script}: {e}"),
        }
    }

    async fn look(&mut self) -> Value {
        self.js("__carlinkFull.look()").await
    }

    /// Waits until a script says so.
    async fn until(&mut self, script: &str) {
        for _ in 0..100 {
            if self.page.evaluate(script, BUDGET).await == Ok(Value::Bool(true)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let look = self.page.evaluate("__carlinkFull.look()", BUDGET).await;
        panic!("never came: {script}; {look:?}");
    }

    fn drives(&self, speed: f32) {
        self.car.apply(&VehicleReading {
            source: DataSource::Iap2Location,
            at: Stamp::now(),
            sample: VehicleSample::SpeedMps(speed),
        });
    }

    async fn page_knows(&mut self, stands: bool) {
        self.until(&format!("__carlinkFull.look().standing === {stands}"))
            .await;
    }

    /// The last warning on the car's screen.
    fn warning(&mut self) -> Option<String> {
        let mut last = None;
        while let Ok(event) = self.told.try_recv() {
            if let CoreEvent::Toast { level, text } = event {
                assert_eq!(level, ToastLevel::Warning, "less is not shown over an app");
                last = Some(text);
            }
        }
        last
    }

    /// Nothing but the picture shows, and all of it.
    async fn picture_alone(&mut self) {
        self.until("__carlinkFull.look().filled").await;
        let seen = self
            .js(
                "[...document.querySelectorAll('body *')].filter(e => e.checkVisibility(\
                 { visibilityProperty: true })).map(e => e.tagName).join()",
            )
            .await;
        assert_eq!(seen, "VIDEO");
        let video = self
            .js(
                "(() => { const v = document.querySelector('video'); const s = getComputedStyle(v); \
                 const r = v.getBoundingClientRect(); return [r.x, r.y, innerWidth - r.width, \
                 innerHeight - r.height, s.objectFit]; })()",
            )
            .await;
        for side in 0..4 {
            assert!(video[side].as_f64().unwrap().abs() < 1.0, "{video}");
        }
        assert_eq!(video[4], "contain", "never cut");
    }

    /// The car's other size of the picture.
    async fn screen(&mut self, w: u32, h: u32) {
        let size = json!({"width": (f64::from(w) / SCALE).round(),
            "height": (f64::from(h) / SCALE).round(), "deviceScaleFactor": SCALE, "mobile": false});
        self.page
            .call("Emulation.setDeviceMetricsOverride", size, BUDGET)
            .await
            .unwrap();
        self.until(&format!(
            "innerWidth === {}",
            (f64::from(w) / SCALE).round()
        ))
        .await;
    }

    async fn touch(&mut self, kind: &str, at: Option<(f64, f64)>) {
        let points: Vec<Value> = at
            .iter()
            .map(|(x, y)| json!({"x": x / SCALE, "y": y / SCALE}))
            .collect();
        let touch = json!({"type": kind, "touchPoints": points});
        self.page
            .call("Input.dispatchTouchEvent", touch, BUDGET)
            .await
            .unwrap();
    }

    /// A finger, in pixels of the screen.
    async fn tap(&mut self, x: f64, y: f64) {
        self.touch("touchStart", Some((x, y))).await;
        self.touch("touchEnd", None).await;
    }

    async fn swipe(&mut self, (x, y): (f64, f64), (dx, dy): (f64, f64)) {
        self.touch("touchStart", Some((x, y))).await;
        for step in 1..=5 {
            let part = f64::from(step) / 5.0;
            self.touch("touchMove", Some((x + dx * part, y + dy * part)))
                .await;
        }
        self.touch("touchEnd", None).await;
    }

    async fn picture(&mut self, name: &str) {
        let Some(dir) = std::env::var_os("CARLINK_TEST_PICTURES") else {
            return;
        };
        tokio::time::sleep(Duration::from_millis(400)).await;
        let shot = self
            .page
            .call("Page.captureScreenshot", json!({"format": "png"}), BUDGET)
            .await
            .unwrap();
        let file = PathBuf::from(dir).join(format!("{name}.b64"));
        std::fs::write(file, shot["data"].as_str().unwrap()).unwrap();
    }

    async fn end(self) {
        self.player.end().await;
    }
}

#[test]
fn the_script_decides_by_these_rules() {
    let script = format!(
        r#"
        const window = globalThis;
        window.top = window;
        const nothing = () => {{}};
        const element = () => ({{ style: {{ setProperty: nothing }}, append: nothing,
          setAttribute: nothing, addEventListener: nothing, attachShadow: element }});
        const document = {{ createElement: element, createElementNS: element,
          addEventListener: nothing }};
        const [addEventListener, setInterval] = [nothing, nothing];
        class CSSStyleSheet {{ replaceSync() {{}} }}
        class Element {{}}
        {FULL_SCREEN_JS}
        const {{ site, gesture, clock, spot, choose }} = window.__carlinkFull.pure;
        const same = (what, got, want) => {{
          if (JSON.stringify(got) !== JSON.stringify(want)) {{
            console.error(what, JSON.stringify(got), JSON.stringify(want)); process.exitCode = 1;
          }}
        }};
        same('pages', ['/watch', '/shorts/x', '/live/x', '/', '/shorts', '/watchlist',
          '/feed/history', '/@name/shorts'].map(site),
          ['video', 'short', 'video', null, null, null, null, null]);
        same('fingers', [[0, 0], [20, -25], [10, -200], [-10, 200], [200, -110], [0, -60]]
          .map(([x, y]) => gesture(x, y)), ['tap', 'tap', 'next', 'previous', null, null]);
        same('times', [0, 65.9, 3600, 36_061, -1].map(clock),
          ['0:00', '1:05', '1:00:00', '10:01:01', '0:00']);
        const at = (left, top, width, height) =>
          spot({{ left, top, width, height, right: left + width, bottom: top + height }},
            790, 588, 70, 10);
        same('in the corner', at(10, 60, 500, 281), {{ x: 430, y: 70 }});
        same('of what is seen', at(10, -100, 500, 281), {{ x: 430, y: 10 }});
        same('off the screen', at(10, -250, 500, 281), null);
        same('a small preview', at(10, 60, 120, 90), null);
        same('beside a Short', at(230, 0, 330, 588), {{ x: 150, y: 508 }});
        same('no room beside it', at(40, 0, 330, 588), {{ x: 290, y: 10 }});
        const video = (name, more) =>
          ({{ name, width: 100, height: 50, source: true, playing: false, current: false, ...more }});
        const first = (...list) => choose(list)?.name ?? null;
        same('none', first(), null);
        same('empty', first(video('a', {{ source: false }})), null);
        same('the one that plays', first(video('a', {{ width: 900 }}),
          video('b', {{ playing: true }})), 'b');
        same('a paused one stays', first(video('a', {{ current: true }}),
          video('b', {{ width: 900 }})), 'a');
        same('the next one', first(video('a', {{ current: true }}),
          video('b', {{ playing: true }})), 'b');
        same('not a hidden one', first(video('a', {{ current: true }}),
          video('b', {{ playing: true, width: 0 }})), 'a');
        "#
    );
    match std::process::Command::new("node")
        .args(["--input-type=commonjs", "-"])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(mut node) => {
            use std::io::Write as _;
            let mut input = node.stdin.take().unwrap();
            input.write_all(script.as_bytes()).unwrap();
            drop(input);
            let out = node.wait_with_output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{said}");
        }
        Err(_) => eprintln!("skipped: Node.js is not installed"),
    }
}

#[tokio::test]
async fn a_video_that_was_asked_for_fills_the_screen_again() {
    let asked = |filled: bool, speed: f32| async move {
        let browser = crate::testkit::FakeBrowser::start(Box::new(move |_, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            let value = if script == "!!document.fullscreenElement" {
                Value::Bool(filled)
            } else if script.contains("f.enter()") {
                Value::from("full")
            } else {
                Value::Bool(script != GUARD_MISSING_JS)
            };
            json!({"result": {"value": value}})
        }))
        .await;
        let car = VehicleBus::default();
        car.apply(&VehicleReading {
            source: DataSource::Iap2Location,
            at: Stamp::now(),
            sample: VehicleSample::SpeedMps(speed),
        });
        let cfg = YouTubeConfig {
            chromium_command: "carlink-test-no-such-browser".into(),
            devtools_port: browser.port(),
            ..YouTubeConfig::default()
        };
        let player = YouTubePlayer::new(cfg, ChildEnv::inherit(), EventBus::new(8))
            .with_vehicle(car, Arc::new(Config::default()));
        player.open().await.unwrap();
        let id = "dQw4w9WgXcQ".to_owned();
        player.play(VideoTarget::Id { id }).await.unwrap();
        let calls = browser.calls();
        let at = |what: &str| calls.iter().position(|(_, p)| p.to_string().contains(what));
        let entered = at("f.enter()");
        assert!(entered.is_none() || entered > at("watch?v=dQw4w9WgXcQ"));
        entered.is_some()
    };
    assert!(asked(true, 0.0).await);
    assert!(!asked(false, 0.0).await, "it was a page before");
    assert!(!asked(true, 9.0).await, "the car drives");
}

#[tokio::test]
async fn a_video_fills_the_screen_and_nothing_else_shows() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/watch?v=one").await;
    b.drives(0.0);
    b.page_knows(true).await;
    b.until("typeof __carlinkFull.look().offered === 'string'")
        .await;
    b.picture("page").await;

    // One touch on our button.
    let spot = b.look().await["offered"].as_str().unwrap().to_owned();
    let mut spot = spot
        .split(' ')
        .map(|n| n.trim_end_matches("px").parse::<f64>().unwrap() + 52.0);
    b.tap(spot.next().unwrap(), spot.next().unwrap()).await;
    b.picture_alone().await;
    assert!(b.player.status().await.unwrap().fullscreen);
    assert_eq!(b.look().await["lifted"], false, "the first way was enough");
    b.picture("full").await;

    for (name, w, h) in [("small", 1334, 882), ("wide", 1920, 882)] {
        b.screen(w, h).await;
        b.picture_alone().await;
        b.js("show('tall.mp4')").await;
        b.picture_alone().await;
        b.picture(&format!("tall-{name}")).await;
        b.js("show('wide.mp4')").await;
        b.picture_alone().await;
        b.picture(&format!("wide-{name}")).await;
    }

    // The next video, and a live one, without the page being loaded.
    b.js("show('square.mp4', '/watch?v=two')").await;
    b.picture_alone().await;
    b.js("live()").await;
    b.picture_alone().await;
    b.picture("live").await;
    // The way past an advertisement, for a finger.
    b.js("show('wide.mp4')").await;
    b.js("advert()").await;
    b.until("__carlinkFull.look().skip").await;
    b.picture("advert").await;
    let at = b
        .js(
            "(() => { const r = document.querySelector('.made-up-SKIP-button')\
             .getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; })()",
        )
        .await;
    let px = |i: usize| at[i].as_f64().unwrap() * SCALE;
    b.tap(px(0), px(1)).await;
    b.until("window.skipped === true").await;
    b.picture_alone().await;

    // Another page of the site has no picture to show.
    b.js("history.pushState({}, '', '/'); true").await;
    b.until("!document.fullscreenElement").await;
    b.end().await;
}

#[tokio::test]
async fn the_controls_come_with_a_tap_and_go_again() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/watch?v=one").await;
    b.drives(0.0);
    VideoPlayer::set_fullscreen(b.player.as_ref(), true)
        .await
        .unwrap();
    b.picture_alone().await;
    let taps = b.js("window.taps").await;
    // They show at first and fade by themselves.
    assert_eq!(b.look().await["awake"], true);
    b.until("!__carlinkFull.look().awake").await;
    let (w, h) = {
        let size = b.look().await["window"].clone();
        let px = |i: usize| size[i].as_f64().unwrap() * SCALE;
        (px(0), px(1))
    };
    b.tap(w / 2.0, 300.0).await;
    b.until("__carlinkFull.look().awake").await;
    b.picture("controls").await;
    // Pause, on the left of the row; the site hears of no finger.
    b.tap(168.0 + 60.0, h - 92.0).await;
    b.until("document.querySelector('video').paused").await;
    b.tap(168.0 + 60.0, h - 92.0).await;
    b.until("!document.querySelector('video').paused").await;
    // The middle of the line is about the middle of the video.
    b.tap(w / 2.0, h - 92.0).await;
    b.until(
        "(() => { const v = document.querySelector('video'); \
             return v.currentTime > v.duration * .4 && v.currentTime < v.duration * .75; })()",
    )
    .await;
    assert_eq!(b.js("window.taps").await, taps);
    // Close, on the right.
    b.tap(w - 168.0 - 60.0, h - 92.0).await;
    b.until("!document.fullscreenElement && !document.querySelector('[data-carlink-full]')")
        .await;
    // The page is as it was; the site lets the width of its picture grow slowly.
    b.until("document.querySelector('video').getBoundingClientRect().width === 500")
        .await;

    // What the page does not let go of is shown in the layer above it.
    b.js(
        "(() => { document.querySelector('.c').style.setProperty('transform', 'scale(.5)', \
          'important'); return true; })()",
    )
    .await;
    VideoPlayer::set_fullscreen(b.player.as_ref(), true)
        .await
        .unwrap();
    b.picture_alone().await;
    assert_eq!(b.look().await["lifted"], true);
    b.picture("lifted").await;
    VideoPlayer::set_fullscreen(b.player.as_ref(), false)
        .await
        .unwrap();
    b.until("!document.querySelector('video').hasAttribute('popover')")
        .await;
    b.js("document.querySelector('.c').removeAttribute('style'); true")
        .await;

    // Back, the site's own button, and a page that is enlarged.
    b.player.set_zoom(125).await.unwrap();
    b.js("document.getElementById('site-full').click(); true")
        .await;
    b.picture_alone().await;
    b.picture("enlarged").await;
    assert!(VideoPlayer::back(b.player.as_ref()).await.unwrap());
    b.until("!document.fullscreenElement").await;
    assert!(b.js("location.search").await == "?v=one");
    // A page that is loaded anew is a normal one, and can be filled again.
    VideoPlayer::set_fullscreen(b.player.as_ref(), true)
        .await
        .unwrap();
    b.page.call("Page.reload", json!({}), BUDGET).await.unwrap();
    b.until("window.ready !== undefined && !document.fullscreenElement")
        .await;
    b.js("window.ready").await;
    VideoPlayer::set_fullscreen(b.player.as_ref(), true)
        .await
        .unwrap();
    b.picture_alone().await;
    VideoPlayer::set_fullscreen(b.player.as_ref(), false)
        .await
        .unwrap();
    assert!(!b.player.status().await.unwrap().fullscreen);
    b.end().await;
}

#[tokio::test]
async fn a_car_that_drives_off_has_its_page_back_and_the_sound_goes_on() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/watch?v=one").await;
    let enter = |b: &Bench| {
        let player = b.player.clone();
        async move { VideoPlayer::set_fullscreen(player.as_ref(), true).await }
    };
    // Nothing is known of the car: neither by voice nor by touch.
    let refused = enter(&b).await.unwrap_err();
    assert!(matches!(refused, ServiceError::Denied(_)), "{refused:?}");
    assert!(refused.message().contains("speed"), "{refused:?}");
    assert_eq!(b.look().await["offered"], Value::Null);
    b.js("document.getElementById('site-full').click(); true")
        .await;
    b.player.status().await.unwrap();
    assert!(b.warning().unwrap().contains("speed"));
    assert_eq!(b.look().await["full"], false);

    b.drives(0.3);
    enter(&b).await.unwrap();
    b.picture_alone().await;
    assert_eq!(b.warning(), None);
    b.drives(6.0);
    b.until("!document.fullscreenElement").await;
    b.page_knows(false).await;
    assert_eq!(b.js("document.querySelector('video').paused").await, false);
    assert_eq!(
        b.warning().as_deref(),
        Some("Full screen ended: the car is moving")
    );
    b.player.status().await.unwrap();
    assert_eq!(b.warning(), None, "said once");
    let refused = enter(&b).await.unwrap_err();
    assert!(refused.message().contains("stands"), "{refused:?}");

    // It does not come back by itself.
    b.drives(0.0);
    b.page_knows(true).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(b.look().await["full"], false);
    // And a page that hears nothing any more ends it.
    enter(&b).await.unwrap();
    b.js("(() => { const now = performance.now.bind(performance); \
         performance.now = () => now() + 11000; return true; })()")
        .await;
    b.until("!document.fullscreenElement").await;
    b.end().await;
}

#[tokio::test]
async fn a_short_fills_the_screen_and_a_swipe_brings_the_next() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/shorts/a?by=scroll").await;
    b.drives(0.0);
    b.page_knows(true).await;
    b.until("typeof __carlinkFull.look().offered === 'string'")
        .await;
    b.picture("short-page").await;
    for by in ["scroll", "button", "key"] {
        let to = format!("http://127.0.0.1:{}/shorts/a?by={by}", b.site);
        b.page
            .call("Page.navigate", json!({"url": to}), BUDGET)
            .await
            .unwrap();
        b.until(&format!("location.search === '?by={by}' && !!window.ready"))
            .await;
        b.js("window.ready").await;
        VideoPlayer::set_fullscreen(b.player.as_ref(), true)
            .await
            .unwrap();
        b.picture_alone().await;
        b.picture(&format!("short-{by}")).await;
        let middle = (660.0, 500.0);
        b.tap(middle.0, middle.1).await;
        b.until("document.querySelector('video').paused").await;
        b.tap(middle.0, middle.1).await;
        b.until("!document.querySelector('video').paused").await;
        b.swipe(middle, (250.0, 20.0)).await;
        // One at a time, up to the last one, and back.
        b.swipe(middle, (10.0, -300.0)).await;
        b.until("location.pathname === '/shorts/b'").await;
        b.picture_alone().await;
        b.until("__carlinkFull.look().picture?.[0] === 120").await;
        VideoPlayer::next(b.player.as_ref()).await.unwrap();
        b.until("location.pathname === '/shorts/c'").await;
        b.picture_alone().await;
        VideoPlayer::previous(b.player.as_ref()).await.unwrap();
        b.until("location.pathname === '/shorts/b'").await;
        b.swipe(middle, (0.0, 300.0)).await;
        b.until("location.pathname === '/shorts/a'").await;
        b.picture_alone().await;
        assert_eq!(b.js("window.taps").await, 0);
        assert!(VideoPlayer::back(b.player.as_ref()).await.unwrap());
        b.until("!document.fullscreenElement").await;
        assert_eq!(b.js("location.pathname").await, "/shorts/a");
    }
    b.end().await;
}
