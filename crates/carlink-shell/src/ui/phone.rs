//! Phone: keypad dialling (digits, `*`, `#` and a leading `+`), the active-call
//! card with a DTMF keypad, and the contacts list with a name filter.
//!
//! While the name filter is being typed, the keyboard takes the full width of the
//! content area (its keys are then as large as on the search screen) with the
//! field and the matching contacts above it; the dial pad comes back on Done.

use egui::{Align2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{CallState, CallStatus, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::theme::Palette;
use crate::ui::search::row;
use crate::ui::widgets::{self, Look};

const KEYPAD: [[&str; 3]; 4] = [
    ["1", "2", "3"],
    ["4", "5", "6"],
    ["7", "8", "9"],
    ["*", "0", "#"],
];

/// Longest number typed on the dial pad.
const MAX_DIGITS: usize = 24;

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
        let content = l.content_rect();
        let painter = ui.painter().clone();
        let call = self.state.call.clone();
        let in_call = call.status != CallStatus::Idle;
        if !in_call {
            self.call_keypad = false;
        }
        if self.contact_filter_open {
            self.draw_contact_filter(ui, l, p, a, content, in_call, now_ms);
            return;
        }

        // Left: call card when a call exists, else the dial pad.
        let split = content.left() + content.width() * 0.46;
        let left = Rect::from_min_max(content.left_top(), pos2(split - l.gap, content.bottom()));
        let right = Rect::from_min_max(pos2(split + l.gap, content.top()), content.right_bottom());

        if in_call {
            self.draw_call_card(ui, l, p, a, left, &call);
        } else {
            self.draw_dial_pad(ui, l, p, a, left);
        }

        // Right: contacts, with a refresh and a name filter.
        let header = Rect::from_min_size(right.left_top(), vec2(right.width(), l.touch_px));
        widgets::text(
            &painter,
            pos2(header.left(), header.center().y),
            Align2::LEFT_CENTER,
            "Contacts",
            l.title_text * 0.8,
            p.text,
        );
        let refresh = Rect::from_min_size(
            pos2(header.right() - l.touch_px * 2.4, header.top()),
            vec2(l.touch_px * 2.4, header.height()),
        );
        if widgets::button(
            ui,
            refresh,
            "Refresh",
            Some(IconKind::Refresh),
            Look::Normal,
            true,
            p,
            l.body_text * 0.9,
        ) {
            self.search_contacts(a);
        }

        let filter = Rect::from_min_size(
            pos2(right.left(), header.bottom() + l.gap),
            vec2(right.width(), l.touch_px),
        );
        widgets::text_field(
            &painter,
            filter,
            &self.contact_filter,
            "Filter by name",
            p,
            l.body_text,
            false,
        );
        if widgets::hit(ui, filter, "contact-filter").clicked() {
            self.contact_filter_open = true;
            self.keyboard = crate::keyboard::Keyboard::new();
            self.repeat.release();
            self.list_offset = 0;
        }

        let list_top = filter.bottom() + l.gap;
        let row_h = l.touch_px * 1.0;
        let pager_h = l.touch_px;
        let list_bottom = right.bottom() - pager_h - l.gap;
        let capacity = (((list_bottom - list_top) / row_h).floor().max(1.0)) as usize;
        let contacts = self.state.contacts.clone();
        if contacts.is_empty() {
            widgets::paragraph(
                &painter,
                Rect::from_min_size(
                    pos2(right.left(), list_top),
                    vec2(right.width(), row_h * 2.0),
                ),
                "No contacts yet. Connect a phone with Bluetooth, then refresh.",
                l.body_text,
                p.text_dim,
            );
        }
        let range = widgets::window(self.list_offset, contacts.len(), capacity);
        for (slot, index) in range.clone().enumerate() {
            let contact = &contacts[index];
            let rect = Rect::from_min_size(
                pos2(right.left(), list_top + row_h * slot as f32),
                vec2(right.width(), row_h - l.gap),
            );
            let number = contact.numbers.first().map(|n| n.number.clone());
            if row(
                ui,
                &painter,
                p,
                l,
                rect,
                &contact.name,
                number.as_deref(),
                index,
            ) && let Some(number) = number
            {
                self.dial(number, a);
            }
        }
        let pager_rect = Rect::from_min_size(
            pos2(right.left(), right.bottom() - pager_h),
            vec2(right.width(), pager_h),
        );
        widgets::pager(
            ui,
            pager_rect,
            &mut self.list_offset,
            contacts.len(),
            capacity,
            p,
            l.body_text,
        );
    }

    /// The name filter with its keyboard, over the whole content area: the field
    /// (with Done, and End while a call is up) at the top, the contacts that match
    /// what is typed so far, and the full-width keyboard at the bottom. Done or Go
    /// asks the daemon for the filtered list and returns to the dial pad.
    #[allow(clippy::too_many_arguments)]
    fn draw_contact_filter(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        content: Rect,
        in_call: bool,
        now_ms: u64,
    ) {
        let painter = ui.painter().clone();
        let geometry = l.search(content);
        let button_w = l.touch_px * 1.6;
        let mut field = geometry.field;
        let done = Rect::from_min_max(pos2(field.right() - button_w, field.top()), field.max);
        field.max.x = done.left() - l.gap;
        let end = in_call.then(|| {
            let rect = Rect::from_min_max(pos2(field.right() - button_w, field.top()), field.max);
            field.max.x = rect.left() - l.gap;
            rect
        });
        // During a call the microphone belongs to the call.
        if !in_call {
            let filter = self.contact_filter.clone();
            self.draw_mic(ui, l, p, &mut field, Target::Contacts, &filter, now_ms);
        }
        widgets::text_field(
            &painter,
            field,
            &self.contact_filter,
            "Filter contacts by name",
            p,
            l.body_text * 1.1,
            true,
        );
        let mut close = widgets::button(
            ui,
            done,
            "Done",
            None,
            Look::Primary,
            true,
            p,
            l.body_text * 0.9,
        );
        if let Some(end) = end
            && widgets::button(
                ui,
                end,
                "Hang up",
                None,
                Look::Danger,
                true,
                p,
                l.body_text * 0.9,
            )
        {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::HangUp)));
        }

        // The contacts already on screen, narrowed as the name is typed.
        let list = Rect::from_min_max(
            pos2(content.left(), field.bottom() + l.gap),
            pos2(content.right(), geometry.keyboard.top() - l.gap),
        );
        let row_h = l.touch_px;
        let capacity = (list.height().max(0.0) / row_h).floor() as usize;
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
            let rect = Rect::from_min_size(
                pos2(list.left(), list.top() + row_h * slot as f32),
                vec2(list.width(), row_h - l.gap),
            );
            let number = contact.numbers.first().map(|n| n.number.clone());
            if row(
                ui,
                &painter,
                p,
                l,
                rect,
                &contact.name,
                number.as_deref(),
                *index,
            ) && let Some(number) = number
            {
                self.dial(number, a);
                close = true;
            }
        }

        let mut text = self.contact_filter.clone();
        let out = widgets::gated_keyboard(
            ui,
            geometry.keyboard,
            l,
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

    /// The card for a call in progress or ringing: who, how it stands, and the call
    /// buttons. A call that waits meanwhile has its own card, drawn over every
    /// screen (`ui::overlay`).
    fn draw_call_card(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        left: Rect,
        call: &CallState,
    ) {
        let bottom = Rect::from_min_max(pos2(left.left(), left.bottom() - l.touch_px), left.max);
        if call.status == CallStatus::Incoming {
            let places = columns(bottom, 2, l.gap);
            for (rect, label, icon, look, command) in [
                (
                    places[0],
                    "Answer",
                    IconKind::Phone,
                    Look::Ok,
                    CallCommand::Answer,
                ),
                (
                    places[1],
                    "Decline",
                    IconKind::HangUp,
                    Look::Danger,
                    CallCommand::HangUp,
                ),
            ] {
                if widgets::button(ui, rect, label, Some(icon), look, true, p, l.body_text) {
                    a.push(UiAction::Send(ShellCommand::Call(command)));
                }
            }
            let area = Rect::from_min_max(left.min, pos2(left.right(), bottom.top() - l.gap));
            draw_party(ui, l, p, area, call);
            return;
        }

        // Hang up, and End all when a second call is on hold behind this one.
        let two = call.held.is_some();
        let ends = [
            ("Hang up", Some(IconKind::HangUp), CallCommand::HangUp),
            ("End all", None, CallCommand::HangUpAll),
        ];
        let count = if two { 2 } else { 1 };
        for (rect, (label, icon, command)) in columns(bottom, count, l.gap).into_iter().zip(ends) {
            if widgets::button(ui, rect, label, icon, Look::Danger, true, p, l.body_text) {
                a.push(UiAction::Send(ShellCommand::Call(command)));
            }
        }

        // Only what works now has a button: tones need a connected call, and not
        // every phone link can hold a single one.
        let tones = call.status == CallStatus::Active;
        self.call_keypad &= tones;
        // The open keypad needs the room of the others.
        let keypad = self.call_keypad;
        let hold = hold_label(call).filter(|_| !keypad);
        let row = bottom.translate(vec2(0.0, -(l.touch_px + l.gap)));
        let audio = call.audio_in_car.filter(|_| tones && !keypad);
        let count =
            1 + usize::from(tones) + usize::from(hold.is_some()) + usize::from(audio.is_some());
        // Four are two rows of two, so that each stays easy to hit.
        let above = row.translate(vec2(0.0, -(l.touch_px + l.gap)));
        let (top, places) = if count > 3 {
            let mut places = columns(above, 2, l.gap);
            places.extend(columns(row, count - 2, l.gap));
            (above.top(), places)
        } else {
            (row.top(), columns(row, count, l.gap))
        };
        let mut places = places.into_iter();
        let mut next = || places.next().unwrap_or(row);
        let toggle = |on| if on { Look::Selected } else { Look::Normal };
        let size = l.body_text * 0.9;

        // Mute follows the daemon's state, so it stays right after a reconnect.
        let muted = call.muted;
        let label = if muted { "Unmute" } else { "Mute" };
        let icon = (count != 3).then_some(IconKind::Mic);
        if widgets::button(ui, next(), label, icon, toggle(muted), true, p, size) {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::SetMuted {
                muted: !muted,
            })));
        }
        if tones {
            let look = toggle(self.call_keypad);
            if widgets::button(ui, next(), "Keypad", None, look, true, p, size) {
                self.call_keypad = !self.call_keypad;
            }
        }
        if let Some(label) = hold
            && widgets::button(ui, next(), label, None, Look::Normal, true, p, size)
        {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::Swap)));
        }
        // Says where the sound goes when tapped.
        if let Some(in_car) = audio {
            let label = if in_car { "To phone" } else { "To car" };
            if widgets::button(ui, next(), label, None, Look::Normal, true, p, size) {
                a.push(UiAction::Send(ShellCommand::Call(CallCommand::SetAudio {
                    in_car: !in_car,
                })));
            }
        }

        let area = Rect::from_min_max(left.min, pos2(left.right(), top - l.gap));
        if !self.call_keypad {
            draw_party(ui, l, p, area, call);
            return;
        }
        let words = Rect::from_min_size(left.min, vec2(left.width(), l.title_text * 2.2));
        draw_party(ui, l, p, words, call);
        let keys = Rect::from_min_max(pos2(area.left(), words.bottom() + l.gap), area.max);
        if keys.height() > l.touch_px {
            self.draw_keys(ui, l, p, a, keys, true);
        }
    }

    /// Dial pad: the number field, the keys, and Call.
    fn draw_dial_pad(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        area: Rect,
    ) {
        let painter = ui.painter().clone();
        let display = Rect::from_min_size(area.left_top(), vec2(area.width(), l.touch_px));
        widgets::text_field(
            &painter,
            display,
            &self.phone_digits,
            "Enter a number",
            p,
            l.title_text * 0.7,
            true,
        );
        let key_top = display.bottom() + l.gap;
        let action_h = l.touch_px;
        let grid_h = area.bottom() - action_h - l.gap - key_top;
        let key_w = (area.width() - l.gap * 2.0) / 3.0;
        let grid = Rect::from_min_size(pos2(area.left(), key_top), vec2(area.width(), grid_h));
        self.draw_keys(ui, l, p, a, grid, false);

        // Under the keys, in their three columns: plus, Call, backspace. The plus is
        // the international prefix, so it is offered only as the first character.
        let action_y = area.bottom() - action_h;
        let column = |c: f32| {
            Rect::from_min_size(
                pos2(area.left() + (key_w + l.gap) * c, action_y),
                vec2(key_w, action_h),
            )
        };
        if widgets::button(
            ui,
            column(0.0),
            "+",
            None,
            Look::Normal,
            plus_allowed(&self.phone_digits),
            p,
            l.title_text * 0.8,
        ) && plus_allowed(&self.phone_digits)
        {
            self.phone_digits.push('+');
        }
        let back = column(2.0);
        if widgets::button(
            ui,
            back,
            "",
            Some(IconKind::Backspace),
            Look::Ghost,
            !self.phone_digits.is_empty(),
            p,
            l.body_text,
        ) {
            self.phone_digits.pop();
        }
        let call_rect = column(1.0);
        let digits = self.phone_digits.clone();
        let can_dial = format::phone_digits(&digits).len() >= 3;
        if widgets::button(
            ui,
            call_rect,
            "Call",
            Some(IconKind::Phone),
            Look::Ok,
            can_dial,
            p,
            l.body_text,
        ) {
            self.dial(digits, a);
        }
    }

    /// The 4 x 3 key grid inside `area`. On the dial pad a key adds a digit; during a
    /// call (`dtmf`) a key sends the tone.
    fn draw_keys(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        area: Rect,
        dtmf: bool,
    ) {
        let key_h = (area.height() - l.gap * 3.0) / 4.0;
        let key_w = (area.width() - l.gap * 2.0) / 3.0;
        for (r, row_keys) in KEYPAD.iter().enumerate() {
            for (c, key) in row_keys.iter().enumerate() {
                let rect = Rect::from_min_size(
                    pos2(
                        area.left() + (key_w + l.gap) * c as f32,
                        area.top() + (key_h + l.gap) * r as f32,
                    ),
                    vec2(key_w, key_h),
                );
                if widgets::button(
                    ui,
                    rect,
                    key,
                    None,
                    Look::Normal,
                    true,
                    p,
                    l.title_text * 0.8,
                ) {
                    if dtmf {
                        a.push(UiAction::Send(ShellCommand::Call(CallCommand::Dtmf {
                            digits: (*key).to_owned(),
                        })));
                    } else if self.phone_digits.chars().count() < MAX_DIGITS {
                        self.phone_digits.push_str(key);
                    }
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

/// `count` places of equal width beside each other in `row`.
fn columns(row: Rect, count: usize, gap: f32) -> Vec<Rect> {
    let count = count.max(1);
    let width = (row.width() - gap * (count as f32 - 1.0)) / count as f32;
    (0..count)
        .map(|i| {
            let left = row.left() + (width + gap) * i as f32;
            Rect::from_min_size(pos2(left, row.top()), vec2(width, row.height()))
        })
        .collect()
}

/// Who the call is with and how it stands, in the middle of `area`, with a picture
/// where there is room for one.
fn draw_party(ui: &Ui, l: &Layout, p: &Palette, area: Rect, call: &CallState) {
    let painter = ui.painter();
    let mut status = status_word(call.status).to_owned();
    if let Some(time) = running_time(call) {
        status = format!("{status} · {time}");
    }
    if call.audio_in_car == Some(false) {
        status.push_str(" · on phone");
    }
    let held = call.held.as_ref().map(|held| {
        let name = party_name(held.name.as_deref(), held.number.as_deref());
        format!("{name} is on hold")
    });
    let colour = if call.status == CallStatus::Active {
        p.ok
    } else {
        p.text
    };
    let mut lines = vec![
        (
            party_name(call.name.as_deref(), call.number.as_deref()),
            l.title_text,
            p.text,
        ),
        (status.as_str(), l.body_text, colour),
    ];
    if let Some(held) = &held {
        lines.push((held, l.body_text * 0.9, p.text_dim));
    }
    let mut height: f32 = lines.iter().map(|(_, size, _)| size * 1.3).sum();
    let side = l.touch_px * 1.6;
    let picture = area.height() > height + side + l.gap * 2.0;
    if picture {
        height += side + l.gap * 2.0;
    }
    let mut y = area.center().y - height / 2.0;
    if picture {
        let at = pos2(area.center().x, y + side / 2.0);
        painter.circle_filled(at, side / 2.0, p.surface);
        let icon = Rect::from_center_size(at, vec2(side, side) * 0.5);
        crate::icons::paint(painter, IconKind::Artist, icon, p.text);
        y += side + l.gap * 2.0;
    }
    for (text, size, colour) in lines {
        widgets::text(
            painter,
            pos2(area.center().x, y),
            Align2::CENTER_TOP,
            &widgets::fit_text(painter, text, size, area.width()),
            size,
            colour,
        );
        y += size * 1.3;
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
