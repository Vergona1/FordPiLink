//! Test doubles shared by the unit tests of this crate. Not compiled into the
//! service.

use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::ServiceError;
use carlink_core::config::Config;
use carlink_core::event::EventBus;
use carlink_core::nav::{GeoPoint, NavApp};
use carlink_core::vehicle::VehicleBus;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

use crate::app_link::LinkToken;
use crate::geocode::{self, GeocoderChain};
use crate::navigation::NavigationService;
use crate::router::DestinationRouter;
use crate::waydroid::{AndroidHost, AndroidKey, CompanionStart};

/// A launcher without a screen.
pub struct NoLauncher;

#[async_trait]
impl carlink_core::services::AppLauncher for NoLauncher {
    async fn launch(&self, _: carlink_core::apps::AppId) -> carlink_core::ServiceResult<()> {
        Ok(())
    }

    async fn close(&self, _: carlink_core::apps::AppId) -> carlink_core::ServiceResult<()> {
        Ok(())
    }

    async fn go_home(&self) -> carlink_core::ServiceResult<()> {
        Ok(())
    }

    async fn foreground(&self) -> carlink_core::ServiceResult<carlink_core::apps::AppId> {
        Ok(carlink_core::apps::AppId::Home)
    }

    async fn list(&self) -> carlink_core::ServiceResult<Vec<carlink_core::apps::AppInfo>> {
        Ok(Vec::new())
    }
}

/// Records what the container was asked to do; answers with a set result.
#[derive(Debug, Default)]
pub struct RecordingHost {
    ready: bool,
    fail_with: Mutex<Option<ServiceError>>,
    fired: Mutex<Vec<(NavApp, String)>>,
    typed: Mutex<Vec<String>>,
    located: Mutex<Vec<GeoPoint>>,
    companion: bool,
    /// How many more times the app list cannot be read.
    app_list_failures: AtomicUsize,
    companion_starts: Mutex<Vec<Ipv4Addr>>,
    /// The token of each of those starts.
    companion_tokens: Mutex<Vec<Option<String>>>,
    /// Those starts never end.
    companion_hangs: AtomicBool,
    /// The app cannot read other apps.
    companion_is_old: AtomicBool,
    /// How often the link of the app was switched off.
    unlinked: AtomicUsize,
    /// Each time the right to read notifications was given or taken away.
    turn_rights: Mutex<Vec<bool>>,
    /// How many more times that fails.
    pub turn_failures: AtomicUsize,
    /// How many more starts of the app fail.
    companion_failures: AtomicUsize,
    /// Apps do not open yet: Android starts.
    launches_wait: AtomicBool,
    /// The Spotify app plays.
    pub music_plays: AtomicBool,
    /// How many more times it cannot be paused.
    pub pause_failures: AtomicUsize,
    /// How many more times it gets no play key.
    pub play_failures: AtomicUsize,
    /// Apps that were opened and stopped, in order.
    steps: Mutex<Vec<String>>,
}

impl RecordingHost {
    /// A container that is up and accepts every intent.
    pub fn ready() -> Self {
        Self {
            ready: true,
            ..Self::default()
        }
    }

    /// A container that is up and has our location app.
    pub fn with_companion() -> Self {
        Self {
            companion: true,
            ..Self::ready()
        }
    }

    /// Makes the next `times` looks at the app list fail.
    pub fn fail_app_list(&self, times: usize) {
        self.app_list_failures.store(times, Ordering::SeqCst);
    }

    /// The calls that start our location app hang from now on.
    pub fn hang_companion(&self) {
        self.companion_hangs.store(true, Ordering::SeqCst);
    }

    /// Makes the next `times` starts of our location app fail.
    pub fn fail_companion(&self, times: usize) {
        self.companion_failures.store(times, Ordering::SeqCst);
    }

    /// Apps wait for Android, or open from now on.
    pub fn hold_launches(&self, wait: bool) {
        self.launches_wait.store(wait, Ordering::SeqCst);
    }

    /// Our location app is of a version without a link.
    pub fn old_companion(&self) {
        self.companion_is_old.store(true, Ordering::SeqCst);
    }

    /// How often the link of our location app was switched off.
    pub fn unlinked(&self) -> usize {
        self.unlinked.load(Ordering::SeqCst)
    }

