//! Fingers, long texts and small targets, on the whole shell without a window.

use carlink_core::ipc::{CallCommand, MusicCommand, PairingCommand, VideoCommand};
use carlink_core::{
    AppId, AppInfo, CallState, CallStatus, Contact, Destination, DestinationSource, PhoneNumber,
    ShellCommand, ToastLevel, VideoTarget, WaitingCall,
};
use eframe::App as _;
use egui::{
    Event, PointerButton, Pos2, RawInput, Rect, Shape, TouchDeviceId, TouchId, TouchPhase, pos2,
    vec2,
};

use crate::app::{ShellApp, UiAction};
use crate::keyboard::Key;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::ui::testing::{demo_sized, take_targets};

mod bar;

/// The car's two sizes, and others.
const SIZES: [(u32, u32); 5] = [
    (1334, 882),
    (1920, 882),
    (800, 480),
    (1280, 720),
    (1920, 720),
];
/// The car's two sizes.
const CAR: [(u32, u32); 2] = [(1334, 882), (1920, 882)];

/// The shell in a window of some size, with fingers.
struct Bench {
    app: ShellApp,
    ctx: egui::Context,
    frame: eframe::Frame,
    size: (u32, u32),
    time: f64,
    /// The finger that is the pointer, as in egui-winit: the first one.
    pointer: Option<u64>,
    events: Vec<Event>,
    /// The texts of the last frame with their sizes.
    font_sizes: Vec<(String, f32)>,
}

impl Bench {
    fn new(w: u32, h: u32) -> Self {
        let mut bench = Self {
            app: demo_sized(&format!("{w}x{h}")),
            ctx: egui::Context::default(),
            frame: eframe::Frame::_new_kittest(),
            size: (w, h),
            time: 0.0,
            pointer: None,
            events: Vec::new(),
            font_sizes: Vec::new(),
        };
        bench.draw();
        bench.draw();
        bench
    }

    fn layout(&self) -> Layout {
        self.app.layout(self.size.0, self.size.1)
    }

    /// One frame with the events so far. Returns the texts that were drawn.
    fn draw(&mut self) -> Vec<(String, Rect)> {
        let mut texts = Vec::new();
        self.font_sizes.clear();
        for shape in self.shapes() {
            let Shape::Text(t) = shape else { continue };
            for section in &t.galley.job.sections {
                let size = section.format.font_id.size;
                self.font_sizes.push((t.galley.text().to_owned(), size));
            }
            texts.push((t.galley.text().to_owned(), t.visual_bounding_rect()));
        }
        texts
    }

    /// One frame with the events so far. Returns what was drawn.
    fn shapes(&mut self) -> Vec<Shape> {
        self.time += 0.02;
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                vec2(self.size.0 as f32, self.size.1 as f32),
            )),
            time: Some(self.time),
            events: std::mem::take(&mut self.events),
            ..RawInput::default()
        };
        let (app, frame) = (&mut self.app, &mut self.frame);
        app.raw_input_hook(&self.ctx, &mut input);
        let mut out = self.ctx.run_ui(input, |ui| app.ui(ui, frame));
        out.textures_delta.clear();
        out.shapes.into_iter().map(|s| s.shape).collect()
    }

    /// Waze in front, and its window there.
    fn waze(&mut self) {
        self.app.send(ShellCommand::Launch { app: AppId::Waze });
        self.draw();
        let hold = crate::app::OPENING_HOLD_MS + 10;
        std::thread::sleep(std::time::Duration::from_millis(hold));
        self.draw();
        assert!(!self.app.window_needs_full());
    }

    /// The car has another size for the picture, or not.
    fn offer_size(&mut self, other: Option<u8>) {
        let display = self.app.state.display.as_mut();
        display.expect("a display").other_area = other;
    }

    /// What egui-winit makes of a touch.
    fn touch(&mut self, id: u64, phase: TouchPhase, pos: Pos2) {
        self.events.push(Event::Touch {
            device_id: TouchDeviceId(1),
            id: TouchId(id),
            phase,
            pos,
            force: None,
        });
        if self.pointer.is_some_and(|p| p != id) {
            return;
        }
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        match phase {
            TouchPhase::Start => {
                self.pointer = Some(id);
                self.events.push(Event::PointerMoved(pos));
                self.events.push(button(true));
            }
            TouchPhase::Move => self.events.push(Event::PointerMoved(pos)),
            TouchPhase::End => {
                self.pointer = None;
                self.events.push(button(false));
                self.events.push(Event::PointerGone);
            }
            TouchPhase::Cancel => {
                self.pointer = None;
                self.events.push(Event::PointerGone);
            }
        }
    }

    /// A touch event and the frame that shows it.
    fn step(&mut self, id: u64, phase: TouchPhase, pos: Pos2) {
        self.touch(id, phase, pos);
        self.draw();
    }

    fn tap(&mut self, pos: Pos2) {
        self.step(1, TouchPhase::Start, pos);
        self.step(1, TouchPhase::End, pos);
        self.draw();
    }

    fn icon(&self, cell: usize) -> Pos2 {
        self.layout().home().icon_rect(cell).center()
    }

    /// Opens the search and says where a key is.
    fn key(&self, key: Key) -> Pos2 {
        let l = self.layout();
        let cells = self.app.keyboard.rows().concat();
        l.keyboard_keys(l.search(l.content_rect()).keyboard, &cells)
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, rect)| rect.center())
            .expect("the key")
    }

    fn typing(w: u32, h: u32) -> Self {
        let mut bench = Self::new(w, h);
        bench.app.open(Screen::Search);
        bench.draw();
        bench
    }

    fn typed(&self) -> &str {
        self.app.search.text()
    }

    fn launches(&self) -> usize {
        let opened = self.app.opening.is_some() || self.app.state.external_foreground();
        usize::from(opened || self.app.stack.current() != Screen::Home)
    }
}

