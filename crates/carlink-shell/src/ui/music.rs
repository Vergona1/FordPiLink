//! Spotify: what plays now, and the pages behind it (start page, artist, album,
//! playlist, search).
//!
//! The screen is dark by day too, with the cover of the music, blurred, drifting
//! behind it. Pages move under the finger and roll on when it is lifted.

use std::sync::Arc;

use egui::{Align2, Color32, CornerRadius, Mesh, Painter, Pos2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::MusicCommand;
use carlink_core::{
    MediaSource, MusicItem, MusicKind, MusicPage, MusicTarget, NowPlaying, SeekTo, ShellCommand,
    SignInState,
};

use crate::app::{ShellApp, UiAction};
use crate::background;
use crate::covers::{self, Cover};
use crate::dictation::Target;
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::{Layout, TAP_SLOP_FACTOR};
use crate::theme::{self, Palette};
use crate::ui::widgets::{self, Look};

/// Pages behind each other that Back goes through.
const DEPTH: usize = 12;
/// How long a page may take, ms.
const PAGE_MS: u64 = 15_000;
/// How long "Starting" stays when nothing starts, ms.
const STARTING_MS: u64 = 10_000;
/// A roll slower than this has ended, px/s.
const REST: f32 = 20.0;
/// How fast a roll slows down, per second.
const FRICTION: f32 = 3.2;

/// What the music screen shows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Spot {
    /// What plays now.
    Player,
    /// A page, by its URI.
    Page { uri: String, at: Scroll },
    /// The search: with the keyboard, or its results.
    Search { typing: bool, at: Scroll },
}

/// How far a page is moved.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Scroll {
    y: f32,
    /// The shelves, by their section.
    x: Vec<f32>,
}

impl Scroll {
    fn shelf(&mut self, section: usize) -> &mut f32 {
        if self.x.len() <= section {
            self.x.resize(section + 1, 0.0);
        }
        &mut self.x[section]
    }

    /// `None` is the page itself, else one of its shelves.
    fn of(&mut self, shelf: Option<usize>) -> &mut f32 {
        match shelf {
            Some(section) => self.shelf(section),
            None => &mut self.y,
        }
    }
}

/// A finger that moves something, or the roll after it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Motion {
    shelf: Option<usize>,
    /// Where the finger was last; `None` once it is lifted.
    finger: Option<Pos2>,
    /// px/s.
    speed: f32,
}

/// The music screen's own state.
#[derive(Debug, Default)]
pub(crate) struct MusicView {
    spots: Vec<Spot>,
    motion: Option<Motion>,
    last_ms: u64,
    /// Seconds the background has drifted.
    drift_s: f32,
    /// What was asked to play, since when, and what played before.
    starting: Option<(String, u64, Option<String>)>,
}

impl MusicView {
    /// What is shown.
    pub(crate) fn spot(&self) -> &Spot {
        self.spots.last().unwrap_or(&Spot::Player)
    }

    /// Forgets where it was: the screen is opened afresh.
    pub(crate) fn leave(&mut self) {
        *self = Self {
            drift_s: self.drift_s,
            ..Self::default()
        };
    }

    /// The search field has the keyboard.
    pub(crate) fn typing(&self) -> bool {
        matches!(self.spot(), Spot::Search { typing: true, .. })
    }

    /// Something rolls on by itself.
    pub(crate) fn rolling(&self) -> bool {
        self.motion.is_some_and(|m| m.finger.is_none())
    }

    /// Goes one step back; `false` at the first one.
    pub(crate) fn back(&mut self) -> bool {
        self.motion = None;
        if self.spots.len() > 1 {
            self.spots.pop();
            return true;
        }
        false
    }

    fn push(&mut self, spot: Spot) {
        self.motion = None;
        if self.spots.len() >= DEPTH {
            self.spots.remove(1);
        }
        self.spots.push(spot);
    }

    fn scroll(&mut self) -> Option<&mut Scroll> {
        match self.spots.last_mut()? {
            Spot::Page { at, .. } | Spot::Search { at, .. } => Some(at),
            Spot::Player => None,
        }
    }
}

/// The colours over a cover: Spotify's green on glass.
fn glass() -> Palette {
    let (green, on_green) = theme::app_colours(&carlink_core::AppId::Spotify);
    Palette {
        surface: Color32::from_white_alpha(30),
        surface_hi: Color32::from_white_alpha(62),
        text: Color32::WHITE,
        text_dim: Color32::from_rgb(196, 203, 206),
        accent: green,
        on_accent: on_green,
        ..Palette::DARK
    }
}

fn kind_word(kind: MusicKind) -> &'static str {
    match kind {
        MusicKind::Track => "Song",
        MusicKind::Album => "Album",
        MusicKind::Playlist => "Playlist",
        MusicKind::Artist => "Artist",
        MusicKind::Show => "Podcast",
        MusicKind::Episode => "Episode",
    }
}

/// Items that are listed below each other; anything else stands on a shelf.
fn is_row(item: &MusicItem) -> bool {
    matches!(item.kind, MusicKind::Track | MusicKind::Episode)
}

/// A button that is only its icon, with a disc under the finger.
#[allow(clippy::too_many_arguments)]
fn glyph(
    ui: &Ui,
    rect: Rect,
    icon: IconKind,
    share: f32,
    colour: Color32,
    enabled: bool,
    p: &Palette,
) -> bool {
    let response = widgets::hit(ui, rect, ("glyph", icon, rect.min.x as i32));
    if enabled && response.is_pointer_button_down_on() {
        let radius = rect.width().min(rect.height()) / 2.0;
        ui.painter()
            .circle_filled(rect.center(), radius, p.surface_hi);
    }
    let side = rect.width().min(rect.height()) * share;
    let colour = if enabled {
        colour
    } else {
        p.text_dim.gamma_multiply(0.45)
    };
    let place = Rect::from_center_size(rect.center(), vec2(side, side));
    icons::paint(ui.painter(), icon, place, colour);
    enabled && response.clicked()
}

