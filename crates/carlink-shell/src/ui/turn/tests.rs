use std::time::Duration;

use carlink_core::nav::Turn;
use carlink_core::{CallStatus, ShellCommand};
use eframe::App as _;
use egui::{Event, PointerButton, Pos2, RawInput, Shape};

use super::*;
use crate::demo;
use crate::motion::STEP;
use crate::screen::Screen;
use crate::ui::testing::{demo_sized, take_targets};

fn view(name: &str) -> TurnView {
    TurnView::new(&demo::turn(name).expect(name), true).expect(name)
}

fn far(metres: u32, imperial: bool) -> String {
    format::road_distance(metres, imperial).to_string()
}

#[test]
fn a_distance_has_the_steps_of_a_road_sign() {
    for (metres, feet, metric) in [
        (0, "Now", "Now"),
        (4, "Now", "Now"),
        (9, "50 ft", "10 m"),
        (76, "250 ft", "80 m"),
        (97, "300 ft", "100 m"),
        (152, "500 ft", "150 m"),
        (290, "950 ft", "300 m"),
        (296, "950 ft", "300 m"),
        // Counted down by the wheels, past what an app calls 0.1 mi.
        (165, "550 ft", "150 m"),
        (161, "0.1 mi", "150 m"),
        (160, "500 ft", "150 m"),
        (298, "0.2 mi", "300 m"),
        (640, "0.4 mi", "650 m"),
        (974, "0.6 mi", "950 m"),
        (980, "0.6 mi", "1.0 km"),
        (1_609, "1.0 mi", "1.6 km"),
        (15_990, "9.9 mi", "16 km"),
        (16_080, "10 mi", "16 km"),
        (19_300, "12 mi", "19 km"),
    ] {
        assert_eq!(far(metres, true), feet, "{metres} m");
        assert_eq!(far(metres, false), metric, "{metres} m");
    }
}

#[test]
fn what_the_app_says_in_round_numbers_stays_as_it_is() {
    for feet in (50..1_000).step_by(50) {
        let metres = (f64::from(feet) * 0.3048).round() as u32;
        assert_eq!(far(metres, true), format!("{feet} ft"));
    }
    for tenths in 1..100 {
        let metres = (f64::from(tenths) * 160.9344).round() as u32;
        let miles = format!("{:.1} mi", f64::from(tenths) / 10.0);
        assert_eq!(far(metres, true), miles);
    }
}

#[test]
fn a_turn_is_shown_with_what_is_known_of_it() {
    let turn = view("turn");
    assert_eq!(turn.sign, Sign::Way(TurnKind::Right));
    assert_eq!(turn.distance.unwrap().to_string(), "500 ft");
    assert_eq!(turn.word, None);
    assert_eq!(turn.then.as_deref(), Some("Sample Avenue"));
    assert_eq!(turn.rest.as_deref(), Some("18 min · 12 mi"));
    // The time of arrival takes the place of the distance that is left.
    let rest = view("maps").rest.unwrap();
    assert!(
        rest.starts_with("18 min · ") && rest.ends_with('M'),
        "{rest}"
    );

    let unknown = view("unknown");
    assert_eq!((unknown.sign, unknown.word), (Sign::None, Some("Next")));
    let far = view("no-distance");
    assert_eq!((far.distance, far.word), (None, Some("Next")));
    let rest = view("rest");
    assert_eq!(rest.sign, Sign::Icon(IconKind::Flag));
    assert_eq!(rest.distance.unwrap().to_string(), "12 mi");
    assert_eq!(rest.rest.as_deref(), Some("18 min"));
}

