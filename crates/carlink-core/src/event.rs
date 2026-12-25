//! The daemon-internal event bus.
//!
//! One `tokio::sync::broadcast` channel carries low-rate state changes between
//! the subsystems inside `carlinkd`. High-rate data never goes here: video
//! frames, PCM audio and touch reports use dedicated bounded channels, and the
//! vehicle state uses [`crate::vehicle::VehicleBus`].

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::apps::{
    AppId, AssistantUiState, CallState, DictationState, NowPlaying, PhoneLists, SpotifyStatus,
    VideoStatus,
};
use crate::input::{ButtonEvent, KnobEvent, VoiceTrigger};
use crate::media::DisplayInfo;
use crate::nav::{Destination, NavStatus};

/// Where the link to the car stands, from power-on to streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkPhase {
    /// Nothing started yet.
    #[default]
    Idle,
    /// The iPhone-identity gadget is bound; waiting for the car to enumerate.
    GadgetPresented,
    /// The car selected a configuration; waiting for the role-switch request.
    GadgetConfigured,
    /// Role switch in progress (device to host).
    RoleSwitching,
    /// We are USB host and the car's device is claimed.
    HostAttached,
    /// iAP2 link negotiation, identification and authentication.
    Iap2Negotiating,
    /// iAP2 is up; waiting for the NCM network link.
    Iap2Ready,
    /// The network link has an address; discovering the car's AirPlay service.
    NetworkUp,
    /// Connecting, pairing and session SETUP.
    Connecting,
    /// Session negotiated, screen stream being set up.
    Negotiated,
    /// Screen (and audio) streaming: the UI is on the car display.
    Streaming,
    /// Waiting before the next attempt.
    Backoff,
}

impl LinkPhase {
    /// `true` once the CarPlay session exists.
    pub const fn is_session_up(self) -> bool {
        matches!(self, Self::Negotiated | Self::Streaming)
    }
}

/// Link phase plus detail for the status screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkStatus {
    /// The phase.
    pub phase: LinkPhase,
    /// Short human text ("waiting for role switch", "pair-verify failed").
    pub detail: Option<String>,
    /// Attempts since boot.
    pub attempt: u32,
}

/// Severity of a toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToastLevel {
    /// Information.
    Info,
    /// Something needs attention.
    Warning,
    /// Something failed.
    Error,
}

/// A low-rate state change inside the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum CoreEvent {
    /// The link to the car changed phase.
    Link(LinkStatus),
    /// The car's screen was negotiated (start of a session).
    Display(DisplayInfo),
    /// Night mode changed.
    NightMode(bool),
    /// The car borrowed (`false`) or returned (`true`) the screen.
    ScreenOwned(bool),
    /// A button edge from the car.
    Button(ButtonEvent),
    /// Knob movement from the car.
    Knob(KnobEvent),
    /// A voice-button gesture or the on-screen microphone.
    Voice(VoiceTrigger),
    /// Phone or call state changed.
    Call(CallState),
    /// The favourites or the call history of the phone changed.
    PhoneLists(Arc<PhoneLists>),
    /// Navigation status changed.
    Nav(NavStatus),
    /// A destination arrived from the phone and waits for a tap.
    DestinationArrived(Arc<Destination>),
    /// The route of the last drive can go on, and waits for a tap.
    ContinueRoute(Arc<Destination>),
    /// Now-playing changed; `None` when nothing is loaded.
    NowPlaying(Option<Arc<NowPlaying>>),
    /// Video player status changed.
    Video(VideoStatus),
    /// A Spotify sign-in changed state.
    Spotify(SpotifyStatus),
    /// The app that owns the screen changed.
    Foreground(AppId),
    /// Android starts anew. The screen opens this app of it again, as if it was
    /// tapped, so that the next tap or Home calls it off.
    OpenAgain(AppId),
    /// How far Android is, and which of its apps is being opened.
    Android(crate::android::AndroidStatus),
    /// Assistant overlay state changed.
    Assistant(Arc<AssistantUiState>),
    /// Dictation into a text field changed state.
    Dictation(Arc<DictationState>),
    /// Show a toast on the car screen.
    Toast {
        /// Severity.
        level: ToastLevel,
        /// Text.
        text: String,
    },
    /// Media must pause (`true`) or may resume (`false`): a call or the
    /// assistant took MainAudio.
    MediaInterrupted(bool),
    /// The car plays its own sound through MainAudio, the radio say, and ours is
    /// not heard (`true`), or ours is heard again (`false`).
    CarSound(bool),
    /// The internet can be reached again. Whoever waits before the next try tries now.
    InternetBack,
}

