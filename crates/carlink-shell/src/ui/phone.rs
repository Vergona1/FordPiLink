//! Phone: keypad dialling (digits, `*`, `#` and a leading `+`), the active-call
//! card with a DTMF keypad, and the contacts list with a name filter.
//!
//! Contacts and keypad are tabs, as in CarPlay; a call takes the whole screen.
//! While the name filter is being typed, the keyboard takes the full width with the
//! field and the matching contacts above it.

use egui::{Align2, Rect, Ui, Vec2, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{CallState, CallStatus, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::PhoneTab;
use crate::screen::grid::{EDGE, Pen, area, around, letters};
use crate::sizes::phone::{ANSWER, DIGIT, KEY, LEFT, ROW};
use crate::sizes::search::{FIELD_HEIGHT, ROW as FILTER_ROW};
use crate::sizes::{BODY, CONTROL, MAIN_TOUCH, SMALL_TEXT, TITLE};
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

const KEYPAD: [[&str; 3]; 4] = [
    ["1", "2", "3"],
    ["4", "5", "6"],
    ["7", "8", "9"],
    ["*", "0", "#"],
];

/// Longest number typed on the dial pad.
const MAX_DIGITS: usize = 24;
/// Width of a tab.
const TAB_WIDTH: f32 = 200.0;
/// From one key to the next.
const KEY_PITCH: Vec2 = vec2(170.0, 150.0);
/// Centre of the first row of keys, on the dial pad and during a call.
const KEYS_TOP: f32 = 201.0;
const CALL_KEYS_TOP: f32 = 216.0;
/// Where the keys end.
const KEYS_RIGHT: f32 = LEFT + KEY_PITCH.x * 3.0;
/// Height of the buttons of a call, and the distance between them at most.
const CALL_CY: f32 = 620.0;
const CALL_STEP: f32 = 230.0;

impl ShellApp {
    /// The phone screen.
    pub(crate) fn draw_phone(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let call = self.state.call.clone();
        let in_call = call.status != CallStatus::Idle;
        if !in_call {
            self.call_keypad = false;
        }
        let pen = &Pen::new(ui, l, p);
        if self.contact_filter_open {
            return self.draw_contact_filter(pen, l, a, in_call, now_ms);
        }
        if in_call {
            return self.draw_call(pen, a, &call);
        }
        // Calls from before the start are not known: no tab without a call.
        let tabs = [PhoneTab::Recents, PhoneTab::Contacts, PhoneTab::Keypad];
        let names = ["Recents", "Contacts", "Keypad"];
        let from = usize::from(self.state.recent_calls.is_empty());
        let (tabs, names) = (&tabs[from..], &names[from..]);
        let chosen = tabs.iter().position(|tab| *tab == self.stack.phone);
        if let Some(tapped) = pen.tabs(names, chosen, TAB_WIDTH * tabs.len() as f32) {
            self.stack.phone = tabs[tapped];
            self.list_offset = 0;
        }
        match self.stack.phone {
            PhoneTab::Contacts => self.draw_contacts(pen, a),
            PhoneTab::Recents => self.draw_recent_calls(pen, a),
            PhoneTab::Keypad => self.draw_dial_pad(pen, a),
        }
    }

    /// The calls of this drive, the missed ones in red. A tap calls back.
    fn draw_recent_calls(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let (p, top) = (&pen.p, 128.0);
        let capacity = (((pen.g.height - top) / ROW).floor().max(1.0)) as usize;
        let calls = self.state.recent_calls.clone();
        let right = pen.list_right(calls.len() <= capacity);
        let range = widgets::window(self.list_offset, calls.len(), capacity);
        for (slot, index) in range.clone().enumerate() {
            let call = &calls[index];
            let r = area(LEFT, top + ROW * slot as f32, right - LEFT, ROW);
            let who = call.name.as_ref().or(call.number.as_ref());
            let who = who.map_or("Unknown caller", String::as_str);
            let (how, colour) = match (call.missed, call.incoming) {
                (true, _) => ("Missed", p.warning),
                (_, true) => ("Incoming", p.text),
                _ => ("Outgoing", p.text),
            };
            let at = format::clock_text(call.at_unix_ms, self.imperial());
            let about = format!("{how}, {at}");
            if pen.row(r, who, Some(&about), colour, ("call", index))
                && let Some(number) = call.number.clone()
            {
                self.dial(number, a);
            }
        }
        match pen.arrows(range.start > 0, range.end < calls.len()) {
            0 => {}
            1 => self.list_offset = range.end,
            _ => self.list_offset = range.start.saturating_sub(capacity),
        }
    }

    /// The phone book, with a refresh and a name filter.
    fn draw_contacts(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let p = &pen.p;
        let refresh = area(pen.g.width - EDGE - 270.0, 14.0, 270.0, MAIN_TOUCH);
        let icon = Some(IconKind::Refresh);
        if pen.button(refresh, "Refresh", icon, Look::Normal, true) {
            self.search_contacts(a);
        }

        let top = 128.0 + FIELD_HEIGHT + 16.0;
        let capacity = (((pen.g.height - top) / ROW).floor().max(1.0)) as usize;
        let contacts = self.state.contacts.clone();
        let right = pen.list_right(contacts.len() <= capacity);
        let field = area(LEFT, 128.0, right - LEFT, FIELD_HEIGHT);
        let response = pen.hit(field, "contact-filter");
        let (rect, size) = (pen.g.rect(field), pen.g.text(CONTROL));
        let (typed, hint) = (&self.contact_filter, "Find a name");
        widgets::text_field(&pen.painter, rect, typed, hint, p, size, false);
        pen.press(field, 20.0, &response);
        if response.clicked() {
            self.contact_filter_open = true;
            self.keyboard = crate::keyboard::Keyboard::new();
            self.repeat.release();
            self.list_offset = 0;
        }

        if contacts.is_empty() {
            let text = "No contacts yet. Connect a phone with Bluetooth, then refresh.";
            let r = area(LEFT + 20.0, top + 10.0, right - LEFT - 40.0, 200.0);
            pen.paragraph(r, text, BODY, p.text_dim);
        }
        let range = widgets::window(self.list_offset, contacts.len(), capacity);
        for (slot, index) in range.clone().enumerate() {
            let contact = &contacts[index];
            let r = area(LEFT, top + ROW * slot as f32, right - LEFT, ROW);
            let number = contact.numbers.first().map(|n| n.number.clone());
            let salt = ("row", index, &contact.name);
            if pen.row(r, &contact.name, number.as_deref(), p.text, salt)
                && let Some(number) = number
            {
                self.dial(number, a);
            }
        }
        let by = pen.arrows(range.start > 0, range.end < contacts.len());
        match by {
            0 => {}
            1 => self.list_offset = range.end,
            _ => self.list_offset = range.start.saturating_sub(capacity),
        }
    }

    /// The name filter with its keyboard: the field (with Done, and End while a call
    /// is up) at the top, the contacts that match what is typed so far, and the
    /// keyboard at the bottom. Done or Go asks the daemon for the filtered list.
    fn draw_contact_filter(
        &mut self,
        pen: &Pen<'_>,
        l: &Layout,
        a: &mut Vec<UiAction>,
        in_call: bool,
        now_ms: u64,
    ) {
        let p = &pen.p;
        let geometry = l.search(l.content_rect());
        let mut field = pen.g.back(geometry.field);
        let mut button = |label, look, width: f32| {
            let r = area(field.right() - width, field.top(), width, field.height());
            field.max.x = r.left() - EDGE;
            pen.button(r, label, None, look, true)
        };
        let mut close = button("Done", Look::Primary, 180.0);
        if in_call && button("Hang up", Look::Danger, 230.0) {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::HangUp)));
        }
        let mut input = pen.g.rect(field);
        // During a call the microphone belongs to the call.
        if !in_call {
            let filter = self.contact_filter.clone();
            let target = Target::Contacts;
            self.draw_mic(pen.ui, l, p, &mut input, target, &filter, now_ms);
        }
        let (typed, size) = (&self.contact_filter, pen.g.text(CONTROL));
        widgets::text_field(&pen.painter, input, typed, "Find a name", p, size, true);

        // The contacts already on screen, narrowed as the name is typed.
        let keyboard = pen.g.back(geometry.keyboard);
        let list = Rect::from_min_max(
            pos2(field.left(), field.bottom() + EDGE),
            pos2(keyboard.right(), keyboard.top() - EDGE),
        );
        let capacity = (list.height().max(0.0) / FILTER_ROW).floor() as usize;
        let matches: Vec<(usize, carlink_core::Contact)> = self
            .state
            .contacts
            .iter()
            .enumerate()
            .filter(|(_, c)| name_matches(&c.name, &self.contact_filter))
            .take(capacity)
            .map(|(i, c)| (i, c.clone()))
            .collect();
        for (slot, (index, contact)) in matches.iter().enumerate() {
            let top = list.top() + FILTER_ROW * slot as f32;
            let r = area(list.left(), top, list.width(), FILTER_ROW);
            let number = contact.numbers.first().map(|n| n.number.clone());
            let salt = ("row", index, &contact.name);
            if pen.row(r, &contact.name, number.as_deref(), p.text, salt)
                && let Some(number) = number
            {
                self.dial(number, a);
                close = true;
            }
        }

        let mut text = self.contact_filter.clone();
        let out = widgets::gated_keyboard(
            pen.ui,
            geometry.keyboard,
            &letters(l),
            p,
            self.state.gates.keyboard_allowed,
            &mut self.keyboard,
            &mut self.repeat,
            &mut text,
            now_ms,
        );
        if out.edited {
            self.contact_filter = text;
        }
        if out.submit || close {
            self.close_contact_filter(a);
        }
    }

    /// A call in progress or ringing: who, how it stands, and round buttons. A call
    /// that waits meanwhile has its own card, drawn over every screen
    /// (`ui::overlay`).
    fn draw_call(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, call: &CallState) {
        // Only what works now has a button: tones need a connected call, and not
        // every phone link can hold a single one.
        let tones = call.status == CallStatus::Active;
        self.call_keypad &= tones;
        // The keys take the left half, and the rest moves over.
        let left = if self.call_keypad {
            KEYS_RIGHT + 30.0
        } else {
            LEFT
        };
        let side = area(left, 0.0, pen.g.width - EDGE - left, pen.g.height);
        let command = |command| UiAction::Send(ShellCommand::Call(command));

        if call.status == CallStatus::Incoming {
            let (cx, cy, size) = (side.center().x, CALL_CY, ANSWER);
            for (at, label, icon, look, answer) in [
                (
                    -1.0,
                    "Answer",
                    IconKind::Phone,
                    Look::Ok,
                    CallCommand::Answer,
                ),
                (
                    1.0,
                    "Decline",
                    IconKind::HangUp,
                    Look::Danger,
                    CallCommand::HangUp,
                ),
            ] {
                let r = around(cx + at * (size.x / 2.0 + 30.0), cy, size.x, size.y);
                if pen.button(r, label, Some(icon), look, true) {
                    a.push(command(answer));
                }
            }
            return draw_party(pen, side, call);
        }

        // From the left: mute, keypad, hold, sound, and red at the end.
        let muted = call.muted;
        let hold = hold_label(call).filter(|_| !self.call_keypad);
        let audio = call.audio_in_car.filter(|_| tones && !self.call_keypad);
        let two = call.held.is_some();
        let count = 2
            + usize::from(tones)
            + usize::from(hold.is_some())
            + usize::from(audio.is_some())
            + usize::from(two);
        let step = (side.width() / count as f32).min(CALL_STEP);
        let first = side.center().x - step * (count - 1) as f32 / 2.0;
        let place = |i: usize| first + step * i as f32;
        let toggle = |on| if on { Look::Selected } else { Look::Normal };
        let round = |i: usize, label: &str, icon: IconKind, look: Look| {
            round_button(pen, place(i), CALL_CY, step, label, icon, look)
        };

        let last = count - 1;
        let end = if two { last - 1 } else { last };
        if round(end, "Hang up", IconKind::HangUp, Look::Danger) {
            a.push(command(CallCommand::HangUp));
        }
        if two && round(last, "End all", IconKind::Close, Look::Danger) {
            a.push(command(CallCommand::HangUpAll));
        }
        // Mute follows the daemon's state, so it stays right after a reconnect.
        let label = if muted { "Unmute" } else { "Mute" };
        if round(0, label, IconKind::Mic, toggle(muted)) {
            a.push(command(CallCommand::SetMuted { muted: !muted }));
        }
        let mut next = 1;
        let mut place_next = || {
            next += 1;
            next - 1
        };
        let mut keypad = self.call_keypad;
        if tones {
            let look = toggle(keypad);
            if round(place_next(), "Keypad", IconKind::Keyboard, look) {
                keypad = !keypad;
            }
        }
        if let Some(label) = hold
            && round(place_next(), label, IconKind::Pause, Look::Normal)
        {
            a.push(command(CallCommand::Swap));
        }
        // Says where the sound goes when tapped.
        if let Some(in_car) = audio {
            let (label, icon) = if in_car {
                ("To phone", IconKind::Smartphone)
            } else {
                ("To car", IconKind::Volume)
            };
            if round(place_next(), label, icon, Look::Normal) {
                a.push(command(CallCommand::SetAudio { in_car: !in_car }));
            }
        }
        if self.call_keypad {
            self.draw_keys(pen, a, CALL_KEYS_TOP, true);
        }
        self.call_keypad = keypad;
        draw_party(pen, side, call);
    }

    /// Dial pad: the keys with plus, Call and backspace below them, and the number
    /// beside them.
    fn draw_dial_pad(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let p = &pen.p;
        self.draw_keys(pen, a, KEYS_TOP, false);

        // The plus is the international prefix, so it is offered only as the first
        // character.
        let cy = KEYS_TOP + KEY_PITCH.y * 4.0;
        let plus = plus_allowed(&self.phone_digits);
        if key(pen, key_cx(0), cy, "+", None, Look::Normal, plus) {
            self.phone_digits.push('+');
        }
        let digits = self.phone_digits.clone();
        let can_dial = format::phone_digits(&digits).len() >= 3;
        let phone = Some(IconKind::Phone);
        if key(pen, key_cx(1), cy, "Call", phone, Look::Ok, can_dial) {
            self.dial(digits.clone(), a);
        }
        let (back, some) = (Some(IconKind::Backspace), !digits.is_empty());
        if key(pen, key_cx(2), cy, "Delete", back, Look::Normal, some) {
            self.phone_digits.pop();
        }

        let left = KEYS_RIGHT + 40.0;
        let room = pen.g.width - EDGE * 2.0 - left;
        let (cx, middle) = (left + room / 2.0, Align2::CENTER_CENTER);
        let cy = KEYS_TOP + KEY_PITCH.y;
        if digits.is_empty() {
            let text = "Enter a number";
            pen.text(cx, cy, middle, text, CONTROL, p.text_dim, room);
        } else {
            // The last digits stay in sight.
            let mut shown = digits.as_str();
            while pen.width_bold(shown, TITLE) > room && shown.len() > 1 {
                shown = &shown[1..];
            }
            pen.bold(cx, cy, middle, shown, TITLE, p.text, room + 2.0);
            let contact = self.state.contacts.iter().find(|c| {
                let number = format::phone_digits(&digits);
                let same =
                    |n: &carlink_core::PhoneNumber| format::phone_digits(&n.number) == number;
                c.numbers.iter().any(same)
            });
            if let Some(contact) = contact {
                let cy = cy + 64.0;
                pen.text(cx, cy, middle, &contact.name, BODY, p.text_dim, room);
            }
        }
    }

    /// The 4 x 3 round keys. On the dial pad a key adds a digit; during a call
    /// (`dtmf`) a key sends the tone.
    fn draw_keys(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, top: f32, dtmf: bool) {
        for (r, row_keys) in KEYPAD.iter().enumerate() {
            for (c, digit) in row_keys.iter().enumerate() {
                let cy = top + KEY_PITCH.y * r as f32;
                if !key(pen, key_cx(c), cy, digit, None, Look::Normal, true) {
                    continue;
                }
                if dtmf {
                    let digits = (*digit).to_owned();
                    let tone = CallCommand::Dtmf { digits };
                    a.push(UiAction::Send(ShellCommand::Call(tone)));
                } else if self.phone_digits.chars().count() < MAX_DIGITS {
                    self.phone_digits.push_str(digit);
                }
            }
        }
    }

    /// Asks for the contacts that match the current filter.
    fn search_contacts(&mut self, a: &mut Vec<UiAction>) {
        let request_id = self.request_id();
        a.push(UiAction::Send(ShellCommand::Call(
            CallCommand::FindContacts {
                request_id,
                query: self.contact_filter.trim().to_owned(),
            },
        )));
    }

    /// Hides the filter keyboard and asks for the filtered list.
    fn close_contact_filter(&mut self, a: &mut Vec<UiAction>) {
        self.contact_filter_open = false;
        self.list_offset = 0;
        self.repeat.release();
        self.search_contacts(a);
    }

    /// Dials a number (digits only are sent; the daemon validates the rest).
    fn dial(&mut self, number: String, a: &mut Vec<UiAction>) {
        let digits = format::phone_digits(&number);
        if digits.is_empty() {
            return;
        }
        a.push(UiAction::Send(ShellCommand::Call(CallCommand::Dial {
            number: digits,
        })));
    }
}