#[test]
fn a_touch_that_is_taken_away_taps_nothing() {
    for (w, h) in SIZES {
        let mut b = Bench::new(w, h);
        let icon = b.icon(1);
        for moved in [0.0, 200.0] {
            b.step(1, TouchPhase::Start, icon);
            b.step(1, TouchPhase::Move, icon + vec2(moved, 0.0));
            b.step(1, TouchPhase::Cancel, icon + vec2(moved, 0.0));
            b.draw();
            assert_eq!(b.launches(), 0, "{w}x{h}");
            assert!(!b.ctx.input(|i| i.pointer.any_down()));
        }
        b.tap(icon);
        assert_eq!(b.launches(), 1, "the next tap works");
    }
    // On a key, and everything in one frame.
    let mut b = Bench::typing(800, 480);
    let g = b.key(Key::Char('g'));
    b.touch(1, TouchPhase::Start, g);
    b.step(1, TouchPhase::Cancel, g);
    b.draw();
    assert_eq!(b.typed(), "");
    b.tap(b.key(Key::Char('h')));
    assert_eq!(b.typed(), "h");
}

#[test]
fn a_second_finger_neither_types_nor_disturbs_the_first() {
    let mut b = Bench::typing(800, 480);
    let (g, k) = (b.key(Key::Char('g')), b.key(Key::Char('k')));
    b.step(1, TouchPhase::Start, g);
    b.step(2, TouchPhase::Start, k);
    b.step(2, TouchPhase::Move, k + vec2(3.0, 0.0));
    b.step(1, TouchPhase::End, g);
    assert_eq!(b.typed(), "g");
    // The second one is the last to leave.
    b.step(2, TouchPhase::Move, k);
    b.step(2, TouchPhase::End, k);
    b.draw();
    assert_eq!(b.typed(), "g");
    b.tap(k);
    assert_eq!(b.typed(), "gk");

    let mut b = Bench::new(1920, 720);
    let (first, second) = (b.icon(1), b.icon(6));
    b.step(1, TouchPhase::Start, first);
    b.step(2, TouchPhase::Start, second);
    b.step(2, TouchPhase::End, second);
    assert_eq!(b.launches(), 0);
    b.step(1, TouchPhase::End, first);
    b.draw();
    assert_eq!(b.launches(), 1);
}

#[test]
fn backspace_deletes_once_per_tap_and_stops_with_the_finger() {
    let mut b = Bench::typing(800, 480);
    b.app.search.set_text("abcdefghij".into(), 0);
    let del = b.key(Key::Backspace);
    b.tap(del);
    assert_eq!(b.typed(), "abcdefghi");
    // Down and up between two frames.
    b.touch(1, TouchPhase::Start, del);
    b.step(1, TouchPhase::End, del);
    b.draw();
    assert_eq!(b.typed(), "abcdefgh");

    let wait = std::time::Duration::from_millis(crate::keyboard::REPEAT_DELAY_MS + 50);
    for gone in ["cancelled", "slid off"] {
        b.app.search.set_text("abcdefgh".into(), 0);
        b.step(1, TouchPhase::Start, del);
        match gone {
            "cancelled" => b.step(1, TouchPhase::Cancel, del),
            _ => b.step(1, TouchPhase::Move, pos2(400.0, 100.0)),
        }
        std::thread::sleep(wait);
        b.draw();
        b.draw();
        assert_eq!(b.typed(), "abcdefg", "{gone}");
        assert_eq!(b.app.repeat.held_key(), None, "{gone}");
        if gone == "slid off" {
            b.step(1, TouchPhase::End, pos2(400.0, 100.0));
        }
    }
    // Held, it repeats.
    b.app.search.set_text("abcdefgh".into(), 0);
    b.step(1, TouchPhase::Start, del);
    std::thread::sleep(wait);
    b.draw();
    assert_eq!(b.typed(), "abcdef");
    // The screen changes under the finger: nothing is left running.
    b.app.apply(UiAction::Home);
    b.draw();
    b.step(1, TouchPhase::End, del);
    assert_eq!(b.app.repeat.held_key(), None);
}

#[test]
fn every_kind_of_key_works_with_a_finger() {
    let mut b = Bench::typing(1280, 720);
    let mut press = |keys: &[Key]| {
        for key in keys {
            b.tap(b.key(*key));
        }
        b.typed().to_owned()
    };
    use Key::{Backspace, Char, Go, Layer, Shift, Space};
    assert_eq!(press(&[Space, Shift, Char('a'), Char('b')]), "Ab");
    assert_eq!(press(&[Space, Space, Layer, Char('7')]), "Ab 7");
    assert_eq!(press(&[Shift, Char('%'), Char('\\')]), "Ab 7%\\");
    assert_eq!(press(&[Shift, Char('@'), Layer, Char('z')]), "Ab 7%\\@z");
    assert_eq!(press(&[Backspace, Backspace]), "Ab 7%\\");
    press(&[Go]);
    let navigated = |c: &ShellCommand| matches!(c, ShellCommand::Navigate { .. });
    assert_eq!(b.app.sent.iter().filter(|c| navigated(c)).count(), 1);
}

