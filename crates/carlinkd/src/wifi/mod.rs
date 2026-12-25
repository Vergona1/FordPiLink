//! The Wi-Fi of the car: it comes back by itself, for ever, and the owner chooses the
//! network on the car screen.
//!
//! NetworkManager does the work and keeps the passwords. It gives up, though: after a
//! few failed tries, or one that looks like a wrong password, it leaves a network alone
//! until somebody asks for it. The router of the truck starts and stops with the engine
//! while the Pi stays on, so here somebody asks, see [`plan::Watcher`].
//!
//! The Wi-Fi is the only other way into the Pi. So a network that cannot be joined
//! leaves nothing behind and the one before comes back, and the switch is on again at
//! the next start.
//!
//! No name of a network is logged, and no password goes anywhere but to NetworkManager.

#[cfg(target_os = "linux")]
mod nm;
// Only the client needs all of it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod plan;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::patience::{Patience, Say};
use carlink_core::wifi::{
    MAX_NAME_BYTES, WifiCommand, WifiLock, WifiPassword, WifiState, WifiTrouble,
};
use carlink_core::{
    CoreEvent, EventBus, ServiceError, ServiceResult, ShellEvent, Shutdown, ToastLevel, fsutil,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::time::Instant;

use crate::hub::Hub;
use plan::{Key, Phase, Profile, Sight, Step, Watcher};

/// How often NetworkManager is looked at: while something happens, and while the link
/// works. A change of the link is noticed at once.
const LOOK: Duration = Duration::from_secs(2);
const LOOK_CALM: Duration = Duration::from_secs(10);

/// The list counts as open for this long after the shell said so.
const LIST_OPEN: Duration = Duration::from_secs(12);

/// After this time a scan has brought what there is.
const SCANNED: Duration = Duration::from_secs(6);

/// Longest wait for a network that somebody chose. DHCP alone has 45 s.
const JOIN: Duration = Duration::from_secs(60);

/// How often a switch that is off for no known reason is turned on.
const WAKE: Duration = Duration::from_secs(60);

/// Pause before NetworkManager is looked for again.
const RETRY: Duration = Duration::from_secs(5);

/// Answers that may be missing in a row before the last state is given up.
const SILENT: u32 = 2;

/// Without NetworkManager for longer than this it is worth a warning.
const PATIENCE: Duration = Duration::from_secs(60);

/// It goes on for ever, the log does not.
const TOLD: u32 = 5;

const TROUBLE: &str = "Could not change the Wi-Fi";

/// A network to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNetwork {
    /// UUID of the profile.
    pub id: String,
    pub name: String,
    pub ssid: Vec<u8>,
    pub key: Key,
    pub hidden: bool,
    pub password: Option<WifiPassword>,
}

/// NetworkManager, or a stand-in.
#[async_trait]
pub trait Radio: Send {
    async fn look(&mut self) -> ServiceResult<Sight>;
    /// Resolves when the link changed. Can be dropped at any time.
    async fn changed(&mut self);
    async fn scan(&mut self) -> ServiceResult<()>;
    /// Asks for the state of the internet; the answer comes with a later look.
    async fn check(&mut self) -> ServiceResult<()>;
    async fn set_on(&mut self, on: bool) -> ServiceResult<()>;
    async fn add(&mut self, network: &NewNetwork) -> ServiceResult<()>;
    async fn forget(&mut self, id: &str) -> ServiceResult<()>;
    /// Starts to join a known network.
    async fn start(&mut self, id: &str) -> ServiceResult<()>;
    /// Joins a known network and waits for how it ends.
    async fn join(&mut self, id: &str, limit: Duration) -> Result<(), WifiTrouble>;
}

/// What is remembered between two starts: no name and no password.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    /// The network last chosen on the screen.
    chosen: Option<String>,
    /// A new network that is being tried. When the power goes meanwhile, nobody knows
    /// whether it works, so it is taken away at the next start.
    trying: Option<String>,
}

impl Kept {
    fn read(file: &Path) -> Self {
        let text = std::fs::read(file).unwrap_or_default();
        serde_json::from_slice(&text).unwrap_or_default()
    }

    fn write(&self, file: &Path) {
        let done = serde_json::to_vec(self)
            .map_err(|e| e.to_string())
            .and_then(|text| fsutil::write_atomic(file, &text).map_err(|e| e.to_string()));
        if let Err(e) = done {
            tracing::warn!(error = %e, "the choice of the Wi-Fi was not kept");
        }
    }
}

