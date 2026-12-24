//! Input coming from the car: touch, hard buttons, the rotary knob and the
//! steering-wheel voice button.
//!
//! `carlink-airplay` decodes the car's HID reports and `requestSiri` commands
//! into these types; `carlink-media` injects touch through uinput; the voice
//! triggers go to the assistant.

use bytes::Bytes;
use serde::{Deserialize, Serialize};

/// Most simultaneous contacts we track. Head units report one to five.
pub const MAX_TOUCH_CONTACTS: usize = 10;

/// Phase of one touch contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchPhase {
    /// The finger touched down.
    Down,
    /// The finger moved while down.
    Move,
    /// The finger lifted.
    Up,
    /// The contact was cancelled (the car took the screen).
    Cancel,
}

/// One finger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TouchContact {
    /// Contact id, stable from `Down` to `Up`.
    pub id: u8,
    /// X in stream pixels, 0 at the left edge.
    pub x: u16,
    /// Y in stream pixels, 0 at the top edge.
    pub y: u16,
    /// Phase.
    pub phase: TouchPhase,
}

/// One multi-touch report: every contact that changed or is still down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchEvent {
    /// The contacts, at most [`MAX_TOUCH_CONTACTS`].
    pub contacts: Vec<TouchContact>,
    /// Receive time, monotonic milliseconds ([`crate::time::mono_ms`]).
    pub time_ms: u64,
}

impl TouchEvent {
    /// A single-contact event.
    pub fn single(id: u8, x: u16, y: u16, phase: TouchPhase, time_ms: u64) -> Self {
        Self {
            contacts: vec![TouchContact { id, x, y, phase }],
            time_ms,
        }
    }

    /// `true` when no finger remains on the screen after this event.
    pub fn all_released(&self) -> bool {
        self.contacts
            .iter()
            .all(|c| matches!(c.phase, TouchPhase::Up | TouchPhase::Cancel))
    }
}

/// Hard and steering-wheel buttons that reach us as HID usages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    /// Home / menu.
    Home,
    /// Back.
    Back,
    /// Knob press or OK.
    Select,
    /// D-pad up.
    Up,
    /// D-pad down.
    Down,
    /// D-pad left.
    Left,
    /// D-pad right.
    Right,
    /// Play/pause toggle.
    PlayPause,
    /// Play.
    Play,
    /// Pause.
    Pause,
    /// Next track.
    Next,
    /// Previous track.
    Previous,
    /// Phone: accept / call.
    PhoneAccept,
    /// Phone: end / reject.
    PhoneEnd,
    /// Phone: mute microphone.
    PhoneMute,
    /// The voice button when a car reports it as a HID usage instead of
    /// `requestSiri` (not expected on SYNC 4; handled for tolerance).
    Voice,
    /// A consumer or telephony usage we do not map: `(usage_page, usage)`.
    Other(u16, u16),
}

/// A button edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ButtonEvent {
    /// Which button.
    pub button: Button,
    /// `true` on press, `false` on release.
    pub pressed: bool,
    /// Receive time, monotonic milliseconds.
    pub time_ms: u64,
}

/// Rotary knob movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct KnobEvent {
    /// Detents turned; positive is clockwise.
    pub rotate: i8,
    /// Horizontal tilt, -127..=127.
    pub dx: i8,
    /// Vertical tilt, -127..=127.
    pub dy: i8,
    /// Receive time, monotonic milliseconds.
    pub time_ms: u64,
}

/// A call-control request the car sends over iAP2 (spec 02 §6.4, messages
/// 0x415A to 0x4161), for example from the cluster or a wheel button.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CarCallCommand {
    /// Call this number.
    Dial(String),
    /// Call the voice mailbox.
    Voicemail,
    /// Call the last number again.
    Redial,
    /// Accept the ringing or waiting call.
    Accept {
        /// End the current call first (`true`) or hold it (`false`).
        end_current: bool,
    },
    /// End or decline.
    End {
        /// Every call, not only the current one.
        all: bool,
    },
    /// Swap the active and the held call.
    Swap,
    /// Join the active and the held call.
    Merge,
    /// Hold (`true`) or resume (`false`) the current call.
    Hold(bool),
    /// Mute (`true`) or unmute (`false`) our microphone.
    Mute(bool),
    /// One DTMF digit: `0` to `9`, `*` or `#`.
    Dtmf(char),
}

