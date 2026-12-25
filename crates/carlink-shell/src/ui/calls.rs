//! The first page of the phone: the favourites as large tiles, where one tap calls,
//! and the last calls below them.
//!
//! The iPhone has a switch for each of the two lists. While one is off, a calm
//! sentence says so and how to turn it on; the other list stays as it is.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use egui::{Align2, Rect};

use carlink_core::ipc::CallCommand;
use carlink_core::{Contact, ContactsRead, PhoneNumber, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::IconKind;
use crate::screen::Screen;
use crate::screen::grid::{Pen, area, around};
use crate::sizes::phone::{FAVOURITE, LEFT, ROW};
use crate::sizes::settings::GROUP_RADIUS;
use crate::sizes::{CONTROL, SMALL_TEXT, frame};
use crate::state::RecentCall;
use crate::ui::phone::{contact_of, first_large, numbers_of, who};
use crate::ui::search::rows::{self, Columns, Row, Wait};

/// The favourites on the page, in rows of three.
const MOST: usize = 6;
const IN_ROW: usize = 3;
/// A tile from this width on has the letters of the name in a circle.
const WITH_CIRCLE: f32 = 420.0;
/// Longest the places of the favourites are kept free for them, ms.
const KEEP_FREE_MS: u64 = 30_000;
/// After the page has moved by itself a tap does nothing for this long, ms: the
/// finger was on its way to something else.
const MOVED_MS: u64 = 500;

/// The page's memory, from picture to picture.
#[derive(Debug, Clone, Copy, Default)]
struct Memory {
    /// Since when the first answer of this phone is awaited.
    waiting_ms: Option<u64>,
    /// Where things are: the height of the upper part, and who is where.
    places: Option<(u32, u64)>,
    moved_ms: Option<u64>,
}

/// A list that is not there, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Missing {
    /// Nothing is known yet.
    Waiting,
    /// The phone shares nothing: its switch is off, or the list is empty.
    NotShared,
    /// The phone did not answer.
    NoAnswer,
}

/// What a list without entries means.
pub(super) fn missing(read: ContactsRead) -> Option<Missing> {
    Some(match read {
        ContactsRead::Read => return None,
        ContactsRead::NotYet => Missing::Waiting,
        // A list that the phone keeps to itself can also end in a plain failure.
        ContactsRead::Empty
        | ContactsRead::Refused
        | ContactsRead::SwitchOff
        | ContactsRead::Failed => Missing::NotShared,
        ContactsRead::NotReady | ContactsRead::LinkTaken | ContactsRead::Timeout => {
            Missing::NoAnswer
        }
    })
}

/// The way to `switches` on the iPhone.
fn way_to(switches: &str) -> String {
    format!(
        "On the iPhone open Settings > Bluetooth, tap (i) next to the car's name and turn on \
         {switches}."
    )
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
        if out.len() == MOST {
            break;
        }
    }
    out
}

/// Who is where on the page: another one in the same place is another number to call.
fn who_is_where(people: &[(String, PhoneNumber)], calls: &[RecentCall]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for (name, number) in people {
        (name, &number.number).hash(&mut hasher);
    }
    for call in calls {
        (&call.number, call.at_unix_ms).hash(&mut hasher);
    }
    hasher.finish()
}

/// The first letters of the first and the last word of a name.
pub(super) fn initials(name: &str) -> String {
    let mut words = name.split(|c: char| !c.is_alphanumeric());
    let mut letters = words.by_ref().filter_map(|w| w.chars().next());
    let first = letters.next();
    let last = letters.last();
    first
        .into_iter()
        .chain(last)
        .flat_map(char::to_uppercase)
        .collect()
}

/// The part of the calls that shows: `first` of them on the first page, where the
/// favourites are, and `more` on each page after it.
fn window(offset: usize, count: usize, first: usize, more: usize) -> std::ops::Range<usize> {
    if offset == 0 || count <= first {
        return 0..count.min(first);
    }
    let (first, more) = (first.max(1), more.max(1));
    let page = offset.min(count - 1).saturating_sub(first) / more;
    let start = first + page * more;
    start..(start + more).min(count)
}

