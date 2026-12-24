//! "Send from iPhone" pairing (spec 09 section 9.2).
//!
//! A QR code and a six-digit code are shown on the car screen for a short
//! time. Redeeming either one creates a device with a random bearer token and
//! closes both. Only the SHA-256 of the token is stored; the token itself is
//! returned exactly once.
//!
//! The QR code is a link to the setup page with a one-time secret in its
//! fragment, which a browser never sends. The page proves that it has the
//! secret, and both sides derive a key from it (see [`crate::seal`]). Only a
//! device paired that way can change keys and sign-ins.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use carlink_core::config::HttpConfig;
use carlink_core::fsutil;
use carlink_core::ipc::{PairedDevice, PairingState};
use carlink_core::{ServiceError, ServiceResult};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::sync::watch;

use crate::encode::{random_code, random_token, sha256_hex};
use crate::seal::{self, DeviceKey, Envelope};

/// Length of the pairing code.
pub const CODE_DIGITS: u32 = 6;

/// Why a redeem attempt was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairError {
    /// No code is open (or it expired).
    Closed,
    /// Too many wrong codes; pairing is locked for this many seconds.
    Locked(u32),
    /// Wrong code; this many attempts remain before the lock.
    Wrong(u8),
}

/// Why a sealed message was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealError {
    /// The device was paired with the six digits (or is gone): it has no key.
    NoKey,
    /// The message was not sealed by this device for this purpose.
    Refused,
    /// The counter was used before; this is the last one accepted.
    Stale(u64),
    /// The counter could not be stored, so the message must not count.
    Storage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StoredDevice {
    device_id: String,
    name: String,
    created_unix_ms: u64,
    #[serde(default)]
    last_used_unix_ms: Option<u64>,
    token_sha256: String,
    /// Only for a device paired by QR code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    setup_key: Option<DeviceKey>,
    /// Counter of the last sealed message accepted.
    #[serde(default)]
    counter: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TokenFile {
    devices: Vec<StoredDevice>,
}

/// What the car screen shows while pairing is open.
struct OpenCode {
    value: String,
    /// In the QR code only.
    secret: String,
    expires: Instant,
}

impl std::fmt::Debug for OpenCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenCode")
            .field("expires", &self.expires)
            .finish_non_exhaustive()
    }
}

/// How often a device's last-use time is saved, at most.
pub const USAGE_SAVE_EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Default)]
struct Inner {
    code: Option<OpenCode>,
    attempts: u8,
    locked_until: Option<Instant>,
    devices: Vec<StoredDevice>,
    /// When the device list was last saved because of a use.
    usage_saved_at: Option<Instant>,
    /// Where the phone API listens now.
    address: Option<SocketAddr>,
}

/// Owns the pairing code and the paired devices. Cheap to clone.
#[derive(Clone)]
pub struct PairingManager {
    inner: Arc<Mutex<Inner>>,
    path: Arc<PathBuf>,
    cfg: Arc<HttpConfig>,
    tx: watch::Sender<PairingState>,
    /// Serialises saves so the newest list is the one left on disk.
    save_gate: Arc<Mutex<()>>,
}

impl std::fmt::Debug for PairingManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The published state holds the code and the setup link.
        f.debug_struct("PairingManager").finish_non_exhaustive()
    }
}

/// Writes the newest device list. Runs under `gate`, so overlapping saves
/// are ordered and the last one to finish holds the latest state.
fn write_latest(inner: &Mutex<Inner>, gate: &Mutex<()>, path: &std::path::Path) -> bool {
    let _gate = gate.lock().unwrap_or_else(|p| p.into_inner());
    let devices = inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .devices
        .clone();
    let result = serde_json::to_vec_pretty(&TokenFile { devices })
        .map_err(|e| carlink_core::CoreError::Ipc(format!("device encode: {e}")))
        .and_then(|bytes| fsutil::write_atomic_private(path, &bytes));
    if let Err(e) = &result {
        tracing::error!(error = %e, "could not save paired-device file");
    }
    result.is_ok()
}

