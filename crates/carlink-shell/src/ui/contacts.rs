//! The phone book: one name below the other under its letter, with a field to search
//! and a strip of letters that a finger slides over; and the page of a contact that
//! has several numbers.

use egui::{Align2, Rect, Response, pos2};

use carlink_core::ipc::CallCommand;
use carlink_core::{Contact, ContactsRead, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::screen::grid::{EDGE, Pen, area, around, letters};
use crate::sizes::phone::{LEFT, LETTER_HIGH, PERSON_ROW, PORTRAIT, STRIP as STRIP_WIDE};
use crate::sizes::{CONTROL, MIN_TOUCH, SMALL_TEXT, TITLE, TOUCH_GAP, frame};
use crate::ui::pages::{self, Blank, Person};
use crate::ui::people::{self, Book, STRIP};
use crate::ui::phone::{first_large, numbers_of, who};
use crate::ui::roll::{Frame, List};
use crate::ui::search::rows::{self, Wait};
use crate::ui::widgets::{self, Look};

/// The field of the phone book, inside a target of [`MIN_TOUCH`].
const FIELD_HIGH: f32 = 78.0;
/// Where the names go out of sight, below the field.
const UNDER: f32 = frame::TOP + MIN_TOUCH + 8.0;
/// Middle of the letters of the strip.
const STRIP_RIGHT: f32 = frame::RIGHT + STRIP_PILL / 2.0;
/// Width of its ground under the finger, up to the right margin.
const STRIP_PILL: f32 = 58.0;
/// Between its ends and the first and the last letter.
const STRIP_END: f32 = 14.0;
/// The bubble that shows the letter under the finger.
const BUBBLE: f32 = 150.0;
const BUBBLE_TEXT: f32 = 84.0;
/// Middle of the page of a contact, and the part of it that shows who it is.
const DETAIL_CY: f32 = 470.0;
const PORTRAIT_PART: f32 = 0.4;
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
        ContactsRead::Empty => "Your iPhone sent no contacts.",
        ContactsRead::Refused | ContactsRead::SwitchOff => {
            "Your iPhone does not share its contacts with the car."
        }
        ContactsRead::LinkTaken => "Your iPhone turned down the request for its contacts.",
        ContactsRead::Timeout => "Your iPhone did not answer in time.",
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
    /// Brings [`Book`] up to date with the contacts.
    pub(super) fn follow_book(&mut self) {
        let all = self.contact_filter.trim().is_empty();
        self.book.follow(&self.state.contacts, all);
    }

    /// The phone book, with a field for a name.
    pub(super) fn draw_contacts(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, now_ms: u64) {
        let ctx = pen.ui.ctx();
        let connected = self.state.call.phone_connected;
        let empty = self.state.contacts.is_empty();
        let memory = egui::Id::unique("contacts-page");
        let known = ctx.data(|d| d.get_temp::<ContactsPage>(memory));
        let mut page = known.unwrap_or_default();
        let asked = self.state.expected.contacts;
        if page.watch(asked, empty, connected, now_ms) {
            page.asked_ms = now_ms;
            self.search_contacts(a);
        }
        self.follow_book();
        let filtered = !self.contact_filter.trim().is_empty();
        // Without a phone there is nothing to search.
        if !empty || filtered {
            self.draw_field(pen, a);
        }
        if empty {
            self.draw_no_contacts(pen, a, &mut page, connected, now_ms);
        }
        ctx.data_mut(|d| d.insert_temp(memory, page));
        if empty {
            return;
        }

        // Taken and put back: a whole phone book is not copied for every picture.
        let contacts = std::mem::take(&mut self.state.contacts);
        let book = std::mem::take(&mut self.book);
        let tapped = self.draw_book(pen, &contacts, &book);
        (self.state.contacts, self.book) = (contacts, book);
        if let Some(who) = tapped {
            self.choose_contact(who, a);
        }
    }

    /// The field in the look of a button: a tap on it brings the keyboard.
    fn draw_field(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let p = &pen.p;
        let whole = field_place(pen);
        let typed = self.contact_filter.trim().to_owned();
        let mut hit = whole;
        if !typed.is_empty() {
            hit.max.x -= MIN_TOUCH;
        }
        let response = pen.hit(hit, "contact-filter");
        let cy = whole.center().y;
        search_field(pen, whole, hit.right(), &typed, Some(&response), false);
        if !typed.is_empty() {
            let r = area(hit.right(), whole.top(), MIN_TOUCH, MIN_TOUCH);
            let response = pen.hit(r, "contact-clear");
            pen.press(r.shrink(14.0), 31.0, &response);
            pen.icon(IconKind::Close, r.center().x, cy, 36.0, p.text_dim);
            if response.clicked() {
                self.clear_filter(a);
                self.list = List::default();
            }
        }
        if response.clicked() {
            self.contact_filter_open = true;
            // A name comes where the field was.
            self.guard.note_page(self.motion.now());
            if !typed.is_empty() {
                // The list has only what was found last; other names are typed now.
                self.ask_for_contacts(String::new(), a);
            }
            self.keyboard = crate::keyboard::Keyboard::new();
            self.repeat.release();
            self.list = List::default();
        }
    }

    /// Everybody again. Does nothing when nobody was searched.
    pub(super) fn clear_filter(&mut self, a: &mut Vec<UiAction>) {
        if !std::mem::take(&mut self.contact_filter).trim().is_empty() {
            self.state.no_contacts = false;
            self.search_contacts(a);
        }
    }

    /// The names under their letters, and the strip. Returns who was tapped.
    fn draw_book(&mut self, pen: &Pen<'_>, contacts: &[Contact], book: &Book) -> Option<usize> {
        let lettered = !book.sections.is_empty();
        let frame = Frame {
            head: book.height,
            ..Frame::down(pen, LEFT, UNDER, UNDER)
        };
        // Few names need no strip; one screen rolls to the next in one flick.
        let strip = lettered && book.sections.len() > 3 && frame.is_long();
        let mut frame = frame;
        let mut right = rows::right(&pen.g);
        let mut held = None;
        if strip {
            frame.seen.max.x = pen.g.width - STRIP_WIDE;
            right = frame.seen.right() - EDGE;
            held = self.follow_strip(pen, book);
        }
        let list = self.roll_page(pen, frame, !strip);
        let ink = &pen.clipped(list.seen);
        // What lies below the letter at the top takes no taps.
        let mut open = list;
        if lettered {
            open.seen.min.y += LETTER_HIGH;
        }

        let from = (list.seen.top() - list.top).max(0.0);
        let to = list.seen.bottom() - list.top;
        let mut tapped = None;
        for slot in book.slot_at(from)..book.order.len() {
            let top = book.row_top(slot);
            if top >= to {
                break;
            }
            let who = book.order[slot];
            let first = slot == 0 || book.sections.iter().any(|s| s.first == slot);
            let r = area(LEFT, list.top + top, right - LEFT, PERSON_ROW);
            let part = open.reach(r);
            if draw_contact(ink, r, part, !first, &contacts[who], slot) {
                tapped = Some(who);
            }
        }
        if lettered {
            draw_letters(ink, book, list.top, list.seen, right);
        }
        if strip {
            let top = book.section_at(list.seen.top() - list.top + 1.0);
            draw_strip(pen, book, top, held);
        }
        tapped
    }

    /// A finger on the strip brings its letter to the top. It never calls anybody.
    /// Returns the section it chose and where the finger is, if it is there. Near the
    /// end the list cannot go as far: that section is not the one at its top then.
    fn follow_strip(&mut self, pen: &Pen<'_>, book: &Book) -> Option<(usize, f32)> {
        let r = strip_place(pen);
        // It is a target like others, so that nothing below it takes the tap.
        let _ = pen.hit(r, "list-letters");
        let place = pen.g.rect(r);
        let (down, origin, at) = pen.ui.input(|i| {
            let p = &i.pointer;
            (p.primary_down(), p.press_origin(), p.latest_pos())
        });
        let origin = origin.filter(|at| place.contains(*at))?;
        let covered =
            self.lists_are_covered() || self.card_rects.iter().any(|c| c.contains(origin));
        if !down || covered {
            return None;
        }
        let y = pen.g.back(Rect::from_pos(at?)).center().y;
        let share = (y - r.top() - STRIP_END) / (r.height() - STRIP_END * 2.0);
        let section = book.section_of(people::strip_letter(share));
        self.list.put(book.sections.get(section)?.top);
        Some((section, y.clamp(r.top(), r.bottom())))
    }

    /// Calls a contact with one number; one with more has a page to pick from.
    pub(super) fn choose_contact(&mut self, who: usize, a: &mut Vec<UiAction>) {
        let Some(contact) = self.state.contacts.get(who) else {
            return;
        };
        match numbers_of(contact)[..] {
            [] => {}
            [number] => self.dial(number.number.clone(), a),
            _ => {
                self.contact_shown = Some(contact.clone());
                self.contacts_at = self.list.y();
                self.list = List::default();
                // Its numbers come under the finger.
                self.guard.note_page(self.motion.now());
            }
        }
    }

    /// The page of one contact: who it is at the left, the numbers at the right.
    pub(super) fn draw_numbers(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, contact: &Contact) {
        let p = &pen.p;
        if pen.back_circle() {
            a.push(UiAction::Back);
        }
        let whole = rows::right(&pen.g) - LEFT;
        let part = whole * PORTRAIT_PART;
        let (cx, middle) = (LEFT + part / 2.0 - 12.0, Align2::CENTER_CENTER);
        let name = widgets::one_line(contact.name.chars());
        let room = part - 48.0;
        let (first, rest) = rows::two_lines(pen, &name, TITLE, room);
        let lines = if rest.is_empty() { 1.0 } else { 2.0 };
        let high = PORTRAIT + 30.0 + lines * 62.0;
        let top = DETAIL_CY - high / 2.0;
        let face = [cx, top + PORTRAIT / 2.0, PORTRAIT];
        people::monogram(pen, face, Some(&contact.name), None);
        let cy = top + PORTRAIT + 30.0 + 31.0;
        pen.bold(cx, cy, middle, first, TITLE, p.text, room + 2.0);
        pen.bold(cx, cy + 62.0, middle, rest, TITLE, p.text, room + 2.0);

        let numbers = numbers_of(contact);
        let count = numbers.len();
        let (left, right) = (LEFT + part, rows::right(&pen.g));
        // A few numbers stand beside the face, many fill the page.
        let least = frame::TOP;
        let top = (DETAIL_CY - PERSON_ROW * count as f32 / 2.0).max(least);
        let frame = Frame::down(pen, left, least - EDGE, top).of(PERSON_ROW, count);
        let list = self.roll_page(pen, frame, true);
        let ink = &pen.clipped(list.seen);
        for index in list.shown() {
            let number = numbers[index];
            let y = list.first() + PERSON_ROW * index as f32;
            let r = area(left, y, right - left, PERSON_ROW);
            let response = list.reach(r).map(|part| ink.hit(part, ("number", index)));
            if let Some(response) = &response {
                ink.press(r.expand2(egui::vec2(EDGE, 0.0)), 22.0, response);
            }
            if index > 0 {
                pages::hairline(ink, left, right, y);
            }
            let cy = r.center().y;
            ink.icon(IconKind::Phone, right - 30.0, cy, 44.0, p.accent);
            let shown = format::phone_number(&number.number);
            let label = first_large(&number.label);
            let start = Align2::LEFT_CENTER;
            if label.is_empty() {
                ink.text(
                    left,
                    cy,
                    start,
                    &shown,
                    CONTROL,
                    p.text,
                    right - 80.0 - left,
                );
            } else {
                let end = right - 80.0;
                let wide = pen.width(&shown, CONTROL).min((end - left) * 0.66);
                let align = Align2::RIGHT_CENTER;
                ink.text(end, cy, align, &shown, CONTROL, p.text_dim, wide + 2.0);
                let room = end - wide - 28.0 - left;
                ink.text(left, cy, start, &label, CONTROL, p.text, room);
            }
            if response.is_some_and(|r| r.clicked()) {
                self.dial(number.number.clone(), a);
            }
        }
    }

    /// The phone book without a name: why, and what helps.
    fn draw_no_contacts(
        &mut self,
        pen: &Pen<'_>,
        a: &mut Vec<UiAction>,
        page: &mut ContactsPage,
        connected: bool,
        now_ms: u64,
    ) {
        if !connected {
            if pages::not_connected("contacts").draw(pen) {
                a.push(UiAction::Open(Screen::Bluetooth));
            }
            return;
        }
        let blank = Blank {
            sign: IconKind::Artist,
            title: "No contacts",
            sentence: "",
            button: None,
        };
        // With an answer there is nothing to wait for.
        if self.state.no_contacts {
            if !self.contact_filter.trim().is_empty() {
                let nobody = Blank {
                    sign: IconKind::Search,
                    title: "No results",
                    sentence: "No contact has this name.",
                    button: Some("Show all contacts"),
                };
                if nobody.draw(pen) {
                    self.clear_filter(a);
                    page.empty_ms = now_ms;
                }
                return;
            }
            if let Some(sentence) = contacts_trouble(self.state.call.contacts) {
                let button = Some("Show the iPhone");
                let trouble = Blank {
                    sentence,
                    button,
                    ..blank
                };
                if trouble.draw(pen) {
                    a.push(UiAction::Open(Screen::Bluetooth));
                }
                return;
            }
        }
        let wait = Wait::follow(pen.ui.ctx(), now_ms.saturating_sub(page.empty_ms));
        if wait != Wait::Button && self.contact_filter.trim().is_empty() {
            // The field is there from the start, and takes no taps yet.
            let whole = field_place(pen);
            search_field(pen, whole, whole.right(), "", None, false);
        }
        match wait {
            Wait::Nothing => {}
            Wait::Shapes | Wait::Words => {
                pages::row_shapes(pen, UNDER + LETTER_HIGH, false);
            }
            Wait::Button => {
                let late = Blank {
                    title: "Waiting for your contacts",
                    sentence: "Keep your iPhone unlocked for a moment.",
                    button: Some("Try again"),
                    ..blank
                };
                if late.draw(pen) {
                    page.empty_ms = now_ms;
                    self.search_contacts(a);
                }
            }
        }
    }

    /// The name filter with its keyboard: the field (with End while a call is up) at
    /// the top, the contacts that match what is typed so far, and the keyboard at the
    /// bottom. Done on it asks the daemon for the filtered list.
    pub(super) fn draw_contact_filter(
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
        let ends = in_call && button("End call", Look::Danger, 230.0);
        if ends && self.guard.may_end(self.motion.now()) {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::HangUp)));
        }
        let mut input = pen.g.rect(field);
        // During a call the microphone belongs to the call.
        if !in_call {
            let filter = self.contact_filter.clone();
            let target = Target::Contacts;
            self.draw_mic(pen.ui, l, p, &mut input, target, &filter, now_ms);
        }
        // The field that was tapped, now with a cursor.
        let place = pen.g.back(input);
        let end = place.right();
        search_field(pen, place, end, &self.contact_filter, None, true);

        // The contacts already on screen, narrowed as the name is typed.
        self.follow_book();
        let keyboard = pen.g.back(geometry.keyboard);
        let room = Rect::from_min_max(
            pos2(field.left(), (field.bottom() + EDGE).max(frame::TOP)),
            pos2(keyboard.right(), keyboard.top() - EDGE),
        );
        let matches = self.book.matches(&self.contact_filter).to_vec();
        let seen = room.expand2(egui::vec2(EDGE, 0.0));
        // Whole rows only: a name cut by the keys looks like a fault.
        let row = room.height() / (room.height() / PERSON_ROW).floor().max(1.0);
        let frame = Frame::within(seen).of(row, matches.len());
        let rolled = self.roll_page(pen, frame, true);
        let ink = &pen.clipped(rolled.seen);
        let mut tapped = None;
        for slot in rolled.shown() {
            let y = rolled.first() + row * slot as f32;
            let r = area(room.left(), y, room.width(), row);
            let who = matches[slot];
            let contact = &self.state.contacts[who];
            if draw_contact(ink, r, rolled.reach(r), slot > 0, contact, slot) {
                tapped = Some(who);
            }
        }
        if let Some(who) = tapped {
            self.choose_contact(who, a);
            // A tap that came too early changes nothing.
            close |= self.contact_shown.is_some() || self.guard.dialled().is_some();
        }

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
    pub(super) fn close_contact_filter(&mut self, a: &mut Vec<UiAction>) {
        self.contact_filter_open = false;
        // Names come where the keys were.
        self.guard.note_page(self.motion.now());
        self.list = List::default();
        self.contacts_at = 0.0;
        self.repeat.release();
        self.state.no_contacts = false;
        self.search_contacts(a);
    }
}

