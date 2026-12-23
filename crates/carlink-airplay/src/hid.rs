//! HID report-descriptor parser and report decoding (spec 03 §10.1-10.3).
//!
//! The car declares each input device with a USB HID report descriptor in
//! `/info.hidDevices[]` and then sends `hidSendReport` with raw reports. Nothing
//! here hard-codes a byte layout: fields are located by parsing the descriptor,
//! and every size, count and bit offset that comes from the descriptor is
//! checked before use. Unknown usages are logged once and ignored.

use std::collections::{BTreeSet, HashMap, HashSet};

use carlink_core::input::{
    Button, ButtonEvent, InputEvent, KnobEvent, MAX_TOUCH_CONTACTS, TouchContact, TouchEvent,
    TouchPhase,
};
use carlink_core::media::DisplayInfo;

/// Largest descriptor accepted.
pub const MAX_DESCRIPTOR: usize = 4096;
/// Most input fields kept per device.
pub const MAX_FIELDS: usize = 1024;
/// Most usages kept per array or range.
const MAX_USAGES: usize = 256;

/// Errors from descriptor parsing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HidError {
    /// Descriptor longer than [`MAX_DESCRIPTOR`].
    #[error("HID descriptor too large")]
    TooLarge,
    /// An item runs past the end of the descriptor.
    #[error("truncated HID item at byte {0}")]
    Truncated(usize),
    /// Too many fields, or a count or size that cannot be represented.
    #[error("HID descriptor declares too many or too large fields")]
    TooManyFields,
    /// A size or range from the descriptor is not usable.
    #[error("invalid HID field geometry: {0}")]
    BadGeometry(&'static str),
}

/// What a top-level collection of a device says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidKind {
    /// Digitizer touch screen or touch pad (page 0x0D, usage 0x04 or 0x05).
    Touch,
    /// Consumer control keys (page 0x0C, usage 0x01).
    Keys,
    /// Telephony keypad (page 0x0B, usage 0x01 or 0x07).
    Telephony,
    /// Multi-axis controller: the rotary knob (page 0x01, usage 0x08).
    Knob,
    /// Anything else. Reports are ignored.
    Other,
}

/// Summary of a parsed device, for first-contact logging (spec 03 §15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidSummary {
    /// Classification.
    pub kind: HidKind,
    /// Whether any report carries a report ID byte.
    pub has_report_ids: bool,
    /// Number of input fields found.
    pub fields: usize,
    /// Number of finger collections (touch devices).
    pub fingers: usize,
    /// Logical extent of X and Y of the first finger, when present.
    pub extent: Option<((i64, i64), (i64, i64))>,
}

/// What a field means, decided at parse time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Role {
    Ignore,
    Tip(u8),
    Contact(u8),
    X(u8),
    Y(u8),
    /// A variable key: pressed when non-zero.
    Key(u16, u16),
    /// An array key: the value is an index into `usages` (from logical minimum).
    KeyArray,
    /// Relative axis: 0 = X, 1 = Y, 2 = wheel.
    Rel(u8),
}

#[derive(Debug, Clone)]
struct Field {
    report_id: u8,
    bit_offset: usize,
    bit_size: u32,
    count: u32,
    constant: bool,
    /// Read the value as two's complement even when the logical range says
    /// otherwise (knob axes a descriptor wrongly marks absolute).
    signed: bool,
    logical_min: i64,
    logical_max: i64,
    role: Role,
    usages: Vec<(u16, u16)>,
}

#[derive(Debug, Clone, Copy, Default)]
struct FingerState {
    down: bool,
    x: u16,
    y: u16,
}

#[derive(Debug)]
struct Device {
    kind: HidKind,
    has_report_ids: bool,
    fields: Vec<Field>,
    fingers: usize,
    extent: Option<((i64, i64), (i64, i64))>,
    pressed: BTreeSet<(u16, u16)>,
    finger_state: Vec<FingerState>,
}

/// Parses descriptors and turns reports into [`InputEvent`]s.
#[derive(Debug)]
pub struct HidDecoder {
    display: DisplayInfo,
    devices: HashMap<String, Device>,
    logged_unknown: HashSet<(u16, u16)>,
}

impl HidDecoder {
    /// A decoder that scales touch coordinates to `display`.
    pub fn new(display: DisplayInfo) -> Self {
        Self {
            display,
            devices: HashMap::new(),
            logged_unknown: HashSet::new(),
        }
    }

    /// Changes the display used for touch scaling.
    pub fn set_display(&mut self, display: DisplayInfo) {
        self.display = display;
    }

    /// Parses and registers a device. Returns its summary. A malformed
    /// descriptor is an error and the device is not registered.
    pub fn register(&mut self, uuid: &str, descriptor: &[u8]) -> Result<HidSummary, HidError> {
        let device = parse_descriptor(descriptor)?;
        let summary = HidSummary {
            kind: device.kind,
            has_report_ids: device.has_report_ids,
            fields: device.fields.len(),
            fingers: device.fingers,
            extent: device.extent,
        };
        self.devices.insert(uuid.to_owned(), device);
        Ok(summary)
    }

