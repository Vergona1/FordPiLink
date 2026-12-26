//! The account window with a fake browser, and its page script in Node.js.

use carlink_core::ShutdownHandle;

use super::*;
use crate::testkit::FakeBrowser;

const HOME: &str = "https://starlink.com/account";

fn window(dir: &Path, events: &EventBus) -> AccountWindow {
    let cfg = StarlinkConfig {
        profile_dir: dir.join("chromium-starlink"),
        ..StarlinkConfig::default()
    };
    let browser = YouTubeConfig {
        chromium_command: "carlink-test-no-such-browser".into(),
        ..YouTubeConfig::default()
    };
    AccountWindow::new(cfg, browser, ChildEnv::inherit(), events.clone())
}

/// The window as if `browser` had been started for it.
async fn opened(dir: &Path, events: &EventBus, browser: &FakeBrowser) -> AccountWindow {
    let w = window(dir, events);
    put(&w, browser).await;
    w
}

async fn put(w: &AccountWindow, browser: &FakeBrowser) {
    let home = checked_home(HOME).unwrap();
    let attached = attach(browser.port(), &home, true).await.unwrap();
    *w.window.lock().await = Some(w.guarded(None, browser.port(), &home, attached));
}

fn reply(method: &str, _: &Value) -> Value {
    match method {
        "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "F1"}}}),
        _ => json!({}),
    }
}

fn paused(id: &str, frame: &str, method: &str, url: &str) -> Value {
    json!({"requestId": id, "frameId": frame, "request": {"url": url, "method": method}})
}

