//! The car screen's connection: commands in, events out.
//!
//! A command must never hold up the next one of another kind, and a slow
//! player must not delay hanging up a call. So each kind of command has its
//! own queue, worked through in order, while searches and everything about
//! ending a call run on their own. Of the taps on apps and Home only the newest
//! counts, because Android can take a minute to start. Pings are answered at once.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use carlink_airplay::CarPlayHandle;
use carlink_apps::waydroid::AndroidHost;
use carlink_apps::{DestinationRouter, PairingManager, SpotifyAccounts};
use carlink_core::ipc::{
    CallCommand, DestinationInput, DictationCommand, IPC_VERSION, LineBuffer, MusicCommand,
    PairingCommand, SpotifyCommand, VideoCommand, decode_line, encode_line,
};
use carlink_core::nav::MapTurn;
use carlink_core::routine::RoutineCommand;
use carlink_core::wifi::WifiCommand;
use carlink_core::{
    AppId, AppLauncher, CoreError, Destination, DestinationSource, EventBus, FuelQuery,
    MusicPlayer, NavDelivery, NavOutcome, NavRequest, Navigator, ServiceError, ServiceResult,
    ShellCommand, ShellEvent, Shutdown, Telephony, ToastLevel, VideoPlayer, VoiceTrigger,
};
use carlink_phone::BluetoothPairing;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, Semaphore, broadcast, mpsc};

use crate::hub::{Hub, Snapshot};
use crate::places::{Places, without_place};
use crate::settings::Settings;
use crate::watch::gate;
use crate::wifi::Wifi;

/// A shell that says nothing at first, or stops reading, is dropped.
const HELLO_WAIT: Duration = Duration::from_secs(5);
const WRITE_WAIT: Duration = Duration::from_secs(5);

/// Commands waiting in one queue, and searches running at once.
const QUEUE: usize = 16;

const RECENTS: usize = 50;
const RESULTS: usize = 20;

/// Everything a command can reach.
pub struct Services {
    pub hub: Arc<Hub>,
    pub events: EventBus,
    pub settings: Arc<Settings>,
    /// Asks for a new settings summary.
    pub refresh: Arc<Notify>,
    pub triggers: mpsc::Sender<VoiceTrigger>,
    pub navigator: Arc<dyn Navigator>,
    pub music: Arc<dyn MusicPlayer>,
    pub video: Arc<dyn VideoPlayer>,
    pub launcher: Arc<dyn AppLauncher>,
    pub telephony: Arc<dyn Telephony>,
    pub carplay: CarPlayHandle,
    pub router: DestinationRouter,
    pub pairing: PairingManager,
    pub bluetooth: BluetoothPairing,
    pub spotify: SpotifyAccounts,
    /// Hears of the colours the owner chose.
    pub android: Arc<dyn AndroidHost>,
    pub wifi: Wifi,
    pub places: Arc<Places>,
    /// Told when the owner has removed something that has good copies.
    pub removed: Arc<Notify>,
}

/// Opens the listener. Only a loopback address is accepted: the protocol has
/// no password.
pub async fn bind(addr: &str) -> anyhow::Result<TcpListener> {
    let addr: SocketAddr = addr.parse()?;
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "shell.ipc_addr must be a loopback address"
    );
    Ok(TcpListener::bind(addr).await?)
}

/// Serves shells until shutdown.
pub async fn serve(to: Arc<Services>, listener: TcpListener, mut shutdown: Shutdown) {
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let (to, mut stop) = (to.clone(), shutdown.clone());
                    tokio::spawn(async move {
                        tokio::select! {
                            () = stop.wait() => {}
                            ended = connection(to, stream) => match ended {
                                Ok(()) => tracing::info!("the shell disconnected"),
                                Err(e) => tracing::warn!(error = %e, "shell connection closed"),
                            }
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "accepting a shell failed");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }
}

async fn connection(to: Arc<Services>, stream: TcpStream) -> Result<(), CoreError> {
    let failed = |e: std::io::Error| CoreError::Ipc(e.to_string());
    stream.set_nodelay(true).map_err(failed)?;
    let (mut reader, mut writer) = stream.into_split();
    let mut lines = LineBuffer::new();
    let mut buf = vec![0_u8; 16 * 1024];

    // Hello first. Anything else, such as a web page trying its luck with an
    // HTTP request, is closed without an answer.
    let hello = tokio::time::timeout(HELLO_WAIT, async {
        loop {
            if let Some(line) = lines.next_line()? {
                return Ok::<_, CoreError>(line);
            }
            match reader.read(&mut buf).await.map_err(failed)? {
                0 => return Err(CoreError::Ipc("closed before Hello".into())),
                n => lines.push(&buf[..n]),
            }
        }
    })
    .await
    .map_err(|_| CoreError::Ipc("no Hello in time".into()))??;
    let Some(ShellCommand::Hello { version }) = decode_line(&hello)? else {
        return Err(CoreError::Ipc("the first message was not Hello".into()));
    };
    write(
        &mut writer,
        &ShellEvent::Hello {
            version: IPC_VERSION,
        },
    )
    .await?;
    if version != IPC_VERSION {
        return Err(CoreError::Ipc(format!(
            "the shell speaks protocol {version}, this daemon {IPC_VERSION}"
        )));
    }
    tracing::info!("the shell is connected");

    let (reply, replies) = mpsc::channel(64);
    let lanes = Lanes::start(&to, &reply);
    lanes.dispatch(ShellCommand::GetRecents).await;
    let hub = to.hub.clone();
    let mut sender = tokio::spawn(send(hub, writer, replies));
    loop {
        tokio::select! {
            ended = &mut sender => {
                return ended.unwrap_or_else(|e| Err(CoreError::Ipc(e.to_string())));
            }
            read = reader.read(&mut buf) => {
                let n = read.map_err(failed)?;
                if n == 0 {
                    sender.abort();
                    return Ok(());
                }
                lines.push(&buf[..n]);
                loop {
                    match lines.next_line() {
                        Ok(Some(line)) => match decode_line::<ShellCommand>(&line) {
                            Ok(Some(command)) => lanes.dispatch(command).await,
                            Ok(None) => {}
                            // The parser's text can quote what was typed.
                            Err(_) => tracing::warn!(bytes = line.len(), "ignored a malformed command"),
                        },
                        Ok(None) => break,
                        Err(e) => tracing::warn!(error = %e, "ignored a malformed line"),
                    }
                }
            }
        }
    }
}

/// Writes the state, then every change and every answer.
async fn send(
    hub: Arc<Hub>,
    mut writer: OwnedWriteHalf,
    mut replies: mpsc::Receiver<ShellEvent>,
) -> Result<(), CoreError> {
    let mut changes = replay(&hub, &mut writer).await?;
    loop {
        tokio::select! {
            reply = replies.recv() => match reply {
                Some(event) => write(&mut writer, &event).await?,
                None => return Ok(()),
            },
            change = changes.recv() => match change {
                Ok(event) => write(&mut writer, &event).await?,
                Err(RecvError::Lagged(lost)) => {
                    tracing::warn!(lost, "the shell is behind; sending the whole state");
                    changes = replay(&hub, &mut writer).await?;
                }
                Err(RecvError::Closed) => return Ok(()),
            },
        }
    }
}

async fn replay(
    hub: &Hub,
    writer: &mut OwnedWriteHalf,
) -> Result<broadcast::Receiver<Arc<ShellEvent>>, CoreError> {
    let (state, changes) = hub.attach();
    for event in &state {
        write(writer, event).await?;
    }
    Ok(changes)
}

async fn write(writer: &mut OwnedWriteHalf, event: &ShellEvent) -> Result<(), CoreError> {
    let blank = without_place(event);
    let event = blank.as_ref().unwrap_or(event);
    let line = match encode_line(event) {
        Ok(line) => line,
        Err(e) => {
            // One answer that is too long must not cost the connection.
            tracing::warn!(error = %e, "event not sent");
            return Ok(());
        }
    };
    match tokio::time::timeout(WRITE_WAIT, writer.write_all(line.as_bytes())).await {
        Ok(done) => done.map_err(|e| CoreError::Ipc(e.to_string())),
        Err(_) => Err(CoreError::Ipc("the shell stopped reading".into())),
    }
}

/// Which queue a command waits in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// Done on the spot.
    Now,
    /// Runs beside everything else.
    Free,
    Music,
    Video,
    Phone,
    /// Apps and Home: a newer tap replaces the one before.
    Front,
    /// Navigation and typing.
    Screen,
    Setup,
}

