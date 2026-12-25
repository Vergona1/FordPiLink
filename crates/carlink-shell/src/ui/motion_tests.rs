//! What moves on the whole shell, on a clock of its own.

use std::time::Duration;

use carlink_core::config::ThemeMode;
use carlink_core::ipc::MusicCommand;
use carlink_core::{
    AppId, AppInfo, CallRecord, CallState, CallStatus, Contact, Destination, DestinationSource,
    DisplayInfo, GeoPoint, MusicPage, NavApp, NavDelivery, NavOutcome, PhoneNumber, Place,
    ShellCommand, ShellEvent, ToastLevel, VideoItem,
};
use eframe::App as _;
use egui::{Color32, Event, PointerButton, Pos2, RawInput, Rect, Shape, pos2, vec2};

use crate::app::{OPENING_HOLD_MS, ShellApp, UiAction};
use crate::dictation::Target;
use crate::motion::{MOST, STEP};
use crate::screen::grid::EDGE;
use crate::screen::{PhoneTab, Screen};
use crate::sizes::{MIN_TOUCH, bar, phone};
use crate::state::ShellInput;
use crate::theme::Palette;
use crate::ui::roll::List;
use crate::ui::testing::{demo_sized, take_targets};

const SIZE: (f32, f32) = (1334.0, 882.0);
const STEP_MS: u64 = 33;

/// The shell, picture by picture.
struct Reel {
    app: ShellApp,
    ctx: egui::Context,
    frame: eframe::Frame,
    now: u64,
    shapes: Vec<Shape>,
    wait: Duration,
    size: (f32, f32),
}

impl Reel {
    fn new() -> Self {
        let mut reel = Self {
            app: demo_sized("1334x882"),
            ctx: egui::Context::default(),
            frame: eframe::Frame::_new_kittest(),
            now: 10_000,
            shapes: Vec::new(),
            wait: Duration::ZERO,
            size: SIZE,
        };
        reel.app.motion.set_instant(false);
        reel.app.still_demo();
        reel.rest();
        reel
    }

    /// The picture `ms` after the last one.
    fn draw(&mut self, ms: u64, events: Vec<Event>) {
        self.now += ms;
        self.app.set_clock(self.now);
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size.into())),
            time: Some(self.now as f64 / 1_000.0),
            events,
            ..RawInput::default()
        };
        let (app, frame) = (&mut self.app, &mut self.frame);
        let mut out = self.ctx.run_ui(input, |ui| app.ui(ui, frame));
        out.textures_delta.clear();
        self.wait = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        self.shapes = out.shapes.into_iter().map(|s| s.shape).collect();
    }

    fn step(&mut self) {
        self.draw(STEP_MS, vec![]);
    }

    /// Pictures until all that began is over.
    fn rest(&mut self) {
        for _ in 0..45 {
            self.step();
        }
        assert!(self.app.motion.wait().is_none(), "it never rests");
        assert!(self.wait > STEP * 2, "{:?}", self.wait);
    }

    /// Where a text is and how much one sees of it.
    fn find(&self, words: &str) -> Option<(Pos2, f32)> {
        fn look(shape: &Shape, words: &str) -> Option<(Pos2, f32)> {
            match shape {
                Shape::Vec(all) => all.iter().rev().find_map(|s| look(s, words)),
                Shape::Text(t) if t.galley.text() == words => Some((t.pos, t.opacity_factor)),
                _ => None,
            }
        }
        self.shapes.iter().rev().find_map(|s| look(s, words))
    }

    fn at(&self, words: &str) -> Pos2 {
        self.find(words).unwrap_or_else(|| panic!("no {words}")).0
    }

    /// Films a text until it rests. It comes nearer with every picture, from no
    /// further than allowed, and asks for no picture afterwards.
    fn comes(&mut self, words: &str) -> Vec<(Pos2, f32)> {
        let mut way = Vec::new();
        for _ in 0..20 {
            self.step();
            let seen = self.find(words).unwrap_or_else(|| panic!("no {words}"));
            way.push(seen);
            if self.app.motion.wait().is_none() {
                break;
            }
            assert!(self.wait <= STEP, "{:?}", self.wait);
        }
        let (end, sight) = way[way.len() - 1];
        assert!((sight - 1.0).abs() < 1e-3, "{sight}");
        self.rest();
        assert_eq!(self.at(words), end, "it moved after its end");
        for pair in way.windows(2) {
            assert!((pair[1].0 - end).length() <= (pair[0].0 - end).length());
            assert!(pair[1].1 >= pair[0].1);
        }
        assert!((way[0].0 - end).length() <= MOST, "{way:?}");
        assert!(way[0].1 > 0.0 && way[0].1 < 1.0, "{way:?}");
        way
    }

    fn arrival(&mut self) {
        self.app.show_event(ShellEvent::Arrival {
            destination: Destination::from_query("Lakeside Park", DestinationSource::Shortcut),
            timeout_s: 60,
        });
    }

    fn reduce(&mut self) {
        let (key, value) = ("shell.reduce_motion".into(), true.into());
        self.app.send(ShellCommand::SetSetting { key, value });
    }

    /// Enough apps for two pages.
    fn two_pages() -> Self {
        Self::with_apps(6)
    }

    /// Three pages, with the one in the middle on the screen.
    fn three_pages() -> Self {
        let mut reel = Self::with_apps(12);
        reel.app.home.page = 1;
        reel.rest();
        assert_eq!(reel.app.home.scroll, 1.0);
        reel
    }

    fn with_apps(more: usize) -> Self {
        let mut reel = Self::new();
        let mut apps: Vec<AppInfo> = reel.app.state.apps.clone();
        for i in 0..more {
            apps.push(AppInfo {
                id: AppId::Android(format!("org.example.app{i}")),
                title: format!("App {i}"),
                available: true,
                running: false,
            });
        }
        reel.app.show_event(ShellEvent::Apps { apps });
        reel.rest();
        reel
    }

    /// The car gives the picture its whole width.
    fn grow(&mut self) {
        self.size.0 = 1_920.0;
        let display = DisplayInfo::new(1_920, 882, 30);
        self.app.show_event(ShellEvent::Display { display });
    }

    fn call(&mut self, status: CallStatus) {
        self.app.show_event(ShellEvent::Call(CallState {
            phone_connected: true,
            status,
            ..CallState::default()
        }));
    }

    /// Pictures of something that never quite rests, such as a running call.
    fn rest_for(&mut self, pictures: usize) {
        for _ in 0..pictures {
            self.step();
        }
    }

    /// Moves a finger that is down by `by` in each of `steps` pictures.
    fn drag(&mut self, at: &mut Pos2, by: egui::Vec2, steps: usize) {
        for _ in 0..steps {
            *at += by;
            self.finger(*at, None);
        }
    }

    fn finger(&mut self, at: Pos2, pressed: Option<bool>) {
        let mut events = vec![Event::PointerMoved(at)];
        if let Some(pressed) = pressed {
            events.push(Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        }
        if pressed == Some(false) {
            events.push(Event::PointerGone);
        }
        self.draw(STEP_MS, events);
    }
}

