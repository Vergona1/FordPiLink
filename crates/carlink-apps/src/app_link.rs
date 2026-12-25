//! The link to our app inside Android; implements [`crate::app_screen::AppScreen`].
//!
//! The app (`android/location-helper`) connects to port 2948 on the host's
//! bridge address and proves with a token that it is ours: every app in
//! Android can reach that port. The daemon then sends requests, one JSON
//! object per line, and the app answers each with its `id`:
//!
//! ```text
//! app:    {"hello":1,"token":"<64 hex digits>"}
//! daemon: {"id":7,"app":"com.waze","op":"look"}
//! app:    {"id":7,"ok":{"look":3,"nodes":[...]}}
//! ```
//!
//! With [`Turns`] the app also sends lines of its own, between the answers.
//!
//! One request is on its way at a time, and one connection is used: the newest
//! with the right token. The token is new at each start of the daemon and
//! reaches the app through the root helper (see [`crate::location`]).
//!
//! What the app sends is checked and cleaned here. Screens, texts and the
//! token never reach a log, only kinds, counts and times.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::error::ServiceError;
use carlink_core::nav::NavApp;
use carlink_core::shutdown::Shutdown;
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

use crate::app_screen::{Action, AppScreen, Node, Screen};
use crate::encode::random_bytes;
use crate::location_feed::{Port, Serving, put, serve};
use crate::turns::Turns;

/// The port our app connects to.
pub const LINK_PORT: u16 = 2948;

/// Longest line of the app, bytes.
const MAX_LINE: usize = 512 * 1024;

/// How a line begins that is no answer, see [`crate::turns`].
const NEWS: &[u8] = b"{\"turns\":";

/// Longest first line, bytes.
const MAX_HELLO: usize = 1024;

/// Most elements of one screen.
const MAX_NODES: usize = 3000;

/// Deepest nesting of a screen.
const MAX_DEPTH: usize = 200;

/// Most lines of a guidance notification.
const MAX_GUIDANCE: usize = 32;

/// Longest text of an element or of a guidance line, characters.
const MAX_TEXT: usize = 500;

/// Longest resource or class name, characters.
const MAX_NAME: usize = 200;

/// Farthest edge of an element, px: sums of edges cannot overflow.
const MAX_EDGE: i32 = 100_000;

/// Answers in a row that nobody waits for; more end the connection.
const MAX_STRAYS: u32 = 16;

/// Time limits of the link.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// The first line has to come within this long.
    hello: Duration,
    /// An answer has to come within this long.
    answer: Duration,
    /// Pause before a quiet connection is tested.
    quiet: Duration,
}

const LIMITS: Limits = Limits {
    hello: Duration::from_secs(5),
    answer: Duration::from_secs(3),
    quiet: Duration::from_secs(15),
};

/// What our app proves itself with: 32 random bytes as 64 hex digits.
#[derive(Clone)]
pub struct LinkToken(String);

impl LinkToken {
    fn random() -> Self {
        let bytes = random_bytes::<32>();
        Self(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// `None` unless `text` is exactly 64 hex digits.
    pub fn parse(text: &str) -> Option<Self> {
        (text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Self(text.to_owned()))
    }

    /// The digits. Not for logs or command lines.
    pub fn reveal(&self) -> &str {
        &self.0
    }

    fn is(&self, other: &str) -> bool {
        self.0.as_bytes().ct_eq(other.as_bytes()).into()
    }
}

impl fmt::Debug for LinkToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LinkToken(..)")
    }
}

type Reply = oneshot::Sender<Result<Payload, ServiceError>>;

/// One request on its way to the connection.
struct Request {
    body: Value,
    reply: Reply,
}

/// The connection in use. Dropping it ends the connection.
struct Session {
    serial: u64,
    requests: mpsc::Sender<Request>,
    _alive: oneshot::Sender<Infallible>,
}

/// The daemon's end of the link.
pub struct AppLink {
    token: LinkToken,
    limits: Limits,
    serving: watch::Receiver<Serving>,
    session: Mutex<Option<Session>>,
    /// Held during a request.
    turn: AsyncMutex<()>,
    /// Numbers requests and connections; none is used twice.
    numbers: AtomicU64,
    refusal_logged: AtomicBool,
    /// Who hears of the notifications; without it the app is not asked for them.
    turns: Option<Arc<Turns>>,
}

