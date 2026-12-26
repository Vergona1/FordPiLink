//! Phone: a call takes the whole screen, with its buttons and keys. Without one there
//! are four tabs: the favourites and the last calls ([`super::calls`]), the phone book
//! ([`super::contacts`]) and the dial pad ([`super::dial_pad`]).

use egui::{Align2, Color32, Rect, Response, Stroke, Ui, Vec2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{CallState, CallStatus, Contact, ContactsRead, PhoneNumber, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::PhoneTab;
use crate::screen::grid::{Pen, area, around};
use crate::sizes::phone::{CALL_TIME, CALLER, DIGIT, KEY, LEFT, QUIET_HEIGHT, ROUND};
use crate::sizes::{CONTROL, HERO_TWO_LINES, TOUCH_GAP, bar, frame, lists};
use crate::theme::{self, Palette};
use crate::ui::pages;
use crate::ui::roll::List;
use crate::ui::search::rows;
use crate::ui::widgets::{self, Look};

/// The keys during a call.
const KEYPAD: [[&str; 3]; 4] = [
    ["1", "2", "3"],
    ["4", "5", "6"],
    ["7", "8", "9"],
    ["*", "0", "#"],
];

/// From one key to the next.
const KEY_PITCH: Vec2 = vec2(170.0, 150.0);
/// Between the way back to the call and the tabs.
const BESIDE_TABS: f32 = 24.0;
/// Centre of the first row of keys during a call.
const CALL_KEYS_TOP: f32 = 216.0;
/// Where the keys end.
const KEYS_RIGHT: f32 = LEFT + KEY_PITCH.x * 2.0 + KEY;
/// Height of the name of a call on one line and on two.
const NAME_CY: f32 = 284.0;
const LONG_NAME_CY: [f32; 2] = [264.0, 328.0];
/// Height of the buttons of a call, and the distance between them at most.
const CALL_CY: f32 = 590.0;
const CALL_STEP: f32 = 300.0;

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
        // Another call rings, or this one is over.
        self.adding_call &= may_add(&call);
        let pen = &Pen::new(ui, l, p);
        if self.contact_filter_open {
            return self.draw_contact_filter(pen, l, a, in_call, now_ms);
        }
        if let Some(call) = self.guard.dialled().cloned() {
            // The phone has not said yet that it calls.
            return self.draw_call(pen, a, &call, false);
        }
        if in_call && !self.adding_call {
            if self.contact_shown.take().is_some() {
                self.list = List::at(self.contacts_at);
            }
            return self.draw_call(pen, a, &call, true);
        }
        if let Some(contact) = self.contact_shown.clone() {
            return self.draw_numbers(pen, a, &contact);
        }
        // Every tab has its place, also without a call: nothing moves under a finger.
        let mut left = LEFT;
        if self.adding_call {
            // As high as the tabs, and round, so that they keep their signs.
            let side = lists::TABS_HEIGHT;
            left += side + BESIDE_TABS;
            if back_to_call(pen, around(LEFT + side / 2.0, frame::TITLE_CY, side, side)) {
                self.phone_back();
                return;
            }
        }
        let width = rows::right(&pen.g) - left;
        let before = self.stack.phone;
        if let Some(tapped) = pages::tabs(pen, &mut self.motion, before, [left, width]) {
            self.phone_tab_chosen = true;
            self.show_phone_tab(tapped, a);
        }
        match self.stack.phone {
            PhoneTab::Contacts => self.draw_contacts(pen, a, now_ms),
            PhoneTab::Favourites => self.draw_favourites(pen, a, now_ms),
            PhoneTab::Recents => self.draw_recents(pen, a, now_ms),
            PhoneTab::Keypad => self.draw_dial_pad(pen, a),
        }
    }

    /// Shows a tab from its top. Who leaves the contacts leaves the search as well.
    pub(crate) fn show_phone_tab(&mut self, tab: PhoneTab, a: &mut Vec<UiAction>) {
        let before = std::mem::replace(&mut self.stack.phone, tab);
        self.list = List::default();
        if before == PhoneTab::Contacts && tab != before {
            self.clear_filter(a);
        }
    }

    /// The page with which the phone opens: the one that was tapped last, else the
    /// favourites, or the last calls when there are none.
    pub(crate) fn choose_phone_tab(&mut self) {
        if self.phone_tab_chosen {
            return;
        }
        let lists = &self.state.phone_lists;
        let awaited = lists.favourites_read == ContactsRead::NotYet;
        self.stack.phone = if awaited || !lists.favourites.is_empty() {
            PhoneTab::Favourites
        } else {
            PhoneTab::Recents
        };
    }

    /// One step back inside the phone: from the numbers of a contact, or from the search
    /// for a second one to call. `false` when there is none.
    pub(crate) fn phone_back(&mut self) -> bool {
        if self.contact_shown.take().is_some() {
            return true;
        }
        let adds = std::mem::take(&mut self.adding_call);
        if adds {
            self.guard.note_moved(self.motion.now());
        }
        adds
    }

    /// A call in progress or ringing: who, how it stands, and one row of round buttons,
    /// the red one first. What is needed less often stands at the top edge. A call that
    /// waits meanwhile has its own card, drawn over every screen (`ui::overlay`).
    ///
    /// `live` is off while the phone has not said yet that it calls: the buttons have
    /// their places then, and do nothing.
    fn draw_call(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, call: &CallState, live: bool) {
        // Tones need a connected call, and the card of one that waits lies where the
        // first keys are.
        let keys = call.status == CallStatus::Active && call.waiting.is_none();
        self.call_keypad &= keys;
        let open = self.call_keypad;
        // The keys take the left half, and the rest moves over.
        let left = if open { KEYS_RIGHT + TOUCH_GAP } else { LEFT };
        let side = area(left, 0.0, rows::right(&pen.g) - left, pen.g.height);
        let now = self.motion.now();

        let ground = area(bar::WIDTH, 0.0, pen.g.width - bar::WIDTH, pen.g.height);
        pen.fill(ground, 0.0, pen.p.call);
        draw_party(pen, side, call);
        let (row, quiet) = if call.status == CallStatus::Incoming {
            // One answer is enough, however long the phone takes.
            (ringing_row(!self.guard.answered(now)), Vec::new())
        } else {
            call_row(call, open, live)
        };
        let step = (side.width() / row.len() as f32).min(CALL_STEP);
        let first = side.center().x - step * (row.len() - 1) as f32 / 2.0;
        let mut tapped = None;
        for (i, button) in row.iter().enumerate() {
            if round_button(pen, first + step * i as f32, step, button) {
                tapped = Some(button.does.clone());
            }
        }
        let mut right = rows::right(&pen.g);
        for button in &quiet {
            let (left, clicked) = quiet_button(pen, right, button);
            if clicked {
                tapped = Some(button.does.clone());
            }
            right = left - TOUCH_GAP;
        }
        if open {
            self.draw_keys(pen, a);
        }
        // A second tap that finds other buttons than the first one does nothing.
        let Some(does) = tapped.filter(|_| !self.guard.has_moved(now)) else {
            return;
        };
        // The buttons have just come under the finger. A call may be ended and one that
        // rings answered at once, but End all comes where Answer was.
        let settled = !self.guard.call_is_new(now);
        let meant = |command: &CallCommand| match command {
            CallCommand::HangUp => self.guard.may_end(now),
            CallCommand::Answer => true,
            _ => settled,
        };
        match does {
            Does::Send(command) if meant(&command) => {
                a.push(UiAction::Send(ShellCommand::Call(command)));
            }
            Does::Keypad if settled => {
                self.call_keypad = !open;
                self.guard.note_moved(now);
            }
            Does::Add if settled => {
                // The pages come up where somebody is one tap from a call: the second
                // tap of this finger must call nobody.
                self.adding_call = true;
                self.choose_phone_tab();
                self.list = List::default();
                self.guard.note_moved(now);
            }
            Does::Send(_) | Does::Keypad | Does::Add => {}
        }
    }

    /// The 4 x 3 round keys during a call. Each sends its tone.
    fn draw_keys(&self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        for (r, row_keys) in KEYPAD.iter().enumerate() {
            for (c, digit) in row_keys.iter().enumerate() {
                let cy = CALL_KEYS_TOP + KEY_PITCH.y * r as f32;
                if key(pen, key_cx(c), cy, digit) {
                    let digits = (*digit).to_owned();
                    let tone = CallCommand::Dtmf { digits };
                    a.push(UiAction::Send(ShellCommand::Call(tone)));
                }
            }
        }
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
        let call = &self.state.call;
        if call.status != CallStatus::Idle && !may_add(call) {
            return;
        }
        let name = self.name_of(&number);
        self.guard.note_dialled(&number, name, &self.state, now_ms);
        self.adding_call = false;
        a.push(UiAction::Send(ShellCommand::Call(CallCommand::Dial {
            number,
        })));
    }
}

