//! The picture between a tap on an app and the app itself. It also comes when the
//! assistant, the phone page or the last drive opens an app, says when Android has to
//! start first, and stays until the app has drawn something.

use carlink_core::{AndroidPhase, AppId, CallStatus, ToastLevel};
use egui::{Align2, Color32, Painter, Rect, Ui, Vec2, pos2, vec2};

use crate::app::{OPENING_HOLD_MS, OPENING_WAIT_MS, ShellApp, UiAction};
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::motion;
use crate::screen::Screen;
use crate::sizes::{self, home as size};
use crate::state::ShellState;
use crate::theme::{self, Palette};
use crate::tiles;
use crate::ui::home::paint_app;
use crate::ui::widgets::{self, Look, hit};

/// An app that is not there after this long gets its name on the screen, ms.
const LABEL_MS: u64 = 2_000;
/// After this long the user is offered a way out, ms. The start of Android does not
/// count.
const SLOW_MS: u64 = 8_000;
/// A start of Android may take this long, ms. It needs about 30 s, twice that when it
/// starts again for the size of the screen, and more while the car connects.
const ANDROID_SLOW_MS: u64 = 100_000;
/// An app in front that has not drawn yet is covered for so long at most, ms. The
/// daemon looks and says at once when it has drawn, and gives up after 25 s: this only
/// counts when word of that got lost.
const DRAW_MS: u64 = 30_000;
/// Once nobody opens the app any more it is in front, or will not come, ms.
const LEFT_MS: u64 = 2_000;
/// The picture of an app that somebody else opens stays for so long at most, ms. The
/// daemon gives up earlier: only word of that which got lost takes so long.
const REMOTE_MS: u64 = 240_000;
/// How much of the ground of an app that opens is the colour of the night; the rest
/// is the colour of the app.
const DARK: f32 = 0.85;

/// An external app that was started and is not in front yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Opening {
    /// The app.
    pub app: AppId,
    /// When it was asked for last, ms.
    pub since: u64,
    /// When its picture appears, if the app is not in front before, ms.
    pub from: u64,
    /// The screen it was started from.
    pub screen: Screen,
    /// `ShellState::launch_failures` at that time.
    pub failures: u64,
    /// When it came to the front, ms. The picture stays for a moment longer.
    pub there: Option<u64>,
    /// It was not tapped here.
    pub remote: bool,
    /// It is in front and has not drawn anything.
    pub blank: bool,
    /// Since when nobody opens it any more, ms. Only for a remote one.
    pub left: Option<u64>,
}

/// What the picture says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Says {
    /// Nothing yet.
    Nothing,
    /// The app opens.
    Opens,
    /// Android starts first, or `again`.
    AndroidStarts {
        again: bool,
    },
    /// Something is wrong: a way out is offered.
    AppIsSlow,
    AndroidIsSlow,
    AndroidIsStuck,
}

impl Opening {
    /// An app that was asked for now.
    pub(crate) fn new(app: AppId, now: u64, screen: Screen, state: &ShellState) -> Self {
        Self {
            app,
            since: now,
            from: now + OPENING_WAIT_MS,
            screen,
            failures: state.launch_failures,
            there: None,
            remote: false,
            blank: false,
            left: None,
        }
    }

    /// How much one sees of its picture. An app that was fast gets none.
    pub(crate) fn share(&self, now_ms: u64) -> f32 {
        if !self.blank && self.there.is_some_and(|there| there <= self.from) {
            0.0
        } else {
            motion::opening(self.from, now_ms)
        }
    }

    /// The app has not drawn yet, and there is still time for it.
    fn is_blank(&self, state: &ShellState, now_ms: u64) -> bool {
        state.android.drawing.as_ref() == Some(&self.app)
            && self.there.is_some_and(|t| now_ms < t + DRAW_MS)
    }

    /// Takes in what the daemon says. `true` when the picture is over. `external` says
    /// that an app shows through.
    pub(crate) fn is_over(&mut self, state: &ShellState, external: bool, now_ms: u64) -> bool {
        if let Some(there) = self.there {
            let blank = self.is_blank(state, now_ms);
            self.blank |= blank;
            let shown = now_ms.saturating_sub(there) >= OPENING_HOLD_MS && !blank;
            return !external || shown;
        }
        if !self.remote {
            return false;
        }
        if now_ms >= self.since + REMOTE_MS {
            return true;
        }
        if state.android.opening.as_ref() == Some(&self.app) {
            self.left = None;
            return false;
        }
        let left = *self.left.get_or_insert(now_ms);
        // One that nobody has seen yet need not come.
        self.share(now_ms) <= 0.0 || now_ms.saturating_sub(left) >= LEFT_MS
    }