#[test]
fn little_or_nothing_is_no_turn() {
    let mut now = Guidance::default();
    assert_eq!(TurnView::new(&now, true), None);
    // An unknown turn that tells nothing gives way to the rest of the drive.
    now.turns = vec![Turn {
        road: Some("  ".into()),
        ..Turn::default()
    }];
    assert_eq!(TurnView::new(&now, true), None);
    now.seconds_left = Some(4_800);
    let time = TurnView::new(&now, true).unwrap().distance.unwrap();
    assert_eq!(time.to_string(), "1 h 20 min");
    let brief = |now: &Guidance| {
        let view = TurnView::new(now, true).unwrap();
        view.brief.unwrap().to_string()
    };
    assert_eq!(brief(&now), "80 min");
    now.seconds_left = Some(7_500);
    assert_eq!(brief(&now), "2:05 h");
    now.seconds_left = None;
    now.arrival = demo::turn("clock").unwrap().arrival;
    assert!(!brief(&now).ends_with('M'), "{}", brief(&now));
    let clock = TurnView::new(&now, true).unwrap();
    assert_eq!(clock.road.as_deref(), Some("arrival"));
    // While a route is looked for, its turns are not valid.
    let mut old = demo::turn("turn").unwrap();
    for state in [
        GuidanceState::Rerouting,
        GuidanceState::Loading,
        GuidanceState::Locating,
        GuidanceState::Arrived,
    ] {
        old.state = state;
        let view = TurnView::new(&old, true).unwrap();
        assert!(matches!(view.sign, Sign::Icon(_)), "{state:?}");
        assert_eq!((view.distance, view.rest), (None, None), "{state:?}");
    }
    // The largest numbers do no harm.
    let most = Guidance {
        metres_left: Some(u32::MAX),
        seconds_left: Some(u64::MAX),
        arrival: Some(u64::MAX),
        ..Guidance::default()
    };
    assert!(TurnView::new(&most, true).is_some());
}

#[test]
fn a_road_gets_shorter_words_before_an_ellipsis() {
    let to = |most: usize| move |t: &str| t.chars().count() <= most;
    let long = "North Demo Boulevard / State Highway 12";
    assert_eq!(fit_road(long, to(60)), long);
    assert_eq!(fit_road(long, to(20)), "North Demo Boulevard");
    assert_eq!(fit_road(long, to(11)), "N Demo Blvd");
    assert_eq!(fit_road(long, to(3)), "N Demo Blvd", "the rest is cut");
    for (name, short) in [
        ("toward Demo Street", "toward Demo St"),
        ("Demo Road West", "Demo Rd W"),
        ("Lane Avenue", "Lane Ave"),
        ("North Street", "North St"),
        ("Street", "Street"),
        ("", ""),
    ] {
        assert_eq!(abbreviated(name), short);
    }
    assert_eq!(first_name("I-35 N toward Demo City"), "I-35 N");
    assert_eq!(first_name("toward Demo City"), "toward Demo City");
}

/// The shell, picture by picture.
struct Reel {
    app: ShellApp,
    ctx: egui::Context,
    now: u64,
    wait: Duration,
    size: (f32, f32),
}

impl Reel {
    fn new(size: &str) -> Self {
        let (w, h) = size.split_once('x').unwrap();
        let mut reel = Self {
            app: demo_sized(size),
            ctx: egui::Context::default(),
            now: 10_000,
            wait: Duration::ZERO,
            size: (w.parse().unwrap(), h.parse().unwrap()),
        };
        reel.app.motion.set_instant(false);
        reel.draw(0, vec![]);
        reel.draw(1_000, vec![]);
        reel
    }

    fn draw(&mut self, ms: u64, events: Vec<Event>) -> Vec<Shape> {
        self.now += ms;
        self.app.set_clock(self.now);
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size.into())),
            time: Some(self.now as f64 / 1_000.0),
            events,
            ..RawInput::default()
        };
        take_targets();
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut self.app;
        let mut out = self.ctx.run_ui(input, |ui| app.ui(ui, &mut frame));
        out.textures_delta.clear();
        self.wait = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        out.shapes.into_iter().map(|s| s.shape).collect()
    }

    /// The words of a picture `ms` later.
    fn words(&mut self, ms: u64) -> Vec<String> {
        let shapes = self.draw(ms, vec![]);
        let words = shapes.iter().filter_map(|shape| match shape {
            Shape::Text(t) => Some(t.galley.text().to_owned()),
            _ => None,
        });
        words.collect()
    }

    fn say(&mut self, name: &str) {
        self.app.state.turns = demo::turn(name);
    }

    /// Which of the two places take a tap in a picture `ms` later.
    fn places(&mut self, ms: u64) -> (bool, bool) {
        self.draw(ms, vec![]);
        let all = take_targets();
        let has = |what: &str| all.iter().any(|(_, name)| name.contains(what));
        (has("dock-turn"), has("home-turn"))
    }

    fn tap(&mut self, pos: Pos2) {
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        self.draw(33, vec![Event::PointerMoved(pos)]);
        self.draw(33, vec![button(true)]);
        self.draw(33, vec![button(false), Event::PointerGone]);
        self.draw(33, vec![]);
    }
}

