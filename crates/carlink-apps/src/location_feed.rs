//! The car's position for the Android location helper (`android/location-helper`),
//! in gpsd's JSON protocol.
//!
//! The helper app inside Waydroid is a gpsd client: it connects to port 2947
//! on the host's bridge address, sends `?WATCH`, and reads one `TPV` object
//! per line. This server answers that client with the positions of
//! [`crate::location`], so no gpsd has to listen outside loopback. It binds only the IPv4 address
//! of [`BRIDGE_INTERFACE`] and accepts only peers of that subnet.
//!
//! When something else (a gpsd that listens on every address) already holds
//! the port, the server stays off and the app reads from that one.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use carlink_core::shutdown::Shutdown;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::http::PeerNet;

/// The network interface of Waydroid's bridge.
pub const BRIDGE_INTERFACE: &str = "waydroid0";

/// gpsd's port, which the helper app connects to.
pub const FEED_PORT: u16 = 2947;

/// How often the bridge address is looked up.
const ADDRESS_POLL: Duration = Duration::from_secs(5);

/// Clients served at the same time on each port; the helper app needs one.
const MAX_CLIENTS: usize = 4;

/// Longest command accepted from a client, bytes.
const MAX_COMMAND: usize = 1024;

/// A client that has not asked for reports within this long is dropped, so
/// idle connections cannot take every place.
const ASK_BUDGET: Duration = Duration::from_secs(30);

/// A client that does not take a line within this long is dropped.
const WRITE_BUDGET: Duration = Duration::from_secs(5);

/// One position with what the car knows about its motion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Motion {
    /// Latitude, degrees.
    pub lat: f64,
    /// Longitude, degrees.
    pub lon: f64,
    /// Horizontal accuracy, metres.
    pub accuracy_m: f64,
    /// Altitude above mean sea level, metres.
    pub altitude_m: Option<f64>,
    /// Speed over ground, m/s.
    pub speed_mps: Option<f64>,
    /// Course, degrees.
    pub heading_deg: Option<f64>,
}

/// Unix time that never jumps: the wall clock when the feed started plus
/// monotonic time. The Pi's clock is often set minutes after boot, and the
/// app would discard reports whose time goes backwards.
#[derive(Debug, Clone, Copy)]
pub struct FeedClock {
    unix_ms: u64,
    since: tokio::time::Instant,
}

impl FeedClock {
    /// A clock that starts at the wall clock's present time.
    pub fn start() -> Self {
        Self {
            unix_ms: carlink_core::time::unix_ms(),
            since: tokio::time::Instant::now(),
        }
    }

    /// Milliseconds since the Unix epoch.
    pub fn now_ms(&self) -> u64 {
        let passed = u64::try_from(self.since.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.unix_ms.saturating_add(passed)
    }
}

/// `2026-12-23T17:02:11.250Z` for a Unix time in milliseconds.
pub fn iso_time(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let (days, day_s) = (secs / 86_400, secs % 86_400);
    // Days to a civil date, counted in 400-year eras from 0000-03-01.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        day_s / 3600,
        day_s / 60 % 60,
        day_s % 60,
        unix_ms % 1000
    )
}

/// One gpsd `TPV` line. Without a position it says `mode` 1 (no fix), which
/// makes the app stop publishing at once.
pub fn tpv_line(motion: Option<&Motion>, unix_ms: u64) -> String {
    let mut tpv = json!({
        "class": "TPV",
        "device": "carlink",
        "time": iso_time(unix_ms),
        "mode": 1,
    });
    if let Some(m) = motion {
        tpv["mode"] = json!(if m.altitude_m.is_some() { 3 } else { 2 });
        tpv["lat"] = json!(m.lat);
        tpv["lon"] = json!(m.lon);
        tpv["eph"] = json!(m.accuracy_m);
        for (key, value) in [
            ("altMSL", m.altitude_m),
            ("speed", m.speed_mps),
            ("track", m.heading_deg),
        ] {
            if let Some(v) = value.filter(|v| v.is_finite()) {
                tpv[key] = json!(v);
            }
        }
    }
    format!("{tpv}\n")
}

/// Whether the helper app can be served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Serving {
    /// No bridge address yet, or the bind failed.
    Down,
    /// Listening on this address.
    On(SocketAddr),
    /// Another program (gpsd) holds the port on this address.
    Taken(Ipv4Addr),
}

impl Serving {
    /// The address the app has to connect to.
    pub const fn host(self) -> Option<Ipv4Addr> {
        match self {
            Self::On(SocketAddr::V4(a)) => Some(*a.ip()),
            Self::Taken(ip) => Some(ip),
            Self::On(SocketAddr::V6(_)) | Self::Down => None,
        }
    }
}

