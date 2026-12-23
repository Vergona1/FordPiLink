//! Input from the car: touch is injected as a multi-touch (type B) uinput device, the
//! hard buttons and the knob become cursor keys for the focused client, and Button, Knob
//! and Voice events are also forwarded to the daemon, whose button policy decides what they
//! mean (the assistant takes the voice gesture). Touch is never forwarded: a drag is 60 to
//! 120 reports per second and would push button and voice events out of the small channel.
//!
//! The mapping from car events to uinput events is pure and unit tested on every platform.
//! The injection loop is platform neutral too, so its failure handling is tested on the dev
//! machine with a fake sink; only the uinput device itself is Linux-only.

use std::time::Duration;

use carlink_core::config::Config;
use carlink_core::input::{
    Button, ButtonEvent, InputEvent, KnobEvent, MAX_TOUCH_CONTACTS, TouchContact, TouchEvent,
    TouchPhase,
};
use carlink_core::media::DisplayInfo;
use carlink_core::shutdown::Shutdown;
use tokio::sync::{mpsc, watch};

use crate::error::MediaError;

/// Event type codes of the Linux input protocol.
pub mod ev {
    /// Synchronisation.
    pub const SYN: u16 = 0x00;
    /// Keys and buttons.
    pub const KEY: u16 = 0x01;
    /// Absolute axes.
    pub const ABS: u16 = 0x03;
}

/// Codes used by the touch device and by the key table.
pub mod code {
    /// `SYN_REPORT`.
    pub const SYN_REPORT: u16 = 0;
    /// `BTN_TOUCH`.
    pub const BTN_TOUCH: u16 = 0x14a;
    /// `ABS_X`.
    pub const ABS_X: u16 = 0x00;
    /// `ABS_Y`.
    pub const ABS_Y: u16 = 0x01;
    /// `ABS_MT_SLOT`.
    pub const ABS_MT_SLOT: u16 = 0x2f;
    /// `ABS_MT_POSITION_X`.
    pub const ABS_MT_POSITION_X: u16 = 0x35;
    /// `ABS_MT_POSITION_Y`.
    pub const ABS_MT_POSITION_Y: u16 = 0x36;
    /// `ABS_MT_TRACKING_ID`.
    pub const ABS_MT_TRACKING_ID: u16 = 0x39;
    /// `KEY_ENTER`.
    pub const KEY_ENTER: u16 = 28;
    /// `KEY_HOME`.
    pub const KEY_HOME: u16 = 102;
    /// `KEY_UP`.
    pub const KEY_UP: u16 = 103;
    /// `KEY_LEFT`.
    pub const KEY_LEFT: u16 = 105;
    /// `KEY_RIGHT`.
    pub const KEY_RIGHT: u16 = 106;
    /// `KEY_DOWN`.
    pub const KEY_DOWN: u16 = 108;
    /// `KEY_BACK`.
    pub const KEY_BACK: u16 = 158;
}

/// The key a car button injects, or `None` when the button is only forwarded. Media and
/// call keys are forwarded only: a focused client such as Chromium would handle a
/// `KEY_PLAYPAUSE` itself, and the daemon's button policy already acts on the event.
pub const fn button_key(button: Button) -> Option<u16> {
    Some(match button {
        Button::Home => code::KEY_HOME,
        Button::Back => code::KEY_BACK,
        Button::Select => code::KEY_ENTER,
        Button::Up => code::KEY_UP,
        Button::Down => code::KEY_DOWN,
        Button::Left => code::KEY_LEFT,
        Button::Right => code::KEY_RIGHT,
        Button::PlayPause
        | Button::Play
        | Button::Pause
        | Button::Next
        | Button::Previous
        | Button::PhoneAccept
        | Button::PhoneMute
        | Button::PhoneEnd
        | Button::Voice
        | Button::Other(_, _) => return None,
    })
}

/// Every key code the virtual device must advertise.
pub const DEVICE_KEYS: &[u16] = &[
    code::BTN_TOUCH,
    code::KEY_ENTER,
    code::KEY_HOME,
    code::KEY_UP,
    code::KEY_LEFT,
    code::KEY_RIGHT,
    code::KEY_DOWN,
    code::KEY_BACK,
];

