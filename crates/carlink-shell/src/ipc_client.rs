//! The connection to `carlinkd`: one TCP connection on loopback, JSON lines
//! (`carlink_core::ipc`). Runs on its own thread with a single-threaded tokio
//! runtime; it reconnects forever with a fixed delay and tells the UI about every
//! connect and disconnect through the shared [`inbox::Inbox`].
//!
//! Commands queued while the link is down are dropped (logged by name only): the
//! UI shows the "connecting" cover then, and the daemon replays its state after
//! `Hello`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use carlink_core::ipc::{IPC_VERSION, LineBuffer, decode_line, encode_line};
use carlink_core::{ShellCommand, ShellEvent};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};

use crate::inbox::{self, SharedInbox};
use crate::state::ShellInput;

/// Capacity of the command queue from the UI.
pub const COMMAND_QUEUE: usize = 64;
/// Pause between connection attempts.
pub const RECONNECT_DELAY: Duration = Duration::from_millis(1000);
/// Longest wait for a TCP connect.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the shell sends `Ping`. The daemon answers with `Pong`.
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// A daemon that has sent nothing at all for this long hangs: the connection is
/// closed, so the "connecting" cover replaces a stale screen.
pub const SILENCE_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest wait for the daemon to take one command off the socket.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Wakes the UI when there is something new to draw.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Why a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// The socket failed or the daemon closed it.
    Io(String),
    /// The daemon spoke a protocol version we do not know.
    Protocol(String),
    /// The UI has gone; the thread should stop.
    AppGone,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(text) | Self::Protocol(text) => f.write_str(text),
            Self::AppGone => f.write_str("shell closed"),
        }
    }
}

/// The name of a command for logs. Never the payload: text and keys stay out of
/// the log.
pub fn command_name(command: &ShellCommand) -> &'static str {
    match command {
        ShellCommand::Hello { .. } => "hello",
        ShellCommand::Launch { .. } => "launch",
        ShellCommand::RestartApp { .. } => "restart_app",
        ShellCommand::RestartAll => "restart_all",
        ShellCommand::TurnMapWithCar => "turn_map_with_car",
        ShellCommand::GoHome => "go_home",
        ShellCommand::AccountBack => "account_back",
        ShellCommand::Zoom { .. } => "zoom",
        ShellCommand::SwitchScreenSize => "switch_screen_size",
        ShellCommand::ScreenChanged { .. } => "screen_changed",
        ShellCommand::Suggest { .. } => "suggest",
        ShellCommand::Navigate { .. } => "navigate",
        ShellCommand::CancelNavigation => "cancel_navigation",
        ShellCommand::FindFuel { .. } => "find_fuel",
        ShellCommand::GetRecents => "get_recents",
        ShellCommand::ResolveArrival { .. } => "resolve_arrival",
        ShellCommand::Routine(_) => "routine",
        ShellCommand::TypeText { .. } => "type_text",
        ShellCommand::Dictate { .. } => "dictate",
        ShellCommand::Music(_) => "music",
        ShellCommand::Video(_) => "video",
        ShellCommand::Call(_) => "call",
        ShellCommand::Spotify(_) => "spotify",
        ShellCommand::Pairing(_) => "pairing",
        ShellCommand::Wifi(_) => "wifi",
        ShellCommand::Assistant { .. } => "assistant",
        ShellCommand::SetSetting { .. } => "set_setting",
        ShellCommand::GetSettings => "get_settings",
        ShellCommand::Ping => "ping",
    }
}

/// Starts the IPC thread. Returns when the UI drops its side of the queues.
pub fn spawn(
    addr: SocketAddr,
    inbox: SharedInbox,
    wake: Wake,
    commands: mpsc::Receiver<ShellCommand>,
) -> std::io::Result<JoinHandle<()>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::Builder::new()
        .name("carlink-ipc".into())
        .spawn(move || {
            runtime.block_on(run(addr, inbox, wake, commands));
        })
}

/// Hands one input to the UI and wakes it when that changes the picture (see
/// `Inbox::is_news`). Returns `false` when the UI has dropped its handle
/// (the only other owner of the inbox), which means the thread should stop.
fn post(inbox: &SharedInbox, input: ShellInput, wake: &Wake) -> bool {
    if Arc::strong_count(inbox) <= 1 {
        return false;
    }
    let news = {
        let mut inbox = inbox::lock(inbox);
        let news = inbox.is_news(&input);
        inbox.push(input);
        news
    };
    if news {
        wake();
    }
    true
}

