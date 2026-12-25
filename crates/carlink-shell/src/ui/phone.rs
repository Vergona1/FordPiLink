//! Phone: keypad dialling (digits, `*`, `#` and a leading `+`), the active-call
//! card with a DTMF keypad, and the contacts list with a name filter.
//!
//! Calls ([`super::calls`]), contacts and keypad are tabs, as in CarPlay; a call takes
//! the whole screen.
//! While the name filter is being typed, the keyboard takes the full width with the
//! field and the matching contacts above it.

use egui::{Align2, FontId, Rect, Ui, Vec2, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{CallState, CallStatus, Contact, ContactsRead, PhoneNumber, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::grid::{EDGE, Pen, area, around, letters};
use crate::screen::{PhoneTab, Screen};
use crate::sizes::phone::{ANSWER, DIGIT, KEY, LEFT, ROW};
use crate::sizes::search::{FIELD_HEIGHT, ROW as FILTER_ROW};
use crate::sizes::{CONTROL, HERO, SMALL_TEXT, TOUCH_GAP, frame};
use crate::theme::Palette;
use crate::ui::calls;
use crate::ui::roll::{Frame, List, TOP_BAR};
use crate::ui::search::rows::{self, Columns, Row, Wait};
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
const KEYS_TOP: f32 = frame::TOP + KEY / 2.0;
const CALL_KEYS_TOP: f32 = 216.0;
/// Where the keys end.
const KEYS_RIGHT: f32 = LEFT + KEY_PITCH.x * 2.0 + KEY;
/// Top of the contacts, below the field.
const CONTACTS_TOP: f32 = frame::TOP + FIELD_HEIGHT + frame::GROUP_GAP;
/// Height of the name of a call on one line and on two.
const NAME_CY: f32 = 316.0;
const LONG_NAME_CY: [f32; 2] = [302.0, 360.0];
/// Height of the buttons of a call, and the distance between them at most.
const CALL_CY: f32 = 620.0;
const CALL_STEP: f32 = 230.0;
/// While there are no contacts, the phone is asked again after this time, ms.
const ASK_AGAIN_MS: u64 = 15_000;
/// Contacts older than this are asked for again, ms.
const CONTACTS_OLD_MS: u64 = 5 * 60_000;
/// A page that was not drawn for this long was closed, ms.
const CLOSED_MS: u64 = 2_500;

/// The contacts page's memory, from picture to picture.
#[derive(Debug, Clone, Copy, Default)]
struct ContactsPage {
    /// The newest request, and when it was seen.
    asked: Option<u64>,
    asked_ms: u64,
    /// Since when there has been nothing to show.
    empty_ms: u64,
    drawn_ms: Option<u64>,
}

/// Why there are no contacts, when the last read of them says so.
fn contacts_trouble(read: ContactsRead) -> Option<&'static str> {
    Some(match read {
        ContactsRead::NotYet | ContactsRead::Read => return None,
        ContactsRead::Empty => "Your phone sent no contacts.",
        ContactsRead::Refused | ContactsRead::SwitchOff => {
            "Your phone does not share its contacts with the car."
        }
        ContactsRead::LinkTaken => "Your phone turned down the request for its contacts.",
        ContactsRead::Timeout => "Your phone did not answer in time.",
        ContactsRead::NotReady | ContactsRead::Failed => "Your contacts could not be read.",
    })
}

impl ContactsPage {
    /// Takes in what happened since the last picture. `true` when the contacts have
    /// to be asked for: nobody has to tap for the newest ones.
    fn watch(&mut self, asked: Option<u64>, empty: bool, connected: bool, now_ms: u64) -> bool {
        let drawn = self.drawn_ms.replace(now_ms);
        let opened = drawn.is_none_or(|at| now_ms.saturating_sub(at) > CLOSED_MS);
        if opened || asked != self.asked {
            (self.asked, self.asked_ms) = (asked, now_ms);
        }
        if opened || !empty || !connected {
            self.empty_ms = now_ms;
        }
        let wait = if empty { ASK_AGAIN_MS } else { CONTACTS_OLD_MS };
        connected && now_ms.saturating_sub(self.asked_ms) >= wait
    }
}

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
            if self.contact_shown.take().is_some() {
                self.list = List::at(self.contacts_at);
            }
            return self.draw_call(pen, a, &call);
        }
        if let Some(call) = self.guard.dialled() {
            // The phone has not said yet that it calls.
            let side = area(LEFT, 0.0, rows::right(&pen.g) - LEFT, pen.g.height);
            return draw_party(pen, side, call);
        }
        if let Some(contact) = self.contact_shown.clone() {
            return self.draw_numbers(pen, a, &contact);
        }
        // Every tab has its place, also without a call: nothing moves under a finger.
        let tabs = [PhoneTab::Calls, PhoneTab::Contacts, PhoneTab::Keypad];
        let names = ["Calls", "Contacts", "Keypad"];
        let chosen = tabs.iter().position(|tab| *tab == self.stack.phone);
        let width = TAB_WIDTH * tabs.len() as f32;
        let motion = &mut self.motion;
        if let Some(tapped) = widgets::tabs(pen, motion, "phone", &names, chosen, width) {
            self.stack.phone = tabs[tapped];
            self.list = List::default();
        }
        match self.stack.phone {
            PhoneTab::Contacts => self.draw_contacts(pen, a, now_ms),
            PhoneTab::Calls => self.draw_calls(pen, a, now_ms),
            PhoneTab::Keypad => self.draw_dial_pad(pen, a),
        }
    }

    /// The phone book, with a field for a name.
    fn draw_contacts(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, now_ms: u64) {
        let (p, ctx) = (&pen.p, pen.ui.ctx());
        // Taken and put back: a whole phone book is not copied for every picture.
        let contacts = std::mem::take(&mut self.state.contacts);
        let connected = self.state.call.phone_connected;
        let memory = egui::Id::unique("contacts-page");
        let known = ctx.data(|d| d.get_temp::<ContactsPage>(memory));
        let mut page = known.unwrap_or_default();
        let asked = self.state.expected.contacts;
        if page.watch(asked, contacts.is_empty(), connected, now_ms) {
            page.asked_ms = now_ms;
            self.search_contacts(a);
        }

        let end = rows::right(&pen.g);
        let field = area(LEFT, frame::TOP, end - LEFT, FIELD_HEIGHT);
        let response = pen.hit(field, "contact-filter");
        let (rect, size) = (pen.g.rect(field), pen.g.text(CONTROL));
        let (typed, hint) = (&self.contact_filter, "Find a name");
        widgets::text_field(&pen.painter, rect, typed, hint, p, size, false);
        pen.press(field, 20.0, &response);
        if response.clicked() {
            self.contact_filter_open = true;
            if !self.contact_filter.trim().is_empty() {
                // The list has only what was found last; other names are typed now.
                self.ask_for_contacts(String::new(), a);
            }
            self.keyboard = crate::keyboard::Keyboard::new();
            self.repeat.release();
            self.list = List::default();
        }

        if contacts.is_empty() {
            self.draw_no_contacts(pen, a, &mut page, connected, now_ms);
        }
        ctx.data_mut(|d| d.insert_temp(memory, page));
        let count = contacts.len();
        let frame = Frame::down(pen, LEFT, field.bottom() + EDGE, CONTACTS_TOP);
        let frame = frame.of(ROW, count.div_ceil(2));
        let list = self.roll_list(pen, frame, None);
        let ink = &pen.clipped(list.seen);
        let columns = Columns::new(ink, list.first(), ROW, count, frame.is_long());
        for index in list.shown_pairs(count) {
            let row = columns.row(index).lying(&list);
            if draw_contact(ink, row, &contacts[index], index) {
                self.choose_contact(&contacts[index], a);
            }
        }
        self.state.contacts = contacts;
    }

    /// Calls a contact with one number; one with more has a list to pick from.
    fn choose_contact(&mut self, contact: &Contact, a: &mut Vec<UiAction>) {
        match numbers_of(contact)[..] {
            [] => {}
            [number] => self.dial(number.number.clone(), a),
            _ => {
                self.contact_shown = Some(contact.clone());
                self.contacts_at = self.list.y();
                self.list = List::default();
            }
        }
    }

    /// The numbers of one contact, a row for each.
    fn draw_numbers(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, contact: &Contact) {
        if pen.back_circle() {
            a.push(UiAction::Back);
        }
        pen.title(&contact.name, true, rows::right(&pen.g));
        let numbers = numbers_of(contact);
        let count = numbers.len();
        let frame = Frame::down(pen, LEFT, TOP_BAR, frame::TOP).of(ROW, count.div_ceil(2));
        let list = self.roll_list(pen, frame, None);
        let ink = &pen.clipped(list.seen);
        let columns = Columns::new(ink, list.first(), ROW, count, frame.is_long());
        for index in list.shown_pairs(count) {
            let number = numbers[index];
            let shown = format::phone_number(&number.number);
            let label = first_large(&number.label);
            let (title, below) = if label.is_empty() {
                (&shown, None)
            } else {
                (&label, Some(shown.as_str()))
            };
            let (row, colour) = (columns.row(index).lying(&list), pen.p.text);
            if row.draw(ink, title, below, colour, None, ("number", index)) {
                self.dial(number.number.clone(), a);
            }
        }
    }

    /// The phone book without a name: one sentence why, and what helps.
    fn draw_no_contacts(
        &mut self,
        pen: &Pen<'_>,
        a: &mut Vec<UiAction>,
        page: &mut ContactsPage,
        connected: bool,
        now_ms: u64,
    ) {
        let (top, width) = (CONTACTS_TOP, rows::right(&pen.g) - LEFT);
        let notice = |text, button| rows::notice(pen, LEFT, top, width, text, button);
        if !connected {
            let text = "Connect your phone to see its contacts.";
            if notice(text, Some("Connect a phone")) {
                a.push(UiAction::Open(Screen::Bluetooth));
            }
            return;
        }
        // With an answer there is nothing to wait for.
        if self.state.no_contacts {
            if !self.contact_filter.trim().is_empty() {
                if notice("No contact has this name.", Some("Show all contacts")) {
                    self.contact_filter.clear();
                    self.state.no_contacts = false;
                    page.empty_ms = now_ms;
                    self.search_contacts(a);
                }
                return;
            }
            if let Some(why) = contacts_trouble(self.state.call.contacts) {
                if notice(why, Some("Show the iPhone")) {
                    a.push(UiAction::Open(Screen::Bluetooth));
                }
                return;
            }
        }
        match Wait::follow(pen.ui.ctx(), now_ms.saturating_sub(page.empty_ms)) {
            Wait::Nothing => {}
            Wait::Shapes => rows::row_shapes(pen, top),
            Wait::Words => {
                notice("Waiting for the contacts of your phone.", None);
            }
            Wait::Button => {
                let text = "Your phone has not sent its contacts yet.";
                if notice(text, Some("Try again")) {
                    page.empty_ms = now_ms;
                    self.search_contacts(a);
                }
            }
        }
    }

    /// The name filter with its keyboard: the field (with End while a call is up) at
    /// the top, the contacts that match what is typed so far, and the keyboard at the
    /// bottom. Done on it asks the daemon for the filtered list.
    fn draw_contact_filter(
        &mut self,
        pen: &Pen<'_>,
        l: &Layout,
        a: &mut Vec<UiAction>,
        in_call: bool,
        now_ms: u64,
    ) {
        let p = &pen.p;
        let geometry = rows::field_screen(l);
        let mut field = pen.g.back(geometry.field);
        let mut button = |label, look, width: f32| {
            let r = area(field.right() - width, field.top(), width, field.height());
            field.max.x = r.left() - TOUCH_GAP;
            pen.button(r, label, None, look, true)
        };
        // Without the keyboard its key is not there either.
        let keys = self.state.gates.keyboard_allowed;
        let mut close = !keys && button("Done", Look::Primary, 180.0);
        if in_call && button("End call", Look::Danger, 230.0) {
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
            pos2(field.left(), (field.bottom() + EDGE).max(frame::TOP)),
            pos2(keyboard.right(), keyboard.top() - EDGE),
        );
        // Taken and put back: a whole phone book is not copied for every picture.
        let contacts = std::mem::take(&mut self.state.contacts);
        let matches: Vec<usize> = (0..contacts.len())
            .filter(|i| name_matches(&contacts[*i].name, &self.contact_filter))
            .collect();
        let count = matches.len();
        let (list, arrows) = rows::beside_arrows(pen, list, FILTER_ROW, count);
        let rolled = self.roll_list(pen, Frame::within(list).of(FILTER_ROW, count), arrows);
        let ink = &pen.clipped(rolled.seen);
        let high = FILTER_ROW * count as f32;
        let card = rows::card(ink, list.left(), rolled.first(), list.width(), high);
        for slot in rolled.shown() {
            let row = Row::of(card, FILTER_ROW, slot, count).lying(&rolled);
            let contact = &contacts[matches[slot]];
            if draw_contact(ink, row, contact, matches[slot]) {
                self.choose_contact(contact, a);
                close = true;
            }
        }
        self.state.contacts = contacts;

        let mut text = self.contact_filter.clone();
        self.keyboard.confirm = "Done";
        let out = widgets::gated_keyboard(
            pen.ui,
            geometry.keyboard,
            &letters(l),
            p,
            keys,
            &mut self.keyboard,
            &mut self.repeat,
            &mut text,
            now_ms,
        );
        if out.edited {
            self.list = List::default();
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
        // The card of a call that waits lies where the first keys are.
        let keys = tones && call.waiting.is_none();
        let open = self.call_keypad && keys;
        // The keys take the left half, and the rest moves over.
        let left = if open { KEYS_RIGHT + TOUCH_GAP } else { LEFT };
        let side = area(left, 0.0, rows::right(&pen.g) - left, pen.g.height);
        let command = |command| UiAction::Send(ShellCommand::Call(command));

        if call.status == CallStatus::Incoming {
            let (cx, cy, size) = (side.center().x, CALL_CY, ANSWER);
            // One answer is enough, however long the phone takes.
            let waits = !self.guard.answered(self.motion.now());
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
                if pen.button(r, label, Some(icon), look, waits) {
                    a.push(command(answer));
                }
            }
            return draw_party(pen, side, call);
        }

        // From the left: mute, keypad, hold, sound, and red at the end.
        let muted = call.muted;
        // Nobody hears a call on hold, and only the phone can go on with this one.
        let mute = !held_on_phone(call);
        // The buttons have just come under the finger, or moved. Only ending is never
        // wrong.
        let settled = !self.guard.call_is_new(self.motion.now());
        let hold = hold_label(call).filter(|_| !open);
        let audio = call.audio_in_car.filter(|_| tones && !open);
        let two = call.held.is_some();
        let count = 1
            + usize::from(mute)
            + usize::from(keys)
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
        if round(end, "End call", IconKind::HangUp, Look::Danger) {
            a.push(command(CallCommand::HangUp));
        }
        if two && round(last, "End all", IconKind::Close, Look::Danger) {
            a.push(command(CallCommand::HangUpAll));
        }
        // Mute follows the daemon's state, so it stays right after a reconnect.
        let label = if muted { "Unmute" } else { "Mute" };
        if mute && round(0, label, IconKind::Mic, toggle(muted)) && settled {
            a.push(command(CallCommand::SetMuted { muted: !muted }));
        }
        let mut next = 1;
        let mut place_next = || {
            next += 1;
            next - 1
        };
        let mut keypad = self.call_keypad;
        if keys {
            let look = toggle(keypad);
            if round(place_next(), "Keypad", IconKind::Keyboard, look) && settled {
                keypad = !keypad;
            }
        }
        if let Some((label, icon)) = hold
            && round(place_next(), label, icon, Look::Normal)
            && settled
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
            if round(place_next(), label, icon, Look::Normal) && settled {
                a.push(command(CallCommand::SetAudio { in_car: !in_car }));
            }
        }
        if open {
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
        let room = rows::right(&pen.g) - left;
        let (cx, middle) = (left + room / 2.0, Align2::CENTER_CENTER);
        let cy = KEYS_TOP + KEY_PITCH.y;
        if digits.is_empty() {
            let text = "Enter a number";
            pen.text(cx, cy, middle, text, CONTROL, p.text_dim, room);
        } else {
            // The last digits stay in sight.
            let whole = format::phone_number(&digits);
            let mut shown = whole.as_str();
            while pen.width_bold(shown, DIGIT) > room && shown.len() > 1 {
                let mut rest = shown.chars();
                rest.next();
                shown = rest.as_str();
            }
            pen.bold(cx, cy, middle, shown, DIGIT, p.text, room + 2.0);
            if let Some(contact) = contact_of(&self.state.contacts, &digits) {
                let cy = cy + 64.0;
                pen.text(cx, cy, middle, &contact.name, CONTROL, p.text_dim, room);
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
        self.ask_for_contacts(self.contact_filter.trim().to_owned(), a);
    }

    fn ask_for_contacts(&mut self, query: String, a: &mut Vec<UiAction>) {
        let request_id = self.request_id();
        let find = CallCommand::FindContacts { request_id, query };
        a.push(UiAction::Send(ShellCommand::Call(find)));
    }

    /// Hides the filter keyboard and asks for the filtered list.
    fn close_contact_filter(&mut self, a: &mut Vec<UiAction>) {
        self.contact_filter_open = false;
        self.list = List::default();
        self.contacts_at = 0.0;
        self.repeat.release();
        self.state.no_contacts = false;
        self.search_contacts(a);
    }

    /// Dials a number as it is. The daemon cleans it: what was left out here, as a
    /// pause or a letter, would make another number of it.
    ///
    /// Nobody is called while the page has only just taken the place of a call, or
    /// while the phone still works on the last number.
    pub(super) fn dial(&mut self, number: String, a: &mut Vec<UiAction>) {
        let now_ms = self.motion.now();
        if format::phone_digits(&number).is_empty() || !self.guard.may_dial(now_ms) {
            return;
        }
        let name = self.name_of(&number);
        self.guard
            .note_dialled(&number, name, self.state.dial_failures, now_ms);
        a.push(UiAction::Send(ShellCommand::Call(CallCommand::Dial {
            number,
        })));
    }
}

impl ShellApp {
    /// Who has this number, as far as it is known here.
    fn name_of(&self, number: &str) -> Option<String> {
        let lists = &self.state.phone_lists;
        let known = contact_of(&self.state.contacts, number);
        let known = known.or_else(|| contact_of(&lists.favourites, number));
        known.map(|c| c.name.clone()).or_else(|| {
            let calls = self.state.calls();
            let call = calls.iter().find(|c| c.number.as_deref() == Some(number));
            call.and_then(|c| c.name.clone())
        })
    }
}

/// A single call on hold that only the phone can go on with.
fn held_on_phone(call: &CallState) -> bool {
    call.status == CallStatus::Held && call.held.is_none() && !call.can_hold
}

/// Centre of a column of keys.
fn key_cx(column: usize) -> f32 {
    LEFT + KEY / 2.0 + KEY_PITCH.x * column as f32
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
        pen.press_on(r, KEY / 2.0, &response, fill);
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
    pen.press_on(r, KEY / 2.0, &response, fill);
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
    let (cx, room, middle) = (side.center().x, side.width() - 40.0, Align2::CENTER_CENTER);
    // The card of a call that waits lies there.
    if call.waiting.is_none() {
        pen.fill(around(cx, 170.0, 170.0, 170.0), 85.0, p.raised);
        let letters = call.name.as_deref().map(calls::initials);
        match letters.filter(|letters| !letters.is_empty()) {
            Some(letters) => pen.bold(cx, 170.0, middle, &letters, HERO, p.text, 150.0),
            None => pen.icon(IconKind::Artist, cx, 170.0, 90.0, p.text),
        }
    }
    let name = who(
        call.name.as_deref(),
        call.number.as_deref(),
        "Unknown number",
    );
    let two = rows::hero(pen, cx, NAME_CY, LONG_NAME_CY, &name, room);
    let cy = if two { 418.0 } else { 382.0 };
    let font = FontId::proportional(pen.g.text(SMALL_TEXT));
    if widgets::figures_width(&pen.painter, &status, &font) <= pen.g.px(room) {
        pen.figures(cx, cy, middle, &status, SMALL_TEXT, p.text);
    } else {
        pen.text(cx, cy, middle, &status, SMALL_TEXT, p.text, room);
    }
    if let Some(held) = &call.held {
        let (name, number) = (held.name.as_deref(), held.number.as_deref());
        let text = format!("{} is on hold", who(name, number, "Unknown number"));
        pen.text(cx, cy + 50.0, middle, &text, SMALL_TEXT, p.text_dim, room);
    } else if held_on_phone(call) {
        let text = "Resume it on your iPhone";
        pen.text(cx, cy + 50.0, middle, text, SMALL_TEXT, p.text, room);
    }
}

/// The name of the other side, else the number in the form one reads it.
pub(super) fn who(name: Option<&str>, number: Option<&str>, nobody: &str) -> String {
    let some = |text: &str| !text.trim().is_empty();
    match (name.filter(|n| some(n)), number.filter(|n| some(n))) {
        (Some(name), _) => name.to_owned(),
        (None, Some(number)) => format::phone_number(number),
        (None, None) => nobody.to_owned(),
    }
}

/// The contact with this number, with or without the code of the country.
pub(super) fn contact_of<'c>(contacts: &'c [Contact], number: &str) -> Option<&'c Contact> {
    let plain = |number: &str| format::phone_digits(&format::phone_number(number));
    let wanted = plain(number);
    contacts
        .iter()
        .find(|c| !wanted.is_empty() && c.numbers.iter().any(|n| plain(&n.number) == wanted))
}

