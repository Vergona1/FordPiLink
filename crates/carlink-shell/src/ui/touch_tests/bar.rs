//! Dragging apps to, in and off the side bar, on the whole shell.

use AppId::{Assistant, GoogleMaps, Phone, Spotify, Waze, YouTube};
use carlink_core::HomeLayout;

use super::*;
use crate::arrange::{Arranging, HOLD_MS};
use crate::sizes::bar;

impl Bench {
    /// The middle of a place in the bar.
    fn place(&self, slot: usize) -> Pos2 {
        let l = self.layout();
        l.bar_hit(bar::APP_CY[slot], bar::APP_HIT_HEIGHT).center()
    }

    /// Arranging, without waiting for the hold.
    fn arranging(w: u32, h: u32) -> Self {
        let mut b = Self::new(w, h);
        b.arrange();
        b
    }

    fn arrange(&mut self) {
        let now = self.app.now_ms();
        let home = self.app.look().home;
        self.app.home.arranging = Some(Arranging::new(home, now));
        self.draw();
        self.draw();
    }

    /// Where the icon of `app` is on the home screen.
    fn on_home(&self, app: &AppId) -> Pos2 {
        let ids: Vec<AppId> = crate::tiles::launcher_tiles(&self.app.state.apps)
            .into_iter()
            .map(|t| t.id)
            .collect();
        let order = self.app.look().home.arrange(&ids).0;
        self.icon(order.iter().position(|a| a == app).expect("on home"))
    }

    /// Carries what is at `from` to `to` and keeps it there.
    fn carry(&mut self, from: Pos2, to: Pos2) {
        self.step(1, TouchPhase::Start, from);
        for part in [0.3, 0.7, 1.0] {
            self.step(1, TouchPhase::Move, from + (to - from) * part);
        }
        self.draw();
    }

    fn drag(&mut self, from: Pos2, to: Pos2) {
        self.carry(from, to);
        self.step(1, TouchPhase::End, to);
        self.draw();
    }

    /// The bar as it is arranged now.
    fn bar(&self) -> Vec<AppId> {
        let arranging = self.app.home.arranging.as_ref();
        let layout = arranging.map(|a| a.layout.clone());
        layout.unwrap_or_else(|| self.app.look().home).pins
    }

    fn saved(&self) -> Option<HomeLayout> {
        self.app.sent.iter().rev().find_map(|c| match c {
            ShellCommand::SetSetting { key, value } if key == "shell.home" => {
                serde_json::from_value(value.clone()).ok()
            }
            _ => None,
        })
    }

    fn install(&mut self, package: &str) -> AppId {
        let id = AppId::Android(package.into());
        self.app.state.apps.push(AppInfo {
            id: id.clone(),
            title: "Another".into(),
            available: true,
            running: false,
        });
        id
    }

    /// One frame, and when the window wants the next one.
    fn next_picture(&mut self) -> std::time::Duration {
        self.time += 0.02;
        let input = RawInput {
            screen_rect: Some(self.layout().screen()),
            time: Some(self.time),
            ..RawInput::default()
        };
        let (app, frame) = (&mut self.app, &mut self.frame);
        let mut out = self.ctx.run_ui(input, |ui| app.ui(ui, frame));
        out.textures_delta.clear();
        out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    }

    /// The middles of the icons and free places drawn in the bar, from top to bottom.
    fn drawn(&mut self) -> Vec<f32> {
        let l = self.layout();
        let (side, x) = (l.px(bar::APP_ICON), self.place(0).x);
        let shapes = self.shapes();
        // A tile, whose picture has room for its shadow, or the line of a free place.
        let all = shapes.iter().filter_map(|s| match s {
            Shape::Mesh(m) => Some(m.calc_bounds()),
            Shape::Path(path) if path.closed => Some(path.visual_bounding_rect()),
            _ => None,
        });
        let icons = all.filter(|r| {
            let tile = r.width() > side * 0.9 && r.width() < side * 1.5;
            tile && (r.center().x - x).abs() < 1.0
        });
        let mut all: Vec<f32> = icons.map(|r| r.center().y).collect();
        all.sort_by(f32::total_cmp);
        all.dedup_by(|a, b| (*a - *b).abs() <= 1.0);
        all
    }

    fn says(&mut self, words: &str) -> bool {
        self.draw().iter().any(|(text, _)| text == words)
    }
}