impl ShellApp {
    /// Who has this number, as far as it is known here.
    fn name_of(&mut self, number: &str) -> Option<String> {
        self.follow_book();
        let lists = &self.state.phone_lists;
        let known = self.book.with_number(number);
        let known = known.and_then(|(who, _)| self.state.contacts.get(who));
        let known = known.or_else(|| contact_of(&lists.favourites, number));
        known.map(|c| c.name.clone()).or_else(|| {
            let calls = self.state.calls();
            let call = calls.iter().find(|c| c.number.as_deref() == Some(number));
            call.and_then(|c| c.name.clone())
        })
    }
}

/// The round button that leads from the pages of the phone to the call that is up.
fn back_to_call(pen: &Pen<'_>, r: Rect) -> bool {
    let response = pen.hit(r, "Back to call");
    let radius = r.height() / 2.0;
    let (ground, ink) = widgets::colours(Look::Primary, &pen.p);
    pen.fill(r, radius, ground);
    pen.press_on(r, radius, &response, ground);
    pen.icon(IconKind::Back, r.center().x, r.center().y, 56.0, ink);
    response.clicked()
}

/// A single call on hold that only the phone can go on with.
fn held_on_phone(call: &CallState) -> bool {
    call.status == CallStatus::Held && call.held.is_none() && !call.can_hold
}