#[test]
fn the_turn_gives_way_to_all_that_has_its_place_already() {
    for size in ["1334x882", "1920x882"] {
        let mut r = Reel::new(size);
        assert_eq!(r.places(33), (false, false), "no route");
        r.say("turn");
        assert_eq!(r.places(33), (true, true));
        // Its own map shows it already. Beside every other app it stays.
        for (app, wanted) in [
            (AppId::Waze, false),
            (AppId::GoogleMaps, true),
            (AppId::YouTube, true),
            (spotify(), true),
        ] {
            r.app.state.foreground = Some(app);
            // What was there stays until the window of the app is.
            r.draw(33, vec![]);
            assert_eq!(r.places(1_000), (wanted, false));
        }
        // Whose it is nobody knows: it may be the one of this map.
        r.app.state.turns.as_mut().unwrap().app = None;
        r.app.turn = TurnWatch::default();
        r.app.state.foreground = Some(AppId::GoogleMaps);
        assert_eq!(r.places(33), (false, false));
        r.say("turn");
        r.app.state.foreground = None;
        assert_eq!(r.places(1_000), (true, true));
        // On the screen of the phone, and on the others above End of the call.
        r.app.state.call.status = CallStatus::Active;
        r.draw(33, vec![]);
        assert_eq!(r.places(1_000), (true, false));
        r.app.apply(UiAction::Home);
        assert_eq!(r.places(1_000), (true, true));
        // A call that rings has its card where the line is.
        r.app.state.call.status = CallStatus::Incoming;
        assert_eq!(r.places(1_000), (true, false));
        r.app.state.call.status = CallStatus::Idle;
        assert_eq!(r.places(1_000), (true, true));
        // The assistant's card is at the bottom.
        r.app.assistant_open = true;
        assert_eq!(r.places(100), (true, true));
        r.app.assistant_open = false;
        r.app.open(Screen::NowPlaying);
        assert_eq!(r.places(1_000), (true, false));
        r.app.apply(UiAction::Home);
        let layout = r.app.look().home;
        r.app.home.arranging = Some(crate::arrange::Arranging::new(layout, r.now));
        assert_eq!(r.places(100), (false, false));
    }
}

fn spotify() -> AppId {
    AppId::Android("com.spotify.music".into())
}

/// The hit areas of the bar in a picture `ms` later, from top to bottom.
fn bar_hits(r: &mut Reel, ms: u64) -> Vec<(Rect, String)> {
    r.draw(ms, vec![]);
    let mut all = take_targets();
    all.retain(|(_, name)| name.contains("dock-"));
    all.sort_by(|a, b| a.0.top().total_cmp(&b.0.top()));
    all
}