/// Logs why the link went down, once per distinct reason: the loop retries every
/// second and must not repeat itself in the log. A protocol mismatch is a warning
/// (it will not fix itself); anything else is information.
#[derive(Debug, Default)]
struct DownLog {
    last: Option<String>,
}

impl DownLog {
    /// Returns `true` when this reason is new (and so was logged above debug).
    fn note(&mut self, reason: &str, protocol: bool) -> bool {
        if self.last.as_deref() == Some(reason) {
            tracing::debug!(reason, "daemon link still down");
            return false;
        }
        self.last = Some(reason.to_owned());
        if protocol {
            tracing::warn!(reason, "carlinkd refused: protocol version mismatch");
        } else {
            tracing::info!(reason, "daemon link down");
        }
        true
    }

    /// A session got its `Hello`: the next failure is news again.
    fn clear(&mut self) {
        self.last = None;
    }
}

/// Connects, serves and reconnects until the UI goes away.
pub async fn run(
    addr: SocketAddr,
    inbox: SharedInbox,
    wake: Wake,
    mut commands: mpsc::Receiver<ShellCommand>,
) {
    let mut down = DownLog::default();
    loop {
        let (reason, protocol) =
            match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => {
                    if !post(&inbox, ShellInput::Connected, &wake) {
                        return;
                    }
                    tracing::debug!(%addr, "connected to carlinkd");
                    let mut greeted = false;
                    let ended = session(stream, &inbox, &wake, &mut commands, &mut greeted).await;
                    if greeted {
                        down.clear();
                    }
                    match ended {
                        Ok(()) => ("closed".to_owned(), false),
                        Err(SessionError::AppGone) => return,
                        Err(err @ SessionError::Protocol(_)) => (err.to_string(), true),
                        Err(err) => (err.to_string(), false),
                    }
                }
                Ok(Err(err)) => (format!("connect failed: {err}"), false),
                Err(_) => ("connect timed out".to_owned(), false),
            };
        down.note(&reason, protocol);
        if !post(&inbox, ShellInput::Disconnected(reason), &wake) {
            return;
        }

        // Wait before retrying; commands from the UI in this window are dropped.
        let pause = tokio::time::sleep(RECONNECT_DELAY);
        tokio::pin!(pause);
        loop {
            tokio::select! {
                () = &mut pause => break,
                cmd = commands.recv() => match cmd {
                    Some(cmd) => tracing::debug!(
                        command = command_name(&cmd),
                        "command dropped: the daemon link is down"
                    ),
                    None => return,
                },
            }
        }
    }
}

/// Runs one connection: sends `Hello`, then forwards events and commands until the
/// socket fails, the daemon hangs (see [`SILENCE_TIMEOUT`] and [`WRITE_TIMEOUT`]),
/// it speaks an unknown protocol, or the UI goes away.
/// `greeted` is set once the daemon's `Hello` (of our version) has been delivered.
pub async fn session<S: AsyncRead + AsyncWrite>(
    stream: S,
    inbox: &SharedInbox,
    wake: &Wake,
    commands: &mut mpsc::Receiver<ShellCommand>,
    greeted: &mut bool,
) -> Result<(), SessionError> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    send_line(
        &mut writer,
        &ShellCommand::Hello {
            version: IPC_VERSION,
        },
    )
    .await?;

    let mut lines = LineBuffer::new();
    let mut buf = vec![0_u8; 16 * 1024];
    let mut last_rx = Instant::now();
    let mut ping = tokio::time::interval_at(last_rx + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            read = reader.read(&mut buf) => {
                let n = read.map_err(|e| SessionError::Io(format!("read failed: {e}")))?;
                if n == 0 {
                    return Err(SessionError::Io("closed by daemon".into()));
                }
                last_rx = Instant::now();
                lines.push(&buf[..n]);
                loop {
                    match lines.next_line() {
                        Ok(Some(line)) => {
                            if deliver(&line, inbox, wake)? && !*greeted {
                                *greeted = true;
                                tracing::info!("carlinkd said hello");
                            }
                        }
                        Ok(None) => break,
                        Err(err) => tracing::warn!(%err, "dropped a malformed line from carlinkd"),
                    }
                }
            }
            cmd = commands.recv() => {
                match cmd {
                    Some(cmd) => send_line(&mut writer, &cmd).await?,
                    None => return Err(SessionError::AppGone),
                }
            }
            _ = ping.tick() => {
                if last_rx.elapsed() >= SILENCE_TIMEOUT {
                    return Err(SessionError::Io("the daemon stopped answering".into()));
                }
                send_line(&mut writer, &ShellCommand::Ping).await?;
            }
        }
    }
}