/// The way to the Wi-Fi for the rest of the daemon.
#[derive(Clone)]
pub struct Wifi {
    commands: mpsc::Sender<WifiCommand>,
    queue: Arc<Mutex<mpsc::Receiver<WifiCommand>>>,
    state: watch::Sender<WifiState>,
    /// When the shell last said that the list is open.
    list: watch::Sender<Option<Instant>>,
}

impl Default for Wifi {
    fn default() -> Self {
        let (commands, queue) = mpsc::channel(8);
        Self {
            commands,
            queue: Arc::new(Mutex::new(queue)),
            state: watch::Sender::default(),
            list: watch::Sender::default(),
        }
    }
}

impl Wifi {
    /// The state, now and later.
    pub fn watch(&self) -> watch::Receiver<WifiState> {
        self.state.subscribe()
    }

    /// Passes a command on. How it ends shows in the state.
    pub fn send(&self, command: WifiCommand) -> ServiceResult<()> {
        if command == WifiCommand::Look {
            self.list.send_replace(Some(Instant::now()));
            return Ok(());
        }
        if !self.state.borrow().available {
            return Err(ServiceError::unavailable("there is no Wi-Fi"));
        }
        self.commands
            .try_send(command)
            .map_err(|_| ServiceError::unavailable("still busy with the last tap"))
    }

    /// Follows the Wi-Fi of `interface` until shutdown.
    #[cfg(target_os = "linux")]
    pub async fn run(self, deps: Deps, interface: String, shutdown: Shutdown) {
        self.follow(
            deps,
            || {
                let interface = interface.clone();
                async move { nm::Nm::connect(interface).await }
            },
            shutdown,
        )
        .await;
    }

