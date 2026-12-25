//! The YouTube controls.
//!
//! The search keeps the field and the keyboard whole on a short screen: the result
//! rows get smaller first, then the title and the player controls give way (see
//! [`video_geometry`]).

use egui::{Align2, Pos2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::VideoCommand;
use carlink_core::{AppId, SeekTo, ShellCommand, VideoItem};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::IconKind;
use crate::layout::{Layout, MIN_TOUCH_PX};
use crate::screen::grid::{EDGE, Grid, Pen, letters};
use crate::sizes::{BODY, CONTROL, lists};
use crate::theme::Palette;
use crate::ui::search::rows::{self, Row, Wait};
use crate::ui::widgets::{self, Look};

/// Step for the volume buttons, percent.
const VOLUME_STEP: i32 = 10;
/// Seek step for the video buttons, seconds.
const SEEK_STEP_S: f64 = 10.0;

/// Rows between a field and the keyboard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResultArea {
    /// Where the rows go.
    pub area: Rect,
    /// Height of one row.
    pub row_h: f32,
    /// How many rows fit.
    pub rows: usize,
}

impl ResultArea {
    /// Where the rows go and, when there are more than [`Self::rows`] of `count`
    /// results, the places of the arrows (see [`Pen::arrows_at`]). They stand at the
    /// right edge of the screen as in every list, beside each other when there is
    /// only one row.
    fn split(&self, l: &Layout, count: usize) -> (Rect, Option<[Pos2; 2]>) {
        if count <= self.rows || self.rows == 0 {
            return (self.area, None);
        }
        let g = Grid::new(l);
        let area = g.back(self.area);
        let height = g.back(Rect::from_min_size(l.origin, vec2(1.0, self.row_h)));
        let height = height.height() * self.rows as f32;
        let hit = lists::ARROW_HIT.max(MIN_TOUCH_PX / g.px(1.0));
        let (left, cy) = (g.width - hit, area.top() + height / 2.0);
        let places = if self.rows == 1 {
            [pos2(left - hit, cy), pos2(left, cy)]
        } else {
            let apart = ((height - hit) / 2.0).max(hit / 2.0);
            [pos2(left, cy - apart), pos2(left, cy + apart)]
        };
        let mut rows = self.area;
        rows.max.x = g.at(places[0].x - EDGE, 0.0).x;
        (rows, Some(places))
    }
}

/// The result rows between a field that ends at `field_bottom` and `keyboard`. When
/// no full-size row fits, one lower row is used if it still makes a touch target.
pub fn result_area(l: &Layout, field_bottom: f32, keyboard: Rect) -> ResultArea {
    let top = field_bottom + l.gap;
    let bottom = (keyboard.top() - l.gap).max(top);
    let room = bottom - top;
    let full = l.touch_px;
    let (row_h, rows) = if room >= full {
        (full, (room / full).floor() as usize)
    } else if room >= MIN_TOUCH_PX {
        (room, 1)
    } else {
        (full, 0)
    };
    ResultArea {
        area: Rect::from_min_max(pos2(keyboard.left(), top), pos2(keyboard.right(), bottom)),
        row_h,
        rows,
    }
}

/// Geometry of the YouTube screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoGeometry {
    /// The player controls, when a player is open and they fit.
    pub controls: Option<Rect>,
    /// Top of the title line, when there is room for it.
    pub title_y: Option<f32>,
    /// Search field.
    pub field: Rect,
    /// "Show video" or "YouTube", right of the field and always there.
    pub show: Rect,
    /// Search results.
    pub results: ResultArea,
    /// Keyboard.
    pub keyboard: Rect,
}