/// Default capacity of the event bus.
pub const EVENT_BUS_CAPACITY: usize = 256;

/// Broadcast bus for [`CoreEvent`]s. Cheap to clone.
#[derive(Debug, Clone)]
pub struct EventBus {
    tx: broadcast::Sender<CoreEvent>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(EVENT_BUS_CAPACITY)
    }
}

impl EventBus {
    /// Creates a bus holding at most `capacity` undelivered events per
    /// subscriber; a subscriber that falls further behind loses the oldest
    /// (`RecvError::Lagged`) and must resynchronise from the state getters.
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(1));
        Self { tx }
    }

    /// Publishes an event. Returns the number of subscribers that will see it;
    /// publishing with no subscriber is not an error.
    pub fn publish(&self, event: CoreEvent) -> usize {
        self.tx.send(event).unwrap_or(0)
    }

    /// Convenience for [`CoreEvent::Toast`].
    pub fn toast(&self, level: ToastLevel, text: impl Into<String>) {
        self.publish(CoreEvent::Toast {
            level,
            text: text.into(),
        });
    }

    /// Resolves with the next [`CoreEvent::InternetBack`] after this call.
    pub fn internet_back(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut news = self.subscribe();
        async move {
            loop {
                match news.recv().await {
                    Ok(CoreEvent::InternetBack) => return,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
                }
            }
        }
    }

    /// A new subscriber; it sees events published after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_reaches_every_subscriber() {
        let bus = EventBus::new(8);
        assert_eq!(bus.publish(CoreEvent::NightMode(true)), 0);
        let mut a = bus.subscribe();
        let mut b = bus.clone().subscribe();
        assert_eq!(bus.publish(CoreEvent::ScreenOwned(false)), 2);
        assert_eq!(a.recv().await.unwrap(), CoreEvent::ScreenOwned(false));
        assert_eq!(b.recv().await.unwrap(), CoreEvent::ScreenOwned(false));
        bus.toast(ToastLevel::Info, "hello");
        assert!(matches!(
            a.recv().await.unwrap(),
            CoreEvent::Toast {
                level: ToastLevel::Info,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn slow_subscriber_lags_instead_of_blocking() {
        let bus = EventBus::new(2);
        let mut rx = bus.subscribe();
        for i in 0..5 {
            bus.publish(CoreEvent::Link(LinkStatus {
                attempt: i,
                ..LinkStatus::default()
            }));
        }
        assert!(matches!(
            rx.recv().await,
            Err(broadcast::error::RecvError::Lagged(3))
        ));
        assert!(matches!(rx.recv().await, Ok(CoreEvent::Link(s)) if s.attempt == 3));
    }

    #[tokio::test]
    async fn only_news_of_the_internet_wakes_who_waits_for_it() {
        let bus = EventBus::new(2);
        bus.publish(CoreEvent::InternetBack);
        let back = tokio::spawn(bus.internet_back());
        for night in [true, false, true, false] {
            bus.publish(CoreEvent::NightMode(night));
        }
        tokio::task::yield_now().await;
        assert!(!back.is_finished(), "the news from before is old");
        bus.publish(CoreEvent::InternetBack);
        back.await.unwrap();
    }

    #[test]
    fn link_phase_helpers() {
        assert!(LinkPhase::Streaming.is_session_up());
        assert!(!LinkPhase::Iap2Ready.is_session_up());
        assert_eq!(
            serde_json::to_string(&LinkPhase::Iap2Ready).unwrap(),
            r#""iap2_ready""#
        );
    }
}
