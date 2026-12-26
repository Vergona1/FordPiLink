//! iPhone hands-free over Bluetooth: pairing agent, call control, contacts and the call-audio bridge.
//!
//! The Pi is the Hands-Free unit and the iPhone the Audio Gateway (spec 06
//! section 4). This crate provides:
//!
//! * [`Telephony`]: dial, answer, hang up, DTMF, mute, call state and contacts.
//!   The call state machine is [`call::CallTracker`]; the actor that runs it is
//!   [`service`].
//! * [`BluetoothPairing`]: discoverable window, passkey confirmation, the list
//!   of phones and forgetting one.
//! * [`PhoneMusic`]: what the phone plays over Bluetooth, and its buttons.
//! * The call-audio bridge ([`audio`]): HFP nodes in PipeWire to the CarPlay
//!   telephony stream, both directions, with a level meter for the bench test.
//! * [`vcard`] and [`contacts`]: phone-book parsing, caching and name matching.
//!
//! The pure parts (state machines, parsing, resampling) build and test on any
//! platform. The D-Bus clients (BlueZ, PipeWire telephony, oFono, obexd) exist
//! only on Linux; elsewhere [`start`] returns a [`Phone`] whose operations
//! answer `Unavailable`, so the shell and the assistant run on the bench.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

#[cfg(any(target_os = "linux", test))]
mod air;
pub mod audio;
pub mod call;
mod call_log;
pub mod contacts;
pub mod error;
pub mod hfp;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod line;
pub mod music;
pub mod number;
pub mod once;
pub mod pairing;
pub mod pbap;
pub mod reconnect;
mod route;
pub mod service;
pub mod vcard;

#[cfg(target_os = "linux")]
pub mod linux;

use std::sync::Arc;

use async_trait::async_trait;
use carlink_core::config::CurrentConfig;
use carlink_core::ipc::PairingState;
use carlink_core::{
    Config, EventBus, LocalAudio, ServiceError, ServiceResult, Shutdown, SpeechAudio, Telephony,
};
use tokio::sync::{mpsc, oneshot, watch};

pub use contacts::ContactBook;
pub use error::PhoneError;
pub use music::{PhoneKey, PhoneMusic, PhoneMusicState, PhoneTrack};
pub use service::{CallBackend, PhoneTelephony};

/// What the phone needs from the rest of the daemon.
pub struct PhoneDeps {
    /// The daemon's event bus (call state, media interruption, toasts).
    pub events: EventBus,
    /// Opens the car's telephony stream (the CarPlay session).
    pub speech: Arc<dyn SpeechAudio>,
    /// The HFP nodes in PipeWire.
    pub audio: Arc<dyn LocalAudio>,
    /// The switches of the Settings screen, as they are at the moment.
    pub settings: CurrentConfig,
}

impl std::fmt::Debug for PhoneDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhoneDeps").finish_non_exhaustive()
    }
}

/// The running phone subsystem.
#[derive(Clone)]
pub struct Phone {
    /// Calls, contacts and mute.
    pub telephony: Arc<dyn Telephony>,
    /// Bluetooth pairing and the phone list.
    pub bluetooth: BluetoothPairing,
    /// What the phone plays over Bluetooth.
    pub music: PhoneMusic,
}

impl std::fmt::Debug for Phone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Phone").finish_non_exhaustive()
    }
}

