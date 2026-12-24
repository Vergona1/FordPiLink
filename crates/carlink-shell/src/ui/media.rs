//! Now playing (Spotify) and the YouTube controls.
//!
//! Both search screens keep the field and the keyboard whole on a short screen: the
//! result rows get smaller first, and on the YouTube screen the title and then the
//! player controls give way (see [`video_geometry`]).

use egui::{Align2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::{MusicCommand, VideoCommand};
use carlink_core::{AppId, MusicTarget, SeekTo, ShellCommand, SignInState};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::{Layout, MIN_TOUCH_PX};
use crate::theme::Palette;
use crate::ui::search::row;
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
    /// Height of one row, including the gap below it.
    pub row_h: f32,
    /// How many rows fit.
    pub rows: usize,
}

impl ResultArea {
    /// The rectangles of row `slot` and of the pager. A pager is needed when there
    /// are more than [`Self::rows`] of `count` results; it sits to the right of the
    /// first row, so it costs no row.
    fn split(&self, l: &Layout, count: usize) -> (Rect, Option<Rect>) {
        if count <= self.rows || self.rows == 0 {
            return (self.area, None);
        }
        let pager = Rect::from_min_size(
            pos2(self.area.right() - l.touch_px * 2.2, self.area.top()),
            vec2(l.touch_px * 2.2, self.row_h),
        );
        let mut rows = self.area;
        rows.max.x = pager.left() - l.gap;
        (rows, Some(pager))
    }