impl fmt::Debug for AppLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppLink")
            .field("serving", &self.serving())
            .field("connected", &self.is_ready())
            .finish_non_exhaustive()
    }
}

impl AppLink {
    /// Starts the server for the address `lookup` reports (address and netmask
    /// of the bridge, see [`crate::location_feed::bridge_address`]), with a new
    /// token. It stops at shutdown. With `turns` the app is asked for the
    /// notifications of the navigation apps.
    pub fn spawn(
        lookup: impl Fn() -> Option<(Ipv4Addr, Ipv4Addr)> + Send + Sync + 'static,
        port: u16,
        turns: Option<Arc<Turns>>,
        stop: Shutdown,
    ) -> Arc<Self> {
        Self::spawn_with(lookup, port, LIMITS, turns, stop)
    }

    fn spawn_with(
        lookup: impl Fn() -> Option<(Ipv4Addr, Ipv4Addr)> + Send + Sync + 'static,
        port: u16,
        limits: Limits,
        turns: Option<Arc<Turns>>,
        stop: Shutdown,
    ) -> Arc<Self> {
        let (serving_tx, serving) = watch::channel(Serving::Down);
        let link = Arc::new(Self {
            token: LinkToken::random(),
            limits,
            serving,
            session: Mutex::new(None),
            turn: AsyncMutex::new(()),
            numbers: AtomicU64::new(1),
            refusal_logged: AtomicBool::new(false),
            turns,
        });
        let port = Port {
            number: port,
            name: "link to the app in Android",
            taken: "another program has this port; navigation apps cannot be read",
        };
        let server = link.clone();
        let client = move |stream| server.clone().client(stream);
        tokio::spawn(serve(lookup, port, serving_tx, client, stop));
        link
    }

    /// What the app has to prove itself with.
    pub fn token(&self) -> &LinkToken {
        &self.token
    }

    /// The server's state.
    pub fn serving(&self) -> Serving {
        *self.serving.borrow()
    }

    fn session(&self) -> MutexGuard<'_, Option<Session>> {
        self.session.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn number(&self) -> u64 {
        self.numbers.fetch_add(1, Ordering::Relaxed)
    }

    /// Serves one connection until it ends or a newer one takes its place.
    async fn client(self: Arc<Self>, stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let (input, mut output) = stream.into_split();
        let mut lines = Lines::new(input, MAX_HELLO);
        let Ok(Some(hello)) = timeout(self.limits.hello, lines.next()).await else {
            tracing::debug!("a client of the app link did not say hello");
            return;
        };
        if !self.is_ours(&hello) {
            // The app tries again and again with the token of an earlier start.
            if !self.refusal_logged.swap(true, Ordering::Relaxed) {
                tracing::info!("the app link refused a client without the right token");
            }
            return;
        }
        lines.max = MAX_LINE;

        let (requests, mut inbox) = mpsc::channel(1);
        let (alive, mut gone) = oneshot::channel::<Infallible>();
        let serial = self.number();
        // The older connection ends here.
        *self.session() = Some(Session {
            serial,
            requests,
            _alive: alive,
        });
        let _registered = Registered {
            link: &self,
            serial,
        };
        tracing::info!("the app in Android is linked");

        let mut waiting: Option<Waiting> = None;
        if let Some(turns) = &self.turns {
            turns.forget();
            let id = self.number();
            waiting = Some(Waiting {
                id,
                until: Instant::now() + self.limits.answer,
                reply: None,
            });
            let mut ask = turns.wish();
            ask["id"] = json!(id);
            if !put(&mut output, &format!("{ask}\n")).await {
                return;
            }
        }
        let mut test_at = Instant::now() + self.limits.quiet;
        let mut strays = 0;
        loop {
            let wake = waiting.as_ref().map_or(test_at, |w| w.until);
            let (mut body, reply) = tokio::select! {
                _ = &mut gone => return,
                line = lines.next() => {
                    let Some(line) = line else { return };
                    if let Some(turns) = &self.turns
                        && line.starts_with(NEWS)
                    {
                        // An older connection has nothing to say any more.
                        if self.is_current(serial) && !turns.hear(&line) {
                            tracing::warn!(bytes = line.len(), "a notification was unreadable");
                        }
                        continue;
                    }
                    let Some(answer) = answer(&line) else {
                        tracing::warn!(bytes = line.len(), "the app sent something unreadable");
                        return;
                    };
                    if let Some(asked) = waiting.take_if(|w| w.id == answer.id) {
                        strays = 0;
                        test_at = Instant::now() + self.limits.quiet;
                        if let Some(reply) = asked.reply {
                            let _ = reply.send(answer.result);
                        } else if answer.result.is_err() {
                            // It takes every ping.
                            tracing::warn!("the helper app is too old to read the next turn");
                        }
                    } else {
                        strays += 1;
                        if strays > MAX_STRAYS {
                            tracing::warn!("the app sends answers to nothing");
                            return;
                        }
                    }
                    continue;
                }
                Some(request) = inbox.recv(), if waiting.is_none() => {
                    let request: Request = request;
                    // Nothing is pressed for a caller that has given up.
                    if request.reply.is_closed() {
                        continue;
                    }
                    (request.body, Some(request.reply))
                }
                () = sleep_until(wake) => match waiting.take() {
                    None => (json!({"op": "ping"}), None),
                    Some(Waiting { reply: Some(reply), .. }) => {
                        let _ = reply.send(Err(too_late()));
                        // Late, or gone? The test tells.
                        test_at = Instant::now();
                        continue;
                    }
                    Some(_) => {
                        tracing::info!("the app in Android does not answer any more");
                        return;
                    }
                },
            };
            let id = self.number();
            body["id"] = json!(id);
            waiting = Some(Waiting {
                id,
                until: Instant::now() + self.limits.answer,
                reply,
            });
            if !put(&mut output, &format!("{body}\n")).await {
                return;
            }
        }
    }