/// Where the field takes taps while the keyboard is away.
fn field_place(pen: &Pen<'_>) -> Rect {
    area(LEFT, frame::TOP, rows::right(&pen.g) - LEFT, MIN_TOUCH)
}

/// The round field to search, in the middle of `whole`, with `typed` in it up to `end`.
/// It is the same with the keyboard and without; only then it has a cursor.
fn search_field(
    pen: &Pen<'_>,
    whole: Rect,
    end: f32,
    typed: &str,
    response: Option<&Response>,
    cursor: bool,
) {
    let p = &pen.p;
    let (cy, radius) = (whole.center().y, FIELD_HIGH / 2.0);
    let shown = around(whole.center().x, cy, whole.width(), FIELD_HIGH);
    pen.fill(shown, radius, p.raised);
    pen.edge(shown, radius);
    if let Some(response) = response {
        pen.press(shown, radius, response);
    }
    pen.icon(IconKind::Search, whole.left() + 46.0, cy, 38.0, p.text_dim);
    let (x, start) = (whole.left() + 80.0, Align2::LEFT_CENTER);
    let room = end - 24.0 - x;
    // While one types, the end of a long text stays in sight.
    let size = pen.g.text(CONTROL);
    let tail = widgets::fit_tail(&pen.painter, typed, size, pen.g.px(room));
    let text = if cursor { tail.as_str() } else { typed };
    let mut after = 0.0;
    if text.is_empty() {
        let x = if cursor { x + 8.0 } else { x };
        pen.text(x, cy, start, "Search", CONTROL, p.text_dim, room);
    } else {
        pen.text(x, cy, start, text, CONTROL, p.text, room + 2.0);
        after = pen.width(text, CONTROL) + 4.0;
    }
    if cursor {
        pen.fill(around(x + after, cy, 3.0, 44.0), 1.5, p.accent);
    }
}