fn lane(command: &ShellCommand) -> Lane {
    use ShellCommand as C;
    match command {
        C::Hello { .. }
        | C::Ping
        | C::ScreenChanged { .. }
        | C::Assistant { .. }
        | C::Dictate { .. }
        | C::GetSettings
        | C::Spotify(SpotifyCommand::GetStatus) => Lane::Now,
        C::Suggest { .. }
        | C::FindFuel { .. }
        | C::GetRecents
        // The CarPlay session takes one request at a time by itself.
        | C::SwitchScreenSize
        // Only passed on: the Wi-Fi has a queue of its own.
        | C::Wifi(_)
        | C::Music(
            MusicCommand::Search { .. }
            | MusicCommand::Browse { .. }
            | MusicCommand::Picture { .. },
        )
        | C::Video(VideoCommand::Search { .. })
        | C::Spotify(SpotifyCommand::SignIn { .. })
        | C::Call(
            CallCommand::FindContacts { .. }
            | CallCommand::ReadLists
            | CallCommand::Answer
            | CallCommand::HangUp
            | CallCommand::HangUpAll
            | CallCommand::RejectWaiting,
        ) => Lane::Free,
        // It must not wait behind a command that hangs, nor hold up the ones after it.
        C::RestartApp { app } if is_music(app) => Lane::Free,
        C::RestartAll => Lane::Free,
        // A page that hangs must not hold up anything else.
        C::AccountBack => Lane::Free,
        C::Music(_) => Lane::Music,
        C::Video(_) => Lane::Video,
        C::Call(_) => Lane::Phone,
        C::Launch { .. } | C::RestartApp { .. } | C::GoHome => Lane::Front,
        C::Navigate { .. }
        | C::CancelNavigation
        | C::ResolveArrival { .. }
        | C::TurnMapWithCar
        | C::Routine(RoutineCommand::Go { .. })
        | C::TypeText { .. } => Lane::Screen,
        C::Routine(_)
        | C::Pairing(_) | C::SetSetting { .. } | C::Zoom { .. } => Lane::Setup,
    }
}

/// Spotify is no app of Android: the player is a part of this daemon.
fn is_music(app: &AppId) -> bool {
    matches!(app, AppId::Spotify | AppId::NowPlaying)
}

/// Whether nothing of this shall stay, in the good copies too.
fn removes(command: &ShellCommand) -> bool {
    type C = ShellCommand;
    matches!(
        command,
        C::Wifi(WifiCommand::Forget { .. })
            | C::Pairing(PairingCommand::ForgetBluetoothDevice { .. })
            | C::Routine(RoutineCommand::Delete { .. } | RoutineCommand::DeleteAll)
    )
}

/// Whether a command of another queue brings up an app itself, so that a launch
/// still under way is no longer wanted.
fn replaces_launch(command: &ShellCommand) -> bool {
    match command {
        ShellCommand::Navigate { action, .. } => *action != carlink_core::NavAction::Save,
        ShellCommand::ResolveArrival { accept, .. } => *accept,
        ShellCommand::Routine(RoutineCommand::Go { .. }) => true,
        ShellCommand::Video(VideoCommand::Play { .. }) => true,
        _ => false,
    }
}

/// What the driver reads before the reason when the command `name` failed.
fn trouble(name: &str) -> &'static str {
    match name {
        "launch" => "Could not open the app",
        "restart_app" | "restart_all" => "Could not restart",
        "turn_map_with_car" => "Could not turn the map",
        "zoom" => "Could not change the size of the apps",
        "switch_screen_size" => "Could not change the size",
        "account_back" => "Could not go back",
        "go_home" => "Could not go to the home screen",
        "suggest" => "Could not look up places",
        "cancel_navigation" => "Could not stop the navigation",
        "find_fuel" => "Could not find fuel stations",
        // The answer of `navigate` carries its own failure; what is left is the list.
        "navigate" | "get_recents" => "Could not load the last destinations",
        "resolve_arrival" | "routine.go" => "Could not start the navigation",
        "routine" => "Could not change the places",
        "type_text" => "Could not type the text",
        "music.search" => "Could not search for music",
        "music.play" | "music.resume" | "music.radio" => "Could not play the music",
        "music.queue" => "Could not add to the queue",
        "music.set_liked" => "Could not change your library",
        "video.search" => "Could not search for videos",
        "video.play" | "video.resume" => "Could not play the video",
        "call.dial" => "Could not place the call",
        "call.answer" => "Could not answer the call",
        "call.hang_up" | "call.hang_up_all" => "Could not end the call",
        "call.reject_waiting" => "Could not reject the call",
        "call.swap" => "Could not switch between the calls",
        "call.dtmf" => "Could not send the digits",
        "call.set_muted" => "Could not mute or unmute the call",
        "call.find_contacts" => "Could not search the contacts",
        "call.read_lists" => "Could not ask the phone",
        "pairing" => "Pairing did not work",
        "wifi" => "Could not change the Wi-Fi",
        "set_setting" => "Setting not saved",
        music if music.starts_with("music.") => "Could not control the music",
        video if video.starts_with("video.") => "Could not control the video",
        _ => "That did not work",
    }
}

fn failure(command: &str, error: ServiceError) -> ShellEvent {
    ShellEvent::CommandFailed {
        command: command.to_owned(),
        error: error.context(trouble(command)),
    }
}