    fn is_current(&self, serial: u64) -> bool {
        self.session().as_ref().is_some_and(|s| s.serial == serial)
    }

    fn is_ours(&self, line: &[u8]) -> bool {
        #[derive(Deserialize)]
        struct Hello {
            hello: u32,
            token: String,
        }
        serde_json::from_slice::<Hello>(line).is_ok_and(|h| h.hello == 1 && self.token.is(&h.token))
    }

    /// Sends one request and waits for its answer.
    async fn ask(&self, body: Value) -> Result<Payload, ServiceError> {
        let _turn = self.turn.lock().await;
        let requests = self.session().as_ref().map(|s| s.requests.clone());
        let requests = requests.ok_or_else(not_linked)?;
        let until = Instant::now() + self.limits.answer;
        let (reply, answer) = oneshot::channel();
        let exchange = async {
            let sent = requests.send(Request { body, reply }).await;
            sent.map_err(|_| not_linked())?;
            // A connection that ends drops the other half.
            answer.await.unwrap_or_else(|_| Err(not_linked()))
        };
        timeout_at(until, exchange)
            .await
            .unwrap_or_else(|_| Err(too_late()))
    }

    async fn ask_for_screen(&self, op: &'static str, body: Value) -> Result<Screen, ServiceError> {
        let started = Instant::now();
        let screen = self.ask(body).await.and_then(screen);
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match &screen {
            Ok(s) => tracing::debug!(op, nodes = s.nodes.len(), ms, "screen read"),
            Err(e) => tracing::debug!(op, kind = e.kind(), ms, "screen not read"),
        }
        screen
    }
}

#[async_trait]
impl AppScreen for AppLink {
    fn is_ready(&self) -> bool {
        self.session().is_some()
    }

    async fn look(&self, app: NavApp) -> Result<Screen, ServiceError> {
        let body = json!({"app": app.package(), "op": "look"});
        self.ask_for_screen("look", body).await
    }

    async fn act(&self, app: NavApp, look: u64, action: Action) -> Result<Screen, ServiceError> {
        if let Action::SetText { text, .. } = &action
            && (text.chars().count() > MAX_TEXT || text.chars().any(char::is_control))
        {
            return Err(ServiceError::invalid("that text cannot be entered"));
        }
        let body = json!({"app": app.package(), "op": "act", "look": look, "action": action});
        self.ask_for_screen("act", body).await
    }

    async fn guidance(&self, app: NavApp) -> Result<Vec<String>, ServiceError> {
        let body = json!({"app": app.package(), "op": "guidance"});
        let lines = self.ask(body).await?.lines.ok_or_else(unreadable)?;
        if lines.len() > MAX_GUIDANCE {
            return Err(unreadable());
        }
        let lines = lines.iter().map(|l| clean(l, MAX_TEXT));
        Ok(lines.filter(|l| !l.is_empty()).collect())
    }
}

/// The request that is out; without `reply` it is one of the link itself: a test
/// of the connection, or the wish for notifications.
struct Waiting {
    id: u64,
    until: Instant,
    reply: Option<Reply>,
}