    /// Decodes one raw report from a registered device. Unknown devices and
    /// reports that do not fit the layout produce no events.
    pub fn decode(&mut self, uuid: &str, report: &[u8], now_ms: u64) -> Vec<InputEvent> {
        let display = self.display;
        let Some(dev) = self.devices.get_mut(uuid) else {
            return Vec::new();
        };
        let (report_id, payload) = if dev.has_report_ids {
            match report.split_first() {
                Some((id, rest)) => (*id, rest),
                None => return Vec::new(),
            }
        } else {
            (0u8, report)
        };
        let mut events = Vec::new();
        match dev.kind {
            HidKind::Touch => {
                decode_touch(dev, report_id, payload, display, now_ms, &mut events);
            }
            HidKind::Knob => {
                decode_knob(dev, report_id, payload, now_ms, &mut events);
                decode_keys(
                    dev,
                    report_id,
                    payload,
                    now_ms,
                    &mut events,
                    &mut self.logged_unknown,
                );
            }
            HidKind::Keys | HidKind::Telephony => {
                decode_keys(
                    dev,
                    report_id,
                    payload,
                    now_ms,
                    &mut events,
                    &mut self.logged_unknown,
                );
            }
            HidKind::Other => {}
        }
        events
    }
}

/// Reads an unsigned field of `bit_size` bits at `bit_offset`, LSB first.
/// `None` when the bits run past the end of `payload`.
fn extract(payload: &[u8], bit_offset: usize, bit_size: u32) -> Option<u64> {
    if bit_size == 0 {
        return Some(0);
    }
    let end = bit_offset.checked_add(bit_size as usize)?;
    if end > payload.len().checked_mul(8)? {
        return None;
    }
    let mut value = 0u64;
    for i in 0..bit_size as usize {
        let bit_index = bit_offset + i;
        let byte = *payload.get(bit_index / 8)?;
        let bit = (byte >> (bit_index % 8)) & 1;
        value |= u64::from(bit) << i;
    }
    Some(value)
}

/// Reads a field value, sign-extended when the logical range is negative.
fn read_value(payload: &[u8], field: &Field, element: u32) -> Option<i64> {
    let offset = field
        .bit_offset
        .checked_add((element as usize).checked_mul(field.bit_size as usize)?)?;
    let raw = extract(payload, offset, field.bit_size)?;
    if (field.logical_min < 0 || field.signed) && field.bit_size > 0 && field.bit_size < 64 {
        let sign = 1u64 << (field.bit_size - 1);
        if raw & sign != 0 {
            return Some((raw as i64).wrapping_sub(1i64 << field.bit_size));
        }
    }
    i64::try_from(raw).ok()
}

/// Maps a logical value onto `0..px`: `px = (v - min) * width / (max - min + 1)`.
/// A degenerate range gives 0 instead of dividing by zero.
fn scale(value: i64, min: i64, max: i64, px: u32) -> u16 {
    if max <= min || px == 0 {
        return 0;
    }
    let span = max - min;
    let clamped = (value - min).clamp(0, span) as u64;
    let num = clamped.saturating_mul(u64::from(px));
    let den = (span as u64).saturating_add(1);
    let out = (num / den).min(u64::from(px.saturating_sub(1)));
    u16::try_from(out).unwrap_or(u16::MAX)
}

fn map_usage(page: u16, usage: u16) -> Option<Button> {
    match (page, usage) {
        (0x0C, 0xB0) => Some(Button::Play),
        (0x0C, 0xB1) => Some(Button::Pause),
        (0x0C, 0xCD) => Some(Button::PlayPause),
        (0x0C, 0xB5) => Some(Button::Next),
        (0x0C, 0xB6) => Some(Button::Previous),
        (0x0C, 0x223) => Some(Button::Home),
        (0x0C, 0x224) => Some(Button::Back),
        (0x0C, 0xCF) => Some(Button::Voice),
        (0x09, 0x01) => Some(Button::Select),
        (0x0B, 0x20) => Some(Button::PhoneAccept),
        (0x0B, 0x26) => Some(Button::PhoneEnd),
        (0x0B, 0x2F) => Some(Button::PhoneMute),
        (0x0B, 0xB0..=0xBB) | (0x0B, 0x21) | (0x0C, _) | (0x0B, _) => {
            Some(Button::Other(page, usage))
        }
        _ => None,
    }
}