impl ShellApp {
    /// Favourites and last calls.
    pub(super) fn draw_calls(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, now_ms: u64) {
        let ctx = pen.ui.ctx();
        let id = egui::Id::unique("calls-page");
        let mut memory: Memory = ctx.data(|d| d.get_temp(id)).unwrap_or_default();
        let calls = self.state.calls();
        let people = favourites(&self.state.phone_lists.favourites);
        let connected = self.state.call.phone_connected;
        let lists = &self.state.phone_lists;
        let no_people = missing(lists.favourites_read).filter(|_| people.is_empty());
        let no_calls = missing(lists.calls_read).filter(|_| calls.is_empty());

        // While the phone is asked the places stay free, so that nothing moves away
        // from under a finger. Not for ever: it may never answer.
        let asks = connected && [no_people, no_calls].contains(&Some(Missing::Waiting));
        let since = *memory.waiting_ms.get_or_insert(now_ms);
        if !asks {
            memory.waiting_ms = None;
        }
        let waited = now_ms.saturating_sub(since);
        let waits = asks && waited < KEEP_FREE_MS;
        if waits {
            ctx.request_repaint_after(Duration::from_millis(KEEP_FREE_MS - waited + 1));
        }

        let both_missing = connected
            && people.is_empty()
            && calls.is_empty()
            && matches!(
                (no_people, no_calls),
                (Some(p), Some(c)) if p != Missing::Waiting && c != Missing::Waiting
            );
        // The part above the calls: tiles, their free places, or one row of words.
        let pitch = FAVOURITE + frame::TILE_GAP;
        let hint = connected && no_people == Some(Missing::NotShared) && !both_missing;
        let free = waits && no_people == Some(Missing::Waiting);
        let upper = if !people.is_empty() {
            pitch * people.len().div_ceil(IN_ROW) as f32 - frame::TILE_GAP
        } else if free {
            pitch * 2.0 - frame::TILE_GAP
        } else if hint {
            ROW
        } else {
            0.0
        };
        let below = frame::TOP
            + if upper > 0.0 {
                upper + frame::GROUP_GAP
            } else {
                0.0
            };

        // A call that comes in, or a list that arrives, moves what is there, or puts
        // somebody else in the same place.
        let places = Some((upper as u32, who_is_where(&people, &calls)));
        if memory.places.is_some() && memory.places != places {
            memory.moved_ms = Some(now_ms);
        }
        memory.places = places;
        let moved = |at| now_ms.saturating_sub(at) < MOVED_MS;
        let ready = !memory.moved_ms.is_some_and(moved);

        let first = rows::page_rows(&pen.g, below);
        let more = rows::page_rows(&pen.g, frame::TOP);
        let range = window(self.list_offset, calls.len(), first, more);
        match pen.arrows(range.start > 0, range.end < calls.len()) {
            0 => {}
            1 => self.list_offset = range.end,
            _ if range.start <= first => self.list_offset = 0,
            _ => self.list_offset = range.start - more,
        }
        let top = if range.start == 0 { below } else { frame::TOP };
        if range.start == 0 && upper > 0.0 {
            // The tiles end where the rows do: before the arrows, if there are
            // any. Most phones have calls for more than one page.
            let s = pen.g.sizes;
            let right = if waits || calls.len() > range.len() {
                s.tile_x[1] + s.tile_width
            } else {
                rows::right(&pen.g)
            };
            let width = right - LEFT;
            if hint {
                let card = rows::card(pen, LEFT, frame::TOP, width, ROW);
                let row = Row::of(card, ROW, 0, 1);
                let asked = self.state.phone_lists.favourites_asked;
                let (title, below) = match self.state.awaits_list(asked, now_ms) {
                    Some(left) => {
                        ctx.request_repaint_after(Duration::from_millis(left));
                        ("Asking your iPhone for its favorites", "Keep it unlocked")
                    }
                    None => ("No favorites from your iPhone", "How to show them here"),
                };
                let below = Some(below);
                let sign = Some(IconKind::Smartphone);
                if row.draw(pen, title, below, pen.p.text, sign, "favourites-off") && ready {
                    a.push(UiAction::Open(Screen::Bluetooth));
                }
            } else {
                let wide = (width - frame::TILE_GAP * (IN_ROW - 1) as f32) / IN_ROW as f32;
                let place = |i: usize| {
                    let x = LEFT + (wide + frame::TILE_GAP) * (i % IN_ROW) as f32;
                    area(x, frame::TOP + pitch * (i / IN_ROW) as f32, wide, FAVOURITE)
                };
                for (i, (name, number)) in people.iter().enumerate() {
                    if draw_favourite(pen, place(i), i, name, number) && ready {
                        self.dial(number.number.clone(), a);
                    }
                }
                if free && Wait::follow(ctx, waited) != Wait::Nothing {
                    rows::shapes(pen, (0..MOST).map(place), GROUP_RADIUS);
                }
            }
        }

        if calls.is_empty() {
            let why = if both_missing { no_people } else { no_calls };
            let asking = self
                .state
                .awaits_list(self.state.phone_lists.calls_asked, now_ms);
            if let Some(left) = asking {
                ctx.request_repaint_after(Duration::from_millis(left));
            }
            let words = NoCalls {
                connected,
                why,
                both: both_missing,
                waits,
                asking: asking.is_some(),
            };
            match words.draw(pen, below, waited) {
                None => {}
                Some(Help::Connect) => a.push(UiAction::Open(Screen::Bluetooth)),
                Some(Help::Ask) => {
                    self.state.ask_lists(now_ms);
                    a.push(UiAction::Send(ShellCommand::Call(CallCommand::ReadLists)));
                }
            }
        }
        ctx.data_mut(|d| d.insert_temp(id, memory));

        let columns = Columns::new(pen, top, ROW, range.len(), calls.len());
        let now = crate::app::unix_ms();
        for (slot, index) in range.enumerate() {
            let tapped = self.draw_recent(pen, columns.row(slot), &calls[index], index, now);
            if tapped && ready {
                let number = calls[index].number.clone().unwrap_or_default();
                self.dial(number, a);
            }
        }
    }