impl PairingManager {
    /// Loads the device list. A missing file means no devices.
    pub fn load(cfg: HttpConfig) -> Self {
        let path = cfg.tokens_path.clone();
        let devices = match fsutil::read_optional(&path) {
            Ok(Some(bytes)) => serde_json::from_slice::<TokenFile>(&bytes)
                .map(|f| f.devices)
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "paired-device file is corrupt; no devices loaded");
                    Vec::new()
                }),
            _ => Vec::new(),
        };
        let (tx, _rx) = watch::channel(PairingState::default());
        let mgr = Self {
            inner: Arc::new(Mutex::new(Inner {
                devices,
                ..Inner::default()
            })),
            path: Arc::new(path),
            cfg: Arc::new(cfg),
            tx,
            save_gate: Arc::new(Mutex::new(())),
        };
        mgr.publish();
        mgr
    }

    /// Tells where the phone API listens. An open setup link follows it.
    pub fn set_address(&self, address: Option<SocketAddr>) {
        let changed = {
            let mut inner = self.lock();
            let changed = inner.address != address;
            inner.address = address;
            changed
        };
        if changed {
            self.publish();
        }
    }

    /// Opens a pairing code and the setup link for `http.pairing_code_ttl_s`
    /// seconds. Both leave the published state when the time is over.
    pub async fn start_pairing(&self) -> ServiceResult<(String, u32)> {
        let code = random_code(CODE_DIGITS);
        let ttl = self.cfg.pairing_code_ttl_s;
        {
            let mut inner = self.lock();
            if let Some(until) = inner.locked_until {
                if until > Instant::now() {
                    let secs = until.duration_since(Instant::now()).as_secs() as u32 + 1;
                    return Err(ServiceError::denied(format!(
                        "pairing locked for {secs} s after wrong codes"
                    )));
                }
                inner.locked_until = None;
            }
            inner.attempts = 0;
            inner.code = Some(OpenCode {
                value: code.clone(),
                secret: random_token(),
                expires: Instant::now() + Duration::from_secs(u64::from(ttl)),
            });
        }
        tracing::info!("HTTP pairing code opened");
        self.publish();
        let manager = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(u64::from(ttl))).await;
            manager.close_expired();
        });
        Ok((code, ttl))
    }

    /// Closes the code (the Settings screen was left).
    pub async fn cancel_pairing(&self) {
        self.lock().code = None;
        self.publish();
    }

    /// Forgets a code whose time is over. A newer one stays.
    fn close_expired(&self) {
        let closed = {
            let mut inner = self.lock();
            let over = inner
                .code
                .as_ref()
                .is_some_and(|c| c.expires <= Instant::now());
            if over {
                inner.code = None;
            }
            over
        };
        if closed {
            self.publish();
        }
    }

    /// Paired phones, newest first.
    pub async fn devices(&self) -> Vec<PairedDevice> {
        let inner = self.lock();
        let mut out: Vec<PairedDevice> = inner.devices.iter().map(to_public).collect();
        out.sort_by_key(|d| std::cmp::Reverse(d.created_unix_ms));
        out
    }

    /// Removes a device; its token stops working at once.
    pub async fn revoke(&self, device_id: &str) -> ServiceResult<()> {
        {
            // The token stops working now; the saved file follows in the background.
            let mut inner = self.lock();
            let before = inner.devices.len();
            inner.devices.retain(|d| d.device_id != device_id);
            if inner.devices.len() == before {
                return Err(ServiceError::not_found("no such paired device"));
            }
        }
        self.save_in_background();
        self.publish();
        Ok(())
    }

    /// Pairing state for the Settings screen (`http_*` fields).
    pub fn watch(&self) -> watch::Receiver<PairingState> {
        self.tx.subscribe()
    }

    /// Redeems a code for a new device. Returns the token once.
    pub fn redeem(&self, code: &str, device_name: &str) -> Result<(String, String), PairError> {
        let added;
        {
            let mut inner = self.lock();
            if let Some(until) = inner.locked_until {
                if until > Instant::now() {
                    let secs = until.duration_since(Instant::now()).as_secs() as u32 + 1;
                    return Err(PairError::Locked(secs));
                }
                inner.locked_until = None;
            }
            let matches = match inner.code.as_ref() {
                Some(open) if open.expires > Instant::now() => {
                    bool::from(open.value.as_bytes().ct_eq(code.as_bytes()))
                }
                _ => return Err(PairError::Closed),
            };
            if !matches {
                inner.attempts = inner.attempts.saturating_add(1);
                let max = self.cfg.pairing_max_attempts.max(1);
                if inner.attempts >= max {
                    inner.code = None;
                    inner.attempts = 0;
                    inner.locked_until = Some(
                        Instant::now() + Duration::from_secs(u64::from(self.cfg.pairing_lockout_s)),
                    );
                    tracing::warn!("pairing locked after wrong codes");
                    drop(inner);
                    self.publish();
                    return Err(PairError::Locked(self.cfg.pairing_lockout_s));
                }
                let remaining = max - inner.attempts;
                drop(inner);
                self.publish();
                return Err(PairError::Wrong(remaining));
            }
            added = inner.add_device(device_name, None);
        }
        self.save_in_background();
        tracing::info!("phone paired over HTTP");
        self.publish();
        Ok(added)
    }

    /// Redeems the setup link. `proof` is [`seal::pairing_proof`] of the
    /// secret in it. `old_token` is the token the browser had until now: its
    /// device is replaced, so scanning again does not leave a second entry.
    ///
    /// Wrong proofs do not lock pairing: 256 random bits cannot be guessed,
    /// and the lock would let anybody on the Wi-Fi close the QR code.
    pub fn redeem_link(
        &self,
        proof: &str,
        device_name: &str,
        old_token: Option<&str>,
    ) -> Result<(String, String), PairError> {
        let added;
        {
            let mut inner = self.lock();
            let secret = match inner.code.as_ref() {
                Some(open) if open.expires > Instant::now() => &open.secret,
                _ => return Err(PairError::Closed),
            };
            let want = seal::pairing_proof(secret);
            if !bool::from(want.as_bytes().ct_eq(proof.as_bytes())) {
                return Err(PairError::Closed);
            }
            let key = seal::device_key(secret);
            if let Some(old) = old_token {
                inner.forget_token(old);
            }
            added = inner.add_device(device_name, Some(key));
        }
        self.save_in_background();
        tracing::info!("phone paired with the setup link");
        self.publish();
        Ok(added)
    }

    /// Pairs a device that is known to be the owner's. Returns its token, its
    /// id and the secret for its key, which may only be sent over an encrypted
    /// connection. An open code stays open.
    pub fn admit(&self, device_name: &str, old_token: Option<&str>) -> (String, String, String) {
        let secret = random_token();
        let (token, device_id) = {
            let mut inner = self.lock();
            if let Some(old) = old_token {
                inner.forget_token(old);
            }
            inner.push_device(device_name, Some(seal::device_key(&secret)))
        };
        self.save_in_background();
        tracing::info!("a device of the owner paired over Tailscale");
        self.publish();
        (token, device_id, secret)
    }

    /// `true` when the device can send sealed messages.
    pub fn has_key(&self, device_id: &str) -> bool {
        self.lock()
            .devices
            .iter()
            .any(|d| d.device_id == device_id && d.setup_key.is_some())
    }

    /// Opens a sealed message of a paired device and uses up its counter. The
    /// counter is on disk before this returns, so the same message is refused
    /// after a restart too. Blocking: call it off the async runtime.
    pub fn open_sealed(
        &self,
        device_id: &str,
        purpose: &str,
        msg: &Envelope,
    ) -> Result<Vec<u8>, SealError> {
        let text = {
            let mut inner = self.lock();
            let device = inner
                .devices
                .iter_mut()
                .find(|d| d.device_id == device_id)
                .ok_or(SealError::NoKey)?;
            let key = device.setup_key.as_ref().ok_or(SealError::NoKey)?;
            let text = seal::open(key, purpose, device_id, msg).ok_or(SealError::Refused)?;
            if msg.counter <= device.counter {
                return Err(SealError::Stale(device.counter));
            }
            device.counter = msg.counter;
            text
        };
        if write_latest(&self.inner, &self.save_gate, &self.path) {
            Ok(text)
        } else {
            Err(SealError::Storage)
        }
    }

    /// Checks a bearer token; returns the device id when it belongs to a paired phone.
    pub fn authenticate(&self, token: &str) -> Option<String> {
        let want = sha256_hex(token.as_bytes());
        let mut inner = self.lock();
        let mut found = None;
        for d in &mut inner.devices {
            let same = bool::from(d.token_sha256.as_bytes().ct_eq(want.as_bytes()));
            if same {
                d.last_used_unix_ms = Some(carlink_core::time::unix_ms());
                found = Some(d.device_id.clone());
            }
        }
        // The last-use time is saved at most every USAGE_SAVE_EVERY, never per request.
        let save = found.is_some()
            && inner
                .usage_saved_at
                .is_none_or(|at| at.elapsed() >= USAGE_SAVE_EVERY);
        if save {
            inner.usage_saved_at = Some(Instant::now());
        }
        drop(inner);
        if save {
            self.save_in_background();
        }
        found
    }

    /// Name of a paired device, for log lines and banners.
    pub fn device_name(&self, device_id: &str) -> Option<String> {
        self.lock()
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .map(|d| d.name.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned lock still holds consistent data for these small fields.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Saves the device list off the request path (a short-lived thread;
    /// saves are rare). Tests save inline so they can read the file at once.
    fn save_in_background(&self) {
        let inner = Arc::clone(&self.inner);
        let gate = Arc::clone(&self.save_gate);
        let path = Arc::clone(&self.path);
        #[cfg(test)]
        {
            write_latest(&inner, &gate, &path);
        }
        #[cfg(not(test))]
        {
            let spawned = std::thread::Builder::new()
                .name("pairing-save".into())
                .spawn(move || write_latest(&inner, &gate, &path));
            if let Err(e) = spawned {
                tracing::error!(error = %e, "could not start the paired-device save");
            }
        }
    }

    fn publish(&self) {
        let inner = self.lock();
        let (code, expires, url, link) =
            match inner.code.as_ref().filter(|c| c.expires > Instant::now()) {
                Some(open) => (
                    Some(open.value.clone()),
                    Some(open.expires.duration_since(Instant::now()).as_secs() as u32),
                    Some(format!(
                        "http://{}.local:{}/",
                        self.cfg.hostname, self.cfg.port
                    )),
                    inner
                        .address
                        .map(|address| format!("http://{address}/#{}", open.secret)),
                ),
                None => (None, None, None, None),
            };
        let state = PairingState {
            http_code: code,
            http_code_expires_s: expires,
            http_url: url,
            setup_link: link,
            http_devices: inner.devices.iter().map(to_public).collect(),
            ..PairingState::default()
        };
        drop(inner);
        self.tx.send_replace(state);
    }
}

impl Inner {
    /// Adds a device and closes pairing. Returns its token and id.
    fn add_device(&mut self, name: &str, setup_key: Option<DeviceKey>) -> (String, String) {
        self.code = None;
        self.attempts = 0;
        self.push_device(name, setup_key)
    }

    /// Removes the device that has this token.
    fn forget_token(&mut self, token: &str) {
        let old = sha256_hex(token.as_bytes());
        self.devices
            .retain(|d| !bool::from(d.token_sha256.as_bytes().ct_eq(old.as_bytes())));
    }

    fn push_device(&mut self, name: &str, setup_key: Option<DeviceKey>) -> (String, String) {
        let token = random_token();
        let device_id = uuid::Uuid::new_v4().to_string();
        let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
        self.devices.push(StoredDevice {
            device_id: device_id.clone(),
            name: if name.trim().is_empty() {
                "phone".into()
            } else {
                name
            },
            created_unix_ms: carlink_core::time::unix_ms(),
            last_used_unix_ms: None,
            token_sha256: sha256_hex(token.as_bytes()),
            setup_key,
            counter: 0,
        });
        (token, device_id)
    }
}

fn to_public(d: &StoredDevice) -> PairedDevice {
    PairedDevice {
        device_id: d.device_id.clone(),
        name: d.name.clone(),
        created_unix_ms: d.created_unix_ms,
        last_used_unix_ms: d.last_used_unix_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(dir: &std::path::Path, attempts: u8) -> HttpConfig {
        HttpConfig {
            tokens_path: dir.join("phones.json"),
            pairing_max_attempts: attempts,
            pairing_lockout_s: 300,
            ..HttpConfig::default()
        }
    }

    #[tokio::test]
    async fn an_admitted_device_gets_a_key_and_leaves_the_code_open() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        let (code, _) = mgr.start_pairing().await.unwrap();
        let (first, _, _) = mgr.admit("pc", None);
        let (token, id, secret) = mgr.admit("pc", Some(&first));
        assert_eq!(mgr.authenticate(&token), Some(id.clone()));
        assert_eq!(mgr.authenticate(&first), None, "pairing again replaces");
        assert!(mgr.has_key(&id) && !secret.is_empty());
        assert!(mgr.redeem(&code, "phone").is_ok());
        assert_eq!(mgr.devices().await.len(), 2);
    }

    #[tokio::test]
    async fn code_redeems_once_and_token_authenticates() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        let (code, ttl) = mgr.start_pairing().await.unwrap();
        assert_eq!(code.len(), 6);
        assert_eq!(ttl, 300);
        let (token, id) = mgr.redeem(&code, "Dan's iPhone").unwrap();
        assert_eq!(token.len(), 43);
        assert_eq!(mgr.authenticate(&token).as_deref(), Some(id.as_str()));
        assert!(mgr.authenticate("wrong").is_none());
        // The code is single use.
        assert_eq!(mgr.redeem(&code, "x"), Err(PairError::Closed));
        // The state tracks the device and the closed code.
        let state = mgr.watch().borrow().clone();
        assert!(state.http_code.is_none());
        assert_eq!(state.http_devices.len(), 1);
    }

    #[tokio::test]
    async fn token_is_stored_only_as_hash() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        let (code, _) = mgr.start_pairing().await.unwrap();
        let (token, _) = mgr.redeem(&code, "phone").unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("phones.json")).unwrap();
        assert!(!on_disk.contains(&token));
        assert!(on_disk.contains(&sha256_hex(token.as_bytes())));
    }

    #[tokio::test]
    async fn wrong_codes_lock_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 3));
        let (code, _) = mgr.start_pairing().await.unwrap();
        let wrong = if code == "000000" { "111111" } else { "000000" };
        assert_eq!(mgr.redeem(wrong, "p"), Err(PairError::Wrong(2)));
        assert_eq!(mgr.redeem(wrong, "p"), Err(PairError::Wrong(1)));
        assert!(matches!(mgr.redeem(wrong, "p"), Err(PairError::Locked(s)) if s == 300));
        // Even the right code is refused during the lock.
        assert!(matches!(mgr.redeem(&code, "p"), Err(PairError::Locked(_))));
        assert!(mgr.start_pairing().await.is_err());
    }

    #[tokio::test]
    async fn revoke_stops_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        let (code, _) = mgr.start_pairing().await.unwrap();
        let (token, id) = mgr.redeem(&code, "p").unwrap();
        mgr.revoke(&id).await.unwrap();
        assert!(mgr.authenticate(&token).is_none());
        assert!(mgr.revoke(&id).await.is_err());
    }

    fn secret_of(mgr: &PairingManager) -> String {
        let link = mgr.watch().borrow().setup_link.clone().unwrap();
        link.split_once('#').unwrap().1.to_string()
    }

    fn sealed(secret: &str, id: &str, counter: u64, text: &str) -> Envelope {
        let key = seal::device_key(secret);
        seal::seal(&key, "key", id, counter, [7; 12], text.as_bytes())
    }

    #[tokio::test]
    async fn the_setup_link_follows_the_address_and_works_once() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        let (code, _) = mgr.start_pairing().await.unwrap();
        assert_eq!(mgr.watch().borrow().setup_link, None, "no address yet");
        mgr.set_address(Some("192.168.50.10:8787".parse().unwrap()));
        let secret = secret_of(&mgr);
        assert_eq!(secret.len(), 43);
        mgr.set_address(Some("192.168.50.11:8787".parse().unwrap()));
        assert_eq!(
            mgr.watch().borrow().setup_link.as_deref(),
            Some(format!("http://192.168.50.11:8787/#{secret}").as_str())
        );
        assert!(!format!("{mgr:?}").contains(&secret));
        assert!(!format!("{:?}", mgr.lock().code).contains(&code));

        // A wrong proof, or the secret itself, neither pairs nor locks.
        for _ in 0..20 {
            assert_eq!(mgr.redeem_link(&secret, "p", None), Err(PairError::Closed));
        }
        let proof = seal::pairing_proof(&secret);
        let (token, id) = mgr.redeem_link(&proof, "p", None).unwrap();
        assert_eq!(mgr.authenticate(&token).as_deref(), Some(id.as_str()));
        assert!(mgr.has_key(&id));
        // Both ways in are closed now.
        assert_eq!(mgr.redeem_link(&proof, "p", None), Err(PairError::Closed));
        assert_eq!(mgr.redeem(&code, "p"), Err(PairError::Closed));
        assert_eq!(mgr.watch().borrow().setup_link, None);
    }

    #[tokio::test]
    async fn scanning_again_replaces_the_browser() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        mgr.set_address(Some("192.168.50.10:8787".parse().unwrap()));
        let (code, _) = mgr.start_pairing().await.unwrap();
        let (old, old_id) = mgr.redeem(&code, "p").unwrap();
        assert!(!mgr.has_key(&old_id));
        mgr.start_pairing().await.unwrap();
        let proof = seal::pairing_proof(&secret_of(&mgr));
        mgr.redeem_link(&proof, "p", Some(&old)).unwrap();
        assert!(mgr.authenticate(&old).is_none());
        assert_eq!(mgr.devices().await.len(), 1);
    }

    #[tokio::test]
    async fn wrong_codes_close_the_link_too() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 1));
        mgr.set_address(Some("192.168.50.10:8787".parse().unwrap()));
        mgr.start_pairing().await.unwrap();
        let proof = seal::pairing_proof(&secret_of(&mgr));
        assert!(matches!(mgr.redeem("x", "p"), Err(PairError::Locked(_))));
        assert_eq!(mgr.redeem_link(&proof, "p", None), Err(PairError::Closed));
    }

    #[tokio::test]
    async fn an_expired_code_leaves_the_screen() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg(dir.path(), 5);
        cfg.pairing_code_ttl_s = 1;
        let mgr = PairingManager::load(cfg);
        mgr.start_pairing().await.unwrap();
        let mut rx = mgr.watch();
        assert!(rx.borrow().http_code.is_some());
        tokio::time::timeout(
            Duration::from_secs(5),
            rx.wait_for(|s| s.http_code.is_none()),
        )
        .await
        .expect("published without anybody asking")
        .unwrap();
    }

    #[tokio::test]
    async fn a_sealed_message_counts_once_even_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        mgr.set_address(Some("192.168.50.10:8787".parse().unwrap()));
        mgr.start_pairing().await.unwrap();
        let secret = secret_of(&mgr);
        let proof = seal::pairing_proof(&secret);
        let (_, id) = mgr.redeem_link(&proof, "p", None).unwrap();
        let first = sealed(&secret, &id, 10, "one");
        assert_eq!(mgr.open_sealed(&id, "key", &first).unwrap(), b"one");
        let again = PairingManager::load(cfg(dir.path(), 5));
        for mgr in [&mgr, &again] {
            assert_eq!(
                mgr.open_sealed(&id, "key", &first),
                Err(SealError::Stale(10))
            );
            assert_eq!(
                mgr.open_sealed(&id, "other", &first),
                Err(SealError::Refused)
            );
        }
        let next = sealed(&secret, &id, 11, "two");
        assert_eq!(again.open_sealed(&id, "key", &next).unwrap(), b"two");
        again.start_pairing().await.unwrap();
        let code = again.watch().borrow().http_code.clone().unwrap();
        let (_, plain) = again.redeem(&code, "digits").unwrap();
        assert_eq!(
            again.open_sealed(&plain, "key", &next),
            Err(SealError::NoKey)
        );
    }

    #[tokio::test]
    async fn a_file_from_before_the_setup_link_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let old = format!(
            r#"{{"devices":[{{"device_id":"d","name":"p","created_unix_ms":1,"token_sha256":"{}"}}]}}"#,
            sha256_hex(b"T")
        );
        std::fs::write(dir.path().join("phones.json"), old).unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        assert_eq!(mgr.authenticate("T").as_deref(), Some("d"));
        assert!(!mgr.has_key("d"));
    }

    #[tokio::test]
    async fn devices_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        let (code, _) = mgr.start_pairing().await.unwrap();
        let (token, _) = mgr.redeem(&code, "p").unwrap();
        let again = PairingManager::load(cfg(dir.path(), 5));
        assert!(again.authenticate(&token).is_some());
    }
}