/// Places the YouTube screen inside `content`. With results to show
/// (`want_rows`), at least one row is kept: the title goes first, then the controls
/// get lower, then they go. The field never reaches the keyboard.
pub fn video_geometry(
    l: &Layout,
    content: Rect,
    open: bool,
    has_title: bool,
    want_rows: bool,
) -> VideoGeometry {
    let keyboard = l.search(content).keyboard;
    let full = l.touch_px;
    let place = |controls_h: f32, title: bool| {
        let mut y = content.top();
        let controls = (controls_h > 0.0).then(|| {
            Rect::from_min_size(pos2(content.left(), y), vec2(content.width(), controls_h))
        });
        if controls.is_some() {
            y += controls_h + l.gap;
        }
        let title_y = title.then_some(y);
        if title {
            y += l.body_text * 1.5;
        }
        let show_w = l.touch_px * 3.6;
        let show = Rect::from_min_size(
            pos2(content.right() - show_w, y),
            vec2(show_w, l.touch_px * 1.05),
        );
        let field = Rect::from_min_max(
            pos2(content.left(), y),
            pos2(show.left() - l.gap, show.bottom()),
        );
        VideoGeometry {
            controls,
            title_y,
            field,
            show,
            results: result_area(l, field.bottom(), keyboard),
            keyboard,
        }
    };
    let need = usize::from(want_rows);
    let fits =
        |g: &VideoGeometry| g.results.rows >= need && g.field.bottom() + l.gap <= keyboard.top();
    if open {
        for (height, title) in [
            (full, has_title),
            (full, false),
            (full.min(MIN_TOUCH_PX), false),
        ] {
            let g = place(height, title);
            if fits(&g) {
                return g;
            }
        }
    }
    place(0.0, false)
}