/// Draws the cover, or something in its place.
fn paint_cover(
    painter: &Painter,
    cover: Option<&Cover>,
    kind: MusicKind,
    uri: &str,
    rect: Rect,
    p: &Palette,
) {
    let side = rect.width().min(rect.height());
    let radius = if kind == MusicKind::Artist {
        side / 2.0
    } else {
        (side * 0.05).clamp(4.0, 18.0)
    };
    let mark = Rect::from_center_size(rect.center(), rect.size() * 0.42);
    if uri == MusicPage::LIKED {
        let corner = CornerRadius::same(radius as u8);
        painter.rect_filled(rect, corner, Color32::from_rgb(0x4B, 0x3B, 0x8F));
        icons::paint(painter, IconKind::Heart, mark, Color32::WHITE);
    } else if let Some(cover) = cover {
        covers::paint(painter, &cover.sharp, rect, radius);
    } else {
        painter.rect_filled(rect, CornerRadius::same(radius as u8), p.surface);
        icons::paint(painter, IconKind::Music, mark, p.text_dim);
    }
}

fn play(target: MusicTarget) -> UiAction {
    UiAction::Send(ShellCommand::Music(MusicCommand::Play { target }))
}

fn uri_target(uri: &str) -> MusicTarget {
    MusicTarget::Uri {
        uri: uri.to_owned(),
    }
}

impl ShellApp {
    /// Starts with what plays, or else with the start page.
    fn start_music(&mut self) {
        if self.spotify_track().is_some() {
            self.music.push(Spot::Player);
        } else {
            self.open_music_page(MusicPage::HOME);
        }
    }

    /// Opens a page of the music screen by its URI.
    pub fn open_music_page(&mut self, uri: &str) {
        self.music.push(Spot::Page {
            uri: uri.to_owned(),
            at: Scroll::default(),
        });
        self.ask_music_page(uri);
    }

    /// Opens the search of the music screen.
    pub fn open_music_search(&mut self) {
        self.music_query.clear();
        self.state.music_results.clear();
        self.state.expected.music = None;
        self.keyboard = crate::keyboard::Keyboard::new();
        self.repeat.release();
        self.music.push(Spot::Search {
            typing: true,
            at: Scroll::default(),
        });
    }

    /// Asks for the visible page again, for a daemon that knows nothing of it.
    pub(crate) fn refresh_music(&mut self) {
        self.covers.ask_again();
        if let Spot::Page { uri, .. } = self.music.spot().clone() {
            self.ask_music_page(&uri);
        }
    }

    fn ask_music_page(&mut self, uri: &str) {
        let request_id = self.request_id();
        self.send(ShellCommand::Music(MusicCommand::Browse {
            request_id,
            uri: uri.to_owned(),
        }));
    }

    /// Asks the daemon for the pictures that were drawn as empty places.
    pub(crate) fn ask_covers(&mut self, now_ms: u64) {
        if !self.state.ready() {
            return;
        }
        for url in self.covers.due(now_ms) {
            self.send(ShellCommand::Music(MusicCommand::Picture { url }));
        }
    }

    /// The Spotify track that is loaded, if any.
    pub(crate) fn spotify_track(&self) -> Option<&NowPlaying> {
        self.state
            .now_playing
            .as_ref()
            .filter(|t| t.source == MediaSource::Spotify)
    }

    /// Notes that something was asked to play, and shows the player.
    fn show_starting(&mut self, title: &str, now_ms: u64) {
        let before = self.spotify_track().and_then(|t| t.uri.clone());
        self.music.starting = Some((title.to_owned(), now_ms, before));
        self.music.push(Spot::Player);
    }

    /// The music screen.
    pub(crate) fn draw_music(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        if self.music.spots.is_empty() {
            self.start_music();
        }
        let p = &glass();
        let dt = now_ms.saturating_sub(self.music.last_ms).min(250) as f32 / 1000.0;
        self.music.last_ms = now_ms;
        if self.music_drifts() {
            self.music.drift_s += dt;
        }
        let playing = self.spotify_track().and_then(|t| t.uri.clone());
        if self.music.starting.as_ref().is_some_and(|(_, since, was)| {
            *was != playing || now_ms.saturating_sub(*since) > STARTING_MS
        }) {
            self.music.starting = None;
        }
        self.draw_backdrop(ui, l, now_ms);
        match self.music.spot().clone() {
            Spot::Player => self.draw_player(ui, l, p, a, now_ms),
            Spot::Page { uri, .. } => self.draw_page(ui, l, p, a, &uri, now_ms, dt),
            Spot::Search { typing, .. } => self.draw_music_search(ui, l, p, a, typing, now_ms, dt),
        }
    }

    /// The picture that stands for the visible page.
    fn backdrop_url(&self) -> Option<String> {
        let playing = || self.spotify_track().and_then(|t| t.image_url.clone());
        match self.music.spot() {
            Spot::Page { uri, .. } => {
                let page = self.state.music_page(uri).and_then(|r| r.as_ref().ok());
                page.and_then(|page| page.image_url.clone())
                    .or_else(playing)
                    .or_else(|| {
                        let items = page?.sections.iter().flat_map(|s| &s.items);
                        items.into_iter().find_map(|i| i.image_url.clone())
                    })
            }
            _ => playing(),
        }
    }

    /// The cover, blurred and dark, slowly drifting; without one, the night colours.
    fn draw_backdrop(&mut self, ui: &Ui, l: &Layout, now_ms: u64) {
        let screen = l.screen();
        let area = Rect::from_min_max(
            pos2(screen.left() + l.dock_w, screen.top()),
            screen.right_bottom(),
        );
        let painter = ui.painter();
        let cover = self
            .backdrop_url()
            .and_then(|url| self.covers.get(&url, now_ms));
        let t = self.music.drift_s;
        if let Some(cover) = cover {
            let shift = vec2((t * 0.11).sin(), (t * 0.083).cos());
            let zoom = 1.45 + 0.12 * (t * 0.061).sin();
            let aspect = area.width() / area.height().max(1.0);
            let uv = covers::crop(&cover.soft, aspect, zoom, shift);
            painter.image(cover.soft.id(), area, uv, Color32::WHITE);
        } else {
            let (top, bottom) = (Palette::DARK.sky_top, Palette::DARK.sky_bottom);
            let mut sky = Mesh::default();
            let sway = 0.5 + 0.5 * (t * 0.12).sin();
            let right = bottom.lerp_to_gamma(top, sway * 0.7);
            let left = bottom.lerp_to_gamma(top, (1.0 - sway) * 0.7);
            sky.colored_vertex(area.left_top(), top);
            sky.colored_vertex(area.right_top(), top);
            sky.colored_vertex(area.right_bottom(), right);
            sky.colored_vertex(area.left_bottom(), left);
            sky.add_triangle(0, 1, 2);
            sky.add_triangle(0, 2, 3);
            painter.add(sky);
        }
    }