/// Range of the absolute axes of the virtual device. Stream coordinates are scaled to it,
/// so the device does not change when the display does.
pub const TOUCH_RANGE: i32 = 32_767;

/// Largest tracking id used on the device before the counter wraps (matches the
/// `ABS_MT_TRACKING_ID` maximum the device advertises).
const MAX_TRACKING_ID: i32 = 65_535;

/// Knob tilt (`dx` / `dy`) at which one cursor key is injected.
const TILT_THRESHOLD: u8 = 64;

/// How often a missing uinput device is opened again.
const DEVICE_RETRY: Duration = Duration::from_secs(5);

/// One Linux input event before it is written to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEvent {
    /// Event type (`ev::*`).
    pub kind: u16,
    /// Code within the type (`code::*`).
    pub code: u16,
    /// Value.
    pub value: i32,
}

impl RawEvent {
    const fn new(kind: u16, code: u16, value: i32) -> Self {
        Self { kind, code, value }
    }
}

fn scale(value: u16, extent_px: u32) -> i32 {
    let max = u64::from(extent_px.saturating_sub(1).max(1));
    let v = u64::from(value).min(max);
    (v * TOUCH_RANGE as u64 / max) as i32
}

/// Turns car touch reports into multi-touch type B events. Contacts keep their slot from
/// touch-down to touch-up, so a finger stays on the same slot in every report.
#[derive(Debug)]
pub struct TouchMapper {
    /// Car contact id held by each slot.
    slots: Vec<Option<u8>>,
    /// Tracking id of each slot's current contact (-1 when free).
    tracking: Vec<i32>,
    next_tracking: i32,
    button_down: bool,
}

impl TouchMapper {
    /// A mapper with `slots` slots (clamped to the protocol's maximum).
    pub fn new(slots: usize) -> Self {
        let n = slots.clamp(1, MAX_TOUCH_CONTACTS);
        Self {
            slots: vec![None; n],
            tracking: vec![-1; n],
            next_tracking: 1,
            button_down: false,
        }
    }

    /// Number of slots.
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Appends the events for one car touch report to `out`, ending with `SYN_REPORT`
    /// when anything was written. `display` gives the stream size the coordinates use.
    pub fn map(&mut self, event: &TouchEvent, display: &DisplayInfo, out: &mut Vec<RawEvent>) {
        let start = out.len();
        for contact in &event.contacts {
            match contact.phase {
                TouchPhase::Down => {
                    // A down for a contact that still holds a slot is a lift followed by a
                    // new contact: the old tracking id ends and a new one starts.
                    if let Some(old) = self.slot_of(contact.id) {
                        self.release_slot(old, out);
                    }
                    if let Some(slot) = self.allocate(contact.id) {
                        self.begin(slot, display, contact, out);
                    }
                }
                TouchPhase::Move => {
                    if let Some(slot) = self.slot_of(contact.id) {
                        out.push(RawEvent::new(ev::ABS, code::ABS_MT_SLOT, slot as i32));
                        self.push_position(slot, display, contact, out);
                    }
                }
                TouchPhase::Up | TouchPhase::Cancel => {
                    if let Some(slot) = self.slot_of(contact.id) {
                        self.release_slot(slot, out);
                    }
                }
            }
        }
        self.sync_button(out);
        if out.len() > start {
            out.push(RawEvent::new(ev::SYN, code::SYN_REPORT, 0));
        }
    }

    /// Lifts every contact that is held: used when the stream ends or its size changes,
    /// so the compositor never sees a finger that stays down. Appends nothing when no
    /// contact is held.
    pub fn release_all(&mut self, out: &mut Vec<RawEvent>) {
        let start = out.len();
        for slot in 0..self.slots.len() {
            self.release_slot(slot, out);
        }
        self.sync_button(out);
        if out.len() > start {
            out.push(RawEvent::new(ev::SYN, code::SYN_REPORT, 0));
        }
    }

    fn begin(
        &mut self,
        slot: usize,
        display: &DisplayInfo,
        contact: &TouchContact,
        out: &mut Vec<RawEvent>,
    ) {
        self.tracking[slot] = self.next_tracking;
        self.next_tracking = if self.next_tracking >= MAX_TRACKING_ID {
            1
        } else {
            self.next_tracking + 1
        };
        out.push(RawEvent::new(ev::ABS, code::ABS_MT_SLOT, slot as i32));
        out.push(RawEvent::new(
            ev::ABS,
            code::ABS_MT_TRACKING_ID,
            self.tracking[slot],
        ));
        self.push_position(slot, display, contact, out);
    }

