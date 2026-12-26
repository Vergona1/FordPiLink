//! Linux call-control backends over D-Bus.
//!
//! * [`pipewire`]: `org.pipewire.Telephony` on the session bus (PipeWire native
//!   HFP, the default). Its objects follow the BlueZ-style ObjectManager model.
//! * [`ofono`]: `org.ofono` on the system bus, the fallback.
//! * [`bluez`]: pairing agent, discoverable window, phone list and reconnects.
//! * `player`: the music of the phone and its buttons.
//! * `hci`: what the radio says of a call, for the log.
//! * [`obex`]: phone-book download (PBAP) through obexd.
//!
//! The run loop here reads a whole [`HfpSnapshot`] after every bus signal (or
//! at a slow poll), diffs it against the previous one and sends the difference
//! to the call tracker. That keeps the event order correct however the service
//! reports changes, and survives a service restart. Signals that arrive in a
//! burst are drained first, so they cost one snapshot.

pub mod bluez;
pub(crate) mod hci;
pub mod obex;
pub mod ofono;
pub mod pipewire;
mod player;

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::config::{CurrentConfig, TelephonyBackend};
use carlink_core::patience::{Patience, Say};
use carlink_core::task::keep_running;
use carlink_core::{Config, ServiceError, ServiceResult, Shutdown};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, timeout};

use crate::hfp::{HfpEvent, HfpSnapshot};
use crate::line::{LOOK_AGAIN, Line};
use crate::music::{KeyPress, PhoneMusicState};
use crate::once::Outage;
use crate::pbap::Reader;
use crate::service::{COMMAND_TIMEOUT, CallBackend};

/// The buses and the services on them come some seconds after the daemon: no trouble
/// until it lasts this long.
const PATIENCE: Duration = Duration::from_secs(45);
/// How often the snapshot is read even without a bus signal.
const POLL: Duration = Duration::from_secs(2);
/// Pause before reconnecting to a telephony service that went away.
const RETRY: Duration = Duration::from_secs(3);
/// The same during a call.
const RETRY_IN_CALL: Duration = Duration::from_secs(1);

/// The Hands-Free service UUID of the Audio Gateway (remote phone side).
pub const HFP_AG_UUID: &str = "0000111f-0000-1000-8000-00805f9b34fb";

/// One connected telephony service, as the run loop and the actions see it.
#[async_trait]
pub(crate) trait Session: Send + Sync {
    /// Reads the whole state.
    async fn snapshot(&self) -> ServiceResult<HfpSnapshot>;
    /// Resolves after the next relevant bus signal, or after `max_wait`.
    /// Errors when the service's bus connection is gone.
    async fn changed(&self, max_wait: Duration) -> ServiceResult<()>;
    /// Dials a validated number.
    async fn dial(&self, number: &str) -> ServiceResult<()>;
    /// Answers a ringing call.
    async fn answer(&self, call_id: &str) -> ServiceResult<()>;
    /// Ends a call.
    async fn hang_up(&self, call_id: &str) -> ServiceResult<()>;
    /// Releases or holds the connected call and answers the waiting one.
    async fn answer_waiting(&self, call_id: &str) -> ServiceResult<()>;
    /// Swaps the active and the held call, or holds or resumes a single one.
    async fn swap_calls(&self) -> ServiceResult<()>;
    /// Ends all calls, including the waiting one.
    async fn hang_up_all(&self, waiting_id: Option<&str>) -> ServiceResult<()>;
    /// Sends DTMF tones.
    async fn send_tones(&self, digits: &str) -> ServiceResult<()>;
    /// Asks the phone for the call audio link.
    async fn bring_audio(&self) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this phone link cannot ask for the call audio",
        ))
    }
    /// While `refuse` is set the phone may not bring its audio here.
    async fn refuse_audio(&self, _refuse: bool) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this phone link cannot send the call audio away",
        ))
    }
    /// `true` when the audio can be moved both ways.
    fn moves_audio(&self) -> bool {
        false
    }
    /// See [`CallBackend::holds_one_call`].
    fn holds_one_call(&self) -> bool {
        false
    }
    /// See [`CallBackend::adds_call`].
    fn adds_call(&self) -> bool {
        false
    }
}