impl ShellApp {
    /// YouTube: transport for the open video, search, and results.
    pub(crate) fn draw_video(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let content = rows::content(l);
        let pen = &Pen::new(ui, l, p);
        if !self.state.gates.video_allowed {
            draw_video_hidden(&pen.painter, l, p);
            return;
        }
        let video = self.state.video.clone();
        let g = video_geometry(
            l,
            content,
            video.open,
            video.title.is_some(),
            !self.state.video_results.is_empty(),
        );
        if let Some(bar) = g.controls {
            let controls = [
                (
                    if video.playing {
                        IconKind::Pause
                    } else {
                        IconKind::Play
                    },
                    "play",
                ),
                (IconKind::Rewind, "rewind"),
                (IconKind::Forward, "forward"),
                (IconKind::Previous, "previous"),
                (IconKind::Next, "next"),
                (
                    if video.muted {
                        IconKind::Mute
                    } else {
                        IconKind::Volume
                    },
                    "mute",
                ),
                (IconKind::Minus, "volume down"),
                (IconKind::Plus, "volume up"),
                (IconKind::Fullscreen, "fullscreen"),
                (IconKind::Close, "close"),
            ];
            let count = controls.len() as f32;
            let w = (bar.width() - l.gap * (count - 1.0)) / count;
            for (i, (icon, label)) in controls.iter().enumerate() {
                let rect = Rect::from_min_size(
                    pos2(bar.left() + (w + l.gap) * i as f32, bar.top()),
                    vec2(w, bar.height()),
                );
                if pen.button(pen.g.back(rect), "", Some(*icon), Look::Normal, true) {
                    let volume = i32::from(video.volume_pct.unwrap_or(50));
                    let command = match *label {
                        "play" => {
                            if video.playing {
                                VideoCommand::Pause
                            } else {
                                VideoCommand::Resume
                            }
                        }
                        "rewind" => VideoCommand::Seek {
                            to: SeekTo::Relative {
                                seconds: -SEEK_STEP_S,
                            },
                        },
                        "forward" => VideoCommand::Seek {
                            to: SeekTo::Relative {
                                seconds: SEEK_STEP_S,
                            },
                        },
                        "previous" => VideoCommand::Previous,
                        "next" => VideoCommand::Next,
                        "mute" => VideoCommand::SetMuted {
                            muted: !video.muted,
                        },
                        "volume down" | "volume up" => {
                            let step = if *label == "volume up" {
                                VOLUME_STEP
                            } else {
                                -VOLUME_STEP
                            };
                            VideoCommand::SetVolume {
                                percent: (volume + step).clamp(0, 100) as u8,
                            }
                        }
                        "fullscreen" => VideoCommand::SetFullscreen {
                            fullscreen: !video.fullscreen,
                        },
                        _ => VideoCommand::Close,
                    };
                    a.push(UiAction::Send(ShellCommand::Video(command)));
                }
            }
        }
        if let (Some(y), Some(title)) = (g.title_y, &video.title) {
            let r = pen.g.back(content);
            let y = pen
                .g
                .back(Rect::from_min_max(pos2(content.left(), y), content.max));
            let align = Align2::LEFT_TOP;
            pen.text(r.left(), y.top(), align, title, BODY, p.text_dim, r.width());
        }

        // The picture is an external window. This opens it, or brings it back over the
        // shell with playback untouched; the daemon tells the two apart.
        let (label, look) = if video.open {
            ("Show video", Look::Primary)
        } else {
            ("YouTube", Look::Normal)
        };
        let icon = Some(IconKind::Video);
        if pen.button(pen.g.back(g.show), label, icon, look, true) {
            a.push(UiAction::Send(ShellCommand::Launch {
                app: AppId::YouTube,
            }));
        }
        let (query, size) = (&self.video_query, pen.g.text(CONTROL));
        let hint = "Search YouTube";
        widgets::text_field(&pen.painter, g.field, query, hint, p, size, true);
        let items = self.state.video_results.clone();
        let (rows, arrows) = g.results.split(l, items.len());
        let range = widgets::window(self.list_offset, items.len(), g.results.rows);
        let shown = &items[range.clone()];
        let first = pen.g.back(rows.with_max_y(rows.top() + g.results.row_h));
        let (row_h, count) = (first.height(), shown.len());
        let card = rows::card(
            pen,
            first.left(),
            first.top(),
            first.width(),
            row_h * count as f32,
        );
        for (slot, item) in shown.iter().enumerate() {
            let row = Row::of(card, row_h, slot, count);
            let (below, salt) = (video_detail(item), ("row", slot, &item.title));
            if row.draw(pen, &item.title, below.as_deref(), p.text, None, salt) {
                a.push(UiAction::Send(ShellCommand::Video(VideoCommand::Play {
                    target: carlink_core::VideoTarget::Id {
                        id: item.id.clone(),
                    },
                })));
            }
        }
        // Nothing yet: words after a while. The key on the keyboard asks again.
        let asked = self.state.expected.videos;
        let since = rows::asked_ms(ui.ctx(), "videos", asked, now_ms);
        let none = self.state.no_videos;
        if items.is_empty() && (asked.is_some() || none) && g.results.rows > 0 {
            let words = match Wait::follow(ui.ctx(), now_ms.saturating_sub(since)) {
                _ if none => "No videos found. Try other words.",
                Wait::Nothing | Wait::Shapes => "",
                Wait::Words => "Searching…",
                Wait::Button => "No videos came. Press Search to try again.",
            };
            let (x, cy) = (first.left(), first.center().y);
            let (align, room) = (Align2::LEFT_CENTER, first.width());
            pen.text(x, cy, align, words, BODY, p.text_dim, room);
        }
        if let Some(places) = arrows {
            match pen.arrows_at(places, range.start > 0, range.end < items.len()) {
                0 => {}
                1 => self.list_offset = range.end,
                _ => self.list_offset = range.start.saturating_sub(g.results.rows),
            }
        }

        let mut text = self.video_query.clone();
        self.keyboard.confirm = "Search";
        let out = widgets::gated_keyboard(
            ui,
            g.keyboard,
            &letters(l),
            p,
            self.state.gates.keyboard_allowed,
            &mut self.keyboard,
            &mut self.repeat,
            &mut text,
            now_ms,
        );
        if out.edited {
            self.video_query = text.clone();
        }
        if out.submit && !self.video_query.trim().is_empty() {
            let request_id = self.request_id();
            let query = self.video_query.trim().to_owned();
            self.list_offset = 0;
            a.push(UiAction::Send(ShellCommand::Video(VideoCommand::Search {
                request_id,
                query,
            })));
        }
    }
}

/// The second line of a video: who made it, and how long it is.
fn video_detail(item: &VideoItem) -> Option<String> {
    let channel = item.channel.clone().filter(|c| !c.trim().is_empty());
    let long = item.duration_s.filter(|s| *s > 0);
    let long = long.map(|s| format::duration_s(f64::from(s)));
    match (channel, long) {
        (Some(channel), Some(long)) => Some(format!("{channel} · {long}")),
        (channel, long) => channel.or(long),
    }
}

