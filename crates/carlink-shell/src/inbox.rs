//! The queue between the IPC thread and the UI.
//!
//! The daemon sends state snapshots (vehicle data every second, now playing, link,
//! assistant) and answers. A covered window stops drawing and so stops draining
//! the queue, so the queue must stay bounded:
//!
//! * a snapshot replaces the queued snapshot of the same kind in place, so the
//!   queue holds at most one of each kind between two link transitions;
//! * answers and toasts are kept up to [`ANSWER_QUEUE_CAP`]; past that the oldest
//!   toast goes first;
//! * `Connected` and `Disconnected` are never merged or dropped, so their order is
//!   kept.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use carlink_core::nav::NavApp;
use carlink_core::{AppId, ShellEvent};

use crate::state::ShellInput;
use crate::ui::turn::TurnView;

/// Most answers and toasts kept while the UI is not drawing.
pub const ANSWER_QUEUE_CAP: usize = 256;

/// The queue, shared between the IPC thread and the UI.
pub type SharedInbox = Arc<Mutex<Inbox>>;

/// Creates an empty shared inbox.
pub fn shared() -> SharedInbox {
    Arc::new(Mutex::new(Inbox::default()))
}

/// Locks the inbox. A poisoned lock is still used: the queue has no invariant that
/// a panic could break, and the shell must keep running.
pub fn lock(inbox: &SharedInbox) -> MutexGuard<'_, Inbox> {
    inbox.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The kinds of snapshot that replace each other in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Snapshot {
    Link,
    Display,
    NightMode,
    Vehicle,
    Gates,
    Apps,
    Foreground,
    Nav,
    Turns,
    Recents,
    NowPlaying,
    Video,
    Call,
    PhoneLists,
    Assistant,
    Spotify,
    Pairing,
    Settings,
    Wifi,
}

fn snapshot_of(input: &ShellInput) -> Option<Snapshot> {
    let ShellInput::Event(event) = input else {
        return None;
    };
    Some(match event.as_ref() {
        ShellEvent::Link(_) => Snapshot::Link,
        ShellEvent::Display { .. } => Snapshot::Display,
        ShellEvent::NightMode { .. } => Snapshot::NightMode,
        ShellEvent::Vehicle { .. } => Snapshot::Vehicle,
        ShellEvent::Gates { .. } => Snapshot::Gates,
        ShellEvent::Apps { .. } => Snapshot::Apps,
        ShellEvent::Foreground { .. } => Snapshot::Foreground,
        ShellEvent::Nav(_) => Snapshot::Nav,
        ShellEvent::Turns { .. } => Snapshot::Turns,
        ShellEvent::Recents { .. } => Snapshot::Recents,
        ShellEvent::NowPlaying { .. } => Snapshot::NowPlaying,
        ShellEvent::Video(_) => Snapshot::Video,
        ShellEvent::Call(_) => Snapshot::Call,
        ShellEvent::PhoneLists(_) => Snapshot::PhoneLists,
        ShellEvent::Assistant(_) => Snapshot::Assistant,
        ShellEvent::Spotify(_) => Snapshot::Spotify,
        ShellEvent::Pairing(_) => Snapshot::Pairing,
        ShellEvent::Settings(_) => Snapshot::Settings,
        ShellEvent::Wifi(_) => Snapshot::Wifi,
        _ => return None,
    })
}

fn is_link(input: &ShellInput) -> bool {
    matches!(input, ShellInput::Connected | ShellInput::Disconnected(_))
}

fn is_toast(input: &ShellInput) -> bool {
    matches!(
        input,
        ShellInput::Event(event)
            if matches!(event.as_ref(), ShellEvent::Toast { .. } | ShellEvent::CommandFailed { .. })
    )
}

/// Bounded, coalescing queue of [`ShellInput`]s.
#[derive(Debug, Default)]
pub struct Inbox {
    items: VecDeque<ShellInput>,
    /// What the screen shows of the last turn, in miles and in kilometres.
    turn: [Option<TurnView>; 2],
    /// The app of the last turn, also after its end.
    turn_app: Option<NavApp>,
    /// Miles or kilometres, when the settings have told it.
    imperial: Option<bool>,
    /// The app in front, if it is none of our screens: only the side bar is ours then.
    in_front: Option<AppId>,
    /// The side bar is not drawn either: a video fills the screen.
    bar_hidden: bool,
}

impl Inbox {
    /// The UI tells whether its picture has no side bar. `true` when the bar is back and
    /// something came meanwhile that may have woken nobody.
    #[must_use]
    pub fn hide_bar(&mut self, hidden: bool) -> bool {
        let was = std::mem::replace(&mut self.bar_hidden, hidden);
        was && !hidden && !self.is_empty()
    }

    /// Queues one input, merging it into a queued snapshot of the same kind when
    /// there is one after the last link transition.
    pub fn push(&mut self, input: ShellInput) {
        if let Some(kind) = snapshot_of(&input) {
            let start = self.items.iter().rposition(is_link).map_or(0, |i| i + 1);
            if let Some(slot) = self
                .items
                .iter_mut()
                .skip(start)
                .find(|queued| snapshot_of(queued) == Some(kind))
            {
                *slot = input;
                return;
            }
        }
        if self.items.len() >= ANSWER_QUEUE_CAP {
            self.make_room();
        }
        self.items.push_back(input);
    }