    /// What plays now, laid out as in CarPlay: the cover on the left, the words,
    /// the progress and the buttons beside it.
    fn draw_player(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let content = l.content_rect();
        let painter = ui.painter().clone();
        let track = self.spotify_track().cloned();
        let side = (content.height() * 0.94).min(content.width() * 0.37);
        let art = Rect::from_min_size(
            pos2(content.left(), content.center().y - side / 2.0),
            vec2(side, side),
        );
        let url = track.as_ref().and_then(|t| t.image_url.clone());
        let cover = url.and_then(|url| self.covers.get(&url, now_ms));
        paint_cover(&painter, cover.as_ref(), MusicKind::Track, "", art, p);

        let big = l.touch_px * 1.35;
        let small = l.touch_px;
        let title_h = l.title_text * 1.45;
        let bar_h = (l.gap * 0.8).max(6.0);
        let times_h = l.body_text * 1.5;
        let space = l.gap * 1.5;
        let block_h = title_h + small + space + bar_h + l.gap + times_h + big + space + small;
        let left = art.right() + l.touch_px * 0.55;
        let right = Rect::from_min_size(
            pos2(
                left,
                content.center().y - block_h.min(content.height()) / 2.0,
            ),
            vec2((content.right() - left).max(1.0), block_h),
        );
        let mut y = right.top();

        // The words. The artist and the album lead to their pages.
        let starting = self.music.starting.as_ref().map(|s| s.0.clone());
        let words = Rect::from_min_size(right.min, vec2(right.width(), title_h + small));
        match (&track, &starting) {
            (_, Some(title)) => {
                let text = widgets::fit_text(&painter, title, l.title_text, right.width());
                let at = pos2(right.left(), y + title_h / 2.0);
                widgets::text(
                    &painter,
                    at,
                    Align2::LEFT_CENTER,
                    &text,
                    l.title_text,
                    p.text,
                );
                let at = pos2(right.left(), y + title_h + small / 2.0);
                let size = l.body_text;
                widgets::text(
                    &painter,
                    at,
                    Align2::LEFT_CENTER,
                    "Starting…",
                    size,
                    p.text_dim,
                );
            }
            (Some(track), None) => {
                let text = widgets::fit_text(&painter, &track.title, l.title_text, right.width());
                let at = pos2(right.left(), y + title_h / 2.0);
                widgets::text(
                    &painter,
                    at,
                    Align2::LEFT_CENTER,
                    &text,
                    l.title_text,
                    p.text,
                );
                let track = track.clone();
                let mut x = right.left();
                for (name, uri) in [
                    (track.artist, track.artist_uri),
                    (track.album, track.album_uri),
                ] {
                    let Some(name) = name.filter(|n| !n.trim().is_empty()) else {
                        continue;
                    };
                    let room = (right.width() - l.gap) / 2.0;
                    x = self.draw_link(ui, l, p, pos2(x, y + title_h), room, &name, uri) + l.gap;
                }
            }
            (None, None) => widgets::paragraph(
                &painter,
                words,
                match self.state.spotify.web_api {
                    SignInState::SignedOut => {
                        "Nothing is playing. Open Spotify on your phone, tap the devices icon \
                         and choose this car, or sign in from Settings."
                    }
                    _ => {
                        "Nothing is playing. Pick something below, or open Spotify on your \
                         phone, tap the devices icon and choose this car."
                    }
                },
                l.body_text,
                p.text_dim,
            ),
        }
        y += title_h + small + space;

        // Progress. A tap anywhere near the bar goes there.
        let duration = track.as_ref().and_then(|t| t.duration_ms).unwrap_or(0);
        let position = self
            .state
            .now_position_ms(crate::app::unix_ms())
            .filter(|_| track.is_some())
            .unwrap_or(0);
        let bar = Rect::from_min_size(pos2(right.left(), y), vec2(right.width(), bar_h));
        let corner = CornerRadius::same((bar_h / 2.0) as u8);
        painter.rect_filled(bar, corner, p.surface_hi);
        if duration > 0 {
            let share = (position as f32 / duration as f32).clamp(0.0, 1.0);
            let done = Rect::from_min_size(bar.min, vec2(bar.width() * share, bar_h));
            painter.rect_filled(done, corner, p.text);
            painter.circle_filled(done.right_center(), bar_h * 1.1, p.text);
        }
        let near = Rect::from_center_size(bar.center(), vec2(bar.width(), l.touch_px));
        let seek = widgets::hit(ui, near, "seek-bar");
        if seek.clicked()
            && duration > 0
            && let Some(at) = seek.interact_pointer_pos()
        {
            let share = ((at.x - bar.left()) / bar.width()).clamp(0.0, 1.0);
            let seconds = f64::from(share) * duration as f64 / 1000.0;
            a.push(UiAction::Send(ShellCommand::Music(MusicCommand::Seek {
                to: SeekTo::Absolute { seconds },
            })));
        }
        y += bar_h + l.gap;
        let size = l.body_text * 0.85;
        for (x, align, ms) in [
            (right.left(), Align2::LEFT_TOP, position),
            (right.right(), Align2::RIGHT_TOP, duration),
        ] {
            let time = format::duration_ms(ms);
            widgets::text(&painter, pos2(x, y), align, &time, size, p.text_dim);
        }
        y += times_h;

        // The buttons.
        let loaded = track.is_some();
        let on = track.as_ref().is_some_and(|t| t.playing);
        let shuffle = track.as_ref().and_then(|t| t.shuffle);
        let liked = track.as_ref().and_then(|t| t.liked);
        let lit = |on: Option<bool>| if on == Some(true) { p.accent } else { p.text };
        let toggle = if on {
            (IconKind::Pause, MusicCommand::Pause)
        } else {
            (IconKind::Play, MusicCommand::Resume)
        };
        let step = right.width() / 5.0;
        let place = |i: f32, w: f32| {
            Rect::from_center_size(
                pos2(right.left() + step * (i + 0.5), y + big / 2.0),
                vec2(w.min(step - 1.0).max(small.min(step)), big),
            )
        };
        // On is told by a dot as well, not by the colour alone.
        for (i, on) in [(0.0, shuffle), (4.0, liked)] {
            if on == Some(true) {
                let at = place(i, big).center() + vec2(0.0, big * 0.36);
                painter.circle_filled(at, (l.gap * 0.35).max(3.0), p.accent);
            }
        }
        let mut sent = None;
        let set = MusicCommand::SetShuffle {
            on: shuffle != Some(true),
        };
        if glyph(
            ui,
            place(0.0, big),
            IconKind::Shuffle,
            0.44,
            lit(shuffle),
            loaded,
            p,
        ) {
            sent = Some(set);
        }
        if glyph(
            ui,
            place(1.0, big),
            IconKind::Previous,
            0.46,
            p.text,
            loaded,
            p,
        ) {
            sent = Some(MusicCommand::Previous);
        }
        let middle = place(2.0, big);
        let response = widgets::hit(ui, middle, "play");
        let fill = if !loaded {
            p.surface
        } else if response.is_pointer_button_down_on() {
            p.text
        } else {
            p.accent
        };
        painter.circle_filled(middle.center(), big / 2.0, fill);
        let mark = Rect::from_center_size(middle.center(), vec2(big, big) * 0.42);
        let ink = if loaded { p.on_accent } else { p.text_dim };
        icons::paint(&painter, toggle.0, mark, ink);
        if loaded && response.clicked() {
            sent = Some(toggle.1);
        }
        if glyph(ui, place(3.0, big), IconKind::Next, 0.46, p.text, loaded, p) {
            sent = Some(MusicCommand::Next);
        }
        if glyph(
            ui,
            place(4.0, big),
            IconKind::Heart,
            0.48,
            lit(liked),
            loaded,
            p,
        ) {
            sent = Some(MusicCommand::SetLiked {
                liked: liked != Some(true),
            });
        }
        if let Some(command) = sent {
            a.push(UiAction::Send(ShellCommand::Music(command)));
        }
        y += big + space;

        // Where to go from here.
        let artist = track.as_ref().and_then(|t| t.artist_uri.clone());
        let song = track.as_ref().and_then(|t| t.uri.clone());
        let (radio, seed) = match (artist, song) {
            (Some(uri), _) => ("Artist radio", Some(uri)),
            (None, Some(uri)) => ("Song radio", Some(uri)),
            (None, None) => ("Radio", None),
        };
        let w = (right.width() - l.gap * 2.0) / 3.0;
        for (i, (label, icon, enabled)) in [
            ("Browse", IconKind::App, true),
            (radio, IconKind::Radio, seed.is_some()),
            ("Search", IconKind::Search, true),
        ]
        .into_iter()
        .enumerate()
        {
            let at = pos2(right.left() + (w + l.gap) * i as f32, y);
            let rect = Rect::from_min_size(at, vec2(w, small));
            let size = l.body_text * 0.9;
            if !widgets::button(ui, rect, label, Some(icon), Look::Normal, enabled, p, size) {
                continue;
            }
            match (i, &seed) {
                (0, _) => self.open_music_page(MusicPage::HOME),
                (1, Some(uri)) => {
                    a.push(UiAction::Send(ShellCommand::Music(MusicCommand::Radio {
                        uri: uri.clone(),
                    })));
                    let before = song_of(self);
                    self.music.starting = Some((radio.to_owned(), now_ms, before));
                }
                _ => self.open_music_search(),
            }
        }
    }