/// Handle on the running server.
#[derive(Debug)]
pub struct Feed {
    line: watch::Sender<Arc<str>>,
    serving: watch::Receiver<Serving>,
    watching: Arc<AtomicUsize>,
}

impl Feed {
    /// Starts the server for the address `lookup` reports (address and
    /// netmask of the bridge). It stops at shutdown.
    pub fn spawn(
        lookup: impl Fn() -> Option<(Ipv4Addr, Ipv4Addr)> + Send + Sync + 'static,
        port: u16,
        stop: Shutdown,
    ) -> Self {
        let (line, lines) = watch::channel(Arc::from(""));
        let (serving_tx, serving) = watch::channel(Serving::Down);
        let watching = Arc::new(AtomicUsize::new(0));
        let port = Port {
            number: port,
            name: "position feed for the Android helper",
            taken: "another program serves this port; the Android helper reads its position from there",
        };
        let count = watching.clone();
        let client = move |stream| client(stream, lines.clone(), count.clone());
        tokio::spawn(serve(lookup, port, serving_tx, client, stop));
        Self {
            line,
            serving,
            watching,
        }
    }

    /// Sends one line to every client that watches.
    pub fn send(&self, line: String) {
        self.line.send_replace(Arc::from(line));
    }

    /// The server's state.
    pub fn serving(&self) -> Serving {
        *self.serving.borrow()
    }

    /// Clients that asked for reports.
    pub fn watching(&self) -> usize {
        self.watching.load(Ordering::SeqCst)
    }
}

/// A port on the bridge address.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Port {
    pub(crate) number: u16,
    /// What is served there, for the log.
    pub(crate) name: &'static str,
    /// What it means when another program has the port, for the log.
    pub(crate) taken: &'static str,
}

/// Serves `client` on the address `lookup` reports, to peers of its subnet, for
/// as long as the address is there; again when it comes back. Ends at shutdown,
/// and every client with it.
pub(crate) async fn serve<C>(
    lookup: impl Fn() -> Option<(Ipv4Addr, Ipv4Addr)> + Send + Sync + 'static,
    port: Port,
    serving: watch::Sender<Serving>,
    client: impl Fn(TcpStream) -> C + Send + Sync + 'static,
    mut stop: Shutdown,
) where
    C: Future<Output = ()> + Send + 'static,
{
    let name = port.name;
    loop {
        let mut next = Serving::Down;
        if let Some((ip, mask)) = lookup().filter(|(ip, _)| !ip.is_unspecified()) {
            match TcpListener::bind((ip, port.number)).await {
                Ok(listener) => {
                    if let Ok(addr) = listener.local_addr() {
                        tracing::info!(%addr, "{name} is on");
                        serving.send_replace(Serving::On(addr));
                    }
                    let still = || lookup().is_some_and(|now| now == (ip, mask));
                    let peers = PeerNet::Subnet(ip, mask);
                    tokio::select! {
                        _ = stop.wait() => return,
                        _ = accept(&listener, &peers, name, &client, still) => {}
                    }
                    tracing::info!("the container network changed; {name} stopped");
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    next = Serving::Taken(ip);
                }
                Err(e) => tracing::debug!(error = %e, "{name} could not bind"),
            }
        }
        if serving.send_replace(next) != next
            && let Serving::Taken(ip) = next
        {
            tracing::warn!(%ip, port = port.number, "{}", port.taken);
        }
        tokio::select! {
            _ = stop.wait() => return,
            _ = tokio::time::sleep(ADDRESS_POLL) => {}
        }
    }
}