/// Takes the connection out of use when it ends, unless a newer one is there.
struct Registered<'a> {
    link: &'a AppLink,
    serial: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        let mut session = self.link.session();
        if session.as_ref().is_some_and(|s| s.serial == self.serial) {
            *session = None;
            if let Some(turns) = &self.link.turns {
                turns.forget();
            }
            tracing::info!("the link to the app in Android ended");
        }
    }
}

fn not_linked() -> ServiceError {
    ServiceError::unavailable("the helper app in Android is not connected")
}

fn too_late() -> ServiceError {
    ServiceError::timeout("the navigation app did not answer")
}

fn unreadable() -> ServiceError {
    ServiceError::backend("the screen of the navigation app could not be read")
}

/// Bounded lines of a stream. [`Lines::next`] may be cancelled at any time.
struct Lines<R> {
    input: R,
    max: usize,
    held: Vec<u8>,
    /// Bytes of `held` without a line end.
    searched: usize,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    fn new(input: R, max: usize) -> Self {
        Self {
            input,
            max,
            held: Vec::new(),
            searched: 0,
        }
    }

    /// The next line; `None` at the end, on an error and when it is too long.
    async fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            let end = self.held[self.searched..].iter().position(|b| *b == b'\n');
            if let Some(end) = end.map(|at| self.searched + at) {
                if end > self.max {
                    return None;
                }
                let rest = self.held.split_off(end + 1);
                self.searched = 0;
                return Some(std::mem::replace(&mut self.held, rest));
            }
            self.searched = self.held.len();
            if self.held.len() > self.max {
                return None;
            }
            self.held.reserve(8 * 1024);
            match self.input.read_buf(&mut self.held).await {
                Ok(1..) => {}
                _ => return None,
            }
        }
    }
}

/// What an answer can carry.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Payload {
    look: Option<u64>,
    nodes: Option<Vec<Node>>,
    lines: Option<Vec<String>>,
}

struct Answer {
    id: u64,
    result: Result<Payload, ServiceError>,
}

/// `None` when the line is not an answer.
fn answer(line: &[u8]) -> Option<Answer> {
    #[derive(Deserialize)]
    struct Fault {
        kind: String,
    }
    #[derive(Deserialize)]
    struct Wire {
        id: u64,
        ok: Option<Payload>,
        error: Option<Fault>,
    }
    let wire: Wire = serde_json::from_slice(line).ok()?;
    let result = match (wire.ok, wire.error) {
        (Some(payload), None) => Ok(payload),
        // The app's own words may quote the screen: they are not passed on.
        (None, Some(fault)) => Err(match fault.kind.as_str() {
            "not_found" => ServiceError::not_found("the navigation app does not show that now"),
            "unavailable" => {
                ServiceError::unavailable("the navigation app cannot be controlled right now")
            }
            "invalid" => ServiceError::invalid("the helper app refused the request"),
            _ => ServiceError::backend("the helper app in Android had a problem"),
        }),
        _ => return None,
    };
    Some(Answer {
        id: wire.id,
        result,
    })
}

/// The screen in an answer, checked: ids are unique, `parent` leads to the top,
/// and texts are short and printable.
fn screen(payload: Payload) -> Result<Screen, ServiceError> {
    let (Some(look), Some(mut nodes)) = (payload.look, payload.nodes) else {
        return Err(unreadable());
    };
    if nodes.len() > MAX_NODES {
        tracing::warn!(nodes = nodes.len(), "a screen has too many elements");
        return Err(unreadable());
    }
    let parents: HashMap<u32, Option<u32>> = nodes.iter().map(|n| (n.id, n.parent)).collect();
    if parents.len() != nodes.len() {
        tracing::warn!("a screen has two elements with one number");
        return Err(unreadable());
    }
    for node in &mut nodes {
        node.parent = node.parent.filter(|p| parents.contains_key(p));
        let mut above = node.parent;
        let mut depth = 0;
        while let Some(id) = above {
            depth += 1;
            if depth > MAX_DEPTH {
                tracing::warn!("the elements of a screen are nested too deep");
                return Err(unreadable());
            }
            above = parents.get(&id).copied().flatten();
        }
        node.text = clean(&node.text, MAX_TEXT);
        node.desc = clean(&node.desc, MAX_TEXT);
        node.res = clean(&node.res, MAX_NAME);
        node.class = clean(&node.class, MAX_NAME);
        node.bounds = node.bounds.map(|edge| edge.clamp(-MAX_EDGE, MAX_EDGE));
    }
    Ok(Screen { look, nodes })
}

