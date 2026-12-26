//! What the car screen shows: the latest of every state, and its changes.
//!
//! The hub turns [`CoreEvent`]s into [`ShellEvent`]s, keeps the newest of each
//! and hands a connecting shell all of them, so a restarted shell needs no
//! history. An unchanged state is not sent again.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use carlink_core::ipc::{PairingState, SettingsSnapshot};
use carlink_core::nav::Guidance;
use carlink_core::wifi::WifiState;
use carlink_core::{
    AndroidStatus, AppId, AppInfo, AssistantUiState, CallState, CoreEvent, Destination,
    DisplayInfo, EventBus, LinkStatus, MotionState, NavStatus, NowPlaying, PhoneLists, ShellEvent,
    SpotifyStatus, StarlinkStatus, TextField, VehicleState, VideoStatus,
};
use tokio::sync::broadcast;

/// Events a slow shell may fall behind before it gets the whole state again.
const DEPTH: usize = 256;

/// How long the card about the route of the last drive stays, seconds.
pub const CONTINUE_S: u32 = 60;

/// A destination that waits for a tap.
#[derive(Debug, Clone)]
pub struct Waiting {
    destination: Destination,
    since: Instant,
    /// The route of the last drive, not a new one.
    again: bool,
}

/// The latest of every state.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub link: LinkStatus,
    pub display: Option<DisplayInfo>,
    pub night: Option<bool>,
    pub vehicle: Option<(Box<VehicleState>, MotionState)>,
    /// Keyboard, video.
    pub gates: Option<(bool, bool)>,
    pub foreground: Option<AppId>,
    pub nav: NavStatus,
    /// The next turn.
    pub turns: Option<Guidance>,
    /// What the screen and the car show: the phone while it plays, else `local`.
    pub now: Option<NowPlaying>,
    /// The music player here.
    pub local: Option<NowPlaying>,
    /// The phone, while it is the player.
    pub phone: Option<NowPlaying>,
    pub video: VideoStatus,
    pub sign_in_field: Option<TextField>,
    pub starlink: StarlinkStatus,
    pub call: CallState,
    pub phone_lists: PhoneLists,
    pub assistant: AssistantUiState,
    pub spotify: SpotifyStatus,
    pub pairing: PairingState,
    pub wifi: WifiState,
    pub settings: Option<SettingsSnapshot>,
    pub apps: Vec<AppInfo>,
    /// The app to open again after Android has started anew.
    pub open_again: Option<AppId>,
    pub android: AndroidStatus,
    pub arrival: Option<Waiting>,
    /// What the driver answered to the card about the route of the last drive.
    pub continued: Option<bool>,
}

impl Snapshot {
    /// The app in front.
    pub fn front(&self) -> AppId {
        self.foreground.clone().unwrap_or(AppId::Home)
    }

    /// The card about the route of the last drive is shown.
    pub fn asks_to_continue(&self) -> bool {
        self.arrival.as_ref().is_some_and(|w| w.again)
    }

    /// The keyboard and the video gate; open while nothing is known.
    pub fn gates(&self) -> (bool, bool) {
        self.gates.unwrap_or((true, true))
    }