/// The name in `CommandFailed` and in the log; never what was typed.
fn name(command: &ShellCommand) -> &'static str {
    use ShellCommand as C;
    match command {
        C::Hello { .. } => "hello",
        C::Launch { .. } => "launch",
        C::RestartApp { .. } => "restart_app",
        C::RestartAll => "restart_all",
        C::TurnMapWithCar => "turn_map_with_car",
        C::GoHome => "go_home",
        C::Zoom { .. } => "zoom",
        C::SwitchScreenSize => "switch_screen_size",
        C::AccountBack => "account_back",
        C::ScreenChanged { .. } => "screen_changed",
        C::Suggest { .. } => "suggest",
        C::Navigate { .. } => "navigate",
        C::CancelNavigation => "cancel_navigation",
        C::FindFuel { .. } => "find_fuel",
        C::GetRecents => "get_recents",
        C::ResolveArrival { .. } => "resolve_arrival",
        C::TypeText { .. } => "type_text",
        C::Music(m) => match m {
            MusicCommand::Search { .. } => "music.search",
            MusicCommand::Play { .. } => "music.play",
            MusicCommand::Queue { .. } => "music.queue",
            MusicCommand::Pause => "music.pause",
            MusicCommand::Resume => "music.resume",
            MusicCommand::Next => "music.next",
            MusicCommand::Previous => "music.previous",
            MusicCommand::Seek { .. } => "music.seek",
            MusicCommand::SetVolume { .. } => "music.set_volume",
            MusicCommand::SetLiked { .. } => "music.set_liked",
            MusicCommand::SetShuffle { .. } => "music.set_shuffle",
            MusicCommand::SetRepeat { .. } => "music.set_repeat",
            MusicCommand::Browse { .. } => "music.browse",
            MusicCommand::Radio { .. } => "music.radio",
            MusicCommand::Picture { .. } => "music.picture",
        },
        C::Video(v) => match v {
            VideoCommand::Search { .. } => "video.search",
            VideoCommand::Play { .. } => "video.play",
            VideoCommand::Pause => "video.pause",
            VideoCommand::Resume => "video.resume",
            VideoCommand::SetMuted { .. } => "video.set_muted",
            VideoCommand::SetVolume { .. } => "video.set_volume",
            VideoCommand::Seek { .. } => "video.seek",
            VideoCommand::Next => "video.next",
            VideoCommand::Previous => "video.previous",
            VideoCommand::Back => "video.back",
            VideoCommand::LeaveField => "video.leave_field",
            VideoCommand::SetFullscreen { .. } => "video.set_fullscreen",
            VideoCommand::Close => "video.close",
        },
        C::Call(c) => match c {
            CallCommand::Dial { .. } => "call.dial",
            CallCommand::Answer => "call.answer",
            CallCommand::HangUp => "call.hang_up",
            CallCommand::RejectWaiting => "call.reject_waiting",
            CallCommand::Swap => "call.swap",
            CallCommand::HangUpAll => "call.hang_up_all",
            CallCommand::Dtmf { .. } => "call.dtmf",
            CallCommand::SetMuted { .. } => "call.set_muted",
            CallCommand::SetAudio { .. } => "call.set_audio",
            CallCommand::FindContacts { .. } => "call.find_contacts",
            CallCommand::ReadLists => "call.read_lists",
        },
        C::Spotify(SpotifyCommand::SignIn { .. }) => "spotify.sign_in",
        C::Spotify(SpotifyCommand::GetStatus) => "spotify.get_status",
        C::Pairing(_) => "pairing",
        C::Wifi(_) => "wifi",
        C::Routine(RoutineCommand::Go { .. }) => "routine.go",
        C::Routine(_) => "routine",
        C::Assistant { .. } => "assistant",
        C::Dictate { .. } => "dictate",
        C::SetSetting { .. } => "set_setting",
        C::GetSettings => "get_settings",
        C::Ping => "ping",
    }
}

/// A command and the app that was in front when it came: typed text is meant for
/// that one, whatever a slow launch brings to the front meanwhile.
type Queued = (ShellCommand, AppId);

/// Works through the taps on apps and Home. A newer one ends the one before,
/// but the same tap again changes nothing: an impatient driver must not start
/// the wait for Android anew each time. `None` ends it without a successor.
async fn newest_tap(
    to: Arc<Services>,
    reply: mpsc::Sender<ShellEvent>,
    mut taps: mpsc::Receiver<Option<Queued>>,
) {
    let mut next = taps.recv().await;
    while let Some(tap) = next {
        let Some((command, front)) = tap else {
            next = taps.recv().await;
            continue;
        };
        let current = command.clone();
        let work = run(&to, command, &front, &reply);
        tokio::pin!(work);
        next = loop {
            tokio::select! {
                biased;
                Some(newer) = taps.recv() => {
                    if !matches!(&newer, Some((command, _)) if *command == current) {
                        break Some(newer);
                    }
                }
                () = &mut work => break taps.recv().await,
            }
        };
    }
}

/// The newest navigation that waits or runs.
type LastRoute = Arc<Mutex<Option<ShellCommand>>>;

fn lock(last: &LastRoute) -> MutexGuard<'_, Option<ShellCommand>> {
    last.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `command` asks for the route that is on its way already: a second tap
/// must not send the link into the route again. The first request has the answer.
fn same_route(last: &LastRoute, command: &ShellCommand) -> bool {
    type C = ShellCommand;
    let mut last = lock(last);
    let same = matches!(
        (&*last, command),
        (
            Some(C::Navigate { input: i, app: a, action: t, .. }),
            C::Navigate { input, app, action, .. },
        ) if (i, a, t) == (input, app, action)
    );
    if !same {
        *last = matches!(command, C::Navigate { .. }).then(|| command.clone());
    }
    same
}

/// The queues of one connection. They end with it, after their last command.
struct Lanes {
    to: Arc<Services>,
    reply: mpsc::Sender<ShellEvent>,
    free: Arc<Semaphore>,
    music: mpsc::Sender<Queued>,
    video: mpsc::Sender<Queued>,
    phone: mpsc::Sender<Queued>,
    front: mpsc::Sender<Option<Queued>>,
    screen: mpsc::Sender<Queued>,
    route: LastRoute,
    setup: mpsc::Sender<Queued>,
}

impl Lanes {
    fn start(to: &Arc<Services>, reply: &mpsc::Sender<ShellEvent>) -> Self {
        let route = LastRoute::default();
        let queue = || {
            let (tx, mut rx) = mpsc::channel::<Queued>(QUEUE);
            let (to, reply, route) = (to.clone(), reply.clone(), route.clone());
            tokio::spawn(async move {
                while let Some((command, front)) = rx.recv().await {
                    let done = Some(command.clone());
                    run(&to, command, &front, &reply).await;
                    // A navigation is told apart by the number of its request.
                    lock(&route).take_if(|last| Some(&*last) == done.as_ref());
                }
            });
            tx
        };
        let (front, taps) = mpsc::channel(QUEUE);
        tokio::spawn(newest_tap(to.clone(), reply.clone(), taps));
        Self {
            to: to.clone(),
            reply: reply.clone(),
            free: Arc::new(Semaphore::new(QUEUE)),
            music: queue(),
            video: queue(),
            phone: queue(),
            front,
            screen: queue(),
            setup: queue(),
            route,
        }
    }