/// Serves clients until `still` says that the address is gone. Returning
/// drops every client.
async fn accept<C>(
    listener: &TcpListener,
    peers: &PeerNet,
    name: &str,
    client: impl Fn(TcpStream) -> C,
    still: impl Fn() -> bool,
) where
    C: Future<Output = ()> + Send + 'static,
{
    let mut clients = JoinSet::new();
    let mut poll = tokio::time::interval(ADDRESS_POLL);
    loop {
        tokio::select! {
            _ = poll.tick() => if !still() { return },
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            accepted = listener.accept(), if clients.len() < MAX_CLIENTS => match accepted {
                Ok((stream, peer)) if peers.allows(peer.ip()) => {
                    clients.spawn(client(stream));
                }
                Ok((_, peer)) => {
                    tracing::warn!(%peer, "{name} refused a client from another network");
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            },
        }
    }
}

/// Counts one watching client for as long as it lives.
struct Watching(Arc<AtomicUsize>);

impl Watching {
    fn new(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What a client's line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Version,
    Watch(bool),
    Other,
}

fn command(line: &str) -> Command {
    let line = line.trim().trim_end_matches(';');
    if line == "?VERSION" {
        return Command::Version;
    }
    if line == "?WATCH" {
        return Command::Watch(true);
    }
    match line
        .strip_prefix("?WATCH=")
        .and_then(|args| serde_json::from_str::<Value>(args).ok())
    {
        Some(args) if args.is_object() => {
            // As in gpsd, a watch without `enable` turns reports on.
            Command::Watch(args.get("enable").and_then(Value::as_bool).unwrap_or(true))
        }
        _ => Command::Other,
    }
}

fn version_line() -> String {
    let v = json!({"class": "VERSION", "release": concat!("carlink-", env!("CARGO_PKG_VERSION")),
        "rev": env!("CARGO_PKG_VERSION"), "proto_major": 3, "proto_minor": 14});
    format!("{v}\n")
}

fn watch_reply(enable: bool) -> String {
    let devices = json!({"class": "DEVICES",
        "devices": [{"class": "DEVICE", "path": "carlink", "driver": "carlink"}]});
    let watch = json!({"class": "WATCH", "enable": enable, "json": true});
    format!("{devices}\n{watch}\n")
}

/// Writes `text`; `false` when the client is gone or does not read.
pub(crate) async fn put(stream: &mut (impl AsyncWriteExt + Unpin), text: &str) -> bool {
    matches!(
        tokio::time::timeout(WRITE_BUDGET, stream.write_all(text.as_bytes())).await,
        Ok(Ok(()))
    )
}

async fn client(stream: TcpStream, mut lines: watch::Receiver<Arc<str>>, count: Arc<AtomicUsize>) {
    let _ = stream.set_nodelay(true);
    let (mut input, mut output) = stream.into_split();
    if !put(&mut output, &version_line()).await {
        return;
    }
    let mut watching: Option<Watching> = None;
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 256];
    let ask_by = tokio::time::Instant::now() + ASK_BUDGET;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(ask_by), if watching.is_none() => return,
            read = input.read(&mut chunk) => {
                let Ok(n @ 1..) = read else { return };
                pending.extend_from_slice(&chunk[..n]);
                while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=end).collect();
                    let reply = match command(&String::from_utf8_lossy(&line)) {
                        Command::Version => version_line(),
                        Command::Watch(enable) => {
                            watching = enable
                                .then(|| watching.take().unwrap_or_else(|| Watching::new(count.clone())));
                            watch_reply(enable)
                        }
                        Command::Other => "{\"class\":\"ERROR\",\"message\":\"unknown command\"}\n".into(),
                    };
                    if !put(&mut output, &reply).await {
                        return;
                    }
                }
                if pending.len() > MAX_COMMAND {
                    return;
                }
            }
            changed = lines.changed() => {
                if changed.is_err() {
                    return;
                }
                let line = lines.borrow_and_update().clone();
                if watching.is_some() && !line.is_empty() && !put(&mut output, &line).await {
                    return;
                }
            }
        }
    }
}

/// `true` when `ip` is an address a container bridge can have.
pub fn valid_feed_host(ip: Ipv4Addr) -> bool {
    ip.is_private() && !matches!(ip.octets()[3], 0 | 255)
}

