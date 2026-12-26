//! The full screen in a real browser, without a window and without the network:
//! the player drives made-up pages from `tests/web/video`. Skipped where there is no
//! Chromium; `CARLINK_TEST_BROWSER` names one, `CARLINK_TEST_PICTURES` a folder for
//! pictures to look at.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

const BUDGET: Duration = Duration::from_secs(10);
/// The middle of our button that leaves the full screen.
const BACK: (f64, f64) = (220.0, 76.0);
/// The page is 1.5 times as large as its own pixels.
const SCALE: f64 = 1.5;
/// The full screen has ended, and the window is beside the side bar again.
const GONE: &str = "!__carlinkFull.full() && !matchMedia('(display-mode: fullscreen)').matches";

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
    site: u16,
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
                // The side bar.
                "--screen-info={1334x882 workAreaLeft=148}",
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
        let player = YouTubePlayer::new(cfg, ChildEnv::inherit(), EventBus::new(64));
        let player = Arc::new(player);
        player.open().await.unwrap();
        let list = cdp::http_get(port, "/json/list", BUDGET).await.unwrap();
        let ws = cdp::pick_page(&cdp::parse_targets(&list), |_| true).unwrap();
        let page = CdpSocket::connect(&ws).await.unwrap();
        let mut bench = Self {
            player,
            page,
            site,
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
        // Chromium would lay "press Esc" over the picture.
        assert_eq!(self.js("!!document.fullscreenElement").await, false);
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
        // Where a finger lands is known two pictures later.
        self.js("new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r(1))))")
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

    /// A page of Shorts, `more` in its address.
    async fn shorts(more: &str) -> Option<Self> {
        let path = format!("/shorts/a?by=scroll{more}");
        Some(Self::start(browser()?, &path).await)
    }

    async fn fill(&mut self) {
        VideoPlayer::set_fullscreen(self.player.as_ref(), true)
            .await
            .unwrap();
        self.picture_alone().await;
    }

    /// What the daemon does twice a second.
    async fn status(&self) -> VideoStatus {
        self.player.status().await.unwrap()
    }

    async fn is_there(&mut self, short: &str) {
        self.until(&format!("location.pathname === '/shorts/{short}'"))
            .await;
    }

    /// Nothing turns meanwhile, and the Short plays.
    async fn stays_for(&mut self, seconds: u64) {
        let was = self.js("window.went.join()").await;
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        assert_eq!(self.js("window.went.join()").await, was);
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
        const matchMedia = () => ({{ matches: false, addEventListener: nothing }});
        class Element {{}}
        class CSSStyleSheet {{ replaceSync() {{}} }}
        {FULL_SCREEN_JS}
        const {{ site, swipe, patience, spring, clock, spot, choose }} = window.__carlinkFull.pure;
        const same = (what, got, want) => {{
          if (JSON.stringify(got) !== JSON.stringify(want)) {{
            console.error(what, JSON.stringify(got), JSON.stringify(want)); process.exitCode = 1;
          }}
        }};
        same('pages', ['/watch', '/shorts/x', '/live/x', '/', '/shorts', '/watchlist',
          '/feed/history', '/@name/shorts'].map(site),
          ['video', 'short', 'video', null, null, null, null, null]);
        same('fingers', [
            [-110, 200, 0], [110, 200, 0], [-60, 100, 0], // fast and short
            [-40, 50, 0], [-110, 900, 0], [-200, 900, 0], // too short, or slow
            [-300, 900, 0], [300, 2000, 0], // slow, and far enough
            [-300, 900, 0.6], [-110, 900, -0.6], // on its way back; slow, then fast
          ].map(([dy, ms, speed]) => swipe(dy, ms, speed, 882)),
          [1, -1, 1, 0, 0, 0, 1, -1, 0, 1]);
        same('waits', [0, 1, 2, 9].map(patience), [10000, 20000, 40000, 60000]);
        same('a spring', [0, 60, 290].map(ms => Math.round(spring(-0.2, -0.002, -1, ms) * 100)),
          [-20, -52, -99]);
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
        same('right of it', at(40, 0, 330, 588), {{ x: 380, y: 508 }});
        same('no room beside it', at(40, 0, 700, 1200), {{ x: 660, y: 10 }});
        const beside = (taken, now) => {{
          const s = spot({{ left: 230, top: 0, width: 330, height: 588, right: 560, bottom: 588 }},
            790, 588, 70, 10, taken, now);
          return [s.x, s.y];
        }};
        const title = {{ left: 80, top: 520, right: 226, bottom: 545 }};
        same('above the title', beside([title]), [150, 438]);
        same('it stays there', beside([title], {{ x: 150, y: 300 }}), [150, 300]);
        same('unless words come', beside([title], {{ x: 150, y: 470 }}), [150, 438]);
        same('on the other side', beside([{{ left: 0, top: 0, right: 226, bottom: 588 }}]),
          [570, 508]);
        same('nothing is free', beside([{{ left: 0, top: 0, right: 790, bottom: 588 }}]),
          [150, 508]);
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
        same('not one that was left', first(video('a', {{ width: 900, away: true }}),
          video('b')), 'b');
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
async fn the_page_hears_who_has_the_sound() {
    use carlink_core::apps::{CallState, CallStatus};
    let browser = crate::testkit::FakeBrowser::start(Box::new(|_, params| {
        let script = params["expression"].as_str().unwrap_or_default();
        json!({"result": {"value": script != GUARD_MISSING_JS}})
    }))
    .await;
    let cfg = YouTubeConfig {
        chromium_command: "carlink-test-no-such-browser".into(),
        devtools_port: browser.port(),
        shorts_autoplay: true,
        ..YouTubeConfig::default()
    };
    let events = EventBus::new(8);
    let player = YouTubePlayer::new(cfg, ChildEnv::inherit(), events.clone());
    let player = Arc::new(player);
    player.open().await.unwrap();
    let (_stop, shutdown) = carlink_core::ShutdownHandle::new();
    tokio::spawn(crate::shorts_guard(
        events.clone(),
        player.clone(),
        shutdown,
    ));
    tokio::task::yield_now().await;
    let call = |status| {
        CoreEvent::Call(CallState {
            status,
            ..CallState::default()
        })
    };
    for (event, held) in [
        (CoreEvent::MediaInterrupted(true), true),
        (call(CallStatus::Active), true),
        (CoreEvent::MediaInterrupted(false), true),
        (call(CallStatus::Idle), false),
        (CoreEvent::CarSound(true), true),
        (CoreEvent::CarSound(false), false),
    ] {
        events.publish(event);
        tokio::time::sleep(Duration::from_millis(50)).await;
        player.status().await.unwrap();
        let told = format!("follow?.(true, {held})");
        let last = browser.calls().pop().unwrap().1;
        assert!(last.to_string().contains(&told), "{last}");
    }
}

#[tokio::test]
async fn a_video_that_was_asked_for_fills_the_screen_again() {
    let asked = |filled: bool| async move {
        let browser = crate::testkit::FakeBrowser::start(Box::new(move |_, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            let value = if script == "window.__carlinkFull?.full?.() ?? false" {
                Value::Bool(filled)
            } else if script.contains("f.enter()") {
                Value::from("full")
            } else {
                Value::Bool(script != GUARD_MISSING_JS)
            };
            json!({"result": {"value": value}})
        }))
        .await;
        let cfg = YouTubeConfig {
            chromium_command: "carlink-test-no-such-browser".into(),
            devtools_port: browser.port(),
            ..YouTubeConfig::default()
        };
        let player = YouTubePlayer::new(cfg, ChildEnv::inherit(), EventBus::new(8));
        player.open().await.unwrap();
        let id = "dQw4w9WgXcQ".to_owned();
        player.play(VideoTarget::Id { id }).await.unwrap();
        let calls = browser.calls();
        let at = |what: &str| calls.iter().position(|(_, p)| p.to_string().contains(what));
        let entered = at("f.enter()");
        assert!(entered.is_none() || entered > at("watch?v=dQw4w9WgXcQ"));
        entered.is_some()
    };
    assert!(asked(true).await);
    assert!(!asked(false).await, "it was a page before");
}

#[tokio::test]
async fn a_video_fills_the_screen_and_nothing_else_shows() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/watch?v=one").await;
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
    b.until(GONE).await;
    b.end().await;
}

