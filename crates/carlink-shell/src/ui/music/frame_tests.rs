//! Our screens as the car shows them: music, phone, places, video and the setup
//! sheet, in both sizes, by day and by night.

use carlink_core::config::ThemeMode;
use carlink_core::ipc::{CallCommand, MusicCommand, VideoCommand};
use carlink_core::{
    CallState, CallStatus, Contact, MusicKind, MusicPage, PhoneNumber, ShellCommand, ShellEvent,
    WaitingCall,
};
use eframe::App as _;
use egui::{Color32, Event, PointerButton, Pos2, RawInput, Rect, Shape, Ui, pos2, vec2};

use crate::app::{ShellApp, UiAction};
use crate::layout::Layout;
use crate::screen::grid::Pen;
use crate::screen::{PhoneTab, Screen};
use crate::sizes::{self, frame, playing};
use crate::theme::{self, Palette};
use crate::ui::testing::{demo_sized, take_targets};

const WIDTHS: [u32; 2] = [1334, 1920];
const LONG: &str = "Dr. Wilhelmina WWWWWWWWW von und zu Hohenschwangau-Neuschwanstein, the \
                    third of that name, with everything that goes with it";

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// A finger on one screen that is drawn without the rest of the shell.
#[derive(Default)]
pub(crate) struct Finger {
    ctx: egui::Context,
    time: f64,
}

impl Finger {
    /// Taps `at`. The actions are for the caller: nothing is carried out.
    pub(crate) fn tap(
        &mut self,
        l: &Layout,
        at: Pos2,
        mut draw: impl FnMut(&mut Ui, &mut Vec<UiAction>),
    ) -> Vec<UiAction> {
        let mut actions = Vec::new();
        for events in [
            vec![Event::PointerMoved(at)],
            vec![button(at, true)],
            vec![button(at, false), Event::PointerGone],
        ] {
            self.time += 0.05;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(l.width, l.height))),
                time: Some(self.time),
                events,
                ..RawInput::default()
            };
            let mut out = self.ctx.run_ui(input, |ui| draw(ui, &mut actions));
            out.textures_delta.clear();
        }
        actions
    }
}

/// The whole shell in one of the car's sizes.
struct Stage {
    app: ShellApp,
    ctx: egui::Context,
    width: u32,
    time: f64,
}

type Set = fn(&mut ShellApp);

/// A text on the screen.
struct Words {
    text: String,
    place: Rect,
    size: f32,
    colour: Color32,
    clip: Rect,
}

impl Stage {
    fn new(width: u32, set: Set) -> Self {
        Self::at(width, true, set)
    }

    /// By night, or by day from the start: later the colours would fade over.
    fn at(width: u32, night: bool, set: Set) -> Self {
        let mut stage = Self {
            app: demo_sized(&format!("{width}x882")),
            ctx: egui::Context::default(),
            width,
            time: 0.0,
        };
        stage.night(night);
        stage.draw(vec![]);
        set(&mut stage.app);
        for _ in 0..3 {
            stage.draw(vec![]);
        }
        // It has been so for a while.
        stage.app.guard = crate::ui::guard::Guard::default();
        stage
    }