    fn push_position(
        &self,
        slot: usize,
        display: &DisplayInfo,
        contact: &TouchContact,
        out: &mut Vec<RawEvent>,
    ) {
        let x = scale(contact.x, display.width_px);
        let y = scale(contact.y, display.height_px);
        out.push(RawEvent::new(ev::ABS, code::ABS_MT_POSITION_X, x));
        out.push(RawEvent::new(ev::ABS, code::ABS_MT_POSITION_Y, y));
        if slot == 0 {
            out.push(RawEvent::new(ev::ABS, code::ABS_X, x));
            out.push(RawEvent::new(ev::ABS, code::ABS_Y, y));
        }
    }

    /// Ends the contact in `slot`, if it holds one.
    fn release_slot(&mut self, slot: usize, out: &mut Vec<RawEvent>) {
        if self.slots[slot].take().is_some() {
            self.tracking[slot] = -1;
            out.push(RawEvent::new(ev::ABS, code::ABS_MT_SLOT, slot as i32));
            out.push(RawEvent::new(ev::ABS, code::ABS_MT_TRACKING_ID, -1));
        }
    }

    /// Emits `BTN_TOUCH` when the set of held slots changes between empty and not empty.
    fn sync_button(&mut self, out: &mut Vec<RawEvent>) {
        let any_down = self.slots.iter().any(Option::is_some);
        if any_down != self.button_down {
            self.button_down = any_down;
            out.push(RawEvent::new(ev::KEY, code::BTN_TOUCH, i32::from(any_down)));
        }
    }

    fn slot_of(&self, id: u8) -> Option<usize> {
        self.slots.iter().position(|s| *s == Some(id))
    }

    fn allocate(&mut self, id: u8) -> Option<usize> {
        let free = self.slots.iter().position(Option::is_none)?;
        self.slots[free] = Some(id);
        Some(free)
    }
}

/// Cursor keys for one knob report: each detent is a press and a release. Clockwise
/// rotation is `KEY_DOWN`, counter-clockwise `KEY_UP`; a tilt beyond the threshold is one
/// `KEY_LEFT` / `KEY_RIGHT` / `KEY_UP` / `KEY_DOWN` press (positive `dy` is down).
pub fn knob_events(knob: &KnobEvent, out: &mut Vec<RawEvent>) {
    let rotate = i32::from(knob.rotate);
    if rotate != 0 {
        let key = if rotate > 0 {
            code::KEY_DOWN
        } else {
            code::KEY_UP
        };
        for _ in 0..rotate.unsigned_abs() {
            push_key_tap(key, out);
        }
    }
    if knob.dx.unsigned_abs() >= TILT_THRESHOLD {
        let key = if knob.dx > 0 {
            code::KEY_RIGHT
        } else {
            code::KEY_LEFT
        };
        push_key_tap(key, out);
    }
    if knob.dy.unsigned_abs() >= TILT_THRESHOLD {
        let key = if knob.dy > 0 {
            code::KEY_DOWN
        } else {
            code::KEY_UP
        };
        push_key_tap(key, out);
    }
}

fn push_key_tap(key: u16, out: &mut Vec<RawEvent>) {
    out.push(RawEvent::new(ev::KEY, key, 1));
    out.push(RawEvent::new(ev::SYN, code::SYN_REPORT, 0));
    out.push(RawEvent::new(ev::KEY, key, 0));
    out.push(RawEvent::new(ev::SYN, code::SYN_REPORT, 0));
}

/// Where injected events go. Implemented by the uinput device.
pub trait Sink {
    /// Writes one batch of events.
    fn write(&mut self, events: &[RawEvent]) -> Result<(), MediaError>;
}

/// Runs touch and button injection until shutdown. Touch needs a known display; before
/// the first `Start` of the video pipeline, touch reports are dropped.
#[cfg(target_os = "linux")]
pub async fn run_input(
    cfg: std::sync::Arc<Config>,
    display: watch::Receiver<Option<DisplayInfo>>,
    input: mpsc::Receiver<InputEvent>,
    passthrough: mpsc::Sender<InputEvent>,
    shutdown: Shutdown,
) -> Result<(), MediaError> {
    let name = cfg.media.touch_device_name.clone();
    let slots = usize::from(cfg.media.touch_max_contacts);
    input_loop(
        move || crate::uinput::UinputDevice::create(&name, slots),
        display,
        input,
        passthrough,
        shutdown,
        slots,
    )
    .await
}