    /// A name that leads to its page. Returns its right edge.
    #[allow(clippy::too_many_arguments)]
    fn draw_link(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        at: Pos2,
        room: f32,
        name: &str,
        uri: Option<String>,
    ) -> f32 {
        let painter = ui.painter();
        let size = l.body_text;
        let pad = if uri.is_some() { l.gap * 1.5 } else { 0.0 };
        let text = widgets::fit_text(painter, name, size, room - pad * 2.0);
        let words = widgets::width_of(painter, &text, size);
        let w = (words + pad * 2.0).clamp(l.touch_px.min(room), room);
        let rect = Rect::from_min_size(at, vec2(w, l.touch_px));
        if let Some(uri) = uri {
            let response = widgets::hit(ui, rect, ("link", at.x as i32));
            let fill = if response.is_pointer_button_down_on() {
                p.surface_hi
            } else {
                p.surface
            };
            let face = rect.shrink2(vec2(0.0, l.touch_px * 0.12));
            painter.rect_filled(face, CornerRadius::same((face.height() / 2.0) as u8), fill);
            let centre = rect.center();
            widgets::text(painter, centre, Align2::CENTER_CENTER, &text, size, p.text);
            if response.clicked() {
                self.open_music_page(&uri);
            }
        } else {
            let left = rect.left_center();
            widgets::text(painter, left, Align2::LEFT_CENTER, &text, size, p.text_dim);
        }
        rect.right()
    }