    fn night(&mut self, night: bool) {
        let settings = self.app.state.settings.as_mut().expect("settings");
        let mode = if night {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        settings.look.theme = mode;
        // The settings screens ask for them again.
        let value = serde_json::to_value(mode).expect("a word");
        let key = "shell.theme".into();
        self.app.send(ShellCommand::SetSetting { key, value });
    }

    fn draw(&mut self, events: Vec<Event>) -> Vec<egui::epaint::ClippedShape> {
        self.time += 0.05;
        let size = vec2(self.width as f32, 882.0);
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(self.time),
            events,
            ..RawInput::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut self.app;
        let mut out = self.ctx.run_ui(input, |ui| app.ui(ui, &mut frame));
        out.textures_delta.clear();
        out.shapes
    }

    fn tap(&mut self, at: Pos2) {
        self.draw(vec![Event::PointerMoved(at)]);
        self.draw(vec![button(at, true)]);
        self.draw(vec![button(at, false), Event::PointerGone]);
        self.draw(vec![]);
    }

    /// The targets beside the side bar.
    fn targets(&mut self) -> Vec<(Rect, String)> {
        take_targets();
        self.draw(vec![]);
        let mut all = take_targets();
        // The setup sheet keeps the taps from the settings below it.
        if let Some(cover) = all.iter().position(|(_, w)| w.contains("setup-backdrop")) {
            all.drain(..=cover);
        }
        all.retain(|(r, _)| r.center().x > 148.0);
        all
    }

    fn target(&mut self, what: &str) -> Rect {
        let all = self.targets();
        let found = all.iter().find(|(_, name)| name.contains(what));
        found.unwrap_or_else(|| panic!("no {what} in {all:?}")).0
    }

    fn has(&mut self, what: &str) -> bool {
        self.targets().iter().any(|(_, name)| name.contains(what))
    }

    /// The texts beside the side bar.
    fn words(&mut self) -> Vec<Words> {
        let mut shapes = self.draw(vec![]);
        // What the setup sheet covers is not seen.
        let sheet = |s: &egui::epaint::ClippedShape| match &s.shape {
            Shape::Rect(r) => {
                r.rect.top() <= 0.0 && r.rect.width() > 1_000.0 && r.rect.height() > 840.0
            }
            _ => false,
        };
        if let Some(cover) = shapes.iter().rposition(sheet) {
            shapes.drain(..cover);
        }
        let words = shapes.into_iter().filter_map(|s| {
            let Shape::Text(t) = &s.shape else {
                return None;
            };
            let first = t.galley.job.sections.first()?;
            let place = t.visual_bounding_rect();
            let seen = place.center().x > 148.0 && s.clip_rect.intersects(place);
            let own = first.format.color;
            seen.then(|| Words {
                text: t.galley.text().to_owned(),
                place,
                size: first.format.font_id.size,
                colour: if own == Color32::PLACEHOLDER {
                    t.fallback_color
                } else {
                    own
                },
                clip: s.clip_rect,
            })
        });
        words.collect()
    }

    fn says(&mut self, text: &str) -> bool {
        self.words().iter().any(|w| w.text == text)
    }

    /// The colour of the ground beside the side bar.
    fn ground(&mut self) -> Color32 {
        let shapes = self.draw(vec![]);
        let mut full = shapes.iter().filter_map(|s| match &s.shape {
            Shape::Rect(r) if r.rect.left() < 200.0 && r.rect.height() == 882.0 => {
                (s.clip_rect.right() > 1_000.0).then_some(r.fill)
            }
            _ => None,
        });
        full.next_back().expect("a ground")
    }

    fn sent(&self, command: impl Fn(&ShellCommand) -> bool) -> usize {
        self.app.sent.iter().filter(|c| command(c)).count()
    }
}

fn music(app: &mut ShellApp, uri: &str) {
    app.open(Screen::NowPlaying);
    app.open_music_page(uri);
}

fn call(app: &mut ShellApp, status: CallStatus) {
    app.open(Screen::Phone);
    app.state.call.status = status;
    app.state.call.name = Some("Alex Demo".into());
    app.state.call.audio_in_car = Some(true);
    app.state.call.active_since_unix_ms = Some(crate::app::unix_ms() - 65_000);
}

fn contacts(app: &mut ShellApp) {
    app.open(Screen::Phone);
    app.stack.phone = PhoneTab::Contacts;
}

fn ring(app: &mut ShellApp, number: Option<&str>) {
    for status in [CallStatus::Incoming, CallStatus::Idle] {
        app.show_event(ShellEvent::Call(CallState {
            phone_connected: true,
            status,
            number: number.map(str::to_owned),
            ..CallState::default()
        }));
    }
}

/// Every screen of ours that is no page of the settings.
fn screens() -> Vec<(&'static str, Set)> {
    vec![
        ("player", |app| app.open(Screen::NowPlaying)),
        ("music home", |app| music(app, MusicPage::HOME)),
        ("music library", |app| music(app, MusicPage::LIBRARY)),
        ("music liked", |app| music(app, MusicPage::LIKED)),
        ("music artist", |app| music(app, "spotify:artist:demo")),
        ("music album", |app| music(app, "spotify:album:demo")),
        ("music playlist", |app| music(app, "spotify:playlist:demo")),
        ("music search", |app| {
            app.open(Screen::NowPlaying);
            app.open_music_search();
        }),
        ("music results", |app| {
            app.open(Screen::NowPlaying);
            app.open_music_search();
            app.music_query = "a".into();
            let request_id = app.request_id();
            let query = "a".into();
            app.send(ShellCommand::Music(MusicCommand::Search {
                request_id,
                query,
            }));
            app.show_music_results();
        }),
        ("contacts", contacts),
        ("favourites", |app| app.open(Screen::Phone)),
        ("recent calls", |app| {
            for number in [None, Some("5125550123"), Some("5550102030")] {
                ring(app, number);
            }
            app.open(Screen::Phone);
            app.stack.phone = PhoneTab::Recents;
        }),
        ("keypad", |app| {
            app.open(Screen::Phone);
            app.stack.phone = PhoneTab::Keypad;
            app.phone_digits = "5125550123".into();
        }),
        ("contact filter", |app| {
            app.open(Screen::Phone);
            app.contact_filter_open = true;
        }),
        ("call", |app| call(app, CallStatus::Active)),
        ("call with keys", |app| {
            call(app, CallStatus::Active);
            app.call_keypad = true;
        }),
        ("two calls", |app| {
            call(app, CallStatus::Active);
            app.state.call.held = Some(WaitingCall::default());
        }),
        ("dialing", |app| call(app, CallStatus::Dialing)),
        ("fuel", |app| app.open(Screen::Fuel)),
        ("search", |app| app.open(Screen::Search)),
        ("video", |app| {
            app.open(Screen::Video);
            app.state.video.open = true;
            app.state.video.title = Some("A video".into());
            let request_id = app.request_id();
            let query = "a".into();
            app.send(ShellCommand::Video(VideoCommand::Search {
                request_id,
                query,
            }));
        }),
        ("setup", |app| {
            app.open(Screen::Settings);
            app.apply(UiAction::PhoneSetup(true));
        }),
    ]
}

/// Names as long as they come.
fn worst(app: &mut ShellApp) {
    let state = &mut app.state;
    for contact in &mut state.contacts {
        contact.name = LONG.into();
    }
    state.contacts.extend((0..20).map(|_| Contact {
        name: LONG.into(),
        numbers: vec![PhoneNumber {
            label: "mobile".into(),
            number: "5".repeat(80),
        }],
        address: None,
    }));
    if let Some(track) = &mut state.now_playing {
        track.title = LONG.into();
        track.artist = Some(LONG.into());
        track.album = Some(LONG.into());
    }
    for item in &mut state.music_results {
        item.title = LONG.into();
        item.subtitle = Some(LONG.into());
    }
    for item in &mut state.video_results {
        item.title = LONG.into();
    }
    for recent in &mut state.recents {
        recent.label = LONG.into();
    }
    state.call.name = state.call.name.as_ref().map(|_| LONG.into());
    let place = carlink_core::Place {
        name: LONG.into(),
        address: Some(LONG.into()),
        location: carlink_core::GeoPoint { lat: 0.0, lon: 0.0 },
        distance_m: Some(1_000.0),
        detour_m: None,
        category: None,
        place_id: None,
        open_now: None,
        rating: None,
        brand: None,
    };
    if app.stack.current() == Screen::Fuel {
        app.state.places = Some(vec![place; 20]);
    }
}

/// Every screen in both sizes, with short names by night and long ones by day.
fn everywhere(mut check: impl FnMut(&str, &mut Stage)) {
    for width in WIDTHS {
        for (name, set) in screens() {
            for long in [false, true] {
                let mut stage = Stage::at(width, !long, set);
                if long {
                    worst(&mut stage.app);
                }
                stage.draw(vec![]);
                let time = if long { "day, long names" } else { "night" };
                check(&format!("{width} {name}, {time}"), &mut stage);
            }
        }
    }
}

#[test]
fn every_screen_stands_in_the_frame() {
    let mut wrong = Vec::new();
    everywhere(|what, stage| {
        let end = stage.width as f32 - frame::RIGHT;
        let all = stage.targets();
        let first = all.iter().map(|(r, _)| r.left()).fold(9e9, f32::min);
        // These have their buttons in the middle or on a sheet.
        let centred = ["call,", "calls,", "dialing", "setup"];
        let centred = centred.iter().any(|c| what.contains(c)) && !what.contains("recent");
        if first < frame::LEFT - 0.6 || (first > frame::LEFT + 0.6 && !centred) {
            wrong.push(format!("{what}: starts at {first}"));
        }
        for (r, name) in &all {
            if r.right() > end + 0.6 && !name.contains("list-") {
                wrong.push(format!("{what}: {name} ends at {}", r.right()));
            }
            let title = (r.center().y - frame::TITLE_CY).abs() < 1.0;
            let own = what.contains("setup") || what.contains("video");
            if !title && !own && r.top() < frame::TOP - 0.6 && !name.contains("heading") {
                wrong.push(format!("{what}: {name} is above the content: {r:?}"));
            }
        }
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn targets_are_large_and_apart() {
    let mut wrong = Vec::new();
    everywhere(|what, stage| {
        let all = stage.targets();
        for (i, (r, name)) in all.iter().enumerate() {
            let key = name.contains("(\"key\"");
            let least = if key {
                sizes::MIN_KEY
            } else {
                sizes::MIN_TOUCH
            };
            if r.height() < least - 0.1 || (r.width() < least - 0.1 && !key) {
                wrong.push(format!("{what}: {name} is {:?}", r.size()));
            }
            for (other, by) in &all[..i] {
                let shared = r.intersect(*other);
                if shared.width() > 0.6 && shared.height() > 0.6 {
                    wrong.push(format!("{what}: {name} lies on {by}"));
                }
            }
        }
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_screen_has_three_sizes_of_text_none_small_and_none_cut() {
    let mut wrong = Vec::new();
    everywhere(|what, stage| {
        let window = Rect::from_min_size(Pos2::ZERO, vec2(stage.width as f32, 882.0));
        let words = stage.words();
        let mut seen: Vec<u32> = words.iter().map(|w| w.size as u32).collect();
        seen.sort_unstable();
        seen.dedup();
        if seen.len() > 3 || seen[0] < sizes::MIN_TEXT as u32 {
            wrong.push(format!("{what}: sizes {seen:?}"));
        }
        for w in &words {
            // Lists run out below the screen, and shelves to the right.
            let list = w.clip.width() < stage.width as f32 - 149.0;
            let bound = window.intersect(w.clip).expand(1.0);
            if !list && !bound.contains_rect(w.place) {
                wrong.push(format!("{what}: {:?} at {:?}", w.text, w.place));
            }
            // The first line of a name on two lines goes on below.
            let line = w.size == sizes::HERO_TWO_LINES;
            let cut = LONG.starts_with(w.text.as_str()) && w.text.len() < LONG.len();
            if cut && w.text.len() > 4 && !line {
                wrong.push(format!("{what}: {:?} has no ellipsis", w.text));
            }
        }
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn text_stands_out_by_day_and_by_night() {
    let mut wrong = Vec::new();
    everywhere(|what, stage| {
        // The ground of the player has a test with its covers.
        if what.contains("player") {
            return;
        }
        let night = what.contains("night");
        let p = if night { Palette::DARK } else { Palette::LIGHT };
        for w in stage.words() {
            let on_button = w.colour == p.on_accent || w.colour == Color32::WHITE;
            if !on_button && theme::contrast(w.colour, p.background) < 4.5 {
                wrong.push(format!("{what}: {:?} in {:?}", w.text, w.colour));
            }
        }
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn music_lists_follow_the_day_and_the_player_stays_dark() {
    for width in WIDTHS {
        for (name, set) in screens() {
            if !name.starts_with("music") {
                continue;
            }
            for (night, p) in [(true, Palette::DARK), (false, Palette::LIGHT)] {
                let mut stage = Stage::at(width, night, set);
                assert_eq!(stage.ground(), p.background, "{name}");
            }
        }
        let mut stage = Stage::at(width, false, |app| app.open(Screen::NowPlaying));
        assert!(theme::luminance(stage.ground()) <= 0.08);
    }
}

#[test]
fn the_player_has_its_words_and_buttons_in_their_places() {
    for (width, s) in [(1334, sizes::SMALL), (1920, sizes::WIDE)] {
        let mut stage = Stage::new(width, |app| app.open(Screen::NowPlaying));
        let queue = stage.target("queue-page");
        let side = playing::QUEUE_ROUND;
        assert!((queue.size() - vec2(side, side)).length() < 0.1);
        let middle = pos2(width as f32 - 84.0, 64.0);
        assert!(queue.center().distance(middle) < 0.1);
        let mut lower = stage.targets();
        lower.retain(|(_, name)| name.contains("lower"));
        assert_eq!(lower.len(), 3, "{lower:?}");
        for (i, icon) in ["Heart", "Shuffle", "Repeat"].into_iter().enumerate() {
            assert!(lower[i].1.contains(icon), "{lower:?}");
        }
        let track = stage.app.song().cloned().expect("a song");
        let near = |a: f32, b: f32| (a - b).abs() < 8.0;
        for (text, size, cy) in [
            (Some(track.title), sizes::HERO, s.text_cy[0]),
            (track.artist, playing::ARTIST, s.text_cy[1]),
            (track.album, playing::ALBUM, s.text_cy[2]),
        ] {
            let text = text.expect("a name");
            let words = stage.words();
            let found = words.iter().find(|w| w.text == text).expect("the line");
            assert_eq!(found.size, size, "{text}");
            assert!(near(found.place.center().y, cy), "{text} {:?}", found.place);
        }
        // A name that is too long takes two lines, and moves what is below.
        worst(&mut stage.app);
        let words = stage.words();
        let name = |w: &&Words| w.size == sizes::HERO_TWO_LINES;
        let lines: Vec<&Words> = words.iter().filter(name).collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].text.ends_with('…'), "{:?}", lines[1].text);
        for (line, cy) in lines.iter().zip(s.long_text_cy) {
            assert!(near(line.place.center().y, cy), "{:?} {cy}", line.place);
            assert!(line.place.width() <= s.text_width + 1.0);
        }
    }
}

#[test]
fn long_times_stay_beside_the_bar() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| app.open(Screen::NowPlaying));
        let track = stage.app.state.now_playing.as_mut().expect("a song");
        (track.duration_ms, track.playing) = (Some(36_000_000), false);
        let bar = stage.target("seek-bar");
        let words = stage.words();
        let time = |start: bool| {
            let found = words.iter().find(|w| {
                let digits = w.text.contains(':') && w.text.trim_start_matches('-').len() >= 4;
                digits && w.text.starts_with('-') != start
            });
            found.expect("a time").place
        };
        let (left, right) = (time(true), time(false));
        assert!(left.left() >= frame::LEFT - 1.0 && left.right() < bar.left());
        assert!(right.left() > bar.right(), "{right:?} {bar:?}");
        assert!(right.right() <= width as f32 - frame::RIGHT + 1.0);
    }
}

#[test]
fn the_icon_opens_spotify_also_while_the_phone_plays() {
    let icon = || UiAction::OpenApp(carlink_core::AppId::Spotify);
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| {
            let now = app.state.now_playing.as_mut().expect("a song");
            (now.source, now.playing) = (carlink_core::MediaSource::Phone, true);
        });
        stage.app.apply(icon());
        assert!(!stage.app.player_shown(), "not in the first picture either");
        stage.draw(vec![]);
        assert!(!stage.app.player_shown());
        assert!(stage.has("\"tile\""));

        // What plays on the phone is one tap away, and the icon leads back.
        let mini = stage.target("mini-player").center();
        stage.tap(mini);
        assert!(stage.app.player_shown() && stage.app.phone_plays());
        stage.app.apply(icon());
        stage.draw(vec![]);
        assert!(!stage.app.player_shown());

        // A song of Spotify has its player at once.
        let now = stage.app.state.now_playing.as_mut().expect("a song");
        now.source = carlink_core::MediaSource::Spotify;
        stage.app.apply(UiAction::Home);
        stage.app.apply(icon());
        stage.draw(vec![]);
        assert!(stage.app.player_shown());
    }
}

#[test]
fn the_player_without_music_offers_some_and_nothing_else() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| app.open(Screen::NowPlaying));
        stage.app.state.now_playing = None;
        assert!(stage.says("Nothing is playing"));
        let all = stage.targets();
        assert_eq!(all.len(), 2, "Back and one button: {all:?}");
        let at = stage.target("Choose music").center();
        stage.tap(at);
        assert!(!stage.app.player_shown());
        assert!(stage.has("\"tile\""));
    }
}

#[test]
fn a_song_that_starts_shows_its_name_at_once_and_a_way_back_later() {
    let mut stage = Stage::new(1334, |app| music(app, MusicPage::LIKED));
    let at = stage.target("(\"song\", (0, 1))").center();
    stage.tap(at);
    assert!(stage.app.player_shown());

    let l = stage.app.layout(1334, 882);
    let since = 1_000;
    let mut said = |after: u64| {
        let app = &mut stage.app;
        app.state.toasts.clear();
        app.music.starting = Some(super::Starting {
            title: "Porch Light".into(),
            since_ms: since,
            since_unix_ms: u64::MAX,
            before: super::song_of(app),
            played: false,
        });
        take_targets();
        let mut out = egui::Context::default().run_ui(RawInput::default(), |ui| {
            app.draw_music(ui, &l, &Palette::DARK, &mut Vec::new(), since + after);
        });
        out.textures_delta.clear();
        let says = |words: &str| {
            let mut shapes = out.shapes.iter();
            shapes.any(|s| matches!(&s.shape, Shape::Text(t) if t.galley.text() == words))
        };
        assert!(says("Porch Light"), "its name is there at once");
        let all = take_targets();
        let has = |what: &str| all.iter().any(|(_, name)| name.contains(what));
        assert!(
            !has("lower") && !has("seek-bar"),
            "they belong to the last song"
        );
        (says("Starting…"), has("Back to"))
    };
    assert_eq!(said(200), (false, false));
    assert_eq!(said(1_000), (false, false));
    assert_eq!(said(4_000), (true, false));
    assert_eq!(said(9_000), (true, true));
}

#[test]
fn the_player_waits_no_longer_than_the_song_needs() {
    // The song that plays already.
    let mut stage = Stage::new(1334, |app| music(app, MusicPage::LIKED));
    let page = stage.app.state.music_page(MusicPage::LIKED).cloned();
    let first = page.expect("a page").expect("songs").sections[0].items[0].clone();
    let now = stage.app.state.now_playing.as_mut().expect("a song");
    now.uri = Some(first.uri.clone());
    let at = stage.target("(\"song\", (0, 0))").center();
    stage.tap(at);
    let played = |c: &ShellCommand| matches!(c, ShellCommand::Music(MusicCommand::Play { .. }));
    assert_eq!(stage.sent(played), 1, "it starts again");
    assert!(stage.app.player_shown() && stage.app.music.starting.is_none());

    // Another one, until it plays, or a message says why it does not.
    let start = |app: &mut ShellApp| {
        let now = app.now_ms();
        app.show_starting("Porch Light", now);
    };
    start(&mut stage.app);
    stage.draw(vec![]);
    assert!(stage.app.music.starting.is_some());
    let failed = ShellEvent::CommandFailed {
        command: "music.play".into(),
        error: carlink_core::ServiceError::denied("no premium account"),
    };
    stage.app.show_event(failed);
    stage.draw(vec![]);
    assert!(stage.app.music.starting.is_none());

    // A list that begins with the song that plays: it plays from its beginning.
    stage.app.state.toasts.clear();
    start(&mut stage.app);
    let since = stage.app.music.starting.as_ref().map(|s| s.since_unix_ms);
    for (after, position, waits) in [(400, 90_000, true), (900, 300, false)] {
        let now = stage.app.state.now_playing.as_mut().expect("a song");
        now.playing = true;
        now.updated_unix_ms = since.expect("a start") + after;
        now.position_ms = Some(position);
        stage.app.music.starting.as_mut().expect("a start").played = true;
        stage.draw(vec![]);
        assert_eq!(stage.app.music.starting.is_some(), waits, "{position}");
    }
}

#[test]
fn the_small_player_always_has_the_title() {
    for width in WIDTHS {
        for uri in [MusicPage::HOME, "spotify:album:demo"] {
            let mut stage = Stage::new(width, |app| app.open(Screen::NowPlaying));
            stage.app.open_music_page(uri);
            stage.draw(vec![]);
            let mini = stage.target("mini-player");
            let words = stage.words();
            let now = stage.app.state.now_playing.as_ref().expect("a song");
            let there = |w: &&Words| w.text == now.title && mini.contains_rect(w.place);
            let title = words.iter().find(there).expect("the title");
            assert!(title.size >= sizes::BODY);
            assert!(mini.right() <= stage.target("\"mini-play\"").left() + 0.5);
        }
    }
}

#[test]
fn the_tabs_stay_where_they_are_without_anything_recent() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| music(app, MusicPage::HOME));
        let place = stage.target("(\"tab\", \"Library\")");
        // The page is not there, or knows nothing recent.
        stage.app.state.forget_music_page(MusicPage::HOME);
        assert_eq!(stage.target("(\"tab\", \"Library\")"), place);
        let page = MusicPage {
            uri: MusicPage::HOME.into(),
            ..MusicPage::default()
        };
        let now = stage.app.now_ms();
        stage
            .app
            .state
            .expect_music_page(9_999, MusicPage::HOME, now);
        stage.app.show_event(ShellEvent::MusicPage {
            request_id: 9_999,
            result: Ok(Box::new(page)),
        });
        let at = stage.target("(\"tab\", \"Recents\")").center();
        stage.tap(at);
        assert!(stage.says("Nothing played yet."));

        let mut stage = Stage::new(width, contacts);
        stage.app.state.recent_calls.clear();
        stage.app.state.phone_lists.calls.clear();
        let place = stage.target("(\"tab\", \"Keypad\")");
        let at = stage.target("(\"tab\", \"Recents\")").center();
        stage.tap(at);
        assert!(stage.says("No recent calls"));
        assert_eq!(stage.target("(\"tab\", \"Keypad\")"), place);
    }
}