/// At most `max` characters, with spaces for control characters and without
/// the invisible ones that turn or hide text.
fn clean(text: &str, max: usize) -> String {
    let hidden = |c: &char| {
        matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let shown = text.chars().filter(|c| !hidden(c)).take(max);
    let shown: String = shown
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    shown.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::ShutdownHandle;
    use std::net::SocketAddr;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const LOOPBACK: (Ipv4Addr, Ipv4Addr) = (Ipv4Addr::LOCALHOST, Ipv4Addr::new(255, 0, 0, 0));

    /// No test waits for a time limit unless it sets a short one.
    const PATIENT: Limits = Limits {
        hello: Duration::from_secs(20),
        answer: Duration::from_secs(20),
        quiet: Duration::from_secs(60),
    };

    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..1000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out: {what}");
    }

    async fn link_with(limits: Limits) -> (Arc<AppLink>, SocketAddr, ShutdownHandle) {
        let (handle, stop) = ShutdownHandle::new();
        let (link, addr) = listening(limits, None, stop).await;
        (link, addr, handle)
    }

    async fn listening(
        limits: Limits,
        turns: Option<Arc<Turns>>,
        stop: Shutdown,
    ) -> (Arc<AppLink>, SocketAddr) {
        let link = AppLink::spawn_with(|| Some(LOOPBACK), 0, limits, turns, stop);
        until("the server listens", || link.serving() != Serving::Down).await;
        let Serving::On(addr) = link.serving() else {
            panic!("not listening");
        };
        (link, addr)
    }

    /// The app's end.
    struct FakeApp(BufReader<TcpStream>);

    impl FakeApp {
        async fn connect(addr: SocketAddr) -> Self {
            Self(BufReader::new(TcpStream::connect(addr).await.unwrap()))
        }

        async fn linked(link: &AppLink, addr: SocketAddr) -> Self {
            let mut app = Self::connect(addr).await;
            app.hello(link.token().reveal()).await;
            until("the app is linked", || link.is_ready()).await;
            app
        }

        async fn send(&mut self, line: &str) {
            let line = format!("{line}\n");
            let _ = self.0.get_mut().write_all(line.as_bytes()).await;
        }

        async fn hello(&mut self, token: &str) {
            self.send(&json!({"hello": 1, "token": token}).to_string())
                .await;
        }

        async fn request(&mut self) -> Value {
            let mut line = String::new();
            let read = timeout(Duration::from_secs(10), self.0.read_line(&mut line));
            assert!(read.await.unwrap().unwrap() > 0, "the link hung up");
            serde_json::from_str(&line).unwrap()
        }

        /// The daemon hangs up without another word.
        async fn is_dropped(&mut self) {
            let mut line = String::new();
            let read = timeout(Duration::from_secs(10), self.0.read_line(&mut line)).await;
            assert!(matches!(read, Ok(Ok(0) | Err(_))), "{line}");
        }
    }

    fn look(link: &Arc<AppLink>) -> tokio::task::JoinHandle<Result<Screen, ServiceError>> {
        let link = link.clone();
        tokio::spawn(async move { link.look(NavApp::Waze).await })
    }

    #[tokio::test]
    async fn a_session_reads_and_presses() {
        let (link, addr, _handle) = link_with(PATIENT).await;
        let error = link.look(NavApp::Waze).await.unwrap_err();
        assert!(matches!(error, ServiceError::Unavailable(_)));
        let mut app = FakeApp::linked(&link, addr).await;

        let looking = look(&link);
        let asked = app.request().await;
        assert_eq!(asked["app"], "com.waze");
        assert_eq!(asked["op"], "look");
        let node = json!({"id": 4, "text": "Report", "clickable": true, "enabled": true});
        let ok = json!({"id": asked["id"], "ok": {"look": 9, "nodes": [node]}});
        app.send(&ok.to_string()).await;
        let screen = looking.await.unwrap().unwrap();
        assert_eq!((screen.look, screen.nodes.len()), (9, 1));
        assert!(screen.nodes[0].clickable && screen.nodes[0].res.is_empty());

        let presser = link.clone();
        let press = Action::Press { node: 4 };
        let pressing = tokio::spawn(async move { presser.act(NavApp::Waze, 9, press).await });
        let asked = app.request().await;
        assert_eq!(asked["op"], "act");
        assert_eq!(asked["look"], 9);
        assert_eq!(asked["action"], json!({"do": "press", "node": 4}));
        let gone = json!({"id": asked["id"], "error": {"kind": "not_found", "message": "secret"}});
        app.send(&gone.to_string()).await;
        let error = pressing.await.unwrap().unwrap_err();
        assert!(matches!(&error, ServiceError::NotFound(m) if !m.contains("secret")));

        let reader = link.clone();
        let reading = tokio::spawn(async move { reader.guidance(NavApp::GoogleMaps).await });
        let asked = app.request().await;
        assert_eq!(asked["app"], "com.google.android.apps.maps");
        let ok = json!({"id": asked["id"], "ok": {"lines": ["200 m\u{202e}", "", "Turn\nleft"]}});
        app.send(&ok.to_string()).await;
        assert_eq!(reading.await.unwrap().unwrap(), ["200 m", "Turn left"]);
    }

    #[tokio::test]
    async fn only_the_right_token_opens_the_link() {
        let (link, addr, _handle) = link_with(PATIENT).await;
        let good = link.token().reveal().to_owned();
        let flipped = if good.starts_with('0') { "1" } else { "0" };
        let near = format!("{flipped}{}", &good[1..]);
        for hello in [
            json!({"hello": 1, "token": near}),
            json!({"hello": 1, "token": ""}),
            json!({"hello": 1, "token": &good[..63]}),
            json!({"hello": 2, "token": good}),
            json!({"token": good}),
            json!({"id": 1, "ok": {}}),
        ] {
            let mut app = FakeApp::connect(addr).await;
            app.send(&hello.to_string()).await;
            app.is_dropped().await;
            assert!(!link.is_ready());
        }
        let mut app = FakeApp::connect(addr).await;
        app.send(&"x".repeat(4 * MAX_HELLO)).await;
        app.is_dropped().await;
        // The refused ones do not keep the right one out.
        FakeApp::linked(&link, addr).await;
    }

    #[tokio::test]
    async fn a_slow_hello_ends_the_connection() {
        let short = Limits {
            hello: Duration::from_millis(100),
            ..PATIENT
        };
        let (link, addr, _handle) = link_with(short).await;
        let mut app = FakeApp::connect(addr).await;
        app.0.get_mut().write_all(b"{\"hello\":1,").await.unwrap();
        app.is_dropped().await;
        assert!(!link.is_ready());
    }

    #[tokio::test]
    async fn garbage_and_endless_lines_fail_the_request_at_once() {
        let (link, addr, _handle) = link_with(PATIENT).await;
        let long = "x".repeat(MAX_LINE + 2);
        let empty = r#"{"id":1}"#;
        let deep = "[".repeat(100_000);
        for bad in ["not json", empty, long.as_str(), deep.as_str(), "\u{0}"] {
            let mut app = FakeApp::linked(&link, addr).await;
            let looking = look(&link);
            app.request().await;
            app.send(bad).await;
            let answer = looking.await.unwrap();
            assert!(matches!(answer, Err(ServiceError::Unavailable(_))));
            app.is_dropped().await;
            until("the link is down", || !link.is_ready()).await;
        }
    }

    #[tokio::test]
    async fn the_newest_connection_wins() {
        let (link, addr, _handle) = link_with(PATIENT).await;
        let mut old = FakeApp::linked(&link, addr).await;
        let looking = look(&link);
        old.request().await;
        let mut new = FakeApp::connect(addr).await;
        new.hello(link.token().reveal()).await;
        let answer = looking.await.unwrap();
        assert!(matches!(answer, Err(ServiceError::Unavailable(_))));
        old.is_dropped().await;
        assert!(link.is_ready(), "the old end must not close the new link");
        let looking = look(&link);
        let id = new.request().await["id"].clone();
        let ok = json!({"id": id, "ok": {"look": 1, "nodes": []}});
        new.send(&ok.to_string()).await;
        assert!(looking.await.unwrap().is_ok());
        // A lost connection fails what is under way.
        let looking = look(&link);
        new.request().await;
        drop(new);
        let answer = looking.await.unwrap();
        assert!(matches!(answer, Err(ServiceError::Unavailable(_))));
        until("the link is down", || !link.is_ready()).await;
        FakeApp::linked(&link, addr).await;
    }

    #[tokio::test]
    async fn a_late_answer_is_not_taken_for_the_next_one() {
        let short = Limits {
            answer: Duration::from_millis(500),
            ..PATIENT
        };
        let (link, addr, _handle) = link_with(short).await;
        let mut app = FakeApp::linked(&link, addr).await;
        let looking = look(&link);
        let late = app.request().await["id"].clone();
        let answer = looking.await.unwrap();
        assert!(matches!(answer, Err(ServiceError::Timeout(_))));
        // The link asks whether the app still lives.
        let ping = app.request().await;
        assert_eq!(ping["op"], "ping");
        let stale = json!({"id": late, "ok": {"look": 1, "nodes": []}});
        app.send(&stale.to_string()).await;
        app.send(&json!({"id": ping["id"], "ok": {}}).to_string())
            .await;
        let looking = look(&link);
        let id = app.request().await["id"].clone();
        assert_ne!(id, late);
        app.send(&stale.to_string()).await;
        let ok = json!({"id": id, "ok": {"look": 2, "nodes": []}});
        app.send(&ok.to_string()).await;
        assert_eq!(looking.await.unwrap().unwrap().look, 2);
        // Without an end to them, the connection is given up.
        for _ in 0..=MAX_STRAYS {
            app.send(&stale.to_string()).await;
        }
        until("the link is down", || !link.is_ready()).await;
    }

    #[tokio::test]
    async fn a_silent_app_is_given_up() {
        let short = Limits {
            answer: Duration::from_millis(500),
            quiet: Duration::from_millis(50),
            ..PATIENT
        };
        let (link, addr, _handle) = link_with(short).await;
        let mut app = FakeApp::linked(&link, addr).await;
        for _ in 0..2 {
            let ping = app.request().await;
            assert_eq!(ping["op"], "ping");
            app.send(&json!({"id": ping["id"], "ok": {}}).to_string())
                .await;
        }
        assert_eq!(app.request().await["op"], "ping");
        app.is_dropped().await;
        until("the link is down", || !link.is_ready()).await;
    }

    #[tokio::test]
    async fn requests_go_one_at_a_time() {
        let (link, addr, _handle) = link_with(PATIENT).await;
        let mut app = FakeApp::linked(&link, addr).await;
        let both = [look(&link), look(&link)];
        for _ in 0..2 {
            let id = app.request().await["id"].clone();
            let early = timeout(Duration::from_millis(100), app.0.fill_buf()).await;
            assert!(early.is_err(), "a second request came too early");
            let ok = json!({"id": id, "ok": {"look": 1, "nodes": []}});
            app.send(&ok.to_string()).await;
        }
        for one in both {
            assert!(one.await.unwrap().is_ok());
        }
    }

    #[tokio::test]
    async fn shutdown_fails_what_is_under_way() {
        let (link, addr, handle) = link_with(PATIENT).await;
        let mut app = FakeApp::linked(&link, addr).await;
        let looking = look(&link);
        app.request().await;
        handle.trigger();
        let answer = looking.await.unwrap();
        assert!(matches!(answer, Err(ServiceError::Unavailable(_))));
        app.is_dropped().await;
        until("the link is down", || !link.is_ready()).await;
    }

    #[tokio::test]
    async fn the_link_follows_the_bridge() {
        let up = Arc::new(AtomicBool::new(true));
        let bridge = up.clone();
        let (_handle, stop) = ShutdownHandle::new();
        let lookup = move || bridge.load(Ordering::SeqCst).then_some(LOOPBACK);
        let link = AppLink::spawn_with(lookup, 0, PATIENT, None, stop);
        until("the server listens", || link.serving() != Serving::Down).await;
        let Serving::On(addr) = link.serving() else {
            panic!("not listening");
        };
        FakeApp::linked(&link, addr).await;
        let app = FakeApp::linked(&link, addr).await;
        up.store(false, Ordering::SeqCst);
        until("the link is down", || link.serving() == Serving::Down).await;
        assert!(!link.is_ready());
        drop(app);
        up.store(true, Ordering::SeqCst);
        until("the server is back", || link.serving() != Serving::Down).await;
    }

    #[tokio::test]
    async fn turns_come_beside_a_request_and_end_with_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let (_handle, stop) = ShutdownHandle::new();
        let vehicle = carlink_core::vehicle::VehicleBus::new(5_000);
        let turns = Turns::spawn(dir.path(), None, false, vehicle, stop.clone());
        let guidance = turns.watch();
        let there = || guidance.borrow().is_some();
        let (link, addr) = listening(PATIENT, Some(turns), stop).await;
        let mut old = FakeApp::linked(&link, addr).await;
        let wish = old.request().await;
        assert_eq!((&wish["op"], &wish["on"]), (&json!("turns"), &json!(true)));
        assert_eq!(wish["panel"][0], "navBarDistance");
        old.send(&json!({"id": wish["id"], "ok": {}}).to_string())
            .await;
        old.send(r#"{"turns":{"listening":true}}"#).await;
        let turn = r#"{"turns":{"app":"com.waze","key":"1","ongoing":true,"age_ms":0,
            "texts":[["title","0.4 mi"],["text","Turn right"]]}}"#
            .replace('\n', "");
        // More of them than stray answers are allowed, while a look goes on.
        let looking = look(&link);
        let id = old.request().await["id"].clone();
        for _ in 0..=2 * MAX_STRAYS {
            old.send(&turn).await;
        }
        until("the turn is read", there).await;
        old.send(r#"{"turns":{"key":"1"}}"#).await;
        until("a damaged report ends the turn", || !there()).await;
        let ok = json!({"id": id, "ok": {"look": 1, "nodes": []}});
        old.send(&ok.to_string()).await;
        assert!(looking.await.unwrap().is_ok());
        old.send(&turn).await;
        until("the turn is read", there).await;

        // A new connection begins without a turn, and its end is one too.
        let mut new = FakeApp::connect(addr).await;
        new.hello(link.token().reveal()).await;
        // An app from before the notifications stays linked all the same.
        let wish = new.request().await;
        assert!(!there());
        let refused = json!({"id": wish["id"], "error": {"kind": "invalid", "message": ""}});
        new.send(&refused.to_string()).await;
        new.send(&turn).await;
        until("the turn is read", there).await;
        assert!(link.is_ready());
        drop(new);
        until("the turn is gone", || !there()).await;
    }

    #[tokio::test]
    async fn text_to_enter_is_checked_before_it_is_sent() {
        let (link, _, _handle) = link_with(PATIENT).await;
        for text in ["a\nb".to_owned(), "a".repeat(MAX_TEXT + 1)] {
            let action = Action::SetText { node: 1, text };
            let answer = link.act(NavApp::Waze, 1, action).await;
            assert!(matches!(answer, Err(ServiceError::InvalidArgument(_))));
        }
    }

    fn payload(nodes: Value) -> Payload {
        serde_json::from_value(json!({"look": 1, "nodes": nodes})).unwrap()
    }

    #[test]
    fn a_screen_is_checked_and_cleaned() {
        let many: Vec<Value> = (0..=MAX_NODES).map(|id| json!({"id": id})).collect();
        let bad = [
            json!([{"id": 1}, {"id": 1}]),
            json!([{"id": 1, "parent": 1}]),
            json!([{"id": 1, "parent": 2}, {"id": 2, "parent": 1}]),
            json!(many),
        ];
        for nodes in bad {
            assert!(screen(payload(nodes)).is_err());
        }
        assert!(screen(Payload::default()).is_err());
        let text = format!("A\u{7}b\u{200b}{}", "c".repeat(2 * MAX_TEXT));
        let nodes = json!([
            {"id": 1, "text": text, "bounds": [i32::MIN, 0, i32::MAX, 5]},
            {"id": 2, "parent": 1},
            {"id": 3, "parent": 77},
        ]);
        let screen = screen(payload(nodes)).unwrap();
        assert!(screen.nodes[0].text.starts_with("A bcc"));
        assert_eq!(screen.nodes[0].text.chars().count(), MAX_TEXT);
        assert_eq!(screen.nodes[0].bounds, [-MAX_EDGE, 0, MAX_EDGE, 5]);
        assert_eq!(screen.nodes[1].parent, Some(1));
        assert_eq!(screen.nodes[2].parent, None);
    }

    #[test]
    fn tokens_are_new_and_stay_out_of_debug_output() {
        let (one, two) = (LinkToken::random(), LinkToken::random());
        assert_ne!(one.reveal(), two.reveal());
        assert!(LinkToken::parse(one.reveal()).is_some());
        assert!(!format!("{one:?}").contains(one.reveal()));
        let bad = ["", "ab", &"g".repeat(64), &"a".repeat(65), &"é".repeat(32)];
        for bad in bad {
            assert!(LinkToken::parse(bad).is_none());
        }
    }
}