    /// The buttons along the top of a page. Returns where they begin.
    fn draw_page_bar(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        area: Rect,
        home: bool,
        now_ms: u64,
    ) -> f32 {
        let painter = ui.painter().clone();
        let mut right = area.right();
        let mut next = |w: f32| {
            let rect = Rect::from_min_size(pos2(right - w, area.top()), vec2(w, l.touch_px));
            right = rect.left() - l.gap;
            rect
        };
        // What plays, to get back to it.
        if let Some(track) = self.spotify_track().cloned() {
            let w = (area.width() * 0.42).min(l.touch_px * 5.0);
            let rect = next(w);
            let response = widgets::hit(ui, rect, "mini-player");
            let fill = if response.is_pointer_button_down_on() {
                p.surface_hi
            } else {
                p.surface
            };
            let corner = CornerRadius::same((l.touch_px * 0.2) as u8);
            painter.rect_filled(rect, corner, fill);
            let side = l.touch_px * 0.76;
            let inset = (l.touch_px - side) / 2.0;
            let art = Rect::from_min_size(rect.min + vec2(inset, inset), vec2(side, side));
            let url = track.image_url.clone().unwrap_or_default();
            let cover = self.covers.get(&url, now_ms);
            paint_cover(&painter, cover.as_ref(), MusicKind::Track, "", art, p);
            let x = art.right() + l.gap;
            let size = l.body_text * 0.85;
            let room = rect.right() - l.gap - x;
            let artist = track.artist.as_deref().unwrap_or_default();
            for (dy, text, size, colour) in [
                (-0.45, track.title.as_str(), size, p.text),
                (0.6, artist, size * 0.86, p.text_dim),
            ] {
                let text = widgets::fit_text(&painter, text, size, room);
                let at = pos2(x, rect.center().y + size * dy);
                widgets::text(&painter, at, Align2::LEFT_CENTER, &text, size, colour);
            }
            if response.clicked() {
                self.music.push(Spot::Player);
            }
        }
        let wide = l.touch_px * 1.1;
        let look = Look::Normal;
        let search = Some(IconKind::Search);
        if widgets::button(ui, next(wide), "", search, look, true, p, l.body_text) {
            self.open_music_search();
        }
        if !home {
            let icon = Some(IconKind::App);
            if widgets::button(ui, next(wide), "", icon, look, true, p, l.body_text) {
                self.open_music_page(MusicPage::HOME);
            }
        }
        right
    }

    /// The start page, an artist, an album or a playlist.
    #[allow(clippy::too_many_arguments)]
    fn draw_page(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        uri: &str,
        now_ms: u64,
        dt: f32,
    ) {
        let content = l.content_rect();
        let painter = ui.painter().clone();
        let page: Option<Result<Arc<MusicPage>, String>> = self.state.music_page(uri).cloned();
        let home = uri == MusicPage::HOME;
        let mut area = content;
        if let Some(Ok(page)) = &page
            && !home
        {
            let panel = Rect::from_min_size(
                content.min,
                vec2(
                    (content.height() * 0.62).min(content.width() * 0.28),
                    content.height(),
                ),
            );
            self.draw_page_panel(ui, l, p, a, page, panel, now_ms);
            area.min.x = panel.right() + l.touch_px * 0.45;
        }
        let bar_left = self.draw_page_bar(ui, l, p, area, home, now_ms);
        if home {
            let room = bar_left - area.left();
            let text = widgets::fit_text(&painter, "Spotify", l.title_text, room);
            let at = pos2(area.left(), area.top() + l.touch_px / 2.0);
            let size = l.title_text;
            widgets::text(&painter, at, Align2::LEFT_CENTER, &text, size, p.text);
        }
        let list = Rect::from_min_max(
            pos2(area.left(), area.top() + l.touch_px + l.gap),
            pos2(content.right(), l.screen().bottom()),
        );
        match page {
            Some(Ok(page)) if page.sections.is_empty() => {
                let text = "There is nothing here yet.";
                widgets::paragraph(&painter, list, text, l.body_text, p.text_dim);
            }
            Some(Ok(page)) => self.draw_sections(ui, l, p, a, &page, list, now_ms, dt),
            None if self.state.page_pending(uri, now_ms, PAGE_MS) => {
                let at = list.center();
                let size = l.body_text;
                widgets::text(
                    &painter,
                    at,
                    Align2::CENTER_CENTER,
                    "Loading…",
                    size,
                    p.text_dim,
                );
            }
            failed => {
                let why = match failed {
                    Some(Err(why)) => why,
                    _ => "Spotify did not answer.".to_owned(),
                };
                let text = Rect::from_min_size(
                    list.min + vec2(0.0, l.gap),
                    vec2(list.width(), l.body_text * 4.2),
                );
                widgets::paragraph(&painter, text, &why, l.body_text, p.text);
                let again = Rect::from_min_size(
                    pos2(list.left(), text.bottom() + l.gap),
                    vec2(l.touch_px * 3.2, l.touch_px),
                );
                let icon = Some(IconKind::Refresh);
                let look = Look::Primary;
                if widgets::button(ui, again, "Try again", icon, look, true, p, l.body_text) {
                    self.state.forget_music_page(uri);
                    self.ask_music_page(uri);
                }
            }
        }
    }