/// Something is in each of the four places and nowhere else. Tiles lie on whole pixels.
fn assert_places(drawn: &[f32], picture: usize) {
    let near = |(a, b): (&f32, f32)| (a - b).abs() <= 1.0;
    let all = drawn.len() == 4 && drawn.iter().zip(bar::APP_CY).all(near);
    assert!(all, "picture {picture}: {drawn:?}");
}

#[test]
fn a_held_icon_goes_to_the_bar_and_stays_on_home() {
    for (w, h) in CAR {
        let mut b = Bench::new(w, h);
        let (from, to) = (b.on_home(&YouTube), b.place(1));
        b.step(1, TouchPhase::Start, from);
        std::thread::sleep(std::time::Duration::from_millis(HOLD_MS + 20));
        b.draw();
        assert!(b.app.home.arranging.is_some(), "held long enough");
        b.draw();
        b.step(1, TouchPhase::Move, to);
        assert!(b.says("Let go to put it here"));
        assert_eq!(
            b.bar(),
            HomeLayout::default().pins,
            "not before it is let go"
        );
        b.step(1, TouchPhase::End, to);
        // The bar was full: the app under the finger went.
        assert_eq!(b.bar(), [Waze, YouTube, Phone, Assistant]);
        b.app.apply(UiAction::Home);
        let saved = b.saved().expect("saved");
        assert_eq!(saved.pins, [Waze, YouTube, Phone, Assistant]);
        assert!(saved.hidden.is_empty() && saved.order.is_empty(), "a copy");
        assert_eq!(b.app.look().home, saved);
    }
}

#[test]
fn an_app_moves_inside_the_bar_and_leaves_it() {
    for (w, h) in SIZES {
        let mut b = Bench::arranging(w, h);
        b.drag(b.place(0), b.place(2));
        assert_eq!(b.bar(), [Spotify, Phone, Waze, Assistant]);
        // A way that ends over Home is still in the bar.
        let end = pos2(b.place(0).x, b.layout().dock_rect().bottom() - 4.0);
        b.drag(b.place(0), end);
        assert_eq!(b.bar(), [Phone, Waze, Assistant, Spotify]);
        let beside = b.icon(1);
        b.carry(b.place(1), beside);
        assert!(b.says("Let go to take it off the bar"));
        b.step(1, TouchPhase::End, beside);
        assert_eq!(b.bar(), [Phone, Assistant, Spotify]);
        let arranging = b.app.home.arranging.as_ref().expect("still arranging");
        assert!(arranging.layout.order.is_empty(), "home did not move");
        // Back again, once only, and a tap takes an app off as well.
        b.drag(b.on_home(&Waze), b.place(0));
        assert_eq!(b.bar(), [Waze, Phone, Assistant, Spotify]);
        b.drag(b.on_home(&Waze), b.place(3));
        assert_eq!(b.bar(), [Phone, Assistant, Spotify, Waze]);
        b.tap(b.place(0));
        assert_eq!(b.bar(), [Assistant, Spotify, Waze]);
        let arranging = b.app.home.arranging.as_mut().expect("still arranging");
        arranging.undo();
        assert_eq!(b.bar(), [Phone, Assistant, Spotify, Waze]);
        assert_eq!(b.launches(), 0, "arranging opens nothing");
    }
}

#[test]
fn both_players_can_have_a_place() {
    let mut b = Bench::new(1920, 882);
    let player = b.install("com.spotify.music");
    b.arrange();
    b.drag(b.on_home(&player), b.place(3));
    assert_eq!(b.bar(), [Waze, Spotify, Phone, player.clone()]);
    b.app.apply(UiAction::Home);
    b.draw();
    b.tap(b.place(1));
    assert_eq!(
        b.app.stack.current(),
        Screen::NowPlaying,
        "the built-in one"
    );
    assert_eq!(b.app.front_app(), Some(Spotify));
    b.app.apply(UiAction::Home);
    b.draw();
    b.tap(b.place(3));
    let launch = ShellCommand::Launch {
        app: player.clone(),
    };
    assert!(b.app.sent.contains(&launch));
    assert_eq!(b.app.front_app(), Some(player));
}