#[test]
fn a_shelf_repeats_nothing_and_cuts_no_name() {
    let item = |title: &str, subtitle: Option<&str>, kind| carlink_core::MusicItem {
        title: title.into(),
        subtitle: subtitle.map(str::to_owned),
        kind,
        uri: "x".into(),
        image_url: None,
        duration_ms: None,
        artist_uri: None,
        album_uri: None,
    };
    let playlist = MusicKind::Playlist;
    for (below, shelf, kind, shown) in [
        (None, "Playlists", playlist, None),
        (Some("Playlist"), "Jump back in", playlist, None),
        (Some("Made for you"), "Made for you", playlist, None),
        (
            Some("Demo Artist"),
            "Albums",
            MusicKind::Album,
            Some("Demo Artist"),
        ),
    ] {
        let item = item("T", below, kind);
        assert_eq!(super::below_name(&item, shelf), shown);
    }
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| music(app, MusicPage::LIBRARY));
        let page = MusicPage {
            uri: MusicPage::LIBRARY.into(),
            sections: vec![carlink_core::MusicSection {
                title: "Playlists".into(),
                items: vec![item("Copper Sky Evenings", Some("Playlist"), playlist); 12],
            }],
            ..MusicPage::default()
        };
        let now = stage.app.now_ms();
        let state = &mut stage.app.state;
        state.expect_music_page(9_999, MusicPage::LIBRARY, now);
        stage.app.show_event(ShellEvent::MusicPage {
            request_id: 9_999,
            result: Ok(Box::new(page)),
        });
        let words = stage.words();
        let named = words.iter().filter(|w| w.text == "Copper Sky").count();
        let second = words.iter().filter(|w| w.text == "Evenings").count();
        assert_eq!((named, second), if width == 1334 { (4, 4) } else { (7, 7) });
        for w in &words {
            assert!(w.clip.contains_rect(w.place), "{} is cut", w.text);
        }
    }
}