    async fn dispatch(&self, command: ShellCommand) {
        let front = self.to.hub.read(Snapshot::front);
        if replaces_launch(&command) {
            let _ = self.front.try_send(None);
        }
        let queue = match lane(&command) {
            Lane::Now => return at_once(&self.to, command, &self.reply).await,
            Lane::Free => {
                let what = name(&command);
                let Ok(permit) = self.free.clone().try_acquire_owned() else {
                    return self.busy(what).await;
                };
                let (to, reply) = (self.to.clone(), self.reply.clone());
                tokio::spawn(async move {
                    run(&to, command, &front, &reply).await;
                    drop(permit);
                });
                return;
            }
            Lane::Music => &self.music,
            Lane::Video => &self.video,
            Lane::Phone => &self.phone,
            Lane::Front => {
                let what = name(&command);
                if self.front.try_send(Some((command, front))).is_err() {
                    self.busy(what).await;
                }
                return;
            }
            Lane::Screen => {
                if same_route(&self.route, &command) {
                    tracing::info!("the same destination is on its way already");
                    return;
                }
                &self.screen
            }
            Lane::Setup => &self.setup,
        };
        if let Err(e) = queue.try_send((command, front)) {
            self.busy(name(&e.into_inner().0)).await;
        }
    }

    async fn busy(&self, command: &str) {
        tracing::warn!(command, "command dropped: too many are waiting");
        let failed = ShellEvent::CommandFailed {
            command: command.to_owned(),
            error: ServiceError::unavailable("still busy with the last tap"),
        };
        let _ = self.reply.send(failed).await;
    }
}

/// Commands that only pass something on.
async fn at_once(to: &Services, command: ShellCommand, reply: &mpsc::Sender<ShellEvent>) {
    let trigger = match command {
        ShellCommand::Ping => {
            let _ = reply.send(ShellEvent::Pong).await;
            return;
        }
        ShellCommand::ScreenChanged { app } => return to.hub.own_screen(app, &to.events),
        ShellCommand::GetSettings => {
            if let Some(settings) = to.hub.read(|s| s.settings.clone()) {
                let _ = reply.send(ShellEvent::Settings(settings)).await;
            }
            return to.refresh.notify_one();
        }
        ShellCommand::Spotify(SpotifyCommand::GetStatus) => {
            let _ = reply.send(ShellEvent::Spotify(to.spotify.status())).await;
            return;
        }
        ShellCommand::Assistant { start: true } => VoiceTrigger::Activate,
        ShellCommand::Dictate {
            op: DictationCommand::Start,
        } => VoiceTrigger::Dictate,
        ShellCommand::Dictate {
            op: DictationCommand::Stop,
        } => VoiceTrigger::DictateStop,
        ShellCommand::Assistant { start: false }
        | ShellCommand::Dictate {
            op: DictationCommand::Cancel,
        } => VoiceTrigger::Cancel,
        // A second Hello, and the commands of the other lanes.
        _ => return,
    };
    if to.triggers.try_send(trigger).is_err() {
        to.events
            .toast(ToastLevel::Warning, "The assistant is not ready");
    }
}

/// Runs one command and reports a failure that has no answer of its own.
async fn run(
    to: &Services,
    command: ShellCommand,
    front: &AppId,
    reply: &mpsc::Sender<ShellEvent>,
) {
    let what = name(&command);
    let removes = removes(&command);
    let result = match command {
        // The answers of these carry the failure themselves.
        ShellCommand::Navigate {
            request_id,
            input,
            app,
            action,
        } => {
            let result = navigate(to, input, app, action).await;
            if let Err(e) = &result {
                tracing::warn!(error = %e, "navigation failed");
            }
            let _ = reply
                .send(ShellEvent::NavResult { request_id, result })
                .await;
            recents(to, reply).await
        }
        ShellCommand::Spotify(SpotifyCommand::SignIn { account }) => {
            if let Err(e) = to.spotify.sign_in(account).await {
                tracing::warn!(error = %e, "Spotify sign-in failed");
                to.events.toast(ToastLevel::Error, e.message());
            }
            Ok(())
        }
        command => perform(to, command, front, reply).await,
    };
    if removes && result.is_ok() {
        to.removed.notify_one();
    }
    if let Err(error) = result {
        tracing::warn!(command = what, error = %error, "command failed");
        let _ = reply.send(failure(what, error)).await;
    }
}

async fn perform(
    to: &Services,
    command: ShellCommand,
    front: &AppId,
    reply: &mpsc::Sender<ShellEvent>,
) -> ServiceResult<()> {
    let answer = match command {
        ShellCommand::Launch { app } => {
            if app.is_video() {
                gate(&to.hub, |g| g.1, "Video")?;
            }
            return to.launcher.launch(app).await;
        }
        ShellCommand::RestartApp { app } if is_music(&app) => return restart_music(to).await,
        ShellCommand::RestartApp { app } => {
            if app.is_video() {
                gate(&to.hub, |g| g.1, "Video")?;
            }
            return to.launcher.restart(app).await;
        }
        ShellCommand::RestartAll => {
            let music = restart_music(to).await;
            to.launcher.restart_all().await?;
            return match music {
                // Spotify is turned off, or plays on another device.
                Err(ServiceError::NotSupported(_)) => Ok(()),
                music => music,
            };
        }
        ShellCommand::TurnMapWithCar => {
            let text = match to.navigator.turn_map_with_car().await? {
                MapTurn::BackToCar => "The map follows the car. Still north up? Tap Fix",
                MapTurn::NorthUpOff => "Waze turns the map with the car",
            };
            // The map is in front, and over an app only a warning is shown.
            to.events.toast(ToastLevel::Warning, text);
            return Ok(());
        }
        ShellCommand::GoHome => return to.launcher.go_home().await,
        ShellCommand::AccountBack => {
            let account = |s: &Snapshot| s.front() == AppId::StarlinkAccount;
            let went = to.launcher.account_back().await?;
            // Home may have been tapped while the page took its time.
            if went || !to.hub.read(account) {
                return Ok(());
            }
            return to.launcher.launch(AppId::Starlink).await;
        }
        ShellCommand::Zoom { percent } => return zoom(to, percent, front).await,
        ShellCommand::SwitchScreenSize => return to.carplay.request_view_area().await,
        ShellCommand::Suggest {
            request_id,
            text,
            session,
        } => ShellEvent::Suggestions {
            request_id,
            items: to.navigator.suggest(&text, &session, None).await?,
        },
        ShellCommand::FindFuel { request_id } => ShellEvent::Places {
            request_id,
            items: to.navigator.find_fuel(FuelQuery::default()).await?,
        },
        ShellCommand::GetRecents => return recents(to, reply).await,
        ShellCommand::CancelNavigation => return to.navigator.cancel().await,
        ShellCommand::ResolveArrival { id, accept } => {
            to.hub.arrival_done(accept);
            let outcome = to.router.resolve_arrival(id, accept).await?;
            return match outcome.status {
                NavDelivery::Failed => Err(ServiceError::Backend(
                    outcome
                        .reason
                        .unwrap_or_else(|| "navigation did not start".into()),
                )),
                _ => recents(to, reply).await,
            };
        }
        ShellCommand::TypeText { text } => return type_text(to, &text, front).await,
        ShellCommand::Music(command) => return music(to, command, reply).await,
        ShellCommand::Video(command) => return video(to, command, reply).await,
        ShellCommand::Call(command) => return call(to, command, reply).await,
        ShellCommand::Pairing(command) => return pairing(to, command).await,
        ShellCommand::Wifi(command) => {
            // Only with the keyboard there is something new to type.
            let typed = matches!(&command, WifiCommand::Join { password, hidden, .. }
                if *hidden || password.is_some());
            let gate = if typed {
                gate(&to.hub, |g| g.0, "The keyboard")
            } else {
                Ok(())
            };
            let done = gate.and_then(|()| to.wifi.send(command));
            if done.is_err() {
                // The screen already shows what it asked for.
                let wifi = to.hub.read(|s| s.wifi.clone());
                to.hub.tell(ShellEvent::Wifi(wifi));
            }
            return done;
        }
        ShellCommand::Routine(command) => {
            // The card asks for no list, and the settings for one after each change.
            let listed = !matches!(
                command,
                RoutineCommand::Go { .. } | RoutineCommand::Close { .. }
            );
            let done = to.places.perform(command).await;
            if listed {
                let _ = reply.send(to.places.list().await).await;
            }
            return done;
        }
        ShellCommand::SetSetting { key, value } => {
            let result = to.settings.set(&key, value).await;
            // Also when it could not be saved: the screen has it already.
            if key == "shell.theme" {
                to.android.set_theme(to.settings.current().shell.theme);
            }
            if key == "shell.map_quality" {
                let quality = to.settings.current().shell.map_quality;
                to.android.set_map_quality(quality).await;
            }
            if key == crate::settings::SHORTS_AUTOPLAY {
                let on = to.settings.current().apps.youtube.shorts_autoplay;
                to.video.set_shorts_autoplay(on);
            }
            to.refresh.notify_one();
            return result;
        }
        // Done in `at_once` and `run`.
        ShellCommand::Hello { .. }
        | ShellCommand::Ping
        | ShellCommand::ScreenChanged { .. }
        | ShellCommand::Assistant { .. }
        | ShellCommand::Dictate { .. }
        | ShellCommand::GetSettings
        | ShellCommand::Spotify(_)
        | ShellCommand::Navigate { .. } => return Ok(()),
    };
    let _ = reply.send(answer).await;
    Ok(())
}