/// A contact: the name, and how many numbers there are to pick from. `part` of the
/// row takes the tap, if any.
fn draw_contact(
    pen: &Pen<'_>,
    r: Rect,
    part: Option<Rect>,
    line: bool,
    contact: &Contact,
    index: usize,
) -> bool {
    let numbers = numbers_of(contact);
    let digits = numbers.first().map(|n| n.number.as_str());
    let name = who(Some(&contact.name), digits, "No name");
    let count = format!("{} numbers", numbers.len());
    let end = match numbers.len() {
        0 => "No number",
        1 => "",
        _ => &count,
    };
    let row = Person {
        name: &name,
        letters: Some(&contact.name),
        end,
        leads_on: numbers.len() > 1,
        ..Person::default()
    };
    let part = part.filter(|_| !numbers.is_empty());
    let response = part.map(|part| pen.hit(part, ("row", index, &contact.name)));
    pages::person(pen, r, line, &row, response.as_ref());
    response.is_some_and(|r| r.clicked())
}

/// The letters between the names. That of the names at the top stays in sight until
/// the next one pushes it away.
fn draw_letters(pen: &Pen<'_>, book: &Book, top: f32, seen: Rect, right: f32) {
    let first = book.section_at(seen.top() - top);
    for (n, section) in book.sections.iter().enumerate().skip(first) {
        let mut y = top + section.top;
        if y >= seen.bottom() {
            break;
        }
        if n == first {
            let next = book.sections.get(n + 1).map_or(f32::MAX, |s| top + s.top);
            y = y.max(seen.top()).min(next - LETTER_HIGH);
            // The names go below it.
            let ground = area(LEFT - EDGE, y, right - LEFT + EDGE * 2.0, LETTER_HIGH);
            pen.fill(ground, 0.0, pen.p.background);
        }
        let (cy, left) = (y + LETTER_HIGH / 2.0 + 4.0, Align2::LEFT_CENTER);
        let letter = section.letter.to_string();
        let ink = pen.p.text_dim;
        pen.bold(LEFT + 6.0, cy, left, &letter, SMALL_TEXT, ink, 90.0);
    }
}