    /// Whether an input that is about to be queued changes the picture. What the car
    /// reports every second does not: beside a map nothing of it is on the screen,
    /// and the page that shows it looks by itself. A turn counts only when something
    /// else of it is shown: beside an app that is what the side bar has room for, and
    /// beside the map it comes from, or without the side bar, nothing.
    pub fn is_news(&mut self, input: &ShellInput) -> bool {
        let ShellInput::Event(event) = input else {
            (self.turn, self.turn_app) = ([None, None], None);
            (self.imperial, self.in_front) = (None, None);
            return true;
        };
        match event.as_ref() {
            ShellEvent::Vehicle { .. } => false,
            ShellEvent::Turns { guidance } => {
                let seen = |imperial| guidance.as_ref().and_then(|g| TurnView::new(g, imperial));
                let was = std::mem::replace(&mut self.turn, [seen(true), seen(false)]);
                let was_app = self.turn_app;
                if let Some(guidance) = guidance {
                    self.turn_app = guidance.app;
                }
                let map = self.in_front.as_ref().and_then(AppId::nav_app);
                let hidden = |app: Option<NavApp>| map.is_some() && app == map;
                if self.bar_hidden || (hidden(was_app) && hidden(self.turn_app)) {
                    return false;
                }
                let bar_only = self.in_front.is_some();
                let changed = |unit: usize| {
                    let (was, now) = (was[unit].as_ref(), self.turn[unit].as_ref());
                    if bar_only {
                        was.map(TurnView::in_bar) != now.map(TurnView::in_bar)
                    } else {
                        was != now
                    }
                };
                was_app != self.turn_app
                    || match self.imperial {
                        Some(imperial) => changed(usize::from(!imperial)),
                        None => changed(0) || changed(1),
                    }
            }
            ShellEvent::Foreground { app } => {
                self.in_front = (!app.is_shell_screen()).then(|| app.clone());
                true
            }
            ShellEvent::Settings(settings) => {
                self.imperial = Some(settings.imperial_units);
                true
            }
            _ => true,
        }
    }

    /// Takes everything queued, oldest first.
    pub fn take(&mut self) -> Vec<ShellInput> {
        Vec::from(std::mem::take(&mut self.items))
    }

    /// Number of queued inputs.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// `true` when nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Drops the oldest toast, else the oldest input that is not a link transition.
    fn make_room(&mut self) {
        let victim = self
            .items
            .iter()
            .position(is_toast)
            .or_else(|| self.items.iter().position(|i| !is_link(i)))
            .unwrap_or(0);
        let _ = self.items.remove(victim);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::ShellEvent;
    use carlink_core::vehicle::{MotionState, VehicleState};

    fn vehicle() -> ShellInput {
        ShellInput::Event(Box::new(ShellEvent::Vehicle {
            state: Box::new(VehicleState::default()),
            motion: MotionState::Unknown,
        }))
    }

    fn pong() -> ShellInput {
        ShellInput::Event(Box::new(ShellEvent::Pong))
    }

    fn toast() -> ShellInput {
        ShellInput::Event(Box::new(ShellEvent::Toast {
            level: carlink_core::ToastLevel::Info,
            text: "hi".into(),
        }))
    }

    #[test]
    fn repeated_snapshots_stay_one_entry() {
        let mut inbox = Inbox::default();
        for _ in 0..10_000 {
            inbox.push(vehicle());
        }
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox.take(), vec![vehicle()]);
        assert!(inbox.is_empty());
        for _ in 0..3 {
            inbox.push(ShellInput::Event(Box::new(ShellEvent::Spotify(
                carlink_core::SpotifyStatus::default(),
            ))));
        }
        assert_eq!(inbox.len(), 1, "the sign-in status is a snapshot too");
        for _ in 0..3 {
            let turns = ShellEvent::Turns { guidance: None };
            inbox.push(ShellInput::Event(Box::new(turns)));
        }
        assert_eq!(inbox.len(), 2, "only the newest turn counts");
    }

    #[test]
    fn link_transitions_keep_their_order_and_bound_snapshots() {
        let mut inbox = Inbox::default();
        inbox.push(ShellInput::Connected);
        inbox.push(vehicle());
        inbox.push(ShellInput::Disconnected("eof".into()));
        inbox.push(vehicle());
        inbox.push(ShellInput::Connected);
        assert_eq!(
            inbox.take(),
            vec![
                ShellInput::Connected,
                vehicle(),
                ShellInput::Disconnected("eof".into()),
                vehicle(),
                ShellInput::Connected,
            ]
        );
    }

    #[test]
    fn full_queue_drops_the_oldest_toast_first() {
        let mut inbox = Inbox::default();
        inbox.push(toast());
        for _ in 0..(ANSWER_QUEUE_CAP - 1) {
            inbox.push(pong());
        }
        assert_eq!(inbox.len(), ANSWER_QUEUE_CAP);
        inbox.push(pong());
        assert_eq!(inbox.len(), ANSWER_QUEUE_CAP);
        assert!(!inbox.take().iter().any(is_toast));
    }

    #[test]
    fn full_queue_never_drops_link_transitions_while_other_entries_exist() {
        let mut inbox = Inbox::default();
        inbox.push(ShellInput::Connected);
        for _ in 0..ANSWER_QUEUE_CAP {
            inbox.push(pong());
        }
        assert_eq!(inbox.take()[0], ShellInput::Connected);
    }
}