#[tokio::test]
async fn the_controls_come_with_a_tap_and_go_again() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/watch?v=one").await;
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
    // The way out is one tap away, also when the row has gone.
    b.until("!__carlinkFull.look().awake").await;
    b.picture("alone").await;
    b.tap(BACK.0, BACK.1).await;
    b.until("!__carlinkFull.full() && !document.querySelector('[data-carlink-full]')")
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

    // In again while the window is still on its way out.
    b.fill().await;
    b.js("(() => { __carlinkFull.leave(); return __carlinkFull.enter(); })()")
        .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    b.picture_alone().await;
    // Another app comes to the front: the compositor takes the whole screen away.
    b.fill().await;
    let window = b
        .page
        .call("Browser.getWindowForTarget", json!({}), BUDGET)
        .await
        .unwrap();
    assert_eq!(window["bounds"]["windowState"], "fullscreen");
    let usual = json!({"windowId": window["windowId"], "bounds": {"windowState": "normal"}});
    b.page
        .call("Browser.setWindowBounds", usual, BUDGET)
        .await
        .unwrap();
    b.until(GONE).await;
    b.until("!document.querySelector('[data-carlink-full]')")
        .await;

    // Back, the site's own button, and a page that is enlarged.
    b.player.set_zoom(125).await.unwrap();
    b.js("document.getElementById('site-full').click(); true")
        .await;
    b.picture_alone().await;
    b.picture("enlarged").await;
    assert!(VideoPlayer::back(b.player.as_ref()).await.unwrap());
    b.until(GONE).await;
    assert!(b.js("location.search").await == "?v=one");
    // A page that is loaded anew is a normal one, and can be filled again.
    VideoPlayer::set_fullscreen(b.player.as_ref(), true)
        .await
        .unwrap();
    b.page.call("Page.reload", json!({}), BUDGET).await.unwrap();
    b.until("window.ready !== undefined && !__carlinkFull.full()")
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
    // It is beside the side bar again, not just smaller, a moment later.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let window = b
        .page
        .call("Browser.getWindowForTarget", json!({}), BUDGET)
        .await
        .unwrap();
    assert_eq!(window["bounds"]["windowState"], "maximized");
    b.end().await;
}