    /// What it says, and when that changes if nothing happens, ms.
    pub(crate) fn says(&self, state: &ShellState, now_ms: u64) -> (Says, Option<u64>) {
        let label = self.since + LABEL_MS;
        if self.there.is_some() {
            return if now_ms < label {
                (Says::Nothing, Some(label))
            } else {
                (Says::Opens, None)
            };
        }
        let mut ready = self.since;
        if self.app.is_android() {
            let (phase, since) = (state.android.phase, state.android_since);
            match phase {
                AndroidPhase::Stuck => return (Says::AndroidIsStuck, None),
                AndroidPhase::Starting | AndroidPhase::Restarting => {
                    let slow = since + ANDROID_SLOW_MS;
                    if now_ms >= slow {
                        return (Says::AndroidIsSlow, None);
                    }
                    let again = phase == AndroidPhase::Restarting;
                    return (Says::AndroidStarts { again }, Some(slow));
                }
                AndroidPhase::Up => ready = ready.max(since),
                AndroidPhase::Off => {}
            }
        }
        let slow = ready + SLOW_MS;
        if now_ms < label {
            (Says::Nothing, Some(label))
        } else if now_ms < slow {
            (Says::Opens, Some(slow))
        } else {
            (Says::AppIsSlow, None)
        }
    }

    /// How long until something changes on it, ms.
    pub(crate) fn next_ms(&self, state: &ShellState, now_ms: u64) -> Option<u64> {
        let share = self.share(now_ms);
        let fades = (share > 0.0 && share < 1.0).then_some(motion::STEP.as_millis() as u64);
        let end = self.there.map(|there| {
            if self.is_blank(state, now_ms) {
                there + DRAW_MS
            } else {
                // It is due when it is over.
                (there + OPENING_HOLD_MS).max(now_ms)
            }
        });
        let left = self.left.map(|left| (left + LEFT_MS).max(now_ms));
        let words = self.says(state, now_ms).1;
        let last = (self.remote && self.there.is_none()).then_some(self.since + REMOTE_MS);
        let later = [Some(self.from), words, last].into_iter().flatten();
        let next = later.filter(|at| *at > now_ms).chain(end).chain(left).min();
        fades.into_iter().chain(next.map(|at| at - now_ms)).min()
    }
}

impl ShellApp {
    /// Shows the picture of an app that somebody else opens: the assistant, the phone
    /// page, or the start of the drive. Once for each, so that Home and other screens
    /// stay once they were chosen. While another app is in front, or a call is on the
    /// screen, it waits: the app may still be opening after that.
    pub(crate) fn watch_announced(&mut self, now_ms: u64) {
        let Some(app) = self.state.android.opening.clone() else {
            (self.announced, self.noted) = (None, None);
            return;
        };
        if !self.state.ready() || self.announced.as_ref() == Some(&app) {
            return;
        }
        let there = self.state.foreground.as_ref() == Some(&app);
        if there || self.opening.as_ref().is_some_and(|o| o.app == app) {
            self.announced = Some(app);
            return;
        }
        let screen = self.stack.current();
        let calls = screen == Screen::Phone && self.state.call.status != CallStatus::Idle;
        if !self.centre_is_ours() || calls {
            self.announced = None;
            let starts = matches!(
                self.state.android.phase,
                AndroidPhase::Starting | AndroidPhase::Restarting
            );
            // Over another app the daemon says it.
            if self.centre_is_ours() && starts && self.noted.as_ref() != Some(&app) {
                self.noted = Some(app);
                let text = "Android is starting. The app opens by itself".to_owned();
                self.state.push_toast(ToastLevel::Info, text, now_ms);
            }
            return;
        }
        self.announced = Some(app.clone());
        let mut opening = Opening::new(app, now_ms, screen, &self.state);
        // In place of another one that shows already.
        if let Some(before) = self.opening.as_ref().filter(|o| o.share(now_ms) > 0.0) {
            opening.from = before.from;
        }
        opening.remote = true;
        self.opening = Some(opening);
    }