/// The numbers of a contact that can be called, each once.
pub(super) fn numbers_of(contact: &Contact) -> Vec<&PhoneNumber> {
    let mut seen = Vec::new();
    let mut numbers = Vec::new();
    for number in &contact.numbers {
        let digits = format::phone_digits(&format::phone_number(&number.number));
        if !digits.is_empty() && !seen.contains(&digits) {
            seen.push(digits);
            numbers.push(number);
        }
    }
    numbers
}

/// Which phones a contact has: "Mobile", or "Mobile and 1 more".
fn phones(numbers: &[&PhoneNumber]) -> Option<String> {
    let label = first_large(&numbers.first()?.label);
    Some(match numbers.len() - 1 {
        0 => label,
        _ if label.is_empty() => format!("{} numbers", numbers.len()),
        more => format!("{label} and {more} more"),
    })
}

/// A contact: the name, and which phones it has. The number stands there only for
/// one without a name.
fn draw_contact(pen: &Pen<'_>, row: Row, contact: &Contact, index: usize) -> bool {
    let numbers = numbers_of(contact);
    let number = numbers.first();
    let digits = number.map(|n| n.number.as_str());
    let title = who(Some(&contact.name), digits, "No name");
    let label = phones(&numbers);
    let (label, ink) = (label.as_deref(), pen.p.text);
    if number.is_none() {
        row.show(pen, &title, Some("No number"), ink, None);
        return false;
    }
    row.draw(pen, &title, label, ink, None, ("row", index, &contact.name))
}