fn decode_keys(
    dev: &mut Device,
    report_id: u8,
    payload: &[u8],
    now_ms: u64,
    events: &mut Vec<InputEvent>,
    logged: &mut HashSet<(u16, u16)>,
) {
    let mut now_pressed: BTreeSet<(u16, u16)> = BTreeSet::new();
    // Every key this report can carry: only those may be released by it, so a
    // key held on another report id stays held.
    let mut in_report: BTreeSet<(u16, u16)> = BTreeSet::new();
    for field in dev
        .fields
        .iter()
        .filter(|f| f.report_id == report_id && !f.constant)
    {
        match &field.role {
            Role::Key(page, usage) => {
                in_report.insert((*page, *usage));
                if read_value(payload, field, 0).is_some_and(|v| v != 0) {
                    now_pressed.insert((*page, *usage));
                }
            }
            Role::KeyArray => {
                in_report.extend(field.usages.iter().copied());
                for element in 0..field.count {
                    let Some(v) = read_value(payload, field, element) else {
                        continue;
                    };
                    if v == 0 {
                        continue;
                    }
                    let idx = v.checked_sub(field.logical_min);
                    if let Some(usage) = idx
                        .and_then(|i| usize::try_from(i).ok())
                        .and_then(|i| field.usages.get(i))
                    {
                        now_pressed.insert(*usage);
                    }
                }
            }
            _ => {}
        }
    }
    let released: Vec<(u16, u16)> = dev
        .pressed
        .iter()
        .filter(|k| in_report.contains(k) && !now_pressed.contains(k))
        .copied()
        .collect();
    for key in &released {
        if let Some(button) = map_usage(key.0, key.1) {
            events.push(InputEvent::Button(ButtonEvent {
                button,
                pressed: false,
                time_ms: now_ms,
            }));
        }
    }
    for key in now_pressed
        .difference(&dev.pressed)
        .copied()
        .collect::<Vec<_>>()
    {
        match map_usage(key.0, key.1) {
            Some(button) => events.push(InputEvent::Button(ButtonEvent {
                button,
                pressed: true,
                time_ms: now_ms,
            })),
            None => {
                if logged.insert(key) {
                    tracing::info!(page = key.0, usage = key.1, "unmapped HID usage ignored");
                }
            }
        }
    }
    for key in &released {
        dev.pressed.remove(key);
    }
    dev.pressed.extend(now_pressed);
}

fn decode_knob(
    dev: &Device,
    report_id: u8,
    payload: &[u8],
    now_ms: u64,
    events: &mut Vec<InputEvent>,
) {
    let mut knob = KnobEvent {
        rotate: 0,
        dx: 0,
        dy: 0,
        time_ms: now_ms,
    };
    let mut any = false;
    for field in dev
        .fields
        .iter()
        .filter(|f| f.report_id == report_id && !f.constant)
    {
        let Role::Rel(axis) = field.role else {
            continue;
        };
        let Some(v) = read_value(payload, field, 0) else {
            continue;
        };
        let clamped = v.clamp(-127, 127) as i8;
        match axis {
            0 => knob.dx = clamped,
            1 => knob.dy = clamped,
            _ => knob.rotate = clamped,
        }
        any |= clamped != 0;
    }
    if any {
        events.push(InputEvent::Knob(knob));
    }
}

fn decode_touch(
    dev: &mut Device,
    report_id: u8,
    payload: &[u8],
    display: DisplayInfo,
    now_ms: u64,
    events: &mut Vec<InputEvent>,
) {
    let mut tip: [Option<bool>; MAX_TOUCH_CONTACTS] = [None; MAX_TOUCH_CONTACTS];
    let mut id: [Option<u8>; MAX_TOUCH_CONTACTS] = [None; MAX_TOUCH_CONTACTS];
    let mut x: [Option<(u16, i64, i64)>; MAX_TOUCH_CONTACTS] = [None; MAX_TOUCH_CONTACTS];
    let mut y: [Option<(u16, i64, i64)>; MAX_TOUCH_CONTACTS] = [None; MAX_TOUCH_CONTACTS];
    for field in dev
        .fields
        .iter()
        .filter(|f| f.report_id == report_id && !f.constant)
    {
        let Some(v) = read_value(payload, field, 0) else {
            continue;
        };
        match field.role {
            Role::Tip(o) if usize::from(o) < MAX_TOUCH_CONTACTS => {
                tip[usize::from(o)] = Some(v != 0)
            }
            Role::Contact(o) if usize::from(o) < MAX_TOUCH_CONTACTS => {
                id[usize::from(o)] = u8::try_from(v).ok();
            }
            Role::X(o) if usize::from(o) < MAX_TOUCH_CONTACTS => {
                x[usize::from(o)] = Some((scale_source(v), field.logical_min, field.logical_max));
            }
            Role::Y(o) if usize::from(o) < MAX_TOUCH_CONTACTS => {
                y[usize::from(o)] = Some((scale_source(v), field.logical_min, field.logical_max));
            }
            _ => {}
        }
    }
    let mut contacts = Vec::new();
    for ord in 0..dev.fingers.clamp(1, MAX_TOUCH_CONTACTS) {
        let (Some(down), Some((xv, xmin, xmax)), Some((yv, ymin, ymax))) =
            (tip[ord], x[ord], y[ord])
        else {
            continue;
        };
        let xpx = scale(i64::from(xv), xmin, xmax, display.width_px);
        let ypx = scale(i64::from(yv), ymin, ymax, display.height_px);
        let id_value = id[ord].unwrap_or(ord as u8);
        let Some(state) = dev.finger_state.get_mut(ord) else {
            continue;
        };
        let contact = match (state.down, down) {
            (false, true) => Some(TouchPhase::Down),
            (true, true) if (state.x, state.y) != (xpx, ypx) => Some(TouchPhase::Move),
            (true, false) => Some(TouchPhase::Up),
            _ => None,
        };
        if down {
            state.x = xpx;
            state.y = ypx;
        }
        state.down = down;
        if let Some(phase) = contact {
            contacts.push(TouchContact {
                id: id_value,
                x: xpx,
                y: ypx,
                phase,
            });
        }
    }
    if !contacts.is_empty() {
        events.push(InputEvent::Touch(TouchEvent {
            contacts,
            time_ms: now_ms,
        }));
    }
}

