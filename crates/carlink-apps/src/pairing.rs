//! "Send from iPhone" pairing (spec 09 section 9.2).
//!
//! A six-digit code is shown on the car screen for a short time. Redeeming it
//! once creates a device with a random bearer token. Only the SHA-256 of the
//! token is stored; the token itself is returned exactly once.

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StoredDevice {
    device_id: String,
    name: String,
    created_unix_ms: u64,
    #[serde(default)]
    last_used_unix_ms: Option<u64>,
    token_sha256: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TokenFile {
    devices: Vec<StoredDevice>,
}

#[derive(Debug)]
struct OpenCode {
    value: String,
    expires: Instant,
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
}

/// Owns the pairing code and the paired devices. Cheap to clone.
#[derive(Clone, Debug)]
pub struct PairingManager {
    inner: Arc<Mutex<Inner>>,
    path: Arc<PathBuf>,
    cfg: Arc<HttpConfig>,
    tx: watch::Sender<PairingState>,
    /// Serialises saves so the newest list is the one left on disk.
    save_gate: Arc<Mutex<()>>,
}

/// Writes the newest device list. Runs under `gate`, so overlapping saves
/// are ordered and the last one to finish holds the latest state.
fn write_latest(inner: &Mutex<Inner>, gate: &Mutex<()>, path: &std::path::Path) {
    let _gate = gate.lock().unwrap_or_else(|p| p.into_inner());
    let devices = inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .devices
        .clone();
    let result = serde_json::to_vec_pretty(&TokenFile { devices })
        .map_err(|e| carlink_core::CoreError::Ipc(format!("device encode: {e}")))
        .and_then(|bytes| fsutil::write_atomic_private(path, &bytes));
    if let Err(e) = result {
        tracing::error!(error = %e, "could not save paired-device file");
    }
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

    /// Opens a pairing code for `http.pairing_code_ttl_s` seconds.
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
                expires: Instant::now() + Duration::from_secs(u64::from(ttl)),
            });
        }
        tracing::info!("HTTP pairing code opened");
        self.publish();
        Ok((code, ttl))
    }

    /// Closes the code (the Settings screen was left).
    pub async fn cancel_pairing(&self) {
        self.lock().code = None;
        self.publish();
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
        let token;
        let device_id = uuid::Uuid::new_v4().to_string();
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
            inner.code = None;
            inner.attempts = 0;
            token = random_token();
            let name: String = device_name
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect();
            inner.devices.push(StoredDevice {
                device_id: device_id.clone(),
                name: if name.trim().is_empty() {
                    "phone".into()
                } else {
                    name
                },
                created_unix_ms: carlink_core::time::unix_ms(),
                last_used_unix_ms: None,
                token_sha256: sha256_hex(token.as_bytes()),
            });
        }
        self.save_in_background();
        tracing::info!("phone paired over HTTP");
        self.publish();
        Ok((token, device_id))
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
        let (code, expires, url) = match inner.code.as_ref().filter(|c| c.expires > Instant::now())
        {
            Some(open) => (
                Some(open.value.clone()),
                Some(open.expires.duration_since(Instant::now()).as_secs() as u32),
                Some(format!(
                    "http://{}.local:{}/",
                    self.cfg.hostname, self.cfg.port
                )),
            ),
            None => (None, None, None),
        };
        let state = PairingState {
            http_code: code,
            http_code_expires_s: expires,
            http_url: url,
            http_devices: inner.devices.iter().map(to_public).collect(),
            ..PairingState::default()
        };
        drop(inner);
        self.tx.send_replace(state);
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
    async fn code_redeems_once_and_token_authenticates() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PairingManager::load(cfg(dir.path(), 5));
        let (code, ttl) = mgr.start_pairing().await.unwrap();
        assert_eq!(code.len(), 6);
        assert_eq!(ttl, 120);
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