/// Runs touch and button injection until shutdown. Off Linux there is no uinput device:
/// the loop only forwards the events to the daemon.
#[cfg(not(target_os = "linux"))]
pub async fn run_input(
    cfg: std::sync::Arc<Config>,
    display: watch::Receiver<Option<DisplayInfo>>,
    input: mpsc::Receiver<InputEvent>,
    passthrough: mpsc::Sender<InputEvent>,
    shutdown: Shutdown,
) -> Result<(), MediaError> {
    let slots = usize::from(cfg.media.touch_max_contacts);
    input_loop(
        || Err::<NoDevice, _>(MediaError::Unsupported("uinput touch injection")),
        display,
        input,
        passthrough,
        shutdown,
        slots,
    )
    .await
}

/// The device type of platforms without uinput. Never constructed: its opener always fails.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
struct NoDevice;

#[cfg(not(target_os = "linux"))]
impl Sink for NoDevice {
    fn write(&mut self, _events: &[RawEvent]) -> Result<(), MediaError> {
        Ok(())
    }
}

/// The injection loop. `open` creates the virtual device; when it fails, or a write to the
/// device fails, the loop keeps forwarding events and tries to open the device again every
/// [`DEVICE_RETRY`]. Button, Knob and Voice events reach `passthrough` whatever the device
/// state is; Touch events are injected only and never forwarded.
pub async fn input_loop<S, F>(
    mut open: F,
    mut display: watch::Receiver<Option<DisplayInfo>>,
    mut input: mpsc::Receiver<InputEvent>,
    passthrough: mpsc::Sender<InputEvent>,
    mut shutdown: Shutdown,
    slots: usize,
) -> Result<(), MediaError>
where
    S: Sink,
    F: FnMut() -> Result<S, MediaError>,
{
    let mut sink: Option<S> = match open() {
        Ok(device) => {
            tracing::info!("uinput touch device created");
            Some(device)
        }
        Err(e) => {
            tracing::warn!(error = %e, "touch injection unavailable; forwarding input only");
            None
        }
    };
    let mut mapper = TouchMapper::new(slots);
    let mut current = *display.borrow();
    let mut display_open = true;
    let mut retry =
        tokio::time::interval_at(tokio::time::Instant::now() + DEVICE_RETRY, DEVICE_RETRY);
    let mut raw = Vec::with_capacity(32);
    let mut passthrough_closed = false;
    loop {
        tokio::select! {
            () = shutdown.wait() => break,
            changed = display.changed(), if display_open => {
                if changed.is_err() {
                    display_open = false;
                    continue;
                }
                let now = *display.borrow();
                apply_display(&mut sink, &mut mapper, &mut current, now, &mut raw);
            }
            _ = retry.tick(), if sink.is_none() => {
                match open() {
                    Ok(device) => {
                        tracing::info!("uinput touch device created");
                        sink = Some(device);
                        mapper = TouchMapper::new(slots);
                    }
                    Err(e) => tracing::debug!(error = %e, "touch device still unavailable"),
                }
            }
            event = input.recv() => {
                let Some(event) = event else { break };
                match &event {
                    InputEvent::Touch(touch) => {
                        let now = *display.borrow();
                        apply_display(&mut sink, &mut mapper, &mut current, now, &mut raw);
                        if let Some(d) = now {
                            raw.clear();
                            mapper.map(touch, &d, &mut raw);
                            write_events(&mut sink, &raw);
                        }
                        // Touch is injected only; the daemon never sees it.
                        continue;
                    }
                    InputEvent::Button(ButtonEvent { button, pressed, .. }) => {
                        if let Some(key) = button_key(*button) {
                            raw.clear();
                            raw.push(RawEvent::new(ev::KEY, key, i32::from(*pressed)));
                            raw.push(RawEvent::new(ev::SYN, code::SYN_REPORT, 0));
                            write_events(&mut sink, &raw);
                        }
                    }
                    InputEvent::Knob(knob) => {
                        raw.clear();
                        knob_events(knob, &mut raw);
                        write_events(&mut sink, &raw);
                    }
                    InputEvent::Voice { .. } => {}
                }
                if passthrough_closed {
                    continue;
                }
                match passthrough.try_send(event) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(lost)) => tracing::warn!(
                        kind = event_kind(&lost),
                        "input passthrough is full; event not forwarded"
                    ),
                    Err(mpsc::error::TrySendError::Closed(lost)) => {
                        passthrough_closed = true;
                        tracing::warn!(
                            kind = event_kind(&lost),
                            "input passthrough is closed; injecting only from now on"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// The kind of an input event, for logs.
fn event_kind(event: &InputEvent) -> &'static str {
    match event {
        InputEvent::Touch(_) => "touch",
        InputEvent::Button(_) => "button",
        InputEvent::Knob(_) => "knob",
        InputEvent::Voice { .. } => "voice",
    }
}

/// Lifts every held contact when the display goes away or changes size, so no contact
/// stays down on a stream that no longer exists.
fn apply_display<S: Sink>(
    sink: &mut Option<S>,
    mapper: &mut TouchMapper,
    current: &mut Option<DisplayInfo>,
    now: Option<DisplayInfo>,
    raw: &mut Vec<RawEvent>,
) {
    let size = |d: Option<DisplayInfo>| d.map(|d| (d.width_px, d.height_px));
    if size(*current) != size(now) {
        raw.clear();
        mapper.release_all(raw);
        write_events(sink, raw);
    }
    *current = now;
}

/// Writes a batch to the device. A failed write drops the device (it is opened again
/// later); the events are lost, which is the only safe outcome for a broken device.
fn write_events<S: Sink>(sink: &mut Option<S>, events: &[RawEvent]) {
    if events.is_empty() {
        return;
    }
    let Some(device) = sink.as_mut() else { return };
    if let Err(e) = device.write(events) {
        tracing::warn!(error = %e, "touch device write failed; reopening it later");
        *sink = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use carlink_core::input::{TouchContact, VoiceTrigger};

    use super::*;

    fn display() -> DisplayInfo {
        DisplayInfo::new(1921, 721, 30)
    }

    fn touch(phase: TouchPhase, id: u8, x: u16, y: u16) -> TouchEvent {
        TouchEvent {
            contacts: vec![TouchContact { id, x, y, phase }],
            time_ms: 0,
        }
    }

    fn tracking_values(events: &[RawEvent]) -> Vec<i32> {
        events
            .iter()
            .filter(|e| e.code == code::ABS_MT_TRACKING_ID)
            .map(|e| e.value)
            .collect()
    }

    #[test]
    fn coordinates_are_scaled_to_the_device_range() {
        assert_eq!(scale(0, 1921), 0);
        assert_eq!(scale(1920, 1921), TOUCH_RANGE);
        assert_eq!(scale(5000, 1921), TOUCH_RANGE, "out of range values clamp");
        // 960 * 32767 / 1920 = 16383.5, rounded down.
        assert_eq!(scale(960, 1921), 16_383);
    }

    #[test]
    fn tap_produces_a_down_and_an_up_report() {
        let mut m = TouchMapper::new(5);
        let mut out = Vec::new();
        m.map(&touch(TouchPhase::Down, 7, 0, 0), &display(), &mut out);
        assert!(out.contains(&RawEvent::new(ev::KEY, code::BTN_TOUCH, 1)));
        assert_eq!(
            out.last(),
            Some(&RawEvent::new(ev::SYN, code::SYN_REPORT, 0))
        );
        assert!(
            out.iter()
                .any(|e| e.code == code::ABS_MT_TRACKING_ID && e.value == 1)
        );

        out.clear();
        m.map(&touch(TouchPhase::Up, 7, 0, 0), &display(), &mut out);
        assert!(out.contains(&RawEvent::new(ev::ABS, code::ABS_MT_TRACKING_ID, -1)));
        assert!(out.contains(&RawEvent::new(ev::KEY, code::BTN_TOUCH, 0)));
    }

    #[test]
    fn two_fingers_use_two_slots_and_release_independently() {
        let mut m = TouchMapper::new(5);
        let mut out = Vec::new();
        let report = TouchEvent {
            contacts: vec![
                TouchContact {
                    id: 1,
                    x: 10,
                    y: 10,
                    phase: TouchPhase::Down,
                },
                TouchContact {
                    id: 2,
                    x: 500,
                    y: 300,
                    phase: TouchPhase::Down,
                },
            ],
            time_ms: 0,
        };
        m.map(&report, &display(), &mut out);
        let slots: Vec<i32> = out
            .iter()
            .filter(|e| e.code == code::ABS_MT_SLOT)
            .map(|e| e.value)
            .collect();
        assert_eq!(slots, vec![0, 1]);
        // Finger 1 lifts; finger 2 keeps slot 1 and the button stays down.
        out.clear();
        m.map(&touch(TouchPhase::Up, 1, 0, 0), &display(), &mut out);
        assert!(!out.contains(&RawEvent::new(ev::KEY, code::BTN_TOUCH, 0)));
        out.clear();
        m.map(&touch(TouchPhase::Move, 2, 600, 310), &display(), &mut out);
        assert_eq!(out[0], RawEvent::new(ev::ABS, code::ABS_MT_SLOT, 1));
    }

    #[test]
    fn unknown_contacts_and_full_slots_are_ignored() {
        let mut m = TouchMapper::new(1);
        let mut out = Vec::new();
        m.map(&touch(TouchPhase::Move, 9, 1, 1), &display(), &mut out);
        assert!(out.is_empty(), "a move without a down is ignored");
        m.map(&touch(TouchPhase::Down, 1, 1, 1), &display(), &mut out);
        out.clear();
        m.map(&touch(TouchPhase::Down, 2, 1, 1), &display(), &mut out);
        assert!(out.is_empty(), "no free slot, nothing is injected");
    }

    #[test]
    fn down_after_down_starts_a_new_tracking_id() {
        let mut m = TouchMapper::new(5);
        let mut out = Vec::new();
        m.map(&touch(TouchPhase::Down, 4, 1, 1), &display(), &mut out);
        out.clear();
        m.map(&touch(TouchPhase::Down, 4, 2, 2), &display(), &mut out);
        // The old contact ends (-1) and the new one gets the next id.
        assert_eq!(tracking_values(&out), vec![-1, 2]);
        assert!(!out.contains(&RawEvent::new(ev::KEY, code::BTN_TOUCH, 1)));
    }

    #[test]
    fn tracking_ids_wrap_at_the_advertised_maximum() {
        let mut m = TouchMapper::new(1);
        let mut out = Vec::new();
        m.next_tracking = MAX_TRACKING_ID;
        m.map(&touch(TouchPhase::Down, 1, 0, 0), &display(), &mut out);
        assert_eq!(tracking_values(&out), vec![MAX_TRACKING_ID]);
        out.clear();
        m.map(&touch(TouchPhase::Up, 1, 0, 0), &display(), &mut out);
        out.clear();
        m.map(&touch(TouchPhase::Down, 1, 0, 0), &display(), &mut out);
        assert_eq!(tracking_values(&out), vec![1]);
    }

    #[test]
    fn release_all_lifts_every_held_contact() {
        let mut m = TouchMapper::new(5);
        let mut out = Vec::new();
        m.map(&touch(TouchPhase::Down, 1, 0, 0), &display(), &mut out);
        m.map(&touch(TouchPhase::Down, 2, 0, 0), &display(), &mut out);
        out.clear();
        m.release_all(&mut out);
        assert_eq!(tracking_values(&out), vec![-1, -1]);
        assert!(out.contains(&RawEvent::new(ev::KEY, code::BTN_TOUCH, 0)));
        assert_eq!(
            out.last(),
            Some(&RawEvent::new(ev::SYN, code::SYN_REPORT, 0))
        );
        out.clear();
        m.release_all(&mut out);
        assert!(out.is_empty(), "nothing held, nothing to release");
    }

    #[test]
    fn slot_count_is_clamped() {
        assert_eq!(TouchMapper::new(0).slot_count(), 1);
        assert_eq!(TouchMapper::new(99).slot_count(), MAX_TOUCH_CONTACTS);
    }

    #[test]
    fn buttons_map_to_keys_and_media_keys_are_forward_only() {
        assert_eq!(button_key(Button::Home), Some(code::KEY_HOME));
        assert_eq!(button_key(Button::Select), Some(code::KEY_ENTER));
        assert_eq!(button_key(Button::PlayPause), None);
        assert_eq!(button_key(Button::PhoneAccept), None);
        assert_eq!(button_key(Button::PhoneMute), None);
        assert_eq!(button_key(Button::PhoneEnd), None);
        assert_eq!(button_key(Button::Voice), None);
        assert_eq!(button_key(Button::Other(12, 0xcf)), None);
        for key in [code::KEY_HOME, code::KEY_BACK, code::KEY_UP] {
            assert!(DEVICE_KEYS.contains(&key));
        }
    }

    #[test]
    fn knob_rotation_is_cursor_keys_per_detent() {
        let mut out = Vec::new();
        knob_events(
            &KnobEvent {
                rotate: 2,
                ..KnobEvent::default()
            },
            &mut out,
        );
        let presses: Vec<&RawEvent> = out
            .iter()
            .filter(|e| e.kind == ev::KEY && e.value == 1)
            .collect();
        assert_eq!(presses.len(), 2);
        assert!(presses.iter().all(|e| e.code == code::KEY_DOWN));
        assert_eq!(out.len(), 8, "press, sync, release, sync per detent");

        out.clear();
        knob_events(
            &KnobEvent {
                rotate: -1,
                ..KnobEvent::default()
            },
            &mut out,
        );
        assert_eq!(out[0], RawEvent::new(ev::KEY, code::KEY_UP, 1));
    }

    #[test]
    fn knob_tilt_beyond_threshold_is_one_cursor_key() {
        let mut out = Vec::new();
        knob_events(
            &KnobEvent {
                dx: 100,
                dy: -90,
                ..KnobEvent::default()
            },
            &mut out,
        );
        assert!(out.contains(&RawEvent::new(ev::KEY, code::KEY_RIGHT, 1)));
        assert!(out.contains(&RawEvent::new(ev::KEY, code::KEY_UP, 1)));
        out.clear();
        knob_events(
            &KnobEvent {
                dx: 10,
                dy: 10,
                ..KnobEvent::default()
            },
            &mut out,
        );
        assert!(out.is_empty(), "small tilt is ignored");
    }

    /// Sink that records what it was given. `fail` makes every write fail.
    #[derive(Debug, Clone, Default)]
    struct VecSink {
        written: Arc<Mutex<Vec<RawEvent>>>,
        fail: bool,
    }

    impl Sink for VecSink {
        fn write(&mut self, events: &[RawEvent]) -> Result<(), MediaError> {
            if self.fail {
                return Err(MediaError::Uinput("write refused".into()));
            }
            self.written.lock().unwrap().extend_from_slice(events);
            Ok(())
        }
    }

    fn voice() -> InputEvent {
        InputEvent::Voice {
            trigger: VoiceTrigger::Activate,
        }
    }

    fn button(button: Button) -> InputEvent {
        InputEvent::Button(ButtonEvent {
            button,
            pressed: true,
            time_ms: 0,
        })
    }

    #[tokio::test]
    async fn voice_and_buttons_are_forwarded_without_a_device() {
        let (_handle, shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let (display_tx, display_rx) = watch::channel(Some(display()));
        let (in_tx, in_rx) = mpsc::channel(8);
        let (pass_tx, mut pass_rx) = mpsc::channel(8);
        let task = tokio::spawn(input_loop(
            || Err::<VecSink, _>(MediaError::Uinput("no /dev/uinput".into())),
            display_rx,
            in_rx,
            pass_tx,
            shutdown,
            5,
        ));
        in_tx.send(voice()).await.unwrap();
        in_tx.send(button(Button::Home)).await.unwrap();
        assert!(matches!(
            pass_rx.recv().await,
            Some(InputEvent::Voice { .. })
        ));
        assert!(matches!(pass_rx.recv().await, Some(InputEvent::Button(_))));
        drop(display_tx);
        drop(in_tx);
        assert!(task.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn touch_is_never_forwarded_and_cannot_crowd_out_voice() {
        let (_handle, shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let (display_tx, display_rx) = watch::channel(Some(display()));
        let (in_tx, in_rx) = mpsc::channel(64);
        let (pass_tx, mut pass_rx) = mpsc::channel(2);
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = VecSink {
            written: written.clone(),
            fail: false,
        };
        let task = tokio::spawn(input_loop(
            move || Ok(sink.clone()),
            display_rx,
            in_rx,
            pass_tx,
            shutdown,
            5,
        ));
        in_tx
            .send(InputEvent::Touch(touch(TouchPhase::Down, 1, 10, 10)))
            .await
            .unwrap();
        for i in 1..40u16 {
            in_tx
                .send(InputEvent::Touch(touch(TouchPhase::Move, 1, 10 + i, 10)))
                .await
                .unwrap();
        }
        in_tx.send(voice()).await.unwrap();
        drop(display_tx);
        drop(in_tx);
        assert!(task.await.unwrap().is_ok());
        // The loop has ended, so everything it forwarded is in the channel now.
        let mut forwarded = Vec::new();
        while let Some(event) = pass_rx.recv().await {
            forwarded.push(event);
        }
        assert_eq!(forwarded.len(), 1, "only the voice event is forwarded");
        assert!(matches!(
            forwarded[0],
            InputEvent::Voice {
                trigger: VoiceTrigger::Activate
            }
        ));
        // The touches were still injected.
        let moves = written
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.code == code::ABS_MT_POSITION_X)
            .count();
        assert_eq!(moves, 40);
    }

    #[tokio::test]
    async fn a_closed_passthrough_does_not_stop_injection() {
        let (_handle, shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let (display_tx, display_rx) = watch::channel(Some(display()));
        let (in_tx, in_rx) = mpsc::channel(8);
        let (pass_tx, pass_rx) = mpsc::channel(2);
        drop(pass_rx);
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = VecSink {
            written: written.clone(),
            fail: false,
        };
        let task = tokio::spawn(input_loop(
            move || Ok(sink.clone()),
            display_rx,
            in_rx,
            pass_tx,
            shutdown,
            5,
        ));
        in_tx.send(voice()).await.unwrap();
        in_tx.send(button(Button::Home)).await.unwrap();
        drop(display_tx);
        drop(in_tx);
        assert!(task.await.unwrap().is_ok());
        assert!(
            written
                .lock()
                .unwrap()
                .contains(&RawEvent::new(ev::KEY, code::KEY_HOME, 1))
        );
    }

    #[tokio::test]
    async fn a_failing_device_does_not_stop_the_forwarding() {
        let (_handle, shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let (display_tx, display_rx) = watch::channel(Some(display()));
        let (in_tx, in_rx) = mpsc::channel(8);
        let (pass_tx, mut pass_rx) = mpsc::channel(8);
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = VecSink {
            written: written.clone(),
            fail: true,
        };
        let task = tokio::spawn(input_loop(
            move || Ok(sink.clone()),
            display_rx,
            in_rx,
            pass_tx,
            shutdown,
            5,
        ));
        in_tx.send(button(Button::Back)).await.unwrap();
        in_tx.send(voice()).await.unwrap();
        assert!(matches!(pass_rx.recv().await, Some(InputEvent::Button(_))));
        assert!(matches!(
            pass_rx.recv().await,
            Some(InputEvent::Voice { .. })
        ));
        drop(display_tx);
        drop(in_tx);
        assert!(task.await.unwrap().is_ok());
        assert!(written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_display_change_lifts_held_contacts() {
        let (_handle, shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let (display_tx, display_rx) = watch::channel(Some(display()));
        let (in_tx, in_rx) = mpsc::channel(8);
        let (pass_tx, _pass_rx) = mpsc::channel(8);
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = VecSink {
            written: written.clone(),
            fail: false,
        };
        let task = tokio::spawn(input_loop(
            move || Ok(sink.clone()),
            display_rx,
            in_rx,
            pass_tx,
            shutdown,
            5,
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        in_tx
            .send(InputEvent::Touch(touch(TouchPhase::Down, 3, 100, 100)))
            .await
            .unwrap();
        // Wait until the finger is down on the device before the stream goes away.
        while !written
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.code == code::ABS_MT_TRACKING_ID && e.value == 1)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "touch was not written"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The stream goes away with the finger still down.
        display_tx.send(None).unwrap();
        while !written
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.code == code::ABS_MT_TRACKING_ID && e.value == -1)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "contact was not lifted"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(display_tx);
        drop(in_tx);
        assert!(task.await.unwrap().is_ok());
    }
}