/// Centre of a column of keys.
fn key_cx(column: usize) -> f32 {
    LEFT + KEY_PITCH.x * (column as f32 + 0.5)
}

/// A round key with a digit or a sign. One that is off stays, greyed out.
fn key(
    pen: &Pen<'_>,
    cx: f32,
    cy: f32,
    name: &str,
    icon: Option<IconKind>,
    look: Look,
    enabled: bool,
) -> bool {
    let r = around(cx, cy, KEY, KEY);
    let response = pen.hit(r, ("dial-key", name));
    let (mut fill, mut ink) = widgets::colours(look, &pen.p);
    if look == Look::Normal {
        fill = pen.p.raised;
    }
    if !enabled {
        (fill, ink) = (pen.p.raised.gamma_multiply(0.5), pen.p.text_dim);
    }
    pen.fill(r, KEY / 2.0, fill);
    if enabled {
        pen.press(r, KEY / 2.0, &response);
    }
    match icon {
        Some(icon) => pen.icon(icon, cx, cy, 60.0, ink),
        None => pen.text(cx, cy, Align2::CENTER_CENTER, name, DIGIT, ink, KEY),
    }
    enabled && response.clicked()
}

/// A round button of the call with its name below; both take the tap.
fn round_button(
    pen: &Pen<'_>,
    cx: f32,
    cy: f32,
    step: f32,
    label: &str,
    icon: IconKind,
    look: Look,
) -> bool {
    let r = around(cx, cy, KEY, KEY);
    let hit = area(cx - step / 2.0, r.top(), step, KEY + 60.0);
    let response = pen.hit(hit, ("call", label));
    let (fill, ink) = widgets::colours(look, &pen.p);
    let fill = if look == Look::Normal {
        pen.p.raised
    } else {
        fill
    };
    pen.fill(r, KEY / 2.0, fill);
    pen.press(r, KEY / 2.0, &response);
    pen.icon(icon, cx, cy, 60.0, ink);
    let (cy, middle) = (r.bottom() + 32.0, Align2::CENTER_CENTER);
    let (size, room) = (SMALL_TEXT, step - 8.0);
    pen.text(cx, cy, middle, label, size, pen.p.text, room);
    response.clicked()
}