#[test]
fn beside_an_app_nothing_in_the_bar_moves_for_a_turn() {
    for size in ["1334x882", "1920x882"] {
        let mut r = Reel::new(size);
        let home = bar_hits(&mut r, 33);
        r.app.state.foreground = Some(spotify());
        r.draw(33, vec![]);
        let still = bar_hits(&mut r, 1_000);
        let names: Vec<_> = still.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(names.iter().filter(|n| n.contains("dock-app")).count(), 4);
        assert!(names.iter().any(|n| n.contains("dock-back")));
        let same = |all: &[(Rect, String)]| {
            for (rect, name) in &still {
                let now = all.iter().find(|(_, n)| n == name);
                assert_eq!(now.map(|n| n.0), Some(*rect), "{size} {name}");
            }
        };
        // Our own screens have no Back; all else is where it is beside an app.
        for (rect, name) in &home {
            assert!(still.contains(&(*rect, name.clone())), "{size} {name}");
        }
        let others = |shapes: Vec<Shape>, block: Rect| -> Vec<Rect> {
            let all = shapes.iter().map(Shape::visual_bounding_rect);
            all.filter(|r| !block.contains(r.center())).collect()
        };
        let l = r.app.layout(r.size.0 as u32, r.size.1 as u32);
        let block = l.bar_place(bar::TURN_CY, bar::TURN);
        let before = others(r.draw(33, vec![]), block);
        for (say, there) in [(Some("turn"), true), (None, true), (Some("maps"), true)] {
            match say {
                Some(name) => r.say(name),
                None => r.app.state.turns = None,
            }
            // It is there in the first picture: no fade beside an app.
            let all = bar_hits(&mut r, 33);
            assert_eq!(all.len(), still.len() + usize::from(there));
            same(&all);
            for pair in all.windows(2) {
                assert!(pair[0].0.bottom() <= pair[1].0.top() + 0.5, "{pair:?}");
            }
            for (rect, name) in &all {
                assert!(rect.height() >= sizes::MIN_TOUCH, "{name}");
            }
            assert_eq!(others(r.draw(33, vec![]), block), before);
            assert_eq!(r.app.motion.wait(), None, "one picture was enough");
        }
        r.app.state.turns = None;
        same(&bar_hits(&mut r, 33));
        let gone = bar_hits(&mut r, GAP_MS);
        assert_eq!(gone, still, "{size}: the gap is over");
        // End takes the place of Back, and the turn stays above it.
        r.say("turn");
        r.app.state.call.status = CallStatus::Active;
        let call = bar_hits(&mut r, 33);
        let place = |all: &[(Rect, String)], name: &str| {
            let found = all.iter().find(|(_, n)| n.contains(name));
            found.map(|n| n.0).expect(name)
        };
        let end = place(&call, "dock-end");
        assert_eq!(end, place(&still, "dock-back"));
        assert_eq!(call.len(), still.len() + 1, "{size}: the turn is there too");
        assert!(place(&call, "dock-turn").bottom() <= end.top());
        // A tap for Home that lands too high does not end the call.
        let clear = place(&call, "dock-home").top() - end.bottom();
        assert!(clear >= l.px(bar::SLOT_CLEAR) - 0.01, "{size}: {clear}");
        for y in [end.bottom() + 1.0, end.bottom() + clear - 1.0] {
            r.app.sent.clear();
            r.tap(pos2(end.center().x, y));
            assert!(r.app.sent.is_empty(), "{size} {y}: {:?}", r.app.sent);
        }
    }
}

#[test]
fn beside_an_app_a_tap_goes_back_or_opens_the_map() {
    let mut r = Reel::new("1334x882");
    r.say("maps");
    r.app.state.foreground = Some(spotify());
    r.draw(33, vec![]);
    r.draw(1_000, vec![]);
    r.tap(pos2(bar::CX, bar::TURN_CY));
    let app = AppId::GoogleMaps;
    assert!(r.app.sent.contains(&ShellCommand::Launch { app }));

    // Back shows the screen it was opened from, Home the home screen.
    for (cy, wanted) in [
        (bar::SLOT_CY, Screen::Settings),
        (bar::HOME_CY, Screen::Home),
    ] {
        let mut r = Reel::new("1334x882");
        r.say("maps");
        r.app.open(Screen::Settings);
        r.app.state.foreground = Some(spotify());
        r.draw(33, vec![]);
        r.draw(1_000, vec![]);
        r.app.sent.clear();
        r.tap(pos2(bar::CX, cy));
        assert!(r.app.opening.is_none());
        assert!(r.app.sent.contains(&ShellCommand::GoHome));
        assert_eq!(r.app.stack.current(), wanted);
    }
}