/// The player needs some seconds to be there again, and shows no sign of it. It tells
/// when it is.
async fn restart_music(to: &Services) -> ServiceResult<()> {
    to.music.restart().await?;
    to.events.toast(ToastLevel::Info, "Spotify restarts");
    Ok(())
}

async fn recents(to: &Services, reply: &mpsc::Sender<ShellEvent>) -> ServiceResult<()> {
    let items = to.navigator.recents(RECENTS).await?;
    let _ = reply.send(ShellEvent::Recents { items }).await;
    Ok(())
}

async fn navigate(
    to: &Services,
    input: DestinationInput,
    app: Option<carlink_core::NavApp>,
    action: carlink_core::NavAction,
) -> ServiceResult<NavOutcome> {
    let source = DestinationSource::Screen;
    let destination = match input {
        DestinationInput::Text { text } => {
            let text = text.trim();
            if text.is_empty() {
                return Err(ServiceError::invalid("no destination given"));
            }
            Destination::from_query(text, source)
        }
        DestinationInput::Suggestion {
            suggestion,
            session,
        } => match suggestion.location {
            Some(point) => Destination::from_coords(suggestion.title, point, source),
            None => to
                .navigator
                .resolve_suggestion(&suggestion, &session)
                .await?
                .to_destination(source),
        },
        DestinationInput::Place { place } => place.to_destination(source),
        DestinationInput::Known { destination } => destination,
    };
    to.navigator
        .navigate(NavRequest {
            destination,
            app: app.or(Some(to.settings.current().nav.default_app)),
            action,
            // Tapped on the screen: that is the confirmation.
            replace_active: true,
        })
        .await
}

/// How large the app in front draws. For the Android apps it is kept.
async fn zoom(to: &Services, percent: u16, front: &AppId) -> ServiceResult<()> {
    let kept = match front {
        AppId::YouTube | AppId::Browser | AppId::StarlinkAccount => Ok(()),
        _ => {
            let kept = to.settings.set("shell.app_size_pct", percent.into()).await;
            to.refresh.notify_one();
            kept
        }
    };
    to.launcher.set_zoom(percent).await?;
    kept
}

/// Types into the app in front, which must still be `meant`.
async fn type_text(to: &Services, text: &str, meant: &AppId) -> ServiceResult<()> {
    gate(&to.hub, |g| g.0, "The keyboard")?;
    let front = to.hub.read(Snapshot::front);
    if front != *meant {
        return Err(ServiceError::denied("another app is in front now"));
    }
    match front {
        AppId::YouTube => to.video.type_text(text).await,
        AppId::Waze | AppId::GoogleMaps | AppId::Android(_) => to.router.type_text(text).await,
        AppId::Browser | AppId::StarlinkAccount => {
            to.launcher.type_into_sign_in(text).await?;
            to.hub.sign_in_field_left();
            Ok(())
        }
        _ => Err(ServiceError::invalid("no app with a text field is open")),
    }
}

async fn music(
    to: &Services,
    command: MusicCommand,
    reply: &mpsc::Sender<ShellEvent>,
) -> ServiceResult<()> {
    let music = &to.music;
    match command {
        MusicCommand::Search { request_id, query } => {
            let items = music.search(&query, &[], RESULTS).await?;
            let _ = reply
                .send(ShellEvent::MusicResults { request_id, items })
                .await;
            Ok(())
        }
        MusicCommand::Play { target } => music.play(target).await.map(drop),
        MusicCommand::Queue { target } => {
            let item = music.queue(target).await?;
            to.events
                .toast(ToastLevel::Info, format!("Added to queue: {}", item.title));
            Ok(())
        }
        MusicCommand::Pause => music.pause().await,
        MusicCommand::Resume => music.resume().await,
        MusicCommand::Next => music.next().await,
        MusicCommand::Previous => music.previous().await,
        MusicCommand::Seek { to } => music.seek(to).await,
        MusicCommand::SetVolume { percent } => music.set_volume(percent).await,
        MusicCommand::SetLiked { liked } => music.set_liked(liked).await,
        MusicCommand::SetShuffle { on } => music.set_shuffle(on).await,
        MusicCommand::SetRepeat { mode } => music.set_repeat(mode).await,
        MusicCommand::Browse { request_id, uri } => {
            let result = music.browse(&uri).await.map(Box::new);
            let _ = reply
                .send(ShellEvent::MusicPage { request_id, result })
                .await;
            Ok(())
        }
        MusicCommand::Radio { uri } => music.radio(&uri).await,
        MusicCommand::Picture { url } => {
            use base64::Engine as _;
            // A missing cover is no error for the owner: the shell draws a note.
            let data = match music.picture(&url).await {
                Ok(bytes) => Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                Err(e) => {
                    tracing::debug!(error = %e, "no cover");
                    None
                }
            };
            let _ = reply.send(ShellEvent::Picture { url, data }).await;
            Ok(())
        }
    }
}