/// A HID message the car sends over iAP2 (spec 02 §6.7): media keys and wheel
/// buttons of cars that do not use the CarPlay event channel for them. The
/// report is raw; the `hid` module of `carlink-airplay` decodes it with the
/// descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CarHidMessage {
    /// 0x6800: a component appeared.
    Start {
        /// HID component id.
        component: u16,
        /// Its report descriptor.
        descriptor: Bytes,
    },
    /// 0x6802: an input report.
    Report {
        /// HID component id.
        component: u16,
        /// The report bytes.
        report: Bytes,
    },
    /// 0x6803: the component is gone.
    Stop {
        /// HID component id.
        component: u16,
    },
}

/// `params.siriAction` of the CarPlay `requestSiri` command (spec 07 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiriAction {
    /// 1: the car expects a press soon.
    Prewarm,
    /// 2: button down.
    ButtonDown,
    /// 3: button up.
    ButtonUp,
}

impl SiriAction {
    /// Maps the wire value; unknown values give `None` (the command is still
    /// answered with 200 and logged).
    pub const fn from_wire(value: i64) -> Option<Self> {
        match value {
            1 => Some(Self::Prewarm),
            2 => Some(Self::ButtonDown),
            3 => Some(Self::ButtonUp),
            _ => None,
        }
    }

    /// The wire value.
    pub const fn to_wire(self) -> i64 {
        match self {
            Self::Prewarm => 1,
            Self::ButtonDown => 2,
            Self::ButtonUp => 3,
        }
    }
}

/// Output of the voice-button gesture decoder (spec 07 §7.2), and of the
/// on-screen microphone button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VoiceTrigger {
    /// A press is likely: open connections, capture nothing.
    Prewarm,
    /// The prewarm was not followed by a press.
    PrewarmExpired,
    /// Start listening (or barge in when already speaking).
    Activate,
    /// The button was released after `held_ms`; 0 when the car only reports
    /// taps. At or above the push-to-talk threshold this ends the user turn.
    Release {
        /// Hold duration in milliseconds.
        held_ms: u32,
    },
    /// Close the assistant session now (on-screen close, long cancel press).
    /// Also ends a dictation and drops its text.
    Cancel,
    /// Microphone button beside a text field: turn speech into text, without
    /// the assistant.
    Dictate,
    /// End the dictation and keep what was said. Ignored when none runs.
    DictateStop,
}

/// Anything the car sends as input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    /// Touch screen.
    Touch(TouchEvent),
    /// Button edge.
    Button(ButtonEvent),
    /// Knob movement.
    Knob(KnobEvent),
    /// Voice button gesture.
    Voice {
        /// The decoded gesture.
        trigger: VoiceTrigger,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siri_action_wire_values() {
        for v in 1..=3 {
            assert_eq!(SiriAction::from_wire(v).unwrap().to_wire(), v);
        }
        assert!(SiriAction::from_wire(0).is_none());
        assert!(SiriAction::from_wire(4).is_none());
    }

    #[test]
    fn touch_release_detection() {
        let down = TouchEvent::single(0, 10, 20, TouchPhase::Down, 1);
        assert!(!down.all_released());
        let up = TouchEvent::single(0, 10, 20, TouchPhase::Up, 2);
        assert!(up.all_released());
    }

    #[test]
    fn input_events_round_trip() {
        let events = [
            InputEvent::Touch(TouchEvent::single(1, 100, 200, TouchPhase::Move, 5)),
            InputEvent::Button(ButtonEvent {
                button: Button::Other(12, 0xcf),
                pressed: true,
                time_ms: 6,
            }),
            InputEvent::Knob(KnobEvent {
                rotate: -2,
                dx: 0,
                dy: 0,
                time_ms: 7,
            }),
            InputEvent::Voice {
                trigger: VoiceTrigger::Release { held_ms: 900 },
            },
        ];
        for e in events {
            let json = serde_json::to_string(&e).unwrap();
            assert_eq!(serde_json::from_str::<InputEvent>(&json).unwrap(), e);
        }
    }
}