    /// The left side of a page: its picture, its name and what starts it.
    #[allow(clippy::too_many_arguments)]
    fn draw_page_panel(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        page: &MusicPage,
        panel: Rect,
        now_ms: u64,
    ) {
        let painter = ui.painter().clone();
        let artist = page.uri.starts_with("spotify:artist:");
        let words_h = l.title_text * 1.3 + l.body_text * 1.4;
        let buttons_h = l.touch_px * 2.0 + l.gap * 2.0;
        let side = panel
            .width()
            .min(panel.height() - words_h - buttons_h - l.gap)
            .max(1.0);
        let block = side + l.gap + words_h + buttons_h;
        let top = panel.top() + ((panel.height() - block) / 2.0).max(0.0);
        let art = Rect::from_min_size(pos2(panel.center().x - side / 2.0, top), vec2(side, side));
        let url = page.image_url.clone().unwrap_or_default();
        let cover = self.covers.get(&url, now_ms);
        let kind = if artist {
            MusicKind::Artist
        } else {
            MusicKind::Album
        };
        paint_cover(&painter, cover.as_ref(), kind, &page.uri, art, p);
        let mut y = art.bottom() + l.gap;
        let x = panel.center().x;
        let size = widgets::fit_size(&painter, &page.title, l.title_text, panel.width())
            .max(l.body_text * 1.1);
        let title = widgets::fit_text(&painter, &page.title, size, panel.width());
        let at = pos2(x, y + l.title_text * 0.65);
        widgets::text(&painter, at, Align2::CENTER_CENTER, &title, size, p.text);
        y += l.title_text * 1.3;
        if let Some(below) = &page.subtitle {
            let size = l.body_text * 0.88;
            let text = widgets::fit_text(&painter, below, size, panel.width());
            let at = pos2(x, y + l.body_text * 0.6);
            widgets::text(&painter, at, Align2::CENTER_CENTER, &text, size, p.text_dim);
        }
        y += l.body_text * 1.4 + l.gap;

        let row =
            |y: f32| Rect::from_min_size(pos2(panel.left(), y), vec2(panel.width(), l.touch_px));
        let start = page.play_uri.clone();
        let icon = Some(IconKind::Play);
        let look = Look::Primary;
        let size = l.body_text;
        if widgets::button(ui, row(y), "Play", icon, look, start.is_some(), p, size)
            && let Some(uri) = &start
        {
            a.push(play(uri_target(uri)));
            self.show_starting(&page.title, now_ms);
        }
        y += l.touch_px + l.gap;
        // The second row: shuffle, and the radio or the artist where there is one.
        let artist_uri = page.artist_uri.clone().filter(|u| *u != page.uri);
        let mut second = vec![(IconKind::Shuffle, "Shuffle", start.is_some())];
        if page.radio {
            second.push((IconKind::Radio, "Radio", true));
        }
        if artist_uri.is_some() {
            second.push((IconKind::Artist, "Artist", true));
        }
        let count = second.len() as f32;
        let w = (panel.width() - l.gap * (count - 1.0)) / count;
        // Words only where they can be read.
        let named = w > l.touch_px * 2.0;
        for (i, (icon, label, enabled)) in second.into_iter().enumerate() {
            let at = pos2(panel.left() + (w + l.gap) * i as f32, y);
            let rect = Rect::from_min_size(at, vec2(w, l.touch_px));
            let shown = if named { label } else { "" };
            let size = l.body_text * 0.85;
            let look = Look::Normal;
            if !widgets::button(ui, rect, shown, Some(icon), look, enabled, p, size) {
                continue;
            }
            match (icon, &start, &artist_uri) {
                (IconKind::Shuffle, Some(uri), _) => {
                    let on = MusicCommand::SetShuffle { on: true };
                    a.push(play(uri_target(uri)));
                    a.push(UiAction::Send(ShellCommand::Music(on)));
                    self.show_starting(&page.title, now_ms);
                }
                (IconKind::Radio, ..) => {
                    let uri = page.uri.clone();
                    let radio = MusicCommand::Radio { uri };
                    a.push(UiAction::Send(ShellCommand::Music(radio)));
                    self.show_starting(&format!("{} radio", page.title), now_ms);
                }
                (IconKind::Artist, _, Some(uri)) => self.open_music_page(uri),
                _ => {}
            }
        }
    }

    /// Moves the page under the finger, and lets it roll on.
    fn move_page(
        &mut self,
        ui: &Ui,
        l: &Layout,
        area: Rect,
        shelves: &[(usize, Rect, f32)],
        most_y: f32,
        dt: f32,
    ) {
        let covered = self.assistant_open || self.type_sheet.is_some() || self.setup.is_some();
        let (down, origin, at) = ui.input(|i| {
            let p = &i.pointer;
            (p.primary_down(), p.press_origin(), p.latest_pos())
        });
        let slop = self.tap_slop(l);
        let mut motion = self.music.motion;
        if let (true, false, Some(origin), Some(at)) = (down, covered, origin, at) {
            let moved = at - origin;
            match motion {
                Some(m) if m.finger.is_some() => {
                    let by = m.finger.map_or(egui::Vec2::ZERO, |f| f - at);
                    let along = if m.shelf.is_some() { by.x } else { by.y };
                    if let Some(scroll) = self.music.scroll() {
                        *scroll.of(m.shelf) += along;
                    }
                    let now = along / dt.max(0.004);
                    motion = Some(Motion {
                        finger: Some(at),
                        speed: m.speed * 0.6 + now * 0.4,
                        ..m
                    });
                }
                _ if area.contains(origin) => {
                    // A finger that comes down stops the roll.
                    motion = None;
                    let shelf = shelves.iter().find(|s| s.1.contains(origin)).map(|s| s.0);
                    let sideways = shelf.is_some() && moved.x.abs() > moved.y.abs();
                    if moved.length() > slop {
                        motion = Some(Motion {
                            shelf: shelf.filter(|_| sideways),
                            finger: Some(at),
                            speed: 0.0,
                        });
                    }
                }
                _ => {}
            }
        } else if let Some(m) = &mut motion {
            m.finger = None;
            let (shelf, by) = (m.shelf, m.speed * dt);
            m.speed *= (-FRICTION * dt).exp();
            if let Some(scroll) = self.music.scroll() {
                *scroll.of(shelf) += by;
            }
            if m.speed.abs() < REST {
                motion = None;
            }
        }
        self.music.motion = motion;
        if let Some(scroll) = self.music.scroll() {
            scroll.y = scroll.y.clamp(0.0, most_y.max(0.0));
            for (section, _, most) in shelves {
                let x = scroll.shelf(*section);
                *x = x.clamp(0.0, most.max(0.0));
            }
        }
        if motion.is_some() {
            ui.ctx().request_repaint();
        }
    }

    /// The songs and shelves of a page.
    #[allow(clippy::too_many_arguments)]
    fn draw_sections(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        page: &MusicPage,
        area: Rect,
        now_ms: u64,
        dt: f32,
    ) {
        let heading_h = l.body_text * 2.1;
        let card = (l.touch_px * 2.5).min(area.width() * 0.6);
        let shelf_h = card + l.body_text * 2.7;
        let card_step = card + l.gap * 2.0;
        let row_h = l.touch_px * 1.06;

        // Where everything is, from the top of the page.
        let mut tops = Vec::with_capacity(page.sections.len());
        let mut y = 0.0;
        for section in &page.sections {
            tops.push(y);
            if !section.title.is_empty() {
                y += heading_h;
            }
            y += if section.items.iter().all(is_row) {
                row_h * section.items.len() as f32
            } else {
                shelf_h
            };
            y += l.gap * 1.5;
        }
        let most_y = y + l.margin() - area.height();
        let was = self.music.scroll().map_or(0.0, |s| s.y);
        let shelves: Vec<(usize, Rect, f32)> = page
            .sections
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.items.iter().all(is_row))
            .map(|(i, s)| {
                let head = if s.title.is_empty() { 0.0 } else { heading_h };
                let at = pos2(area.left(), area.top() + tops[i] + head - was);
                let rect = Rect::from_min_size(at, vec2(area.width(), shelf_h));
                let most = card_step * s.items.len() as f32 - l.gap * 2.0 - area.width();
                (i, rect, most)
            })
            .collect();
        self.move_page(ui, l, area, &shelves, most_y, dt);
        let at = self.music.scroll().cloned().unwrap_or_default();