/// Address and netmask of the bridge, once Waydroid has created it.
pub fn bridge_address() -> Option<(Ipv4Addr, Ipv4Addr)> {
    crate::interface_ipv4(BRIDGE_INTERFACE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::ShutdownHandle;
    use tokio::io::{AsyncBufReadExt, BufReader};

    const LOOPBACK: (Ipv4Addr, Ipv4Addr) = (Ipv4Addr::LOCALHOST, Ipv4Addr::new(255, 0, 0, 0));

    fn motion() -> Motion {
        Motion {
            lat: 30.25,
            lon: -97.75,
            accuracy_m: 4.0,
            altitude_m: Some(150.0),
            speed_mps: Some(12.5),
            heading_deg: Some(270.0),
        }
    }

    async fn serving(feed: &Feed) -> SocketAddr {
        for _ in 0..500 {
            if let Serving::On(addr) = feed.serving() {
                return addr;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the feed did not start");
    }

    #[test]
    fn times_round_trip_through_the_api_parser() {
        for ms in [
            0,
            951_782_400_123,
            951_868_800_000,
            1_798_045_331_250,
            4_102_444_799_999,
        ] {
            assert_eq!(crate::http::parse_rfc3339_ms(&iso_time(ms)), Some(ms));
        }
        assert_eq!(iso_time(951_782_400_123), "2000-02-29T00:00:00.123Z");
    }

    #[test]
    fn tpv_has_the_fields_the_app_reads() {
        let v: Value = serde_json::from_str(&tpv_line(Some(&motion()), 1_000)).unwrap();
        assert_eq!(v["class"], "TPV");
        assert_eq!(v["mode"], 3);
        assert_eq!(v["time"], "1970-01-01T00:00:01.000Z");
        assert_eq!(v["lat"], 30.25);
        assert_eq!(v["lon"], -97.75);
        assert_eq!(v["eph"], 4.0);
        assert_eq!(v["altMSL"], 150.0);
        assert_eq!(v["speed"], 12.5);
        assert_eq!(v["track"], 270.0);
        let bare = Motion {
            altitude_m: None,
            speed_mps: None,
            heading_deg: Some(f64::NAN),
            ..motion()
        };
        let v: Value = serde_json::from_str(&tpv_line(Some(&bare), 1_000)).unwrap();
        assert_eq!(v["mode"], 2);
        assert!(v.get("speed").is_none() && v.get("track").is_none());
        let v: Value = serde_json::from_str(&tpv_line(None, 1_000)).unwrap();
        assert_eq!(v["mode"], 1);
        assert!(v.get("lat").is_none());
    }

    #[test]
    fn commands_of_the_app_are_understood() {
        assert_eq!(
            command("?WATCH={\"enable\":true,\"json\":true}\n"),
            Command::Watch(true)
        );
        assert_eq!(
            command("?WATCH={\"enable\":false};\r\n"),
            Command::Watch(false)
        );
        assert_eq!(command("?VERSION;\n"), Command::Version);
        assert_eq!(command("GET / HTTP/1.1\r\n"), Command::Other);
        assert_eq!(command("?WATCH=[]"), Command::Other);
    }

    #[tokio::test]
    async fn a_client_gets_reports_only_after_it_asked() {
        let (_handle, stop) = ShutdownHandle::new();
        let feed = Feed::spawn(|| Some(LOOPBACK), 0, stop);
        let addr = serving(&feed).await;
        let mut stream = BufReader::new(TcpStream::connect(addr).await.unwrap());
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert!(line.contains("VERSION"));
        feed.send(tpv_line(None, 1));
        assert_eq!(feed.watching(), 0);
        stream
            .get_mut()
            .write_all(b"?WATCH={\"enable\":true,\"json\":true}\n")
            .await
            .unwrap();
        for class in ["DEVICES", "WATCH"] {
            line.clear();
            stream.read_line(&mut line).await.unwrap();
            assert!(line.contains(class), "{line}");
        }
        assert_eq!(feed.watching(), 1);
        feed.send(tpv_line(Some(&motion()), 2_000));
        line.clear();
        stream.read_line(&mut line).await.unwrap();
        assert!(
            line.contains("\"TPV\"") && line.contains("-97.75"),
            "{line}"
        );
        drop(stream);
        for _ in 0..500 {
            if feed.watching() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("a client that left is still counted");
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_never_asks_is_dropped() {
        let (_handle, stop) = ShutdownHandle::new();
        let feed = Feed::spawn(|| Some(LOOPBACK), 0, stop);
        let addr = serving(&feed).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut rest = Vec::new();
        let ended = tokio::time::timeout(ASK_BUDGET * 4, stream.read_to_end(&mut rest)).await;
        assert!(ended.is_ok(), "an idle client keeps its place");
    }

    #[tokio::test]
    async fn an_endless_command_ends_the_connection() {
        let (_handle, stop) = ShutdownHandle::new();
        let feed = Feed::spawn(|| Some(LOOPBACK), 0, stop);
        let addr = serving(&feed).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = stream.write_all(&[b'x'; 4 * MAX_COMMAND]).await;
        let mut rest = Vec::new();
        let ended =
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
        assert!(ended.is_ok(), "the server must hang up");
    }

    #[tokio::test]
    async fn a_port_in_use_is_left_to_its_owner() {
        let gpsd = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = gpsd.local_addr().unwrap().port();
        let (_handle, stop) = ShutdownHandle::new();
        let feed = Feed::spawn(|| Some(LOOPBACK), port, stop);
        for _ in 0..500 {
            if feed.serving() == Serving::Taken(Ipv4Addr::LOCALHOST) {
                assert_eq!(feed.serving().host(), Some(Ipv4Addr::LOCALHOST));
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the busy port was not noticed: {:?}", feed.serving());
    }

    #[test]
    fn only_private_host_addresses_are_feed_hosts() {
        assert!(valid_feed_host(Ipv4Addr::new(192, 168, 240, 1)));
        assert!(!valid_feed_host(Ipv4Addr::new(192, 168, 240, 0)));
        assert!(!valid_feed_host(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!valid_feed_host(Ipv4Addr::LOCALHOST));
    }
}