#[test]
fn a_deeper_screen_comes_from_the_right_and_the_one_before_from_the_left() {
    let mut reel = Reel::new();
    reel.app.open(Screen::Settings);
    let way = reel.comes("Settings");
    assert!(way[0].0.x > way[way.len() - 1].0.x, "{way:?}");
    assert!(way.len() as u64 * STEP_MS <= 200 + STEP_MS, "{}", way.len());
    reel.app.open(Screen::Display);
    reel.comes("Reduce motion");
    reel.app.apply(UiAction::Back);
    let way = reel.comes("Settings");
    assert!(way[0].0.x < way[way.len() - 1].0.x, "{way:?}");
    assert!(way.len() as u64 * STEP_MS <= 133 + STEP_MS, "{}", way.len());
}

#[test]
fn a_late_picture_shows_the_right_place() {
    let film = |steps: &[u64]| {
        let mut reel = Reel::new();
        reel.app.open(Screen::Settings);
        reel.step();
        for ms in steps {
            reel.draw(*ms, vec![]);
        }
        reel.find("Settings").expect("the title")
    };
    assert_eq!(film(&[33, 33, 33]), film(&[99]));
    let end = film(&[500]);
    assert_eq!(film(&[33; 15]), end);
}

#[test]
fn cards_come_from_their_edge_and_go_back_to_it() {
    let mut reel = Reel::new();
    reel.arrival();
    let way = reel.comes("Not now");
    let end = way[way.len() - 1].0;
    assert!(way[0].0.y < end.y && way[0].0.x == end.x, "{way:?}");
    reel.app.apply(UiAction::ResolveArrival { accept: false });
    let mut last = (end, 1.0);
    for _ in 0..6 {
        reel.step();
        let Some(seen) = reel.find("Not now") else {
            break;
        };
        assert!(seen.0.y <= last.0.y && seen.1 < last.1, "{seen:?} {last:?}");
        assert!(end.y - seen.0.y <= MOST);
        last = seen;
    }
    assert!(reel.find("Not now").is_none(), "it stays");
    assert!(last.1 < 1.0, "it went at once");
    reel.rest();
}

#[test]
fn a_card_that_is_called_back_goes_on_from_where_it_is() {
    let mut reel = Reel::new();
    reel.arrival();
    reel.step();
    reel.step();
    let before = reel.find("Not now").expect("the card");
    reel.app.apply(UiAction::ResolveArrival { accept: false });
    reel.step();
    let after = reel.find("Not now").expect("the card");
    assert!(
        (after.0.y - before.0.y).abs() <= 24.0,
        "{before:?} {after:?}"
    );
    assert!(after.1 < before.1);
    reel.arrival();
    reel.step();
    let again = reel.find("Not now").expect("the card");
    assert!(again.1 > after.1 && again.1 < 1.0, "{after:?} {again:?}");
    reel.rest();
}

#[test]
fn a_message_comes_and_goes_and_a_card_that_leaves_takes_no_taps() {
    let mut reel = Reel::new();
    let now = reel.now;
    reel.app
        .state
        .push_toast(ToastLevel::Info, "Saved".into(), now);
    reel.comes("Saved");
    reel.arrival();
    reel.comes("Not now");
    let button = reel.at("Not now") + vec2(4.0, 4.0);
    reel.app.apply(UiAction::ResolveArrival { accept: false });
    reel.step();
    assert!(reel.find("Not now").is_some());
    let sent = |reel: &Reel| {
        let answer = |c: &&ShellCommand| matches!(c, ShellCommand::ResolveArrival { .. });
        reel.app.sent.iter().filter(answer).count()
    };
    let before = sent(&reel);
    crate::ui::testing::take_targets();
    reel.finger(button, Some(true));
    reel.finger(button, Some(false));
    reel.step();
    assert_eq!(sent(&reel), before);
}

#[test]
fn nothing_moves_over_a_map() {
    let mut reel = Reel::new();
    reel.app
        .show_event(ShellEvent::Foreground { app: AppId::Waze });
    reel.step();
    reel.draw(OPENING_HOLD_MS + 10, vec![]);
    reel.rest();
    reel.arrival();
    reel.step();
    let first = reel.find("Not now").expect("the card");
    assert_eq!(first.1, 1.0);
    reel.rest();
    assert_eq!(reel.find("Not now"), Some(first));
    reel.app.apply(UiAction::ResolveArrival { accept: false });
    reel.step();
    assert!(reel.find("Not now").is_none());
}

#[test]
fn less_motion_leaves_only_the_fades() {
    let mut reel = Reel::new();
    reel.reduce();
    reel.rest();
    reel.app.open(Screen::Settings);
    let way = reel.comes("Settings");
    assert!(way.iter().all(|w| w.0 == way[0].0), "{way:?}");
    reel.arrival();
    let way = reel.comes("Not now");
    assert!(way.iter().all(|w| w.0 == way[0].0), "{way:?}");
}

#[test]
fn between_two_tabs_the_content_is_cut() {
    let mut reel = Reel::new();
    reel.app.open(Screen::NowPlaying);
    reel.app.open_music_page(MusicPage::HOME);
    reel.rest();
    reel.app.open_music_page(MusicPage::LIBRARY);
    reel.step();
    let first = reel.find("Playlists").expect("the page");
    assert_eq!(first.1, 1.0);
    // Only the pill is on its way.
    assert_eq!(reel.app.motion.wait(), Some(STEP));
    reel.rest();
    assert_eq!(reel.find("Playlists"), Some(first));
}

#[test]
fn a_page_follows_the_finger_and_goes_on_with_its_speed() {
    let mut reel = Reel::two_pages();
    let home = reel.at("Waze").x;
    let mut finger = pos2(1_100.0, 420.0);
    reel.finger(finger, Some(true));
    let mut last = home;
    for i in 0..5 {
        finger.x -= 60.0;
        reel.finger(finger, None);
        let at = reel.at("Waze").x;
        if i > 1 {
            assert!((last - at - 60.0).abs() <= 1.0, "{i}: {last} to {at}");
        }
        last = at;
    }
    reel.finger(finger, Some(false));
    // It goes on at once, and never back.
    let mut pictures = 0;
    while reel.app.motion.wait().is_some() {
        if let Some((at, _)) = reel.find("Waze") {
            assert!(at.x < last, "{last} to {}", at.x);
            last = at.x;
        }
        pictures += 1;
        assert!(pictures < 20, "it never rests");
        reel.step();
    }
    assert!((5..=14).contains(&pictures), "{pictures}");
    assert_eq!(reel.app.home.page, 1);
    assert_eq!(reel.app.home.scroll, 1.0);
    reel.rest();
}