#[tokio::test]
async fn a_slow_connection_does_not_end_the_full_screen() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/watch?v=one").await;
    VideoPlayer::set_fullscreen(b.player.as_ref(), true)
        .await
        .unwrap();
    b.picture_alone().await;
    // The next video has nothing to show yet, for longer than a page change may take.
    b.js("(() => { v.removeAttribute('src'); v.load(); return true; })()")
        .await;
    b.until("v.readyState === 0").await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    b.picture_alone().await;
    b.js("show('square.mp4', '/watch?v=two')").await;
    b.picture_alone().await;
    assert!(b.player.status().await.unwrap().fullscreen);
    b.end().await;
}

#[tokio::test]
async fn a_short_that_does_not_turn_starts_no_other_video() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/shorts/a?by=key").await;
    // The site keeps the player of the last page, with its button. The list is stuck.
    b.js(
        "(() => { const b = document.createElement('button'); b.className = 'ytp-next-button'; \
         b.onclick = () => { window.wrong = true; }; document.body.append(b); \
         addEventListener('keydown', e => e.stopImmediatePropagation(), true); return true; })()",
    )
    .await;
    VideoPlayer::set_fullscreen(b.player.as_ref(), true)
        .await
        .unwrap();
    b.picture_alone().await;
    VideoPlayer::next(b.player.as_ref()).await.unwrap();
    assert_eq!(b.js("window.wrong ?? false").await, false);
    assert_eq!(b.js("location.pathname").await, "/shorts/a");
    // Nobody waits longer for swipes that are still on their way.
    let waited = b
        .js(
            "(async () => { __carlinkFull.turn(1); const from = performance.now(); \
             await __carlinkFull.turn(1, 300); return performance.now() - from; })()",
        )
        .await;
    assert!(waited.as_f64().unwrap() < 1_000.0, "{waited}");
    b.picture_alone().await;
    b.end().await;
}