#[test]
fn an_app_that_is_gone_leaves_its_place_and_nothing_moves() {
    let mut b = Bench::new(1334, 882);
    let app = b.install("com.example.gone");
    let settings = b.app.state.settings.as_mut().expect("settings");
    settings.look.home.pins = vec![Waze, app.clone(), Phone, Assistant];
    let shown = |b: &mut Bench| {
        take_targets();
        b.draw();
        let mut all = take_targets();
        all.retain(|(_, what)| what.contains("dock-app"));
        all
    };
    let before = shown(&mut b);
    assert_eq!(before.len(), 4);
    b.app.state.apps.retain(|a| a.id != app);
    let mut others = before.clone();
    others.remove(1);
    assert_eq!(shown(&mut b), others);
    b.tap(b.place(1));
    assert_eq!(b.launches(), 0, "nothing is there to open");
    // It may be back after the next start, unless its place was given away.
    b.install("com.example.gone");
    assert_eq!(shown(&mut b), before);
    b.app.state.apps.retain(|a| a.id != app);
    b.arrange();
    b.drag(b.on_home(&GoogleMaps), b.place(1));
    assert_eq!(b.bar(), [Waze, GoogleMaps, Phone, Assistant]);
}

#[test]
fn outside_arranging_a_drag_does_nothing_and_a_tap_opens_at_once() {
    for (w, h) in CAR {
        let mut b = Bench::new(w, h);
        for to in [b.place(2), b.icon(5), b.place(0) + vec2(0.0, 45.0)] {
            b.drag(b.place(0), to);
            assert_eq!(b.launches(), 0, "{to:?}");
            assert!(b.app.home.arranging.is_none());
        }
        assert_eq!(b.bar(), HomeLayout::default().pins);
        assert_eq!(b.saved(), None);
        b.touch(1, TouchPhase::Start, b.place(0));
        b.touch(1, TouchPhase::End, b.place(0));
        b.draw();
        let opening = b.app.opening.as_ref().map(|o| o.app.clone());
        assert_eq!(opening, Some(Waze), "in the same picture");
    }
}

#[test]
fn a_call_during_a_drag_drops_nothing_and_keeps_what_was_done() {
    for from_bar in [false, true] {
        let mut b = Bench::arranging(1334, 882);
        b.drag(b.place(0), b.place(1));
        let done = [Spotify, Waze, Phone, Assistant];
        assert_eq!(b.bar(), done);
        let from = if from_bar {
            b.place(3)
        } else {
            b.on_home(&YouTube)
        };
        let to = b.place(0);
        b.carry(from, to);
        b.app.state.call.status = CallStatus::Incoming;
        b.draw();
        assert!(b.app.home.arranging.is_none());
        b.step(1, TouchPhase::End, to);
        b.draw();
        assert_eq!(b.saved().map(|home| home.pins), Some(done.to_vec()));
        assert_eq!(b.bar(), done);
        assert!(b.app.opening.is_none(), "lifting the finger opens nothing");
        // The bar works while it rings.
        b.tap(b.place(1));
        assert_eq!(b.app.opening.as_ref().map(|o| &o.app), Some(&Waze));
    }
}

#[test]
fn the_assistant_during_a_drag_leaves_the_app_in_the_hand() {
    let mut b = Bench::arranging(1334, 882);
    let to = b.place(1);
    b.carry(b.on_home(&YouTube), to);
    b.app.send(ShellCommand::Assistant { start: true });
    b.draw();
    b.draw();
    assert!(b.app.assistant_open);
    b.step(1, TouchPhase::End, to);
    assert_eq!(b.bar(), [Waze, YouTube, Phone, Assistant]);
    // An app that it opens ends arranging, and the finger with it.
    let to = b.place(0);
    b.carry(b.on_home(&GoogleMaps), to);
    b.app.send(ShellCommand::Launch { app: YouTube });
    b.draw();
    b.draw();
    assert!(b.app.home.arranging.is_none());
    b.step(1, TouchPhase::End, to);
    assert_eq!(b.bar(), [Waze, YouTube, Phone, Assistant]);
    assert_eq!(b.app.front_app(), Some(YouTube));
}

#[test]
fn the_app_in_front_is_marked_in_the_bar_or_inside_home() {
    let mut b = Bench::new(1334, 882);
    let seen = |b: &mut Bench| {
        let shapes = b.shapes();
        let mark = shapes.iter().find_map(|s| match s {
            Shape::Rect(r) if (r.rect.size() - bar::FRONT).length() < 0.1 => {
                Some(r.rect.center().y)
            }
            _ => None,
        });
        let home = pos2(bar::CX, bar::HOME_CY);
        let inside = shapes.iter().any(|s| match s {
            Shape::Mesh(m) => m.calc_bounds().center().distance(home) < 1.0,
            _ => false,
        });
        (mark, inside)
    };
    assert_eq!(seen(&mut b), (None, false), "home itself");
    b.app.open(Screen::Phone);
    assert_eq!(seen(&mut b), (Some(bar::APP_CY[2]), false));
    b.app.open(Screen::Settings);
    assert_eq!(seen(&mut b), (None, true));
    b.app.apply(UiAction::Home);
    b.waze();
    assert_eq!(seen(&mut b), (Some(bar::APP_CY[0]), false));
}