#[test]
fn a_finger_that_catches_a_page_holds_it_where_it_is() {
    let mut reel = Reel::two_pages();
    let mut finger = pos2(1_100.0, 420.0);
    reel.finger(finger, Some(true));
    for _ in 0..5 {
        finger.x -= 60.0;
        reel.finger(finger, None);
    }
    reel.finger(finger, Some(false));
    reel.step();
    reel.step();
    let before = reel.app.home.scroll;
    assert!(before > 0.0 && before < 1.0, "{before}");
    let mut finger = pos2(500.0, 420.0);
    reel.finger(finger, Some(true));
    let mut last = reel.app.home.scroll;
    for _ in 0..4 {
        finger.x += 30.0;
        reel.finger(finger, None);
        let step = (reel.app.home.scroll - last).abs();
        assert!(step < 0.2, "{last} to {}", reel.app.home.scroll);
        last = reel.app.home.scroll;
    }
    reel.finger(finger, Some(false));
    reel.rest();
}

#[test]
fn the_words_of_a_new_song_are_there_before_its_cover() {
    let mut reel = Reel::new();
    reel.app.open(Screen::NowPlaying);
    for _ in 0..20 {
        reel.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    reel.rest();
    let send = ShellCommand::Music(MusicCommand::Next);
    reel.app.send(send);
    reel.step();
    let title = reel.app.song().expect("a song").title.clone();
    assert_eq!(reel.find(&title).expect("the title").1, 1.0);
    for _ in 0..20 {
        reel.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    reel.draw(1_100, vec![]);
    reel.rest();
}

#[test]
fn the_colours_of_the_day_wait_for_the_finger() {
    let mut reel = Reel::new();
    let theme = |reel: &mut Reel, mode| {
        let value = serde_json::to_value(mode).expect("a word");
        let key = "shell.theme".into();
        reel.app.send(ShellCommand::SetSetting { key, value });
    };
    let ground = |reel: &Reel| reel.app.fade_at(reel.now).background;
    theme(&mut reel, ThemeMode::Dark);
    reel.rest();
    let dark = ground(&reel);
    let finger = pos2(1_300.0, 860.0);
    reel.finger(finger, Some(true));
    theme(&mut reel, ThemeMode::Light);
    for _ in 0..5 {
        reel.step();
        assert_eq!(ground(&reel), dark);
    }
    reel.finger(finger, Some(false));
    for _ in 0..4 {
        reel.step();
    }
    let half = ground(&reel);
    assert_ne!(half, dark);
    // Called back half way, they go back from there.
    theme(&mut reel, ThemeMode::Dark);
    reel.step();
    let next = ground(&reel);
    assert!(next.r().abs_diff(half.r()) < 20, "{half:?} {next:?}");
    reel.rest();
    assert_eq!(ground(&reel), dark);
}

/// How much one sees of the opening picture.
fn picture(reel: &Reel) -> f32 {
    reel.app.opening_share()
}

#[test]
fn an_app_that_is_fast_opens_without_a_picture() {
    let mut reel = Reel::new();
    reel.app.apply(UiAction::OpenApp(AppId::Waze));
    // The demo starts an app at once.
    for _ in 0..8 {
        reel.step();
        assert_eq!(picture(&reel), 0.0);
        let home = reel.find("Google Maps").is_some();
        assert!(home || reel.app.opening.is_none(), "an empty screen");
    }
    reel.draw(OPENING_HOLD_MS, vec![]);
    assert!(reel.app.opening.is_none());
    reel.rest();
}

/// An app that was asked for and does not come.
fn slow() -> Reel {
    let mut reel = Reel::new();
    // Tapped, but the daemon says nothing.
    reel.app.show_page("opening");
    let now = reel.now;
    let opening = reel.app.opening.as_mut().expect("the opening");
    (opening.since, opening.from) = (now, now + crate::app::OPENING_WAIT_MS);
    reel
}

/// When the opening picture changes by itself.
fn next_change(reel: &Reel) -> Option<u64> {
    let opening = reel.app.opening.as_ref().expect("the opening");
    opening.next_ms(&reel.app.state, reel.now)
}

#[test]
fn the_opening_picture_says_calmly_that_the_app_gets_ready() {
    let words = "Waze is getting ready";
    for page in ["opening-start", "opening-restart"] {
        let mut reel = Reel::new();
        reel.app.show_page(page);
        // The words come in with the picture, and stay.
        for ms in [300, 8_000, 80_000] {
            reel.draw(ms, vec![]);
            assert_eq!(reel.find(words).map(|w| w.1), Some(1.0), "{words}");
            assert!(reel.find("It opens by itself").is_some());
            assert!(reel.find("Try again").is_none());
        }
        assert!(reel.wait > STEP * 2, "nothing moves");
    }
    let mut reel = Reel::new();
    reel.app.show_page("opening-stuck");
    reel.draw(300, vec![]);
    assert!(reel.find("Waze can't open right now").is_some());
    assert!(reel.find("Try again").is_some());
}

#[test]
fn a_slow_app_says_so_and_then_offers_a_way_out() {
    let mut reel = slow();
    reel.draw(100, vec![]);
    assert_eq!(picture(&reel), 0.0);
    assert!(reel.wait <= Duration::from_millis(50), "{:?}", reel.wait);
    reel.draw(50, vec![]);
    let first = picture(&reel);
    assert!(first > 0.0 && first < 1.0, "{first}");
    reel.draw(150, vec![]);
    assert_eq!(picture(&reel), 1.0);
    assert!(reel.find("Google Maps").is_none(), "home is still drawn");
    assert!(reel.find("Opening Waze").is_none());
    // Nothing until the words come.
    let next = next_change(&reel);
    assert_eq!(next, Some(1_700));
    reel.draw(1_700, vec![]);
    assert!(reel.find("Opening Waze").is_some());
    let next = next_change(&reel);
    assert_eq!(next, Some(6_000));
    reel.draw(6_000, vec![]);
    assert!(reel.find("Waze is taking longer than usual").is_some());
    let next = next_change(&reel);
    assert_eq!(next, None);
    // Another try starts from the beginning, below the same picture.
    let launches = |reel: &Reel| {
        let launch = |c: &&ShellCommand| matches!(c, ShellCommand::Launch { app: AppId::Waze });
        reel.app.sent.iter().filter(launch).count()
    };
    let before = launches(&reel);
    let again = reel.at("Try again") + vec2(4.0, 4.0);
    reel.finger(again, Some(true));
    reel.finger(again, Some(false));
    assert_eq!(launches(&reel), before + 1);
    assert_eq!(picture(&reel), 1.0);
    reel.step();
    assert!(reel.find("Try again").is_none());
}

#[test]
fn home_leaves_an_app_that_does_not_come() {
    let mut reel = slow();
    reel.draw(8_010, vec![]);
    reel.draw(200, vec![]);
    let home = reel.at("Home") + vec2(4.0, 4.0);
    reel.finger(home, Some(true));
    reel.finger(home, Some(false));
    reel.step();
    assert!(reel.app.opening.is_none());
    assert!(reel.find("Google Maps").is_some());
    reel.rest();
}

#[test]
fn a_swipe_that_is_taken_back_turns_no_page() {
    // Left and back again, before and after the point where a slow one turns.
    for (there, back) in [(8, 6), (14, 5)] {
        let mut reel = Reel::three_pages();
        let mut at = pos2(1_200.0, 420.0);
        reel.finger(at, Some(true));
        reel.drag(&mut at, vec2(-50.0, 0.0), there);
        reel.drag(&mut at, vec2(45.0, 0.0), back);
        let scroll = reel.app.home.scroll;
        assert!(scroll > 1.0 && scroll < 2.0, "{scroll}");
        reel.finger(at, Some(false));
        reel.rest();
        assert_eq!(reel.app.home.page, 1, "from {scroll}");
        assert_eq!(reel.app.home.scroll, 1.0);
    }
    // A short fast one still turns, to both sides.
    for (by, page) in [(-45.0, 2), (45.0, 0)] {
        let mut reel = Reel::three_pages();
        let mut at = pos2(700.0, 420.0);
        reel.finger(at, Some(true));
        reel.drag(&mut at, vec2(by, 0.0), 3);
        reel.finger(at, Some(false));
        reel.rest();
        assert_eq!(reel.app.home.page, page);
    }
}

#[test]
fn a_call_that_rings_during_a_swipe_turns_no_page() {
    let mut reel = Reel::three_pages();
    let mut at = pos2(1_100.0, 420.0);
    reel.finger(at, Some(true));
    reel.drag(&mut at, vec2(-45.0, 0.0), 4);
    reel.call(CallStatus::Incoming);
    reel.drag(&mut at, vec2(-45.0, 0.0), 2);
    assert_eq!(reel.app.home.page, 1);
    reel.finger(at, Some(false));
    reel.rest();
    assert_eq!((reel.app.home.page, reel.app.home.scroll), (1, 1.0));
}

#[test]
fn another_size_ends_a_swipe() {
    let mut reel = Reel::three_pages();
    let mut at = pos2(1_100.0, 420.0);
    reel.finger(at, Some(true));
    reel.drag(&mut at, vec2(-45.0, 0.0), 4);
    assert!(reel.app.home.scroll > 1.0);
    reel.grow();
    for _ in 0..3 {
        reel.drag(&mut at, vec2(-45.0, 0.0), 1);
        assert_eq!(reel.app.home.scroll, reel.app.home.page as f32);
    }
    let page = reel.app.home.page;
    reel.finger(at, Some(false));
    reel.rest();
    assert_eq!(reel.app.home.page, page);
}

#[test]
fn a_finger_beside_a_list_does_not_stop_its_roll() {
    let mut reel = Reel::new();
    reel.app.open(Screen::NowPlaying);
    reel.app.open_music_page(MusicPage::LIKED);
    reel.rest();
    let roll = |reel: &mut Reel| {
        let mut at = pos2(700.0, 640.0);
        reel.finger(at, Some(true));
        reel.drag(&mut at, vec2(0.0, -45.0), 5);
        reel.finger(at, Some(false));
        reel.step();
        assert!(reel.app.music.rolling());
        reel.app.music.rolled()
    };
    let mut last = roll(&mut reel);
    let aside = pos2(700.0, 5.0);
    reel.finger(aside, Some(true));
    for _ in 0..5 {
        reel.finger(aside, None);
        let now = reel.app.music.rolled();
        assert!(now > last && now - last < 100.0, "{last} to {now}");
        assert_eq!(reel.app.motion.wait(), Some(STEP));
        last = now;
    }
    reel.finger(aside, Some(false));
    assert!(reel.app.music.rolled() - last < 100.0);
    reel.rest_for(90);
    assert!(!reel.app.music.rolling());
    // On the list it does.
    let mut reel = Reel::new();
    reel.app.open(Screen::NowPlaying);
    reel.app.open_music_page(MusicPage::LIKED);
    reel.rest();
    roll(&mut reel);
    let on = pos2(700.0, 420.0);
    reel.finger(on, Some(true));
    let held = reel.app.music.rolled();
    reel.finger(on, None);
    assert!(!reel.app.music.rolling());
    assert_eq!(reel.app.music.rolled(), held);
}

/// Opens a list, or fills it again.
type Fill = fn(&mut ShellApp);

/// Every list that is not the music's, long enough to move, one of its rows and the
/// last one.
fn long_lists() -> Vec<(&'static str, &'static str, Fill)> {
    /// Once it is open, what was there is only replaced.
    fn open(app: &mut ShellApp, screen: Screen) {
        if app.stack.current() != screen {
            app.open(screen);
        }
    }
    fn phone(app: &mut ShellApp, tab: PhoneTab) {
        open(app, Screen::Phone);
        app.stack.phone = tab;
        let number = |n: usize| PhoneNumber {
            label: format!("phone {n}"),
            number: format!("55501{n:05}"),
        };
        let contact = |n: usize| Contact {
            name: format!("Person {n}"),
            numbers: vec![number(n)],
            address: None,
        };
        app.state.contacts = (0..300).map(contact).collect();
        let calls = (0..40).map(|n| CallRecord {
            number: Some(number(n).number),
            name: Some(format!("Person {n}")),
            ..CallRecord::default()
        });
        app.state.phone_lists.calls = calls.collect();
        app.state.phone_lists.favourites = app.state.contacts[..40].to_vec();
    }
    vec![
        ("(\"row\", 2", "(\"row\", 299", |app| {
            phone(app, PhoneTab::Contacts)
        }),
        ("(\"call\", 0", "(\"call\", 39", |app| {
            phone(app, PhoneTab::Recents)
        }),
        ("(\"favourite\", 0", "(\"favourite\", 39", |app| {
            phone(app, PhoneTab::Favourites)
        }),
        ("(\"row\", 0", "(\"row\", 299", |app| {
            phone(app, PhoneTab::Contacts);
            app.contact_filter_open = true;
        }),
        ("(\"number\", 2", "(\"number\", 39", |app| {
            phone(app, PhoneTab::Contacts);
            let contacts = &app.state.contacts;
            let numbers = contacts.iter().take(40);
            let numbers = numbers.flat_map(|c| c.numbers.clone()).collect();
            app.contact_shown = Some(Contact {
                name: "Everybody".into(),
                numbers,
                address: None,
            });
        }),
        ("(\"row\", 0", "(\"row\", 29", |app| {
            open(app, Screen::Search);
            let known = |n: usize| {
                Destination::from_query(format!("Place {n}"), DestinationSource::Shortcut)
            };
            app.state.recents = (0..30).map(known).collect();
        }),
        ("(\"row\", 0", "(\"row\", 29", |app| {
            open(app, Screen::Search);
            app.nav_choices = (0..30).map(place_named).collect();
        }),
        ("(\"row\", 2", "(\"row\", 39", |app| {
            open(app, Screen::Fuel);
            app.state.places = Some((0..40).map(place_named).collect());
        }),
        ("(\"row\", 0", "(\"row\", 29", |app| {
            open(app, Screen::Video);
            let video = |n: usize| VideoItem {
                id: format!("v{n}"),
                title: format!("Video {n}"),
                channel: None,
                duration_s: None,
                url: String::new(),
            };
            app.state.video_results = (0..30).map(video).collect();
        }),
        ("(\"bar-choice\", Some(", "(\"bar-choice\", None", |app| {
            open(app, Screen::SideBar);
            let more = (0..30).map(|n| AppInfo {
                id: AppId::Android(format!("org.example.app{n}")),
                title: format!("App {n}"),
                available: true,
                running: false,
            });
            app.state.apps.extend(more);
        }),
    ]
}

fn place_named(n: usize) -> Place {
    let place = serde_json::json!({
        "name": format!("Place {n}"),
        "location": GeoPoint::new(30.0, -97.0),
    });
    serde_json::from_value(place).expect("a place")
}

#[test]
fn every_list_follows_the_finger_and_no_scroll_dials_or_opens() {
    for (i, (row, last, set)) in long_lists().into_iter().enumerate() {
        let mut reel = Reel::new();
        // It draws once before the list is there, as after an answer.
        set(&mut reel.app);
        reel.rest();
        set(&mut reel.app);
        reel.rest();
        let target = |reel: &mut Reel, row: &str| {
            take_targets();
            reel.step();
            let all = take_targets();
            let found = all.iter().find(|(_, name)| name.contains(row));
            found
                .unwrap_or_else(|| panic!("{i}: no {row} in {all:?}"))
                .0
        };
        let mut at = target(&mut reel, row).center();
        let page = |reel: &Reel| {
            let app = &reel.app;
            (
                format!("{:?} {:?}", app.stack, app.contact_shown),
                app.sent.len(),
                app.bar_place,
            )
        };
        let before = page(&reel);
        let (start, from) = (at, reel.app.list.y());
        reel.finger(at, Some(true));
        reel.drag(&mut at, vec2(0.0, -20.0), 1);
        assert_eq!(reel.app.list.y(), from, "{i}: it may still be a tap");
        reel.drag(&mut at, vec2(0.0, -30.0), 6);
        // One to one, from where the finger was no longer a tap.
        let moved = reel.app.list.y() - from;
        assert!((150.0..=200.0).contains(&moved), "{i}: {moved}");
        let held = reel.app.list.y();
        reel.drag(&mut at, vec2(0.0, -30.0), 1);
        assert!((reel.app.list.y() - held - 30.0).abs() < 0.1, "{i}");
        reel.finger(at, Some(false));
        reel.step();
        assert!(reel.app.list.rolls(), "{i}: it rolls on");
        assert!(reel.app.list.y() > held + 30.0, "{i}");
        assert_eq!(page(&reel), before, "{i}: a scroll does nothing else");
        // A finger that stops it does nothing else either.
        reel.finger(start, Some(true));
        let stopped = reel.app.list.y();
        reel.finger(start, None);
        reel.finger(start, Some(false));
        assert!(!reel.app.list.rolls(), "{i}");
        assert_eq!(reel.app.list.y(), stopped, "{i}");
        reel.rest();
        assert_eq!(page(&reel), before, "{i}: the touch only stopped it");
        // Back to the start against its end, and there it stands still.
        let mut at = start;
        reel.finger(at, Some(true));
        reel.drag(&mut at, vec2(0.0, 45.0), 5);
        reel.finger(at, Some(false));
        reel.rest_for(90);
        // As often as it takes from far down.
        for _ in 0..20 {
            let mut at = start;
            reel.finger(at, Some(true));
            reel.drag(&mut at, vec2(0.0, 45.0), 5);
            reel.finger(at, Some(false));
            reel.rest_for(90);
        }
        assert!(reel.app.list.y() < 0.01, "{i}");
        assert_eq!(page(&reel), before, "{i}");
        // The pages of the phone have no arrows; elsewhere they are still there.
        if i < 5 {
            take_targets();
            reel.step();
            let all = take_targets();
            assert!(!all.iter().any(|(_, name)| name.contains("list-down")));
        } else {
            let down = target(&mut reel, "list-down").center();
            reel.finger(down, Some(true));
            reel.finger(down, Some(false));
            reel.step();
            assert!(reel.app.list.y() > 50.0, "{i}: {}", reel.app.list.y());
            assert_eq!(page(&reel), before, "{i}");
        }
        // Down to the other end: the last row is whole there, with no empty room
        // under it.
        let down = |reel: &mut Reel| {
            let mut at = start;
            reel.finger(at, Some(true));
            reel.drag(&mut at, vec2(0.0, -45.0), 6);
            reel.finger(at, Some(false));
            reel.rest_for(90);
            assert!(!reel.app.list.rolls(), "{i}");
            reel.app.list.y()
        };
        let mut end = down(&mut reel);
        for _ in 0..60 {
            let next = down(&mut reel);
            if next == end {
                break;
            }
            end = next;
        }
        assert_eq!(down(&mut reel), end, "{i}: it stands still at its end");
        assert_eq!(end, reel.app.list.most(), "{i}");
        assert_eq!(page(&reel), before, "{i}");
        let bottom = target(&mut reel, last);
        assert!(bottom.height() >= MIN_TOUCH - 0.5, "{i}: {bottom:?}");
        let room = reel.app.list.seen().bottom() - bottom.bottom();
        // The favourites have the distance between two rows there.
        let most = if i == 2 { 70.0 } else { EDGE };
        assert!((-0.5..=most + 0.5).contains(&room), "{i}: {room}");
        // A tap there does something, so the scrolls above could have as well.
        reel.finger(bottom.center(), Some(true));
        reel.finger(bottom.center(), Some(false));
        reel.step();
        assert_ne!(page(&reel), before, "{i}: a tap");
    }
}

#[test]
fn a_finger_on_a_card_leaves_the_list_behind_it_alone() {
    type Card = fn(&mut Reel);
    /// How far a list is moved.
    type Moved = fn(&mut ShellApp) -> f32;
    let cards: [Card; 3] = [
        |reel| reel.call(CallStatus::Incoming),
        |reel| reel.arrival(),
        |reel| {
            let text = "The phone is not connected".into();
            let now = reel.now;
            reel.app.state.push_toast(ToastLevel::Warning, text, now);
        },
    ];
    let fuel = |app: &mut ShellApp| long_lists()[7].2(app);
    let liked = |app: &mut ShellApp| {
        if app.stack.current() != Screen::NowPlaying {
            app.open(Screen::NowPlaying);
            app.open_music_page(MusicPage::LIKED);
        }
    };
    let lists: [(Fill, Moved); 2] = [
        (fuel, |app| app.list.y()),
        (liked, |app| app.music.rolled()),
    ];
    for (i, card) in cards.into_iter().enumerate() {
        for (n, (open, y)) in lists.into_iter().enumerate() {
            let mut reel = Reel::new();
            for _ in 0..2 {
                open(&mut reel.app);
                reel.rest();
            }
            card(&mut reel);
            reel.rest_for(15);
            let rects = reel.app.card_rects.clone();
            assert_eq!(rects.len(), 1, "{i}");
            // Where the list lies behind it.
            let low = if rects[0].top() < 441.0 {
                rects[0].bottom() - 8.0
            } else {
                rects[0].top() + 8.0
            };
            let on = pos2(700.0, low);
            assert!(n == 1 || reel.app.list.seen().contains(on), "{i}");
            assert!(rects[0].contains(on), "{i}");
            let from = y(&mut reel.app);
            let mut at = on;
            reel.finger(at, Some(true));
            let away = if on.y > 441.0 { -30.0 } else { 30.0 };
            // First against the upper end, then the way that would move it.
            reel.drag(&mut at, vec2(0.0, away), 3);
            reel.drag(&mut at, vec2(0.0, -30.0), 8);
            assert_eq!(y(&mut reel.app), from, "{i} {n}: it follows");
            // The card may go while the finger is still there.
            reel.app.card_rects.clear();
            reel.drag(&mut at, vec2(0.0, -30.0), 2);
            assert_eq!(y(&mut reel.app), from, "{i} {n}");
            reel.finger(at, Some(false));
            reel.rest_for(5);
            assert_eq!(y(&mut reel.app), from, "{i} {n}: it rolls on");
        }
    }
}

#[test]
fn a_finger_on_a_card_does_not_stop_the_list_behind_it() {
    let mut reel = Reel::new();
    for _ in 0..2 {
        long_lists()[7].2(&mut reel.app);
        reel.rest();
    }
    reel.call(CallStatus::Incoming);
    reel.rest_for(15);
    let card = reel.app.card_rects[0];
    // Lifted without a tap: it moves on the way.
    let mut on = pos2(700.0, card.bottom() - 8.0);
    assert!(card.contains(on) && reel.app.list.seen().contains(on));
    let mut at = pos2(700.0, 800.0);
    reel.finger(at, Some(true));
    reel.drag(&mut at, vec2(0.0, -45.0), 6);
    reel.finger(at, Some(false));
    reel.step();
    assert!(reel.app.list.rolls());
    let before = reel.app.list.y();
    reel.finger(on, Some(true));
    reel.drag(&mut on, vec2(30.0, 0.0), 2);
    assert!(reel.app.list.rolls(), "it goes on");
    assert!(reel.app.list.y() > before);
    reel.finger(on, Some(false));
}

#[test]
fn an_answer_or_a_message_leaves_a_list_where_it_is() {
    for list in [7, 0] {
        for status in [NavDelivery::Failed, NavDelivery::Queued] {
            let mut reel = Reel::new();
            for _ in 0..2 {
                long_lists()[list].2(&mut reel.app);
                reel.rest();
            }
            let mut at = pos2(700.0, 700.0);
            reel.finger(at, Some(true));
            reel.drag(&mut at, vec2(0.0, -45.0), 6);
            let held = reel.app.list.y();
            assert!(held > 100.0);
            let outcome = NavOutcome {
                status,
                destination: Destination::from_query("park", DestinationSource::Screen),
                app: NavApp::Waze,
                candidates: Vec::new(),
                reason: None,
            };
            reel.app.on_nav_result(Ok(outcome), reel.now);
            reel.finger(at, None);
            assert_eq!(reel.app.list.y(), held, "{list} {status:?}");
        }
    }
}

#[test]
fn a_spoken_name_shows_its_first_matches() {
    let mut reel = Reel::new();
    for _ in 0..2 {
        long_lists()[3].2(&mut reel.app);
        reel.rest();
    }
    // The demo hears this word.
    for contact in reel.app.state.contacts.iter_mut().step_by(2) {
        contact.name = format!("Bronco {}", contact.name);
    }
    let now = reel.now;
    reel.app.press_mic(Target::Contacts, "", now);
    reel.app.list = List::at(3_000.0);
    for _ in 0..60 {
        reel.step();
        if reel.app.contact_filter == "bronco" {
            break;
        }
        assert!(reel.app.list.y() > 2_000.0, "nothing was said yet");
    }
    assert_eq!(reel.app.contact_filter, "bronco");
    assert!(reel.app.list.most() > 2_000.0);
    assert_eq!(reel.app.list.y(), 0.0);
}

/// The phone book with ten people for each letter.
fn letters(app: &mut ShellApp) {
    long_lists()[0].2(app);
    for (n, contact) in app.state.contacts.iter_mut().enumerate() {
        let letter = char::from(b'A' + (n / 10 % 26) as u8);
        contact.name = format!("{letter}. Demo {n}");
    }
    app.state.contacts.truncate(260);
}

#[test]
fn a_finger_slides_over_the_letters_and_calls_nobody() {
    let mut reel = Reel::new();
    for _ in 0..2 {
        letters(&mut reel.app);
        reel.rest();
    }
    let sent = reel.app.sent.len();
    take_targets();
    reel.step();
    let all = take_targets();
    let strip = all.iter().find(|(_, name)| name.contains("list-letters"));
    let strip = strip.expect("the strip").0;
    let mut at = pos2(strip.center().x, strip.top() + 20.0);
    reel.finger(at, Some(true));
    assert_eq!(reel.app.list.y(), 0.0);
    let mut before = 0.0;
    while at.y < strip.bottom() {
        reel.drag(&mut at, vec2(-6.0, 25.0), 1);
        let y = reel.app.list.y();
        assert!(y >= before, "{y} {before}");
        // Exactly at the beginning of a letter, or at the end of the list.
        let letter = 10.0 * phone::PERSON_ROW + phone::LETTER_HIGH;
        assert!(y % letter < 0.1 || y == reel.app.list.most(), "{y}");
        before = y;
    }
    // By now the finger is over the names, and it still means the strip.
    assert!(at.x < strip.left());
    let last = 25.0 * (10.0 * phone::PERSON_ROW + phone::LETTER_HIGH);
    assert_eq!(before, last, "the last letter");
    reel.finger(at, Some(false));
    reel.step();
    assert!(!reel.app.list.rolls() && reel.app.list.y() == before);
    assert_eq!(reel.app.sent.len(), sent);
    assert!(reel.app.guard.dialled().is_none());
}

#[test]
fn the_bubble_shows_the_letter_under_the_finger_also_at_the_end() {
    let mut reel = Reel::new();
    for _ in 0..2 {
        letters(&mut reel.app);
        // One name each for the last letters: the list cannot go as far as them.
        let contacts = &mut reel.app.state.contacts;
        contacts.truncate(230);
        for name in ["X. Demo", "Y. Demo", "Z. Demo"] {
            let mut one = contacts[0].clone();
            one.name = name.into();
            contacts.push(one);
        }
        reel.rest();
    }
    take_targets();
    reel.step();
    let all = take_targets();
    let strip = all.iter().find(|(_, name)| name.contains("list-letters"));
    let strip = strip.expect("the strip").0;
    let mut at = strip.center();
    reel.finger(at, Some(true));
    // The bubble is the only word of its size.
    let bubble = |reel: &Reel| -> String {
        let words = reel.shapes.iter().filter_map(|s| match s {
            Shape::Text(t) => Some(t),
            _ => None,
        });
        let large = words.filter(|t| t.galley.job.sections[0].format.font_id.size > 80.0);
        large.map(|t| t.galley.text().to_owned()).collect()
    };
    let mut seen = Vec::new();
    while at.y < strip.bottom() {
        reel.drag(&mut at, vec2(0.0, 5.0), 1);
        seen.push(bubble(&reel));
    }
    seen.dedup();
    assert!(
        seen.ends_with(&["W", "X", "Y", "Z"].map(String::from)),
        "{seen:?}"
    );
    assert_eq!(reel.app.list.y(), reel.app.list.most());
}

#[test]
fn the_letter_over_the_names_takes_no_tap_for_them() {
    let mut reel = Reel::new();
    for _ in 0..2 {
        letters(&mut reel.app);
        reel.rest();
    }
    // The second name lies half below the letter.
    reel.app.list = List::at(phone::PERSON_ROW * 1.6);
    reel.rest();
    let sent = reel.app.sent.len();
    take_targets();
    reel.step();
    let all = take_targets();
    let rows = all.iter().filter(|(_, name)| name.contains("\"row\""));
    let first = rows.map(|(r, _)| r.top()).fold(f32::MAX, f32::min);
    let under = reel.app.list.seen().top();
    assert!(first >= under + phone::LETTER_HIGH, "{first} {under}");
    let on = pos2(400.0, under + 20.0);
    reel.finger(on, Some(true));
    reel.finger(on, Some(false));
    reel.step();
    assert_eq!(reel.app.sent.len(), sent);
}

#[test]
fn a_page_without_arrows_shows_a_bar_only_while_it_moves() {
    let mut reel = Reel::new();
    for _ in 0..2 {
        long_lists()[1].2(&mut reel.app);
        reel.rest();
    }
    let bars = |reel: &Reel| {
        let thin = |s: &&Shape| {
            matches!(s, Shape::Rect(r) if (r.rect.width() - 6.0).abs() < 0.1
                && r.rect.left() > 1_300.0)
        };
        fn flat(s: &Shape) -> Vec<&Shape> {
            match s {
                Shape::Vec(all) => all.iter().flat_map(flat).collect(),
                other => vec![other],
            }
        }
        let all = reel.shapes.iter().flat_map(flat);
        all.collect::<Vec<_>>().iter().copied().filter(thin).count()
    };
    assert_eq!(bars(&reel), 0);
    let mut at = pos2(700.0, 600.0);
    reel.finger(at, Some(true));
    reel.drag(&mut at, vec2(0.0, -30.0), 3);
    assert_eq!(bars(&reel), 1);
    reel.finger(at, Some(false));
    reel.rest_for(120);
    reel.rest();
    assert_eq!(bars(&reel), 0);
}

#[test]
fn zero_that_is_held_begins_a_number_with_a_plus() {
    let mut reel = Reel::new();
    reel.app.open(Screen::Phone);
    reel.app.stack.phone = PhoneTab::Keypad;
    reel.rest();
    let key = |reel: &mut Reel, name: &str| {
        take_targets();
        reel.step();
        let all = take_targets();
        let found = all.into_iter().find(|(_, what)| what.contains(name));
        found.unwrap_or_else(|| panic!("no {name}")).0.center()
    };
    let zero = key(&mut reel, "(\"dial-key\", \"0\")");
    let hold = |reel: &mut Reel, at: Pos2, pictures: usize| {
        reel.finger(at, Some(true));
        for _ in 0..pictures {
            reel.step();
        }
        reel.finger(at, Some(false));
        reel.step();
    };
    hold(&mut reel, zero, 1);
    assert_eq!(reel.app.phone_digits, "0");
    // A plus inside a number would be none.
    hold(&mut reel, zero, 20);
    assert_eq!(reel.app.phone_digits, "00");
    let delete = key(&mut reel, "Delete");
    hold(&mut reel, delete, 1);
    assert_eq!(reel.app.phone_digits, "0", "a tap takes one away");
    reel.app.phone_digits = "0123456".into();
    reel.step();
    hold(&mut reel, delete, 40);
    assert_eq!(reel.app.phone_digits, "", "a finger that stays takes all");
    hold(&mut reel, zero, 20);
    assert_eq!(reel.app.phone_digits, "+");
}

#[test]
fn the_contacts_are_where_they_were_left() {
    let mut reel = Reel::new();
    for _ in 0..2 {
        long_lists()[0].2(&mut reel.app);
        reel.rest();
    }
    let two = |n: &str| PhoneNumber {
        label: n.into(),
        number: format!("555010{n}"),
    };
    for contact in &mut reel.app.state.contacts {
        contact.numbers = vec![two("1"), two("2")];
    }
    let mut at = pos2(700.0, 700.0);
    reel.finger(at, Some(true));
    reel.drag(&mut at, vec2(0.0, -45.0), 8);
    reel.finger(at, Some(false));
    reel.rest_for(90);
    let left = reel.app.list.y();
    assert!(left > 300.0);
    let on = pos2(400.0, 600.0);
    reel.finger(on, Some(true));
    reel.finger(on, Some(false));
    reel.rest();
    assert!(reel.app.contact_shown.is_some());
    assert_eq!(reel.app.list.y(), 0.0);
    reel.app.apply(UiAction::Back);
    reel.rest();
    assert!(reel.app.contact_shown.is_none());
    assert_eq!(reel.app.list.y(), left);
    // The same after a call to one of the numbers.
    reel.finger(on, Some(true));
    reel.finger(on, Some(false));
    reel.rest();
    assert!(reel.app.contact_shown.is_some());
    reel.call(CallStatus::Active);
    reel.rest_for(5);
    reel.call(CallStatus::Idle);
    reel.rest_for(30);
    assert!(reel.app.contact_shown.is_none());
    assert_eq!(reel.app.stack.current(), Screen::Phone);
    assert_eq!(reel.app.list.y(), left);
}

#[test]
fn a_call_is_there_at_once_and_gone_at_once() {
    let mut reel = Reel::new();
    reel.call(CallStatus::Incoming);
    reel.rest_for(20);
    reel.call(CallStatus::Active);
    reel.step();
    assert_eq!(reel.app.stack.current(), Screen::Phone);
    let first = reel.find("End").expect("the call");
    assert_eq!(first.1, 1.0);
    reel.rest_for(10);
    assert_eq!(reel.find("End"), Some(first));
    reel.app.apply(UiAction::Home);
    reel.step();
    assert!(reel.find("End").is_none());
    assert_eq!(reel.find("Waze").expect("home").1, 1.0);
}

#[test]
fn a_card_from_before_the_cover_does_not_come_back() {
    let mut reel = Reel::new();
    reel.arrival();
    reel.comes("Not now");
    let gone = ShellInput::Disconnected("eof".into());
    reel.app.state.apply(gone, reel.now);
    for _ in 0..5 {
        reel.step();
        assert!(reel.find("Not now").is_none());
    }
    reel.app.state.apply(ShellInput::Connected, reel.now);
    reel.app.show_event(ShellEvent::Hello { version: 1 });
    reel.app
        .show_event(ShellEvent::Foreground { app: AppId::Home });
    for _ in 0..5 {
        reel.step();
        assert!(reel.app.state.ready());
        assert!(reel.find("Not now").is_none(), "it flashes");
    }
}

#[test]
fn on_another_size_the_pill_of_a_tab_is_simply_there() {
    let mut reel = Reel::new();
    reel.app.open(Screen::NowPlaying);
    reel.app.open_music_page(MusicPage::LIBRARY);
    reel.rest();
    reel.grow();
    reel.step();
    assert_eq!(reel.app.motion.wait(), None);
}

#[test]
fn the_way_to_close_the_assistant_is_seen_on_its_card_by_day_too() {
    let mut reel = Reel::new();
    let (key, value) = ("shell.theme".into(), "light".into());
    reel.app.send(ShellCommand::SetSetting { key, value });
    reel.rest();
    reel.app.apply(UiAction::Assistant(true));
    reel.rest_for(12);
    fn discs(shapes: &[Shape], found: &mut Vec<Color32>) {
        for shape in shapes {
            match shape {
                Shape::Vec(all) => discs(all, found),
                Shape::Circle(c) if (c.radius - 30.0).abs() < 1.0 => found.push(c.fill),
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    discs(&reel.shapes, &mut found);
    assert!(found.contains(&Palette::LIGHT.surface_hi), "{found:?}");
}

#[test]
fn undo_and_done_take_taps_over_the_whole_bar() {
    let mut reel = Reel::new();
    let at = reel.at("Waze") + vec2(10.0, -115.0);
    reel.finger(at, Some(true));
    for _ in 0..25 {
        reel.finger(at, None);
    }
    reel.finger(at, Some(false));
    assert!(reel.app.home.arranging.is_some());
    take_targets();
    reel.step();
    let targets = take_targets();
    let place = |name: &str| {
        let found = targets.iter().find(|t| t.1.contains(name));
        found.unwrap_or_else(|| panic!("no {name}")).0
    };
    let (bar, undo, done) = (place("arrange-bar"), place("Undo"), place("Done"));
    assert_eq!((undo.height(), done.height()), (bar.height(), bar.height()));
    assert_eq!(undo.size(), done.size());
    assert!(done.height() >= 90.0);
    // Nothing to take back: it does nothing.
    reel.finger(undo.center(), Some(true));
    reel.finger(undo.center(), Some(false));
    assert!(reel.app.home.arranging.is_some());
}

impl Reel {
    /// Arranging, with the finger on what is at `from` and then at `to`.
    fn carry(&mut self, from: Pos2, to: Pos2) {
        if self.app.home.arranging.is_none() {
            let home = self.app.look().home;
            self.app.home.arranging = Some(crate::arrange::Arranging::new(home, self.now));
            self.step();
            self.step();
        }
        self.finger(from, Some(true));
        self.finger(from + (to - from) * 0.5, None);
        self.finger(to, None);
    }

    /// The tiles in the side bar: how high, and how much one sees of them.
    fn bar(&self) -> Vec<(f32, f32)> {
        let side = bar::APP_ICON;
        // The last tile is the one in the hand.
        let tiles = self.shapes.iter().filter_map(|s| match s {
            Shape::Mesh(m) => {
                let r = m.calc_bounds();
                let in_bar = (r.center().x - bar::CX).abs() < 1.0;
                let tile = in_bar && r.width() > side && r.width() < side * 1.5;
                let seen = f32::from(m.vertices[0].color.a()) / 255.0;
                tile.then_some((r.center().y, seen))
            }
            _ => None,
        });
        let mut tiles: Vec<_> = tiles.collect();
        if self.app.home.gestures.drag.is_some() {
            tiles.pop();
        }
        tiles
    }

    /// Width of the icon in the hand, which is drawn last.
    fn held(&self) -> f32 {
        let all = self.shapes.iter().rev();
        let mut meshes = all.filter_map(|s| match s {
            Shape::Mesh(m) => Some(m.calc_bounds().width()),
            _ => None,
        });
        meshes.next().expect("an icon")
    }
}

fn place(slot: usize) -> Pos2 {
    pos2(bar::CX, bar::APP_CY[slot])
}

#[test]
fn apps_of_the_bar_make_room_like_those_of_the_launcher() {
    for reduced in [false, true] {
        let mut reel = Reel::new();
        if reduced {
            reel.reduce();
        }
        reel.carry(place(0), place(1));
        // The app below goes up; the one in the hand is at once where it will land.
        let bar = reel.bar();
        let ((y, seen), landing) = (bar[0], bar[1]);
        let from = if reduced { 0.0 } else { MOST };
        assert!(y >= bar::APP_CY[0] - 1.0 && y <= bar::APP_CY[0] + from + 1.0);
        assert_eq!(y > bar::APP_CY[0] + 2.0, !reduced, "{bar:?}");
        assert!(seen > 0.0 && seen < 1.0, "{bar:?}");
        assert!((landing.0 - bar::APP_CY[1]).abs() <= 1.0, "{bar:?}");
        assert!(reel.wait <= STEP);
        reel.rest_for(8);
        assert_eq!(reel.bar()[0].1, 1.0);
        assert!(reel.app.motion.wait().is_none(), "it never rests");
        // Let go it is simply there, and nothing else moves.
        reel.finger(place(1), Some(false));
        for _ in 0..3 {
            reel.step();
            let bar = reel.bar();
            assert_eq!(bar.len(), 4);
            for ((y, seen), cy) in bar.into_iter().zip(bar::APP_CY) {
                assert!((y - cy).abs() <= 1.0 && seen == 1.0, "{y} {seen}");
            }
        }
        reel.rest();
    }
}

#[test]
fn an_icon_in_the_hand_gets_the_size_of_the_bar_on_its_way() {
    let mut reel = Reel::new();
    let icon = reel.app.layout(1334, 882).home().icon_rect(2).center();
    reel.carry(icon, icon + vec2(0.0, 60.0));
    let large = reel.held();
    reel.finger(place(1), None);
    let first = reel.held();
    assert!(first < large, "{first} {large}");
    let mut last = first;
    for _ in 0..5 {
        reel.finger(place(1), None);
        assert!(reel.held() <= last);
        last = reel.held();
    }
    assert!((last / large - bar::APP_ICON / 170.0).abs() < 0.03);
    assert!(first > last * 1.1, "{first} {last}");
    // The others in the bar make room meanwhile.
    reel.rest_for(3);
    assert!(reel.app.motion.wait().is_none(), "it never rests");
}

#[test]
fn a_tapped_app_is_marked_at_once_and_the_bar_gets_dark_with_its_picture() {
    let mut reel = Reel::new();
    let (key, value) = ("shell.theme".into(), serde_json::json!("light"));
    reel.app.send(ShellCommand::SetSetting { key, value });
    reel.rest();
    reel.app.apply(UiAction::OpenApp(AppId::Waze));
    let mark = |reel: &Reel| {
        reel.shapes.iter().find_map(|s| match s {
            Shape::Rect(r) if (r.rect.size() - bar::FRONT).length() < 0.1 => Some(r.fill),
            _ => None,
        })
    };
    reel.step();
    assert_eq!(mark(&reel), Some(Palette::LIGHT.text));
    // The mark follows the ground from day to night.
    reel.rest_for(12);
    assert_eq!(mark(&reel), Some(Palette::DARK.text));
    reel.app.apply(UiAction::Home);
    reel.rest();
    assert_eq!(mark(&reel), None);
}