#[tokio::test]
async fn a_short_fills_the_screen_and_a_swipe_brings_the_next() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/shorts/a?by=scroll").await;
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
        assert_eq!(
            b.js("window.went.join()").await,
            "a,b,c,b,a",
            "one at a time"
        );
        assert!(VideoPlayer::back(b.player.as_ref()).await.unwrap());
        b.until(GONE).await;
        assert_eq!(b.js("location.pathname").await, "/shorts/a");
    }
    b.end().await;
}

#[tokio::test]
async fn our_button_covers_no_words_and_no_button() {
    let Some(mut b) = Bench::shorts("").await else {
        return;
    };
    // As the real site has it at the left of a Short, with a title that is cut off.
    b.js(
        "(() => { const d = document.createElement('div'); d.id = 'about'; d.style.cssText = \
         'position:fixed;left:20px;bottom:20px;width:calc(50vw - 170px);z-index:5'; \
         d.innerHTML = '<button>Search \"made-up story\"</button><p>@somebody \
         <button>Subscribe</button></p><h2 style=\"margin:0;overflow:hidden;white-space:nowrap;\
         text-overflow:ellipsis\"><span>A made-up title that is much too long for the place that \
         it has beside the picture</span></h2>'; document.body.append(d); return true; })()",
    )
    .await;
    const CLEAR: &str = "(() => { const at = __carlinkFull.look().offered; if (!at) { return false; } \
         const [x, y] = at.split(' ').map(n => parseFloat(n) / devicePixelRatio); \
         const size = 104 / devicePixelRatio; \
         return [...document.querySelectorAll('#about button, #about h2, .side, .words, \
         .down button, h1, #site-full')].every(e => { const r = e.getBoundingClientRect(); \
         return r.right <= x || r.left >= x + size || r.bottom <= y || r.top >= y + size; }); })()";
    for (name, w, h) in [("small", 1186, 882), ("wide", 1772, 882)] {
        b.screen(w, h).await;
        b.until(CLEAR).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(b.js(CLEAR).await, true, "{name}");
        b.picture(&format!("clear-short-{name}")).await;
    }
    // A video with words and a button in its corner.
    let to = format!("http://127.0.0.1:{}/watch?v=one", b.site);
    b.page
        .call("Page.navigate", json!({"url": to}), BUDGET)
        .await
        .unwrap();
    b.until("location.pathname === '/watch' && !!window.ready")
        .await;
    b.js("window.ready").await;
    b.js(
        "(() => { const d = document.createElement('div'); d.id = 'about'; d.style.cssText = \
         'position:absolute;right:0;top:0;z-index:70'; d.innerHTML = '<p>Words <button>i\
         </button></p>'; player.append(d); return true; })()",
    )
    .await;
    for (name, w, h) in [("small", 1186, 882), ("wide", 1772, 882)] {
        b.screen(w, h).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(b.js(CLEAR).await, true, "{name}");
        b.picture(&format!("clear-video-{name}")).await;
    }
    b.end().await;
}

#[tokio::test]
async fn shorts_go_on_by_themselves_only_when_it_is_chosen() {
    let Some(mut b) = Bench::shorts("&fast").await else {
        return;
    };
    // As the site does it: it repeats.
    b.status().await;
    b.stays_for(4).await;
    assert_eq!(b.js("v.paused").await, false);
    // On the normal page.
    b.player.set_shorts_autoplay(true);
    b.status().await;
    b.is_there("b").await;
    // In full screen, one after the other, and the last one repeats.
    b.fill().await;
    b.is_there("c").await;
    b.stays_for(5).await;
    b.until("!v.paused && v.currentTime > 0").await;
    assert_eq!(b.js("window.went.join()").await, "a,b,c");
    b.picture_alone().await;

    // Something else has the sound: what the driver starts then repeats.
    VideoPlayer::previous(b.player.as_ref()).await.unwrap();
    b.is_there("b").await;
    b.player.hold(true);
    b.status().await;
    b.stays_for(4).await;
    assert_eq!(b.js("v.paused").await, false);
    b.player.hold(false);
    // The driver has paused.
    b.player.pause().await.unwrap();
    b.status().await;
    b.stays_for(4).await;
    assert!(!b.status().await.playing);
    // A finger holds it.
    b.player.resume().await.unwrap();
    b.touch("touchStart", Some((660.0, 500.0))).await;
    b.stays_for(4).await;
    // It waits at its end. Turned off, it repeats at once.
    assert_eq!(b.js("v.ended").await, true);
    b.player.set_shorts_autoplay(false);
    b.status().await;
    b.until("!v.paused && v.currentTime > 0").await;
    b.touch("touchEnd", None).await;
    b.end().await;
}

