//! The people one calls most: the favourites as large round pictures, and the last
//! calls below each other. One tap calls.
//!
//! The iPhone has a switch for each of the two lists. While one is off, its page says
//! so and how to turn it on.

use std::hash::{Hash, Hasher};
use std::time::Duration;

use egui::{Align2, Rect};

use carlink_core::ipc::CallCommand;
use carlink_core::{Contact, ContactsRead, PhoneNumber, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::IconKind;
use crate::screen::grid::{Pen, area};
use crate::screen::{PhoneTab, Screen};
use crate::sizes::phone::{FACE, FACE_CELL, LEFT, PERSON_ROW};
use crate::sizes::{CONTROL, SMALL_TEXT, frame};
use crate::state::RecentCall;
use crate::ui::pages::{self, Blank, Faces, Person};
use crate::ui::people::{Steady, monogram, number_key};
use crate::ui::phone::{contact_of, first_large, numbers_of, who};
use crate::ui::roll::{Frame, TOP_BAR};
use crate::ui::search::rows::{self, Wait};
use crate::ui::widgets;

/// Between a favourite and the next one below it, for the finger.
const BELOW_FACE: f32 = 12.0;
/// Longest the places of a list are kept free for it, ms.
const KEEP_FREE_MS: u64 = 30_000;
/// After the page has moved by itself a tap does nothing for this long, ms: the
/// finger was on its way to something else.
const MOVED_MS: u64 = 500;

/// The memory of a page, from picture to picture.
#[derive(Debug, Clone, Copy, Default)]
struct Memory {
    /// Since when the first answer of this phone is awaited.
    waiting_ms: Option<u64>,
    /// Who is where.
    places: Option<u64>,
    moved_ms: Option<u64>,
}

/// A list that is not there, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Missing {
    /// Nothing is known yet.
    Waiting,
    /// The phone keeps the list to itself: its switch is off.
    NotShared,
    /// The phone sent a list without entries. Its switch may be off, or there are none.
    SentNone,
    /// The phone did not answer.
    NoAnswer,
}

/// What a list without entries means.
pub(super) fn missing(read: ContactsRead) -> Option<Missing> {
    Some(match read {
        ContactsRead::Read => return None,
        ContactsRead::NotYet => Missing::Waiting,
        // A list that the phone keeps to itself can also end in a plain failure.
        ContactsRead::Refused | ContactsRead::SwitchOff | ContactsRead::Failed => {
            Missing::NotShared
        }
        ContactsRead::Empty => Missing::SentNone,
        ContactsRead::NotReady | ContactsRead::LinkTaken | ContactsRead::Timeout => {
            Missing::NoAnswer
        }
    })
}

/// A switch on the phone may be why there is nothing.
pub(super) fn switch_may_be_off(read: ContactsRead) -> bool {
    matches!(missing(read), Some(Missing::NotShared | Missing::SentNone))
}

/// The number that a tap on a favourite calls: the mobile phone, else the first.
fn best_number(contact: &Contact) -> Option<&PhoneNumber> {
    let numbers = numbers_of(contact);
    let mobile = numbers.iter().find(|n| n.label == "mobile");
    mobile.or(numbers.first()).copied()
}

/// The favourites that can be called, each once.
fn favourites(all: &[Contact]) -> Vec<(String, PhoneNumber)> {
    let mut out: Vec<(String, PhoneNumber)> = Vec::new();
    for contact in all {
        let Some(number) = best_number(contact) else {
            continue;
        };
        let name = who(Some(&contact.name), Some(&number.number), "No name");
        let entry = (name, number.clone());
        if !out.contains(&entry) {
            out.push(entry);
        }
    }
    out
}

/// Calls with the same person right after each other.
#[derive(Debug, PartialEq)]
struct Joined {
    /// The newest of them.
    call: RecentCall,
    count: usize,
}