    fn row(&self, l: &Layout, rows: Rect, slot: usize) -> Rect {
        Rect::from_min_size(
            pos2(rows.left(), rows.top() + self.row_h * slot as f32),
            vec2(rows.width(), self.row_h - l.gap),
        )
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
    /// "Show video" or "Open YouTube", right of the field and always there.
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
    /// Spotify: now playing, transport, and search with the on-screen keyboard.
    pub(crate) fn draw_now_playing(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let content = l.content_rect();
        // Searching takes the whole content area, so the keyboard is full width.
        if self.music_search {
            self.draw_music_search(ui, l, p, a, content, now_ms);
            return;
        }
        let painter = ui.painter().clone();
        let split = content.left() + content.width() * 0.42;
        let left = Rect::from_min_max(content.left_top(), pos2(split - l.gap, content.bottom()));
        let right = Rect::from_min_max(pos2(split + l.gap, content.top()), content.right_bottom());

        // Left: artwork placeholder and the texts.
        let side = left.width().min(left.height() * 0.55);
        let art = Rect::from_min_size(left.left_top(), vec2(side, side));
        widgets::card(&painter, art, p.surface);
        let glyph = Rect::from_center_size(art.center(), vec2(side * 0.5, side * 0.5));
        icons::paint(&painter, IconKind::Music, glyph, p.text_dim);
        let np = self.state.now_playing.clone();
        let mut y = art.bottom() + l.gap;
        match &np {
            Some(track) => {
                widgets::text(
                    &painter,
                    pos2(left.left(), y),
                    Align2::LEFT_TOP,
                    &widgets::fit_text(&painter, &track.title, l.title_text * 0.8, left.width()),
                    l.title_text * 0.8,
                    p.text,
                );
                y += l.title_text;
                let artist = track.artist.clone().unwrap_or_default();
                widgets::text(
                    &painter,
                    pos2(left.left(), y),
                    Align2::LEFT_TOP,
                    &widgets::fit_text(&painter, &artist, l.body_text, left.width()),
                    l.body_text,
                    p.text_dim,
                );
                y += l.body_text * 1.4;
                let album = track.album.clone().unwrap_or_default();
                widgets::text(
                    &painter,
                    pos2(left.left(), y),
                    Align2::LEFT_TOP,
                    &widgets::fit_text(&painter, &album, l.body_text * 0.85, left.width()),
                    l.body_text * 0.85,
                    p.text_dim,
                );
            }
            None => widgets::paragraph(
                &painter,
                Rect::from_min_size(pos2(left.left(), y), vec2(left.width(), left.bottom() - y)),
                match self.state.spotify.web_api {
                    SignInState::SignedIn => "Nothing is playing. Use Search to find music.",
                    SignInState::SignedOut => {
                        "Spotify is not signed in. Open Settings to sign in, or open Spotify \
                         on your phone, tap the devices icon and choose this car."
                    }
                    // Search needs the library; the phone's app does not.
                    _ => {
                        "Nothing is playing. Open Spotify on your phone, tap the devices icon \
                         and choose this car."
                    }
                },
                l.body_text,
                p.text_dim,
            ),
        }

        // Right: progress and transport.
        let duration = np.as_ref().and_then(|t| t.duration_ms).unwrap_or(0);
        let position = self
            .state
            .now_position_ms(crate::app::unix_ms())
            .unwrap_or(0);
        let bar = Rect::from_min_size(
            right.left_top() + vec2(0.0, l.touch_px * 0.5),
            vec2(right.width(), l.gap.max(8.0)),
        );
        painter.rect_filled(bar, egui::CornerRadius::same(4), p.surface);
        if duration > 0 {
            let frac = (position as f32 / duration as f32).clamp(0.0, 1.0);
            let filled =
                Rect::from_min_size(bar.left_top(), vec2(bar.width() * frac, bar.height()));
            painter.rect_filled(filled, egui::CornerRadius::same(4), p.accent);
        }
        // A tap anywhere on the bar seeks to that point (absolute seconds).
        let seek_area = Rect::from_center_size(bar.center(), vec2(bar.width(), l.touch_px));
        let seek = widgets::hit(ui, seek_area, "seek-bar");
        if seek.clicked()
            && duration > 0
            && let Some(pos) = seek.interact_pointer_pos()
        {
            let frac = ((pos.x - bar.left()) / bar.width().max(1.0)).clamp(0.0, 1.0);
            let seconds = f64::from(frac) * duration as f64 / 1000.0;
            a.push(UiAction::Send(ShellCommand::Music(MusicCommand::Seek {
                to: SeekTo::Absolute { seconds },
            })));
        }
        let times_y = bar.bottom() + l.gap * 1.5;
        widgets::text(
            &painter,
            pos2(right.left(), times_y),
            Align2::LEFT_TOP,
            &format::duration_ms(position),
            l.body_text * 0.85,
            p.text_dim,
        );
        widgets::text(
            &painter,
            pos2(right.right(), times_y),
            Align2::RIGHT_TOP,
            &format::duration_ms(duration),
            l.body_text * 0.85,
            p.text_dim,
        );

        let playing = np.as_ref().is_some_and(|t| t.playing);
        let row_h = l.touch_px * 1.25;
        let transport_top = times_y + l.body_text * 2.0;
        let big = l.touch_px * 1.8;
        let small = l.touch_px * 1.25;
        let centre_x = right.center().x;
        let transport = [
            (
                IconKind::Previous,
                small,
                Look::Normal,
                Some(MusicCommand::Previous),
            ),
            (
                if playing {
                    IconKind::Pause
                } else {
                    IconKind::Play
                },
                big,
                Look::Primary,
                Some(if playing {
                    MusicCommand::Pause
                } else {
                    MusicCommand::Resume
                }),
            ),
            (
                IconKind::Next,
                small,
                Look::Normal,
                Some(MusicCommand::Next),
            ),
        ];
        let total: f32 = transport.iter().map(|t| t.1).sum::<f32>() + l.gap * 2.0;
        let mut x = centre_x - total / 2.0;
        for (icon, width, look, command) in transport {
            let rect =
                Rect::from_min_size(pos2(x, transport_top), vec2(width, row_h.max(width * 0.7)));
            if widgets::button(ui, rect, "", Some(icon), look, np.is_some(), p, l.body_text)
                && let Some(c) = command
            {
                a.push(UiAction::Send(ShellCommand::Music(c)));
            }
            x += width + l.gap;
        }

        let liked = np.as_ref().and_then(|t| t.liked).unwrap_or(false);
        let volume = np.as_ref().and_then(|t| t.volume_pct).map_or(50, i32::from);
        let secondary_top = transport_top + row_h.max(big * 0.7) + l.gap * 1.5;
        let w = (right.width() - l.gap * 3.0) / 4.0;
        let second = [
            (
                IconKind::Heart,
                if liked { Look::Selected } else { Look::Normal },
            ),
            (IconKind::Minus, Look::Normal),
            (IconKind::Plus, Look::Normal),
            (IconKind::Search, Look::Normal),
        ];
        for (i, (icon, look)) in second.iter().enumerate() {
            let rect = Rect::from_min_size(
                pos2(right.left() + (w + l.gap) * i as f32, secondary_top),
                vec2(w, small * 0.8),
            );
            if widgets::button(
                ui,
                rect,
                "",
                Some(*icon),
                *look,
                np.is_some() || i == 3,
                p,
                l.body_text,
            ) {
                match i {
                    0 => a.push(UiAction::Send(ShellCommand::Music(
                        MusicCommand::SetLiked { liked: !liked },
                    ))),
                    1 | 2 => {
                        let next = (volume + if i == 2 { VOLUME_STEP } else { -VOLUME_STEP })
                            .clamp(0, 100);
                        a.push(UiAction::Send(ShellCommand::Music(
                            MusicCommand::SetVolume {
                                percent: next as u8,
                            },
                        )));
                    }
                    _ => {
                        self.music_search = true;
                        self.music_query.clear();
                        self.list_offset = 0;
                        self.keyboard = crate::keyboard::Keyboard::new();
                        self.repeat.release();
                    }
                }
            }
        }
    }

    /// Spotify search over the whole content area: field and Close at the top, the
    /// results, and the full-width keyboard at the bottom.
    #[allow(clippy::too_many_arguments)]
    fn draw_music_search(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        right: Rect,
        now_ms: u64,
    ) {
        let painter = ui.painter().clone();
        let close_w = l.touch_px * 1.6;
        let field = Rect::from_min_size(
            right.left_top(),
            vec2(right.width() - close_w - l.gap, l.touch_px * 1.05),
        );
        let mut input = field;
        let query = self.music_query.clone();
        self.draw_mic(ui, l, p, &mut input, Target::Music, &query, now_ms);
        widgets::text_field(
            &painter,
            input,
            &self.music_query,
            "Find a song, album or playlist",
            p,
            l.body_text * 1.1,
            true,
        );
        let close = Rect::from_min_size(
            pos2(field.right() + l.gap, field.top()),
            vec2(close_w, field.height()),
        );
        if widgets::button(
            ui,
            close,
            "Close",
            None,
            Look::Ghost,
            true,
            p,
            l.body_text * 0.9,
        ) {
            self.music_search = false;
            self.repeat.release();
        }
        let keyboard = l.search(right).keyboard;
        let results = result_area(l, field.bottom(), keyboard);
        let items = self.state.music_results.clone();
        let (rows, pager) = results.split(l, items.len());
        let queue_w = l.touch_px * 1.1;
        let range = widgets::window(self.list_offset, items.len(), results.rows);
        for (slot, item) in items[range].iter().enumerate() {
            let mut rect = results.row(l, rows, slot);
            rect.max.x -= queue_w + l.gap;
            let detail = item.subtitle.clone();
            if row(
                ui,
                &painter,
                p,
                l,
                rect,
                &item.title,
                detail.as_deref(),
                slot,
            ) {
                a.push(UiAction::Send(ShellCommand::Music(MusicCommand::Play {
                    target: MusicTarget::Uri {
                        uri: item.uri.clone(),
                    },
                })));
                self.music_search = false;
            }
            // Adds the result to the queue without leaving the search.
            let queue = Rect::from_min_size(
                pos2(rect.right() + l.gap, rect.top()),
                vec2(queue_w, rect.height()),
            );
            if widgets::button_in(
                ui,
                queue,
                queue.expand2(vec2(0.0, l.gap / 2.0)),
                "",
                Some(IconKind::Plus),
                Look::Normal,
                true,
                p,
                l.body_text,
            ) {
                a.push(UiAction::Send(ShellCommand::Music(MusicCommand::Queue {
                    target: MusicTarget::Uri {
                        uri: item.uri.clone(),
                    },
                })));
            }
        }
        if let Some(pager) = pager {
            widgets::pager(
                ui,
                pager,
                &mut self.list_offset,
                items.len(),
                results.rows,
                p,
                l.body_text,
            );
        }

        let mut text = self.music_query.clone();
        let out = widgets::gated_keyboard(
            ui,
            keyboard,
            l,
            p,
            self.state.gates.keyboard_allowed,
            &mut self.keyboard,
            &mut self.repeat,
            &mut text,
            now_ms,
        );
        if out.edited {
            self.music_query = text.clone();
        }
        if out.submit && !self.music_query.trim().is_empty() {
            let request_id = self.request_id();
            let query = self.music_query.trim().to_owned();
            self.list_offset = 0;
            a.push(UiAction::Send(ShellCommand::Music(MusicCommand::Search {
                request_id,
                query,
            })));
        }
    }

    /// YouTube: transport for the open video, search, and results.
    pub(crate) fn draw_video(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let content = l.content_rect();
        let painter = ui.painter().clone();
        if !self.state.gates.video_allowed {
            draw_video_hidden(&painter, l, p);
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
                if widgets::button(
                    ui,
                    rect,
                    "",
                    Some(*icon),
                    Look::Normal,
                    true,
                    p,
                    l.body_text,
                ) {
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
            widgets::text(
                &painter,
                pos2(content.left(), y),
                Align2::LEFT_TOP,
                &widgets::fit_text(&painter, title, l.body_text * 0.9, content.width()),
                l.body_text * 0.9,
                p.text_dim,
            );
        }

        // The picture is an external window. This opens it, or brings it back over the
        // shell with playback untouched; the daemon tells the two apart.
        let (label, look) = if video.open {
            ("Show video", Look::Primary)
        } else {
            ("Open YouTube", Look::Normal)
        };
        if widgets::button(
            ui,
            g.show,
            label,
            Some(IconKind::Video),
            look,
            true,
            p,
            l.body_text * 0.9,
        ) {
            a.push(UiAction::Send(ShellCommand::Launch {
                app: AppId::YouTube,
            }));
        }
        widgets::text_field(
            &painter,
            g.field,
            &self.video_query,
            "Search YouTube",
            p,
            l.body_text * 1.1,
            true,
        );
        let items = self.state.video_results.clone();
        let (rows, pager) = g.results.split(l, items.len());
        let range = widgets::window(self.list_offset, items.len(), g.results.rows);
        for (slot, item) in items[range].iter().enumerate() {
            let rect = g.results.row(l, rows, slot);
            let detail = item.channel.clone();
            if row(
                ui,
                &painter,
                p,
                l,
                rect,
                &item.title,
                detail.as_deref(),
                slot,
            ) {
                a.push(UiAction::Send(ShellCommand::Video(VideoCommand::Play {
                    target: carlink_core::VideoTarget::Id {
                        id: item.id.clone(),
                    },
                })));
            }
        }
        if let Some(pager) = pager {
            widgets::pager(
                ui,
                pager,
                &mut self.list_offset,
                items.len(),
                g.results.rows,
                p,
                l.body_text,
            );
        }

        let mut text = self.video_query.clone();
        let out = widgets::gated_keyboard(
            ui,
            g.keyboard,
            l,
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

/// The notice shown instead of video while the motion gate is closed. It replaces
/// the YouTube controls, and it covers the external YouTube window when that is in
/// front (the shell then owns the centre and paints it opaque).
pub(crate) fn draw_video_hidden(painter: &egui::Painter, l: &Layout, p: &Palette) {
    let content = l.content_rect();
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
        let show = video_geometry(&l, l.content_rect(), true, true, false).show;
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
        let show = video_geometry(&l, l.content_rect(), false, false, false).show;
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
        let g = video_geometry(&l, l.content_rect(), false, false, true);
        assert!(
            count > g.results.rows,
            "{count} results, {} rows",
            g.results.rows
        );
        let (rows, pager) = g.results.split(&l, count);
        let pager = pager.expect("a pager");
        assert!(rows.right() < pager.left());
        // The right half is "next".
        let next = pos2(pager.right() - pager.width() * 0.2, pager.center().y);
        assert!(tap_video(&mut app, &l, next).is_empty());
        assert_eq!(app.list_offset, g.results.rows);
        // The last page is a full one, so its last row is the last result.
        let last = g.results.row(&l, rows, g.results.rows - 1);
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
            let content = l.content_rect();
            for (open, want) in [(true, true), (true, false), (false, true), (false, false)] {
                let g = video_geometry(&l, content, open, true, want);
                let what = format!("{w}x{h} touch {} open {open} want {want}", l.touch_px);
                assert!(g.field.bottom() <= g.keyboard.top(), "{what}");
                assert!(!g.field.intersects(g.show), "{what}");
                assert!(g.show.right() <= content.right() + 0.5, "{what}");
                assert!(g.show.height() >= l.touch_px, "{what}");
                if want {
                    assert!(g.results.rows >= 1, "{what}");
                    let last = g.results.row(&l, g.results.area, g.results.rows - 1);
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
        let g = video_geometry(&l, l.content_rect(), true, true, true);
        assert_eq!((g.controls, g.title_y), (None, None));
        // Room for everything: nothing is dropped.
        let l = Layout::new(1920, 720, 288, 12.0, None);
        let g = video_geometry(&l, l.content_rect(), true, true, true);
        assert!(g.controls.is_some() && g.title_y.is_some());
    }
}