/// `"mobile"` as `"Mobile"`.
pub(super) fn first_large(word: &str) -> String {
    let mut chars = word.trim().chars();
    let first = chars.next().map(char::to_uppercase);
    first.into_iter().flatten().chain(chars).collect()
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
/// or resumes it where the phone link can do that. With the sign of what it does.
pub fn hold_label(call: &CallState) -> Option<(&'static str, IconKind)> {
    match call.status {
        // A swap would answer the call that waits.
        _ if call.waiting.is_some() => None,
        CallStatus::Active | CallStatus::Held if call.held.is_some() => {
            Some(("Swap", IconKind::Swap))
        }
        CallStatus::Active if call.can_hold => Some(("Hold", IconKind::Pause)),
        CallStatus::Held if call.can_hold => Some(("Resume", IconKind::Play)),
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
            assert_eq!(hold_label(&call).map(|(l, _)| l), label, "{call:?}");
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
                        CallCommand::FindContacts { .. }
                            | CallCommand::Dial { .. }
                            | CallCommand::ReadLists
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
            // Only the phone can go on with it.
            (CallStatus::Held, false, vec![HangUp]),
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
        let content = rows::content(&l);
        let geometry = rows::field_screen(&l);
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

    #[test]
    fn a_number_is_shown_only_for_somebody_without_a_name() {
        assert_eq!(who(Some("Ana"), Some("5125550123"), "?"), "Ana");
        assert_eq!(who(Some(" "), Some("+15125550123"), "?"), "(512) 555-0123");
        assert_eq!(who(None, Some(""), "Unknown caller"), "Unknown caller");
        assert_eq!(
            ["mobile", "", "work"].map(first_large),
            ["Mobile", "", "Work"]
        );
    }

    #[test]
    fn a_contact_with_more_than_one_number_has_a_list_to_pick_from() {
        let number = |label: &str, number: &str| PhoneNumber {
            label: label.into(),
            number: number.into(),
        };
        let mobile = number("mobile", "+1 512-555-0123");
        let work = number("work", "5125550124");
        // The same number in another form is no second one.
        let again = number("home", "(512) 555-0123");
        for (width, numbers, below) in [
            (1334, vec![mobile.clone()], "Mobile"),
            (1334, vec![mobile.clone(), again], "Mobile"),
            (
                1334,
                vec![mobile.clone(), work.clone()],
                "Mobile and 1 more",
            ),
            (1920, vec![mobile, work], "Mobile and 1 more"),
        ] {
            let contact = Contact {
                name: "Ana".into(),
                numbers,
                address: None,
            };
            assert_eq!(phones(&numbers_of(&contact)).as_deref(), Some(below));
            let mut app = crate::ui::testing::demo();
            app.open(Screen::Phone);
            app.stack.phone = PhoneTab::Contacts;
            app.state.contacts = vec![contact];
            let (l, palette) = (app.layout(width, 882), app.palette());
            let touch = |app: &mut ShellApp, what: &str| {
                let mut at = pos2(-9.0, -9.0);
                let mut actions = Vec::new();
                for _ in 0..2 {
                    crate::ui::testing::take_targets();
                    actions = crate::ui::testing::tap(&l, at, |ui, a| {
                        app.draw_phone(ui, &l, &palette, a, 0);
                    });
                    let all = crate::ui::testing::take_targets();
                    if let Some((r, _)) = all.iter().find(|(_, name)| name.contains(what)) {
                        at = r.center();
                    }
                }
                actions.retain(|a| {
                    matches!(
                        a,
                        UiAction::Send(ShellCommand::Call(CallCommand::Dial { .. }))
                    )
                });
                actions
            };
            let call = |number: &str| {
                let number = number.to_owned();
                [UiAction::Send(ShellCommand::Call(CallCommand::Dial {
                    number,
                }))]
            };
            let first = touch(&mut app, "\"row\"");
            if below == "Mobile" {
                assert_eq!(first, call("+1 512-555-0123"));
                assert!(app.contact_shown.is_none());
                continue;
            }
            assert!(first.is_empty() && app.contact_shown.is_some());
            assert_eq!(touch(&mut app, "(\"number\", 1)"), call("5125550124"));
            app.apply(UiAction::Back);
            assert!(app.contact_shown.is_none());
            assert_eq!(app.stack.current(), Screen::Phone, "one step only");
        }
    }

    #[test]
    fn the_first_caller_has_no_circle_under_the_card_of_a_second_call() {
        for width in [1334, 1920] {
            for waits in [false, true] {
                let mut app = crate::ui::testing::demo();
                app.open(Screen::Phone);
                app.state.call.status = CallStatus::Active;
                app.state.call.name = Some("Dr. Bartholomew Featherstonehaugh".into());
                app.state.call.waiting = waits.then(WaitingCall::default);
                app.call_keypad = waits;
                let (l, palette) = (app.layout(width, 882), app.palette());
                let ctx = egui::Context::default();
                let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                    app.draw_phone(ui, &l, &palette, &mut Vec::new(), 0);
                });
                out.textures_delta.clear();
                let bottom = crate::sizes::card::CALL.top() + crate::sizes::card::CALL_HIGH;
                let shapes = out.shapes.iter().map(|s| s.shape.visual_bounding_rect());
                let above = shapes.filter(|r| r.is_positive() && r.top() < bottom + 32.0);
                // The ground of the screen itself does not count.
                let above = above.filter(|r| r.width() < 800.0).count();
                assert_eq!(above == 0, waits, "{width} {above}");
            }
        }
    }

    #[test]
    fn a_contact_is_found_with_and_without_the_code_of_the_country() {
        let contact = |name: &str, number: &str| Contact {
            name: name.into(),
            numbers: vec![carlink_core::PhoneNumber {
                label: "mobile".into(),
                number: number.into(),
            }],
            address: None,
        };
        let all = [
            contact("Ana", "+1 512-555-0123"),
            contact("Bo", "5125550124"),
        ];
        let found = |number| contact_of(&all, number).map(|c| c.name.as_str());
        assert_eq!(found("(512) 555-0123"), Some("Ana"));
        assert_eq!(found("+15125550124"), Some("Bo"));
        assert_eq!(found("555"), None);
        assert_eq!(found(""), None);
    }

    #[test]
    fn contacts_are_asked_for_again_without_a_tap() {
        let mut page = ContactsPage::default();
        // Empty and connected: every 15 s, while the waiting goes on.
        assert!(!page.watch(Some(1), true, true, 1_000));
        for s in 2..16 {
            assert!(!page.watch(Some(1), true, true, s * 1_000));
        }
        assert!(page.watch(Some(1), true, true, 16_000));
        assert!(!page.watch(Some(2), true, true, 16_100));
        assert_eq!(page.empty_ms, 1_000, "the new question starts no new wait");
        // With names every 5 min, and without a phone never.
        let start = 17_000;
        for s in 0..=600 {
            let now = start + s * 1_000;
            assert!(!page.watch(Some(2), false, false, now));
        }
        let start = start + 601_000;
        assert!(page.watch(Some(2), false, true, start));
        assert!(!page.watch(Some(3), false, true, start + 1_000));
        assert!(!page.watch(Some(3), false, true, start + 2_000));
    }
}