/// The hands-free link, as the call backend sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HfpLink {
    /// A phone is connected for calls.
    pub up: bool,
    /// Its address, when known.
    pub address: Option<String>,
    /// It is in a call, or was when the link was lost a moment ago. Then Bluetooth
    /// stays as it is, and only a lost link is connected again.
    pub in_call: bool,
    /// The phone whose call is out of reach, when its address is known. Another phone may
    /// be up meanwhile, but never this one.
    pub lost: Option<String>,
}

/// The Linux call backend: picks a telephony service, keeps the session up
/// and forwards the diffs of its state.
pub(crate) struct DbusBackend {
    cfg: Arc<Config>,
    current: Mutex<Option<Arc<dyn Session>>>,
    /// Somebody asks for the lists of the phone.
    read_again: Notify,
    /// Read by the pairing actor, which reconnects a phone when it is down.
    link: watch::Sender<HfpLink>,
}

/// The backend the phone service runs on Linux.
pub(crate) fn backend(cfg: Arc<Config>, link: watch::Sender<HfpLink>) -> Arc<dyn CallBackend> {
    Arc::new(DbusBackend {
        cfg,
        current: Mutex::new(None),
        read_again: Notify::new(),
        link,
    })
}

impl DbusBackend {
    fn session(&self) -> ServiceResult<Arc<dyn Session>> {
        self.current
            .lock()
            .map_err(|_| ServiceError::backend("telephony session lock poisoned"))?
            .clone()
            .ok_or_else(|| ServiceError::unavailable("no telephony service connected"))
    }

    fn set_session(&self, session: Option<Arc<dyn Session>>) {
        if let Ok(mut guard) = self.current.lock() {
            *guard = session;
        }
    }

    /// The telephony service is gone or stopped: no session, no hands-free link.
    fn go_down(&self) {
        self.set_session(None);
        self.link.send_replace(HfpLink::default());
    }

    /// The service does not answer. A call is kept for a while; then it goes, and the
    /// phone with it. `false` when nobody listens any more, or on shutdown.
    async fn outlast(
        &self,
        line: &mut Line,
        busy: &watch::Sender<bool>,
        phone_book: &mut Reader,
        events: &mpsc::Sender<HfpEvent>,
        shutdown: &mut Shutdown,
    ) -> bool {
        let now = Instant::now();
        let Some(news) = line.service_is_gone(now) else {
            // Nobody can press a button now, but the call is still there.
            self.set_session(None);
            return pause(RETRY_IN_CALL, shutdown).await;
        };
        self.set_session(None);
        self.link.send_replace(HfpLink {
            in_call: line.in_call(now),
            lost: line.lost_phone(now).map(str::to_owned),
            ..HfpLink::default()
        });
        busy.send_replace(false);
        phone_book.stop();
        tell(events, news).await && pause(RETRY, shutdown).await
    }

    /// Finds the telephony service the configuration asks for.
    async fn connect(&self) -> ServiceResult<Arc<dyn Session>> {
        let adapter = self.cfg.phone.adapter.as_str();
        match self.cfg.phone.backend {
            TelephonyBackend::PipewireTelephony => pipewire::connect(adapter).await,
            TelephonyBackend::Ofono => ofono::connect().await,
            TelephonyBackend::Auto => match pipewire::connect(adapter).await {
                Ok(s) => Ok(s),
                Err(pipewire_error) => {
                    tracing::debug!(error = %pipewire_error, "PipeWire telephony not available; trying oFono");
                    // Both reasons are kept: the one that matters in the truck
                    // is usually the first.
                    ofono::connect().await.map_err(|ofono_error| {
                        ServiceError::unavailable(format!(
                            "PipeWire telephony: {pipewire_error}; oFono: {ofono_error}"
                        ))
                    })
                }
            },
        }
    }