    /// The driver chose something else: what somebody else opens gets no picture any
    /// more. `true` when it still waited for one.
    pub(crate) fn call_off_announced(&mut self) -> bool {
        let waited =
            self.state.android.opening.is_some() && self.announced != self.state.android.opening;
        self.announced.clone_from(&self.state.android.opening);
        waited
    }

    /// The picture between a tap on an app and the app itself, in the colour of the
    /// app: always a dark one, like the strip beside it. It says what is opening when
    /// that takes long. Until it is there our screen shows, and takes no taps.
    pub(crate) fn draw_opening(&self, ui: &mut Ui, l: &Layout, a: &mut Vec<UiAction>, now_ms: u64) {
        let Some(opening) = &self.opening else { return };
        let area = l.beside_dock();
        let _ = hit(ui, area, "opening");
        let share = opening.share(self.motion.now());
        if share <= 0.0 {
            return;
        }
        let (p, painter) = (&Palette::DARK, ui.painter().clone());
        let mark = motion::mark(ui);
        painter.rect_filled(area, 0.0, ground(&painter, &opening.app));
        let side = l.px(size::ICON);
        let icon = Rect::from_center_size(area.center(), vec2(side, side));
        let tiles = tiles::launcher_tiles(&self.state.apps);
        let tile = tiles.iter().find(|tile| tile.id == opening.app);
        let kind = tile.map_or(IconKind::App, |tile| tile.icon);
        paint_app(&painter, &opening.app, kind, icon, 1.0);
        let title = tile.map(|tile| tile.title.as_str());
        let says = opening.says(&self.state, now_ms).0;
        let text = match says {
            Says::Nothing => {
                motion::shift(ui, mark, Vec2::ZERO, share);
                return;
            }
            Says::Opens => format!("Opening {}", title.unwrap_or("the app")),
            Says::AndroidStarts { again: false } => "Android is starting".to_owned(),
            Says::AndroidStarts { again: true } => "Android is starting again".to_owned(),
            Says::AppIsSlow => {
                format!("{} is taking longer than usual", title.unwrap_or("The app"))
            }
            Says::AndroidIsSlow => "Android is taking longer than usual".to_owned(),
            Says::AndroidIsStuck => "Android does not start".to_owned(),
        };
        let room = area.width() - l.px(80.0);
        let line = |text: &str, below: f32, height: f32, colour: Color32| {
            let height = l.text(height);
            widgets::text(
                &painter,
                pos2(area.center().x, icon.bottom() + l.px(below)),
                Align2::CENTER_CENTER,
                &widgets::fit_text(&painter, text, height, room),
                height,
                colour,
            );
        };
        line(&text, 70.0, sizes::HEADING, p.text);
        if matches!(says, Says::AndroidStarts { .. }) {
            let text = format!("{} opens by itself", title.unwrap_or("The app"));
            line(&text, 124.0, sizes::BODY, p.text_dim);
        }
        // The words come in with the picture.
        motion::shift(ui, mark, Vec2::ZERO, share);
        if matches!(
            says,
            Says::AppIsSlow | Says::AndroidIsSlow | Says::AndroidIsStuck
        ) {
            let each = vec2(l.px(260.0), l.touch(sizes::MAIN_TOUCH));
            let aside = vec2((each.x + l.px(sizes::TOUCH_GAP)) / 2.0, 0.0);
            let middle = pos2(area.center().x, icon.bottom() + l.px(180.0));
            let size = l.text(sizes::CONTROL);
            let again = Rect::from_center_size(middle - aside, each);
            if widgets::pill(ui, again, "Try again", None, Look::Primary, p, size) {
                a.push(UiAction::OpenApp(opening.app.clone()));
            }
            let home = Rect::from_center_size(middle + aside, each);
            if widgets::pill(ui, home, "Home", None, Look::Normal, p, size) {
                a.push(UiAction::Home);
            }
        }
    }
}

