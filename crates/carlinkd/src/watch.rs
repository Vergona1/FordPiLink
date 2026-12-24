//! Tasks that keep the car screen's state true.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::apps::AssistantPhase;
use carlink_core::ipc::{PairingState, SettingsSnapshot};
use carlink_core::{
    AppId, AppLauncher, Config, CoreEvent, DisplayInfo, EventBus, MotionState, Navigator,
    ServiceResult, ShellEvent, Shutdown, SignInState, SpotifyStatus, Stamp, Telephony, VehicleBus,
    VideoPlayer,
};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, watch};
use tokio::time::MissedTickBehavior;

use crate::hub::{Hub, Snapshot};
use crate::network;
use crate::settings::Settings;

/// The page in front is asked this often, so that the keyboard opens soon
/// after a tap on its text field.
const PAGE_IN_FRONT: Duration = Duration::from_millis(500);

/// A player behind another app only feeds the car's now-playing line.
const PAGE_BEHIND: Duration = Duration::from_secs(3);

/// How often the network status on the Settings screen is looked up.
const NETWORK_EVERY: Duration = Duration::from_secs(15);

/// What the tasks read.
pub struct Sources {
    pub hub: Arc<Hub>,
    pub events: EventBus,
    pub settings: Arc<Settings>,
    /// Asks for a new settings summary.
    pub refresh: Arc<Notify>,
    pub launcher: Arc<dyn AppLauncher>,
    pub navigator: Arc<dyn Navigator>,
    pub video: Arc<dyn VideoPlayer>,
    pub telephony: Arc<dyn Telephony>,
    pub vehicle: VehicleBus,
    pub carplay: carlink_airplay::CarPlayHandle,
}

/// Feeds the hub from the bus. `rx` must have been subscribed before anything
/// published.
pub async fn events(src: Arc<Sources>, mut rx: Receiver<CoreEvent>, mut shutdown: Shutdown) {
    list_apps(&src).await;
    let mut navigating = false;
    loop {
        let event = tokio::select! {
            () = shutdown.wait() => return,
            event = rx.recv() => event,
        };
        let event = match event {
            Ok(event) => event,
            Err(RecvError::Lagged(lost)) => {
                tracing::warn!(lost, "events lost; reading the state again");
                src.hub.lagged();
                resync(&src).await;
                continue;
            }
            Err(RecvError::Closed) => return,
        };
        let opened = matches!(event, CoreEvent::Foreground(_));
        match &event {
            // The session may have cost something.
            CoreEvent::Assistant(state) if state.phase == AssistantPhase::Idle => {
                src.refresh.notify_one();
            }
            CoreEvent::Spotify(_) => src.refresh.notify_one(),
            CoreEvent::Nav(status) if status.navigating != navigating => {
                navigating = status.navigating;
                let carplay = src.carplay.clone();
                tokio::spawn(async move {
                    if let Err(e) = carplay.set_turn_by_turn_active(navigating).await {
                        tracing::debug!(error = %e, "the car was not told about guidance");
                    }
                });
            }
            _ => {}
        }
        src.hub.on_core(event);
        if opened {
            let src = src.clone();
            tokio::spawn(async move { list_apps(&src).await });
        }
    }
}

async fn list_apps(src: &Sources) {
    if let Ok(apps) = src.launcher.list().await {
        src.hub.show(ShellEvent::Apps { apps });
    }
}

/// Reads every state that has a getter.
async fn resync(src: &Sources) {
    if let Ok(app) = src.launcher.foreground().await {
        src.hub.show(ShellEvent::Foreground { app });
    }
    if let Ok(status) = src.navigator.status().await {
        src.hub.show(ShellEvent::Nav(status));
    }
    let call = src.telephony.watch_calls().borrow().clone();
    src.hub.show(ShellEvent::Call(call));
}

/// Hands the car's display to the touch layer.
pub async fn display(
    mut rx: Receiver<CoreEvent>,
    display: watch::Sender<Option<DisplayInfo>>,
    cfg: Arc<Config>,
    mut shutdown: Shutdown,
) {
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            event = rx.recv() => match event {
                Ok(CoreEvent::Display(d)) => {
                    display.send_replace(Some(d));
                    if let Err(e) = cfg.remember_screen(d.width_px, d.height_px) {
                        tracing::info!(error = %e, "the size of the screen was not kept");
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    }
}

/// Vehicle state at most once per second, motion changes and gates at once.
pub async fn vehicle(src: Arc<Sources>, mut shutdown: Shutdown) {
    let mut rx = src.vehicle.subscribe();
    // Data gets old without any event, so the motion is looked at every second.
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last: Option<MotionState> = None;
    loop {
        let due = tokio::select! {
            () = shutdown.wait() => return,
            _ = tick.tick() => true,
            changed = rx.changed() => {
                if changed.is_err() {
                    return;
                }
                false
            }
        };
        let cfg = src.settings.current();
        let motion = cfg.motion(&rx.borrow_and_update(), Stamp::now());
        if !due && last == Some(motion) {
            continue;
        }
        last = Some(motion);
        let video_allowed = cfg.safety.video_allowed(motion);
        src.hub.show(ShellEvent::Gates {
            keyboard_allowed: cfg.safety.keyboard_allowed(motion),
            video_allowed,
        });
        let state = Box::new(rx.borrow().clone());
        src.hub.show(ShellEvent::Vehicle { state, motion });
        if !video_allowed && src.hub.read(|s| s.video.playing) {
            // The shell covers the picture; the sound must stop with it.
            let video = src.video.clone();
            tokio::spawn(async move { video.pause().await });
        }
    }
}

/// Asks the player for its status while it is open.
pub async fn video(src: Arc<Sources>, mut shutdown: Shutdown) {
    loop {
        let (front, open) = src
            .hub
            .read(|s| (s.front() == AppId::YouTube, s.video.open));
        let pause = if front { PAGE_IN_FRONT } else { PAGE_BEHIND };
        tokio::select! {
            () = shutdown.wait() => return,
            () = tokio::time::sleep(pause) => {}
        }
        if !front && !open {
            continue;
        }
        let status = tokio::time::timeout(Duration::from_secs(5), src.video.status()).await;
        if let Ok(Ok(status)) = status
            && src.hub.read(|s| s.video != status)
        {
            src.events.publish(CoreEvent::Video(status));
        }
    }
}

/// Follows the text field of the sign-in page while that page is in front.
pub async fn sign_in(src: Arc<Sources>, mut shutdown: Shutdown) {
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            () = tokio::time::sleep(PAGE_IN_FRONT) => {}
        }
        let look = src.hub.sign_in_look();
        let field = if src.hub.read(|s| s.front() == AppId::Browser) {
            let asked =
                tokio::time::timeout(Duration::from_secs(5), src.launcher.sign_in_field()).await;
            // A page that does not answer (it is loading) has no field.
            asked.ok().and_then(Result::ok).flatten()
        } else {
            None
        };
        src.hub.sign_in_field(look, field);
    }
}