/// Centre of a column of keys.
fn key_cx(column: usize) -> f32 {
    LEFT + KEY / 2.0 + KEY_PITCH.x * column as f32
}

/// A round key with a digit.
fn key(pen: &Pen<'_>, cx: f32, cy: f32, digit: &str) -> bool {
    let r = around(cx, cy, KEY, KEY);
    let response = pen.hit(r, ("dial-key", digit));
    pen.fill(r, KEY / 2.0, pen.p.raised);
    pen.press_on(r, KEY / 2.0, &response, pen.p.raised);
    let middle = Align2::CENTER_CENTER;
    pen.text(cx, cy, middle, digit, DIGIT, pen.p.text, KEY);
    response.clicked()
}

/// What a button of a call does.
#[derive(Debug, Clone, PartialEq)]
enum Does {
    Send(CallCommand),
    /// Shows or hides the keys.
    Keypad,
    /// Looks for somebody to call as well.
    Add,
}

/// How a button of a call looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Plain,
    /// Switched on.
    On,
    End,
    Answer,
}

/// A button of a call.
#[derive(Debug, Clone, PartialEq)]
struct CallButton {
    label: &'static str,
    icon: IconKind,
    style: Style,
    /// One that does nothing now keeps its place, greyed out: the others do not move.
    enabled: bool,
    does: Does,
}

impl CallButton {
    fn new(label: &'static str, icon: IconKind, style: Style, does: Does) -> Self {
        Self {
            label,
            icon,
            style,
            enabled: true,
            does,
        }
    }

    fn send(label: &'static str, icon: IconKind, style: Style, command: CallCommand) -> Self {
        Self::new(label, icon, style, Does::Send(command))
    }