/// Joins what follows on each other. Only calls that all were missed count as one
/// that was: a call that was answered after two tries is no missed one.
fn joined(calls: Vec<RecentCall>) -> Vec<Joined> {
    let key = |call: &RecentCall| {
        let number = call.number.as_deref().map(number_key);
        number.filter(|n| !n.is_empty())
    };
    let mut out: Vec<Joined> = Vec::new();
    for call in calls {
        if let Some(last) = out.last_mut() {
            let name = |call: &RecentCall| call.name.clone().filter(|n| !n.trim().is_empty());
            let same = match (name(&last.call), name(&call)) {
                (Some(one), Some(other)) => one == other,
                (None, None) => key(&call).is_some() && key(&last.call) == key(&call),
                _ => false,
            };
            if same && last.call.missed == call.missed {
                last.count += 1;
                continue;
            }
        }
        out.push(Joined { call, count: 1 });
    }
    out
}

/// Who is where on a page: another one in the same place is another number to call.
fn places<T: Hash>(people: impl Iterator<Item = T>) -> u64 {
    let mut hasher = Steady::default();
    for one in people {
        one.hash(&mut hasher);
    }
    hasher.finish()
}

/// Why a page is empty.
#[derive(Debug, Clone, Copy)]
struct Empty {
    list: PhoneTab,
    why: Option<Missing>,
    /// Somebody has just asked again.
    asking: bool,
}

impl Empty {
    /// What is said. `None` while the answer may still come.
    fn blank(self) -> Blank<'static> {
        let ask = Some("Ask again");
        let stars = self.list == PhoneTab::Favourites;
        let sign = if stars {
            IconKind::Star
        } else {
            IconKind::Clock
        };
        let blank = |title, sentence, button| Blank {
            sign,
            title,
            sentence,
            button,
        };
        match self.why {
            None if stars => blank(
                "No favorites",
                "Add them in the Phone app of your iPhone.",
                None,
            ),
            None => blank("No recent calls", "Your last calls will be here.", None),
            Some(_) if self.asking => blank("Asking your iPhone", "Keep it unlocked.", None),
            Some(why @ (Missing::NotShared | Missing::SentNone)) => blank(
                match (why, stars) {
                    (Missing::SentNone, true) => "Your iPhone sent no favorites",
                    (Missing::SentNone, false) => "Your iPhone sent no recent calls",
                    (_, true) => "Favorites are not shared",
                    (_, false) => "Recents are not shared",
                },
                if stars {
                    "Turn on Phone Favorites in your iPhone's Bluetooth settings."
                } else {
                    "Turn on Phone Recents in your iPhone's Bluetooth settings."
                },
                ask,
            ),
            Some(Missing::NoAnswer | Missing::Waiting) => blank(
                "Your iPhone did not answer",
                "Unlock it and ask again.",
                ask,
            ),
        }
    }
}