#[test]
fn a_missing_cover_is_seen_on_a_row_by_day_and_by_night() {
    for night in [false, true] {
        let p = if night { Palette::DARK } else { Palette::LIGHT };
        let l = Layout::new(1334, 882, 0, 12.0, None);
        let mut out = egui::Context::default().run_ui(RawInput::default(), |ui| {
            let pen = Pen::new(ui, &l, &p);
            let r = super::area(200.0, 200.0, 88.0, 88.0);
            super::paint_mark(&pen, r, super::IconKind::Music, 10.0);
        });
        out.textures_delta.clear();
        let mut fills = out.shapes.iter().filter_map(|s| match &s.shape {
            Shape::Rect(r) if r.rect.width() > 80.0 => Some(r.fill),
            _ => None,
        });
        let tile = fills.next_back().expect("a tile");
        let row = p.background.blend(p.raised);
        let ratio = theme::contrast(tile, row);
        assert!(ratio >= 1.35, "{night}: {ratio}");
    }
}

#[test]
fn every_album_and_artist_page_has_a_radio_and_the_player_has_none() {
    let seed = "spotify:artist:demo";
    for uri in ["spotify:album:demo", seed] {
        let mut stage = Stage::new(1334, |app| app.open(Screen::NowPlaying));
        assert!(!stage.has("Radio"));
        stage.app.open_music_page(uri);
        stage.draw(vec![]);
        let at = stage.target("Radio").center();
        stage.tap(at);
        let radio = ShellCommand::Music(MusicCommand::Radio { uri: seed.into() });
        assert!(stage.app.sent.contains(&radio), "{uri}");
        assert!(stage.app.player_shown());
    }
}