/// Who the call is with and how it stands, in the middle of `side`.
fn draw_party(pen: &Pen<'_>, side: Rect, call: &CallState) {
    let p = &pen.p;
    let mut status = status_word(call.status).to_owned();
    if let Some(time) = running_time(call) {
        status = format!("{status} · {time}");
    }
    if call.audio_in_car == Some(false) {
        status.push_str(" · on phone");
    }
    let colour = if call.status == CallStatus::Active {
        p.ok
    } else {
        p.text
    };
    let (cx, room, middle) = (side.center().x, side.width() - 40.0, Align2::CENTER_CENTER);
    pen.fill(around(cx, 170.0, 170.0, 170.0), 85.0, p.raised);
    pen.icon(IconKind::Artist, cx, 170.0, 90.0, p.text);
    let name = party_name(call.name.as_deref(), call.number.as_deref());
    pen.bold(cx, 316.0, middle, name, TITLE, p.text, room);
    pen.text(cx, 382.0, middle, &status, BODY, colour, room);
    if let Some(held) = &call.held {
        let name = party_name(held.name.as_deref(), held.number.as_deref());
        let text = format!("{name} is on hold");
        pen.text(cx, 434.0, middle, &text, SMALL_TEXT, p.text_dim, room);
    }
}

/// The name of the other side, else the number.
pub(crate) fn party_name<'a>(name: Option<&'a str>, number: Option<&'a str>) -> &'a str {
    name.or(number).unwrap_or("Unknown number")
}

