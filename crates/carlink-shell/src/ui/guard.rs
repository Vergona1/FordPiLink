//! Taps that were meant for something else. A call begins, ends or gets other buttons
//! without the driver: a finger on its way down then lands on what has just come under
//! it. For a moment that shows the press, and does nothing.

use carlink_core::{CallState, CallStatus, WaitingCall};

use crate::app::ShellApp;
use crate::state::ShellState;
use crate::ui::dock::Slot;

/// How long what has just come takes no taps, ms.
const NEW_MS: u64 = 600;
/// How long the phone is given to say what became of a number or an answer, ms.
const PHONE_MS: u64 = 8_000;

/// What decides which buttons a call has, and where.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Shape {
    status: CallStatus,
    waits: bool,
    second: bool,
    sound: bool,
    can_hold: bool,
    lost: bool,
}

/// What is said once when a call gets out of reach while something else is in front.
pub(super) const LOST_NOTE: &str = "Call connecting again. Check your iPhone";

impl Shape {
    fn of(call: &CallState) -> Self {
        Self {
            status: call.status,
            waits: call.waiting.is_some(),
            second: call.held.is_some(),
            sound: call.audio_in_car.is_some(),
            can_hold: call.can_hold,
            lost: call.link_lost,
        }
    }

    /// How many calls there are.
    fn calls(self) -> usize {
        usize::from(self.status != CallStatus::Idle)
            + usize::from(self.waits)
            + usize::from(self.second)
    }
}

/// A number that was just dialled here.
#[derive(Debug, Clone)]
struct Dialled {
    call: CallState,
    since_ms: u64,
    /// `ShellState::dial_failures` then.
    failures: u64,
    /// How the call that was up stood.
    before: CallStatus,
}

/// What changed a moment ago.
#[derive(Debug, Default)]
pub(crate) struct Guard {
    call: Option<Shape>,
    call_ms: Option<u64>,
    contacts: Option<u64>,
    contacts_ms: Option<u64>,
    slot: Option<Slot>,
    slot_ms: Option<u64>,
    dialled: Option<Dialled>,
    answered_ms: Option<u64>,
    /// One of several calls was ended here, and the phone has not said so.
    ended_ms: Option<u64>,
    /// A call went away, and another one stayed.
    lost_ms: Option<u64>,
    moved_ms: Option<u64>,
    /// Another page of people has just come.
    page_ms: Option<u64>,
    /// `ShellState::call_failures` at the last picture.
    failures: u64,
}

fn is_new(since: Option<u64>, now_ms: u64, ms: u64) -> bool {
    since.is_some_and(|since| now_ms.saturating_sub(since) < ms)
}

impl Guard {
    /// The buttons of the call are new, or it has just ended.
    pub(crate) fn call_is_new(&self, now_ms: u64) -> bool {
        is_new(self.call_ms, now_ms, NEW_MS)
    }

    /// The place above Home had the other button a moment ago.
    pub(crate) fn slot_is_new(&self, now_ms: u64) -> bool {
        is_new(self.slot_ms, now_ms, NEW_MS)
    }

    /// A tap has just put other buttons in the place of these.
    pub(crate) fn has_moved(&self, now_ms: u64) -> bool {
        is_new(self.moved_ms, now_ms, NEW_MS)
    }

    pub(crate) fn note_moved(&mut self, now_ms: u64) {
        self.moved_ms = Some(now_ms);
    }

    /// A page has come where somebody is one tap from a call: the second tap of this
    /// finger must call nobody. The buttons of a call are not meant.
    pub(crate) fn note_page(&mut self, now_ms: u64) {
        self.page_ms = Some(now_ms);
    }

    /// The call that rings was answered or declined here, and the phone has not said
    /// what became of it.
    pub(crate) fn answered(&self, now_ms: u64) -> bool {
        is_new(self.answered_ms, now_ms, PHONE_MS)
    }