    fn only_if(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// The buttons of a call that rings. Red is at the left, where End is later.
fn ringing_row(open: bool) -> Vec<CallButton> {
    let (decline, answer) = (CallCommand::HangUp, CallCommand::Answer);
    vec![
        CallButton::send("Decline", IconKind::HangUp, Style::End, decline).only_if(open),
        CallButton::send("Answer", IconKind::Phone, Style::Answer, answer).only_if(open),
    ]
}

/// The row of round buttons of a call, from the left, and the quiet ones at the top
/// edge, from the right.
fn call_row(call: &CallState, open: bool, live: bool) -> (Vec<CallButton>, Vec<CallButton>) {
    let on = |on| if on { Style::On } else { Style::Plain };
    let active = call.status == CallStatus::Active;
    let end = CallCommand::HangUp;
    if call.link_lost {
        // The call is out of reach. This only takes it off the screen, so it is not red.
        let close = CallButton::send("Close", IconKind::Close, Style::Plain, end);
        return (vec![close.only_if(live)], Vec::new());
    }
    let mut row = vec![CallButton::send("End", IconKind::HangUp, Style::End, end).only_if(live)];
    // Mute follows the daemon's state, so it stays right after a reconnect. Nobody hears
    // a call on hold, and only the phone can go on with this one. While the sound is not
    // in the car its microphone is not heard, and there is nothing to mute.
    let muted = call.muted;
    let label = if muted { "Unmute" } else { "Mute" };
    let mute = CallCommand::SetMuted { muted: !muted };
    let mute = CallButton::send(label, IconKind::MicOff, on(muted), mute);
    let ours = call.audio_in_car != Some(false);
    row.push(mute.only_if(live && ours && !held_on_phone(call)));

    let mut quiet = Vec::new();
    if live && call.held.is_some() {
        let all = CallCommand::HangUpAll;
        quiet.push(CallButton::send(
            "End all",
            IconKind::HangUp,
            Style::Plain,
            all,
        ));
    }
    if let Some(in_car) = call.audio_in_car.filter(|_| active) {
        // Says where the sound goes when tapped. Lit while it is not in the car. A call that
        // the car has by itself is well where it is, and a tap takes it from there.
        let (label, icon) = if in_car {
            ("Sound to phone", IconKind::Smartphone)
        } else if call.car_has_call {
            ("Sound here", IconKind::Volume)
        } else {
            ("Sound to car", IconKind::Volume)
        };
        let command = CallCommand::SetAudio { in_car: !in_car };
        quiet.push(CallButton::send(
            label,
            icon,
            on(!in_car && !call.car_has_call),
            command,
        ));
    }
    if call.waiting.is_some() {
        // Its card has the top edge, and there are no keys: they get the room of those.
        // The long names do not fit below a round button.
        for button in &mut quiet {
            button.label = match button.label {
                "Sound to phone" => "To phone",
                "Sound to car" => "To car",
                "Sound here" => "Here",
                label => label,
            };
        }
        row.append(&mut quiet);
        return (row, quiet);
    }
    let keypad = CallButton::new("Keypad", IconKind::Keypad, on(open), Does::Keypad);
    row.push(keypad.only_if(active));
    if open {
        return (row, Vec::new());
    }
    let hold = hold_label(call)
        .map(|(label, icon)| CallButton::send(label, icon, Style::Plain, CallCommand::Swap));
    // With two calls there is one to swap with, and no room for a third.
    if call.can_add && call.held.is_none() {
        let add = CallButton::new("Add Call", IconKind::Plus, Style::Plain, Does::Add);
        row.push(add.only_if(live && may_add(call)));
        quiet.extend(hold);
    } else if hold.is_none() && call.held.is_some() {
        // The new call is not connected yet.
        let swap = CallCommand::Swap;
        let swap = CallButton::send("Swap", IconKind::Swap, Style::Plain, swap);
        row.push(swap.only_if(false));
    } else {
        row.extend(hold);
    }
    (row, quiet)
}

impl Style {
    /// The colour of the button, if it is filled, and of what is on it.
    fn colours(self, p: &Palette) -> (Option<Color32>, Color32) {
        match self {
            Self::Plain => (None, p.text),
            Self::On => (Some(p.text), p.call),
            Self::End => (Some(p.danger_fill), Color32::WHITE),
            Self::Answer => (Some(theme::ANSWER), Color32::WHITE),
        }
    }
}

/// How much one sees of a button that does nothing now, and of its name.
const OFF: f32 = 0.35;
const OFF_NAME: f32 = 0.55;
/// The line around a button that is not filled.
const LINE: f32 = 2.5;

/// The ground or the edge of a button, with the finger on it. Returns the colour of
/// what goes on it.
fn paint_ground(pen: &Pen<'_>, r: Rect, button: &CallButton, response: &Response) -> Color32 {
    let (fill, ink) = button.style.colours(&pen.p);
    let share = if button.enabled { 1.0 } else { OFF };
    let radius = r.height() / 2.0;
    if let Some(fill) = fill {
        pen.fill(r, radius, fill.gamma_multiply(share));
    } else {
        let line = Stroke::new(pen.g.px(LINE), ink.gamma_multiply(share));
        let inside = egui::StrokeKind::Inside;
        pen.painter
            .rect_stroke(pen.g.rect(r), pen.g.px(radius), line, inside);
    }
    if button.enabled {
        pen.press_on(r, radius, response, fill.unwrap_or(pen.p.call));
    }
    ink.gamma_multiply(share)
}

/// A round button of the call with its name below; both take the tap.
fn round_button(pen: &Pen<'_>, cx: f32, step: f32, button: &CallButton) -> bool {
    let r = around(cx, CALL_CY, ROUND, ROUND);
    let hit = area(cx - step / 2.0, r.top(), step, ROUND + 50.0);
    let response = pen.hit(hit, ("call", button.label));
    let ink = paint_ground(pen, r, button, &response);
    pen.icon(button.icon, cx, CALL_CY, 76.0, ink);
    let (cy, middle) = (r.bottom() + 31.0, Align2::CENTER_CENTER);
    let share = if button.enabled { 1.0 } else { OFF_NAME };
    let ink = pen.p.text.gamma_multiply(share);
    pen.text(cx, cy, middle, button.label, CONTROL, ink, step - 8.0);
    button.enabled && response.clicked()
}

/// A pill at the top edge that ends at `right`. Returns where it begins, and whether
/// it was tapped.
fn quiet_button(pen: &Pen<'_>, right: f32, button: &CallButton) -> (f32, bool) {
    let words = pen.width(button.label, CONTROL);
    let (edge, sign, gap) = (30.0, 40.0, 14.0);
    let left = right - (edge * 2.0 + sign + gap + words);
    let top = frame::TITLE_CY - QUIET_HEIGHT / 2.0;
    let r = area(left, top, right - left, QUIET_HEIGHT);
    let response = pen.hit(r, ("call", button.label));
    let ink = paint_ground(pen, r.shrink2(vec2(0.0, 7.0)), button, &response);
    let (x, cy) = (left + edge, r.center().y);
    pen.icon(button.icon, x + sign / 2.0, cy, sign, ink);
    let (x, align) = (x + sign + gap, Align2::LEFT_CENTER);
    // The width was measured, so a hair of room keeps its last letter.
    pen.text(x, cy, align, button.label, CONTROL, ink, words + 2.0);
    (left, button.enabled && response.clicked())
}

/// How long a call is connected before it is said that its sound is not here: at first
/// it is still on its way to the car.
const SOUND_COMES_MS: u64 = 3_000;

/// What stands below the time of a call: one line, the one that matters most. Of two
/// calls that is who waits; the filled button at the top speaks of the sound.
fn beside_time(call: &CallState) -> Option<String> {
    if call.link_lost {
        return Some("The call may continue on your iPhone".to_owned());
    }
    if let Some(held) = &call.held {
        let (name, number) = (held.name.as_deref(), held.number.as_deref());
        return Some(format!(
            "{} is on hold",
            who(name, number, "Unknown number")
        ));
    }
    if held_on_phone(call) {
        return Some("Resume it on your iPhone".to_owned());
    }
    if call.status == CallStatus::Active && call.car_has_call {
        return Some("Your car has the call".to_owned());
    }
    if call.status == CallStatus::Active && call.audio_in_car == Some(false) {
        let since = call.active_since_unix_ms;
        let ran = |at: u64| crate::app::unix_ms().saturating_sub(at) >= SOUND_COMES_MS;
        // Where it is instead nobody tells: the iPhone, a headset, another car kit.
        return since
            .is_none_or(ran)
            .then(|| "The sound is not coming through here".to_owned());
    }
    None
}

/// How the call stands: how long it has run, else a word.
fn standing(call: &CallState) -> String {
    if call.link_lost {
        return "Connecting again…".to_owned();
    }
    let runs = call.status == CallStatus::Active;
    let time = runs.then(|| running_time(call)).flatten();
    time.unwrap_or_else(|| status_word(call.status).to_owned())
}

/// Who the call is with and how it stands, in the middle of `side`.
fn draw_party(pen: &Pen<'_>, side: Rect, call: &CallState) {
    let p = &pen.p;
    let (cx, room, middle) = (side.center().x, side.width() - 40.0, Align2::CENTER_CENTER);
    let (name, number) = (call.name.as_deref(), call.number.as_deref());
    let name = widgets::one_line(who(name, number, "Unknown number").chars());
    let mut two = false;
    if pen.width(&name, CALLER) <= room {
        pen.text(cx, NAME_CY, middle, &name, CALLER, p.text, room + 2.0);
    } else {
        let size = HERO_TWO_LINES;
        let (first, rest) = rows::split_line(&name, |line| pen.width(line, size) <= room);
        two = !rest.is_empty();
        let places = if two { LONG_NAME_CY } else { [NAME_CY; 2] };
        for (line, cy) in [first, rest].into_iter().zip(places) {
            pen.text(cx, cy, middle, line, size, p.text, room + 2.0);
        }
    }
    let cy = if two { 404.0 } else { 380.0 };
    pen.figures(cx, cy, middle, &standing(call), CALL_TIME, p.text);
    if let Some(text) = beside_time(call) {
        pen.text(cx, cy + 56.0, middle, &text, CONTROL, p.text_dim, room);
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
        CallStatus::Dialing => "Calling…",
        CallStatus::Alerting => "Ringing…",
        CallStatus::Active => "Connected",
        CallStatus::Held => "On hold",
        CallStatus::Idle => "",
    }
}

/// How long the call has been connected.
pub(crate) fn running_time(call: &CallState) -> Option<String> {
    let since = call.active_since_unix_ms?;
    let ms = crate::app::unix_ms().saturating_sub(since);
    Some(format::call_length(ms))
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

/// Another number can be called now, while this call goes on hold.
fn may_add(call: &CallState) -> bool {
    let alone = call.waiting.is_none() && call.held.is_none();
    call.can_add && !call.link_lost && call.status == CallStatus::Active && alone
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
    use crate::screen::Screen;
    use carlink_core::WaitingCall;
    use egui::pos2;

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
            app.adding_call = false;
            app.guard = crate::ui::guard::Guard::default();
        }
        sent
    }

    #[test]
    fn a_call_has_the_buttons_that_work_in_its_state() {
        use CallCommand::{Answer, HangUp, HangUpAll, SetMuted, Swap};
        let mute = SetMuted { muted: true };
        for (status, held, want) in [
            (CallStatus::Incoming, false, vec![HangUp, Answer]),
            (CallStatus::Dialing, false, vec![HangUp, mute.clone()]),
            (CallStatus::Alerting, false, vec![HangUp, mute.clone()]),
            (CallStatus::Active, false, vec![HangUp, mute.clone()]),
            // Only the phone can go on with it.
            (CallStatus::Held, false, vec![HangUp]),
            (
                CallStatus::Active,
                true,
                vec![HangUp, mute.clone(), Swap, HangUpAll],
            ),
        ] {
            let mut app = crate::ui::testing::demo();
            app.state.call.status = status;
            app.state.call.held = held.then(WaitingCall::default);
            assert_eq!(commands(&mut app, false), want, "{status:?}");
        }
    }

    #[test]
    fn the_red_button_is_first_and_the_usual_ones_keep_their_places() {
        let names = |row: &[CallButton]| row.iter().map(|b| b.label).collect::<Vec<_>>();
        assert_eq!(names(&ringing_row(true)), ["Decline", "Answer"]);
        let mut call = CallState::default();
        let usual = ["End", "Mute", "Keypad"];
        for status in [
            CallStatus::Dialing,
            CallStatus::Alerting,
            CallStatus::Active,
            CallStatus::Held,
        ] {
            call.status = status;
            let (row, quiet) = call_row(&call, false, true);
            assert_eq!((names(&row), quiet.len()), (usual.to_vec(), 0), "{call:?}");
            assert!(row[0].enabled);
            assert_eq!(row[2].enabled, status == CallStatus::Active);
        }
        // The rest stands at the top edge, or in the row while the card of another
        // call has that edge.
        call.status = CallStatus::Active;
        call.audio_in_car = Some(true);
        call.held = Some(WaitingCall::default());
        let (row, quiet) = call_row(&call, false, true);
        assert_eq!(names(&row), ["End", "Mute", "Keypad", "Swap"]);
        assert_eq!(names(&quiet), ["End all", "Sound to phone"]);
        call.waiting = Some(WaitingCall::default());
        let (row, quiet) = call_row(&call, false, true);
        assert_eq!(names(&row), ["End", "Mute", "End all", "To phone"]);
        assert!(quiet.is_empty());
        // A second call can be added, but not to two.
        let mut call = CallState {
            can_add: true,
            can_hold: true,
            ..CallState::default()
        };
        for (status, may) in [(CallStatus::Dialing, false), (CallStatus::Active, true)] {
            call.status = status;
            let (row, quiet) = call_row(&call, false, true);
            assert_eq!(names(&row), ["End", "Mute", "Keypad", "Add Call"]);
            assert_eq!((row[3].enabled, quiet.len()), (may, usize::from(may)));
        }
        call.held = Some(WaitingCall::default());
        let (row, _) = call_row(&call, false, true);
        assert_eq!(names(&row), ["End", "Mute", "Keypad", "Swap"]);
        call.status = CallStatus::Dialing;
        let (row, _) = call_row(&call, false, true);
        assert_eq!((row[3].label, row[3].enabled), ("Swap", false));
        // Until the phone calls nothing can be ended.
        let (row, _) = call_row(&CallState::default(), false, false);
        assert!(row.iter().all(|b| !b.enabled));
    }

    #[test]
    fn below_the_name_is_only_the_time_unless_the_call_does_not_run() {
        let mut call = CallState {
            active_since_unix_ms: Some(crate::app::unix_ms() - 10_000),
            ..CallState::default()
        };
        for (status, says) in [
            (CallStatus::Active, "00:1"),
            (CallStatus::Held, "On hold"),
            (CallStatus::Dialing, "Calling…"),
            (CallStatus::Alerting, "Ringing…"),
            (CallStatus::Incoming, "Incoming call"),
        ] {
            call.status = status;
            assert!(standing(&call).starts_with(says), "{status:?}");
        }
    }

    #[test]
    fn it_is_said_where_the_sound_is_when_it_is_not_in_the_car() {
        let now = crate::app::unix_ms();
        let mut call = CallState {
            status: CallStatus::Active,
            active_since_unix_ms: Some(now - 60_000),
            audio_in_car: Some(false),
            ..CallState::default()
        };
        let words = "The sound is not coming through here";
        assert_eq!(beside_time(&call).as_deref(), Some(words));
        let (row, quiet) = call_row(&call, false, true);
        assert_eq!(quiet[0].label, "Sound to car");
        // The car's microphone is not the one that is heard.
        assert_eq!((row[1].label, row[1].enabled), ("Mute", false));
        call.held = Some(WaitingCall {
            name: Some("Sam".into()),
            ..WaitingCall::default()
        });
        assert_eq!(beside_time(&call).as_deref(), Some("Sam is on hold"));
        call.held = None;
        // It is on its way as a call begins.
        call.active_since_unix_ms = Some(now - 500);
        assert_eq!(beside_time(&call), None);
        for other in [None, Some(true)] {
            call.active_since_unix_ms = None;
            call.audio_in_car = other;
            assert_eq!(beside_time(&call), None);
            assert!(call_row(&call, false, true).0[1].enabled);
        }
    }

    #[test]
    fn a_call_the_car_has_by_itself_is_not_shown_as_a_fault() {
        let mut call = CallState {
            status: CallStatus::Active,
            active_since_unix_ms: Some(crate::app::unix_ms() - 60_000),
            audio_in_car: Some(false),
            car_has_call: true,
            ..CallState::default()
        };
        assert_eq!(beside_time(&call).as_deref(), Some("Your car has the call"));
        let (row, quiet) = call_row(&call, false, true);
        assert_eq!((row[1].label, row[1].enabled), ("Mute", false));
        assert_eq!(quiet[0].label, "Sound here");
        assert!(matches!(quiet[0].style, Style::Plain), "nothing to repair");
        call.waiting = Some(WaitingCall::default());
        assert_eq!(call_row(&call, false, true).0[2].label, "Here");
    }

    #[test]
    fn a_call_out_of_reach_stays_and_can_only_be_closed() {
        let mut app = crate::ui::testing::demo();
        app.open(crate::screen::Screen::Phone);
        app.state.call = CallState {
            status: CallStatus::Active,
            link_lost: true,
            can_add: true,
            active_since_unix_ms: Some(1),
            ..CallState::default()
        };
        assert_eq!(standing(&app.state.call), "Connecting again…");
        assert!(!may_add(&app.state.call));
        let (row, quiet) = call_row(&app.state.call, false, true);
        assert_eq!((row.len(), row[0].label, quiet.len()), (1, "Close", 0));
        assert!(matches!(row[0].style, Style::Plain));
        assert_eq!(commands(&mut app, false), [CallCommand::HangUp]);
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
        for (width, numbers, count) in [
            (1334, vec![mobile.clone()], 1),
            (1334, vec![mobile.clone(), again], 1),
            (1334, vec![mobile.clone(), work.clone()], 2),
            (1920, vec![mobile, work], 2),
        ] {
            let contact = Contact {
                name: "Ana".into(),
                numbers,
                address: None,
            };
            assert_eq!(numbers_of(&contact).len(), count);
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
            // It has been there for a while, and so has the page of the numbers below.
            app.guard = crate::ui::guard::Guard::default();
            let first = touch(&mut app, "\"row\"");
            if count == 1 {
                assert_eq!(first, call("+1 512-555-0123"));
                assert!(app.contact_shown.is_none());
                continue;
            }
            assert!(first.is_empty() && app.contact_shown.is_some());
            app.guard = crate::ui::guard::Guard::default();
            assert_eq!(touch(&mut app, "(\"number\", 1)"), call("5125550124"));
            app.apply(UiAction::Back);
            assert!(app.contact_shown.is_none());
            assert_eq!(app.stack.current(), Screen::Phone, "one step only");
        }
    }

    #[test]
    fn the_first_caller_stands_below_the_card_of_a_second_call() {
        for width in [1334, 1920] {
            let mut app = crate::ui::testing::demo_sized(&format!("{width}x882"));
            app.open(Screen::Phone);
            app.state.call.status = CallStatus::Active;
            app.state.call.name = Some("Dr. Bartholomew Featherstonehaugh".into());
            app.state.call.waiting = Some(WaitingCall::default());
            app.call_keypad = true;
            let (l, palette) = (app.layout(width, 882), app.palette());
            let ctx = egui::Context::default();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.draw_phone(ui, &l, &palette, &mut Vec::new(), 0);
            });
            out.textures_delta.clear();
            let bottom = crate::sizes::card::CALL.top() + crate::sizes::card::CALL_HIGH;
            let shapes = out.shapes.iter().map(|s| s.shape.visual_bounding_rect());
            let above = shapes.filter(|r| r.is_positive() && r.top() < bottom);
            // The ground of the screen itself does not count.
            let above: Vec<_> = above.filter(|r| r.width() < 800.0).collect();
            assert!(above.is_empty(), "{width} {above:?}");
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
}
