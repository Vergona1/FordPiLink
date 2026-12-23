//! Bluetooth pairing state (spec 06 section 4.4), platform neutral.
//!
//! The BlueZ agent on Linux drives this state: it opens the pairing window
//! from the Settings screen, shows a six-digit passkey while one is waiting for
//! an answer, and rejects a passkey nobody answered within
//! [`PASSKEY_TIMEOUT_MS`]. The shell only sees the `bluetooth_*` fields of
//! [`PairingState`].

use std::time::Duration;

use carlink_core::ServiceError;
use carlink_core::ipc::PairingState;

/// How long a passkey waits for an answer before it is rejected, ms.
pub const PASSKEY_TIMEOUT_MS: u64 = 30_000;

/// When the hands-free connect attempts of one outage are made, in seconds
/// since the outage was noticed (spec 4.4). After the last entry the
/// configured reconnect interval applies.
pub const RECONNECT_STEPS_S: [u64; 5] = [0, 2, 5, 10, 20];

/// The pause after attempt number `step` (counted from zero) of an outage,
/// before the next attempt: the gap to the next entry of
/// [`RECONNECT_STEPS_S`], then `interval_s` (at least one second).
pub fn reconnect_delay(step: usize, interval_s: u32) -> Duration {
    let next = step
        .checked_add(1)
        .and_then(|next| RECONNECT_STEPS_S.get(next));
    match (RECONNECT_STEPS_S.get(step), next) {
        (Some(this), Some(next)) => Duration::from_secs(next.saturating_sub(*this)),
        _ => Duration::from_secs(u64::from(interval_s.max(1))),
    }
}

/// A passkey waiting for the owner's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPasskey {
    /// Name of the device asking to pair (or its address).
    pub device: String,
    /// Six digits, zero padded, as the phone shows them.
    pub code: String,
    /// Monotonic time after which the request is rejected.
    pub deadline_ms: u64,
}

/// The pairing window, the passkey and the known phones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairingMachine {
    open_until_ms: Option<u64>,
    passkey: Option<PendingPasskey>,
    devices: Vec<(String, String)>,
}

impl PairingMachine {
    /// A closed window with no devices.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the window for `timeout_s` seconds from `now_ms`.
    pub fn open(&mut self, now_ms: u64, timeout_s: u32) {
        self.open_until_ms = Some(now_ms.saturating_add(u64::from(timeout_s) * 1000));
    }

    /// Closes the window and drops any passkey waiting for an answer.
    /// Returns `true` when the window was open.
    pub fn close(&mut self) -> bool {
        self.passkey = None;
        self.open_until_ms.take().is_some()
    }

    /// `true` while the window is open at `now_ms`.
    pub fn is_open(&self, now_ms: u64) -> bool {
        self.open_until_ms.is_some_and(|until| now_ms < until)
    }

    /// When the window closes, if it is open.
    pub const fn closes_at(&self) -> Option<u64> {
        self.open_until_ms
    }

    /// Starts a passkey confirmation. Only allowed while the window is open.
    pub fn begin_confirmation(
        &mut self,
        device: &str,
        passkey: u32,
        now_ms: u64,
    ) -> Result<(), ServiceError> {
        if !self.is_open(now_ms) {
            return Err(ServiceError::denied("pairing is not open"));
        }
        if self.passkey.is_some() {
            return Err(ServiceError::denied("another pairing request is waiting"));
        }
        self.passkey = Some(PendingPasskey {
            device: device.to_owned(),
            code: format!("{:06}", passkey % 1_000_000),
            deadline_ms: now_ms.saturating_add(PASSKEY_TIMEOUT_MS),
        });
        Ok(())
    }

    /// The passkey waiting for an answer.
    pub const fn pending(&self) -> Option<&PendingPasskey> {
        self.passkey.as_ref()
    }

    /// Removes the waiting passkey and returns it (the caller answers BlueZ).
    pub fn take_passkey(&mut self) -> Option<PendingPasskey> {
        self.passkey.take()
    }