/// The notice shown instead of video while the motion gate is closed. It replaces
/// the YouTube controls, and it covers the external YouTube window when that is in
/// front (the shell then owns the centre and paints it opaque).
pub(crate) fn draw_video_hidden(painter: &egui::Painter, l: &Layout, p: &Palette) {
    let content = rows::content(l);
    widgets::card(painter, content, p.surface);
    widgets::text(
        painter,
        content.center(),
        Align2::CENTER_CENTER,
        "Video is hidden while the car is moving",
        l.body_text,
        p.warning,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Screen;
    use crate::ui::testing::{demo, tap};
    use carlink_core::VideoTarget;

    /// The row at `slot`.
    fn row(area: &ResultArea, rows: Rect, slot: usize) -> Rect {
        let top = rows.top() + area.row_h * slot as f32;
        Rect::from_min_size(pos2(rows.left(), top), vec2(rows.width(), area.row_h))
    }

    /// Taps `at` on the YouTube screen and carries out what that asked for.
    fn tap_video(app: &mut ShellApp, l: &Layout, at: egui::Pos2) -> Vec<UiAction> {
        let palette = app.palette();
        let actions = tap(l, at, |ui, a| app.draw_video(ui, l, &palette, a, 0));
        for action in actions.clone() {
            app.apply(action);
        }
        app.pump(0);
        actions
    }

    #[test]
    fn the_video_comes_back_to_the_front_without_a_search() {
        let mut app = demo();
        let l = app.layout(1280, 720);
        app.apply(UiAction::Send(ShellCommand::Video(VideoCommand::Play {
            target: VideoTarget::Id { id: "demo1".into() },
        })));
        app.pump(0);
        assert!(app.state.external_foreground());
        app.apply(UiAction::Home);
        app.pump(0);
        assert!(!app.state.external_foreground() && app.state.video.open);

        app.open(Screen::Video);
        app.pump(0);
        let launch = ShellCommand::Launch {
            app: AppId::YouTube,
        };
        assert!(!app.sent.contains(&launch));
        let title = app.state.video.title.clone();
        let show = video_geometry(&l, rows::content(&l), true, true, false).show;
        let actions = tap_video(&mut app, &l, show.center());
        assert_eq!(actions, [UiAction::Send(launch.clone())]);
        assert!(app.sent.contains(&launch));
        assert!(app.state.external_foreground());
        assert_eq!(app.state.video.title, title, "the same video goes on");

        // Back on the site's first page returns to where YouTube was opened.
        app.apply(UiAction::Back);
        app.pump(0);
        assert_eq!(app.stack.current(), Screen::Video);
        assert!(app.centre_is_ours());
    }

    #[test]
    fn youtube_opens_without_a_search_unless_the_gate_is_closed() {
        let mut app = demo();
        let l = app.layout(1280, 720);
        app.open(Screen::Video);
        app.pump(0);
        let show = video_geometry(&l, rows::content(&l), false, false, false).show;
        app.state.gates.video_allowed = false;
        assert!(tap_video(&mut app, &l, show.center()).is_empty());
        app.state.gates.video_allowed = true;
        assert_eq!(tap_video(&mut app, &l, show.center()).len(), 1);
        assert!(app.state.video.open && app.state.external_foreground());
    }

    #[test]
    fn results_past_the_first_page_can_be_reached() {
        let mut app = demo();
        let l = app.layout(800, 480);
        app.open(Screen::Video);
        let request_id = app.request_id();
        app.send(ShellCommand::Video(VideoCommand::Search {
            request_id,
            query: "x".into(),
        }));
        app.pump(0);
        let count = app.state.video_results.len();
        let g = video_geometry(&l, rows::content(&l), false, false, true);
        assert!(
            count > g.results.rows,
            "{count} results, {} rows",
            g.results.rows
        );
        let (rows, arrows) = g.results.split(&l, count);
        let [up, down] = arrows.expect("arrows");
        let grid = Grid::new(&l);
        assert!(rows.right() < grid.at(up.x, up.y).x);
        let next = grid.at(down.x + 50.0, down.y);
        assert!(tap_video(&mut app, &l, next).is_empty());
        assert_eq!(app.list_offset, g.results.rows);
        // The last page is a full one, so its last row is the last result.
        let last = row(&g.results, rows, g.results.rows - 1);
        let actions = tap_video(&mut app, &l, last.center());
        let id = app.state.video_results[count - 1].id.clone();
        assert_eq!(
            actions,
            [UiAction::Send(ShellCommand::Video(VideoCommand::Play {
                target: VideoTarget::Id { id }
            }))]
        );
    }

    #[test]
    fn a_video_has_its_title_above_who_made_it_and_how_long_it_is() {
        let item = |channel: Option<&str>, duration_s| VideoItem {
            id: "x".into(),
            title: "T".into(),
            channel: channel.map(str::to_owned),
            duration_s,
            url: String::new(),
        };
        for (channel, long, words) in [
            (Some("Road Trips"), Some(612), Some("Road Trips · 10:12")),
            (Some("Road Trips"), None, Some("Road Trips")),
            (Some(" "), Some(612), Some("10:12")),
            (None, None, None),
        ] {
            assert_eq!(video_detail(&item(channel, long)).as_deref(), words);
        }
        for width in [1334, 1920] {
            let mut app = demo();
            let l = app.layout(width, 882);
            app.open(Screen::Video);
            app.state.video_results = vec![item(Some("Road Trips"), Some(612)); 8];
            let palette = app.palette();
            let ctx = egui::Context::default();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.draw_video(ui, &l, &palette, &mut Vec::new(), 0);
            });
            out.textures_delta.clear();
            let find = |words: &str| {
                let mut texts = out.shapes.iter().filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == words => {
                        Some(t.visual_bounding_rect())
                    }
                    _ => None,
                });
                texts.next().expect("the words")
            };
            let (title, below) = (find("T"), find("Road Trips · 10:12"));
            assert!((title.left() - below.left()).abs() < 6.0);
            assert!(title.bottom() <= below.top());
            assert!(
                find("Search").top() > below.bottom(),
                "the key says what it does"
            );
        }
    }

    #[test]
    fn a_short_screen_with_large_targets_still_shows_a_result() {
        // The second one has a 76 px touch target.
        for (w, h, mm, touch_mm) in [
            (800, 480, 0, 12.0),
            (800, 480, 100, 9.5),
            (800, 480, 100, 8.0),
            (1280, 720, 0, 12.0),
            (1920, 720, 288, 12.0),
        ] {
            let l = Layout::new(w, h, mm, touch_mm, None);
            let content = rows::content(&l);
            for (open, want) in [(true, true), (true, false), (false, true), (false, false)] {
                let g = video_geometry(&l, content, open, true, want);
                let what = format!("{w}x{h} touch {} open {open} want {want}", l.touch_px);
                assert!(g.field.bottom() <= g.keyboard.top(), "{what}");
                assert!(!g.field.intersects(g.show), "{what}");
                assert!(g.show.right() <= content.right() + 0.5, "{what}");
                assert!(g.show.height() >= l.touch_px, "{what}");
                if want {
                    assert!(g.results.rows >= 1, "{what}");
                    let last = row(&g.results, g.results.area, g.results.rows - 1);
                    assert!(last.bottom() <= g.keyboard.top(), "{what}");
                }
                if open && !want {
                    assert!(g.controls.is_some(), "{what}: the controls stay");
                }
            }
            // The Spotify search: field, results, keyboard.
            let field_bottom = content.top() + l.touch_px * 1.05;
            let keyboard = l.search(content).keyboard;
            assert!(result_area(&l, field_bottom, keyboard).rows >= 1);
        }
        let l = Layout::new(800, 480, 100, 9.5, None);
        assert!((l.touch_px - 76.0).abs() < 0.01);
        let g = video_geometry(&l, rows::content(&l), true, true, true);
        assert_eq!((g.controls, g.title_y), (None, None));
        // Room for everything: nothing is dropped.
        let l = Layout::new(1920, 720, 288, 12.0, None);
        let g = video_geometry(&l, rows::content(&l), true, true, true);
        assert!(g.controls.is_some() && g.title_y.is_some());
    }
}