/// Where the strip takes the finger.
fn strip_place(pen: &Pen<'_>) -> Rect {
    let bottom = pen.g.height - EDGE;
    area(pen.g.width - STRIP_WIDE, UNDER, STRIP_WIDE, bottom - UNDER)
}

/// The strip of letters. It lights the section at the `top` of the list, or the one
/// the finger chose (`held`), which a bubble beside the finger shows.
fn draw_strip(pen: &Pen<'_>, book: &Book, top: usize, held: Option<(usize, f32)>) {
    let p = &pen.p;
    let r = strip_place(pen);
    let cx = pen.g.width - STRIP_RIGHT;
    let middle = Align2::CENTER_CENTER;
    let each = (r.height() - STRIP_END * 2.0) / STRIP.len() as f32;
    let cy = |place: f32| r.top() + STRIP_END + each * (place + 0.5);
    if held.is_some() {
        let ground = around(cx, r.center().y, STRIP_PILL, r.height());
        pen.fill(ground, STRIP_PILL / 2.0, p.raised);
    }
    let chosen = held.map_or(top, |(section, _)| section);
    let Some(section) = book.sections.get(chosen) else {
        return;
    };
    let (marked, whole) = people::strip_mark(section.letter);
    for (n, (letter, _)) in STRIP.iter().enumerate() {
        let on = n == marked;
        let ink = if on && whole { p.text } else { p.text_dim };
        let letter = letter.to_string();
        pen.text(cx, cy(n as f32), middle, &letter, SMALL_TEXT, ink, 60.0);
        if n + 1 < STRIP.len() {
            // A letter between two lights their dot.
            let (across, ink) = if on && !whole {
                (12.0, p.text)
            } else {
                (6.0, p.text_dim.gamma_multiply(0.7))
            };
            let at = pen.g.at(cx, cy(n as f32 + 0.5));
            pen.painter.circle_filled(at, pen.g.px(across / 2.0), ink);
        }
    }
    let Some((_, y)) = held else {
        return;
    };
    let cx = r.left() - BUBBLE / 2.0 - 8.0;
    let cy = y.clamp(r.top() + BUBBLE / 2.0, r.bottom() - BUBBLE / 2.0);
    // The strongest thing on the page while the finger slides.
    pen.fill(around(cx, cy, BUBBLE, BUBBLE), BUBBLE / 2.0, p.text);
    let letter = section.letter.to_string();
    pen.bold(cx, cy, middle, &letter, BUBBLE_TEXT, p.background, BUBBLE);
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    #[ignore = "only measures"]
    fn time_to_scroll_a_whole_phone_book() {
        let mut app = crate::ui::testing::demo_sized("1920x882");
        app.open(Screen::Phone);
        app.stack.phone = crate::screen::PhoneTab::Contacts;
        app.state.contacts = (0..828)
            .map(|n| Contact {
                name: format!("{} Demo {n}", char::from(b'A' + (n * 7 % 26) as u8)),
                numbers: vec![carlink_core::PhoneNumber {
                    label: "mobile".into(),
                    number: format!("+1512555{n:04}"),
                }],
                address: None,
            })
            .collect();
        let (l, palette) = (app.layout(1920, 882), app.palette());
        let ctx = egui::Context::default();
        let mut longest = 0.0_f64;
        let begin = std::time::Instant::now();
        const PICTURES: usize = 300;
        for n in 0..PICTURES {
            app.list.put(n as f32 * 137.0);
            let one = std::time::Instant::now();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.draw_phone(ui, &l, &palette, &mut Vec::new(), n as u64 * 33);
            });
            out.textures_delta.clear();
            let shapes = ctx.tessellate(out.shapes, 1.0);
            assert!(!shapes.is_empty());
            if n > 0 {
                longest = longest.max(one.elapsed().as_secs_f64() * 1e3);
            }
        }
        let each = begin.elapsed().as_secs_f64() * 1e3 / PICTURES as f64;
        assert!(longest < 33.0, "{each:.2} ms each, {longest:.2} ms at most");
    }
}