#[test]
fn lists_have_two_columns_and_songs_only_where_their_names_fit() {
    for (width, s) in [(1334, sizes::SMALL), (1920, sizes::WIDE)] {
        for (name, set) in screens() {
            let what = match name {
                "music home" | "music library" => "\"tile\"",
                "fuel" => "(\"row\"",
                "music results" => "\"song\"",
                _ => continue,
            };
            let mut stage = Stage::new(width, set);
            if name == "music library" {
                stage.app.open_music_part(MusicPage::LIBRARY, "Albums");
            }
            let all = stage.targets();
            let rows: Vec<Rect> = all
                .iter()
                .filter(|(_, w)| w.contains(what))
                .map(|(r, _)| *r)
                .collect();
            if name == "music results" && width == 1334 {
                assert!(rows.iter().all(|r| r.left() == s.tile_x[0]));
                assert!(rows.iter().all(|r| r.width() > 900.0), "{rows:?}");
                continue;
            }
            for x in [s.tile_x[0], rows[1].left()] {
                let found = rows.iter().any(|r| (r.left() - x).abs() < 0.6);
                assert!(found, "{width} {name} at {x}: {all:?}");
            }
            assert!(rows[1].left() > rows[0].right());
            // Without arrows rows run to the margin of every screen.
            let last = rows.iter().map(|r| r.right()).fold(0.0, f32::max);
            let tiles = what.contains("tile");
            let end = if tiles || all.iter().any(|(_, w)| w.contains("list-")) {
                s.tile_x[1] + s.tile_width
            } else {
                width as f32 - frame::RIGHT
            };
            // The button that queues a song has the end of its row.
            let songs = what.contains("song");
            assert!(
                songs || (last - end).abs() < 0.6,
                "{width} {name}: {last} {end}"
            );
        }
        let mut stage = Stage::new(width, |app| music(app, "spotify:album:demo"));
        let mut all = stage.targets();
        all.retain(|(_, w)| w.contains("\"song\""));
        assert!(all.len() > 3);
        assert!(all.windows(2).all(|w| w[0].0.left() == w[1].0.left()));
    }
}