    /// There is no NetworkManager on a development machine.
    #[cfg(not(target_os = "linux"))]
    pub async fn run(self, _: Deps, _: String, mut shutdown: Shutdown) {
        shutdown.wait().await;
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    async fn follow<R: Radio, F>(
        self,
        deps: Deps,
        mut connect: impl FnMut() -> F,
        mut shutdown: Shutdown,
    ) where
        F: Future<Output = ServiceResult<R>>,
    {
        let mut queue = self.queue.lock().await;
        let mut service = Service {
            kept: Kept::read(&deps.file),
            deps,
            state: self.state.clone(),
            list: self.list.subscribe(),
            watcher: Watcher::default(),
            sight: Sight::default(),
            joining: None,
            failed: None,
            scanned: None,
            woken: None,
            joins: 0,
            off_by_hand: false,
            started: false,
        };
        let mut patience = Patience::new(PATIENCE);
        let work = async {
            loop {
                let error = match connect().await {
                    Ok(mut radio) => {
                        patience.over();
                        service.serve(&mut radio, &mut queue).await
                    }
                    Err(e) => {
                        service.lost();
                        e
                    }
                };
                match patience.failed(false) {
                    Say::Info => tracing::info!(error = %error, "no Wi-Fi service yet"),
                    Say::Warn => tracing::warn!(error = %error, "no Wi-Fi service"),
                    Say::Quiet => {}
                }
                tokio::time::sleep(RETRY).await;
            }
        };
        tokio::select! {
            () = shutdown.wait() => {}
            () = work => {}
        }
    }
}

/// What the service uses.
#[derive(Clone)]
pub struct Deps {
    pub hub: Arc<Hub>,
    pub events: EventBus,
    /// Where [`Kept`] is.
    pub file: PathBuf,
}

struct Service {
    deps: Deps,
    state: watch::Sender<WifiState>,
    kept: Kept,
    watcher: Watcher,
    sight: Sight,
    list: watch::Receiver<Option<Instant>>,
    /// See [`WifiState`].
    joining: Option<String>,
    failed: Option<(String, WifiTrouble)>,
    scanned: Option<Instant>,
    /// When the switch was last turned on from here.
    woken: Option<Instant>,
    /// Tries to bring the link back since it was lost.
    joins: u32,
    off_by_hand: bool,
    started: bool,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl Service {
    /// Works with one connection to NetworkManager until that breaks.
    async fn serve(
        &mut self,
        radio: &mut dyn Radio,
        queue: &mut mpsc::Receiver<WifiCommand>,
    ) -> ServiceError {
        let mut silent = 0;
        // After a command the screen hears of everything.
        let mut all = false;
        loop {
            match radio.look().await {
                Ok(sight) => {
                    silent = 0;
                    self.sight = sight;
                    self.show(std::mem::take(&mut all));
                    if let Err(e) = self.step(radio).await {
                        tracing::info!(error = %e, "a step to bring the Wi-Fi back failed");
                    }
                }
                Err(e) => {
                    silent += 1;
                    if silent > SILENT {
                        self.lost();
                        return e;
                    }
                }
            }
            let calm = self.sight.phase == Phase::Joined
                && self.sight.online == Some(true)
                && !self.list_open()
                && silent == 0;
            let wait = if calm { LOOK_CALM } else { LOOK };
            tokio::select! {
                command = queue.recv() => if let Some(command) = command {
                    self.command(radio, command).await;
                    all = true;
                },
                _ = self.list.changed() => {}
                () = radio.changed() => {}
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// NetworkManager is gone.
    fn lost(&mut self) {
        self.sight = Sight::default();
        self.publish(WifiState::default());
    }

    fn list_open(&self) -> bool {
        let said = *self.list.borrow();
        said.is_some_and(|at| at.elapsed() < LIST_OPEN)
    }

    /// A call uses the same antenna.
    fn in_call(&self) -> bool {
        self.deps.hub.read(|s| s.call.status.is_in_call())
    }

    async fn step(&mut self, radio: &mut dyn Radio) -> ServiceResult<()> {
        if !std::mem::replace(&mut self.started, true)
            && let Some(id) = self.kept.trying.take()
        {
            tracing::info!("a new Wi-Fi network was not finished before the stop; removing it");
            self.kept.write(&self.deps.file);
            let _ = radio.forget(&id).await;
        }
        if self.sight.phase == Phase::Joined {
            self.joins = 0;
        }
        if !self.sight.on {
            if self.off_by_hand || self.woken.is_some_and(|at| at.elapsed() < WAKE) {
                return Ok(());
            }
            // Nobody could get into the Pi any more.
            self.woken = Some(Instant::now());
            tracing::info!("the Wi-Fi was off; turning it on");
            return radio.set_on(true).await;
        }
        let (call, list) = (self.in_call(), self.list_open());
        let chosen = self.kept.chosen.as_deref();
        let now = Instant::now();
        match self.watcher.next(now, &self.sight, call, list, chosen) {
            None => Ok(()),
            Some(Step::Scan) => {
                self.scanned.get_or_insert(now);
                // NetworkManager refuses when it has just looked itself.
                if let Err(e) = radio.scan().await {
                    tracing::debug!(error = %e, "no look around now");
                }
                Ok(())
            }
            Some(Step::Check) => radio.check().await,
            Some(Step::Join(id)) => {
                self.joins += 1;
                if self.joins <= TOLD {
                    tracing::info!(join = self.joins, "joining a known Wi-Fi network");
                }
                radio.start(&id).await
            }
            Some(Step::Renew(id)) => {
                tracing::warn!("the router does not answer; building the Wi-Fi link anew");
                radio.start(&id).await
            }
        }
    }

    async fn command(&mut self, radio: &mut dyn Radio, command: WifiCommand) {
        let done = match command {
            // Said without this queue.
            WifiCommand::Look => return,
            WifiCommand::SetOn { on } => {
                tracing::info!(on, "the switch of the Wi-Fi");
                self.off_by_hand = !on;
                let done = radio.set_on(on).await;
                if done.is_err() {
                    self.off_by_hand = !self.sight.on;
                }
                done
            }
            WifiCommand::Forget { name } => {
                let mut done = Ok(());
                for profile in self.known(&name) {
                    done = done.and(radio.forget(&profile.id).await);
                }
                self.failed.take_if(|(of, _)| *of == name);
                done
            }
            WifiCommand::Join {
                name,
                password,
                hidden,
            } => {
                let ended = self.join(radio, &name, password, hidden).await;
                if let Err(why) = ended {
                    tracing::info!(?why, "a chosen Wi-Fi network could not be joined");
                }
                // The next look tells all of it at once.
                self.joining = None;
                self.failed = ended.err().map(|why| (name, why));
                return;
            }
        };
        if let Err(e) = done {
            tracing::warn!(error = %e, "the Wi-Fi did not do what was asked");
            self.deps.events.toast(ToastLevel::Error, TROUBLE);
        }
    }

    fn known(&self, name: &str) -> Vec<Profile> {
        let known = self.sight.known.iter();
        known.filter(|p| p.name == name).cloned().collect()
    }

    /// Joins a network that somebody chose, and goes back to the one before when that
    /// does not work.
    async fn join(
        &mut self,
        radio: &mut dyn Radio,
        name: &str,
        password: Option<WifiPassword>,
        hidden: bool,
    ) -> Result<(), WifiTrouble> {
        let before = self.sight.joined.clone();
        let known = self.known(name);
        if password.is_none() && before.as_ref().is_some_and(|p| p.name == name) {
            return Ok(());
        }
        let around = self.sight.around(name).cloned();
        let key = match &around {
            Some(around) => around.key,
            None if password.is_some() => Key::Psk,
            None => Key::Open,
        };
        let old = known
            .iter()
            .find(|p| self.kept.chosen.as_ref() == Some(&p.id))
            .or(known.first());
        let new = match old {
            Some(_) if password.is_none() => None,
            _ if key == Key::Unsupported => return Err(WifiTrouble::Unsupported),
            _ if name.is_empty() || (hidden && name.len() > MAX_NAME_BYTES) => {
                return Err(WifiTrouble::Failed);
            }
            _ if around.is_none() && !hidden => return Err(WifiTrouble::OutOfRange),
            _ => {
                let locked = key.lock() == WifiLock::Password;
                if locked && !password.as_ref().is_some_and(WifiPassword::is_possible) {
                    return Err(WifiTrouble::WrongPassword);
                }
                Some(NewNetwork {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: name.to_owned(),
                    ssid: around.map_or_else(|| name.as_bytes().to_vec(), |a| a.ssid),
                    key,
                    hidden,
                    password: password.filter(|_| locked),
                })
            }
        };
        (self.joining, self.failed) = (Some(name.to_owned()), None);
        self.show(true);
        let Some(id) = new.as_ref().map(|n| &n.id).or(old.map(|p| &p.id)) else {
            return Err(WifiTrouble::Failed);
        };
        if let Some(new) = &new {
            self.kept.trying = Some(id.clone());
            self.kept.write(&self.deps.file);
            if let Err(e) = radio.add(new).await {
                tracing::warn!(error = %e, "NetworkManager did not take the network");
                self.tried(radio, Some(id)).await;
                return Err(WifiTrouble::Failed);
            }
        }
        let mut ended = radio.join(id, JOIN).await;
        if ended == Err(WifiTrouble::WrongPassword) && key.lock() == WifiLock::Open {
            // There is none to get wrong.
            ended = Err(WifiTrouble::Failed);
        }
        if ended.is_ok() {
            self.kept = Kept {
                chosen: Some(id.clone()),
                trying: None,
            };
            self.kept.write(&self.deps.file);
            if new.is_some() {
                // The profile with the old password would be in the way.
                for profile in &known {
                    let _ = radio.forget(&profile.id).await;
                }
            }
            return Ok(());
        }
        self.tried(radio, new.as_ref().map(|n| n.id.as_str())).await;
        if let Some(before) = before {
            tracing::info!("going back to the Wi-Fi network before");
            if let Err(e) = radio.start(&before.id).await {
                // The watcher goes on with it.
                tracing::warn!(error = %e, "going back failed");
            }
        }
        ended
    }

    /// A new network that did not work leaves nothing behind.
    async fn tried(&mut self, radio: &mut dyn Radio, new: Option<&str>) {
        let Some(id) = new else {
            return;
        };
        if radio.forget(id).await.is_ok() {
            self.kept.trying = None;
            self.kept.write(&self.deps.file);
        }
    }

    /// Tells what the last look found, and the list too if `all`.
    fn show(&mut self, all: bool) {
        let sight = &self.sight;
        let mut state = self.state.borrow().clone();
        // The bars go up and down all the time: they are told only to who looks.
        if all || self.list_open() || !state.looked {
            state.networks = plan::list(sight, &state.networks);
        }
        let scanned = self.scanned.is_some_and(|at| at.elapsed() >= SCANNED);
        state.looked |= scanned || !sight.around.is_empty();
        state.available = true;
        state.on = sight.on;
        let joined = sight
            .joined
            .as_ref()
            .filter(|_| sight.phase == Phase::Joined);
        state.joined = joined.map(|p| p.name.clone());
        state.online = sight.online;
        self.failed
            .take_if(|(of, _)| state.joined.as_ref() == Some(of));
        state.joining.clone_from(&self.joining);
        state.failed.clone_from(&self.failed);
        self.publish(state);
    }

    fn publish(&mut self, state: WifiState) {
        let was = self.state.borrow().online;
        if state.online == Some(true) && was != Some(true) {
            self.deps.events.publish(CoreEvent::InternetBack);
        }
        self.deps.hub.show(ShellEvent::Wifi(state.clone()));
        self.state.send_if_modified(|now| {
            let news = *now != state;
            *now = state;
            news
        });
    }
}

#[cfg(test)]
mod tests;