/// How a call stands, in a word or two.
pub(crate) const fn status_word(status: CallStatus) -> &'static str {
    match status {
        CallStatus::Incoming => "Incoming call",
        CallStatus::Dialing => "Calling",
        CallStatus::Alerting => "Ringing",
        CallStatus::Active => "Connected",
        CallStatus::Held => "On hold",
        CallStatus::Idle => "",
    }
}

/// How long the call has been connected.
pub(crate) fn running_time(call: &CallState) -> Option<String> {
    let since = call.active_since_unix_ms?;
    let ms = crate::app::unix_ms().saturating_sub(since);
    Some(format::duration_s(ms as f64 / 1000.0))
}

/// The button that sends `Swap`: with two calls it changes over, with one it holds
/// or resumes it where the phone link can do that.
pub fn hold_label(call: &CallState) -> Option<&'static str> {
    match call.status {
        // A swap would answer the call that waits.
        _ if call.waiting.is_some() => None,
        CallStatus::Active | CallStatus::Held if call.held.is_some() => Some("Swap"),
        CallStatus::Active if call.can_hold => Some("Hold"),
        CallStatus::Held if call.can_hold => Some("Resume"),
        _ => None,
    }
}

/// A `+` may only start a number (the international prefix).
pub fn plus_allowed(digits: &str) -> bool {
    digits.is_empty()
}