async fn video(
    to: &Services,
    command: VideoCommand,
    reply: &mpsc::Sender<ShellEvent>,
) -> ServiceResult<()> {
    let video = &to.video;
    match command {
        VideoCommand::Search { request_id, query } => {
            let items = video.search(&query, RESULTS).await?;
            let _ = reply
                .send(ShellEvent::VideoResults { request_id, items })
                .await;
            Ok(())
        }
        VideoCommand::Play { target } => {
            gate(&to.hub, |g| g.1, "Video")?;
            video.play(target).await?;
            to.launcher.launch(AppId::YouTube).await
        }
        VideoCommand::Resume => {
            gate(&to.hub, |g| g.1, "Video")?;
            video.resume().await
        }
        VideoCommand::Pause => video.pause().await,
        VideoCommand::SetMuted { muted } => video.set_muted(muted).await,
        VideoCommand::SetVolume { percent } => video.set_volume(percent).await,
        VideoCommand::Seek { to } => video.seek(to).await,
        VideoCommand::Next => video.next().await,
        VideoCommand::Previous => video.previous().await,
        VideoCommand::Back => {
            if video.back().await? {
                Ok(())
            } else {
                to.launcher.go_home().await
            }
        }
        VideoCommand::LeaveField if to.hub.read(Snapshot::front).is_web_page() => {
            to.launcher.leave_sign_in_field().await?;
            to.hub.sign_in_field_left();
            Ok(())
        }
        VideoCommand::LeaveField => video.leave_field().await,
        VideoCommand::SetFullscreen { fullscreen } => {
            // A window that nobody sees cannot fill the screen.
            let elsewhere = to.hub.read(Snapshot::front) != AppId::YouTube;
            if fullscreen && elsewhere {
                gate(&to.hub, |g| g.1, "Video")?;
                to.launcher.launch(AppId::YouTube).await?;
            }
            video.set_fullscreen(fullscreen).await
        }
        // Through the launcher, so that home shows when it was in front.
        VideoCommand::Close => to.launcher.close(AppId::YouTube).await,
    }
}

async fn call(
    to: &Services,
    command: CallCommand,
    reply: &mpsc::Sender<ShellEvent>,
) -> ServiceResult<()> {
    let phone = &to.telephony;
    match command {
        CallCommand::Dial { number } => phone.dial(&number).await,
        CallCommand::Answer => phone.answer().await,
        CallCommand::HangUp => phone.hang_up().await,
        CallCommand::RejectWaiting => phone.reject_waiting().await,
        CallCommand::Swap => phone.swap_calls().await,
        CallCommand::HangUpAll => phone.hang_up_all().await,
        CallCommand::Dtmf { digits } => phone.send_dtmf(&digits).await,
        CallCommand::SetMuted { muted } => phone.set_muted(muted).await,
        CallCommand::SetAudio { in_car } => phone.set_audio_in_car(in_car).await,
        CallCommand::ReadLists => phone.read_lists().await,
        CallCommand::FindContacts { request_id, query } => {
            // Without a name it is the list to scroll through.
            let items = if query.trim().is_empty() {
                phone.all_contacts().await?
            } else {
                phone.find_contacts(&query, RECENTS).await?
            };
            let _ = reply.send(ShellEvent::Contacts { request_id, items }).await;
            Ok(())
        }
    }
}