/// Logical coordinates are kept as their raw value here; scaling happens in `scale`.
fn scale_source(v: i64) -> u16 {
    u16::try_from(v.clamp(0, i64::from(u16::MAX))).unwrap_or(u16::MAX)
}

// ---------------------------------------------------------------------------
// Descriptor parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct Globals {
    usage_page: u16,
    logical_min: i64,
    logical_max: i64,
    report_size: u32,
    report_count: u32,
    report_id: u8,
}

#[derive(Debug, Clone, Default)]
struct Locals {
    usages: Vec<(u16, u16)>,
    usage_min: Option<(u16, u16)>,
    usage_max: Option<(u16, u16)>,
}

#[derive(Debug, Clone, Copy)]
struct Collection {
    finger: Option<u8>,
}

/// Unsigned little-endian value of an item payload of 0, 1, 2 or 4 bytes.
fn item_unsigned(data: &[u8]) -> u64 {
    data.iter()
        .enumerate()
        .fold(0u64, |acc, (i, b)| acc | (u64::from(*b) << (8 * i)))
}

/// Signed value of an item payload, sign-extended from its own width.
fn item_signed(data: &[u8]) -> i64 {
    let bits = 8 * data.len() as u32;
    let raw = item_unsigned(data);
    if bits == 0 || bits >= 64 {
        return raw as i64;
    }
    let sign = 1u64 << (bits - 1);
    if raw & sign != 0 {
        (raw as i64).wrapping_sub(1i64 << bits)
    } else {
        raw as i64
    }
}