/// Requests the pairing actor understands. Sent by [`BluetoothPairing`].
#[derive(Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum PairingCommand {
    /// Open the discoverable and pairable window.
    Start {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    /// Close the window and reject a waiting passkey.
    Cancel {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    /// Answer the waiting passkey.
    Confirm {
        accept: bool,
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    /// Ask the paired phones for their hands-free link now.
    Connect {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    /// Remove a phone (upper-case address).
    Forget {
        address: String,
        reply: oneshot::Sender<ServiceResult<()>>,
    },
}

/// Bluetooth pairing for the Settings screen. Cheap to clone.
#[derive(Clone)]
pub struct BluetoothPairing {
    cmd: Option<mpsc::Sender<PairingCommand>>,
    reason: Arc<str>,
    state: watch::Receiver<PairingState>,
}

impl std::fmt::Debug for BluetoothPairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BluetoothPairing")
            .field("available", &self.cmd.is_some())
            .finish_non_exhaustive()
    }
}

impl BluetoothPairing {
    /// A pairing handle that answers `Unavailable` with `reason`.
    pub fn unavailable(reason: &str) -> Self {
        let (_tx, rx) = watch::channel(PairingState::default());
        Self {
            cmd: None,
            reason: Arc::from(reason),
            state: rx,
        }
    }

    /// A pairing handle plus the command receiver its actor reads.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn channel(
        state: watch::Receiver<PairingState>,
    ) -> (Self, mpsc::Receiver<PairingCommand>) {
        let (tx, rx) = mpsc::channel(8);
        (
            Self {
                cmd: Some(tx),
                reason: Arc::from(""),
                state,
            },
            rx,
        )
    }

    async fn request(
        &self,
        make: impl FnOnce(oneshot::Sender<ServiceResult<()>>) -> PairingCommand,
    ) -> ServiceResult<()> {
        let Some(cmd) = self.cmd.as_ref() else {
            return Err(ServiceError::unavailable(self.reason.to_string()));
        };
        let (tx, rx) = oneshot::channel();
        cmd.send(make(tx))
            .await
            .map_err(|_| ServiceError::unavailable("Bluetooth service stopped"))?;
        rx.await
            .map_err(|_| ServiceError::unavailable("Bluetooth service stopped"))?
    }

    /// Makes the Pi discoverable and pairable for `phone.pairing_timeout_s`.
    pub async fn start_pairing(&self) -> ServiceResult<()> {
        self.request(|reply| PairingCommand::Start { reply }).await
    }

    /// Closes the pairing window and rejects a waiting passkey.
    pub async fn cancel_pairing(&self) -> ServiceResult<()> {
        self.request(|reply| PairingCommand::Cancel { reply }).await
    }

    /// Answers a passkey confirmation: `true` when the code matches the phone.
    pub async fn confirm_passkey(&self, accept: bool) -> ServiceResult<()> {
        self.request(|reply| PairingCommand::Confirm { accept, reply })
            .await
    }

    /// Asks the paired phones for their hands-free link at once, whatever pause they
    /// have. Returns before one answered.
    pub async fn connect(&self) -> ServiceResult<()> {
        self.request(|reply| PairingCommand::Connect { reply })
            .await
    }

    /// Removes a phone by Bluetooth address.
    pub async fn forget(&self, address: &str) -> ServiceResult<()> {
        if !is_bluetooth_address(address) {
            return Err(ServiceError::invalid("not a Bluetooth address"));
        }
        let address = address.to_ascii_uppercase();
        self.request(|reply| PairingCommand::Forget { address, reply })
            .await
    }

    /// The pairing state; holds the latest value.
    pub fn watch(&self) -> watch::Receiver<PairingState> {
        self.state.clone()
    }
}