#[tokio::test]
async fn a_choice_on_the_page_is_kept_and_holds_on_the_next_page() {
    let Some(mut b) = Bench::shorts("").await else {
        return;
    };
    let mut kept = b.player.shorts_autoplay();
    b.fill().await;
    for (name, w, h) in [("small", 1334, 882), ("wide", 1920, 882)] {
        b.screen(w, h).await;
        b.picture_alone().await;
        let switch = (f64::from(w) - 168.0 - 80.0, f64::from(h) - 92.0);
        b.until("__carlinkFull.look().awake").await;
        for on in [true, false] {
            b.tap(switch.0, switch.1).await;
            b.until(&format!("__carlinkFull.look().autoplay === {on}"))
                .await;
            // Before it is kept the old choice does not come back.
            b.status().await;
            b.status().await;
            assert_eq!(b.look().await["autoplay"], on);
            assert!(kept.has_changed().unwrap());
            assert_eq!(*kept.borrow_and_update(), on);
            b.picture(&format!("autoplay-{name}-{on}")).await;
        }
        b.tap(BACK.0, BACK.1).await;
        b.until(GONE).await;
        b.fill().await;
    }
    assert_eq!(b.js("window.went.join()").await, "a");
    b.player.set_shorts_autoplay(true);
    b.page.call("Page.reload", json!({}), BUDGET).await.unwrap();
    b.until("!!window.ready && !!window.__carlinkFull").await;
    b.status().await;
    assert_eq!(b.look().await["autoplay"], true);
    b.end().await;
}