    async fn run_loop(&self, events: mpsc::Sender<HfpEvent>, mut shutdown: Shutdown) {
        // A run before this one may have ended in a panic.
        self.go_down();
        let mut line = Line::default();
        let mut heard = None;
        let mut phone_book = Reader::new(self.cfg.phone.contacts_refresh_min);
        if self.cfg.phone.pbap_enabled {
            tokio::spawn(obex::start_service(shutdown.clone()));
        }
        // The last reason no telephony service was reached, so the same reason
        // is reported once at warn and not every retry.
        let mut outage = Outage::default();
        let mut patience = Patience::new(PATIENCE);
        // `true` while a call exists; the phone-book download waits for `false`.
        let (busy_tx, busy_rx) = watch::channel(false);
        loop {
            if shutdown.is_triggered() {
                self.go_down();
                return;
            }
            let connected = tokio::select! {
                r = timeout(COMMAND_TIMEOUT, self.connect()) => r,
                _ = shutdown.wait() => {
                    self.go_down();
                    return;
                }
            };
            let session = match connected {
                Ok(Ok(s)) => s,
                failed => {
                    let reason = match failed {
                        Ok(Err(e)) => e.to_string(),
                        _ => "the telephony service did not answer in time".to_owned(),
                    };
                    report_connect_failure(&mut outage, &mut patience, &reason);
                    if !self
                        .outlast(&mut line, &busy_tx, &mut phone_book, &events, &mut shutdown)
                        .await
                    {
                        self.go_down();
                        return;
                    }
                    continue;
                }
            };
            tracing::info!("telephony service connected");
            // A later outage is news again.
            outage.clear();
            patience.over();
            self.set_session(Some(Arc::clone(&session)));

            loop {
                let read = tokio::select! {
                    r = timeout(COMMAND_TIMEOUT, session.snapshot()) => r,
                    _ = shutdown.wait() => {
                        self.go_down();
                        return;
                    }
                };
                let snap = match read {
                    Ok(Ok(snap)) => snap,
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, "telephony snapshot failed");
                        break;
                    }
                    Err(_) => {
                        tracing::warn!("telephony snapshot did not answer in time");
                        break;
                    }
                };
                note_audio(&mut heard, &snap);
                let (phone, calls) = (snap.phone.clone(), !snap.calls.is_empty());
                let now = Instant::now();
                let Some(news) = line.read(snap, now) else {
                    tracing::info!("the call is not listed any more; looking again");
                    if !pause(LOOK_AGAIN, &mut shutdown).await {
                        self.go_down();
                        return;
                    }
                    continue;
                };
                let calls = calls || line.is_unlisted();
                busy_tx.send_replace(calls);
                let phone = phone.as_ref();
                // Before the events: a lost link is connected again at once.
                self.link.send_replace(HfpLink {
                    up: phone.is_some(),
                    address: phone.and_then(|p| p.address.clone()),
                    in_call: line.in_call(now),
                    lost: line.lost_phone(now).map(str::to_owned),
                });
                if !tell(&events, news).await {
                    self.go_down();
                    return;
                }
                if self.cfg.phone.pbap_enabled {
                    let address = phone.and_then(|p| p.address.as_deref());
                    phone_book.poll(address, calls, |address, order| {
                        obex::sync_phonebook(
                            address,
                            self.cfg.general.runtime_dir.clone(),
                            events.clone(),
                            order,
                            busy_rx.clone(),
                            shutdown.clone(),
                        )
                    });
                }
                tokio::select! {
                    r = session.changed(POLL) => {
                        if r.is_err() {
                            break;
                        }
                    }
                    () = self.read_again.notified() => phone_book.read_again(),
                    _ = shutdown.wait() => {
                        self.go_down();
                        return;
                    }
                }
            }