    fn replay(&self, banner: Duration) -> Vec<ShellEvent> {
        let mut out = vec![ShellEvent::Link(self.link.clone())];
        if let Some(display) = self.display {
            out.push(ShellEvent::Display { display });
        }
        if let Some(night) = self.night {
            out.push(ShellEvent::NightMode { night });
        }
        if let Some((keyboard_allowed, video_allowed)) = self.gates {
            out.push(ShellEvent::Gates {
                keyboard_allowed,
                video_allowed,
            });
        }
        if let Some((state, motion)) = &self.vehicle {
            out.push(ShellEvent::Vehicle {
                state: state.clone(),
                motion: *motion,
            });
        }
        out.push(ShellEvent::Foreground { app: self.front() });
        if !self.apps.is_empty() {
            out.push(ShellEvent::Apps {
                apps: self.apps.clone(),
            });
        }
        out.push(ShellEvent::Nav(self.nav.clone()));
        // Also when there is none: the shell may still show an old one.
        out.push(ShellEvent::Turns {
            guidance: self.turns.clone(),
        });
        out.push(ShellEvent::NowPlaying {
            now: self.now.clone(),
        });
        out.push(ShellEvent::Video(self.video.clone()));
        // Also when there is none: the shell may still show an old one.
        out.push(ShellEvent::SignInField {
            field: self.sign_in_field.clone(),
        });
        out.push(ShellEvent::Starlink(self.starlink.clone()));
        out.push(ShellEvent::Call(self.call.clone()));
        out.push(ShellEvent::PhoneLists(self.phone_lists.clone()));
        out.push(ShellEvent::Assistant(self.assistant.clone()));
        out.push(ShellEvent::Spotify(self.spotify.clone()));
        out.push(ShellEvent::Pairing(self.pairing.clone()));
        out.push(ShellEvent::Wifi(self.wifi.clone()));
        if let Some(settings) = &self.settings {
            out.push(ShellEvent::Settings(settings.clone()));
        }
        out.push(ShellEvent::Android(self.android.clone()));
        if let Some(app) = self.open_again.clone() {
            out.push(ShellEvent::OpenAgain { app });
        }
        if let Some(waiting) = &self.arrival {
            let whole = if waiting.again {
                Duration::from_secs(u64::from(CONTINUE_S))
            } else {
                banner
            };
            let left = whole.saturating_sub(waiting.since.elapsed());
            if left >= Duration::from_secs(1) {
                let destination = waiting.destination.clone();
                let timeout_s = left.as_secs() as u32;
                out.push(if waiting.again {
                    ShellEvent::ContinueRoute {
                        destination,
                        timeout_s,
                    }
                } else {
                    ShellEvent::Arrival {
                        destination,
                        timeout_s,
                    }
                });
            }
        }
        out
    }
}

struct Inner {
    now: Snapshot,
    /// Screens the shell opened itself: their events are not echoed, because
    /// an echo that arrives late would pull the shell back to an older screen.
    own_screens: VecDeque<AppId>,
    /// Counts how often the sign-in field was left from here: a look at the
    /// page that began before that may still report the field.
    fields_left: u64,
}

/// See the module documentation.
pub struct Hub {
    inner: Mutex<Inner>,
    out: broadcast::Sender<Arc<ShellEvent>>,
    banner_s: u32,
}

/// Replaces `slot`; `true` when that changed it.
fn put<T: PartialEq>(slot: &mut T, value: T) -> bool {
    if *slot == value {
        return false;
    }
    *slot = value;
    true
}