/// Hands one line from the daemon to the UI. Returns `Ok(true)` when it was the
/// daemon's `Hello`.
///
/// A line that does not parse is skipped. Only its length is logged: the parser's
/// error text can quote field values (a pairing code, a contact name), and those
/// stay out of the log.
fn deliver(line: &str, inbox: &SharedInbox, wake: &Wake) -> Result<bool, SessionError> {
    match decode_line::<ShellEvent>(line) {
        Ok(Some(ShellEvent::Hello { version })) if version != IPC_VERSION => {
            Err(SessionError::Protocol(format!(
                "carlinkd speaks protocol {version}, shell speaks {IPC_VERSION}"
            )))
        }
        // Only proves that the daemon lives, which reading it already did. Queued, the
        // pongs would push real answers out of a covered window's inbox.
        Ok(Some(ShellEvent::Pong)) => Ok(false),
        Ok(Some(event)) => {
            let hello = matches!(event, ShellEvent::Hello { .. });
            if post(inbox, ShellInput::Event(Box::new(event)), wake) {
                Ok(hello)
            } else {
                Err(SessionError::AppGone)
            }
        }
        Ok(None) => Ok(false),
        Err(_) => {
            tracing::warn!(
                line_bytes = line.len(),
                "ignored a message from carlinkd that does not parse"
            );
            Ok(false)
        }
    }
}