#[test]
fn a_tap_while_a_page_slides_in_opens_what_is_under_the_finger() {
    let mut b = Bench::new(800, 480);
    for i in 0..4 {
        b.app.state.apps.push(AppInfo {
            id: AppId::Android(format!("com.example.app{i}")),
            title: format!("App {i}"),
            available: true,
            running: false,
        });
    }
    let l = b.layout();
    let grid = l.home().grid;
    let apps = crate::tiles::launcher_tiles(&b.app.state.apps);
    assert!(apps.len() > l.home().per_page(), "two pages");
    // The page turned, but the picture has only moved a little.
    b.app.home.page = 1;
    b.app.home.scroll = 0.05;
    let at = b.icon(1) - vec2(grid.width() * 0.05, 0.0);
    b.touch(1, TouchPhase::Start, at);
    b.step(1, TouchPhase::End, at);
    b.draw();
    let expected = {
        let ids: Vec<AppId> = apps.iter().map(|t| t.id.clone()).collect();
        b.app.look().home.arrange(&ids).0[1].clone()
    };
    assert_eq!(expected, AppId::Waze);
    assert_eq!(b.app.state.foreground, Some(expected));
}

/// A name, and how to get there.
type Situation = (&'static str, fn(&mut Bench));

/// Everything that can be tapped, by situation.
fn situations() -> Vec<Situation> {
    fn ringing() -> CallState {
        CallState {
            status: CallStatus::Active,
            number: Some("1".into()),
            waiting: Some(WaitingCall {
                number: Some("2".into()),
                name: Some(LONG.into()),
                incoming: true,
            }),
            ..CallState::default()
        }
    }
    vec![
        ("home", |_| {}),
        ("home while navigating", |b| {
            let input = carlink_core::ipc::DestinationInput::Text {
                text: "coffee".into(),
            };
            b.app.navigate_input(input, None);
            b.app.pump(0);
            b.app.apply(UiAction::Home);
        }),
        ("a turn on home", |b| {
            b.app.state.turns = crate::demo::turn("long")
        }),
        ("a turn beside the player", |b| {
            b.app.open(Screen::NowPlaying);
            b.app.state.turns = crate::demo::turn("turn");
        }),
        ("search", |b| b.app.open(Screen::Search)),
        ("search with text", |b| {
            b.app.open(Screen::Search);
            b.app.search.set_text("coffee".into(), 0);
            b.draw();
            std::thread::sleep(std::time::Duration::from_millis(400));
        }),
        ("fuel", |b| b.app.open(Screen::Fuel)),
        ("music", |b| b.app.open(Screen::NowPlaying)),
        ("music search", |b| {
            b.app.open(Screen::NowPlaying);
            b.app.open_music_search();
            let request_id = b.app.request_id();
            b.app.send(ShellCommand::Music(MusicCommand::Search {
                request_id,
                query: "a".into(),
            }));
        }),
        ("music page: home", |b| {
            b.app.open(Screen::NowPlaying);
            b.app.open_music_page(carlink_core::MusicPage::HOME);
        }),
        ("music page: artist", |b| {
            b.app.open(Screen::NowPlaying);
            b.app.open_music_page("spotify:artist:demo");
        }),
        ("music page: library", |b| {
            b.app.open(Screen::NowPlaying);
            b.app.open_music_page(carlink_core::MusicPage::LIBRARY);
        }),
        ("music page: liked", |b| {
            b.app.open(Screen::NowPlaying);
            b.app.open_music_page(carlink_core::MusicPage::LIKED);
        }),
        ("music page: album", |b| {
            b.app.open(Screen::NowPlaying);
            b.app.open_music_page("spotify:album:demo");
        }),
        ("video", |b| {
            b.app.open(Screen::Video);
            let request_id = b.app.request_id();
            b.app.send(ShellCommand::Video(VideoCommand::Search {
                request_id,
                query: "a".into(),
            }));
        }),
        ("an open video", |b| {
            b.app.send(ShellCommand::Video(VideoCommand::Play {
                target: VideoTarget::Id { id: "demo1".into() },
            }));
            b.app.pump(0);
        }),
        ("the controls of an open video", |b| {
            b.app.send(ShellCommand::Video(VideoCommand::Play {
                target: VideoTarget::Id { id: "demo1".into() },
            }));
            b.app.pump(0);
            b.app.apply(UiAction::Home);
            b.app.open(Screen::Video);
        }),
        ("phone", |b| b.app.open(Screen::Phone)),
        ("contact filter", |b| {
            b.app.open(Screen::Phone);
            b.app.contact_filter_open = true;
        }),
        ("two calls with a keypad", |b| {
            b.app.open(Screen::Phone);
            b.app.state.call.status = CallStatus::Active;
            b.app.state.call.held = Some(WaitingCall::default());
            b.app.call_keypad = true;
        }),
        ("a call beside another screen", |b| {
            b.app.state.call.status = CallStatus::Active;
            b.app.state.call.name = Some(LONG.into());
        }),
        ("settings", |b| b.app.open(Screen::Settings)),
        ("display", |b| b.app.open(Screen::Display)),
        ("side bar", |b| b.app.open(Screen::SideBar)),
        ("iphone", |b| b.app.open(Screen::Bluetooth)),
        ("bluetooth", |b| b.app.open(Screen::BluetoothSwitches)),
        ("wi-fi", |b| b.app.open(Screen::Wifi)),
        ("starlink", |b| b.app.open(Screen::Starlink)),
        ("starlink off", |b| assert!(b.app.show_page("starlink-off"))),
        ("password", |b| assert!(b.app.show_page("wifi-typed"))),
        ("other network", |b| assert!(b.app.show_page("wifi-other"))),
        ("pairing", |b| b.app.open(Screen::Pairing)),
        ("pairing with codes", |b| {
            b.app.open(Screen::Pairing);
            for command in [
                PairingCommand::StartHttpPairing,
                PairingCommand::StartBluetoothPairing,
            ] {
                b.app.send(ShellCommand::Pairing(command));
            }
        }),
        ("phone setup", |b| {
            b.app.open(Screen::Settings);
            b.app.apply(UiAction::PhoneSetup(true));
        }),
        ("phone setup, expired", |b| {
            b.app.open(Screen::Settings);
            b.app.apply(UiAction::PhoneSetup(true));
            b.app.pump(0);
            b.app
                .send(ShellCommand::Pairing(PairingCommand::CancelHttpPairing));
        }),
        ("a waiting call", |b| b.app.state.call = ringing()),
        ("arrival and toasts", |b| {
            b.app.state.arrival = Some(crate::state::Arrival {
                destination: Destination::from_query(LONG, DestinationSource::Shortcut),
                timeout_s: 60,
                at_ms: b.app.now_ms(),
                again: false,
            });
            for _ in 0..3 {
                let now = b.app.now_ms();
                b.app
                    .state
                    .push_toast(ToastLevel::Info, format!("{LONG}{now}"), now);
            }
        }),
        ("a usual place", |b| {
            b.app.send(ShellCommand::Launch { app: AppId::Waze });
            b.app.pump(0);
            let mut card = crate::demo::place_card();
            card.first.name = LONG.into();
            card.others[0].name = LONG.into();
            let card = Some(card);
            b.app
                .show_event(carlink_core::ShellEvent::PlaceCard { card });
        }),
        ("assistant", |b| b.app.assistant_open = true),
        ("assistant over a map", |b| {
            b.app.send(ShellCommand::Launch { app: AppId::Waze });
            b.app.pump(0);
            b.app.assistant_open = true;
        }),
        ("typing into an app", |b| {
            b.app.send(ShellCommand::Launch { app: AppId::Waze });
            b.app.pump(0);
            b.app.apply(UiAction::TypeSheet(true));
        }),
    ]
}

const LONG: &str = "Dr. Wilhelmina WWWWWWWWW 👨\u{200D}👩\u{200D}👧 🎸 von und zu Hohenschwangau-\
                    Neuschwanstein, 🇺🇸 the third of that name, with everything that goes with it";

#[test]
fn every_target_is_large_enough_for_a_finger() {
    let mut small = Vec::new();
    for (w, h) in SIZES {
        for (name, set) in situations() {
            let mut b = Bench::new(w, h);
            set(&mut b);
            b.draw();
            take_targets();
            b.draw();
            let least = b.layout().touch(crate::sizes::MIN_TOUCH) - 0.5;
            let targets = take_targets();
            assert!(targets.len() >= 3, "{name}: {targets:?}");
            for (rect, what) in targets {
                if rect.width() < least || rect.height() < least {
                    let size = rect.size();
                    small.push(format!("{w}x{h} {name}: {what} is {size:?} of {least}"));
                }
                let window = vec2(w as f32, h as f32) + vec2(1.0, 1.0);
                if !Rect::from_min_size(pos2(-0.5, -0.5), window).contains_rect(rect) {
                    small.push(format!(
                        "{w}x{h} {name}: {what} is off the screen: {rect:?}"
                    ));
                }
            }
        }
    }
    assert!(small.is_empty(), "{}", small.join("\n"));
}

#[test]
fn long_names_with_emoji_stay_on_the_screen() {
    let mut wide = Vec::new();
    for (w, h) in SIZES {
        for (name, set) in situations() {
            if name.starts_with("music page") || name == "music search" {
                // Lists run out under the edge of the screen on purpose.
                continue;
            }
            let mut b = Bench::new(w, h);
            set(&mut b);
            b.draw();
            one_page(&mut b);
            let long = LONG.repeat(20) + "\nand a second line";
            let state = &mut b.app.state;
            state.contacts = vec![Contact {
                name: long.clone(),
                numbers: vec![PhoneNumber {
                    label: String::new(),
                    number: "5".repeat(500),
                }],
                address: None,
            }];
            if let Some(track) = &mut state.now_playing {
                track.title.clone_from(&long);
                track.artist = Some(long.clone());
                track.album = Some(long.clone());
            }
            state.call.name = Some(long.clone());
            state.video.title = state.video.title.as_ref().map(|_| long.clone());
            for item in &mut state.video_results {
                item.title.clone_from(&long);
            }
            for item in &mut state.music_results {
                item.title.clone_from(&long);
            }
            b.app.contact_filter.clone_from(&long);
            b.app.music_query.clone_from(&long);
            b.app.video_query.clone_from(&long);
            if b.app.type_sheet.is_some() {
                b.app.type_sheet = Some(long.clone());
            }
            let window = Rect::from_min_size(Pos2::ZERO, vec2(w as f32, h as f32)).expand(1.0);
            for (text, mut rect) in b.draw() {
                if [
                    "phone",
                    "phone setup",
                    "phone setup, expired",
                    "settings",
                    "wi-fi",
                ]
                .contains(&name)
                {
                    // The rows run out below, but never to the side.
                    rect.max.y = rect.max.y.min(window.max.y);
                    rect.min.y = rect.min.y.min(rect.max.y);
                }
                if !window.contains_rect(rect) {
                    let text: String = text.chars().take(30).collect();
                    wide.push(format!("{w}x{h} {name}: {text:?} at {rect:?}"));
                }
            }
        }
    }
    assert!(wide.is_empty(), "{}", wide.join("\n"));
}

#[test]
fn an_answer_is_one_tap_even_when_the_frame_is_late() {
    let mut b = Bench::new(800, 480);
    b.app.state.call.status = CallStatus::Incoming;
    b.draw();
    take_targets();
    b.draw();
    let answer = take_targets()
        .into_iter()
        .find(|(_, what)| what.contains("Answer"))
        .map(|(rect, _)| rect.center())
        .expect("Answer");
    b.touch(1, TouchPhase::Start, answer);
    b.step(1, TouchPhase::End, answer);
    b.draw();
    let answers = ShellCommand::Call(CallCommand::Answer);
    assert_eq!(b.app.sent.iter().filter(|c| **c == answers).count(), 1);
}

/// The music screen on a page of the demo, with its answers in.
fn music_page(uri: &str) -> Bench {
    let mut b = Bench::new(1920, 720);
    b.app.open(Screen::NowPlaying);
    b.draw();
    b.app.open_music_page(uri);
    b.draw();
    take_targets();
    b.draw();
    b
}

fn target(what: &str) -> Rect {
    let all = take_targets();
    let found = all.iter().find(|(_, name)| name.contains(what));
    found.unwrap_or_else(|| panic!("no {what} in {all:?}")).0
}

#[test]
fn a_song_plays_with_the_rest_of_its_album_and_back_leads_to_the_album() {
    let mut b = music_page("spotify:album:demo");
    let song = target("\"song\", (0, 2)");
    b.tap(song.center());
    let play = ShellCommand::Music(MusicCommand::Play {
        target: carlink_core::MusicTarget::InContext {
            context: "spotify:album:demo".into(),
            uri: "spotify:track:demo2".into(),
        },
    });
    assert!(b.app.sent.contains(&play));
    // The player came up; Back goes to the album, the player and the launcher.
    take_targets();
    b.draw();
    target("seek-bar");
    b.app.apply(UiAction::Back);
    b.draw();
    target("\"song\", (0, 2)");
    b.app.apply(UiAction::Back);
    assert_eq!(b.app.stack.current(), Screen::NowPlaying);
    b.app.apply(UiAction::Back);
    assert_eq!(b.app.stack.current(), Screen::Home);
}

#[test]
fn a_finger_moves_a_page_and_plays_nothing() {
    let mut b = music_page("spotify:album:demo");
    let song = target("\"song\", (0, 3)").center();
    let sent = b.app.sent.len();
    b.step(1, TouchPhase::Start, song);
    for i in 1..=8 {
        b.step(1, TouchPhase::Move, song - vec2(0.0, 25.0 * i as f32));
    }
    b.step(1, TouchPhase::End, song - vec2(0.0, 200.0));
    take_targets();
    b.draw();
    assert!(target("\"song\", (0, 3)").center().y < song.y - 80.0);
    let plays = |c: &ShellCommand| matches!(c, ShellCommand::Music(MusicCommand::Play { .. }));
    assert!(!b.app.sent[sent..].iter().any(plays));
}

#[test]
fn the_artist_of_the_song_leads_to_the_page_and_the_radio() {
    let mut b = Bench::new(1920, 720);
    b.app.open(Screen::NowPlaying);
    b.draw();
    take_targets();
    b.draw();
    // The upper one is the artist.
    let links = take_targets();
    let mut links: Vec<Rect> = links
        .iter()
        .filter(|(_, name)| name.contains("link"))
        .map(|(rect, _)| *rect)
        .collect();
    links.sort_by(|a, b| a.top().total_cmp(&b.top()));
    assert_eq!(links.len(), 2, "the album and the artist");
    b.tap(links[0].center());
    take_targets();
    b.draw();
    b.tap(target("Radio").center());
    let radio = ShellCommand::Music(MusicCommand::Radio {
        uri: "spotify:artist:demo".into(),
    });
    assert!(b.app.sent.contains(&radio));
}

#[test]
fn a_page_that_fails_says_why_and_can_be_asked_for_again() {
    let mut b = music_page("spotify:album:demo");
    let uri = "spotify:album:gone";
    b.app.state.expect_music_page(9_999, uri, b.app.now_ms());
    b.app.state.apply(
        crate::state::ShellInput::Event(Box::new(carlink_core::ShellEvent::MusicPage {
            request_id: 9_999,
            result: Err(carlink_core::ServiceError::unavailable("no internet")),
        })),
        0,
    );
    assert_eq!(
        b.app.state.music_page(uri),
        Some(&Err("No internet".to_owned()))
    );
    b.app.open_music_page(uri);
    b.draw();
    assert!(
        b.app.state.music_page(uri).is_some_and(Result::is_ok),
        "opening it asks again"
    );
}

/// The situations in which everything on the screen is of the bar, the launcher or
/// the cards.
const FRAME: [&str; 8] = [
    "a usual place",
    "home",
    "a waiting call",
    "a call beside another screen",
    "a turn on home",
    "arrival and toasts",
    "assistant",
    "typing into an app",
];

#[test]
fn the_bar_and_the_launcher_have_no_small_text_in_the_car() {
    for (w, h) in CAR {
        for (name, set) in situations() {
            if !FRAME.contains(&name) {
                continue;
            }
            let mut b = Bench::new(w, h);
            // With a badge and the arrows.
            b.app.state.missed_calls = 120;
            b.offer_size(Some(1));
            set(&mut b);
            b.draw();
            b.draw();
            assert!(!b.font_sizes.is_empty(), "{name}");
            for (text, size) in &b.font_sizes {
                let least = crate::sizes::MIN_TEXT;
                assert!(*size >= least, "{w}x{h} {name}: {text:?} is {size}");
            }
        }
    }
}

#[test]
fn hit_areas_of_the_bar_and_the_launcher_are_large_and_apart() {
    for (w, h) in CAR {
        for call in [false, true] {
            let mut b = Bench::new(w, h);
            for i in 0..12 {
                b.app.state.apps.push(AppInfo {
                    id: AppId::Android(format!("com.example.app{i}")),
                    title: format!("App {i}"),
                    available: true,
                    running: false,
                });
            }
            b.offer_size(Some(1));
            if call {
                b.app.state.call.status = CallStatus::Active;
            }
            b.app.state.turns = crate::demo::turn("turn");
            b.draw();
            b.app.apply(UiAction::Home);
            b.draw();
            take_targets();
            b.draw();
            let mut hits: Vec<(Rect, String)> = take_targets();
            // The arrows, the clock, four apps, the turn, Home, the line of the turn, both
            // halves of the dots. In a call End too.
            assert_eq!(hits.len(), 11 + usize::from(call), "{hits:?}");
            for (i, cell) in b.layout().home().cells.iter().enumerate() {
                hits.push((*cell, format!("cell {i}")));
            }
            for (i, (rect, what)) in hits.iter().enumerate() {
                let least = crate::sizes::MIN_TOUCH - 0.1;
                assert!(
                    rect.width() >= least && rect.height() >= least,
                    "{w}x{h} {what} {rect:?}"
                );
                for (other, name) in &hits[..i] {
                    let shared = rect.intersect(*other);
                    let apart = shared.width() < 0.6 || shared.height() < 0.6;
                    assert!(apart, "{w}x{h} {what} lies on {name}");
                }
            }
        }
    }
}

/// Home with the finger down for `ms`, over an app or not.
fn held_home(over_app: bool, ms: u64) -> Bench {
    let mut b = Bench::new(1334, 882);
    if over_app {
        b.waze();
    } else {
        b.app.open(Screen::Settings);
        b.draw();
    }
    let home = pos2(74.0, 813.0);
    b.step(1, TouchPhase::Start, home);
    b.time += ms as f64 / 1000.0;
    b.draw();
    b.draw();
    b.step(1, TouchPhase::End, home);
    b.draw();
    b
}

#[test]
fn home_held_over_an_app_types_into_it_and_a_tap_goes_home() {
    let held = held_home(true, 1_000);
    assert!(held.app.type_sheet.is_some());
    assert!(held.app.state.external_foreground(), "the app stays");
    assert!(!held.app.sent.contains(&ShellCommand::GoHome));

    // A slow tap is still one.
    for ms in [0, 700] {
        let tapped = held_home(true, ms);
        assert!(tapped.app.type_sheet.is_none());
        assert!(tapped.app.sent.contains(&ShellCommand::GoHome));
    }

    // On our own screens there is nothing to type into.
    let held = held_home(false, 1_000);
    assert!(held.app.type_sheet.is_none());
    assert_eq!(held.app.stack.current(), Screen::Home);
}

#[test]
fn the_bar_keeps_its_size_while_the_window_grows_again() {
    let mut b = Bench::new(1334, 882);
    b.waze();
    b.size.0 = 148;
    let places = |b: &mut Bench| {
        take_targets();
        b.draw();
        let mut targets = take_targets();
        targets.retain(|(_, what)| what.contains("dock-home") || what.contains("dock-clock"));
        targets
    };
    let beside = places(&mut b);
    assert_eq!(beside.len(), 2);
    b.app.apply(UiAction::Home);
    // The new width takes a few pictures to arrive.
    for _ in 0..3 {
        assert_eq!(places(&mut b), beside);
    }
}

#[test]
fn over_an_app_only_warnings_are_shown() {
    let mut b = Bench::new(1334, 882);
    b.waze();
    let now = b.app.now_ms();
    b.app.state.toasts.clear();
    for (level, text) in [(ToastLevel::Info, "Saved"), (ToastLevel::Error, "Failed")] {
        b.app.state.push_toast(level, text.into(), now);
    }
    let over = |b: &mut Bench, text| b.draw().iter().any(|(t, _)| t == text);
    assert!(over(&mut b, "Failed") && !over(&mut b, "Saved"));
    b.app.apply(UiAction::Home);
    assert!(over(&mut b, "Failed") && over(&mut b, "Saved"));
}

#[test]
fn an_app_beside_the_working_assistant_gets_its_touches() {
    let mut b = Bench::new(1334, 882);
    b.waze();
    b.app.send(ShellCommand::Assistant { start: true });
    b.draw();
    take_targets();
    b.draw();
    assert!(b.app.assistant_open && !b.app.window_needs_full());
    let bar = b.layout().dock_rect().expand(0.5);
    let targets = take_targets();
    assert!(targets.len() >= 6, "{targets:?}");
    for (rect, what) in targets {
        assert!(bar.contains_rect(rect), "{what} at {rect:?}");
    }
}

#[test]
fn the_arrows_are_there_only_when_the_car_has_another_size() {
    let mut b = Bench::new(1334, 882);
    let arrows = pos2(74.0, 45.0);
    for (other, asked) in [(None, false), (Some(1), true)] {
        b.offer_size(other);
        b.draw();
        b.tap(arrows);
        let sent = b.app.sent.contains(&ShellCommand::SwitchScreenSize);
        assert_eq!(sent, asked);
    }
}

/// Hides an app, so that the others fill one page of the small picture.
fn one_page(b: &mut Bench) {
    let settings = b.app.state.settings.as_mut().expect("settings");
    settings.look.home.hidden = vec![AppId::Starlink];
}

#[test]
fn the_order_of_the_icons_is_the_same_in_both_sizes() {
    let mut first = Vec::new();
    for (w, h) in [CAR[0], CAR[1], CAR[0]] {
        let mut b = Bench::new(w, h);
        one_page(&mut b);
        let settings = b.app.state.settings.as_mut().expect("settings");
        settings.look.home.order = vec![AppId::Settings, AppId::Waze, AppId::Phone];
        let mut texts = b.draw();
        let per_page = b.layout().home().per_page();
        assert_eq!(per_page, if w == 1920 { 10 } else { 8 });
        let tiles = crate::tiles::launcher_tiles(&b.app.state.apps);
        texts.retain(|(text, _)| tiles.iter().any(|tile| tile.title == *text));
        // By row, then from left to right.
        let row = |r: &Rect| (r.center().y / 100.0) as u32;
        texts.sort_by(|(_, a), (_, b)| {
            let across = a.center().x.total_cmp(&b.center().x);
            row(a).cmp(&row(b)).then(across)
        });
        let names: Vec<String> = texts.into_iter().map(|(text, _)| text).take(8).collect();
        assert!(names[0].contains("Settings"), "{names:?}");
        if first.is_empty() {
            first.clone_from(&names);
        }
        assert_eq!(names, first, "{w}x{h}");
        let saves = |c: &ShellCommand| matches!(c, ShellCommand::SetSetting { .. });
        assert!(!b.app.sent.iter().any(saves), "nothing is saved for it");
    }
}

/// Names of the apps that are on the launcher now.
fn names_on_home(b: &mut Bench) -> Vec<String> {
    let tiles = crate::tiles::launcher_tiles(&b.app.state.apps);
    let bar = b.layout().dock_w;
    let mut texts = b.draw();
    texts.retain(|(text, r)| r.left() > bar && tiles.iter().any(|tile| tile.title == *text));
    texts.into_iter().map(|(text, _)| text).collect()
}

fn ring(b: &mut Bench) -> crate::ui::overlay::CallCard {
    // A new call, not the one that was answered.
    b.app.guard = crate::ui::guard::Guard::default();
    b.app.state.call.status = CallStatus::Incoming;
    b.app.state.call.name = Some("Alex Demo".into());
    b.draw();
    b.app.call_card(&b.layout()).expect("a card")
}

/// Asks about a destination, or whether the last route goes on.
fn ask(b: &mut Bench, again: bool) -> Rect {
    b.app.state.arrival = Some(crate::state::Arrival {
        destination: Destination::from_query("Camp", DestinationSource::Shortcut),
        timeout_s: 60,
        at_ms: b.app.now_ms(),
        again,
    });
    b.draw();
    b.app.arrival_card(&b.layout()).expect("a card")
}

#[test]
fn a_call_or_a_question_covers_no_half_icon_or_name() {
    let cards: [fn(&mut Bench) -> Rect; 3] =
        [|b| ring(b).rect, |b| ask(b, false), |b| ask(b, true)];
    for (w, h) in SIZES {
        for (n, card) in cards.into_iter().enumerate() {
            let what = format!("{w}x{h} {n}");
            let mut b = Bench::new(w, h);
            one_page(&mut b);
            let all = names_on_home(&mut b);
            assert_eq!(all.len(), 8);
            let g = b.layout().home();
            let places = b.draw();
            let card = card(&mut b);
            let touched = |i: &usize| {
                let name = places.iter().rfind(|(text, _)| *text == all[*i]);
                let name = name.expect("its name").1;
                card.intersects(g.icon_rect(*i)) || card.intersects(name.expand(8.0))
            };
            let (hidden, free): (Vec<usize>, Vec<usize>) = (0..8).partition(touched);
            assert!(!hidden.is_empty() && !free.is_empty(), "{what}");
            let names = names_on_home(&mut b);
            assert_eq!(names.len(), free.len(), "{what}: {names:?}");
            for i in &hidden {
                assert!(!names.contains(&all[*i]), "{what}: {names:?}");
                // What is left of its place takes no taps.
                let below = g.cells[*i].center_bottom() - vec2(0.0, 4.0);
                if !card.contains(below) {
                    b.tap(below);
                    assert_eq!(b.launches(), 0, "{what}");
                }
            }
            assert_eq!((free.last(), &*all[7]), (Some(&7), "Settings"));
            b.tap(g.icon_rect(7).center());
            let current = b.app.stack.current();
            assert_eq!(current, Screen::Settings, "{what}: the others work");
        }
    }
}

#[test]
fn the_buttons_of_a_call_are_large_apart_and_each_does_its_own() {
    for (w, h) in CAR {
        for over_map in [false, true] {
            let mut b = Bench::new(w, h);
            if over_map {
                b.waze();
            }
            let card = ring(&mut b);
            assert_eq!(card.rect.width() > 1_000.0, !over_map, "{w} {over_map}");
            take_targets();
            let words = b.draw();
            for word in ["Answer", "Decline"] {
                assert!(words.iter().any(|(text, _)| text == word), "{w} {word}");
            }
            let mut hits = take_targets();
            hits.retain(|(r, what)| card.rect.intersects(*r) && what.contains("pill"));
            assert_eq!(hits.len(), 2, "{hits:?}");
            assert!(!hits[0].0.intersects(hits[1].0), "{hits:?}");
            for (r, _) in &hits {
                assert!(r.height() >= 104.0 && card.rect.contains_rect(*r));
            }
            for (at, command) in [
                (card.answer, CallCommand::Answer),
                (card.decline, CallCommand::HangUp),
            ] {
                let before = b.app.sent.len();
                b.touch(1, TouchPhase::Start, at.center());
                b.step(1, TouchPhase::End, at.center());
                assert_eq!(b.app.sent[before..], [ShellCommand::Call(command)]);
                b.draw();
                ring(&mut b);
            }
        }
    }
}

#[test]
fn no_name_is_drawn_below_the_card_of_the_assistant() {
    for (w, h) in CAR {
        let mut b = Bench::new(w, h);
        one_page(&mut b);
        let all = names_on_home(&mut b);
        b.app.assistant_open = true;
        b.app.state.assistant.assistant_text = "Words that fill both lines. ".repeat(8);
        let texts = b.draw();
        let name = |i: usize| texts.iter().any(|(text, _)| *text == all[i]);
        // All of the second row, or none.
        let second = b.layout().sizes().home_cx.len();
        assert!((0..second).all(name), "{w}: the first row stays");
        assert!(!(second..all.len()).any(name), "{w}: {texts:?}");
        b.app.assistant_open = false;
        assert_eq!(names_on_home(&mut b), all);
    }
}

#[test]
fn an_icon_shows_even_the_shortest_tap_and_then_nothing_is_left() {
    use crate::theme::{app_colours, pressed_tile};
    let mut b = Bench::new(1334, 882);
    let app = AppId::GoogleMaps;
    let known = b.app.state.apps.iter_mut().find(|a| a.id == app);
    // It stays on the screen: only a message comes.
    known.expect("the app").available = false;
    let ids: Vec<AppId> = crate::tiles::launcher_tiles(&b.app.state.apps)
        .into_iter()
        .map(|t| t.id)
        .collect();
    let order = b.app.look().home.arrange(&ids).0;
    let cell = order.iter().position(|a| *a == app).expect("its place");
    let icon = b.layout().home().icon_rect(cell);
    // Black, which is seen on its white tile.
    let wash = pressed_tile(&app, app_colours(&app).0);
    let washed = |shapes: &[Shape]| {
        // It lies on whole pixels.
        let near = |r: Rect| r.min.distance(icon.min).max(r.max.distance(icon.max)) <= 1.0;
        let is = |s: &Shape| match s {
            Shape::Mesh(m) => m.vertices.iter().all(|v| v.color == wash) && near(m.calc_bounds()),
            _ => false,
        };
        shapes.iter().any(is)
    };
    assert!(!washed(&b.shapes()));
    let before = b.app.state.toasts.len();
    b.touch(1, TouchPhase::Start, icon.center());
    b.touch(1, TouchPhase::End, icon.center());
    assert!(washed(&b.shapes()), "in the picture that hears of it");
    b.time += 0.05;
    assert!(washed(&b.shapes()), "for 100 ms");
    assert_eq!(b.app.state.toasts.len(), before + 1, "one tap");
    b.time += 0.3;
    assert!(!washed(&b.shapes()));
    // A finger that slides off leaves it at once.
    b.touch(1, TouchPhase::Start, icon.center());
    assert!(washed(&b.shapes()));
    b.touch(1, TouchPhase::Move, icon.center() + vec2(150.0, 0.0));
    assert!(!washed(&b.shapes()));
    b.step(1, TouchPhase::End, icon.center() + vec2(150.0, 0.0));
    assert_eq!(b.app.state.toasts.len(), before + 1);
}

#[test]
fn a_still_launcher_draws_the_same_picture_again() {
    let mut b = Bench::new(1920, 882);
    b.draw();
    let before = b.shapes();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let after = b.shapes();
    assert_eq!(before.len(), after.len());
    for (a, b) in before.iter().zip(&after) {
        // The clock may turn between the two.
        let clock = matches!(a, Shape::Text(t) if t.galley.text().contains(':'));
        assert!(clock || a == b, "{a:?}\n{b:?}");
    }
}