    /// One of the last calls, a missed one in red. A tap calls back.
    fn draw_recent(
        &self,
        pen: &Pen<'_>,
        row: Row,
        call: &RecentCall,
        index: usize,
        now: u64,
    ) -> bool {
        let number = call.number.as_deref();
        // The daemon has named most of them: only for the others the whole phone book
        // is searched.
        let known = || contact_of(&self.state.contacts, number?).map(|c| c.name.as_str());
        let name = call.name.as_deref().or_else(known);
        let who = who(name, number, "Unknown caller");
        let (colour, sign) = if call.missed {
            (pen.p.danger, Some(IconKind::Missed))
        } else {
            (pen.p.text, None)
        };
        // "Today" is not known while the clock is wrong.
        let when = call.at_unix_ms.filter(|_| self.state.clock_known());
        let when = when.map(|at| format::call_time(at, now, self.imperial()));
        if number.is_none() {
            // Nobody to call back.
            row.show(pen, &who, when.as_deref(), colour, sign);
            return false;
        }
        // A press that began on somebody else must not end as a call to this one.
        let salt = ("call", index, number);
        row.draw(pen, &who, when.as_deref(), colour, sign, salt)
    }
}

/// What helps when there are no calls to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Help {
    /// To the page of the iPhone.
    Connect,
    /// Ask it again.
    Ask,
}

/// What is known when there are no calls to show.
#[derive(Debug, Clone, Copy)]
struct NoCalls {
    connected: bool,
    why: Option<Missing>,
    /// The favourites are missing too, for a reason of their own.
    both: bool,
    /// The answer may still come.
    waits: bool,
    /// Somebody has just asked again.
    asking: bool,
}

impl NoCalls {
    fn draw(self, pen: &Pen<'_>, top: f32, waited: u64) -> Option<Help> {
        let width = rows::right(&pen.g) - LEFT;
        let notice = |text: &str, button| rows::notice(pen, LEFT, top, width, text, button);
        if !self.connected {
            let text = "Connect your phone to see its favorites and calls.";
            return notice(text, Some("Connect a phone")).then_some(Help::Connect);
        }
        let what = if self.both {
            "favorites or recent calls"
        } else {
            "recent calls"
        };
        let text = match self.why {
            Some(Missing::Waiting) if self.waits => {
                match Wait::follow(pen.ui.ctx(), waited) {
                    Wait::Nothing => {}
                    Wait::Shapes => {
                        let s = pen.g.sizes;
                        let place = |n: usize| {
                            let y = top + ROW * (n / 2) as f32;
                            area(s.tile_x[n % 2], y, s.tile_width, ROW - 12.0)
                        };
                        let count = rows::page_rows(&pen.g, top).min(MOST);
                        rows::shapes(pen, (0..count).map(place), GROUP_RADIUS);
                    }
                    Wait::Words | Wait::Button => {
                        notice("Waiting for the calls of your iPhone.", None);
                    }
                }
                return None;
            }
            None | Some(Missing::Waiting) => {
                notice("No recent calls.", None);
                return None;
            }
            _ if self.asking => {
                notice("Asking your iPhone. Keep it unlocked.", None);
                return None;
            }
            Some(Missing::NotShared) => {
                let switches = if self.both {
                    "Phone Favorites and Phone Recents"
                } else {
                    "Phone Recents"
                };
                format!("Your iPhone shares no {what}. {}", way_to(switches))
            }
            Some(Missing::NoAnswer) => {
                format!("Your iPhone did not answer when asked for its {what}.")
            }
        };
        notice(&text, Some("Ask again")).then_some(Help::Ask)
    }
}