#[test]
fn a_tap_opens_the_map_of_the_route() {
    let (waze, maps) = (Some(NavApp::Waze), Some(NavApp::GoogleMaps));
    for (from, nav, navigating, wanted) in [
        // The turn itself says it, whatever the last route of the daemon was.
        (maps, waze, false, AppId::GoogleMaps),
        (maps, None, false, AppId::GoogleMaps),
        (waze, maps, true, AppId::Waze),
        // One that does not is of the route in use, or of the usual app.
        (None, maps, true, AppId::GoogleMaps),
        (None, maps, false, AppId::Waze),
        (None, None, false, AppId::Waze),
    ] {
        for at in [pos2(bar::CX, bar::TURN_CY), pos2(700.0, 45.0)] {
            let mut r = Reel::new("1334x882");
            (r.app.state.nav.app, r.app.state.nav.navigating) = (nav, navigating);
            r.say("turn");
            r.app.state.turns.as_mut().unwrap().app = from;
            r.draw(33, vec![]);
            r.tap(at);
            let opening = r.app.opening.as_ref().map(|o| o.app.clone());
            assert_eq!(opening, Some(wanted.clone()), "{at:?}");
        }
    }
    // It is kept in a gap, and not for the next route.
    let mut r = Reel::new("1334x882");
    r.app.state.nav.app = waze;
    r.say("maps");
    r.draw(33, vec![]);
    r.app.state.turns = None;
    assert_eq!(r.places(33), (true, true));
    assert_eq!(r.app.turn_app(), AppId::GoogleMaps);
    r.draw(GAP_MS, vec![]);
    r.say("turn");
    r.app.state.turns.as_mut().unwrap().app = None;
    r.draw(33, vec![]);
    assert_eq!(r.app.turn_app(), AppId::Waze);
}

#[test]
fn a_short_gap_keeps_the_place_but_no_old_number() {
    let mut r = Reel::new("1334x882");
    r.say("turn");
    r.draw(33, vec![]);
    let shown = |words: &[String]| words.iter().filter(|w| *w == "500").count();
    assert_eq!(shown(&r.words(1_000)), 2);
    assert!(r.wait > STEP * 2, "at rest: {:?}", r.wait);
    r.app.state.turns = None;
    assert_eq!(shown(&r.words(33)), 0, "gone in the same picture");
    assert_eq!(r.places(1_000), (true, true));
    // It asks for the picture in which it goes, and for none before.
    assert!(r.wait <= Duration::from_millis(GAP_MS), "{:?}", r.wait);
    r.say("turn");
    assert_eq!(shown(&r.words(1_900)), 2, "there again, at once");
    assert_eq!(
        r.app.motion.turn(TurnPlace::Bar, true, false),
        1.0,
        "no fade"
    );
    r.app.state.turns = None;
    assert_eq!(r.places(33), (true, true));
    assert_eq!(r.places(GAP_MS - 1), (true, true));
    assert_eq!(r.places(1), (false, false), "it fades and takes no tap");
    assert!(r.wait <= STEP);
    let still = r.draw(1_000, vec![]).len();
    assert_eq!(still, Reel::new("1334x882").draw(33, vec![]).len());
}

#[test]
fn after_the_arrival_nothing_is_waited_for() {
    let mut r = Reel::new("1334x882");
    r.say("arrived");
    assert_eq!(r.places(1_000), (true, true));
    r.app.state.turns = None;
    assert_eq!(r.places(33), (false, false));
}

#[test]
fn a_route_that_ended_behind_an_app_leaves_nothing() {
    for last in ["turn", "arrived"] {
        // The end is seen over the app, or only in the picture without it.
        for drawn in [true, false] {
            let mut r = Reel::new("1334x882");
            r.say("turn");
            assert_eq!(r.places(1_000), (true, true));
            r.app.state.foreground = Some(AppId::Waze);
            r.say(last);
            r.draw(1_000, vec![]);
            r.app.state.turns = None;
            if drawn {
                r.draw(50_000, vec![]);
            }
            r.app.state.foreground = None;
            assert_eq!(r.places(33), (false, false), "{last} {drawn}");
            assert_eq!(r.places(1_000), (false, false), "{last} {drawn}");
            // A route that goes on is there at once.
            r.say("turn");
            assert_eq!(r.places(1_000), (true, true));
        }
    }
}