#[test]
fn after_a_drag_the_picture_comes_to_rest() {
    let mut b = Bench::arranging(1334, 882);
    b.drag(b.on_home(&YouTube), b.place(1));
    // Past every movement, by both clocks.
    b.time += 1.0;
    for _ in 0..3 {
        b.draw();
    }
    let at_rest = |b: &mut Bench| {
        let (before, after) = (b.shapes(), b.shapes());
        assert_eq!(before.len(), after.len());
        let clock = |s: &Shape| matches!(s, Shape::Text(t) if t.galley.text().contains(':'));
        let same = |(a, b): (&Shape, &Shape)| clock(a) || a == b;
        assert!(before.iter().zip(&after).all(same));
        let wait = b.next_picture();
        assert!(
            wait.as_millis() >= 500,
            "the next picture comes in {wait:?}"
        );
    };
    at_rest(&mut b);
    b.app.apply(UiAction::Home);
    b.draw();
    b.time += 1.0;
    b.draw();
    at_rest(&mut b);
}

#[test]
fn an_app_that_is_let_go_stays_where_it_landed() {
    for (w, h) in CAR {
        let mut b = Bench::arranging(w, h);
        let to = b.place(2);
        b.carry(b.place(0), to);
        // The others have made room.
        b.time += 1.0;
        b.draw();
        b.touch(1, TouchPhase::End, to);
        for picture in 0..4 {
            assert_places(&b.drawn(), picture);
        }
        assert_eq!(b.bar(), [Spotify, Phone, Waze, Assistant]);
    }
}

#[test]
fn an_app_that_comes_back_does_not_come_from_its_old_place() {
    let mut b = Bench::arranging(1334, 882);
    b.tap(b.place(0));
    b.time += 1.0;
    b.draw();
    assert_eq!(b.bar(), [Spotify, Phone, Assistant]);
    // Put back in another place, without a picture of it in the hand.
    let arranging = b.app.home.arranging.as_mut().expect("still arranging");
    arranging.change(|l| l.pins.push(Waze));
    for picture in 0..4 {
        assert_places(&b.drawn(), picture);
    }
}

#[test]
fn a_double_tap_takes_one_app_off() {
    for (w, h) in CAR {
        let mut b = Bench::arranging(w, h);
        b.tap(b.place(0));
        // The second one, also when it is a slow one.
        b.tap(b.place(0));
        b.time += 0.25;
        b.tap(b.place(0));
        assert_eq!(b.bar(), [Spotify, Phone, Assistant]);
        // Dragging does not have to wait.
        b.drag(b.place(0), b.place(1));
        assert_eq!(b.bar(), [Phone, Spotify, Assistant]);
        b.time += 0.5;
        b.tap(b.place(0));
        assert_eq!(b.bar(), [Spotify, Assistant], "a new tap counts");
    }
}

#[test]
fn a_double_tap_on_a_badge_of_home_hides_one_app() {
    for (w, h) in CAR {
        let mut b = Bench::arranging(w, h);
        let hidden = |b: &Bench| {
            let arranging = b.app.home.arranging.as_ref();
            arranging.expect("still arranging").layout.hidden.clone()
        };
        let badge = |b: &Bench, i: usize| {
            let l = b.layout();
            l.home().icon_rect(i).left_top() + vec2(l.px(5.0), l.px(5.0))
        };
        let first = badge(&b, 1);
        b.tap(first);
        // The next app has moved below the finger.
        b.tap(first);
        b.time += 0.25;
        b.tap(first);
        assert_eq!(hidden(&b), [Waze]);
        // The bar has its own taps, and does not have to wait for this one.
        b.tap(b.place(0));
        assert_eq!(b.bar(), [Spotify, Phone, Assistant]);
        b.time += 0.5;
        b.tap(first);
        assert_eq!(hidden(&b).len(), 2, "a new tap counts");
        // A double tap on a hidden one brings it back, once and for good.
        b.time += 0.5;
        let last = badge(&b, 7);
        b.tap(last);
        b.tap(last);
        assert_eq!(hidden(&b).len(), 1);
    }
}