/// A favourite: the name in up to two lines, and which phone rings.
fn draw_favourite(pen: &Pen<'_>, r: Rect, index: usize, name: &str, number: &PhoneNumber) -> bool {
    let p = &pen.p;
    // A press that began on somebody else must not end as a call to this one.
    let response = pen.hit(r, ("favourite", index, &number.number));
    pen.fill(r, GROUP_RADIUS, p.raised);
    pen.press(r, GROUP_RADIUS, &response);
    let mut x = r.left() + 28.0;
    if r.width() >= WITH_CIRCLE {
        let (cx, cy) = (x + 50.0, r.center().y);
        pen.fill(around(cx, cy, 100.0, 100.0), 50.0, p.surface_hi);
        let (letters, middle) = (initials(name), Align2::CENTER_CENTER);
        if letters.is_empty() {
            pen.icon(IconKind::Artist, cx, cy, 56.0, p.text);
        } else {
            pen.bold(cx, cy, middle, &letters, CONTROL, p.text, 90.0);
        }
        x += 100.0 + 26.0;
    }
    let (left, room) = (Align2::LEFT_CENTER, r.right() - 24.0 - x);
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let (first, rest) = rows::two_lines(pen, &name, CONTROL, room);
    let label = first_large(&number.label);
    let mut lines = vec![(first, CONTROL, p.text)];
    if !rest.is_empty() {
        lines.push((rest, CONTROL, p.text));
    }
    if !label.is_empty() {
        lines.push((&label, SMALL_TEXT, p.text_dim));
    }
    let pitch = 46.0;
    let mut y = r.center().y - pitch * (lines.len() - 1) as f32 / 2.0;
    for (text, size, ink) in lines {
        if size == CONTROL {
            pen.bold(x, y, left, text, size, ink, room + 2.0);
        } else {
            pen.text(x, y, left, text, size, ink, room);
        }
        y += pitch;
    }
    response.clicked()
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
        assert_eq!(favourites(&many).len(), MOST);
    }

    #[test]
    fn the_circle_has_the_first_and_the_last_letter() {
        for (name, letters) in [
            ("Ana Maria Lopez", "AL"),
            ("mom", "M"),
            ("", ""),
            ("+1 555", "15"),
            ("Dr. B. Featherstone-Haugh", "DH"),
        ] {
            assert_eq!(initials(name), letters);
        }
    }

    #[test]
    fn the_pages_hold_every_call_once() {
        for (count, first, more) in [(0, 6, 12), (5, 6, 12), (6, 6, 12), (50, 6, 12), (13, 2, 4)] {
            let mut seen = Vec::new();
            let mut offset = 0;
            loop {
                let page = window(offset, count, first, more);
                offset = page.end;
                seen.extend(page);
                if offset >= count {
                    break;
                }
            }
            assert_eq!(seen, (0..count).collect::<Vec<_>>());
        }
        // A list that got shorter shows its last page.
        assert_eq!(window(40, 10, 6, 12), 6..10);
    }

    #[test]
    fn each_list_that_is_not_shared_says_so_and_how_to_turn_it_on() {
        for width in [1334, 1920] {
            let mut page = Page::new(width);
            page.app.state.recent_calls.clear();
            page.app.state.phone_lists.favourites.clear();
            page.app.state.phone_lists.favourites_read = ContactsRead::Empty;
            // The calls stay, and the way is one tap away.
            assert!(page.says("No favorites from your iPhone") && page.says("Mom"));
            assert!(page.target("favourites-off").is_some());
            page.app.state.phone_lists.calls.clear();
            page.app.state.phone_lists.calls_read = ContactsRead::SwitchOff;
            assert!(page.says("Phone Favorites and Phone Recents"));
            assert!(!page.says("No favorites from your iPhone"), "said once");
            assert!(page.target("Ask again").is_some());
            page.app.state.phone_lists.calls_read = ContactsRead::Timeout;
            page.app.state.phone_lists.favourites = vec![contact("Ana", vec![number("", "555")])];
            assert!(page.says("Your iPhone did not answer") && page.says("Ana"));
            page.app.state.phone_lists.calls_read = ContactsRead::Read;
            assert!(page.says("No recent calls."));
            page.app.state.phone_lists.favourites.clear();
            page.app.state.call.phone_connected = false;
            assert!(page.says("Connect your phone to see its favorites and calls."));
        }
    }

    #[test]
    fn the_places_of_the_favourites_stay_free_while_the_phone_is_asked() {
        let mut page = Page::new(1334);
        let places = |page: &mut Page| page.target("(\"call\", 0,").expect("a call").top();
        let six = {
            let lists = &mut page.app.state.phone_lists;
            let last = lists.favourites[0].clone();
            lists.favourites.push(contact("Sixth", last.numbers));
            places(&mut page)
        };
        let kept = std::mem::take(&mut page.app.state.phone_lists.favourites);
        page.app.state.phone_lists.favourites_read = ContactsRead::NotYet;
        page.now += 1_000;
        assert_eq!(places(&mut page), six);
        page.app.state.phone_lists.favourites = kept;
        assert_eq!(places(&mut page), six);
        // A phone that never answers does not keep them for ever.
        page.app.state.phone_lists.favourites.clear();
        places(&mut page);
        page.now += KEEP_FREE_MS;
        assert!(places(&mut page) < six);
    }

    #[test]
    fn a_tap_that_meets_a_list_that_just_moved_calls_nobody() {
        let mut page = Page::new(1334);
        let (l, palette) = (page.app.layout(1334, 882), page.app.palette());
        let at = page.target("(\"favourite\", 0,").expect("a tile").center();
        let mut finger = crate::ui::music::frame_tests::Finger::default();
        let mut tap = |app: &mut ShellApp, at, now| {
            app.guard = crate::ui::guard::Guard::default();
            finger.tap(&l, at, |ui, a| app.draw_phone(ui, &l, &palette, a, now))
        };
        tap(&mut page.app, pos2(-9.0, -9.0), 1_000);
        page.app.state.phone_lists.calls.remove(0);
        assert!(tap(&mut page.app, at, 2_000).is_empty());
        assert_eq!(tap(&mut page.app, at, 2_000 + MOVED_MS).len(), 1);
        // The same places, but two people have changed theirs.
        page.app.state.phone_lists.favourites.swap(0, 1);
        assert!(tap(&mut page.app, at, 4_000).is_empty());
        assert_eq!(tap(&mut page.app, at, 4_000 + MOVED_MS).len(), 1);
        // Or one has another number.
        page.app.state.phone_lists.favourites[0].numbers[0].number = "5550177".into();
        assert!(tap(&mut page.app, at, 6_000).is_empty());
    }

    #[test]
    fn a_press_on_one_person_does_not_end_on_another() {
        for what in ["(\"favourite\", 0,", "(\"call\", 0,"] {
            let mut page = Page::new(1334);
            let (l, palette) = (page.app.layout(1334, 882), page.app.palette());
            let at = page.target(what).expect("a target").center();
            let ctx = egui::Context::default();
            // `true`: another person is there when the finger is lifted.
            for (round, swapped) in [(1, false), (2, true)] {
                let start = round * 10_000;
                page.app.guard = crate::ui::guard::Guard::default();
                let mut actions = Vec::new();
                for (step, event) in [
                    egui::Event::PointerMoved(at),
                    egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
                .into_iter()
                .enumerate()
                {
                    // Well after the page has moved, so that only the press counts.
                    let now = start + step as u64 * MOVED_MS;
                    if swapped && step == 2 {
                        let lists = &mut page.app.state.phone_lists;
                        lists.favourites[0].numbers[0].number = "5550177".into();
                        lists.calls[0].number = Some("5550177".into());
                        page.app.state.recent_calls.clear();
                    }
                    let input = egui::RawInput {
                        events: vec![event],
                        time: Some(now as f64 / 1_000_000.0),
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