#[tokio::test]
async fn a_short_follows_the_finger_and_settles() {
    let Some(mut b) = Bench::shorts("").await else {
        return;
    };
    b.fill().await;
    let (x, y) = (660.0, 600.0);
    let slowly = async |b: &mut Bench, to: f64| {
        b.touch("touchStart", Some((x, y))).await;
        for step in 1..=10 {
            let dy = to * f64::from(step) / 10.0;
            b.touch("touchMove", Some((x, y + dy))).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    // A little, and it springs back.
    slowly(&mut b, -200.0).await;
    let moved = b.look().await["moved"].as_f64().unwrap();
    assert!((moved + 170.0 / 882.0).abs() < 0.03, "{moved}");
    assert_eq!(
        b.look().await["beside"],
        true,
        "the picture of the next one"
    );
    b.picture("finger").await;
    b.touch("touchEnd", None).await;
    b.until("__carlinkFull.look().moved === 0").await;
    b.stays_for(1).await;
    b.picture_alone().await;
    // There is none before the first: it gives way a little.
    slowly(&mut b, 200.0).await;
    let moved = b.look().await["moved"].as_f64().unwrap();
    assert!(moved > 0.02 && moved < 0.1, "{moved}");
    b.touch("touchEnd", None).await;
    b.until("__carlinkFull.look().moved === 0").await;
    // Far enough, slowly.
    slowly(&mut b, -400.0).await;
    b.touch("touchEnd", None).await;
    b.is_there("b").await;
    b.picture_alone().await;
    // Taken hold of again while it springs back: it stays with the finger.
    slowly(&mut b, 200.0).await;
    b.touch("touchEnd", None).await;
    b.touch("touchStart", Some((x, y))).await;
    let held = b.look().await["moved"].as_f64().unwrap();
    assert!(held > 0.0, "{held}");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(b.look().await["moved"].as_f64().unwrap(), held);
    b.touch("touchEnd", None).await;
    b.until("__carlinkFull.look().moved === 0").await;
    b.tap(x, y).await;
    b.until("!v.paused").await;
    // Let go of by the system: nothing happens.
    slowly(&mut b, -400.0).await;
    b.touch("touchCancel", None).await;
    b.until("__carlinkFull.look().moved === 0").await;
    b.stays_for(1).await;
    // Fast, and with only one step between.
    b.touch("touchStart", Some((x, y))).await;
    b.touch("touchMove", Some((x, y - 130.0))).await;
    b.touch("touchEnd", None).await;
    b.is_there("c").await;
    b.picture_alone().await;
    assert_eq!(b.js("window.went.join()").await, "a,b,c");
    assert_eq!(b.js("v.style.transform").await, "", "no trace");
    // In the middle of a movement the full screen ends.
    slowly(&mut b, 100.0).await;
    VideoPlayer::set_fullscreen(b.player.as_ref(), false)
        .await
        .unwrap();
    assert_eq!(b.js("v.style.transform").await, "");
    b.touch("touchEnd", None).await;
    b.end().await;
}

#[tokio::test]
async fn a_short_that_was_left_stays_silent() {
    let Some(mut b) = Bench::shorts("&fast&many").await else {
        return;
    };
    b.player.set_shorts_autoplay(true);
    b.status().await;
    b.is_there("b").await;
    b.until("!v.paused").await;
    b.stays_for(1).await;
    let others = "[...document.querySelectorAll('video')].filter(o => o !== v)";
    assert_eq!(b.js(&format!("{others}.length")).await, 1);
    assert_eq!(b.js(&format!("{others}.every(o => o.paused)")).await, true);
    b.end().await;
}

#[tokio::test]
async fn a_slow_site_is_not_asked_twice() {
    let Some(program) = browser() else { return };
    let mut b = Bench::start(program, "/shorts/a?by=button&late").await;
    // Its button and its key both work.
    b.js(
        "document.addEventListener('keydown', e => { if (e.key === 'ArrowDown') { go(at + 1); } }); \
         true",
    )
    .await;
    b.fill().await;
    VideoPlayer::next(b.player.as_ref()).await.unwrap();
    b.is_there("b").await;
    b.stays_for(3).await;
    assert_eq!(b.js("window.went.join()").await, "a,b");
    b.end().await;
}

#[tokio::test]
async fn an_advertisement_or_a_dead_short_does_not_stop_the_others() {
    for what in ["dead", "ad"] {
        let Some(mut b) = Bench::shorts(&format!("&fast&{what}=b")).await else {
            return;
        };
        b.player.set_shorts_autoplay(true);
        b.status().await;
        b.fill().await;
        b.until("window.went.join() === 'a,b'").await;
        // It gets its time, and no more.
        b.stays_for(6).await;
        for _ in 0..3 {
            if b.js("window.went.length").await == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        assert_eq!(b.js("window.went.join()").await, "a,b,c", "{what}");
        b.is_there("c").await;
        b.picture_alone().await;
        b.end().await;
    }
}

#[tokio::test]
async fn a_site_that_goes_on_by_itself_is_not_helped() {
    let Some(mut b) = Bench::shorts("&fast&own").await else {
        return;
    };
    b.player.set_shorts_autoplay(true);
    b.status().await;
    b.fill().await;
    b.is_there("b").await;
    b.is_there("c").await;
    assert_eq!(b.js("window.went.join()").await, "a,b,c");
    b.end().await;
}

#[tokio::test]
async fn a_call_that_comes_between_two_shorts_is_not_disturbed() {
    // With one player for all, and with one for each.
    for more in ["&fast&slow", "&fast&slow&many"] {
        let Some(mut b) = Bench::shorts(more).await else {
            return;
        };
        b.player.set_shorts_autoplay(true);
        b.status().await;
        b.is_there("b").await;
        // The next one is on its way. Nothing plays yet, but that is no silence to rely on.
        assert_eq!(b.js("v.paused").await, true);
        assert!(b.status().await.playing);
        b.player.pause().await.unwrap();
        b.until("v.readyState === 4").await;
        b.stays_for(3).await;
        assert_eq!(b.js("v.paused").await, true);
        assert!(!b.status().await.playing);
        // Afterwards it goes on.
        b.player.resume().await.unwrap();
        b.until("!v.paused").await;
        assert_eq!(b.js("window.went.join()").await, "a,b", "{more}");
        b.is_there("c").await;
        b.end().await;
    }
}