/// The ground of the picture of an app that opens.
fn ground(painter: &Painter, app: &AppId) -> Color32 {
    let own = crate::app_icons::get(painter.ctx(), app);
    let tile = own.map_or(theme::app_colours(app).0, |own| own.edge);
    tile.lerp_to_gamma(Palette::DARK.background, DARK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(phase: AndroidPhase, since: u64) -> ShellState {
        let mut state = ShellState::default();
        (state.android.phase, state.android_since) = (phase, since);
        state
    }

    fn asked(app: AppId, state: &ShellState) -> Opening {
        Opening::new(app, 1_000, Screen::Home, state)
    }

    #[test]
    fn the_start_of_android_is_no_reason_to_try_again() {
        let starts = Says::AndroidStarts { again: false };
        let s = state(AndroidPhase::Starting, 500);
        let waze = asked(AppId::Waze, &s);
        // At once, and for long.
        assert_eq!(waze.says(&s, 1_000), (starts, Some(100_500)));
        assert_eq!(waze.says(&s, 100_499).0, starts);
        assert_eq!(waze.says(&s, 100_500), (Says::AndroidIsSlow, None));
        let s = state(AndroidPhase::Restarting, 500);
        assert_eq!(waze.says(&s, 1_000).0, Says::AndroidStarts { again: true });
        // The time of the app begins when Android is there.
        let s = state(AndroidPhase::Up, 40_000);
        assert_eq!(waze.says(&s, 40_000), (Says::Opens, Some(48_000)));
        assert_eq!(waze.says(&s, 48_000), (Says::AppIsSlow, None));
        let s = state(AndroidPhase::Stuck, 40_000);
        assert_eq!(waze.says(&s, 40_000), (Says::AndroidIsStuck, None));
    }

    #[test]
    fn an_app_alone_says_its_name_and_then_offers_a_way_out() {
        // YouTube does not wait for Android.
        for (app, phase) in [
            (AppId::Waze, AndroidPhase::Up),
            (AppId::Waze, AndroidPhase::Off),
            (AppId::YouTube, AndroidPhase::Starting),
        ] {
            let s = state(phase, 0);
            let opening = asked(app, &s);
            assert_eq!(opening.says(&s, 2_999), (Says::Nothing, Some(3_000)));
            assert_eq!(opening.says(&s, 3_000), (Says::Opens, Some(9_000)));
            assert_eq!(opening.says(&s, 9_000), (Says::AppIsSlow, None));
        }
    }

    #[test]
    fn the_picture_stays_until_the_app_has_drawn_but_not_for_ever() {
        let mut s = state(AndroidPhase::Up, 0);
        let mut waze = asked(AppId::Waze, &s);
        waze.there = Some(1_000);
        // It was fast: no picture, and an end after the usual time.
        assert_eq!(waze.clone().share(1_200), 0.0);
        assert!(!waze.clone().is_over(&s, true, 1_249));
        assert!(waze.clone().is_over(&s, true, 1_250));
        // It shows nothing yet: the picture comes after all.
        s.android.drawing = Some(AppId::Waze);
        assert!(!waze.is_over(&s, true, 1_250));
        assert!(waze.share(1_300) > 0.0);
        assert_eq!(waze.next_ms(&s, 2_900), Some(100), "its name");
        assert_eq!(waze.next_ms(&s, 4_000), Some(DRAW_MS - 3_000));
        assert!(!waze.is_over(&s, true, DRAW_MS + 999));
        assert!(waze.clone().is_over(&s, true, DRAW_MS + 1_000), "enough");
        assert!(waze.clone().is_over(&s, false, 2_000), "it has left");
        // Drawn. Another app does not count.
        s.android.drawing = Some(AppId::GoogleMaps);
        assert_eq!(waze.next_ms(&s, 2_000), Some(0));
        assert!(waze.is_over(&s, true, 2_000));
    }

    #[test]
    fn an_app_of_somebody_else_goes_when_nobody_opens_it_any_more() {
        let mut s = state(AndroidPhase::Up, 0);
        s.android.opening = Some(AppId::Waze);
        let mut waze = asked(AppId::Waze, &s);
        waze.remote = true;
        assert!(!waze.is_over(&s, false, 60_000));
        s.android.opening = None;
        // It comes to the front a moment later, or not at all.
        assert!(!waze.is_over(&s, false, 60_000));
        assert_eq!(waze.next_ms(&s, 60_000), Some(LEFT_MS));
        assert!(!waze.is_over(&s, false, 61_999));
        assert!(waze.clone().is_over(&s, false, 62_000));
        s.android.opening = Some(AppId::Waze);
        assert!(!waze.is_over(&s, false, 62_000));
        assert_eq!(waze.left, None);
        // Word of its end may get lost.
        assert!(!waze.is_over(&s, false, REMOTE_MS + 999));
        assert_eq!(waze.next_ms(&s, REMOTE_MS + 900), Some(100));
        assert!(waze.clone().is_over(&s, false, REMOTE_MS + 1_000));
        // Before one sees it, it need not come.
        s.android.opening = None;
        assert!(waze.is_over(&s, false, 1_100));
    }
}