fn toasts(news: &mut Receiver<CoreEvent>) -> Vec<String> {
    std::iter::from_fn(|| news.try_recv().ok())
        .filter_map(|e| match e {
            CoreEvent::Toast { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

#[test]
fn only_a_starlink_page_is_the_start_page() {
    assert!(checked_home(HOME).is_ok());
    for bad in [
        "http://starlink.com/account",
        "https://starlink.com.evil.example/account",
        "https://notstarlink.com/",
        "https://starlink.com:8443/",
        "file:///etc/passwd",
        "",
    ] {
        assert!(checked_home(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_window_stays_with_starlink_and_what_a_payment_needs() {
    use Verdict::{Go, Stop};
    let mut fence = Fence {
        frame: "F1".into(),
        paying: false,
    };
    for (url, method, frame, verdict) in [
        (HOME, "GET", "F1", Go),
        ("https://www.starlink.com/auth/login", "GET", "F1", Go),
        ("https://support.starlink.com/", "GET", "F1", Go),
        ("https://www.example.com/", "GET", "F1", Stop),
        ("https://twitter.com/starlink", "GET", "F1", Stop),
        ("http://starlink.com/", "GET", "F1", Stop),
        ("chrome://settings", "GET", "F1", Stop),
        ("https://www.example.com/captcha", "GET", "SUB", Go),
        ("file:///etc/passwd", "GET", "SUB", Stop),
        // Through a payment and the bank behind it, and back.
        ("https://hooks.stripe.com/3d", "GET", "F1", Go),
        ("https://bank.example/check", "GET", "F1", Go),
        ("http://bank.example/", "GET", "F1", Stop),
        (HOME, "GET", "F1", Go),
        ("https://bank.example/", "GET", "F1", Stop),
        ("https://bank.example/check", "POST", "F1", Go),
        ("https://bank.example/done", "GET", "F1", Go),
    ] {
        assert_eq!(fence.decide(url, method, Some(frame)), verdict, "{url}");
    }
}

#[tokio::test]
async fn the_command_line_and_the_profile_are_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let w = window(dir.path(), &EventBus::new(8));
    let port = free_port().unwrap();
    let home = checked_home(HOME).unwrap();
    let args = account_args(&w.cfg, &w.browser, &home, port);
    let has = |wanted: &str| args.iter().any(|a| a == wanted);
    assert!(has(&format!("--app={HOME}")) && has("--force-dark-mode"));
    assert!(has("--password-store=basic") && has("--mute-audio"));
    assert!(has("--restore-last-session"), "the sign-in outlives it");
    assert!(has("--force-device-scale-factor=1.50") && port != 0);
    let youtube = crate::youtube::chromium_args(&w.browser);
    let profile = |args: &[String]| {
        let of = args.iter().find(|a| a.starts_with("--user-data-dir="));
        of.cloned().unwrap()
    };
    assert_ne!(profile(&args), profile(&youtube));

    // Passwords are not offered to be saved. What the browser changed stays.
    prepare_profile(&w.cfg.profile_dir).await.unwrap();
    let file = w.cfg.profile_dir.join("Default/Preferences");
    let first: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(first["credentials_enable_service"], false);
    std::fs::write(&file, "{}").unwrap();
    prepare_profile(&w.cfg.profile_dir).await.unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"{}");
}

#[tokio::test]
async fn the_page_is_opened_behind_the_guard() {
    let dir = tempfile::tempdir().unwrap();
    let events = EventBus::new(64);
    let mut news = events.subscribe();
    let browser = FakeBrowser::start(Box::new(reply)).await;
    let w = opened(dir.path(), &events, &browser).await;
    assert!(w.is_open());
    browser.wait_for(|m, _| m == "Page.navigate").await;
    let calls = browser.calls();
    let at = |m: &str| calls.iter().position(|(x, _)| x == m).unwrap();
    for first in [
        "Fetch.enable",
        "Emulation.setEmulatedMedia",
        "Page.addScriptToEvaluateOnNewDocument",
        "Target.setDiscoverTargets",
    ] {
        assert!(at(first) < at("Page.navigate"), "{first}");
    }
    assert!(at("Page.enable") < at("Page.addScriptToEvaluateOnNewDocument"));
    let script = &calls[at("Page.addScriptToEvaluateOnNewDocument")].1["source"];
    assert!(!script.as_str().unwrap().contains("__CARLINK"));

    browser.emit("Fetch.requestPaused", paused("R1", "F1", "GET", HOME));
    let foreign = paused("R2", "F1", "GET", "https://www.example.com/");
    browser.emit("Fetch.requestPaused", foreign);
    let of = |id: &'static str| browser.wait_for(move |_, p| p["requestId"] == id);
    assert!(of("R1").await.get("errorReason").is_none());
    // A blocked link leaves the page in place, and the driver is told.
    assert_eq!(of("R2").await["errorReason"], "Aborted");
    let said = toasts(&mut news);
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("another website") && !said[0].contains("example"));

    // An old address of Starlink goes on over https.
    let old = paused("R3", "F1", "GET", "http://www.starlink.com/a?b=1");
    browser.emit("Fetch.requestPaused", old);
    let safe = of("R3").await;
    assert_eq!(safe["responseCode"], 307);
    let to = &safe["responseHeaders"][0]["value"];
    assert_eq!(to, "https://www.starlink.com/a?b=1");
    let foreign = paused("R4", "F1", "GET", "http://starlink.com.evil.example/");
    browser.emit("Fetch.requestPaused", foreign);
    assert_eq!(of("R4").await["errorReason"], "Aborted");

    // Only the first page forgets what was before it.
    for frame in ["SUB", "F1", "F1"] {
        browser.emit("Page.frameNavigated", json!({"frame": {"id": frame}}));
    }
    for id in ["P1", "P2"] {
        let info = json!({"targetInfo": {"targetId": id, "type": "page"}});
        browser.emit("Target.targetCreated", info);
    }
    let closed = browser.wait_for(|m, _| m == "Target.closeTarget").await;
    assert_eq!(closed["targetId"], "P2");
    let calls = browser.calls();
    let resets = calls
        .iter()
        .filter(|(m, _)| m == "Page.resetNavigationHistory");
    assert_eq!(resets.count(), 1);
}

#[tokio::test]
async fn a_page_that_cannot_load_is_calm_and_comes_back_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let events = EventBus::new(64);
    let browser = FakeBrowser::start(Box::new(reply)).await;
    let w = opened(dir.path(), &events, &browser).await;
    let fail = |id: &str, method: &str, url: &str, reason: &str| {
        let mut p = paused(id, "F1", method, url);
        p["responseErrorReason"] = reason.into();
        browser.emit("Fetch.requestPaused", p);
    };
    // Another link was tapped while it loaded: nothing to show.
    fail("R0", "GET", HOME, "Aborted");
    let of = |id: &'static str| browser.wait_for(move |_, p| p["requestId"] == id);
    assert!(of("R0").await.get("body").is_none());
    let bills = "https://starlink.com/account/bills?a=\"1";
    fail("R1", "GET", bills, "InternetDisconnected");
    let shown = of("R1").await;
    let page = base64::engine::general_purpose::STANDARD
        .decode(shown["body"].as_str().unwrap())
        .unwrap();
    let page = String::from_utf8(page).unwrap();
    assert!(page.contains("cannot be reached") && !page.contains("__CARLINK"));
    assert!(!page.contains("a=\"1"), "the address stays in its quotes");
    // Back does not go through pages that do not load either.
    assert!(!w.back().await.unwrap());

    let navigations = || {
        let calls = browser.calls().into_iter();
        let urls = calls.filter(|(m, _)| m == "Page.navigate");
        urls.map(|(_, p)| p["url"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(navigations(), [HOME]);
    events.publish(CoreEvent::InternetBack);
    browser
        .wait_for(|m, p| m == "Page.navigate" && p["url"] == bills)
        .await;
    // A form is not sent twice.
    fail("R2", "POST", bills, "ConnectionReset");
    of("R2").await;
    events.publish(CoreEvent::InternetBack);
    while navigations().len() < 3 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(navigations(), [HOME, bills, HOME]);
    // It is there: nothing is loaded again.
    let mut there = paused("R3", "F1", "GET", HOME);
    there["responseStatusCode"] = 200.into();
    browser.emit("Fetch.requestPaused", there);
    of("R3").await;
    events.publish(CoreEvent::InternetBack);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(navigations().len(), 3);
}

/// A browser with two pages in its history, `here` in front.
fn with_history(here: &'static str) -> crate::testkit::BrowserReply {
    Box::new(move |method, params| match method {
        "Page.getNavigationHistory" => json!({"currentIndex": 1, "entries": [
            {"id": 11, "url": HOME}, {"id": 12, "url": here}]}),
        "Runtime.evaluate" => json!({"result": {"value": null}}),
        _ => reply(method, params),
    })
}

#[tokio::test]
async fn back_goes_one_page_back_and_never_in_circles() {
    let dir = tempfile::tempdir().unwrap();
    let events = EventBus::new(64);
    let w = window(dir.path(), &events);
    assert!(!w.back().await.unwrap(), "nothing is open");
    let browser = FakeBrowser::start(with_history("https://starlink.com/auth/login")).await;
    let w = opened(dir.path(), &events, &browser).await;
    assert!(w.back().await.unwrap());
    let went = browser
        .wait_for(|m, _| m == "Page.navigateToHistoryEntry")
        .await;
    assert_eq!(went["entryId"], 11);
    // The first page sent the browser on to the same page again.
    assert!(!w.back().await.unwrap());

    // A question is answered with no, and the page stays.
    let ask = |kind: &str| json!({"type": kind, "message": "Sure?"});
    browser.emit("Page.javascriptDialogOpening", ask("confirm"));
    while !lock(&w.window.lock().await.as_ref().unwrap().view).asks {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(w.field().await.unwrap(), None);
    assert!(w.back().await.unwrap());
    let answer = browser
        .wait_for(|m, _| m == "Page.handleJavaScriptDialog")
        .await;
    assert_eq!(answer["accept"], false);
    // A message does not hold up anything.
    let mut news = events.subscribe();
    browser.emit("Page.javascriptDialogOpening", ask("alert"));
    browser
        .wait_for(|m, p| m == "Page.handleJavaScriptDialog" && p["accept"] == true)
        .await;
    assert_eq!(toasts(&mut news), ["Sure?"]);
}

#[tokio::test]
async fn a_password_and_a_card_are_typed_by_the_browser_only() {
    let dir = tempfile::tempdir().unwrap();
    let events = EventBus::new(64);
    // First a password field, then the frame of a payment.
    for framed in [false, true] {
        let browser = FakeBrowser::start(Box::new(move |method, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            let value = if script.contains("const frame") {
                json!({"secret": true, "text": ""})
            } else if script.starts_with("document.activeElement !== null") {
                json!(framed)
            } else if framed || script.contains("getRootNode") {
                json!(null)
            } else if script.contains("return report()") {
                json!({"secret": true, "text": ""})
            } else {
                json!("line")
            };
            match method {
                "Runtime.evaluate" => json!({"result": {"value": value}}),
                _ => reply(method, params),
            }
        }))
        .await;
        let w = opened(dir.path(), &events, &browser).await;
        assert!(w.field().await.unwrap().unwrap().secret);
        w.type_text("hunter2").await.unwrap();
        w.leave_field().await.unwrap();
        let calls = browser.calls();
        let holding: Vec<_> = calls
            .iter()
            .filter(|(_, p)| p.to_string().contains("hunter2"))
            .collect();
        assert_eq!(holding.len(), 1, "the text is in no script");
        assert_eq!(holding[0].0, "Input.insertText");
        let enter = calls.iter().any(|(_, p)| p["key"] == "Enter");
        assert_eq!(enter, !framed, "only its own button sends a payment off");
        assert!(!format!("{w:?}").contains("hunter2"));
    }
}

#[tokio::test]
async fn an_unused_window_closes_and_a_lost_one_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let events = EventBus::new(64);
    let browser = FakeBrowser::start(Box::new(reply)).await;
    let mut w = opened(dir.path(), &events, &browser).await;
    w.cfg.close_after_min = 1;
    let w = Arc::new(w);
    let mut news = events.subscribe();
    let (stop, shutdown) = ShutdownHandle::new();
    let task = tokio::spawn(w.clone().run(events.subscribe(), shutdown));
    let front = async |app| {
        events.publish(CoreEvent::Foreground(app));
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    front(AppId::StarlinkAccount).await;
    browser.drop_connections();
    let page = async { while news.recv().await != Ok(CoreEvent::Foreground(AppId::Starlink)) {} };
    let page = tokio::time::timeout(Duration::from_secs(5), page).await;
    page.unwrap();
    assert!(!w.is_open());

    // Another one, behind an app: it closes after its time, and not before.
    put(&w, &browser).await;
    front(AppId::StarlinkAccount).await;
    front(AppId::YouTube).await;
    let closed = || browser.calls().iter().any(|(m, _)| m == "Browser.close");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(50)).await;
    tokio::time::resume();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(w.is_open() && !closed());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
    // Asked to end, so that its cookies are written down.
    browser.wait_for(|m, _| m == "Browser.close").await;
    let mut open = w.open.subscribe();
    let gone = tokio::time::timeout(Duration::from_secs(5), open.wait_for(|o| !*o)).await;
    assert!(gone.is_ok());
    stop.trigger();
    task.await.unwrap();
}

#[tokio::test]
async fn a_browser_is_asked_to_end_also_when_another_tap_comes() {
    let dir = tempfile::tempdir().unwrap();
    let browser = FakeBrowser::start(Box::new(reply)).await;
    let w = opened(dir.path(), &EventBus::new(8), &browser).await;
    {
        // "Restart" has begun, and the driver taps Home.
        tokio::select! {
            biased;
            () = w.close() => panic!("the browser takes a while"),
            () = std::future::ready(()) => {}
        }
    }
    let asked = browser.wait_for(|m, _| m == "Browser.close");
    let asked = tokio::time::timeout(Duration::from_secs(5), asked).await;
    assert!(asked.is_ok());
    let mut open = w.open.subscribe();
    let gone = tokio::time::timeout(Duration::from_secs(5), open.wait_for(|o| !*o)).await;
    assert!(gone.is_ok());
    assert!(w.window.lock().await.is_none());
}

#[tokio::test]
async fn without_a_browser_or_turned_off_it_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = window(dir.path(), &EventBus::new(8));
    assert!(w.show().await.is_err());
    assert!(!w.is_open());
    w.close().await;
    w.cfg.enabled = false;
    let off = w.show().await.unwrap_err();
    assert!(matches!(off, ServiceError::Unavailable(_)));
}

/// Runs the page script where Node.js is installed.
#[test]
fn what_wants_a_new_window_opens_here() {
    let script = PAGE_JS.replace("__CARLINK_HOME__", &json!(HOME).to_string());
    let whole = include_str!("page_test.js").replace("__SCRIPT__", &script);
    match std::process::Command::new("node")
        .args(["-e", &whole])
        .output()
    {
        Ok(out) => assert!(
            out.status.success() && out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(_) => eprintln!("skipped: Node.js is not installed"),
    }
}

/// Holds the window code against a real browser: `CARLINK_BROWSER` is its DevTools port,
/// and it shows a page of `starlink.com` that a server on this machine gives it.
/// `docs/STARLINK.md` has the steps. Nothing is sent to the internet.
#[tokio::test]
#[ignore = "needs a browser and a server that stands in for the site"]
async fn a_real_browser_does_what_the_fake_one_does() {
    let port: u16 = std::env::var("CARLINK_BROWSER").unwrap().parse().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let events = EventBus::new(256);
    let mut news = events.subscribe();
    let w = window(dir.path(), &events);
    let home = checked_home(HOME).unwrap();
    let attached = attach(port, &home, true).await.unwrap();
    let mut look = CdpSocket::connect(&attached.page).await.unwrap();
    *w.window.lock().await = Some(w.guarded(None, port, &home, attached));
    let mut see = async |script: &str| look.evaluate(script, COMMAND_BUDGET).await.unwrap();
    let calm = async || tokio::time::sleep(Duration::from_millis(900)).await;
    calm().await;
    assert_eq!(see("document.title").await, "Account");
    assert_eq!(
        see("matchMedia('(prefers-color-scheme: dark)').matches").await,
        true
    );
    assert_eq!(
        see("document.documentElement.lastChild.tagName").await,
        "DIV"
    );
    let high = "document.querySelector('button').getBoundingClientRect().height >= 44";
    assert_eq!(see(high).await, true);
    assert!(!w.back().await.unwrap(), "the first page is the first one");

    // A link that wants a new window, and back.
    see("document.querySelector('#bills').click()").await;
    calm().await;
    assert_eq!(see("document.title").await, "Bills");
    see("window.open('/account/plan')").await;
    calm().await;
    assert_eq!(see("document.title").await, "Plan");
    assert!(w.back().await.unwrap());
    calm().await;
    assert_eq!(see("document.title").await, "Bills");
    see("location.assign('http://starlink.com/account/old')").await;
    calm().await;
    assert_eq!(
        see("location.href").await,
        "https://starlink.com/account/old"
    );
    assert!(w.back().await.unwrap());
    calm().await;
    // Another site does not open, and the page stays.
    toasts(&mut news);
    see("document.querySelector('#other').click()").await;
    calm().await;
    assert_eq!(see("document.title").await, "Bills");
    assert_eq!(toasts(&mut news).len(), 1);

    // Typing, here and in the frame of a payment.
    see("document.querySelector('#mail').focus()").await;
    assert!(!w.field().await.unwrap().unwrap().secret);
    w.type_text("me@example.com").await.unwrap();
    assert_eq!(
        see("document.querySelector('#mail').value").await,
        "me@example.com"
    );
    // A code in boxes, on a page that goes on by itself and sends after the last one.
    see("document.querySelector('.box').focus()").await;
    assert!(w.field().await.unwrap().unwrap().secret);
    w.type_text("123456").await.unwrap();
    assert_eq!(see("window.codes.join()").await, "123456");
    see("document.querySelector('iframe').contentWindow.postMessage('focus', '*')").await;
    see("document.querySelector('iframe').focus()").await;
    calm().await;
    assert!(w.field().await.unwrap().unwrap().secret);
    w.type_text("4242").await.unwrap();
    calm().await;
    assert_eq!(see("window.framed").await, "4242");
    assert_eq!(w.field().await.unwrap(), None);

    // A question, and a message.
    see("setTimeout(() => { window.sure = confirm('Sure?'); }, 0)").await;
    calm().await;
    assert!(w.back().await.unwrap());
    calm().await;
    assert_eq!(see("window.sure").await, false);
    toasts(&mut news);
    see("setTimeout(() => { alert('Hello'); window.told = true; }, 0)").await;
    calm().await;
    assert_eq!(see("window.told").await, true);
    assert_eq!(toasts(&mut news), ["Hello"]);

    // A page that does not load, and the way out.
    see("location.assign('https://starlink.com/down')").await;
    calm().await;
    assert_eq!(see("document.querySelector('h1').innerText").await, {
        "Starlink cannot be reached"
    });
    assert!(!w.back().await.unwrap());
    see("location.assign('https://starlink.com/account')").await;
    calm().await;
    assert_eq!(see("document.title").await, "Account");
    w.close().await;
    let mut left = 50;
    while cdp::http_get(port, "/json/version", END_BUDGET)
        .await
        .is_ok()
    {
        left -= 1;
        assert!(left > 0, "it did not end");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