        // Covers slide out below the edge of the screen on the right.
        let clip = Rect::from_min_max(
            pos2(area.left() - l.gap, area.top()),
            pos2(l.screen().right(), area.bottom()),
        );
        let painter = ui.painter().with_clip_rect(clip);
        let playing = song_of(self);
        // Targets that are cut too short are left out: move the page to reach them.
        let reach = |rect: Rect| {
            let seen = rect.intersect(Rect::from_min_max(area.min, l.screen().max));
            (seen.width() >= l.touch_px && seen.height() >= l.touch_px).then_some(seen)
        };
        for (i, section) in page.sections.iter().enumerate() {
            let mut y = area.top() + tops[i] - at.y;
            if !section.title.is_empty() {
                if y + heading_h > area.top() && y < area.bottom() {
                    let size = l.body_text * 1.15;
                    let text = widgets::fit_text(&painter, &section.title, size, area.width());
                    let at = pos2(area.left(), y + heading_h * 0.5);
                    widgets::text(&painter, at, Align2::LEFT_CENTER, &text, size, p.text);
                }
                y += heading_h;
            }
            if section.items.iter().all(is_row) {
                for (n, item) in section.items.iter().enumerate() {
                    let rect = Rect::from_min_size(
                        pos2(area.left(), y + row_h * n as f32),
                        vec2(area.width(), row_h),
                    );
                    if rect.bottom() < area.top() || rect.top() > area.bottom() {
                        continue;
                    }
                    let on = playing.as_deref() == Some(item.uri.as_str());
                    self.draw_song(
                        ui,
                        l,
                        p,
                        a,
                        page,
                        item,
                        (i, n),
                        rect,
                        on,
                        &painter,
                        &reach,
                        now_ms,
                    );
                }
                continue;
            }
            if y + shelf_h < area.top() || y > area.bottom() {
                continue;
            }
            let shift = at.x.get(i).copied().unwrap_or(0.0);
            for (n, item) in section.items.iter().enumerate() {
                let left = area.left() + card_step * n as f32 - shift;
                let art = Rect::from_min_size(pos2(left, y), vec2(card, card));
                if art.right() < clip.left() || left > clip.right() {
                    continue;
                }
                let whole = Rect::from_min_size(art.min, vec2(card, shelf_h));
                let response = reach(whole).map(|seen| widgets::hit(ui, seen, ("card", i, n)));
                let url = item.image_url.clone().unwrap_or_default();
                let cover = self.covers.get(&url, now_ms);
                let pressed = response
                    .as_ref()
                    .is_some_and(egui::Response::is_pointer_button_down_on);
                let face = if pressed {
                    art.shrink(card * 0.02)
                } else {
                    art
                };
                paint_cover(&painter, cover.as_ref(), item.kind, &item.uri, face, p);
                let below = item
                    .subtitle
                    .as_deref()
                    .unwrap_or_else(|| kind_word(item.kind));
                for (dy, size, text, colour) in [
                    (0.85, 0.88, item.title.as_str(), p.text),
                    (1.95, 0.76, below, p.text_dim),
                ] {
                    let size = l.body_text * size;
                    let text = widgets::fit_text(&painter, text, size, card);
                    let at = pos2(left, art.bottom() + l.body_text * dy);
                    widgets::text(&painter, at, Align2::LEFT_CENTER, &text, size, colour);
                }
                if response.is_some_and(|r| r.clicked()) {
                    if is_row(item) {
                        a.push(play(uri_target(&item.uri)));
                        self.show_starting(&item.title, now_ms);
                    } else {
                        self.open_music_page(&item.uri);
                    }
                }
            }
        }
    }

    /// One song of a list, with a button that queues it.
    #[allow(clippy::too_many_arguments)]
    fn draw_song(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        page: &MusicPage,
        item: &MusicItem,
        salt: (usize, usize),
        rect: Rect,
        on: bool,
        painter: &Painter,
        reach: &dyn Fn(Rect) -> Option<Rect>,
        now_ms: u64,
    ) {
        let queue_w = l.touch_px * 1.1;
        let line = Rect::from_min_max(rect.min, pos2(rect.right() - queue_w, rect.bottom()));
        let queue = Rect::from_min_max(line.right_top(), rect.max);
        let tapped = reach(line).map(|seen| widgets::hit(ui, seen, ("song", salt)));
        let queued = reach(queue).map(|seen| widgets::hit(ui, seen, ("queue", salt)));
        let corner = CornerRadius::same((l.touch_px * 0.16) as u8);
        if tapped
            .as_ref()
            .is_some_and(egui::Response::is_pointer_button_down_on)
        {
            painter.rect_filled(line, corner, p.surface_hi);
        }
        if queued
            .as_ref()
            .is_some_and(egui::Response::is_pointer_button_down_on)
        {
            painter.rect_filled(queue, corner, p.surface_hi);
        }
        let mut x = line.left();
        // On an album every song has the same picture, which is beside the list.
        let album = page.uri.starts_with("spotify:album:");
        if album {
            let number = (salt.1 + 1).to_string();
            let at = pos2(x + l.touch_px * 0.3, line.center().y);
            let size = l.body_text * 0.85;
            let align = Align2::CENTER_CENTER;
            widgets::text(painter, at, align, &number, size, p.text_dim);
            x += l.touch_px * 0.7;
        } else {
            let side = line.height() * 0.8;
            let at = pos2(x, line.center().y - side / 2.0);
            let art = Rect::from_min_size(at, vec2(side, side));
            let url = item.image_url.clone().unwrap_or_default();
            let cover = self.covers.get(&url, now_ms);
            paint_cover(painter, cover.as_ref(), item.kind, &item.uri, art, p);
            x = art.right() + l.gap * 1.3;
        }
        let small = l.body_text * 0.8;
        let mut room = line.right() - l.gap - x;
        if let Some(ms) = item.duration_ms {
            let time = format::duration_ms(ms);
            let at = pos2(line.right() - l.gap, line.center().y);
            widgets::text(painter, at, Align2::RIGHT_CENTER, &time, small, p.text_dim);
            room -= l.body_text * 3.0;
        }
        let ink = if on { p.accent } else { p.text };
        let middle = line.center().y;
        let title = widgets::fit_text(painter, &item.title, l.body_text, room);
        if let Some(by) = &item.subtitle {
            let at = pos2(x, middle - l.body_text * 0.52);
            widgets::text(painter, at, Align2::LEFT_CENTER, &title, l.body_text, ink);
            let by = widgets::fit_text(painter, by, small, room);
            let at = pos2(x, middle + l.body_text * 0.62);
            widgets::text(painter, at, Align2::LEFT_CENTER, &by, small, p.text_dim);
        } else {
            let at = pos2(x, middle);
            widgets::text(painter, at, Align2::LEFT_CENTER, &title, l.body_text, ink);
        }
        let mark = Rect::from_center_size(queue.center(), vec2(1.0, 1.0) * l.touch_px * 0.34);
        icons::paint(painter, IconKind::Plus, mark, p.text_dim);

        if queued.is_some_and(|r| r.clicked()) {
            let target = uri_target(&item.uri);
            let queue = MusicCommand::Queue { target };
            a.push(UiAction::Send(ShellCommand::Music(queue)));
        } else if tapped.is_some_and(|r| r.clicked()) {
            // The rest of the list follows the song.
            let target = match &page.play_uri {
                Some(context) => MusicTarget::InContext {
                    context: context.clone(),
                    uri: item.uri.clone(),
                },
                None => uri_target(&item.uri),
            };
            a.push(play(target));
            self.show_starting(&item.title, now_ms);
        }
    }

    /// The search: a field with the keyboard, then the results on the whole screen.
    #[allow(clippy::too_many_arguments)]
    fn draw_music_search(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        typing: bool,
        now_ms: u64,
        dt: f32,
    ) {
        let content = l.content_rect();
        let painter = ui.painter().clone();
        let field = Rect::from_min_size(content.min, vec2(content.width(), l.touch_px * 1.05));
        let mut input = field;
        let query = self.music_query.clone();
        self.draw_mic(ui, l, p, &mut input, Target::Music, &query, now_ms);
        let hint = "Songs, artists, albums and playlists";
        let size = l.body_text * 1.1;
        let shown = &self.music_query;
        widgets::text_field(&painter, input, shown, hint, p, size, typing);
        if !typing && widgets::hit(ui, input, "music-field").clicked() {
            self.set_typing(true);
        }

        let keyboard = l.search(content).keyboard;
        let bottom = if typing {
            keyboard.top() - l.gap
        } else {
            l.screen().bottom()
        };
        let list = Rect::from_min_max(
            pos2(content.left(), field.bottom() + l.gap),
            pos2(content.right(), bottom),
        );
        let results = self.state.music_results.clone();
        if !results.is_empty() && list.height() > l.touch_px {
            let page = results_page(results);
            self.draw_sections(ui, l, p, a, &page, list, now_ms, dt);
        } else if !typing {
            let text = if self.state.expected.music.is_some() {
                "Searching…"
            } else {
                "Nothing found. Try other words."
            };
            let at = list.center();
            let size = l.body_text;
            widgets::text(&painter, at, Align2::CENTER_CENTER, text, size, p.text_dim);
        }
        if !typing {
            return;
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
            self.music_query = text;
        }
        let query = self.music_query.trim().to_owned();
        if out.submit && !query.is_empty() {
            let request_id = self.request_id();
            self.state.music_results.clear();
            a.push(UiAction::Send(ShellCommand::Music(MusicCommand::Search {
                request_id,
                query,
            })));
            self.set_typing(false);
        }
    }

    fn set_typing(&mut self, on: bool) {
        self.repeat.release();
        self.music.motion = None;
        if let Some(Spot::Search { typing, at }) = self.music.spots.last_mut() {
            *typing = on;
            *at = Scroll::default();
        }
    }

    fn tap_slop(&self, l: &Layout) -> f32 {
        self.tap_slop_px.unwrap_or(l.touch_px * TAP_SLOP_FACTOR)
    }

    /// The background moves, as the owner chose for the landscape.
    fn music_drifts(&self) -> bool {
        let look = self.look();
        look.moving_background && !look.reduce_motion
    }

    /// Whether the music screen needs the next picture soon, and how soon, ms.
    pub(crate) fn music_repaint_ms(&self) -> Option<u64> {
        if self.music.rolling() {
            Some(16)
        } else {
            self.music_drifts().then_some(background::FRAME_MS)
        }
    }
}

fn song_of(app: &ShellApp) -> Option<String> {
    app.spotify_track().and_then(|t| t.uri.clone())
}

/// Search results as a page: the songs first, then a shelf for each other kind.
fn results_page(items: Vec<MusicItem>) -> MusicPage {
    let mut sections: Vec<carlink_core::MusicSection> = Vec::new();
    for (title, kinds) in [
        ("Artists", &[MusicKind::Artist][..]),
        ("Songs", &[MusicKind::Track, MusicKind::Episode]),
        ("Albums", &[MusicKind::Album]),
        ("Playlists", &[MusicKind::Playlist]),
        ("Podcasts", &[MusicKind::Show]),
    ] {
        let found: Vec<MusicItem> = items
            .iter()
            .filter(|i| kinds.contains(&i.kind))
            .cloned()
            .collect();
        if !found.is_empty() {
            sections.push(carlink_core::MusicSection {
                title: title.into(),
                items: found,
            });
        }
    }
    // The kind of the best match comes first.
    if let Some(best) = items.first() {
        sections.sort_by_key(|s| s.items.first().is_none_or(|i| i.uri != best.uri));
    }
    MusicPage {
        sections,
        ..MusicPage::default()
    }
}