impl ShellApp {
    /// The people one calls most, as large round pictures.
    pub(super) fn draw_favourites(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, now_ms: u64) {
        let people = favourites(&self.state.phone_lists.favourites);
        let places = places(people.iter().map(|(name, number)| (name, &number.number)));
        let ready = self.has_settled(pen, PhoneTab::Favourites, places, now_ms);
        if people.is_empty() {
            return self.draw_empty(pen, a, PhoneTab::Favourites, now_ms);
        }
        let faces = Faces::of(pen, people.len());
        let (columns, wide) = (faces.columns, faces.wide);
        let count = people.len().div_ceil(columns);
        let frame = Frame::down(pen, LEFT, TOP_BAR, faces.top);
        let list = self.roll_page(pen, frame.of(FACE_CELL.y, count), true);
        let ink = &pen.clipped(list.seen);
        let shown = list.shown();
        let shown = shown.start * columns..(shown.end * columns).min(people.len());
        for index in shown {
            let (name, number) = &people[index];
            let x = faces.left + wide * (index % columns) as f32;
            let y = list.first() + FACE_CELL.y * (index / columns) as f32;
            let high = faces.face - FACE + FACE_CELL.y - BELOW_FACE;
            let r = area(x, y, wide, high);
            // A press that began on somebody else must not end as a call to this one.
            let salt = ("favourite", index, &number.number);
            let response = list.reach(r).map(|part| ink.hit(part, salt));
            let cx = r.center().x;
            let face = [cx, y + faces.face / 2.0, faces.face];
            monogram(ink, face, Some(name), response.as_ref());
            let (middle, room) = (Align2::CENTER_CENTER, wide - 32.0);
            let p = &pen.p;
            // A long name goes on below: two of one family must not look the same.
            let name = widgets::one_line(name.chars());
            let fits = |line: &str| pen.width(line, CONTROL) <= room;
            let (first, rest) = rows::split_line(&name, fits);
            for (line, words) in [first, rest].into_iter().enumerate() {
                let cy = faces.line(y, line);
                ink.text(cx, cy, middle, words, CONTROL, p.text, room + 2.0);
            }
            let label = first_large(&number.label);
            let cy = faces.line(y, if rest.is_empty() { 1 } else { 2 });
            ink.text(cx, cy, middle, &label, SMALL_TEXT, p.text_dim, room);
            if response.is_some_and(|r| r.clicked()) && ready {
                self.dial(number.number.clone(), a);
            }
        }
    }

    /// The last calls, the newest first.
    pub(super) fn draw_recents(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, now_ms: u64) {
        let calls = joined(self.state.calls());
        // The time of the newest one only moves the number at its end.
        let places = places(calls.iter().map(|c| (&c.call.name, &c.call.number)));
        let ready = self.has_settled(pen, PhoneTab::Recents, places, now_ms);
        if calls.is_empty() {
            return self.draw_empty(pen, a, PhoneTab::Recents, now_ms);
        }
        self.follow_book();
        let frame = Frame::down(pen, LEFT, TOP_BAR, frame::TOP);
        let list = self.roll_page(pen, frame.of(PERSON_ROW, calls.len()), true);
        let ink = &pen.clipped(list.seen);
        let now = crate::app::unix_ms();
        for index in list.shown() {
            let y = list.first() + PERSON_ROW * index as f32;
            let r = area(LEFT, y, rows::right(&pen.g) - LEFT, PERSON_ROW);
            let tapped = self.draw_recent(ink, r, list.reach(r), index, &calls[index], now);
            if tapped && ready {
                let number = calls[index].call.number.clone().unwrap_or_default();
                self.dial(number, a);
            }
        }
    }

    /// One of the last calls, a missed one in red. A tap calls back.
    fn draw_recent(
        &self,
        pen: &Pen<'_>,
        r: Rect,
        part: Option<Rect>,
        index: usize,
        joined: &Joined,
        now: u64,
    ) -> bool {
        let call = &joined.call;
        let number = call.number.as_deref().filter(|n| !n.trim().is_empty());
        // Whose number it is, and which of them.
        let known = number.and_then(|n| self.book.with_number(n));
        let known = known.and_then(|(who, which)| {
            let contact = self.state.contacts.get(who)?;
            Some((contact.name.as_str(), contact.numbers.get(which)?))
        });
        let favourite = || {
            let number = number?;
            let contact = contact_of(&self.state.phone_lists.favourites, number)?;
            let same = |n: &&PhoneNumber| number_key(&n.number) == number_key(number);
            Some((contact.name.as_str(), contact.numbers.iter().find(same)?))
        };
        let known = known.or_else(favourite);
        let theirs = call.name.as_deref().filter(|n| !n.trim().is_empty());
        let letters = theirs.or(known.map(|(name, _)| name));
        let name = who(letters, number, "Unknown caller");

        let kind = known.map(|(_, number)| first_large(&number.label));
        let kind = kind.filter(|kind| !kind.is_empty());
        let (sign, word) = match (call.missed, call.incoming) {
            _ if call.unsure => (None, "Call"),
            (true, _) => (Some(IconKind::Missed), "Missed"),
            (_, true) => (Some(IconKind::CallIn), "Incoming"),
            (_, false) => (Some(IconKind::CallOut), "Outgoing"),
        };
        // A missed call always says so: red alone is not enough.
        let word = match kind.as_deref() {
            Some(kind) if call.missed && !call.unsure => format!("{word}, {kind}"),
            kind => kind.unwrap_or(word).to_owned(),
        };
        // "Today" is not known while the clock is wrong.
        let when = call.at_unix_ms.filter(|_| self.state.clock_known());
        let when = when.map(|at| format::call_day(at, now, self.imperial()));
        let row = Person {
            name: &name,
            letters,
            count: joined.count,
            missed: call.missed,
            below: Some((sign, &word)),
            end: when.as_deref().unwrap_or_default(),
            leads_on: false,
        };
        // Without a number there is nobody to call back.
        // A press that began on somebody else must not end as a call to this one.
        let salt = ("call", index, number);
        let part = part.filter(|_| number.is_some());
        let response = part.map(|part| pen.hit(part, salt));
        pages::person(pen, r, index > 0, &row, response.as_ref());
        response.is_some_and(|r| r.clicked())
    }