/// Joins the two halves of the pairing screen.
pub async fn pairing(
    hub: Arc<Hub>,
    mut http: watch::Receiver<PairingState>,
    mut bluetooth: watch::Receiver<PairingState>,
    mut shutdown: Shutdown,
) {
    let (mut http_open, mut bluetooth_open) = (true, true);
    loop {
        let joined = join_pairing(&http.borrow_and_update(), &bluetooth.borrow_and_update());
        hub.show(ShellEvent::Pairing(joined));
        tokio::select! {
            () = shutdown.wait() => return,
            changed = http.changed(), if http_open => http_open = changed.is_ok(),
            changed = bluetooth.changed(), if bluetooth_open => bluetooth_open = changed.is_ok(),
            else => return,
        }
    }
}

fn join_pairing(http: &PairingState, bluetooth: &PairingState) -> PairingState {
    PairingState {
        http_code: http.http_code.clone(),
        http_code_expires_s: http.http_code_expires_s,
        http_url: http.http_url.clone(),
        setup_link: http.setup_link.clone(),
        http_devices: http.http_devices.clone(),
        ..bluetooth.clone()
    }
}

/// Keeps the settings summary current.
pub async fn settings(src: Arc<Sources>, mut shutdown: Shutdown) {
    let mut net = network::Status::default();
    let mut tick = tokio::time::interval(NETWORK_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        // Everything but the network is there at once: the first screen must
        // not wait for it.
        src.hub
            .show(ShellEvent::Settings(summary(&src, &net).await));
        tokio::select! {
            () = shutdown.wait() => return,
            () = src.refresh.notified() => {}
            _ = tick.tick() => net = network::status().await,
        }
    }
}

async fn summary(src: &Sources, net: &network::Status) -> SettingsSnapshot {
    let cfg = src.settings.current();
    let files = cfg.clone();
    let (openai_key, assistant_spend) = tokio::task::spawn_blocking(move || {
        (
            carlink_assistant::key_status(&files),
            carlink_assistant::spend(&files),
        )
    })
    .await
    .unwrap_or_default();
    SettingsSnapshot {
        default_nav_app: cfg.nav.default_app,
        allow_video_in_motion: cfg.safety.allow_video_in_motion,
        allow_keyboard_in_motion: cfg.safety.allow_keyboard_in_motion,
        bluetooth: cfg.phone.enabled && cfg.phone.bluetooth,
        phone_auto_connect: cfg.phone.auto_connect,
        phone_audio: cfg.phone.play_audio,
        imperial_units: cfg.general.units == carlink_core::config::Units::Imperial,
        assistant_enabled: cfg.assistant.enabled,
        openai_key,
        assistant_spend,
        spotify_account: Some(src.hub.read(|s| spotify_text(&s.spotify)).to_owned()),
        wifi_ssid: net.ssid.clone(),
        online: net.online,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        look: cfg.shell.look(),
    }
}

const fn spotify_text(status: &SpotifyStatus) -> &'static str {
    match status.web_api {
        SignInState::Unavailable => "Not set up",
        SignInState::SignedOut => "Signed out",
        SignInState::InProgress => "Signing in",
        SignInState::SignedIn => "Signed in",
    }
}

/// `Denied` while the keyboard or the video gate is closed.
pub fn gate(hub: &Hub, pick: fn((bool, bool)) -> bool, what: &str) -> ServiceResult<()> {
    if pick(hub.read(Snapshot::gates)) {
        Ok(())
    } else {
        Err(carlink_core::ServiceError::denied(format!(
            "{what} is off while driving"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_takes_each_half_from_its_owner() {
        let http = PairingState {
            http_code: Some("123456".into()),
            setup_link: Some("http://192.0.2.1/#x".into()),
            bluetooth_discoverable: true,
            ..PairingState::default()
        };
        let bluetooth = PairingState {
            http_code: Some("wrong".into()),
            bluetooth_passkey: Some("42".into()),
            ..PairingState::default()
        };
        let joined = join_pairing(&http, &bluetooth);
        assert_eq!(joined.http_code.as_deref(), Some("123456"));
        assert!(joined.setup_link.is_some());
        assert_eq!(joined.bluetooth_passkey.as_deref(), Some("42"));
        assert!(!joined.bluetooth_discoverable);
    }
}