            if !self
                .outlast(&mut line, &busy_tx, &mut phone_book, &events, &mut shutdown)
                .await
            {
                self.go_down();
                return;
            }
        }
    }
}

/// Sends the news of one look in one piece. `false` when nobody listens any more.
async fn tell(events: &mpsc::Sender<HfpEvent>, mut news: Vec<HfpEvent>) -> bool {
    let news = match news.len() {
        0 => return true,
        1 => news.remove(0),
        _ => HfpEvent::Together(news),
    };
    events.send(news).await.is_ok()
}

/// Logs the audio link and its codec when they change: a dropped call is to explain
/// itself. 1 is CVSD, 2 is mSBC, 3 is LC3.
fn note_audio(heard: &mut Option<(bool, Option<u8>)>, snap: &HfpSnapshot) {
    let now = snap.audio.map(|up| (up, snap.codec));
    if *heard != now {
        *heard = now;
        if let Some((up, codec)) = now {
            tracing::info!(
                up,
                codec,
                calls = snap.calls.len(),
                "audio link of the phone"
            );
        }
    }
}

/// Logs why no telephony service was reached: once for each reason, and at warn only
/// when it lasts, because PipeWire comes some seconds after the daemon. Spec 4.2:
/// the usual cause is a daemon started outside the user session, which then
/// cannot reach the session bus PipeWire telephony and obexd live on.
fn report_connect_failure(outage: &mut Outage, patience: &mut Patience, reason: &str) {
    match patience.failed(outage.is_news(reason)) {
        Say::Quiet => {
            tracing::debug!(error = %reason, "telephony service not available");
            return;
        }
        Say::Info => {
            tracing::info!(error = %reason, "telephony service not there yet; trying again");
            return;
        }
        Say::Warn => {}
    }
    tracing::warn!(
        error = %reason,
        "telephony service not available; calls are off until it appears. Check that carlinkd \
         runs in the user session with XDG_RUNTIME_DIR and DBUS_SESSION_BUS_ADDRESS set, that \
         PipeWire is 1.4 or newer (org.pipewire.Telephony) or oFono is installed, and \
         phone.backend"
    );
}

/// Starts the follower of the phone's player. After a panic it begins again.
pub(crate) fn spawn_player(
    settings: CurrentConfig,
    link: watch::Receiver<HfpLink>,
    state: watch::Sender<PhoneMusicState>,
    keys: mpsc::Receiver<KeyPress>,
    shutdown: Shutdown,
) {
    let keys = Arc::new(tokio::sync::Mutex::new(keys));
    let stop = shutdown.clone();
    tokio::spawn(keep_running("phone music", shutdown, move || {
        let (settings, link, state) = (settings.clone(), link.clone(), state.clone());
        let (keys, stop) = (Arc::clone(&keys), stop.clone());
        async move { player::run(settings, link, state, &mut *keys.lock().await, stop).await }
    }));
}

/// Most signals taken from the queue in one go before the state is re-read.
const SIGNAL_BURST: usize = 256;

/// Waits for the next bus signal on `signals`, or for `max_wait`, then takes
/// the signals already queued behind it without waiting, so a burst of
/// signals leads to one snapshot instead of one each. Errors when the stream
/// has ended (the bus connection is gone); `what` names the service.
pub(crate) async fn wait_for_signals(
    signals: &mut zbus::MessageStream,
    max_wait: Duration,
    what: &'static str,
) -> ServiceResult<()> {
    use futures_util::StreamExt;

    let ended = || ServiceError::unavailable(format!("{what} signal stream ended"));
    match timeout(max_wait, signals.next()).await {
        // The poll interval: re-read.
        Err(_) => return Ok(()),
        Ok(None) => return Err(ended()),
        // A signal or a malformed message: re-read after draining.
        Ok(Some(_)) => {}
    }
    for _ in 0..SIGNAL_BURST {
        // A zero timeout still polls the stream once, so queued messages are
        // returned and an empty queue ends the loop.
        match timeout(Duration::ZERO, signals.next()).await {
            Ok(Some(_)) => {}
            Ok(None) => return Err(ended()),
            Err(_) => break,
        }
    }
    Ok(())
}