    pub(crate) fn note_answered(&mut self, now_ms: u64) {
        self.answered_ms = Some(now_ms);
    }

    /// End means the call that the driver sees. It does not while a number was only just
    /// dialled, and not for a second tap: that one would end the other call.
    pub(crate) fn may_end(&self, now_ms: u64) -> bool {
        self.dialled.is_none()
            && !is_new(self.lost_ms, now_ms, NEW_MS)
            && !is_new(self.ended_ms, now_ms, PHONE_MS)
    }

    /// The call that is up was ended here. A lone one can be ended again at once.
    pub(crate) fn note_ended(&mut self, call: &CallState, now_ms: u64) {
        if Shape::of(call).calls() > 1 {
            self.ended_ms = Some(now_ms);
        }
    }

    /// A number may be dialled.
    pub(crate) fn may_dial(&self, now_ms: u64) -> bool {
        !self.call_is_new(now_ms)
            && !self.has_moved(now_ms)
            && !is_new(self.page_ms, now_ms, NEW_MS)
            && !is_new(self.contacts_ms, now_ms, NEW_MS)
            && self.dialled.is_none()
    }

    pub(crate) fn note_dialled(
        &mut self,
        number: &str,
        name: Option<String>,
        state: &ShellState,
        now_ms: u64,
    ) {
        let up = &state.call;
        let held = (up.status == CallStatus::Active).then(|| WaitingCall {
            number: up.number.clone(),
            name: up.name.clone(),
            incoming: up.incoming,
        });
        self.dialled = Some(Dialled {
            before: up.status,
            failures: state.dial_failures,
            call: CallState {
                status: CallStatus::Dialing,
                number: Some(number.to_owned()),
                name,
                held,
                can_add: up.can_add,
                ..CallState::default()
            },
            since_ms: now_ms,
        });
    }

    /// The call that was dialled here, until the phone reports one.
    pub(crate) fn dialled(&self) -> Option<&CallState> {
        self.dialled.as_ref().map(|d| &d.call)
    }
}