/// Whether a contact name matches what is typed in the filter so far (any part of
/// the name, ignoring case). An empty filter matches every name.
pub fn name_matches(name: &str, filter: &str) -> bool {
    let filter = filter.trim();
    filter.is_empty() || name.to_lowercase().contains(&filter.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::WaitingCall;

    #[test]
    fn plus_is_only_a_prefix_and_survives_the_dialled_digits() {
        assert!(plus_allowed(""));
        assert!(!plus_allowed("+"));
        assert!(!plus_allowed("44"));
        assert_eq!(format::phone_digits("+44 20 7946 0000"), "+442079460000");
    }

    #[test]
    fn the_hold_button_is_there_only_when_it_works() {
        use CallStatus::{Active, Dialing, Held, Incoming};
        for (status, can_hold, second, waits, label) in [
            (Active, true, false, false, Some("Hold")),
            (Held, true, false, false, Some("Resume")),
            (Active, false, false, false, None),
            (Held, false, false, false, None),
            (Active, false, true, false, Some("Swap")),
            (Active, false, true, true, None),
            (Dialing, true, true, false, None),
            (Incoming, true, false, false, None),
        ] {
            let call = CallState {
                status,
                can_hold,
                held: second.then(WaitingCall::default),
                waiting: waits.then(WaitingCall::default),
                ..CallState::default()
            };
            assert_eq!(hold_label(&call), label, "{call:?}");
        }
    }

    /// Taps everything the closure draws and returns the call commands that sends.
    fn commands(app: &mut crate::app::ShellApp, dock: bool) -> Vec<CallCommand> {
        let l = app.layout(800, 480);
        let palette = app.palette();
        let draw = |app: &mut crate::app::ShellApp, at| {
            crate::ui::testing::take_targets();
            crate::ui::testing::tap(&l, at, |ui, a| {
                if dock {
                    let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(l.dock_rect()));
                    app.draw_dock(&mut ui, &l, &palette, a);
                } else {
                    app.draw_phone(ui, &l, &palette, a, 0);
                }
            })
        };
        draw(app, pos2(-9.0, -9.0));
        let mut targets = crate::ui::testing::take_targets();
        targets.dedup_by_key(|(rect, _)| *rect);
        let mut sent: Vec<CallCommand> = Vec::new();
        for (rect, _) in targets {
            for action in draw(app, rect.center()) {
                if let UiAction::Send(ShellCommand::Call(command)) = action
                    && !matches!(
                        command,
                        CallCommand::FindContacts { .. } | CallCommand::Dial { .. }
                    )
                    && !sent.contains(&command)
                {
                    sent.push(command);
                }
            }
            app.contact_filter_open = false;
            app.call_keypad = false;
        }
        sent
    }

    #[test]
    fn a_call_has_the_buttons_that_work_in_its_state() {
        use CallCommand::{Answer, HangUp, HangUpAll, SetMuted, Swap};
        let mute = SetMuted { muted: true };
        for (status, held, want) in [
            (CallStatus::Incoming, false, vec![Answer, HangUp]),
            (CallStatus::Dialing, false, vec![HangUp, mute.clone()]),
            (CallStatus::Alerting, false, vec![HangUp, mute.clone()]),
            (CallStatus::Active, false, vec![HangUp, mute.clone()]),
            (CallStatus::Held, false, vec![HangUp, mute.clone()]),
            (
                CallStatus::Active,
                true,
                vec![HangUp, HangUpAll, mute.clone(), Swap],
            ),
        ] {
            let mut app = crate::ui::testing::demo();
            app.state.call.status = status;
            app.state.call.held = held.then(WaitingCall::default);
            assert_eq!(commands(&mut app, false), want, "{status:?}");
        }
    }

    #[test]
    fn the_audio_button_moves_the_call_to_the_other_side() {
        for in_car in [true, false] {
            let mut app = crate::ui::testing::demo();
            app.state.call.status = CallStatus::Active;
            app.state.call.audio_in_car = Some(in_car);
            let sent = commands(&mut app, false);
            assert!(sent.contains(&CallCommand::SetAudio { in_car: !in_car }));
        }
    }

    #[test]
    fn a_call_can_be_ended_from_the_dock_beside_every_other_screen() {
        use CallStatus::{Active, Alerting, Dialing, Held, Idle, Incoming};
        for (status, shown) in [
            (Dialing, true),
            (Alerting, true),
            (Active, true),
            (Held, true),
            // This one has the call card.
            (Incoming, false),
            (Idle, false),
        ] {
            let mut app = crate::ui::testing::demo();
            app.state.call.status = status;
            let want: &[CallCommand] = if shown { &[CallCommand::HangUp] } else { &[] };
            assert_eq!(commands(&mut app, true), want, "{status:?} at home");
            app.state.foreground = Some(carlink_core::AppId::Waze);
            assert_eq!(commands(&mut app, true), want, "{status:?} beside the map");
            app.state.foreground = None;
            app.open(crate::screen::Screen::Phone);
            assert_eq!(commands(&mut app, true), [], "the phone screen has its own");
        }
    }

    #[test]
    fn the_filter_matches_any_part_of_a_name() {
        assert!(name_matches("Ana Souza", ""));
        assert!(name_matches("Ana Souza", "  "));
        assert!(name_matches("Ana Souza", "sou"));
        assert!(name_matches("Ana Souza", "ANA"));
        assert!(!name_matches("Ana Souza", "bob"));
    }

    #[test]
    fn the_filter_keyboard_gets_the_full_content_width() {
        // On the 8 inch panel the keys are at least a touch target wide; in the
        // right-hand pane they were about 38 px.
        let l = Layout::new(800, 480, 0, 12.0, None);
        let content = l.content_rect();
        let geometry = l.search(content);
        assert_eq!(geometry.keyboard.width(), content.width());
        let keys = l.keyboard_keys(
            geometry.keyboard,
            &crate::keyboard::Keyboard::new().rows().concat(),
        );
        let narrowest = keys.iter().map(|(_, r)| r.width()).fold(f32::MAX, f32::min);
        assert!(
            narrowest >= crate::layout::MIN_TOUCH_PX,
            "narrowest key {narrowest}"
        );
        // And there is room for contact rows between the field and the keyboard.
        let room = geometry.keyboard.top() - l.gap - (geometry.field.bottom() + l.gap);
        assert!(room >= l.touch_px * 2.0, "{room}");
    }
}