/// Sleeps for `d` unless shutdown fires first. Returns `false` on shutdown.
async fn pause(d: Duration, shutdown: &mut Shutdown) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(d) => true,
        _ = shutdown.wait() => false,
    }
}

#[async_trait]
impl CallBackend for DbusBackend {
    async fn run(&self, events: mpsc::Sender<HfpEvent>, shutdown: Shutdown) {
        self.run_loop(events, shutdown).await;
    }

    async fn dial(&self, number: &str) -> ServiceResult<()> {
        self.session()?.dial(number).await
    }

    async fn answer(&self, call_id: &str) -> ServiceResult<()> {
        self.session()?.answer(call_id).await
    }

    async fn hang_up(&self, call_id: &str) -> ServiceResult<()> {
        self.session()?.hang_up(call_id).await
    }

    async fn answer_waiting(&self, waiting_id: &str) -> ServiceResult<()> {
        self.session()?.answer_waiting(waiting_id).await
    }

    async fn swap_calls(&self) -> ServiceResult<()> {
        self.session()?.swap_calls().await
    }

    async fn hang_up_all(&self, waiting_id: Option<&str>) -> ServiceResult<()> {
        self.session()?.hang_up_all(waiting_id).await
    }

    async fn send_tones(&self, digits: &str) -> ServiceResult<()> {
        self.session()?.send_tones(digits).await
    }

    async fn bring_audio(&self) -> ServiceResult<()> {
        self.session()?.bring_audio().await
    }

    async fn refuse_audio(&self, refuse: bool) -> ServiceResult<()> {
        self.session()?.refuse_audio(refuse).await
    }

    fn read_lists(&self) {
        self.read_again.notify_one();
    }

    fn moves_audio(&self) -> bool {
        self.session().is_ok_and(|session| session.moves_audio())
    }

    fn holds_one_call(&self) -> bool {
        self.session().is_ok_and(|session| session.holds_one_call())
    }

    fn adds_call(&self) -> bool {
        self.session().is_ok_and(|session| session.adds_call())
    }
}

/// Maps a D-Bus failure to a service error. The text is redacted by
/// [`ServiceError::backend`]; no secret reaches the logs through here.
pub(crate) fn bus_error(e: impl std::fmt::Display) -> ServiceError {
    ServiceError::backend(e)
}

/// Runs one D-Bus exchange with `what` for at most `limit`. zbus has no reply
/// timeout of its own, so a wedged service would otherwise block the caller
/// for good.
pub(crate) async fn bounded<T>(
    limit: Duration,
    what: &'static str,
    exchange: impl Future<Output = ServiceResult<T>>,
) -> ServiceResult<T> {
    timeout(limit, exchange)
        .await
        .unwrap_or_else(|_| Err(ServiceError::timeout(format!("{what} did not answer"))))
}

/// The unique bus name behind `name`. It changes when the service restarts.
pub(crate) async fn name_owner(conn: &zbus::Connection, name: &str) -> ServiceResult<String> {
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    .map_err(bus_error)?;
    proxy
        .call("GetNameOwner", &(name,))
        .await
        .map_err(bus_error)
}

/// `true` when the bus has an owner for `name` (the service is running).
pub(crate) async fn name_has_owner(conn: &zbus::Connection, name: &str) -> bool {
    let Ok(proxy) = zbus::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    else {
        return false;
    };
    proxy
        .call::<_, _, bool>("NameHasOwner", &(name,))
        .await
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_exchange_that_never_answers_times_out() {
        let err = bounded::<()>(COMMAND_TIMEOUT, "BlueZ", std::future::pending())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "timeout");
        assert!(
            bounded(COMMAND_TIMEOUT, "BlueZ", async { Ok(1) })
                .await
                .is_ok()
        );
    }
}