/// `AA:BB:CC:DD:EE:FF`, six hex pairs.
pub fn is_bluetooth_address(text: &str) -> bool {
    let parts: Vec<&str> = text.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// A call backend for platforms or configurations without a telephony service.
struct Unavailable {
    reason: String,
}

impl Unavailable {
    fn err(&self) -> ServiceError {
        ServiceError::unavailable(self.reason.clone())
    }
}

#[async_trait]
impl CallBackend for Unavailable {
    async fn run(&self, _events: mpsc::Sender<hfp::HfpEvent>, mut shutdown: Shutdown) {
        shutdown.wait().await;
    }

    async fn dial(&self, _number: &str) -> ServiceResult<()> {
        Err(self.err())
    }

    async fn answer(&self, _call_id: &str) -> ServiceResult<()> {
        Err(self.err())
    }

    async fn hang_up(&self, _call_id: &str) -> ServiceResult<()> {
        Err(self.err())
    }

    async fn answer_waiting(&self, _waiting_id: &str) -> ServiceResult<()> {
        Err(self.err())
    }

    async fn swap_calls(&self) -> ServiceResult<()> {
        Err(self.err())
    }

    async fn hang_up_all(&self, _waiting_id: Option<&str>) -> ServiceResult<()> {
        Err(self.err())
    }

    async fn send_tones(&self, _digits: &str) -> ServiceResult<()> {
        Err(self.err())
    }
}

/// Starts the phone subsystem. Never fails because a piece of hardware is
/// missing: the telephony and pairing handles answer `Unavailable` instead, and
/// the daemon keeps running. The only error is a failure to build the
/// subsystem itself, which this version does not produce.
pub async fn start(
    cfg: Arc<Config>,
    deps: PhoneDeps,
    shutdown: Shutdown,
) -> Result<Phone, PhoneError> {
    let phone_cfg = cfg.phone.clone();
    let alert_sink = cfg.media.alert_sink.clone();
    // Reading and parsing the cache (up to 5000 contacts) is blocking work.
    let cache_path = phone_cfg.contacts_cache_path.clone();
    let book = match tokio::task::spawn_blocking(move || ContactBook::load(&cache_path)).await {
        Ok(book) => book,
        Err(e) => {
            tracing::warn!(error = %e, "phone book cache not loaded");
            ContactBook::new()
        }
    };
    tracing::info!(contacts = book.len(), "phone subsystem starting");

    if !phone_cfg.enabled {
        return Ok(inert(
            phone_cfg,
            alert_sink,
            deps,
            book,
            shutdown,
            "phone calls are disabled in the configuration",
        ));
    }

    #[cfg(target_os = "linux")]
    let phone = {
        let (pairing_state_tx, pairing_state_rx) = watch::channel(PairingState::default());
        let (bluetooth, pairing_rx) = BluetoothPairing::channel(pairing_state_rx);
        // Set by the call backend while the hands-free link is up; the pairing
        // actor reconnects a phone when it is down.
        let (link_tx, link) = watch::channel(linux::HfpLink::default());
        let backend = linux::backend(Arc::clone(&cfg), link_tx);
        let events = deps.events.clone();
        let settings = deps.settings.clone();
        let (music, music_state, keys) = PhoneMusic::channel();
        linux::hci::spawn(link.clone(), shutdown.clone());
        linux::spawn_player(
            settings.clone(),
            link.clone(),
            music_state,
            keys,
            shutdown.clone(),
        );
        let telephony = service::spawn(
            phone_cfg.clone(),
            alert_sink,
            deps,
            backend,
            book,
            shutdown.clone(),
        );
        linux::bluez::spawn(
            phone_cfg,
            settings,
            pairing_rx,
            pairing_state_tx,
            link,
            events,
            shutdown,
        );
        Phone {
            telephony: Arc::new(telephony),
            bluetooth,
            music,
        }
    };

    #[cfg(not(target_os = "linux"))]
    let phone = {
        let _ = cfg;
        inert(
            phone_cfg,
            alert_sink,
            deps,
            book,
            shutdown,
            "telephony needs Linux with BlueZ and PipeWire",
        )
    };

    Ok(phone)
}

/// The subsystem without a telephony backend: the actor runs, every
/// operation that needs the phone answers `Unavailable`.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn inert(
    cfg: carlink_core::config::PhoneConfig,
    alert_sink: String,
    deps: PhoneDeps,
    book: ContactBook,
    shutdown: Shutdown,
    reason: &str,
) -> Phone {
    let backend: Arc<dyn CallBackend> = Arc::new(Unavailable {
        reason: reason.to_owned(),
    });
    let telephony = service::spawn(cfg, alert_sink, deps, backend, book, shutdown);
    Phone {
        telephony: Arc::new(telephony),
        bluetooth: BluetoothPairing::unavailable(reason),
        music: PhoneMusic::none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_addresses_are_validated() {
        assert!(is_bluetooth_address("AA:BB:CC:DD:EE:01"));
        assert!(is_bluetooth_address("aa:bb:cc:dd:ee:01"));
        assert!(!is_bluetooth_address("AA:BB:CC:DD:EE"));
        assert!(!is_bluetooth_address("AA:BB:CC:DD:EE:0G"));
        assert!(!is_bluetooth_address("/org/bluez/hci0"));
    }

    #[tokio::test]
    async fn unavailable_pairing_answers_unavailable() {
        let p = BluetoothPairing::unavailable("no BlueZ");
        let err = p.start_pairing().await.unwrap_err();
        assert_eq!(err.kind(), "unavailable");
        assert_eq!(
            p.forget("nope").await.unwrap_err().kind(),
            "invalid_argument"
        );
    }

    struct Silent;

    #[async_trait]
    impl Telephony for Silent {
        async fn dial(&self, _n: &str) -> ServiceResult<()> {
            Ok(())
        }
        async fn answer(&self) -> ServiceResult<()> {
            Ok(())
        }
        async fn hang_up(&self) -> ServiceResult<()> {
            Ok(())
        }
        async fn send_dtmf(&self, _d: &str) -> ServiceResult<()> {
            Ok(())
        }
        async fn set_muted(&self, _m: bool) -> ServiceResult<()> {
            Ok(())
        }
        async fn call_state(&self) -> ServiceResult<carlink_core::CallState> {
            Ok(carlink_core::CallState::default())
        }
        fn watch_calls(&self) -> watch::Receiver<carlink_core::CallState> {
            watch::channel(carlink_core::CallState::default()).1
        }
        async fn find_contacts(
            &self,
            _q: &str,
            _l: usize,
        ) -> ServiceResult<Vec<carlink_core::Contact>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn telephony_trait_is_object_safe() {
        let t: Arc<dyn Telephony> = Arc::new(Silent);
        assert_eq!(Arc::strong_count(&t), 1);
    }
}
