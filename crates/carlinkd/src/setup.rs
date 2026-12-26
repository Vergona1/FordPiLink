//! What the setup page on a phone sees of the daemon.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carlink_apps::DestinationRouter;
use carlink_apps::setup::{CarStatus, PhoneAsks, ScreenKey, SetupHost};
use carlink_apps::waydroid::{AndroidKey, STORE_PACKAGE};
use carlink_core::input::{InputEvent, TouchEvent, TouchPhase};
use carlink_core::ipc::PairingState;
use carlink_core::services::{AppLauncher, VideoPlayer};
use carlink_core::{
    AppId, CoreEvent, DisplayInfo, EventBus, LinkPhase, LinkStatus, NavApp, ServiceError,
    ServiceResult, Shutdown, ToastLevel,
};
use carlink_phone::BluetoothPairing;
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;

use crate::hub::{Hub, Snapshot};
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
    /// The picture of the car screen and the way into it.
    pub screen: Screen,
}

/// Longest time for one picture of the screen.
const PICTURE_TIME: Duration = Duration::from_secs(5);
/// Steps of a finger that moves, and the time between them.
const FINGER_STEPS: u16 = 12;
const FINGER_STEP: Duration = Duration::from_millis(16);
/// How long a tap stays down.
const TAP: Duration = Duration::from_millis(70);

/// What the setup page needs to show the car screen and to use it.
pub struct Screen {
    pub media: carlink_core::config::MediaConfig,
    /// To the touch layer, as the fingers in the car.
    pub input: tokio::sync::mpsc::Sender<InputEvent>,
    pub display: tokio::sync::watch::Receiver<Option<DisplayInfo>>,
    pub launcher: Arc<dyn AppLauncher>,
    pub video: Arc<dyn VideoPlayer>,
    pub router: DestinationRouter,
    /// One picture and one finger at a time.
    pub drawing: tokio::sync::Mutex<()>,
    pub finger: tokio::sync::Mutex<()>,
}

impl Screen {
    async fn picture(&self) -> ServiceResult<Vec<u8>> {
        let _turn = self.drawing.lock().await;
        let mut grim = tokio::process::Command::new("grim");
        // PNG: the grim of Debian writes no JPEG.
        grim.args(["-t", "png", "-l", "3", "-s", "0.7", "-"])
            .env("WAYLAND_DISPLAY", &self.media.wayland_display)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        if let Some(dir) = &self.media.xdg_runtime_dir {
            grim.env("XDG_RUNTIME_DIR", dir);
        }
        let failed = || ServiceError::unavailable("The car screen could not be read");
        let out = tokio::time::timeout(PICTURE_TIME, grim.output())
            .await
            .map_err(|_| failed())?
            .map_err(|_| failed())?;
        if out.status.success() && !out.stdout.is_empty() {
            Ok(out.stdout)
        } else {
            Err(failed())
        }
    }

    async fn touch(&self, from: (f32, f32), to: (f32, f32)) -> ServiceResult<()> {
        let _turn = self.finger.lock().await;
        let display = *self.display.borrow();
        let size = display.ok_or_else(|| ServiceError::unavailable("There is no screen yet"))?;
        let send = |share: (f32, f32), phase| {
            let at = |share: f32, whole: u32| {
                (share * whole as f32).min(whole.saturating_sub(1) as f32) as u16
            };
            let (x, y) = (at(share.0, size.width_px), at(share.1, size.height_px));
            let event = TouchEvent::single(0, x, y, phase, carlink_core::time::mono_ms());
            self.input
                .try_send(InputEvent::Touch(event))
                .map_err(|_| ServiceError::unavailable("The car screen does not react"))
        };
        send(from, TouchPhase::Down)?;
        if from == to {
            tokio::time::sleep(TAP).await;
        }
        for step in 1..=FINGER_STEPS {
            if from == to {
                break;
            }
            tokio::time::sleep(FINGER_STEP).await;
            let by = f32::from(step) / f32::from(FINGER_STEPS);
            let part = |a: f32, b: f32| a + (b - a) * by;
            send((part(from.0, to.0), part(from.1, to.1)), TouchPhase::Move)?;
        }
        send(to, TouchPhase::Up)
    }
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
pub fn health(sys: &Path) -> (Option<f32>, bool) {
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
                online: settings.online != Some(false),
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

    async fn screen(&self) -> ServiceResult<Vec<u8>> {
        self.screen.picture().await
    }

    async fn touch(&self, from: (f32, f32), to: (f32, f32)) -> ServiceResult<()> {
        self.screen.touch(from, to).await
    }

    async fn type_text(&self, text: &str) -> ServiceResult<()> {
        match self.hub.read(Snapshot::front) {
            AppId::YouTube => self.screen.video.type_text(text).await,
            AppId::Waze | AppId::GoogleMaps | AppId::Android(_) => {
                self.screen.router.type_text(text).await
            }
            AppId::Browser | AppId::StarlinkAccount => {
                self.screen.launcher.type_into_sign_in(text).await?;
                self.hub.sign_in_field_left();
                Ok(())
            }
            _ => Err(ServiceError::invalid(
                "Open an app with a text field first, and tap the field",
            )),
        }
    }

    async fn press(&self, key: ScreenKey) -> ServiceResult<()> {
        let typed = match key {
            ScreenKey::Home => return self.screen.launcher.go_home().await,
            ScreenKey::Store => {
                let store = AppId::Android(STORE_PACKAGE.into());
                return self.screen.launcher.launch(store).await;
            }
            ScreenKey::Enter => AndroidKey::Enter,
            ScreenKey::Backspace => AndroidKey::Backspace,
        };
        match self.hub.read(Snapshot::front) {
            AppId::Waze | AppId::GoogleMaps | AppId::Android(_) => {
                self.screen.router.type_key(typed).await
            }
            _ => Err(ServiceError::invalid("This works in Android apps only")),
        }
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