#[test]
fn a_heading_opens_its_section() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| music(app, MusicPage::HOME));
        let at = stage.target("\"heading\"").center();
        stage.tap(at);
        assert!(stage.says("Made for you") && !stage.has("\"heading\""));
        assert!(stage.has("back-circle"));
    }
}

#[test]
fn a_page_that_is_empty_or_failed_has_one_sentence_and_one_button() {
    let gone = "spotify:album:gone";
    let put = |app: &mut ShellApp, result| {
        app.state.expect_music_page(9_999, gone, app.now_ms());
        app.show_event(ShellEvent::MusicPage {
            request_id: 9_999,
            result,
        });
    };
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| music(app, "spotify:album:gone"));
        stage.app.state.forget_music_page(gone);
        let failed = carlink_core::ServiceError::unavailable("no internet");
        put(&mut stage.app, Err(failed));
        assert!(stage.says("No internet."));
        let asked = |c: &ShellCommand| matches!(c, ShellCommand::Music(MusicCommand::Browse { uri, .. }) if uri == gone);
        let before = stage.sent(asked);
        let at = stage.target("Try again").center();
        stage.tap(at);
        assert_eq!(stage.sent(asked), before + 1);

        let empty = MusicPage {
            uri: gone.into(),
            ..MusicPage::default()
        };
        put(&mut stage.app, Ok(Box::new(empty)));
        assert!(stage.says("There is nothing here yet."));
        let at = stage.target("Search for music").center();
        stage.tap(at);
        assert!(stage.app.music.typing());
    }
}

