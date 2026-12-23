//! Now playing (Spotify) and the YouTube controls.

use egui::{Align2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::{MusicCommand, VideoCommand};
use carlink_core::{MusicTarget, SeekTo, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::theme::Palette;
use crate::ui::search::row;
use crate::ui::widgets::{self, Look};

/// Step for the volume buttons, percent.
const VOLUME_STEP: i32 = 10;
/// Seek step for the video buttons, seconds.
const SEEK_STEP_S: f64 = 10.0;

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
                    &widgets::truncate(&track.title, 26),
                    l.title_text * 0.8,
                    p.text,
                );
                y += l.title_text;
                let artist = track.artist.clone().unwrap_or_default();
                widgets::text(
                    &painter,
                    pos2(left.left(), y),
                    Align2::LEFT_TOP,
                    &widgets::truncate(&artist, 30),
                    l.body_text,
                    p.text_dim,
                );
                y += l.body_text * 1.4;
                let album = track.album.clone().unwrap_or_default();
                widgets::text(
                    &painter,
                    pos2(left.left(), y),
                    Align2::LEFT_TOP,
                    &widgets::truncate(&album, 30),
                    l.body_text * 0.85,
                    p.text_dim,
                );
            }
            None => widgets::paragraph(
                &painter,
                Rect::from_min_size(pos2(left.left(), y), vec2(left.width(), left.bottom() - y)),
                "Nothing is playing. Use Search to find music.",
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
        let seek_area = Rect::from_min_max(
            pos2(bar.left(), bar.top() - l.gap),
            pos2(bar.right(), bar.bottom() + l.gap),
        );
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
        widgets::text_field(
            &painter,
            field,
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
        let results_top = field.bottom() + l.gap;
        let results_h = (keyboard.top() - l.gap - results_top).max(0.0);
        let row_h = l.touch_px * 0.9;
        let capacity = (results_h / row_h).floor() as usize;
        let items = self.state.music_results.clone();
        let queue_w = l.touch_px * 1.1;
        for (slot, item) in items.iter().take(capacity).enumerate() {
            let rect = Rect::from_min_size(
                pos2(right.left(), results_top + row_h * slot as f32),
                vec2(right.width() - queue_w - l.gap, row_h - l.gap),
            );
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
            if widgets::button(
                ui,
                queue,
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
        let mut y = content.top();
        let video = self.state.video.clone();
        if video.open {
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
            let w = (content.width() - l.gap * (count - 1.0)) / count;
            let h = l.touch_px * 0.9;
            for (i, (icon, label)) in controls.iter().enumerate() {
                let rect = Rect::from_min_size(
                    pos2(content.left() + (w + l.gap) * i as f32, y),
                    vec2(w, h),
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
            y += h + l.gap;
            if let Some(title) = &video.title {
                widgets::text(
                    &painter,
                    pos2(content.left(), y),
                    Align2::LEFT_TOP,
                    &widgets::truncate(title, 60),
                    l.body_text * 0.9,
                    p.text_dim,
                );
                y += l.body_text * 1.5;
            }
        }

        let field = Rect::from_min_size(
            pos2(content.left(), y),
            vec2(content.width(), l.touch_px * 1.05),
        );
        widgets::text_field(
            &painter,
            field,
            &self.video_query,
            "Search YouTube",
            p,
            l.body_text * 1.1,
            true,
        );
        let keyboard = Rect::from_min_max(
            pos2(content.left(), content.bottom() - l.touch_px * 4.0),
            content.right_bottom(),
        );
        let results_top = field.bottom() + l.gap;
        let row_h = l.touch_px * 0.9;
        let capacity = ((keyboard.top() - l.gap - results_top) / row_h)
            .floor()
            .max(0.0) as usize;
        let items = self.state.video_results.clone();
        for (slot, item) in items.iter().take(capacity).enumerate() {
            let rect = Rect::from_min_size(
                pos2(content.left(), results_top + row_h * slot as f32),
                vec2(content.width(), row_h - l.gap),
            );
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

        let mut text = self.video_query.clone();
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
            self.video_query = text.clone();
        }
        if out.submit && !self.video_query.trim().is_empty() {
            let request_id = self.request_id();
            let query = self.video_query.trim().to_owned();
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