    /// Replaces the list of known phones as `(address, name)`.
    pub fn set_devices(&mut self, devices: Vec<(String, String)>) {
        self.devices = devices;
    }

    /// The known phones.
    pub fn devices(&self) -> &[(String, String)] {
        &self.devices
    }

    /// The state for the Settings screen; HTTP fields are left empty.
    pub fn snapshot(&self, now_ms: u64) -> PairingState {
        PairingState {
            bluetooth_discoverable: self.is_open(now_ms),
            bluetooth_passkey: self.passkey.as_ref().map(|p| p.code.clone()),
            bluetooth_candidate: self.passkey.as_ref().map(|p| p.device.clone()),
            bluetooth_devices: self.devices.clone(),
            ..PairingState::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_opens_and_expires() {
        let mut p = PairingMachine::new();
        assert!(!p.is_open(0));
        p.open(1_000, 120);
        assert!(p.is_open(1_000));
        assert!(p.is_open(120_999));
        assert!(!p.is_open(121_000));
        assert_eq!(p.closes_at(), Some(121_000));
        assert!(p.close());
        assert!(!p.close());
    }

    #[test]
    fn passkey_needs_an_open_window_and_is_zero_padded() {
        let mut p = PairingMachine::new();
        assert!(p.begin_confirmation("iPhone", 1234, 0).is_err());
        p.open(0, 60);
        p.begin_confirmation("iPhone", 1234, 10).unwrap();
        let pending = p.pending().unwrap();
        assert_eq!(pending.code, "001234");
        assert_eq!(pending.deadline_ms, 10 + PASSKEY_TIMEOUT_MS);
        let snap = p.snapshot(10);
        assert_eq!(snap.bluetooth_passkey.as_deref(), Some("001234"));
        assert_eq!(snap.bluetooth_candidate.as_deref(), Some("iPhone"));
        assert!(snap.bluetooth_discoverable);
    }

    #[test]
    fn second_passkey_is_refused_while_one_waits() {
        let mut p = PairingMachine::new();
        p.open(0, 60);
        p.begin_confirmation("a", 1, 0).unwrap();
        assert!(p.begin_confirmation("b", 2, 0).is_err());
        assert!(p.take_passkey().is_some());
        p.begin_confirmation("b", 2, 0).unwrap();
    }

    #[test]
    fn closing_the_window_drops_the_passkey() {
        let mut p = PairingMachine::new();
        p.open(0, 60);
        p.begin_confirmation("a", 5, 0).unwrap();
        p.close();
        assert!(p.pending().is_none());
        assert!(!p.snapshot(0).bluetooth_discoverable);
    }

    #[test]
    fn reconnect_attempts_land_on_the_schedule_then_on_the_interval() {
        // Attempt `step` is made, then the actor waits `reconnect_delay(step)`.
        let mut at = 0_u64;
        let mut times = Vec::new();
        for step in 0..8 {
            times.push(at);
            at += reconnect_delay(step, 15).as_secs();
        }
        assert_eq!(times, vec![0, 2, 5, 10, 20, 35, 50, 65]);
    }

    #[test]
    fn reconnect_interval_is_at_least_one_second() {
        assert_eq!(reconnect_delay(4, 0), Duration::from_secs(1));
        assert_eq!(reconnect_delay(usize::MAX, 30), Duration::from_secs(30));
        // The schedule itself does not depend on the interval.
        assert_eq!(reconnect_delay(0, 0), Duration::from_secs(2));
    }

    #[test]
    fn devices_are_reported() {
        let mut p = PairingMachine::new();
        p.set_devices(vec![("AA:BB:CC:DD:EE:FF".into(), "iPhone".into())]);
        assert_eq!(p.devices().len(), 1);
        let snap = p.snapshot(0);
        assert_eq!(snap.bluetooth_devices[0].1, "iPhone");
        assert!(snap.http_devices.is_empty());
    }
}