#[test]
fn a_search_without_a_result_leads_back_to_the_keyboard() {
    let mut stage = Stage::new(1334, |app| {
        app.open(Screen::NowPlaying);
        app.open_music_search();
        app.music_query = "zzz".into();
        app.show_music_results();
    });
    assert!(stage.says("Nothing found. Try other words."));
    let at = stage.target("Search again").center();
    stage.tap(at);
    assert!(stage.app.music.typing());
    assert_eq!(stage.app.music_query, "zzz");
    // While the answer is on its way nothing is said yet.
    stage.app.show_music_results();
    stage.app.state.expected.music = Some(77);
    assert!(!stage.says("Nothing found. Try other words."));
}

#[test]
fn recent_calls_tell_who_and_when_and_missed_ones_are_red() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| {
            for number in [None, Some("5125550123"), Some("5125550199")] {
                ring(app, number);
            }
            app.open(Screen::Phone);
            app.stack.phone = PhoneTab::Recents;
            app.state.phone_lists = carlink_core::PhoneLists::default();
        });
        let contact = &mut stage.app.state.contacts[0];
        contact.name = "Alex Demo".into();
        contact.numbers[0].number = "+1 512 555 0199".into();
        let words = stage.words();
        for who in ["Alex Demo", "(512) 555-0123", "Unknown caller"] {
            let found = words.iter().find(|w| w.text == who);
            let found = found.unwrap_or_else(|| panic!("no {who}"));
            assert_eq!(found.colour, Palette::DARK.danger, "{who}");
        }
        // Which phone it was, when that is known, else a word for the call.
        let count = |text: &str| words.iter().filter(|w| w.text == text).count();
        assert_eq!((count("Missed, Mobile"), count("Missed")), (1, 2));
        // A tap calls back, and a call without a number is no button.
        let all = stage.targets();
        let rows = all.iter().filter(|(_, w)| w.contains("(\"call\""));
        assert_eq!(rows.count(), 2);
        // The page has been there for a while.
        stage.app.guard = crate::ui::guard::Guard::default();
        let at = stage.target("(\"call\", 0,").center();
        stage.tap(at);
        let dial = ShellCommand::Call(CallCommand::Dial {
            number: "5125550199".into(),
        });
        assert!(stage.app.sent.contains(&dial));
    }
}

#[test]
fn the_phone_book_shows_names_and_no_button_to_refresh() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, contacts);
        let contact = stage.app.state.contacts[0].clone();
        let words = stage.words();
        let has = |text: &str| words.iter().any(|w| w.text == text);
        assert!(has("Alex Demo") && has("A") && !has("Mobile"));
        assert!(!has(&contact.numbers[0].number) && !has("Refresh"));

        // Nothing there, and no phone: the way to one.
        stage.app.state.contacts.clear();
        stage.app.state.call.phone_connected = false;
        assert!(stage.says("Connect it to see your contacts."));
        let at = stage.target("Connect a phone").center();
        stage.tap(at);
        assert_eq!(stage.app.stack.current(), Screen::Bluetooth);
    }
}

#[test]
fn a_filter_without_a_match_can_be_dropped() {
    let mut app = demo_sized("1334x882");
    contacts(&mut app);
    app.pump(0);
    app.contact_filter = "zzz".into();
    app.state.contacts.clear();
    app.state.no_contacts = true;
    app.state.call.phone_connected = true;
    let l = app.layout(1334, 882);
    let mut finger = Finger::default();
    let mut tap = |app: &mut ShellApp, at: Pos2, now: u64| {
        take_targets();
        finger.tap(&l, at, |ui, a| {
            app.draw_phone(ui, &l, &Palette::DARK, a, now);
        })
    };
    for now in [1_000, 3_000, 5_000] {
        tap(&mut app, pos2(5.0, 5.0), now);
    }
    let all = take_targets();
    let show = all.iter().find(|(_, w)| w.contains("Show all"));
    let actions = tap(&mut app, show.expect("a button").0.center(), 5_000);
    assert!(app.contact_filter.is_empty());
    let asked = actions.iter().any(|action| {
        matches!(
            action,
            UiAction::Send(ShellCommand::Call(CallCommand::FindContacts { query, .. }))
                if query.is_empty()
        )
    });
    assert!(asked, "{actions:?}");
}

#[test]
fn the_contacts_page_says_why_there_are_none_and_leads_to_the_iphone() {
    let mut stage = Stage::new(1334, contacts);
    stage.app.state.contacts.clear();
    stage.app.state.no_contacts = true;
    let empty = "Your iPhone sent no contacts.";
    assert!(!stage.says(empty), "the last read brought some");
    stage.app.state.call.contacts = carlink_core::ContactsRead::Empty;
    assert!(stage.says(empty));
    let at = stage.target("Show the iPhone").center();
    stage.tap(at);
    assert_eq!(stage.app.stack.current(), Screen::Bluetooth);
}

#[test]
fn an_empty_answer_about_fuel_or_videos_is_said_at_once() {
    let mut stage = Stage::new(1334, |app| app.open(Screen::Fuel));
    let none = "No fuel stops found near you.";
    assert!(!stage.says(none));
    stage.app.state.places = Some(vec![]);
    assert!(stage.says(none));
    let mut stage = Stage::new(1334, |app| app.open(Screen::Video));
    stage.app.state.video_results.clear();
    let none = "No videos found. Try other words.";
    assert!(!stage.says(none), "nobody asked");
    stage.app.state.no_videos = true;
    assert!(stage.says(none));
}