fn parse_descriptor(d: &[u8]) -> Result<Device, HidError> {
    if d.len() > MAX_DESCRIPTOR {
        return Err(HidError::TooLarge);
    }
    let mut globals = Globals::default();
    let mut stack_saved: Vec<Globals> = Vec::new();
    let mut locals = Locals::default();
    let mut collections: Vec<Collection> = Vec::new();
    let mut top: Option<(u16, u16)> = None;
    let mut fields: Vec<Field> = Vec::new();
    let mut cursor: HashMap<u8, usize> = HashMap::new();
    let mut finger_count: u8 = 0;
    let mut has_report_ids = false;

    let mut i = 0usize;
    while i < d.len() {
        let prefix = *d.get(i).ok_or(HidError::Truncated(i))?;
        let start = i;
        i += 1;
        if prefix == 0xFE {
            // Long item: size byte, long tag, then data. Skipped.
            let size = usize::from(*d.get(i).ok_or(HidError::Truncated(start))?);
            i = i.checked_add(2 + size).ok_or(HidError::Truncated(start))?;
            if i > d.len() {
                return Err(HidError::Truncated(start));
            }
            continue;
        }
        let size = match prefix & 0x03 {
            0 => 0usize,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        let typ = (prefix >> 2) & 0x03;
        let tag = prefix >> 4;
        let data = d.get(i..i + size).ok_or(HidError::Truncated(start))?;
        i += size;
        let unsigned = item_unsigned(data);
        match typ {
            0 => {
                // Main items.
                match tag {
                    0x8 | 0x9 | 0xB => {
                        // Input, Output, Feature. Only Input contributes to readable reports.
                        if tag == 0x8 {
                            add_main_input(
                                unsigned as u32,
                                top == Some((0x01, 0x08)),
                                &globals,
                                &mut locals,
                                &collections,
                                &mut cursor,
                                &mut fields,
                                &mut has_report_ids,
                            )?;
                        }
                        locals = Locals::default();
                    }
                    0xA => {
                        // Collection: type is the data, usage is the last local usage.
                        let (page, usage) = locals
                            .usages
                            .first()
                            .copied()
                            .unwrap_or((globals.usage_page, 0));
                        if collections.is_empty() && top.is_none() {
                            top = Some((page, usage));
                        }
                        let finger = if (page, usage) == (0x0D, 0x22) {
                            let ord = finger_count;
                            finger_count = finger_count.saturating_add(1);
                            Some(ord)
                        } else {
                            collections.last().and_then(|c| c.finger)
                        };
                        collections.push(Collection { finger });
                        locals = Locals::default();
                    }
                    0xC => {
                        collections.pop();
                        locals = Locals::default();
                    }
                    _ => {}
                }
            }
            1 => match tag {
                0x0 => globals.usage_page = unsigned as u16,
                0x1 => globals.logical_min = item_signed(data),
                0x2 => globals.logical_max = item_signed(data),
                0x7 => globals.report_size = unsigned as u32,
                0x8 => {
                    globals.report_id = unsigned as u8;
                    has_report_ids = true;
                }
                0x9 => globals.report_count = unsigned as u32,
                0xA => stack_saved.push(globals.clone()),
                0xB => {
                    if let Some(saved) = stack_saved.pop() {
                        globals = saved;
                    }
                }
                _ => {}
            },
            2 => match tag {
                0x0 => {
                    let usage = if size == 4 {
                        ((unsigned >> 16) as u16, unsigned as u16)
                    } else {
                        (globals.usage_page, unsigned as u16)
                    };
                    if locals.usages.len() < MAX_USAGES {
                        locals.usages.push(usage);
                    }
                }
                0x1 => {
                    locals.usage_min = Some(if size == 4 {
                        ((unsigned >> 16) as u16, unsigned as u16)
                    } else {
                        (globals.usage_page, unsigned as u16)
                    });
                }
                0x2 => {
                    locals.usage_max = Some(if size == 4 {
                        ((unsigned >> 16) as u16, unsigned as u16)
                    } else {
                        (globals.usage_page, unsigned as u16)
                    });
                }
                _ => {}
            },
            _ => {}
        }
    }

    let kind = match top {
        Some((0x0D, 0x04 | 0x05)) => HidKind::Touch,
        Some((0x0C, 0x01)) => HidKind::Keys,
        Some((0x0B, 0x01 | 0x07)) => HidKind::Telephony,
        Some((0x01, 0x08)) => HidKind::Knob,
        _ => HidKind::Other,
    };
    let extent = fields
        .iter()
        .find_map(|f| match f.role {
            Role::X(0) => Some((f.logical_min, f.logical_max)),
            _ => None,
        })
        .and_then(|x| {
            fields.iter().find_map(|f| match f.role {
                Role::Y(0) => Some(((x.0, x.1), (f.logical_min, f.logical_max))),
                _ => None,
            })
        });
    Ok(Device {
        kind,
        has_report_ids,
        fingers: usize::from(finger_count),
        extent,
        pressed: BTreeSet::new(),
        finger_state: vec![FingerState::default(); MAX_TOUCH_CONTACTS],
        fields,
    })
}

#[allow(clippy::too_many_arguments)]
fn add_main_input(
    flags: u32,
    knob: bool,
    globals: &Globals,
    locals: &mut Locals,
    collections: &[Collection],
    cursor: &mut HashMap<u8, usize>,
    fields: &mut Vec<Field>,
    has_report_ids: &mut bool,
) -> Result<(), HidError> {
    let report_size = globals.report_size;
    let count = globals.report_count;
    if count > 256 {
        return Err(HidError::TooManyFields);
    }
    if report_size > 32 {
        return Err(HidError::BadGeometry("report size above 32 bits"));
    }
    let constant = flags & 0x01 != 0;
    let is_array = flags & 0x02 == 0;
    let relative = flags & 0x04 != 0;
    let report_id = globals.report_id;
    if report_id != 0 {
        *has_report_ids = true;
    }
    let finger = collections.last().and_then(|c| c.finger);
    let collection_is_finger = finger.is_some();
    let usages = usage_list(locals)?;
    let start = *cursor.get(&report_id).unwrap_or(&0);
    let mut offset = start;

    if is_array {
        // Some cars declare key arrays as `Input(Constant, Array)`: with usages
        // present the Constant bit is ignored (spec 03 §10.3).
        let padding = constant && usages.is_empty();
        let role = if padding {
            Role::Ignore
        } else {
            Role::KeyArray
        };
        if fields.len() >= MAX_FIELDS {
            return Err(HidError::TooManyFields);
        }
        fields.push(Field {
            report_id,
            bit_offset: offset,
            bit_size: report_size,
            count,
            constant: padding,
            signed: false,
            logical_min: globals.logical_min,
            logical_max: globals.logical_max,
            role,
            usages,
        });
        offset = offset
            .checked_add(
                (report_size as usize)
                    .checked_mul(count as usize)
                    .ok_or(HidError::TooManyFields)?,
            )
            .ok_or(HidError::TooManyFields)?;
    } else {
        for element in 0..count {
            if fields.len() >= MAX_FIELDS {
                return Err(HidError::TooManyFields);
            }
            let (page, usage) = locals
                .usages
                .get(element as usize)
                .copied()
                .or_else(|| usage_from_range(locals, element))
                .unwrap_or((globals.usage_page, 0));
            // On a knob the three Generic Desktop axes are relative whatever
            // the descriptor says (spec 03 §10.3).
            let knob_axis = knob && page == 0x01 && matches!(usage, 0x30 | 0x31 | 0x38);
            let role = variable_role(
                page,
                usage,
                relative || knob_axis,
                finger,
                collection_is_finger && !knob_axis,
                constant,
            );
            fields.push(Field {
                report_id,
                bit_offset: offset,
                bit_size: report_size,
                count: 1,
                constant,
                signed: knob_axis,
                logical_min: globals.logical_min,
                logical_max: globals.logical_max,
                role,
                usages: Vec::new(),
            });
            offset = offset
                .checked_add(report_size as usize)
                .ok_or(HidError::TooManyFields)?;
        }
    }
    cursor.insert(report_id, offset);
    Ok(())
}

fn usage_from_range(locals: &Locals, element: u32) -> Option<(u16, u16)> {
    let (min, max) = (locals.usage_min?, locals.usage_max?);
    if min.0 != max.0 {
        return None;
    }
    let usage = u32::from(min.1).checked_add(element)?;
    if usage > u32::from(max.1) {
        return None;
    }
    u16::try_from(usage).ok().map(|u| (min.0, u))
}

fn usage_list(locals: &Locals) -> Result<Vec<(u16, u16)>, HidError> {
    if let (Some(min), Some(max)) = (locals.usage_min, locals.usage_max) {
        if min.0 != max.0 || max.1 < min.1 {
            return Err(HidError::BadGeometry("usage range"));
        }
        let span = usize::from(max.1 - min.1) + 1;
        if span > MAX_USAGES {
            return Err(HidError::TooManyFields);
        }
        return Ok((min.1..=max.1).map(|u| (min.0, u)).collect());
    }
    let mut list = locals.usages.clone();
    list.truncate(MAX_USAGES);
    Ok(list)
}

fn variable_role(
    page: u16,
    usage: u16,
    relative: bool,
    finger: Option<u8>,
    in_finger: bool,
    constant: bool,
) -> Role {
    if constant {
        return Role::Ignore;
    }
    let ord = finger.unwrap_or(0);
    match (page, usage) {
        (0x0D, 0x42 | 0x32 | 0x33) => Role::Tip(ord),
        (0x0D, 0x51 | 0x38) => Role::Contact(ord),
        (0x01, 0x30) if relative => Role::Rel(0),
        (0x01, 0x31) if relative => Role::Rel(1),
        (0x01, 0x38) if relative => Role::Rel(2),
        (0x01, 0x30) if in_finger || !relative => Role::X(ord),
        (0x01, 0x31) if in_finger || !relative => Role::Y(ord),
        (0x01, 0x30) => Role::Rel(0),
        (0x01, 0x31) => Role::Rel(1),
        (0x01, 0x38) => Role::Rel(2),
        _ => Role::Key(page, usage),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Single-touch digitizer, no report ID: bit 0 tip, X u16 LE, Y u16 LE, logical 0..32767.
    const SINGLE_TOUCH: &[u8] = &[
        0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, 0x09, 0x22, 0xA1, 0x02, 0x09, 0x42, 0x15, 0x00, 0x25,
        0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x03, 0x05, 0x01,
        0x09, 0x30, 0x16, 0x00, 0x00, 0x26, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, 0x09,
        0x31, 0x81, 0x02, 0xC0, 0xC0,
    ];

    /// Two finger collections, each: tip, padding, X u16, Y u16.
    fn two_finger_descriptor() -> Vec<u8> {
        let finger: [u8; 34] = [
            0x05, 0x0D, 0x09, 0x22, 0xA1, 0x02, 0x09, 0x42, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
            0x95, 0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x03, 0x05, 0x01, 0x09, 0x30,
            0x16, 0x00, 0x00, 0x26, 0xFF, 0x7F,
        ];
        let mut d = vec![0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01];
        for _ in 0..2 {
            d.extend_from_slice(&finger[..]);
            d.extend_from_slice(&[
                0x75, 0x10, 0x95, 0x01, 0x81, 0x02, 0x09, 0x31, 0x81, 0x02, 0xC0,
            ]);
        }
        d.push(0xC0);
        d
    }

    fn decoder() -> HidDecoder {
        HidDecoder::new(DisplayInfo::new(1200, 512, 30))
    }

    #[test]
    fn single_touch_down_move_up() {
        let mut hid = decoder();
        let summary = hid.register("touch", SINGLE_TOUCH).expect("parse");
        assert_eq!(summary.kind, HidKind::Touch);
        assert!(!summary.has_report_ids);
        assert_eq!(summary.extent, Some(((0, 32767), (0, 32767))));

        // X = 16384 (0x4000) -> 600 px; Y = 8192 (0x2000) -> 128 px.
        let down = hid.decode("touch", &[0x01, 0x00, 0x40, 0x00, 0x20], 10);
        assert_eq!(
            down,
            vec![InputEvent::Touch(TouchEvent {
                contacts: vec![TouchContact {
                    id: 0,
                    x: 600,
                    y: 128,
                    phase: TouchPhase::Down
                }],
                time_ms: 10,
            })]
        );
        // Same finger, moved to X = 32767 -> 1199 px (clamped to the last pixel).
        let moved = hid.decode("touch", &[0x01, 0xFF, 0x7F, 0x00, 0x20], 20);
        match moved.first() {
            Some(InputEvent::Touch(t)) => {
                assert_eq!(t.contacts[0].phase, TouchPhase::Move);
                assert_eq!(t.contacts[0].x, 1199);
            }
            other => panic!("expected a move, got {other:?}"),
        }
        // Lift: tip cleared, same position.
        let up = hid.decode("touch", &[0x00, 0xFF, 0x7F, 0x00, 0x20], 30);
        match up.first() {
            Some(InputEvent::Touch(t)) => assert_eq!(t.contacts[0].phase, TouchPhase::Up),
            other => panic!("expected an up, got {other:?}"),
        }
        assert!(
            hid.decode("touch", &[0x00, 0x00, 0x00, 0x00, 0x00], 40)
                .is_empty()
        );
    }

    #[test]
    fn two_fingers_in_one_report() {
        let mut hid = decoder();
        let desc = two_finger_descriptor();
        let summary = hid.register("multi", &desc).expect("parse");
        assert_eq!(summary.kind, HidKind::Touch);
        assert_eq!(summary.fingers, 2);
        // Finger 1 at (0, 0); finger 2 at X 32767, Y 32767.
        let report = [0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0xFF, 0x7F, 0xFF, 0x7F];
        match hid.decode("multi", &report, 5).first() {
            Some(InputEvent::Touch(t)) => {
                assert_eq!(t.contacts.len(), 2);
                assert!(t.contacts.iter().all(|c| c.phase == TouchPhase::Down));
                assert_eq!((t.contacts[1].x, t.contacts[1].y), (1199, 511));
            }
            other => panic!("expected two downs, got {other:?}"),
        }
    }

    #[test]
    fn consumer_control_buttons() {
        // Consumer control: Play, Pause, Play/Pause, Next as 1-bit variables, then padding.
        let desc: &[u8] = &[
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x09, 0xB0, 0x09, 0xB1, 0x09, 0xCD, 0x09, 0xB5,
            0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x04, 0x81, 0x02, 0x75, 0x04, 0x95, 0x01,
            0x81, 0x03, 0xC0,
        ];
        let mut hid = decoder();
        assert_eq!(
            hid.register("keys", desc).expect("parse").kind,
            HidKind::Keys
        );
        let press = hid.decode("keys", &[0b0001], 1);
        assert_eq!(
            press,
            vec![InputEvent::Button(ButtonEvent {
                button: Button::Play,
                pressed: true,
                time_ms: 1
            })]
        );
        let release = hid.decode("keys", &[0b0000], 2);
        assert_eq!(
            release,
            vec![InputEvent::Button(ButtonEvent {
                button: Button::Play,
                pressed: false,
                time_ms: 2
            })]
        );
        // Repeating the same state produces no edges.
        assert!(hid.decode("keys", &[0b0000], 3).is_empty());
    }

    #[test]
    fn knob_rotation_and_select() {
        // Multi-axis controller: X, Y, wheel (relative, signed 8-bit), then one button.
        let desc: &[u8] = &[
            0x05, 0x01, 0x09, 0x08, 0xA1, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81,
            0x25, 0x7F, 0x75, 0x08, 0x95, 0x03, 0x81, 0x06, 0x05, 0x09, 0x19, 0x01, 0x29, 0x01,
            0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01,
            0x81, 0x03, 0xC0,
        ];
        let mut hid = decoder();
        assert_eq!(
            hid.register("knob", desc).expect("parse").kind,
            HidKind::Knob
        );
        match hid.decode("knob", &[0, 0, 3, 0], 7).first() {
            Some(InputEvent::Knob(k)) => {
                assert_eq!(k.rotate, 3);
                assert_eq!((k.dx, k.dy), (0, 0));
            }
            other => panic!("expected knob, got {other:?}"),
        }
        let events = hid.decode("knob", &[0, 0, 0, 1], 8);
        assert_eq!(
            events,
            vec![InputEvent::Button(ButtonEvent {
                button: Button::Select,
                pressed: true,
                time_ms: 8
            })]
        );
    }

    #[test]
    fn unknown_device_and_short_reports_are_ignored() {
        let mut hid = decoder();
        assert!(hid.decode("nobody", &[1, 2, 3], 0).is_empty());
        hid.register("touch", SINGLE_TOUCH).expect("parse");
        assert!(hid.decode("touch", &[], 0).is_empty());
        assert!(hid.decode("touch", &[0x01], 0).is_empty());
    }

    #[test]
    fn truncated_descriptor_is_an_error() {
        let mut hid = decoder();
        assert!(matches!(
            hid.register("x", &[0x05]),
            Err(HidError::Truncated(0))
        ));
        assert!(matches!(
            hid.register("x", &[0x26, 0xFF]),
            Err(HidError::Truncated(0))
        ));
    }

    #[test]
    fn oversized_counts_are_refused_without_panic() {
        // Report count 0xFFFF_FFFF and report size 32.
        let desc: &[u8] = &[0x75, 0x20, 0x96, 0xFF, 0xFF, 0xFF, 0xFF, 0x81, 0x02];
        let mut hid = decoder();
        assert!(hid.register("big", desc).is_err());
        // Oversized descriptor.
        assert_eq!(
            hid.register("long", &vec![0u8; MAX_DESCRIPTOR + 1]),
            Err(HidError::TooLarge)
        );
    }

    #[test]
    fn degenerate_logical_range_does_not_divide_by_zero() {
        // X with logical range 5..=5 inside a touch collection.
        let desc: &[u8] = &[
            0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, 0x09, 0x22, 0xA1, 0x02, 0x09, 0x42, 0x15, 0x00,
            0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x03,
            0x05, 0x01, 0x09, 0x30, 0x15, 0x05, 0x25, 0x05, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02,
            0x09, 0x31, 0x81, 0x02, 0xC0, 0xC0,
        ];
        let mut hid = decoder();
        hid.register("deg", desc).expect("parse");
        match hid.decode("deg", &[0x01, 0x05, 0x05], 0).first() {
            Some(InputEvent::Touch(t)) => assert_eq!((t.contacts[0].x, t.contacts[0].y), (0, 0)),
            other => panic!("expected touch, got {other:?}"),
        }
    }

    #[test]
    fn scaling_matches_spec_formula() {
        assert_eq!(scale(16384, 0, 32767, 1200), 600);
        assert_eq!(scale(0, 0, 32767, 1200), 0);
        assert_eq!(scale(100_000, 0, 32767, 1200), 1199);
        assert_eq!(scale(5, 5, 5, 1200), 0);
    }

    #[test]
    fn constant_array_with_usages_still_reports_keys() {
        // Consumer control, one 8-bit array declared Input(Const, Array) with a
        // usage list: Play/Pause (index 1) and Next (index 2), logical 1..2.
        let desc: &[u8] = &[
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x09, 0xCD, 0x09, 0xB5, 0x15, 0x01, 0x25, 0x02,
            0x75, 0x08, 0x95, 0x01, 0x81, 0x01, 0xC0,
        ];
        let mut hid = decoder();
        assert_eq!(
            hid.register("keys", desc).expect("parse").kind,
            HidKind::Keys
        );
        let press = hid.decode("keys", &[0x02], 1);
        assert_eq!(
            press,
            vec![InputEvent::Button(ButtonEvent {
                button: Button::Next,
                pressed: true,
                time_ms: 1
            })]
        );
        let release = hid.decode("keys", &[0x00], 2);
        assert_eq!(
            release,
            vec![InputEvent::Button(ButtonEvent {
                button: Button::Next,
                pressed: false,
                time_ms: 2
            })]
        );
        // A constant array without usages is padding and stays ignored.
        let padding: &[u8] = &[
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75, 0x08, 0x95, 0x01,
            0x81, 0x01, 0xC0,
        ];
        hid.register("pad", padding).expect("parse");
        assert!(hid.decode("pad", &[0x01], 3).is_empty());
    }

    #[test]
    fn voice_usage_decodes_to_the_voice_button() {
        // Consumer control with one 1-bit variable: Voice Command (0xCF).
        let desc: &[u8] = &[
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x09, 0xCF, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
            0x95, 0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x03, 0xC0,
        ];
        let mut hid = decoder();
        hid.register("voice", desc).expect("parse");
        assert_eq!(
            hid.decode("voice", &[0x01], 5),
            vec![InputEvent::Button(ButtonEvent {
                button: Button::Voice,
                pressed: true,
                time_ms: 5
            })]
        );
    }

    #[test]
    fn knob_axes_marked_absolute_are_read_as_relative_signed() {
        // Multi-axis controller: X, Y and wheel as 8-bit Input(Data, Var, Abs)
        // with an unsigned logical range.
        let desc: &[u8] = &[
            0x05, 0x01, 0x09, 0x08, 0xA1, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x00,
            0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x03, 0x81, 0x02, 0xC0,
        ];
        let mut hid = decoder();
        assert_eq!(
            hid.register("knob", desc).expect("parse").kind,
            HidKind::Knob
        );
        // dx = +3, dy = 0, wheel = -1 (0xFF).
        assert_eq!(
            hid.decode("knob", &[0x03, 0x00, 0xFF], 9),
            vec![InputEvent::Knob(KnobEvent {
                rotate: -1,
                dx: 3,
                dy: 0,
                time_ms: 9
            })]
        );
    }

    #[test]
    fn keys_on_one_report_id_are_not_released_by_another() {
        // Report 1: Play/Pause bit. Report 2: Next bit.
        let desc: &[u8] = &[
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01,
            0x85, 0x01, 0x09, 0xCD, 0x81, 0x02, 0x75, 0x07, 0x81, 0x03, 0x75, 0x01, 0x85, 0x02,
            0x09, 0xB5, 0x81, 0x02, 0x75, 0x07, 0x81, 0x03, 0xC0,
        ];
        let mut hid = decoder();
        hid.register("two", desc).expect("parse");
        assert_eq!(
            hid.decode("two", &[0x01, 0x01], 1).len(),
            1,
            "play/pause down"
        );
        // A report with id 2 says nothing about play/pause: no release.
        let next = hid.decode("two", &[0x02, 0x01], 2);
        assert_eq!(
            next,
            vec![InputEvent::Button(ButtonEvent {
                button: Button::Next,
                pressed: true,
                time_ms: 2
            })]
        );
        // Report 1 with the bit clear releases play/pause only.
        let up = hid.decode("two", &[0x01, 0x00], 3);
        assert_eq!(
            up,
            vec![InputEvent::Button(ButtonEvent {
                button: Button::PlayPause,
                pressed: false,
                time_ms: 3
            })]
        );
    }
}