    /// Each try to give (`true`) or take away the right to read notifications.
    pub fn turn_rights(&self) -> Vec<bool> {
        self.turn_rights
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Feed addresses the location app was started with, in order.
    pub fn companion_starts(&self) -> Vec<Ipv4Addr> {
        self.companion_starts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// The link token of each start, in order.
    pub fn companion_tokens(&self) -> Vec<Option<String>> {
        self.companion_tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// A container that is not up and refuses intents with `error`.
    pub fn failing(error: ServiceError) -> Self {
        Self {
            ready: false,
            fail_with: Mutex::new(Some(error)),
            ..Self::default()
        }
    }

    /// Intents accepted so far, in order.
    pub fn fired(&self) -> Vec<(NavApp, String)> {
        self.fired.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// What was opened, stopped and started anew so far, in order.
    pub fn steps(&self) -> Vec<String> {
        self.steps.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn step(&self, step: String) {
        self.steps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(step);
    }

    /// Mock GPS fixes received so far, in order.
    pub fn located(&self) -> Vec<GeoPoint> {
        self.located
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Text typed so far, in order.
    pub fn typed(&self) -> Vec<String> {
        self.typed.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

#[async_trait]
impl AndroidHost for RecordingHost {
    async fn is_ready(&self) -> bool {
        self.ready
    }

    async fn launch(&self, package: &str) -> Result<(), ServiceError> {
        while self.launches_wait.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        self.step(format!("launch {package}"));
        Ok(())
    }

    async fn force_stop(&self, package: &str) -> Result<(), ServiceError> {
        self.step(format!("stop {package}"));
        Ok(())
    }

    fn restart(&self) -> Result<(), ServiceError> {
        self.step("restart".into());
        Ok(())
    }

    async fn fire_intent(&self, app: NavApp, uri_text: &str) -> Result<(), ServiceError> {
        if let Some(e) = self
            .fail_with
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Err(e);
        }
        self.fired
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((app, uri_text.to_string()));
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<(), ServiceError> {
        self.typed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(text.to_string());
        Ok(())
    }

    async fn press(&self, _: AndroidKey) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn set_location(&self, point: GeoPoint, _: f64) -> Result<String, ServiceError> {
        self.located
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(point);
        Ok("ok".into())
    }

    async fn play_music(&self) -> Result<bool, ServiceError> {
        let left = self.play_failures.load(Ordering::SeqCst);
        if left > 0 {
            self.play_failures.store(left - 1, Ordering::SeqCst);
            return if left == 1 {
                Ok(false)
            } else {
                Err(ServiceError::unavailable("Android is busy"))
            };
        }
        self.music_plays.store(true, Ordering::SeqCst);
        Ok(true)
    }

    async fn pause_music(&self) -> Result<bool, ServiceError> {
        if self.pause_failures.load(Ordering::SeqCst) > 0 {
            self.pause_failures.fetch_sub(1, Ordering::SeqCst);
            return Err(ServiceError::unavailable("Android is busy"));
        }
        Ok(self.music_plays.swap(false, Ordering::SeqCst))
    }

    async fn companion_installed(&self) -> Result<bool, ServiceError> {
        if self.app_list_failures.load(Ordering::SeqCst) > 0 {
            self.app_list_failures.fetch_sub(1, Ordering::SeqCst);
            return Err(ServiceError::unavailable("Android is starting"));
        }
        Ok(self.companion)
    }

    async fn start_companion(
        &self,
        feed: Ipv4Addr,
        token: Option<&LinkToken>,
    ) -> Result<CompanionStart, ServiceError> {
        self.companion_tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(token.map(|t| t.reveal().to_owned()));
        self.companion_starts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(feed);
        if self.companion_hangs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.companion_failures.load(Ordering::SeqCst) > 0 {
            self.companion_failures.fetch_sub(1, Ordering::SeqCst);
            return Err(ServiceError::unavailable("Android is starting"));
        }
        Ok(if self.companion_is_old.load(Ordering::SeqCst) {
            CompanionStart::NoScreenService
        } else {
            CompanionStart::Started
        })
    }

    async fn unlink_companion(&self) -> Result<(), ServiceError> {
        self.unlinked.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn allow_turns(&self, on: bool) -> Result<bool, ServiceError> {
        self.turn_rights
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(on);
        if self.turn_failures.load(Ordering::SeqCst) > 0 {
            self.turn_failures.fetch_sub(1, Ordering::SeqCst);
            return Err(ServiceError::unavailable("Android is starting"));
        }
        Ok(!self.companion_is_old.load(Ordering::SeqCst))
    }
}

/// Configuration with recents in `dir` and no outbound link expansion.
pub fn config_in(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.nav.recents_path = dir.join("recents.json");
    cfg.nav.link_expansion.enabled = false;
    cfg
}

/// A router over a fresh navigation service and the given host.
pub fn router_for(dir: &Path, host: Arc<RecordingHost>) -> DestinationRouter {
    let cfg = Arc::new(config_in(dir));
    let events = EventBus::new(64);
    let geo = Arc::new(GeocoderChain::new(Vec::new(), 3));
    let nav = Arc::new(NavigationService::new(
        cfg.clone(),
        VehicleBus::new(5_000),
        events.clone(),
        host.clone(),
        geo,
        None,
    ));
    let client = geocode::build_client(Duration::from_secs(1)).unwrap_or_default();
    DestinationRouter::new(cfg, nav, events, host, client)
}

/// Answers one DevTools command: `(method, params) -> result`. A result with
/// an `error` member is sent as a protocol error.
pub type BrowserReply = Box<dyn Fn(&str, &Value) -> Value + Send + Sync>;

#[derive(Default)]
struct BrowserLog {
    calls: Mutex<Vec<(String, Value)>>,
    connections: AtomicUsize,
}

/// A DevTools endpoint on loopback: one page target, scripted answers.
pub struct FakeBrowser {
    port: u16,
    log: Arc<BrowserLog>,
    events: broadcast::Sender<Option<String>>,
}

impl FakeBrowser {
    /// Starts the endpoint; `reply` gives the `result` of every command.
    pub async fn start(reply: BrowserReply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(BrowserLog::default());
        let (events, _) = broadcast::channel(16);
        let (task_log, task_events) = (log.clone(), events.clone());
        let reply: Arc<BrowserReply> = Arc::new(reply);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let events = task_events.subscribe();
                tokio::spawn(Self::connection(
                    stream,
                    port,
                    reply.clone(),
                    task_log.clone(),
                    events,
                ));
            }
        });
        Self { port, log, events }
    }

    async fn connection(
        mut stream: TcpStream,
        port: u16,
        reply: Arc<BrowserReply>,
        log: Arc<BrowserLog>,
        mut events: broadcast::Receiver<Option<String>>,
    ) {
        let mut head = [0u8; 16];
        let n = stream.peek(&mut head).await.unwrap_or(0);
        if head[..n].starts_with(b"GET /json") {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let mut body = json!({"type": "page", "url": "about:blank",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/P1")});
            if !head[..n].starts_with(b"GET /json/versio") {
                body = json!([body]);
            }
            let body = body.to_string();
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
            let _ = stream.shutdown().await;
            return;
        }
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        log.connections.fetch_add(1, Ordering::SeqCst);
        loop {
            let text = tokio::select! {
                event = events.recv() => match event {
                    Ok(Some(text)) => text,
                    _ => return,
                },
                frame = ws.next() => {
                    let Some(Ok(Message::Text(body))) = frame else {
                        return;
                    };
                    let v: Value = serde_json::from_str(body.as_ref()).unwrap();
                    let method = v["method"].as_str().unwrap().to_string();
                    log.calls.lock().unwrap().push((method.clone(), v["params"].clone()));
                    let result = reply(&method, &v["params"]);
                    match result.get("error") {
                        Some(error) => json!({"id": v["id"], "error": error}),
                        None => json!({"id": v["id"], "result": result}),
                    }
                    .to_string()
                }
            };
            if ws.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
    }

    /// The DevTools port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Commands received so far, in order.
    pub fn calls(&self) -> Vec<(String, Value)> {
        self.log.calls.lock().unwrap().clone()
    }

    /// Page sessions opened so far.
    pub fn connections(&self) -> usize {
        self.log.connections.load(Ordering::SeqCst)
    }

    /// Sends an event to every open page session.
    pub fn emit(&self, method: &str, params: Value) {
        let text = json!({"method": method, "params": params}).to_string();
        let _ = self.events.send(Some(text));
    }

    /// Cuts every page session, as a crashed browser does.
    pub fn drop_connections(&self) {
        let _ = self.events.send(None);
    }

    /// Waits until a command that satisfies `wanted` arrived.
    pub async fn wait_for(&self, wanted: impl Fn(&str, &Value) -> bool) -> Value {
        for _ in 0..500 {
            if let Some((_, p)) = self.calls().into_iter().find(|(m, p)| wanted(m, p)) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "the browser did not get the command; it got {:?}",
            self.calls()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn double_records_calls_and_fails_on_demand() {
        let host = RecordingHost::ready();
        host.type_text("hello").await.unwrap();
        host.set_location(GeoPoint::new(30.0, -97.0), 5.0)
            .await
            .unwrap();
        assert_eq!(host.typed(), vec!["hello".to_string()]);
        assert_eq!(host.located().len(), 1);

        let failing = RecordingHost::failing(ServiceError::unavailable("booting"));
        assert!(
            failing
                .fire_intent(NavApp::Waze, "waze://?ll=1,2")
                .await
                .is_err()
        );
        assert!(failing.fired().is_empty());
    }
}