impl ShellApp {
    /// Follows what a tap could mean, before a picture is drawn.
    pub(crate) fn watch_guard(&mut self, now_ms: u64) {
        let slot = self.dock_slot();
        let (state, guard) = (&self.state, &mut self.guard);
        let call = Shape::of(&state.call);
        let was = guard.call.replace(call);
        if was.is_some_and(|was| was != call) {
            guard.call_ms = Some(now_ms);
            guard.answered_ms = None;
        }
        if was.is_some_and(|was| was.calls() > call.calls()) {
            guard.ended_ms = None;
            guard.lost_ms = (call.calls() > 0).then_some(now_ms);
        }
        // It still rings, or is still up: the next tap must count.
        if std::mem::replace(&mut guard.failures, state.call_failures) != state.call_failures {
            guard.answered_ms = None;
            guard.ended_ms = None;
        }
        let was = guard.contacts.replace(state.contacts_changed);
        if was.is_some_and(|was| was != state.contacts_changed) {
            guard.contacts_ms = Some(now_ms);
        }
        let before = std::mem::replace(&mut guard.slot, slot);
        if before.is_some() && slot.is_some() && before != slot {
            guard.slot_ms = Some(now_ms);
        }
        if before == Some(Slot::End) && slot == Some(Slot::LostCall) {
            // Others are not shown over an app.
            let level = carlink_core::ToastLevel::Warning;
            self.state.push_toast(level, LOST_NOTE.to_owned(), now_ms);
        }
        let (state, guard) = (&self.state, &mut self.guard);
        // The first call on hold is not yet the new one: End would mean the first.
        let begun = matches!(call.status, CallStatus::Dialing | CallStatus::Alerting);
        let over = |d: &Dialled| {
            let beside = d.before == CallStatus::Active;
            begun
                || call.second
                || (!beside && call.status != d.before)
                || call.waits
                || !state.call.phone_connected
                || state.dial_failures != d.failures
                || now_ms.saturating_sub(d.since_ms) >= PHONE_MS
        };
        if guard.dialled.as_ref().is_some_and(over) {
            guard.dialled = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use carlink_core::ipc::CallCommand;
    use carlink_core::{AppId, Contact, PhoneNumber, ServiceError, ShellCommand, ShellEvent};
    use eframe::App as _;
    use egui::{Event, PointerButton, Pos2, RawInput, Rect, pos2, vec2};

    use super::*;
    use crate::screen::{PhoneTab, Screen};
    use crate::ui::testing::{demo_sized, take_targets};

    /// The whole shell with a clock and a finger of its own.
    struct Car {
        app: ShellApp,
        ctx: egui::Context,
        now: u64,
        width: f32,
    }

    impl Car {
        fn new(width: u32) -> Self {
            let mut car = Self {
                app: demo_sized(&format!("{width}x882")),
                ctx: egui::Context::default(),
                now: 10_000,
                width: width as f32,
            };
            car.app.state.call.phone_connected = true;
            car.pass(33);
            car
        }

        fn draw(&mut self, ms: u64, events: Vec<Event>) {
            self.now += ms;
            self.app.set_clock(self.now);
            let size = vec2(self.width, 882.0);
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                time: Some(self.now as f64 / 1_000.0),
                events,
                ..RawInput::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(input, |ui| app.ui(ui, &mut frame));
            out.textures_delta.clear();
        }

        fn pass(&mut self, ms: u64) {
            self.draw(ms, vec![]);
        }

        /// A tap of 66 ms. Returns what it sent.
        fn tap(&mut self, pos: Pos2) -> Vec<ShellCommand> {
            let before = self.app.sent.len();
            let button = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.draw(33, vec![Event::PointerMoved(pos), button(true)]);
            self.draw(33, vec![button(false), Event::PointerGone]);
            self.app.sent[before..].to_vec()
        }

        /// The middle of what takes taps by this name.
        fn place(&mut self, what: &str) -> Pos2 {
            take_targets();
            self.pass(1);
            let all = take_targets();
            let found = all.iter().find(|(_, name)| name.contains(what));
            found
                .unwrap_or_else(|| panic!("{what}: {all:?}"))
                .0
                .center()
        }

        fn call(&mut self, status: CallStatus) {
            let call = CallState {
                status,
                name: Some("Alex Demo".into()),
                phone_connected: true,
                ..CallState::default()
            };
            self.app.show_event(ShellEvent::Call(call));
        }
    }

    fn dials(sent: &[ShellCommand]) -> usize {
        let dial = |c: &&ShellCommand| matches!(c, ShellCommand::Call(CallCommand::Dial { .. }));
        sent.iter().filter(dial).count()
    }

    fn contacts(count: usize) -> Vec<Contact> {
        let contact = |n| Contact {
            name: format!("Demo {n}"),
            numbers: vec![PhoneNumber {
                label: "mobile".into(),
                number: format!("51255501{n:02}"),
            }],
            address: None,
        };
        (0..count).map(contact).collect()
    }

    #[test]
    fn a_second_tap_on_end_calls_nobody() {
        for width in [1334, 1920] {
            for tab in [
                PhoneTab::Favourites,
                PhoneTab::Recents,
                PhoneTab::Contacts,
                PhoneTab::Keypad,
            ] {
                let mut car = Car::new(width);
                car.app.open(Screen::Phone);
                car.app.stack.phone = tab;
                car.app.phone_digits = "5125550123".into();
                car.app.state.contacts = contacts(40);
                car.call(CallStatus::Active);
                car.pass(2_000);
                // The other side hangs up just before the finger is there.
                car.call(CallStatus::Idle);
                car.pass(33);
                let places = (190..width).step_by(60);
                let places = places.flat_map(|x| [560.0, 620.0].map(|y| pos2(x as f32, y)));
                for at in places.clone() {
                    car.now -= 66;
                    assert_eq!(dials(&car.tap(at)), 0, "{width} {tab:?} {at}");
                }
                // The same taps call somebody a moment later: they do hit something.
                car.pass(NEW_MS);
                let calls = |at| dials(&car.tap(at)) == 1;
                assert!(places.into_iter().any(calls), "{width} {tab:?}");
            }
        }
    }

    /// The contacts, after the page has been there for a while.
    fn phone_book(width: u32) -> Car {
        let mut car = Car::new(width);
        car.app.open(Screen::Phone);
        car.app.stack.phone = PhoneTab::Contacts;
        // The people of the demo: they do not change with an answer to a question.
        car.pass(33);
        car.pass(1_000);
        car
    }

    /// Taps `at` again at once and then after a moment: only that one calls.
    fn only_a_later_tap_calls(car: &mut Car, at: Pos2, what: &str) {
        for _ in 0..3 {
            car.now -= 40;
            assert_eq!(dials(&car.tap(at)), 0, "{what}");
        }
        car.pass(NEW_MS);
        assert_eq!(dials(&car.tap(at)), 1, "{what}: a name is there");
    }

    #[test]
    fn a_second_tap_on_the_search_field_calls_nobody() {
        for width in [1334, 1920] {
            let mut car = phone_book(width);
            // Where the first name of the next page lies.
            let field = car.place("contact-filter") + vec2(0.0, 10.0);
            car.tap(field);
            assert!(car.app.contact_filter_open);
            only_a_later_tap_calls(&mut car, field, "search");
        }
    }

    #[test]
    fn a_second_tap_on_done_calls_nobody() {
        for width in [1334, 1920] {
            let mut car = phone_book(width);
            car.app.contact_filter_open = true;
            car.pass(33);
            // On the key, and on the name that comes there.
            let done = pos2(width as f32 - 175.0, 800.0);
            car.tap(done);
            assert!(!car.app.contact_filter_open);
            only_a_later_tap_calls(&mut car, done, "done");
        }
    }

    #[test]
    fn a_second_tap_on_a_contact_calls_none_of_its_numbers() {
        for width in [1334, 1920] {
            let mut car = phone_book(width);
            for contact in &mut car.app.state.contacts {
                contact.numbers = ["1", "2", "3"]
                    .map(|n| PhoneNumber {
                        label: "home".into(),
                        number: format!("512555010{n}"),
                    })
                    .into();
            }
            car.pass(NEW_MS);
            let row = pos2(width as f32 * 0.6, 460.0);
            car.tap(row);
            assert!(car.app.contact_shown.is_some());
            only_a_later_tap_calls(&mut car, row, "the numbers");
        }
    }

    #[test]
    fn a_second_tap_on_the_phone_calls_no_favourite() {
        for width in [1334, 1920] {
            let mut car = Car::new(width);
            car.app.open(Screen::Phone);
            car.pass(33);
            let face = car.place("(\"favourite\", 1");
            car.app.apply(crate::app::UiAction::Home);
            car.pass(1_000);
            car.app.open(Screen::Phone);
            car.pass(33);
            only_a_later_tap_calls(&mut car, face, "a favourite");
        }
    }

    #[test]
    fn contacts_that_come_where_a_button_was_take_no_tap_at_first() {
        let mut car = phone_book(1334);
        car.app.state.contacts.clear();
        car.pass(33);
        car.pass(1_000);
        let request_id = car.app.request_id();
        car.app.state.expected.contacts = Some(request_id);
        let items = contacts(40);
        car.app
            .show_event(ShellEvent::Contacts { request_id, items });
        car.pass(33);
        only_a_later_tap_calls(&mut car, pos2(700.0, 620.0), "they came");
    }

    #[test]
    fn the_phone_opens_without_the_search_of_the_last_time() {
        let mut car = phone_book(1334);
        let field = car.place("contact-filter");
        car.tap(field);
        assert!(car.app.contact_filter_open);
        car.app.apply(crate::app::UiAction::Home);
        car.pass(1_000);
        car.app.open(Screen::Phone);
        assert!(!car.app.contact_filter_open);
        car.place("(\"tab\", \"Favorites\")");
    }

    #[test]
    fn a_missed_call_is_at_the_top_of_the_recents() {
        for open in [false, true] {
            let mut car = phone_book(1334);
            car.app.list.put(900.0);
            car.app.contact_filter = "demo".into();
            car.app.contact_filter_open = open;
            car.pass(33);
            car.app.state.missed_calls = 1;
            car.pass(33);
            assert_eq!(car.app.stack.phone, PhoneTab::Recents);
            assert_eq!(car.app.list.y(), 0.0);
            assert!(car.app.contact_filter.is_empty() && !car.app.contact_filter_open);
            let all = car.app.sent.iter().rev().find_map(|c| match c {
                ShellCommand::Call(CallCommand::FindContacts { query, .. }) => Some(query),
                _ => None,
            });
            assert_eq!(all.map(String::as_str), Some(""), "everybody is asked for");
        }
    }

    #[test]
    fn a_contact_can_be_called_again_soon_after_a_call() {
        let mut car = Car::new(1334);
        car.app.open(Screen::Phone);
        car.app.stack.phone = PhoneTab::Contacts;
        car.app.state.contacts = contacts(40);
        car.call(CallStatus::Active);
        car.pass(2_000);
        car.call(CallStatus::Idle);
        car.pass(33);
        let row = car.place("\"row\"");
        assert_eq!(dials(&car.tap(row)), 0);
        car.pass(NEW_MS);
        assert_eq!(dials(&car.tap(row)), 1);
        // The screen of the call is there at once, and the next tap dials no second one.
        assert!(car.app.guard.dialled().is_some());
        assert_eq!(dials(&car.tap(row)), 0);
    }

    #[test]
    fn a_number_that_was_dialled_ends_with_the_phone_a_failure_or_time() {
        let dial = || {
            let mut car = Car::new(1334);
            car.app.dial("5125550123".into(), &mut Vec::new());
            car.pass(1_000);
            assert!(car.app.guard.dialled().is_some());
            car
        };
        let mut car = dial();
        car.call(CallStatus::Dialing);
        car.pass(33);
        assert!(car.app.guard.dialled().is_none());
        let mut car = dial();
        car.app.show_event(ShellEvent::CommandFailed {
            command: "call.dial".into(),
            error: ServiceError::timeout("Could not place the call: no answer"),
        });
        car.pass(33);
        assert!(car.app.guard.dialled().is_none());
        let mut car = dial();
        car.pass(PHONE_MS);
        assert!(car.app.guard.dialled().is_none());
    }

    #[test]
    fn a_second_tap_on_answer_does_not_mute_the_call() {
        let mut car = Car::new(1334);
        car.app.open(Screen::Phone);
        car.call(CallStatus::Incoming);
        car.pass(1_000);
        let answer = car.place("Answer");
        assert_eq!(car.tap(answer), [ShellCommand::Call(CallCommand::Answer)]);
        assert_eq!(car.tap(answer), [], "it is answered");
        // Connected: other buttons lie there now.
        car.call(CallStatus::Active);
        car.pass(33);
        for x in [-100.0, 0.0, 100.0] {
            car.now -= 66;
            assert_eq!(car.tap(answer + vec2(x, 0.0)), []);
        }
        // Ending is always possible.
        let end = car.place("\"End\"");
        assert_eq!(car.tap(end), [ShellCommand::Call(CallCommand::HangUp)]);
    }

    #[test]
    fn a_second_tap_on_the_keypad_does_not_end_the_call() {
        for width in [1334, 1920] {
            let mut car = Car::new(width);
            car.app.open(Screen::Phone);
            car.call(CallStatus::Active);
            car.pass(33);
            car.pass(2_000);
            for _ in 0..2 {
                // The row moves over for the keys, and back.
                let keypad = car.place("\"Keypad\"");
                let was = car.app.call_keypad;
                car.tap(keypad);
                assert_ne!(car.app.call_keypad, was);
                for x in [-140.0, -60.0, 0.0, 60.0, 140.0] {
                    car.now -= 66;
                    assert_eq!(car.tap(keypad + vec2(x, 0.0)), [], "{width} {x}");
                }
                assert_ne!(car.app.call_keypad, was);
                car.pass(NEW_MS);
            }
            let end = car.place("\"End\"");
            assert_eq!(car.tap(end), [ShellCommand::Call(CallCommand::HangUp)]);
        }
    }

    #[test]
    fn a_second_call_is_added_and_never_ends_the_first() {
        for width in [1334, 1920] {
            let mut car = Car::new(width);
            car.app.open(Screen::Phone);
            car.app.state.contacts = contacts(40);
            let mut call = CallState {
                status: CallStatus::Active,
                name: Some("Alex Demo".into()),
                phone_connected: true,
                ..CallState::default()
            };
            let show = |car: &mut Car, call: &CallState| {
                car.app.show_event(ShellEvent::Call(call.clone()));
                car.pass(33);
                car.pass(1_000);
            };
            let has = |car: &mut Car, what: &str| {
                take_targets();
                car.pass(1);
                take_targets().iter().any(|(_, name)| name.contains(what))
            };
            show(&mut car, &call);
            assert!(!has(&mut car, "Add Call"), "the phone link cannot do it");
            call.can_add = true;
            show(&mut car, &call);

            // The pages of the phone, with the way back and End in the side bar.
            let add = car.place("Add Call");
            assert_eq!(car.tap(add), []);
            assert!(car.app.adding_call);
            car.now -= 66;
            assert_eq!(dials(&car.tap(add)), 0, "the second tap calls nobody");
            assert!(has(&mut car, "dock-end") && !has(&mut car, "\"End\""));
            car.pass(NEW_MS);
            let back = car.place("Back to call");
            assert_eq!(car.tap(back), []);
            assert!(!car.app.adding_call && has(&mut car, "\"End\""));
            car.pass(NEW_MS);
            car.tap(add);
            car.pass(NEW_MS);
            car.app.stack.phone = PhoneTab::Contacts;
            let row = car.place("\"row\"");
            assert_eq!(dials(&car.tap(row)), 1);

            // The phone of the demo has begun by now; a real one takes a moment. Until
            // then nothing here can end the first call.
            car.pass(33);
            car.app.state.call = call.clone();
            let state = &car.app.state;
            car.app.guard.note_dialled("5", None, state, car.now);
            car.pass(33);
            let dialled = car.app.guard.dialled().expect("it is shown");
            assert_eq!(dialled.held.as_ref().unwrap().name, call.name);
            let end = car.place("\"End\"");
            assert_eq!(car.tap(end), []);
            assert!(!has(&mut car, "dock-end"));

            // The first one is on hold and the new one is called.
            call.held = Some(WaitingCall::default());
            call.status = CallStatus::Dialing;
            show(&mut car, &call);
            assert!(car.app.guard.dialled().is_none());
            assert_eq!(car.tap(end), [ShellCommand::Call(CallCommand::HangUp)]);
        }
    }

    /// A connected call.
    fn up() -> CallState {
        CallState {
            status: CallStatus::Active,
            name: Some("Alex Demo".into()),
            phone_connected: true,
            can_add: true,
            ..CallState::default()
        }
    }

    #[test]
    fn a_second_tap_on_answer_does_not_end_all_calls() {
        let mut car = Car::new(1334);
        car.app.open(Screen::Phone);
        let waits = CallState {
            waiting: Some(WaitingCall::default()),
            ..up()
        };
        car.app.show_event(ShellEvent::Call(waits));
        car.pass(33);
        car.pass(1_000);
        // The upper part of Answer, where End all comes.
        let answer = pos2(car.place("Answer").x, 90.0);
        assert_eq!(car.tap(answer), [ShellCommand::Call(CallCommand::Answer)]);
        let two = CallState {
            held: Some(WaitingCall::default()),
            ..up()
        };
        car.app.show_event(ShellEvent::Call(two));
        car.pass(33);
        assert_eq!(car.tap(answer), []);
        car.pass(NEW_MS);
        let all = ShellCommand::Call(CallCommand::HangUpAll);
        assert_eq!(car.tap(answer), [all], "it lies there");
    }

    #[test]
    fn a_second_tap_on_end_leaves_the_other_call() {
        for (place, name) in [
            ("screen", "\"End\""),
            ("bar", "dock-end"),
            ("search", "End call"),
        ] {
            for status in [CallStatus::Active, CallStatus::Dialing] {
                let mut car = Car::new(1334);
                if place == "bar" {
                    let app = AppId::Waze;
                    car.app.show_event(ShellEvent::Foreground { app });
                } else {
                    car.app.open(Screen::Phone);
                }
                car.app.contact_filter_open = place == "search";
                let two = CallState {
                    status,
                    held: Some(WaitingCall::default()),
                    ..up()
                };
                let show = |car: &mut Car, call: &CallState| {
                    car.app.show_event(ShellEvent::Call(call.clone()));
                    car.pass(33);
                };
                show(&mut car, &two);
                car.pass(1_000);
                let end = car.place(name);

                // The phone has not said yet that the first tap ended one.
                car.app.guard.note_ended(&two, car.now);
                assert_eq!(car.tap(end), [], "{place}: it is being ended");
                // The other call goes on.
                show(&mut car, &up());
                assert_eq!(car.tap(end), [], "{place}: that is the other call");
                car.pass(NEW_MS);
                let hang_up = ShellCommand::Call(CallCommand::HangUp);
                assert_eq!(car.tap(end), [hang_up], "{place}");
            }
        }
    }

    #[test]
    fn only_the_end_of_one_of_two_calls_waits_for_the_phone() {
        let two = CallState {
            held: Some(WaitingCall::default()),
            ..up()
        };
        for (call, again) in [(up(), true), (two, false)] {
            let mut car = Car::new(1334);
            car.app.state.call = call;
            car.pass(33);
            car.pass(1_000);
            car.app.send(ShellCommand::Call(CallCommand::HangUp));
            assert_eq!(car.app.guard.may_end(car.now), again);
            // A phone that says nothing does not block End for good.
            assert!(car.app.guard.may_end(car.now + PHONE_MS));
            // Nor one that refused.
            car.app.state.call_failures += 1;
            car.app.watch_guard(car.now);
            assert!(car.app.guard.may_end(car.now));
        }
    }

    #[test]
    fn end_stays_off_while_only_the_first_call_is_reported_on_hold() {
        let mut car = Car::new(1334);
        car.app.open(Screen::Phone);
        car.app.show_event(ShellEvent::Call(up()));
        car.pass(33);
        car.pass(1_000);
        let end = car.place("\"End\"");
        let state = &car.app.state;
        car.app.guard.note_dialled("5", None, state, car.now);
        let mut call = CallState {
            status: CallStatus::Held,
            ..up()
        };
        car.app.show_event(ShellEvent::Call(call.clone()));
        car.pass(33);
        car.pass(1_000);
        assert!(car.app.guard.dialled().is_some());
        assert_eq!(car.tap(end), []);
        call.status = CallStatus::Dialing;
        call.held = Some(WaitingCall::default());
        car.app.show_event(ShellEvent::Call(call));
        car.pass(33);
        assert!(car.app.guard.dialled().is_none());
        assert_eq!(car.tap(end), [ShellCommand::Call(CallCommand::HangUp)]);
    }

    #[test]
    fn a_call_that_rings_or_the_end_of_the_first_closes_the_search_for_a_second() {
        let mut car = Car::new(1334);
        car.app.open(Screen::Phone);
        let up = CallState {
            status: CallStatus::Active,
            phone_connected: true,
            can_add: true,
            ..CallState::default()
        };
        for waits in [true, false] {
            car.app.show_event(ShellEvent::Call(up.clone()));
            car.pass(33);
            car.pass(1_000);
            let add = car.place("Add Call");
            car.tap(add);
            assert!(car.app.adding_call);
            let then = if waits {
                CallState {
                    waiting: Some(WaitingCall::default()),
                    ..up.clone()
                }
            } else {
                CallState {
                    status: CallStatus::Idle,
                    ..up.clone()
                }
            };
            car.app.show_event(ShellEvent::Call(then));
            car.pass(33);
            assert!(!car.app.adding_call, "{waits}");
        }
    }

    #[test]
    fn an_answer_that_failed_can_be_tried_again_at_once() {
        for command in ["call.answer", "call"] {
            let mut car = Car::new(1334);
            car.app.open(Screen::Phone);
            car.call(CallStatus::Incoming);
            car.pass(1_000);
            let answer = car.place("Answer");
            assert_eq!(car.tap(answer).len(), 1);
            assert_eq!(car.tap(answer), []);
            car.app.show_event(ShellEvent::CommandFailed {
                command: command.into(),
                error: ServiceError::timeout("Could not answer the call"),
            });
            car.pass(33);
            assert_eq!(car.tap(answer), [ShellCommand::Call(CallCommand::Answer)]);
        }
    }

    #[test]
    fn a_call_that_gets_out_of_reach_beside_an_app_is_told_once_and_leads_to_its_page() {
        let mut car = Car::new(1334);
        let waze = ShellEvent::Foreground { app: AppId::Waze };
        car.app.show_event(waze);
        car.call(CallStatus::Active);
        car.pass(2_000);
        let end = car.place("dock-end");
        let mut call = car.app.state.call.clone();
        (call.link_lost, call.phone_connected) = (true, false);
        car.app.show_event(ShellEvent::Call(call));
        car.pass(33);
        let notes = |car: &Car| {
            let notes = car.app.state.toasts.iter();
            notes
                .filter(|t| t.text == LOST_NOTE && t.level == carlink_core::ToastLevel::Warning)
                .count()
        };
        assert_eq!(notes(&car), 1);
        // A tap that was meant for End neither ends nor opens anything.
        assert_eq!(car.place("dock-call"), end);
        assert_eq!(car.tap(end), []);
        car.pass(NEW_MS);
        assert_eq!(notes(&car), 1, "once");
        let sent = car.tap(end);
        assert!(!sent.contains(&ShellCommand::Call(CallCommand::HangUp)));
        assert_eq!(car.app.stack.current(), Screen::Phone);
        car.app
            .show_event(ShellEvent::Foreground { app: AppId::Home });
        car.pass(NEW_MS);
        let close = car.place("\"Close\"");
        assert_eq!(car.tap(close), [ShellCommand::Call(CallCommand::HangUp)]);
    }

    #[test]
    fn a_second_tap_on_end_beside_an_app_does_not_leave_the_app() {
        let mut car = Car::new(1334);
        car.app
            .show_event(ShellEvent::Foreground { app: AppId::Waze });
        car.call(CallStatus::Active);
        car.pass(2_000);
        let end = car.place("dock-end");
        assert_eq!(car.tap(end), [ShellCommand::Call(CallCommand::HangUp)]);
        car.call(CallStatus::Idle);
        car.pass(33);
        assert_eq!(car.place("dock-back"), end);
        assert_eq!(car.tap(end), []);
        car.pass(NEW_MS);
        assert_eq!(car.tap(end), [ShellCommand::GoHome]);
    }
}