    /// Whether a tap counts: a list that came, or a call, puts somebody else in the
    /// same place.
    fn has_settled(&self, pen: &Pen<'_>, tab: PhoneTab, places: u64, now_ms: u64) -> bool {
        let id = memory_of(tab);
        let ctx = pen.ui.ctx();
        let mut memory: Memory = ctx.data(|d| d.get_temp(id)).unwrap_or_default();
        if memory.places.is_some_and(|was| was != places) {
            memory.moved_ms = Some(now_ms);
        }
        memory.places = Some(places);
        ctx.data_mut(|d| d.insert_temp(id, memory));
        let moved = |at| now_ms.saturating_sub(at) < MOVED_MS;
        !memory.moved_ms.is_some_and(moved)
    }

    /// A page without anybody: pale shapes while the phone is asked, else why, and
    /// what helps.
    fn draw_empty(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, tab: PhoneTab, now_ms: u64) {
        let ctx = pen.ui.ctx();
        if !self.state.call.phone_connected {
            if pages::not_connected("favorites and calls").draw(pen) {
                a.push(UiAction::Open(Screen::Bluetooth));
            }
            return;
        }
        let lists = &self.state.phone_lists;
        let (read, asked) = if tab == PhoneTab::Favourites {
            (lists.favourites_read, lists.favourites_asked)
        } else {
            (lists.calls_read, lists.calls_asked)
        };
        let why = missing(read);
        let id = memory_of(tab);
        let mut memory: Memory = ctx.data(|d| d.get_temp(id)).unwrap_or_default();
        if why == Some(Missing::Waiting) {
            let since = *memory.waiting_ms.get_or_insert(now_ms);
            ctx.data_mut(|d| d.insert_temp(id, memory));
            let waited = now_ms.saturating_sub(since);
            // Not for ever: it may never answer.
            if waited < KEEP_FREE_MS {
                let left = KEEP_FREE_MS - waited + 1;
                ctx.request_repaint_after(Duration::from_millis(left));
                if Wait::follow(ctx, waited) == Wait::Nothing {
                } else if tab == PhoneTab::Favourites {
                    pages::face_shapes(pen);
                } else {
                    pages::row_shapes(pen, frame::TOP, true);
                }
                return;
            }
        } else if memory.waiting_ms.take().is_some() {
            ctx.data_mut(|d| d.insert_temp(id, memory));
        }
        let left = self.state.awaits_list(asked, now_ms);
        if let Some(left) = left {
            ctx.request_repaint_after(Duration::from_millis(left));
        }
        let empty = Empty {
            list: tab,
            why,
            asking: left.is_some(),
        };
        if empty.blank().draw(pen) {
            self.state.ask_lists(now_ms);
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::ReadLists)));
        }
    }
}

