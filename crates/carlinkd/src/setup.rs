//! What the setup page on a phone sees of the daemon.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use carlink_apps::setup::{CarStatus, PhoneAsks, SetupHost};
use carlink_core::ipc::PairingState;
use carlink_core::{
    CoreEvent, EventBus, LinkPhase, LinkStatus, NavApp, ServiceError, ServiceResult, Shutdown,
    ToastLevel,
};
use carlink_phone::BluetoothPairing;
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;

use crate::hub::Hub;
use crate::settings::Settings;

/// How many warnings the page shows.
const HINTS: usize = 5;

/// The last warnings that were shown on the car screen, newest first.
#[derive(Default)]
pub struct Hints(Mutex<VecDeque<String>>);

impl Hints {
    fn add(&self, text: &str) {
        let mut hints = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // The same trouble again moves to the front.
        hints.retain(|h| h != text);
        hints.push_front(text.to_owned());
        hints.truncate(HINTS);
    }

    fn list(&self) -> Vec<String> {
        let hints = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        hints.iter().cloned().collect()
    }

    /// Collects the warnings until the daemon stops.
    pub async fn follow(self: Arc<Self>, events: EventBus, mut stop: Shutdown) {
        let mut rx = events.subscribe();
        loop {
            tokio::select! {
                () = stop.wait() => return,
                event = rx.recv() => match event {
                    Ok(CoreEvent::Toast {
                        level: ToastLevel::Warning | ToastLevel::Error,
                        text,
                    }) => self.add(&text),
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
        }
    }
}

/// The daemon as the setup page uses it.
pub struct Host {
    pub hub: Arc<Hub>,
    pub settings: Arc<Settings>,
    pub bluetooth: BluetoothPairing,
    /// Reads the settings summary again.
    pub refresh: Arc<Notify>,
    pub hints: Arc<Hints>,
}

fn link_text(link: &LinkStatus) -> String {
    let phase = match link.phase {
        LinkPhase::Streaming => "Connected",
        LinkPhase::Idle | LinkPhase::GadgetPresented => "Waiting for the car",
        LinkPhase::Backoff => "Not connected, trying again soon",
        _ => "Connecting",
    };
    match &link.detail {
        Some(detail) if link.phase != LinkPhase::Streaming => format!("{phase} ({detail})"),
        _ => phase.to_owned(),
    }
}

/// The phone that waits for an answer.
fn phone_asks(pairing: &PairingState) -> Option<PhoneAsks> {
    let code = pairing.bluetooth_passkey.clone()?;
    let name = pairing.bluetooth_candidate.clone();
    Some(PhoneAsks {
        name: name.unwrap_or_else(|| "A phone".into()),
        code,
    })
}

/// Temperature in degrees and the firmware's under-voltage alarm.
fn health(sys: &Path) -> (Option<f32>, bool) {
    let temperature = std::fs::read_to_string(sys.join("thermal/thermal_zone0/temp"))
        .ok()
        .and_then(|text| text.trim().parse::<f32>().ok())
        .map(|thousandths| thousandths / 1000.0);
    let is = |path: &Path, value: &str| {
        std::fs::read_to_string(path).is_ok_and(|text| text.trim() == value)
    };
    let low = std::fs::read_dir(sys.join("hwmon")).is_ok_and(|sensors| {
        sensors.flatten().any(|dir| {
            is(&dir.path().join("name"), "rpi_volt") && is(&dir.path().join("in0_lcrit_alarm"), "1")
        })
    });
    (temperature, low)
}

#[async_trait]
impl SetupHost for Host {
    async fn status(&self) -> CarStatus {
        let (temperature_c, low_voltage) =
            tokio::task::spawn_blocking(|| health(Path::new("/sys/class")))
                .await
                .unwrap_or_default();
        self.hub.read(|now| {
            let settings = now.settings.clone().unwrap_or_default();
            CarStatus {
                link: link_text(&now.link),
                phone: now
                    .call
                    .phone_connected
                    .then(|| now.call.phone_name.clone().unwrap_or("connected".into())),
                wifi: settings.wifi_ssid,
                online: settings.online,
                version: settings.version,
                temperature_c,
                low_voltage,
                pairing_phone: now.pairing.bluetooth_discoverable,
                phone_asks: phone_asks(&now.pairing),
                hints: self.hints.list(),
            }
        })
    }

    async fn pair_phone(&self) -> ServiceResult<()> {
        self.bluetooth.start_pairing().await
    }

    async fn answer_phone(&self, code: &str, accept: bool) -> ServiceResult<()> {
        let waits = self
            .hub
            .read(|now| phone_asks(&now.pairing).is_some_and(|phone| phone.code == code));
        if !waits {
            return Err(ServiceError::not_found(
                "That phone no longer waits. Tap the car on the phone again.",
            ));
        }
        self.bluetooth.confirm_passkey(accept).await
    }

    fn keys_changed(&self) {
        self.refresh.notify_one();
    }

    fn default_nav_app(&self) -> NavApp {
        self.settings.current().nav.default_app
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn hints_are_few_new_and_different() {
        let hints = Hints::default();
        for text in ["a", "b", "c", "d", "e", "f", "c"] {
            hints.add(text);
        }
        assert_eq!(hints.list(), ["c", "f", "e", "d", "b"]);
    }

    #[tokio::test]
    async fn only_warnings_become_hints() {
        let events = EventBus::default();
        let hints = Arc::new(Hints::default());
        let (stop, shutdown) = carlink_core::ShutdownHandle::new();
        let task = tokio::spawn(hints.clone().follow(events.clone(), shutdown));
        tokio::task::yield_now().await;
        events.toast(ToastLevel::Info, "hello");
        events.toast(ToastLevel::Error, "trouble");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while hints.list().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(hints.list(), ["trouble"]);
        stop.trigger();
        task.await.unwrap();
    }

    #[test]
    fn the_link_is_told_in_words() {
        let mut link = LinkStatus {
            phase: LinkPhase::Backoff,
            detail: Some("no car".into()),
            attempt: 1,
        };
        assert_eq!(
            link_text(&link),
            "Not connected, trying again soon (no car)"
        );
        link.phase = LinkPhase::Streaming;
        assert_eq!(link_text(&link), "Connected");
    }

    #[test]
    fn a_waiting_phone_is_shown_with_its_code() {
        let mut pairing = PairingState::default();
        assert_eq!(phone_asks(&pairing), None);
        pairing.bluetooth_passkey = Some("001234".into());
        assert_eq!(phone_asks(&pairing).unwrap().name, "A phone");
        pairing.bluetooth_candidate = Some("iPhone".into());
        let phone = phone_asks(&pairing).unwrap();
        assert_eq!((&*phone.name, &*phone.code), ("iPhone", "001234"));
    }

    #[test]
    fn health_comes_from_the_kernel_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(health(dir.path()), (None, false));
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("thermal/thermal_zone0/temp", "61200\n");
        write("hwmon/hwmon1/name", "rpi_volt\n");
        write("hwmon/hwmon1/in0_lcrit_alarm", "0\n");
        assert_eq!(health(dir.path()), (Some(61.2), false));
        write("hwmon/hwmon1/in0_lcrit_alarm", "1\n");
        assert!(health(dir.path()).1);
    }
}