async fn send_line(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &ShellCommand,
) -> Result<(), SessionError> {
    let line = encode_line(message).map_err(|e| SessionError::Io(e.to_string()))?;
    match tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(line.as_bytes())).await {
        Ok(written) => written.map_err(|e| SessionError::Io(format!("write failed: {e}"))),
        Err(_) => Err(SessionError::Io("write timed out".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;

    /// A wake callback that does nothing.
    fn quiet_wake() -> Wake {
        Arc::new(|| {})
    }

    #[tokio::test]
    async fn hello_events_and_commands_flow_both_ways() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        // The test keeps one handle, the session gets the other (the "UI" side).
        let ui_side = inbox::shared();
        let thread_side = Arc::clone(&ui_side);
        let wake = quiet_wake();
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        cmd_tx.send(ShellCommand::Ping).await.expect("queue");

        let server = async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let (read, mut write) = socket.into_split();
            let mut reader = BufReader::new(read);
            let mut hello = String::new();
            reader.read_line(&mut hello).await.expect("hello");
            assert_eq!(hello, "{\"cmd\":\"hello\",\"version\":1}\n");
            let mut out = String::new();
            out.push_str("{\"event\":\"hello\",\"version\":1}\n");
            out.push_str("{\"event\":\"pong\"}\n"); // liveness only: not queued
            out.push_str("{\"event\":\"night_mode\",\"night\":true}\n");
            out.push_str("{\"event\":\"hologram\"}\n"); // unknown: ignored
            out.push_str("garbage\n"); // malformed: logged, skipped
            write.write_all(out.as_bytes()).await.expect("write");
            let mut ping = String::new();
            reader.read_line(&mut ping).await.expect("ping");
            assert_eq!(ping, "{\"cmd\":\"ping\"}\n");
            // Dropping the socket ends the session.
        };

        let stream = TcpStream::connect(addr).await.expect("connect");
        let mut greeted = false;
        let (result, ()) = tokio::join!(
            session(stream, &thread_side, &wake, &mut cmd_rx, &mut greeted),
            server
        );
        assert_eq!(result, Err(SessionError::Io("closed by daemon".into())));
        assert!(greeted);

        let got = inbox::lock(&ui_side).take();
        assert_eq!(
            got,
            vec![
                ShellInput::Event(Box::new(ShellEvent::Hello { version: 1 })),
                ShellInput::Event(Box::new(ShellEvent::NightMode { night: true })),
            ]
        );
    }

    #[tokio::test]
    async fn unknown_protocol_version_is_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ui_side = inbox::shared();
        let thread_side = Arc::clone(&ui_side);
        let wake = quiet_wake();
        let (_cmd_tx, mut cmd_rx) = mpsc::channel(1);
        let server = async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0_u8; 64];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(b"{\"event\":\"hello\",\"version\":9}\n")
                .await
                .expect("write");
        };
        let stream = TcpStream::connect(addr).await.expect("connect");
        let mut greeted = false;
        let (result, ()) = tokio::join!(
            session(stream, &thread_side, &wake, &mut cmd_rx, &mut greeted),
            server
        );
        assert!(matches!(result, Err(SessionError::Protocol(_))));
        assert!(!greeted, "a hello of another version is not a greeting");
        assert!(inbox::lock(&ui_side).take().is_empty());
    }

    #[tokio::test]
    async fn closing_the_ui_ends_the_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ui_side = inbox::shared();
        let thread_side = Arc::clone(&ui_side);
        let wake = quiet_wake();
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ShellCommand>(1);
        drop(cmd_tx);
        let server = async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0_u8; 64];
            let _ = socket.read(&mut buf).await;
            // Keep the socket open; the session must end on its own.
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let stream = TcpStream::connect(addr).await.expect("connect");
        let mut greeted = false;
        let (result, ()) = tokio::join!(
            session(stream, &thread_side, &wake, &mut cmd_rx, &mut greeted),
            server
        );
        assert_eq!(result, Err(SessionError::AppGone));
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_that_falls_silent_ends_the_session() {
        let ui_side = inbox::shared();
        let thread_side = Arc::clone(&ui_side);
        let wake = quiet_wake();
        let (_cmd_tx, mut cmd_rx) = mpsc::channel(1);
        let (stream, mut daemon) = tokio::io::duplex(4096);
        // Says hello, answers the first ping, then hangs with the socket open.
        let server = async {
            daemon
                .write_all(b"{\"event\":\"hello\",\"version\":1}\n")
                .await
                .expect("hello");
            tokio::time::sleep(PING_INTERVAL + Duration::from_millis(10)).await;
            daemon
                .write_all(b"{\"event\":\"pong\"}\n")
                .await
                .expect("pong");
        };
        let start = Instant::now();
        let mut greeted = false;
        let (result, ()) = tokio::join!(
            session(stream, &thread_side, &wake, &mut cmd_rx, &mut greeted),
            server
        );
        assert_eq!(
            result,
            Err(SessionError::Io("the daemon stopped answering".into()))
        );
        assert!(greeted);
        let took = start.elapsed();
        assert!(
            took > SILENCE_TIMEOUT + PING_INTERVAL && took <= SILENCE_TIMEOUT + PING_INTERVAL * 2,
            "counted from the last bytes received: {took:?}"
        );
        // The hello and the pings went out meanwhile.
        let mut got = vec![0_u8; 4096];
        let n = daemon.read(&mut got).await.expect("read");
        let sent = String::from_utf8_lossy(&got[..n]).into_owned();
        assert!(sent.matches("{\"cmd\":\"ping\"}\n").count() >= 3, "{sent}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_that_answers_pings_keeps_the_session() {
        let ui_side = inbox::shared();
        let thread_side = Arc::clone(&ui_side);
        let wake = quiet_wake();
        let (_cmd_tx, mut cmd_rx) = mpsc::channel(1);
        let (stream, daemon) = tokio::io::duplex(4096);
        let server = async move {
            let (read, mut write) = tokio::io::split(daemon);
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.expect("line") {
                if line.contains("ping") {
                    write
                        .write_all(b"{\"event\":\"pong\"}\n")
                        .await
                        .expect("pong");
                }
            }
        };
        let mut greeted = false;
        let session = session(stream, &thread_side, &wake, &mut cmd_rx, &mut greeted);
        tokio::select! {
            ended = session => panic!("ended: {ended:?}"),
            () = server => panic!("the shell closed the connection"),
            () = tokio::time::sleep(SILENCE_TIMEOUT * 10) => {}
        }
        assert!(inbox::lock(&ui_side).is_empty(), "pongs are not queued");
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_that_stops_reading_ends_the_session() {
        let ui_side = inbox::shared();
        let thread_side = Arc::clone(&ui_side);
        let wake = quiet_wake();
        let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
        // Room for the hello, not for the text after it.
        let (stream, _daemon) = tokio::io::duplex(64);
        let text = "x".repeat(200);
        cmd_tx
            .send(ShellCommand::TypeText { text })
            .await
            .expect("queue");
        let start = Instant::now();
        let mut greeted = false;
        let result = session(stream, &thread_side, &wake, &mut cmd_rx, &mut greeted).await;
        assert_eq!(result, Err(SessionError::Io("write timed out".into())));
        assert!(start.elapsed() < PING_INTERVAL);
    }

    #[test]
    fn dropped_ui_is_detected_before_posting() {
        let inbox = inbox::shared();
        let thread_side = Arc::clone(&inbox);
        assert!(post(&thread_side, ShellInput::Connected, &quiet_wake()));
        drop(inbox);
        assert!(!post(&thread_side, ShellInput::Connected, &quiet_wake()));
    }

    #[test]
    fn a_repeated_down_reason_is_reported_once() {
        let mut log = DownLog::default();
        let mismatch = "carlinkd speaks protocol 9, shell speaks 1";
        assert!(log.note(mismatch, true));
        assert!(!log.note(mismatch, true), "not every second");
        assert!(log.note("connect failed: refused", false));
        assert!(!log.note("connect failed: refused", false));
        assert!(log.note(mismatch, true), "a different reason in between");
        log.clear();
        assert!(log.note(mismatch, true), "news again after a good session");
    }

    #[test]
    fn deliver_reports_the_hello_and_skips_what_does_not_parse() {
        let ui_side = inbox::shared();
        let thread_side = Arc::clone(&ui_side);
        let wake = quiet_wake();
        assert_eq!(
            deliver("{\"event\":\"hello\",\"version\":1}", &thread_side, &wake),
            Ok(true)
        );
        assert_eq!(
            deliver("{\"event\":\"pong\"}", &thread_side, &wake),
            Ok(false)
        );
        // A known event with a wrongly typed field: skipped, nothing queued.
        assert_eq!(
            deliver(
                "{\"event\":\"night_mode\",\"night\":\"482913\"}",
                &thread_side,
                &wake
            ),
            Ok(false)
        );
        assert_eq!(inbox::lock(&ui_side).take().len(), 1, "only the hello");
    }

    #[test]
    fn what_the_car_reports_every_second_does_not_wake_the_screen() {
        let ui_side = inbox::shared();
        let thread_side = Arc::clone(&ui_side);
        let woken = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = Arc::clone(&woken);
        let wake: Wake = Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        let events = [
            ShellEvent::Vehicle {
                state: Box::default(),
                motion: carlink_core::MotionState::Moving,
            },
            ShellEvent::NightMode { night: true },
        ];
        for event in events {
            assert!(post(
                &thread_side,
                ShellInput::Event(Box::new(event)),
                &wake
            ));
        }
        assert_eq!(woken.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(inbox::lock(&ui_side).take().len(), 2);
    }

    #[test]
    fn a_turn_wakes_the_screen_only_with_another_number() {
        let mut inbox = inbox::Inbox::default();
        let mut news = |event| inbox.is_news(&ShellInput::Event(Box::new(event)));
        let turn = |metres| {
            let mut guidance = crate::demo::turn("turn");
            if let Some(now) = &mut guidance {
                now.metres_to_turn = Some(metres);
            }
            ShellEvent::Turns { guidance }
        };
        assert!(!news(ShellEvent::Turns { guidance: None }), "as before");
        assert!(news(turn(1_600)));
        assert!(!news(turn(1_590)), "1.0 mi and 1.6 km");
        assert!(news(turn(1_500)));
        // Nothing of it is on the screen over the map it comes from.
        let front = |app| ShellEvent::Foreground { app };
        assert!(news(front(carlink_core::AppId::Waze)));
        assert!(!news(turn(150)));
        assert!(news(front(carlink_core::AppId::Home)));
        assert!(news(turn(60)));
        assert!(news(ShellEvent::Turns { guidance: None }));
    }

    #[test]
    fn beside_an_app_a_turn_wakes_the_bar_only_for_what_the_bar_shows() {
        use carlink_core::AppId;
        use carlink_core::nav::NavApp;
        let mut inbox = inbox::Inbox::default();
        let mut news = |event| inbox.is_news(&ShellInput::Event(Box::new(event)));
        let turn = |metres, edit: fn(&mut carlink_core::nav::Guidance)| {
            let mut now = crate::demo::turn("turn").expect("a turn");
            now.metres_to_turn = Some(metres);
            edit(&mut now);
            ShellEvent::Turns {
                guidance: Some(now),
            }
        };
        let same = |_: &mut carlink_core::nav::Guidance| {};
        let front = |app| ShellEvent::Foreground { app };
        assert!(news(front(AppId::Android("com.spotify.music".into()))));
        assert!(news(turn(1_600, same)));
        // The daemon says it again each second.
        for _ in 0..60 {
            assert!(!news(turn(1_600, same)));
        }
        // Neither the road nor the rest of the drive is in the bar.
        assert!(!news(turn(1_600, |now| {
            now.turns[0].road = Some("Other Street".into());
            now.seconds_left = Some(60);
        })));
        assert!(news(turn(1_500, same)));
        // Only the unit on the screen counts, once it is known.
        let settings = |imperial_units| {
            ShellEvent::Settings(carlink_core::ipc::SettingsSnapshot {
                imperial_units,
                ..Default::default()
            })
        };
        assert!(news(settings(true)));
        news(turn(1_590, same));
        assert!(!news(turn(1_540, same)), "1.0 mi, 1.6 and 1.5 km");
        assert!(news(settings(false)));
        assert!(news(turn(1_600, same)));
        // A gap takes the number away, once.
        assert!(news(ShellEvent::Turns { guidance: None }));
        assert!(!news(ShellEvent::Turns { guidance: None }));
        // The other map has the bar beside it, the one of the turn has not.
        news(turn(1_600, same));
        assert!(news(front(AppId::GoogleMaps)));
        assert!(news(turn(300, same)));
        assert!(news(front(AppId::Waze)));
        assert!(!news(turn(150, same)));
        assert!(!news(ShellEvent::Turns { guidance: None }));
        // It comes and goes there with the app that leads the way.
        assert!(news(turn(150, |now| now.app = Some(NavApp::GoogleMaps))));
        assert!(news(turn(150, same)));
        assert!(!news(turn(60, same)));
        // During a call the turn is there above End.
        assert!(news(front(AppId::Android("com.spotify.music".into()))));
        let status = carlink_core::CallStatus::Active;
        assert!(news(ShellEvent::Call(carlink_core::CallState {
            status,
            ..Default::default()
        })));
        assert!(news(turn(300, same)));
    }

    #[test]
    fn without_the_side_bar_a_turn_wakes_nothing() {
        let mut inbox = inbox::Inbox::default();
        let input = |event| ShellInput::Event(Box::new(event));
        let turn = |metres| {
            let mut guidance = crate::demo::turn("turn");
            guidance.as_mut().expect("a turn").metres_to_turn = Some(metres);
            input(ShellEvent::Turns { guidance })
        };
        let app = carlink_core::AppId::YouTube;
        inbox.is_news(&input(ShellEvent::Foreground { app }));
        assert!(inbox.is_news(&turn(1_500)));
        assert!(!inbox.hide_bar(true));
        assert!(!inbox.is_news(&turn(300)));
        let call = ShellEvent::Call(Default::default());
        assert!(inbox.is_news(&input(call)), "it brings the bar back");
        // Nothing came between the last look and the picture with the bar, or a turn.
        assert!(!inbox.hide_bar(false));
        assert!(!inbox.hide_bar(true));
        inbox.push(turn(150));
        assert!(inbox.hide_bar(false), "it is drawn once more");
        assert!(!inbox.hide_bar(false));
        assert!(inbox.is_news(&turn(60)));
    }

    #[test]
    fn command_names_carry_no_payload() {
        let text = ShellCommand::TypeText {
            text: "secret words".into(),
        };
        assert_eq!(command_name(&text), "type_text");
        assert!(!command_name(&text).contains("secret"));
    }
}