fn memory_of(tab: PhoneTab) -> egui::Id {
    egui::Id::unique(("calls-page", tab == PhoneTab::Favourites))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::{demo, take_targets, tap};
    use egui::pos2;

    fn number(label: &str, number: &str) -> PhoneNumber {
        PhoneNumber {
            label: label.into(),
            number: number.into(),
        }
    }

    fn contact(name: &str, numbers: Vec<PhoneNumber>) -> Contact {
        Contact {
            name: name.into(),
            numbers,
            address: None,
        }
    }

    /// The phone page of the demo in one of the sizes of the car.
    struct Page {
        app: ShellApp,
        ctx: egui::Context,
        width: u32,
        now: u64,
    }

    impl Page {
        fn new(width: u32) -> Self {
            let mut app = demo();
            app.open(Screen::Phone);
            app.pump(0);
            // It has been open for a while.
            app.guard = crate::ui::guard::Guard::default();
            Self {
                app,
                ctx: egui::Context::default(),
                width,
                now: 1_000,
            }
        }

        /// Draws once, and returns all words.
        fn words(&mut self) -> Vec<String> {
            let (l, palette) = (self.app.layout(self.width, 882), self.app.palette());
            take_targets();
            let mut out = self.ctx.run_ui(egui::RawInput::default(), |ui| {
                self.app
                    .draw_phone(ui, &l, &palette, &mut Vec::new(), self.now);
            });
            out.textures_delta.clear();
            let words = out.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            });
            words.collect()
        }

        fn says(&mut self, text: &str) -> bool {
            self.words().iter().any(|w| w.contains(text))
        }

        fn target(&mut self, what: &str) -> Option<Rect> {
            self.words();
            let all = take_targets();
            let found = all.into_iter().find(|(_, name)| name.contains(what));
            found.map(|(r, _)| r)
        }
    }

    #[test]
    fn a_favourite_is_called_with_one_tap() {
        for width in [1334, 1920] {
            let mut page = Page::new(width);
            let at = page.target("(\"favourite\", 0,").expect("a tile").center();
            let (l, palette) = (page.app.layout(width, 882), page.app.palette());
            let actions = tap(&l, at, |ui, a| {
                page.app.draw_phone(ui, &l, &palette, a, 1_000);
            });
            let dial = UiAction::Send(ShellCommand::Call(CallCommand::Dial {
                number: "+15125550123".into(),
            }));
            assert_eq!(actions, [dial], "{width}");
        }
    }

    #[test]
    fn a_favourite_calls_its_mobile_phone_and_is_there_once() {
        let two = vec![number("home", "5550101"), number("mobile", "5550102")];
        let ana = contact("Ana", two);
        let bo = contact("Bo", vec![number("work", "5550103")]);
        let nobody = contact("Mail only", vec![]);
        let all = [ana.clone(), nobody, ana, bo];
        let found = favourites(&all);
        let numbers: Vec<&str> = found.iter().map(|(_, n)| n.number.as_str()).collect();
        assert_eq!(numbers, ["5550102", "5550103"]);
        let many: Vec<Contact> = (0..20)
            .map(|i| contact("X", vec![number("", &format!("55501{i:02}"))]))
            .collect();
        assert_eq!(favourites(&many).len(), 20, "the list rolls");
    }

    #[test]
    fn calls_with_the_same_person_after_each_other_are_one_row() {
        let call = |name: Option<&str>, number: &str, missed: bool| RecentCall {
            name: name.map(Into::into),
            number: Some(number.into()),
            incoming: missed,
            missed,
            unsure: false,
            at_unix_ms: None,
        };
        let all = joined(vec![
            call(Some("Ana"), "5125550101", true),
            // Another of her numbers, and one more try.
            call(Some("Ana"), "5125550102", true),
            call(Some("Ana"), "5125550101", false),
            call(None, "+15125550103", false),
            call(None, "(512) 555-0103", false),
            call(Some("Ana"), "5125550101", false),
            call(None, "", false),
            call(None, "", false),
        ]);
        let counts: Vec<usize> = all.iter().map(|j| j.count).collect();
        assert_eq!(counts, [2, 1, 2, 1, 1, 1]);
        assert_eq!(all[0].call.number.as_deref(), Some("5125550101"));
        assert!(all[0].call.missed && !all[1].call.missed);
    }

    #[test]
    fn the_phone_opens_with_the_favourites_and_stays_where_one_was() {
        let mut app = demo();
        app.pump(0);
        let opened = |app: &mut ShellApp| {
            app.open(Screen::Home);
            app.open(Screen::Phone);
            app.stack.phone
        };
        assert_eq!(opened(&mut app), PhoneTab::Favourites);
        app.state.phone_lists.favourites.clear();
        app.state.phone_lists.favourites_read = ContactsRead::Empty;
        assert_eq!(opened(&mut app), PhoneTab::Recents);
        app.state.phone_lists.favourites_read = ContactsRead::NotYet;
        assert_eq!(
            opened(&mut app),
            PhoneTab::Favourites,
            "they may still come"
        );
        // Somebody chose another one.
        let mut page = Page::new(1334);
        let at = page
            .target("(\"tab\", \"Contacts\")")
            .expect("a tab")
            .center();
        let (l, palette) = (page.app.layout(1334, 882), page.app.palette());
        tap(&l, at, |ui, a| {
            page.app.draw_phone(ui, &l, &palette, a, 1_000);
        });
        page.app.contact_filter = "zed".into();
        assert_eq!(opened(&mut page.app), PhoneTab::Contacts);
        let all = page.app.sent.iter().rev().find_map(|c| match c {
            ShellCommand::Call(CallCommand::FindContacts { query, .. }) => Some(query.is_empty()),
            _ => None,
        });
        assert_eq!(all, Some(true), "not the names that were searched last");
        page.app.state.missed_calls = 1;
        page.app.pump(2_000);
        assert_eq!(page.app.stack.phone, PhoneTab::Recents, "a call was missed");
    }

    #[test]
    fn each_list_that_is_not_shared_says_so_and_how_to_turn_it_on() {
        for width in [1334, 1920] {
            let mut page = Page::new(width);
            page.app.state.recent_calls.clear();
            page.app.state.phone_lists.favourites.clear();
            page.app.state.phone_lists.favourites_read = ContactsRead::Empty;
            assert!(page.says("sent no favorites") && page.says("Turn on Phone Favorites"));
            assert!(page.target("Ask again").is_some());
            // The calls stay.
            page.app.stack.phone = PhoneTab::Recents;
            assert!(page.says("Mom"));
            page.app.state.phone_lists.calls.clear();
            page.app.state.phone_lists.calls_read = ContactsRead::SwitchOff;
            assert!(page.says("Recents are not shared") && page.says("Turn on Phone Recents"));
            assert!(!page.says("No recent calls"), "nobody knows that");
            page.app.state.phone_lists.calls_read = ContactsRead::Timeout;
            assert!(page.says("Your iPhone did not answer"));
            page.app.state.phone_lists.calls_read = ContactsRead::Read;
            assert!(page.says("No recent calls") && page.target("Ask again").is_none());
            page.app.state.call.phone_connected = false;
            assert!(page.says("Connect it to see your favorites and calls."));
        }
    }

    #[test]
    fn a_phone_that_never_answers_can_be_asked_again() {
        for tab in [PhoneTab::Favourites, PhoneTab::Recents] {
            let mut page = Page::new(1334);
            page.app.stack.phone = tab;
            page.app.state.recent_calls.clear();
            page.app.state.phone_lists = carlink_core::PhoneLists::default();
            // Pale shapes and no word meanwhile.
            for _ in 0..2 {
                assert!(!page.says("did not answer"));
                page.now += KEEP_FREE_MS / 2;
            }
            assert!(page.says("did not answer") && page.target("Ask again").is_some());
        }
    }

    #[test]
    fn a_tap_that_meets_a_list_that_just_moved_calls_nobody() {
        let mut page = Page::new(1334);
        let (l, palette) = (page.app.layout(1334, 882), page.app.palette());
        let at = page.target("(\"favourite\", 0,").expect("a face").center();
        let mut finger = crate::ui::music::frame_tests::Finger::default();
        let mut tap = |app: &mut ShellApp, at, now| {
            app.guard = crate::ui::guard::Guard::default();
            finger.tap(&l, at, |ui, a| app.draw_phone(ui, &l, &palette, a, now))
        };
        tap(&mut page.app, pos2(-9.0, -9.0), 1_000);
        page.app.state.phone_lists.favourites.remove(0);
        assert!(tap(&mut page.app, at, 2_000).is_empty());
        assert_eq!(tap(&mut page.app, at, 2_000 + MOVED_MS).len(), 1);
        // Two people have changed their places.
        page.app.state.phone_lists.favourites.swap(0, 1);
        assert!(tap(&mut page.app, at, 4_000).is_empty());
        assert_eq!(tap(&mut page.app, at, 4_000 + MOVED_MS).len(), 1);
        // Or one has another number.
        page.app.state.phone_lists.favourites[0].numbers[0].number = "5550177".into();
        assert!(tap(&mut page.app, at, 6_000).is_empty());
        // The same among the calls.
        page.app.stack.phone = PhoneTab::Recents;
        let at = pos2(500.0, 190.0);
        assert_eq!(tap(&mut page.app, at, 8_000).len(), 1);
        page.app.state.phone_lists.calls.remove(0);
        assert!(tap(&mut page.app, at, 9_000).is_empty());
        assert_eq!(tap(&mut page.app, at, 9_000 + MOVED_MS).len(), 1);
    }

    #[test]
    fn a_missed_call_says_so_in_words() {
        let mut page = Page::new(1334);
        page.app.stack.phone = PhoneTab::Recents;
        let words = page.words();
        // One of a known kind of number, and one of a caller without a name.
        for word in ["Missed, Home", "Missed"] {
            assert!(words.iter().any(|w| w == word), "{word}: {words:?}");
        }
    }

    #[test]
    fn a_long_name_goes_on_in_a_second_line() {
        for width in [1334, 1920] {
            let mut page = Page::new(width);
            let words = page.words();
            assert!(words.iter().any(|w| w == "Maximiliana"), "{words:?}");
            let rest = words.iter().find(|w| w.starts_with("Exampleton"));
            assert!(rest.is_some_and(|w| w.ends_with('…')), "{words:?}");
        }
    }

    #[test]
    fn favourites_that_fit_in_one_row_stand_in_the_middle() {
        let faces = |page: &mut Page| -> Vec<Rect> {
            page.words();
            let all = take_targets().into_iter();
            let faces = all.filter(|(_, name)| name.contains("(\"favourite\""));
            faces.map(|(r, _)| r).collect()
        };
        for (width, count) in [(1334, 3), (1334, 1), (1920, 5), (1920, 2)] {
            let mut page = Page::new(width);
            page.app.state.phone_lists.favourites.truncate(count);
            let all = faces(&mut page);
            assert_eq!(all.len(), count);
            let whole = all.iter().fold(all[0], |a, b| a.union(*b));
            let g = crate::screen::grid::Grid::new(&page.app.layout(width, 882));
            let whole = g.back(whole);
            let cx = (LEFT + rows::right(&g)) / 2.0;
            assert!(
                (whole.center().x - cx).abs() < 1.0,
                "{width} {count} {all:?}"
            );
            assert!((480.0..530.0).contains(&whole.center().y), "{whole:?}");
            assert!(whole.height() > 340.0, "they are larger");
        }
        // Many begin at the top, and nothing of one row lies on the next.
        let mut page = Page::new(1334);
        let lists = &mut page.app.state.phone_lists;
        for n in 0..9 {
            let more = contact("X", vec![number("", &format!("55501{n:02}"))]);
            lists.favourites.push(more);
        }
        let all = faces(&mut page);
        assert!(all[0].top() < 200.0 && all[3].top() >= all[0].bottom());
    }

    #[test]
    fn a_press_on_one_person_does_not_end_on_another() {
        for (what, tab) in [
            ("(\"favourite\", 0,", PhoneTab::Favourites),
            ("(\"call\", 0,", PhoneTab::Recents),
        ] {
            let mut page = Page::new(1334);
            page.app.stack.phone = tab;
            let (l, palette) = (page.app.layout(1334, 882), page.app.palette());
            let at = page.target(what).expect("a target").center();
            let ctx = egui::Context::default();
            // `true`: another person comes while the finger rests there.
            for (round, swapped) in [(1, false), (2, true)] {
                page.app.guard = crate::ui::guard::Guard::default();
                let mut actions = Vec::new();
                let button = |pressed| egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                // The finger is lifted long after the page has moved, so that a tap
                // counts again and only the press can tell the two apart.
                for (ms, event) in [
                    (0, Some(egui::Event::PointerMoved(at))),
                    (1_000, Some(button(true))),
                    (1_033, None),
                    (1_100 + MOVED_MS, Some(button(false))),
                ] {
                    if swapped && ms == 1_033 {
                        let lists = &mut page.app.state.phone_lists;
                        lists.favourites[0].numbers[0].number = "5550177".into();
                        lists.calls[0].number = Some("5550177".into());
                        page.app.state.recent_calls.clear();
                    }
                    let now = round * 10_000 + ms;
                    let input = egui::RawInput {
                        events: event.into_iter().collect(),
                        time: Some(now as f64 / 1_000.0),
                        ..egui::RawInput::default()
                    };
                    let mut out = ctx.run_ui(input, |ui| {
                        page.app.draw_phone(ui, &l, &palette, &mut actions, now);
                    });
                    out.textures_delta.clear();
                }
                assert_eq!(actions.len(), usize::from(!swapped), "{what}");
            }
        }
    }

    #[test]
    fn a_number_with_a_pause_is_dialled_as_the_phone_wrote_it() {
        let mut page = Page::new(1334);
        let office = "+1 512 555 0100,204";
        page.app.state.phone_lists.favourites[0].numbers = vec![number("work", office)];
        let at = page.target("(\"favourite\", 0,").expect("a tile").center();
        let (l, palette) = (page.app.layout(1334, 882), page.app.palette());
        let actions = tap(&l, at, |ui, a| {
            page.app.draw_phone(ui, &l, &palette, a, 1_000);
        });
        let dial = CallCommand::Dial {
            number: office.into(),
        };
        assert_eq!(actions, [UiAction::Send(ShellCommand::Call(dial))]);
    }

    #[test]
    fn the_page_asks_until_the_answer_is_there() {
        let mut page = Page::new(1334);
        page.app.stack.phone = PhoneTab::Recents;
        page.app.state.recent_calls.clear();
        let mut lists = carlink_core::PhoneLists {
            favourites_read: ContactsRead::SwitchOff,
            calls_read: ContactsRead::SwitchOff,
            ..Default::default()
        };
        let tell = |page: &mut Page, lists: &carlink_core::PhoneLists| {
            let event = carlink_core::ShellEvent::PhoneLists(lists.clone());
            let input = crate::state::ShellInput::Event(Box::new(event));
            page.app.state.apply(input, page.now);
        };
        tell(&mut page, &lists);
        assert!(page.says("Phone Recents") && !page.says("Asking"));
        page.app.state.ask_lists(page.now);
        lists.set_asked(true);
        tell(&mut page, &lists);
        // The phone book alone may take ten seconds.
        page.now += 30_000;
        assert!(page.says("Asking your iPhone") && page.target("Ask again").is_none());
        lists.calls_asked = false;
        tell(&mut page, &lists);
        assert!(page.target("Ask again").is_some());
    }
}