#[test]
fn a_call_is_ended_with_end_and_its_time_is_white() {
    for (name, set) in screens() {
        if !["call", "call with keys", "two calls"].contains(&name) {
            continue;
        }
        let mut stage = Stage::new(1334, set);
        let words = stage.words();
        assert!(words.iter().any(|w| w.text == "End"), "{name}");
        assert!(!words.iter().any(|w| w.text == "Hang up"), "{name}");
        let time = words.iter().find(|w| w.text.starts_with("01:0"));
        assert_eq!(time.expect("the time").colour, Color32::WHITE, "{name}");
        let at = stage.target("\"End\"").center();
        stage.tap(at);
        let end = ShellCommand::Call(CallCommand::HangUp);
        assert!(stage.app.sent.contains(&end), "{name}");
    }
    let mut stage = Stage::new(1334, |app| {
        call(app, CallStatus::Active);
        app.contact_filter_open = true;
    });
    assert!(stage.has("End call"));
}

#[test]
fn the_names_of_the_buttons_are_whole_with_three_calls() {
    for width in WIDTHS {
        for in_car in [true, false] {
            let mut stage = Stage::new(width, |app| {
                call(app, CallStatus::Active);
                app.state.call.held = Some(Default::default());
                app.state.call.waiting = Some(Default::default());
            });
            stage.app.state.call.audio_in_car = Some(in_car);
            let words: Vec<String> = stage.words().into_iter().map(|w| w.text).collect();
            let sound = if in_car { "To phone" } else { "To car" };
            for name in ["End", "Mute", "End all", sound] {
                assert!(words.iter().any(|w| w == name), "{width} {name}: {words:?}");
            }
        }
    }
}

#[test]
fn fuel_stops_show_the_distance_and_when_they_came() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| app.open(Screen::Fuel));
        assert!(stage.says("Updated just now"));
        let words = stage.words();
        let far = |w: &&Words| w.text.ends_with(" mi") || w.text.ends_with(" ft");
        assert!(words.iter().filter(far).count() >= 1);
        // The list stays without internet, and says so.
        let rows = stage.targets().len();
        assert!(rows > 1 && !stage.has("Refresh"));
        stage.app.state.settings.as_mut().expect("settings").online = Some(false);
        assert!(stage.says("No internet · Updated just now"));
        assert_eq!(stage.targets().len(), rows);
    }
}

#[test]
fn the_time_bar_follows_the_finger_and_goes_there_once() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| app.open(Screen::NowPlaying));
        let end = stage.app.state.now_playing.as_ref().expect("a song");
        let end = end.duration_ms.expect("a length") as f32;
        let bar = stage.target("seek-bar");
        let seek = |c: &ShellCommand| matches!(c, ShellCommand::Music(MusicCommand::Seek { .. }));
        let at = |share: f32| pos2(bar.left() + bar.width() * share, bar.center().y);
        let drag = |stage: &mut Stage, last: Pos2| {
            stage.draw(vec![Event::PointerMoved(at(0.2)), button(at(0.2), true)]);
            for share in [0.3, 0.5, 0.6] {
                stage.draw(vec![Event::PointerMoved(at(share))]);
            }
            stage.draw(vec![Event::PointerMoved(last)]);
            assert_eq!(stage.sent(seek), 0);
        };
        // Pulled away from the bar: nothing.
        let away = at(0.7) - vec2(0.0, 400.0);
        drag(&mut stage, away);
        stage.draw(vec![button(away, false), Event::PointerGone]);
        assert_eq!(stage.sent(seek), 0);

        drag(&mut stage, at(0.75));
        let shown = crate::format::duration_ms((end * 0.75) as u64);
        assert!(stage.says(&shown), "{shown}");
        stage.draw(vec![button(at(0.75), false), Event::PointerGone]);
        stage.draw(vec![]);
        assert_eq!(stage.sent(seek), 1);
    }
}

#[test]
fn a_second_tap_on_the_heart_takes_the_first_back() {
    let mut stage = Stage::new(1334, |app| app.open(Screen::NowPlaying));
    let liked = |stage: &Stage| {
        let track = stage.app.state.now_playing.as_ref().expect("a song");
        track.liked == Some(true)
    };
    let first = liked(&stage);
    let at = stage.target("Heart").center();
    stage.tap(at);
    assert_eq!(liked(&stage), !first);
    stage.tap(at);
    assert_eq!(liked(&stage), first);
    for liked in [!first, first] {
        let like = ShellCommand::Music(MusicCommand::SetLiked { liked });
        assert_eq!(stage.sent(|c| *c == like), 1);
    }
}

#[test]
fn the_player_tells_where_the_sound_comes_from() {
    for width in WIDTHS {
        let mut stage = Stage::new(width, |app| app.open(Screen::NowPlaying));
        assert!(stage.says("Spotify in the car"));
        let settings = stage.app.state.settings.as_mut().expect("the settings");
        settings.online = Some(false);
        stage.draw(vec![]);
        assert!(stage.says("Spotify in the car, from the loaded songs"));
        let now = stage.app.state.now_playing.as_mut().expect("a song");
        now.device = Some("Kitchen".into());
        stage.draw(vec![]);
        assert!(stage.says("Spotify on Kitchen"));
        let now = stage.app.state.now_playing.as_mut().expect("a song");
        now.source = carlink_core::MediaSource::Phone;
        stage.draw(vec![]);
        assert!(stage.says("From your phone"));
    }
}