#[test]
fn the_number_of_an_exit_can_be_read() {
    for size in ["1334x882", "1920x882"] {
        for exit in [0, 1, 9, 12] {
            let mut r = Reel::new(size);
            r.say("roundabout");
            r.app.state.turns.as_mut().unwrap().turns[0].kind = TurnKind::Roundabout { exit };
            r.draw(33, vec![]);
            let shapes = r.draw(1_000, vec![]);
            let words = shapes.iter().filter_map(|shape| match shape {
                Shape::Text(t) => Some((t.galley.text(), &t.galley.job.sections[0].format)),
                _ => None,
            });
            let words: Vec<_> = words.collect();
            let said = match exit {
                0 => "Roundabout".to_owned(),
                _ => format!("Exit {exit}"),
            };
            assert!(words.iter().any(|(text, _)| *text == said), "{said}");
            let l = r.app.layout(r.size.0 as u32, r.size.1 as u32);
            let number = exit.to_string();
            let inside: Vec<_> = words.iter().filter(|(t, _)| *t == number).collect();
            let wanted = if (1..=9).contains(&exit) { 2 } else { 0 };
            assert_eq!(inside.len(), wanted, "{size} {exit}");
            for (_, format) in inside {
                assert!(format.font_id.size >= l.text(sizes::MIN_TEXT));
            }
        }
    }
}

#[test]
fn a_lost_daemon_takes_the_turn_with_it() {
    use crate::state::ShellInput;
    let mut r = Reel::new("1334x882");
    r.say("turn");
    r.draw(33, vec![]);
    let lost = ShellInput::Disconnected("eof".into());
    r.app.state.apply(lost, r.now);
    r.draw(33, vec![]);
    r.app.state.apply(ShellInput::Connected, r.now);
    let hello = carlink_core::ShellEvent::Hello { version: 1 };
    r.app.state.apply(ShellInput::Event(Box::new(hello)), r.now);
    assert_eq!(r.places(33), (false, false));
}

#[test]
fn nothing_of_a_turn_leaves_its_ground() {
    let names = [
        "turn",
        "maps",
        "unknown",
        "no-distance",
        "rest",
        "long",
        "roundabout",
        "enter",
        "time",
        "clock",
        "exit",
        "arrive",
        "arrived",
        "rerouting",
    ];
    for size in ["1334x882", "1920x882", "800x480", "1280x720"] {
        for name in names {
            for metric in [false, true] {
                let mut r = Reel::new(size);
                if let Some(settings) = &mut r.app.state.settings {
                    settings.imperial_units = !metric;
                }
                r.say(name);
                if let Some(now) = r.app.state.turns.as_mut().filter(|_| name == "long") {
                    now.turns[0].road = Some("W".repeat(300));
                }
                r.draw(33, vec![]);
                let shapes = r.draw(1_000, vec![]);
                let l = r.app.layout(r.size.0 as u32, r.size.1 as u32);
                let block = l.bar_place(bar::TURN_CY, bar::TURN);
                let line = l.y(home::TURN_BOTTOM);
                let (mut in_block, mut in_line) = (0, Vec::new());
                for shape in &shapes {
                    let Shape::Text(t) = shape else { continue };
                    let r = t.visual_bounding_rect();
                    if block.contains(r.center()) {
                        in_block += 1;
                        let inside = block.shrink(l.px(3.0)).contains_rect(r);
                        assert!(inside, "{size} {name} {metric}: {r:?} in {block:?}");
                    } else if r.center().y < line && r.center().x > l.dock_w {
                        in_line.push(r);
                    }
                }
                assert!(in_block > 0 && !in_line.is_empty(), "{size} {name}");
                in_line.sort_by(|a, b| a.left().total_cmp(&b.left()));
                for pair in in_line.windows(2) {
                    assert!(pair[0].right() < pair[1].left(), "{size} {name}: {pair:?}");
                }
                let end = in_line.last().unwrap().right();
                assert!(end < r.size.0 - l.px(sizes::frame::RIGHT), "{size} {name}");
            }
        }
    }
}