async fn pairing(to: &Services, command: PairingCommand) -> ServiceResult<()> {
    match command {
        // The code reaches the screen through the pairing state.
        PairingCommand::StartHttpPairing => to.pairing.start_pairing().await.map(drop),
        PairingCommand::CancelHttpPairing => {
            to.pairing.cancel_pairing().await;
            Ok(())
        }
        PairingCommand::RevokeHttpDevice { device_id } => to.pairing.revoke(&device_id).await,
        PairingCommand::StartBluetoothPairing => to.bluetooth.start_pairing().await,
        PairingCommand::CancelBluetoothPairing => to.bluetooth.cancel_pairing().await,
        PairingCommand::ConfirmBluetoothPasskey { accept } => {
            to.bluetooth.confirm_passkey(accept).await
        }
        PairingCommand::ConnectBluetooth => to.bluetooth.connect().await,
        PairingCommand::ForgetBluetoothDevice { address } => to.bluetooth.forget(&address).await,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn hanging_up_never_waits_behind_another_command() {
        assert_eq!(lane(&ShellCommand::Call(CallCommand::HangUp)), Lane::Free);
        assert_eq!(
            lane(&ShellCommand::Call(CallCommand::Dial {
                number: "1".into()
            })),
            Lane::Phone
        );
        assert_eq!(lane(&ShellCommand::Ping), Lane::Now);
        // An app that is still starting goes on.
        assert_eq!(lane(&ShellCommand::SwitchScreenSize), Lane::Free);
        assert_eq!(lane(&ShellCommand::Zoom { percent: 125 }), Lane::Setup);
        assert_eq!(lane(&ShellCommand::Music(MusicCommand::Next)), Lane::Music);
    }

    #[test]
    fn a_route_that_is_on_its_way_is_not_sent_again() {
        let to = |request_id, text: &str| ShellCommand::Navigate {
            request_id,
            input: DestinationInput::Text { text: text.into() },
            app: None,
            action: carlink_core::NavAction::Navigate,
        };
        let last = LastRoute::default();
        assert!(!same_route(&last, &to(1, "a park")));
        assert!(same_route(&last, &to(2, "a park")));
        // There and back again is not the same.
        assert!(!same_route(&last, &to(3, "a lake")));
        assert!(!same_route(&last, &to(4, "a park")));
        // Nor is one after a stop.
        assert!(!same_route(&last, &ShellCommand::CancelNavigation));
        assert!(!same_route(&last, &to(5, "a park")));
    }

    #[tokio::test]
    async fn a_second_tap_on_a_route_runs_only_after_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        let (reply, mut replies) = mpsc::channel(8);
        let lanes = Lanes::start(&to, &reply);
        let tap = |request_id| ShellCommand::Navigate {
            request_id,
            input: DestinationInput::Text {
                text: "a park".into(),
            },
            app: None,
            action: carlink_core::NavAction::Navigate,
        };
        let mut answer = async || loop {
            let next = tokio::time::timeout(Duration::from_secs(5), replies.recv()).await;
            if let Some(ShellEvent::NavResult { request_id, .. }) = next.unwrap() {
                break request_id;
            }
        };
        lanes.dispatch(tap(1)).await;
        lanes.dispatch(tap(2)).await;
        assert_eq!(answer().await, 1);
        // The first is over: the same destination is a new wish now.
        while lock(&lanes.route).is_some() {
            tokio::task::yield_now().await;
        }
        lanes.dispatch(tap(3)).await;
        assert_eq!(answer().await, 3);
    }

    #[tokio::test]
    async fn the_size_of_the_apps_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        zoom(&to, 150, &AppId::YouTube).await.unwrap();
        assert_eq!(to.settings.current().shell.app_size_pct, 100);
        zoom(&to, 125, &AppId::Settings).await.unwrap();
        assert_eq!(to.settings.current().shell.app_size_pct, 125);
        // Also after a restart.
        let mut cfg = carlink_core::Config::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        crate::settings::overlay(&mut cfg);
        assert_eq!(cfg.shell.app_size_pct, 125);
    }

    /// The screen shows "Joining" at once, so it has to hear of a refusal, and of the
    /// same one again.
    #[tokio::test]
    async fn a_refused_wifi_command_is_answered_with_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        let (reply, _replies) = mpsc::channel(8);
        let (_, mut screen) = to.hub.attach();
        for _ in 0..2 {
            while screen.try_recv().is_ok() {}
            let join = WifiCommand::Join {
                name: "Truck".into(),
                password: None,
                hidden: false,
            };
            // There is no Wi-Fi here.
            let done = perform(&to, ShellCommand::Wifi(join), &AppId::Settings, &reply).await;
            assert!(done.is_err());
            let told = std::iter::from_fn(|| screen.try_recv().ok());
            let wifi = told.filter(|e| matches!(**e, ShellEvent::Wifi(_)));
            assert_eq!(wifi.count(), 1);
        }
    }

    /// A launcher with an open sign-in page.
    struct SignInPage;

    #[async_trait::async_trait]
    impl AppLauncher for SignInPage {
        async fn launch(&self, _: AppId) -> ServiceResult<()> {
            Ok(())
        }
        async fn close(&self, _: AppId) -> ServiceResult<()> {
            Ok(())
        }
        async fn go_home(&self) -> ServiceResult<()> {
            Ok(())
        }
        async fn foreground(&self) -> ServiceResult<AppId> {
            Ok(AppId::Browser)
        }
        async fn list(&self) -> ServiceResult<Vec<carlink_core::AppInfo>> {
            Ok(Vec::new())
        }
        async fn type_into_sign_in(&self, _: &str) -> ServiceResult<()> {
            Ok(())
        }
        async fn account_back(&self) -> ServiceResult<bool> {
            Ok(false)
        }
        async fn leave_sign_in_field(&self) -> ServiceResult<()> {
            Ok(())
        }
    }

    /// Everything as in the daemon, with the sign-in page in front.
    pub(crate) async fn services(
        dir: &std::path::Path,
    ) -> (Arc<Services>, carlink_core::ShutdownHandle) {
        crate::tls::install();
        let mut cfg = carlink_core::Config::default();
        cfg.general.log_dir = dir.join("log");
        cfg.general.data_dir = dir.to_path_buf();
        cfg.nav.recents_path = dir.join("recents.json");
        cfg.phone.contacts_cache_path = dir.join("contacts.json");
        cfg.phone.enabled = false;
        cfg.http.enabled = false;
        cfg.apps.waydroid.enabled = false;
        cfg.apps.spotify.enabled = false;
        let cfg = Arc::new(cfg);
        let (stop, shutdown) = carlink_core::ShutdownHandle::new();
        let events = EventBus::default();
        let vehicle = carlink_core::VehicleBus::new(5_000);
        let apps = carlink_apps::start(
            cfg.clone(),
            carlink_apps::AppsDeps {
                vehicle: vehicle.clone(),
                events: events.clone(),
                pictures: Arc::default(),
            },
            shutdown.clone(),
        )
        .await
        .unwrap();
        let io = carlink_airplay::SessionIo {
            video: mpsc::channel(1).1,
            video_requests: mpsc::channel(1).0,
            media_audio: mpsc::channel(1).1,
            nav_audio: mpsc::channel(1).1,
            alert_audio: mpsc::channel(1).1,
            input: mpsc::channel(1).0,
            events: events.clone(),
            vehicle,
        };
        let (_, carplay) = carlink_airplay::CarPlayService::new(cfg.clone(), io);
        let phone = carlink_phone::start(
            cfg.clone(),
            carlink_phone::PhoneDeps {
                events: events.clone(),
                speech: Arc::new(carplay.clone()),
                audio: Arc::new(crate::audio::NoAudio),
                settings: cfg.clone().into(),
            },
            shutdown,
        )
        .await
        .unwrap();
        let hub = Hub::new(20);
        hub.show(ShellEvent::Foreground {
            app: AppId::Browser,
        });
        let settings = Arc::new(Settings::new(cfg, std::collections::BTreeMap::new()));
        let bus = carlink_core::VehicleBus::new(5_000);
        let places = Places::new(crate::places::Deps {
            hub: hub.clone(),
            settings: settings.clone(),
            clock: Arc::new(crate::resume::CarClock::new(bus.clone(), 5_000)),
            vehicle: bus,
            maps: apps.maps.clone(),
            file: dir.join("usual_places.json"),
        });
        let services = Services {
            hub,
            events,
            settings,
            refresh: Arc::new(Notify::new()),
            triggers: mpsc::channel(1).0,
            navigator: apps.navigator,
            music: apps.music,
            video: apps.video,
            launcher: Arc::new(SignInPage),
            telephony: phone.telephony,
            carplay,
            router: apps.router,
            pairing: apps.pairing,
            bluetooth: phone.bluetooth,
            spotify: apps.spotify,
            android: apps.android,
            wifi: Wifi::default(),
            places,
            removed: Arc::default(),
        };
        (Arc::new(services), stop)
    }

    #[tokio::test]
    async fn typed_text_never_reaches_an_app_that_came_to_the_front_later() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        let (reply, mut replies) = mpsc::channel(8);
        let lanes = Lanes::start(&to, &reply);
        let text = "words".to_owned();
        lanes.dispatch(ShellCommand::TypeText { text }).await;
        // The queue has not run yet: a launch before it brings up another app.
        to.hub.show(ShellEvent::Foreground { app: AppId::Waze });
        let answer = tokio::time::timeout(Duration::from_secs(5), replies.recv()).await;
        assert!(
            matches!(
                &answer,
                Ok(Some(ShellEvent::CommandFailed { error, .. })) if error.kind() == "denied"
            ),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn a_sign_in_field_is_gone_once_it_was_left_or_typed_into() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        let (reply, _replies) = mpsc::channel(8);
        for command in [
            ShellCommand::Video(VideoCommand::LeaveField),
            ShellCommand::TypeText {
                text: "words".into(),
            },
        ] {
            let field = Some(carlink_core::TextField::default());
            to.hub.sign_in_field(to.hub.sign_in_look(), field);
            let what = name(&command);
            run(&to, command, &AppId::Browser, &reply).await;
            assert_eq!(to.hub.read(|s| s.sign_in_field.clone()), None, "{what}");
        }
    }

    #[tokio::test]
    async fn the_account_page_takes_text_and_only_while_the_keyboard_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        let account = AppId::StarlinkAccount;
        to.hub.show(ShellEvent::Foreground {
            app: account.clone(),
        });
        assert!(type_text(&to, "words", &account).await.is_ok());
        to.hub.show(ShellEvent::Gates {
            keyboard_allowed: false,
            video_allowed: false,
        });
        let refused = type_text(&to, "words", &account).await;
        assert!(matches!(refused, Err(ServiceError::Denied(_))));
        // The page itself is no video: it may be opened, and left.
        let (reply, mut replies) = mpsc::channel(8);
        for command in [
            ShellCommand::Launch {
                app: account.clone(),
            },
            ShellCommand::AccountBack,
        ] {
            run(&to, command, &account, &reply).await;
        }
        assert!(replies.try_recv().is_err(), "nothing failed");
    }

    #[tokio::test]
    async fn the_colours_chosen_on_the_screen_reach_android_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        let cfg = to.settings.current();
        let android = carlink_apps::waydroid::Waydroid::new(
            cfg.apps.waydroid.clone(),
            carlink_apps::process::ChildEnv::session(&cfg.media),
        );
        let night = android.night();
        let mut to = Arc::into_inner(to).unwrap();
        to.android = android;
        let to = Arc::new(to);
        let (reply, _replies) = mpsc::channel(8);
        let choose = async |key: &str, value: &str| {
            let (key, value) = (key.to_owned(), serde_json::json!(value));
            let command = ShellCommand::SetSetting { key, value };
            run(&to, command, &AppId::Home, &reply).await;
            *night.borrow()
        };
        assert_eq!(*night.borrow(), None);
        assert_eq!(choose("shell.theme", "light").await, Some(false));
        // Not a choice, and another setting: nothing changes.
        assert_eq!(choose("shell.theme", "purple").await, Some(false));
        assert_eq!(choose("nav.default_app", "google_maps").await, Some(false));
        assert_eq!(choose("shell.theme", "dark").await, Some(true));
    }

    #[tokio::test]
    async fn full_screen_brings_the_video_to_the_front_standing_or_moving() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        let mut to = Arc::into_inner(to).unwrap();
        let (launched, mut launches) = mpsc::unbounded_channel();
        to.launcher = Arc::new(SlowAndroid(launched));
        let (reply, _replies) = mpsc::channel(8);
        let mut ask = async |motion, front, fullscreen| {
            let state = Box::default();
            to.hub.show(ShellEvent::Vehicle { state, motion });
            to.hub.show(ShellEvent::Foreground { app: front });
            // No browser runs here, so the player itself refuses each time.
            let command = VideoCommand::SetFullscreen { fullscreen };
            assert!(video(&to, command, &reply).await.is_err());
            launches.try_recv().ok()
        };
        use carlink_core::MotionState::{Moving, Parked, Stopped, Unknown};
        for any in [Parked, Stopped, Moving, Unknown] {
            assert_eq!(ask(any, AppId::Home, true).await, Some(AppId::YouTube));
        }
        assert_eq!(ask(Parked, AppId::YouTube, true).await, None);
        assert_eq!(ask(Parked, AppId::Home, false).await, None);
    }

    #[test]
    fn a_restart_of_spotify_holds_up_no_other_music() {
        let restart = |app| lane(&ShellCommand::RestartApp { app });
        assert_eq!(restart(AppId::Spotify), Lane::Free);
        assert_eq!(restart(AppId::Waze), Lane::Front);
        assert_eq!(lane(&ShellCommand::RestartAll), Lane::Free);
    }

    /// Waze waits for Android for ever; everything else opens at once.
    struct SlowAndroid(mpsc::UnboundedSender<AppId>);

    #[async_trait::async_trait]
    impl AppLauncher for SlowAndroid {
        async fn launch(&self, app: AppId) -> ServiceResult<()> {
            let _ = self.0.send(app.clone());
            if app == AppId::Waze {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
        async fn close(&self, _: AppId) -> ServiceResult<()> {
            Ok(())
        }
        async fn go_home(&self) -> ServiceResult<()> {
            let _ = self.0.send(AppId::Home);
            Ok(())
        }
        async fn foreground(&self) -> ServiceResult<AppId> {
            Ok(AppId::Home)
        }
        async fn list(&self) -> ServiceResult<Vec<carlink_core::AppInfo>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_new_tap_does_not_wait_for_an_app_that_is_still_starting() {
        let dir = tempfile::tempdir().unwrap();
        let (mut to, _stop) = services(dir.path()).await;
        let (opened, mut opens) = mpsc::unbounded_channel();
        Arc::get_mut(&mut to).unwrap().launcher = Arc::new(SlowAndroid(opened));
        let (reply, _replies) = mpsc::channel(8);
        let lanes = Lanes::start(&to, &reply);
        let launch = |app| ShellCommand::Launch { app };
        for (command, app) in [
            (launch(AppId::Waze), AppId::Waze),
            (ShellCommand::GoHome, AppId::Home),
            (launch(AppId::Waze), AppId::Waze),
            (launch(AppId::Settings), AppId::Settings),
        ] {
            lanes.dispatch(command).await;
            let open = tokio::time::timeout(Duration::from_secs(5), opens.recv()).await;
            assert_eq!(open.unwrap(), Some(app));
        }
        // The same app again while it is starting: the first tap goes on.
        lanes.dispatch(launch(AppId::Waze)).await;
        assert_eq!(opens.recv().await, Some(AppId::Waze));
        lanes.dispatch(launch(AppId::Waze)).await;
        let again = tokio::time::timeout(Duration::from_millis(100), opens.recv()).await;
        assert!(again.is_err(), "{again:?}");
        lanes.dispatch(launch(AppId::Settings)).await;
        let open = tokio::time::timeout(Duration::from_secs(5), opens.recv()).await;
        assert_eq!(open.unwrap(), Some(AppId::Settings));
    }

    #[tokio::test]
    async fn a_new_size_that_no_car_can_give_is_told_to_the_driver() {
        let dir = tempfile::tempdir().unwrap();
        let (to, _stop) = services(dir.path()).await;
        let (reply, mut replies) = mpsc::channel(8);
        let lanes = Lanes::start(&to, &reply);
        lanes.dispatch(ShellCommand::SwitchScreenSize).await;
        let answer = tokio::time::timeout(Duration::from_secs(5), replies.recv()).await;
        assert!(
            matches!(
                &answer,
                Ok(Some(ShellEvent::CommandFailed { command, error }))
                    if command == "switch_screen_size"
                        && error.message().starts_with("Could not change the size")
            ),
            "{answer:?}"
        );
    }

    #[test]
    fn a_failure_is_told_in_words() {
        let ShellEvent::CommandFailed { command, error } =
            failure("call.dial", ServiceError::unavailable("no phone"))
        else {
            panic!("not a failure");
        };
        assert_eq!(command, "call.dial");
        assert_eq!(error.message(), "Could not place the call: no phone");
        for other in ["music.next", "video.seek", "suggest"] {
            assert_ne!(trouble(other), "That did not work", "{other}");
        }
    }

    #[tokio::test]
    async fn only_loopback_is_served() {
        assert!(bind("0.0.0.0:0").await.is_err());
        assert!(bind("127.0.0.1:0").await.is_ok());
    }
}