impl Hub {
    /// An empty state; arrival banners stay for `banner_s`.
    pub fn new(banner_s: u32) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                now: Snapshot::default(),
                own_screens: VecDeque::new(),
                fields_left: 0,
            }),
            out: broadcast::channel(DEPTH).0,
            banner_s,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the state.
    pub fn read<R>(&self, f: impl FnOnce(&Snapshot) -> R) -> R {
        f(&self.lock().now)
    }

    /// The whole state and every change after it, with nothing in between.
    pub fn attach(&self) -> (Vec<ShellEvent>, broadcast::Receiver<Arc<ShellEvent>>) {
        let inner = self.lock();
        let banner = Duration::from_secs(u64::from(self.banner_s));
        (inner.now.replay(banner), self.out.subscribe())
    }

    /// Whether a shell is connected.
    pub fn has_screen(&self) -> bool {
        self.out.receiver_count() > 0
    }

    /// The shell switched to one of its own screens.
    pub fn own_screen(&self, app: AppId, events: &EventBus) {
        // Under the lock, so the bus carries the events in the order noted here.
        let mut inner = self.lock();
        inner.own_screens.push_back(app.clone());
        events.publish(CoreEvent::Foreground(app));
    }

    /// The banner was answered.
    pub fn arrival_done(&self, accept: bool) {
        let now = &mut self.lock().now;
        if now.asks_to_continue() {
            now.continued = Some(accept);
        }
        now.arrival = None;
    }

    /// Events were lost: what was still expected may never come.
    pub fn lagged(&self) {
        self.lock().own_screens.clear();
    }

    /// Before a look at the sign-in page; for [`Hub::sign_in_field`].
    pub fn sign_in_look(&self) -> u64 {
        self.lock().fields_left
    }

    /// Takes over what a look at the sign-in page found, unless the field was
    /// left since `look`.
    pub fn sign_in_field(&self, look: u64, field: Option<TextField>) {
        let mut inner = self.lock();
        if inner.fields_left == look {
            self.show_locked(&mut inner, ShellEvent::SignInField { field });
        }
    }

    /// The focus was taken off the sign-in field: the next tap on it is new.
    pub fn sign_in_field_left(&self) {
        let mut inner = self.lock();
        inner.fields_left += 1;
        self.show_locked(&mut inner, ShellEvent::SignInField { field: None });
    }

    /// Takes over a state and sends it to the shell when it changed.
    pub fn show(&self, event: ShellEvent) {
        self.show_locked(&mut self.lock(), event);
    }

    /// The same, and sends it also when nothing changed. For the answer to a command
    /// whose effect the shell shows before it is there.
    pub fn tell(&self, event: ShellEvent) {
        let mut inner = self.lock();
        if !self.show_locked(&mut inner, event.clone()) {
            let _ = self.out.send(Arc::new(event));
        }
    }

    /// Whether it was sent.
    fn show_locked(&self, inner: &mut Inner, event: ShellEvent) -> bool {
        let now = &mut inner.now;
        let changed = match &event {
            ShellEvent::Link(v) => put(&mut now.link, v.clone()),
            ShellEvent::Display { display } => put(&mut now.display, Some(*display)),
            ShellEvent::NightMode { night } => put(&mut now.night, Some(*night)),
            ShellEvent::Vehicle { state, motion } => {
                put(&mut now.vehicle, Some((state.clone(), *motion)))
            }
            ShellEvent::Gates {
                keyboard_allowed,
                video_allowed,
            } => put(&mut now.gates, Some((*keyboard_allowed, *video_allowed))),
            ShellEvent::Apps { apps } => put(&mut now.apps, apps.clone()),
            ShellEvent::Foreground { app } => put(&mut now.foreground, Some(app.clone())),
            ShellEvent::Nav(v) => {
                // Another route is on its way: the old one is not asked about.
                if v.navigating && now.asks_to_continue() {
                    now.arrival = None;
                }
                put(&mut now.nav, v.clone())
            }
            ShellEvent::Turns { guidance } => put(&mut now.turns, guidance.clone()),
            ShellEvent::OpenAgain { app } => put(&mut now.open_again, Some(app.clone())),
            ShellEvent::Android(v) => put(&mut now.android, v.clone()),
            ShellEvent::NowPlaying { now: v } => put(&mut now.now, v.clone()),
            ShellEvent::Video(v) => put(&mut now.video, v.clone()),
            ShellEvent::SignInField { field } => put(&mut now.sign_in_field, field.clone()),
            ShellEvent::Starlink(v) => put(&mut now.starlink, v.clone()),
            ShellEvent::Call(v) => put(&mut now.call, v.clone()),
            ShellEvent::PhoneLists(v) => put(&mut now.phone_lists, v.clone()),
            ShellEvent::Assistant(v) => put(&mut now.assistant, v.clone()),
            ShellEvent::Spotify(v) => put(&mut now.spotify, v.clone()),
            ShellEvent::Pairing(v) => put(&mut now.pairing, v.clone()),
            ShellEvent::Wifi(v) => put(&mut now.wifi, v.clone()),
            ShellEvent::Settings(v) => put(&mut now.settings, Some(v.clone())),
            ShellEvent::Arrival { destination, .. }
            | ShellEvent::ContinueRoute { destination, .. } => {
                now.arrival = Some(Waiting {
                    destination: destination.clone(),
                    since: Instant::now(),
                    again: matches!(event, ShellEvent::ContinueRoute { .. }),
                });
                true
            }
            _ => true,
        };
        if changed {
            // No shell connected is not an error.
            let _ = self.out.send(Arc::new(event));
        }
        changed
    }

    /// The phone is the player with this track, or no more.
    pub fn phone(&self, track: Option<NowPlaying>) {
        let mut inner = self.lock();
        if put(&mut inner.now.phone, track) {
            self.show_player(&mut inner);
        }
    }

    fn show_player(&self, inner: &mut Inner) {
        let state = &inner.now;
        let now = state.phone.clone().or_else(|| state.local.clone());
        self.show_locked(inner, ShellEvent::NowPlaying { now });
    }

    /// Takes over an event of the daemon.
    pub fn on_core(&self, event: CoreEvent) {
        let event = match event {
            CoreEvent::Link(v) => ShellEvent::Link(v),
            CoreEvent::Display(display) => ShellEvent::Display { display },
            CoreEvent::NightMode(night) => ShellEvent::NightMode { night },
            CoreEvent::Call(v) => ShellEvent::Call(v),
            CoreEvent::PhoneLists(v) => ShellEvent::PhoneLists(PhoneLists::clone(&v)),
            CoreEvent::Nav(v) => ShellEvent::Nav(v),
            CoreEvent::DestinationArrived(d) => ShellEvent::Arrival {
                destination: Destination::clone(&d),
                timeout_s: self.banner_s,
            },
            CoreEvent::ContinueRoute(d) => ShellEvent::ContinueRoute {
                destination: Destination::clone(&d),
                timeout_s: CONTINUE_S,
            },
            CoreEvent::NowPlaying(v) => {
                let mut inner = self.lock();
                inner.now.local = v.map(|n| NowPlaying::clone(&n));
                self.show_player(&mut inner);
                return;
            }
            CoreEvent::Video(v) => ShellEvent::Video(v),
            CoreEvent::Spotify(v) => ShellEvent::Spotify(v),
            CoreEvent::Foreground(app) => {
                let mut inner = self.lock();
                // It is there, or the driver wants something else.
                inner.now.open_again = None;
                if inner.own_screens.front() == Some(&app) {
                    inner.own_screens.pop_front();
                    inner.now.foreground = Some(app);
                } else {
                    self.show_locked(&mut inner, ShellEvent::Foreground { app });
                }
                return;
            }
            CoreEvent::OpenAgain(app) => ShellEvent::OpenAgain { app },
            CoreEvent::Android(v) => ShellEvent::Android(v),
            CoreEvent::Assistant(v) => ShellEvent::Assistant(AssistantUiState::clone(&v)),
            CoreEvent::Dictation(v) => ShellEvent::Dictation((*v).clone()),
            CoreEvent::Toast { level, text } => ShellEvent::Toast { level, text },
            CoreEvent::ScreenOwned(_)
            | CoreEvent::Button(_)
            | CoreEvent::Knob(_)
            | CoreEvent::Voice(_)
            | CoreEvent::MediaInterrupted(_)
            | CoreEvent::CarSound(_)
            | CoreEvent::InternetBack => return,
        };
        self.show(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::{DestinationSource, ToastLevel};

    fn drain(rx: &mut broadcast::Receiver<Arc<ShellEvent>>) -> Vec<ShellEvent> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| ShellEvent::clone(&e))
            .collect()
    }

    #[test]
    fn a_new_shell_gets_the_whole_state() {
        let hub = Hub::new(20);
        hub.on_core(CoreEvent::Foreground(AppId::Waze));
        hub.on_core(CoreEvent::NightMode(true));
        hub.on_core(CoreEvent::DestinationArrived(Arc::new(
            Destination::from_query("Home", DestinationSource::Shortcut),
        )));
        let (replay, _rx) = hub.attach();
        assert!(replay.contains(&ShellEvent::Foreground { app: AppId::Waze }));
        assert!(replay.contains(&ShellEvent::NightMode { night: true }));
        assert!(
            replay
                .iter()
                .any(|e| matches!(e, ShellEvent::Arrival { timeout_s, .. } if *timeout_s >= 18))
        );
        assert!(replay.iter().any(|e| matches!(e, ShellEvent::Spotify(_))));
        assert!(!replay.iter().any(|e| matches!(e, ShellEvent::Dictation(_))));

        hub.arrival_done(true);
        assert_eq!(hub.read(|s| s.continued), None, "another card");
        let (replay, _rx) = hub.attach();
        assert!(
            !replay
                .iter()
                .any(|e| matches!(e, ShellEvent::Arrival { .. }))
        );
    }

    #[test]
    fn how_far_android_is_comes_once_and_again_for_a_new_shell() {
        let hub = Hub::new(20);
        let (_, mut rx) = hub.attach();
        let status = AndroidStatus {
            phase: carlink_core::AndroidPhase::Starting,
            opening: Some(AppId::Waze),
            drawing: None,
            fitting: None,
        };
        for _ in 0..2 {
            hub.on_core(CoreEvent::Android(status.clone()));
        }
        assert_eq!(drain(&mut rx), [ShellEvent::Android(status.clone())]);
        assert!(hub.attach().0.contains(&ShellEvent::Android(status)));
    }

    #[test]
    fn the_card_about_the_last_route_is_repeated_until_a_route_runs() {
        let hub = Hub::new(20);
        let dest = Destination::from_query("Camp", DestinationSource::Shortcut);
        hub.on_core(CoreEvent::ContinueRoute(Arc::new(dest)));
        let (replay, _rx) = hub.attach();
        assert!(
            replay.iter().any(
                |e| matches!(e, ShellEvent::ContinueRoute { timeout_s, .. } if *timeout_s >= 58)
            )
        );
        hub.on_core(CoreEvent::Nav(NavStatus {
            navigating: true,
            ..NavStatus::default()
        }));
        assert!(hub.read(|s| s.arrival.is_none()));
    }

    #[test]
    fn an_app_to_open_again_is_repeated_until_something_is_in_front() {
        let hub = Hub::new(20);
        let again = ShellEvent::OpenAgain { app: AppId::Waze };
        for front in [AppId::Waze, AppId::Home] {
            hub.on_core(CoreEvent::Foreground(AppId::Home));
            hub.on_core(CoreEvent::OpenAgain(AppId::Waze));
            assert!(hub.attach().0.contains(&again));
            hub.on_core(CoreEvent::Foreground(front));
            assert!(!hub.attach().0.contains(&again));
        }
    }

    #[test]
    fn a_new_connection_is_told_that_no_field_has_the_focus() {
        let (replay, _rx) = Hub::new(20).attach();
        assert!(replay.contains(&ShellEvent::SignInField { field: None }));
    }

    #[test]
    fn a_look_from_before_the_field_was_left_is_dropped() {
        let hub = Hub::new(20);
        let field = || Some(TextField::default());
        hub.sign_in_field(hub.sign_in_look(), field());
        let old = hub.sign_in_look();
        hub.sign_in_field_left();
        hub.sign_in_field(old, field());
        assert_eq!(hub.read(|s| s.sign_in_field.clone()), None);
        hub.sign_in_field(hub.sign_in_look(), field());
        assert_eq!(hub.read(|s| s.sign_in_field.clone()), field());
    }

    #[test]
    fn only_changes_are_sent_but_every_toast_is() {
        let hub = Hub::new(20);
        let (_, mut rx) = hub.attach();
        hub.on_core(CoreEvent::Foreground(AppId::Waze));
        hub.on_core(CoreEvent::Foreground(AppId::Waze));
        for _ in 0..2 {
            hub.on_core(CoreEvent::Toast {
                level: ToastLevel::Info,
                text: "hello".into(),
            });
        }
        assert_eq!(drain(&mut rx).len(), 3);
    }

    #[test]
    fn a_screen_the_shell_opened_is_not_echoed() {
        let hub = Hub::new(20);
        let events = EventBus::new(16);
        let mut bus = events.subscribe();
        let (_, mut rx) = hub.attach();
        hub.own_screen(AppId::Search, &events);
        events.publish(CoreEvent::Foreground(AppId::Waze));
        hub.own_screen(AppId::Settings, &events);
        while let Ok(event) = bus.try_recv() {
            hub.on_core(event);
        }
        assert_eq!(
            drain(&mut rx),
            [ShellEvent::Foreground { app: AppId::Waze }]
        );
        assert_eq!(hub.read(Snapshot::front), AppId::Settings);
    }
}
