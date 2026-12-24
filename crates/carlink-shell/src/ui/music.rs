//! Spotify: what plays now, and the pages behind it (start page, artist, album,
//! playlist, search).
//!
//! It looks like the app people know from their phone: near-black pages with bold
//! names, coloured from above by the cover, and a player in the colour of the
//! song. The colour drifts slowly. Pages move under the finger and roll on when it
//! is lifted.

use std::sync::Arc;

use egui::{Align2, Color32, CornerRadius, Mesh, Painter, Pos2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::MusicCommand;
use carlink_core::{
    MediaSource, MusicItem, MusicKind, MusicPage, MusicTarget, NowPlaying, RepeatMode, SeekTo,
    ShellCommand,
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
/// How long the player stays when nothing is loaded any more, ms.
const EMPTY_MS: u64 = 4_000;
/// The ground of every page.
const GROUND: Color32 = Color32::from_rgb(18, 18, 18);
/// A box on that ground.
const BOX: Color32 = Color32::from_rgb(42, 42, 42);
/// The colour of the liked songs.
const LIKED_TINT: Color32 = Color32::from_rgb(70, 72, 214);
/// The colour while there is no cover.
const NO_TINT: Color32 = Color32::from_rgb(38, 66, 74);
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
    /// The colour from above, on its way to that of the visible cover.
    tint: Option<[f32; 3]>,
    /// Since when nothing is loaded.
    empty_since: Option<u64>,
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
            tint: self.tint,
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

/// The colours on a cover's colour and on the dark ground: green and white.
fn glass() -> Palette {
    let (green, on_green) = theme::app_colours(&carlink_core::AppId::Spotify);
    Palette {
        surface: Color32::from_white_alpha(30),
        surface_hi: Color32::from_white_alpha(56),
        text: Color32::WHITE,
        text_dim: Color32::from_rgb(200, 204, 206),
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
        // Violet above, pale blue below on the right.
        let (dark, light) = (
            Color32::from_rgb(0x4A, 0x24, 0xE0),
            Color32::from_rgb(0xA6, 0xCB, 0xDC),
        );
        let inner = rect.shrink(radius);
        let mut mesh = Mesh::default();
        let mut corner = |at: Pos2| {
            let far = (at - rect.min) / rect.size();
            mesh.colored_vertex(at, mixed(dark, light, (far.x + far.y) / 2.0));
        };
        corner(rect.center());
        for (i, at) in [
            inner.right_bottom(),
            inner.left_bottom(),
            inner.left_top(),
            inner.right_top(),
        ]
        .into_iter()
        .enumerate()
        {
            for step in 0..=6 {
                let turn = (i as f32 + step as f32 / 6.0) * std::f32::consts::FRAC_PI_2;
                corner(at + vec2(turn.cos(), turn.sin()) * radius);
            }
        }
        for i in 1..=28 {
            mesh.add_triangle(0, i, i % 28 + 1);
        }
        painter.add(mesh);
        icons::paint(painter, IconKind::Heart, mark, Color32::WHITE);
    } else if let Some(cover) = cover {
        covers::paint(painter, &cover.sharp, rect, radius);
    } else {
        painter.rect_filled(rect, CornerRadius::same(radius as u8), p.surface);
        icons::paint(painter, IconKind::Music, mark, p.text_dim);
    }
}

/// Stands for the cover of a song that the phone plays.
fn paint_phone(painter: &Painter, rect: Rect, p: &Palette) {
    let corner = (rect.width() * 0.05).clamp(4.0, 18.0) as u8;
    painter.rect_filled(rect, CornerRadius::same(corner), p.surface_hi);
    let mark = Rect::from_center_size(rect.center(), rect.size() * 0.42);
    icons::paint(painter, IconKind::Smartphone, mark, p.text);
}

/// A tick on green when the song is liked, else a plus in a ring.
fn paint_liked(painter: &Painter, centre: Pos2, side: f32, liked: bool, p: &Palette) {
    let mark = Rect::from_center_size(centre, vec2(side, side) * 0.62);
    if liked {
        painter.circle_filled(centre, side / 2.0, p.accent);
        icons::paint(painter, IconKind::Check, mark, Color32::BLACK);
    } else {
        let ring = egui::Stroke::new((side * 0.07).max(1.5), p.text_dim);
        painter.circle_stroke(centre, side / 2.0 - ring.width / 2.0, ring);
        icons::paint(painter, IconKind::Plus, mark, p.text_dim);
    }
}

fn lerp(from: [f32; 3], to: [f32; 3], by: f32) -> [f32; 3] {
    std::array::from_fn(|i| from[i] + (to[i] - from[i]) * by)
}

fn mixed(a: Color32, b: Color32, by: f32) -> Color32 {
    let part = |c: Color32| [c.r(), c.g(), c.b()].map(f32::from);
    let [r, g, b] = lerp(part(a), part(b), by.clamp(0.0, 1.0)).map(|v| v as u8);
    Color32::from_rgb(r, g, b)
}

fn send(command: MusicCommand) -> UiAction {
    UiAction::Send(ShellCommand::Music(command))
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
        if self.song().is_some() {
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

    /// The song that is loaded in Spotify or on the phone, if any.
    pub(crate) fn song(&self) -> Option<&NowPlaying> {
        self.state
            .now_playing
            .as_ref()
            .filter(|t| t.source != MediaSource::YouTube)
    }

    /// Notes that something was asked to play, and shows the player.
    fn show_starting(&mut self, title: &str, now_ms: u64) {
        let before = self.song().and_then(|t| t.uri.clone());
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
        let playing = self.song().and_then(|t| t.uri.clone());
        if self.music.starting.as_ref().is_some_and(|(_, since, was)| {
            *was != playing || now_ms.saturating_sub(*since) > STARTING_MS
        }) {
            self.music.starting = None;
        }
        let idle = self.song().is_none() && self.music.starting.is_none();
        if idle && *self.music.spot() == Spot::Player {
            let since = *self.music.empty_since.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) > EMPTY_MS {
                self.music.empty_since = None;
                if !self.music.back() {
                    self.music.spots.clear();
                    self.open_music_page(MusicPage::HOME);
                }
            }
        } else {
            self.music.empty_since = None;
        }
        self.draw_backdrop(ui, l, now_ms, dt);
        match self.music.spot().clone() {
            Spot::Player => self.draw_player(ui, l, p, a, now_ms),
            Spot::Page { uri, .. } => self.draw_page(ui, l, p, a, &uri, now_ms, dt),
            Spot::Search { typing, .. } => self.draw_music_search(ui, l, p, a, typing, now_ms, dt),
        }
    }

    /// The colour of the visible page: that of its cover, or of the song.
    fn wanted_tint(&mut self, now_ms: u64) -> Color32 {
        let playing = self.song().and_then(|t| t.image_url.clone());
        let url = match self.music.spot() {
            Spot::Page { uri, .. } if uri == MusicPage::LIKED => return LIKED_TINT,
            Spot::Page { uri, .. } => {
                let page = self.state.music_page(uri).and_then(|r| r.as_ref().ok());
                page.and_then(|page| page.image_url.clone()).or(playing)
            }
            _ => playing,
        };
        let cover = url.and_then(|url| self.covers.get(&url, now_ms));
        cover.map_or(NO_TINT, |cover| cover.tint)
    }

    /// The colour of the cover from above, swaying slowly from side to side. The
    /// player is filled with it, and with the blurred cover itself; a page is
    /// near-black below.
    fn draw_backdrop(&mut self, ui: &Ui, l: &Layout, now_ms: u64, dt: f32) {
        let screen = l.screen();
        let area = Rect::from_min_max(
            pos2(screen.left() + l.dock_w, screen.top()),
            screen.right_bottom(),
        );
        let painter = ui.painter();
        let wanted = self.wanted_tint(now_ms);
        let wanted = [wanted.r(), wanted.g(), wanted.b()].map(f32::from);
        let was = self.music.tint.unwrap_or(wanted);
        let now = lerp(was, wanted, (dt * 3.0).min(1.0));
        self.music.tint = Some(now);
        let [r, g, b] = now.map(|v| v as u8);
        let tint = Color32::from_rgb(r, g, b);
        let t = self.music.drift_s;
        let sway = 0.5 + 0.5 * (t * 0.21).sin();

        let player = *self.music.spot() == Spot::Player;
        let shallow = match self.music.spot() {
            // The start page and the search are nobody's own colour.
            Spot::Page { uri, .. } => uri == MusicPage::HOME || uri == MusicPage::LIBRARY,
            _ => !player,
        };
        let (top, end, depth) = if player {
            (1.0, 0.3, 1.0)
        } else if shallow {
            (0.42, 0.0, 0.42)
        } else {
            (0.95, 0.0, 0.62)
        };
        painter.rect_filled(area, 0.0, GROUND);
        let shade = |by: f32| mixed(GROUND, tint, by);
        let bend = area.left() + area.width() * (0.25 + 0.5 * sway);
        let low = area.top() + area.height() * depth;
        let mut mesh = Mesh::default();
        for (x, light) in [
            (area.left(), 1.0 - 0.28 * sway),
            (bend, 1.0),
            (area.right(), 0.72 + 0.28 * sway),
        ] {
            mesh.colored_vertex(pos2(x, area.top()), shade(top * light));
            mesh.colored_vertex(pos2(x, low), shade(end * light));
        }
        for i in [0, 2] {
            mesh.add_triangle(i, i + 1, i + 2);
            mesh.add_triangle(i + 1, i + 2, i + 3);
        }
        painter.add(mesh);
        if player
            && let Some(url) = self.song().and_then(|t| t.image_url.clone())
            && let Some(cover) = self.covers.get(&url, now_ms)
        {
            let shift = vec2((t * 0.11).sin(), (t * 0.083).cos());
            let zoom = 1.45 + 0.12 * (t * 0.061).sin();
            let aspect = area.width() / area.height().max(1.0);
            let uv = covers::crop(&cover.soft, aspect, zoom, shift);
            painter.image(cover.soft.id(), area, uv, Color32::from_white_alpha(96));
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
        let track = self.song().cloned();
        // The phone offers fewer buttons, and no pictures.
        let phone = track
            .as_ref()
            .is_some_and(|t| t.source == MediaSource::Phone);
        let side = (content.height() * 0.94).min(content.width() * 0.37);
        let art = Rect::from_min_size(
            pos2(content.left(), content.center().y - side / 2.0),
            vec2(side, side),
        );
        let url = track.as_ref().and_then(|t| t.image_url.clone());
        let cover = url.and_then(|url| self.covers.get(&url, now_ms));
        // A soft shadow lifts the cover off its own colour.
        for i in 1..=4 {
            let grown = art.expand(l.gap * 0.35 * i as f32);
            let corner = CornerRadius::same((l.gap * i as f32 * 0.6 + 6.0) as u8);
            painter.rect_filled(grown, corner, Color32::from_black_alpha(18));
        }
        if phone {
            paint_phone(&painter, art, p);
        } else {
            paint_cover(&painter, cover.as_ref(), MusicKind::Track, "", art, p);
        }

        let big = l.touch_px * 1.35;
        let small = l.touch_px;
        let title_size = l.title_text * 1.12;
        let title_h = title_size * 1.35;
        let bar_h = (l.gap * 0.6).max(5.0);
        let times_h = l.body_text * 1.5;
        let space = l.gap * 1.2;
        let below = title_h + small + space + bar_h + l.gap + times_h + big + space + small;
        let headed = below + small <= content.height();
        let block_h = if headed { below + small } else { below };
        let left = art.right() + l.touch_px * 0.55;
        let top = content.center().y - block_h.min(content.height()) / 2.0;
        let right = Rect::from_min_size(
            pos2(left, top),
            vec2((content.right() - left).max(1.0), block_h),
        );
        let mut y = right.top();
        let loaded = track.is_some();
        let liked = track.as_ref().and_then(|t| t.liked) == Some(true);

        // The list it plays from, or else its album.
        if headed {
            if phone {
                let at = pos2(right.left(), y + small / 2.0);
                let size = l.body_text * 0.95;
                let text = "From your phone";
                widgets::text(&painter, at, Align2::LEFT_CENTER, text, size, p.text_dim);
            } else if let Some(track) = &track {
                let list = track.context_title.clone().zip(track.context_uri.clone());
                let from = list.or_else(|| track.album.clone().zip(track.album_uri.clone()));
                if let Some((name, uri)) = from {
                    let at = pos2(right.left(), y);
                    let size = l.body_text * 0.95;
                    self.draw_link(ui, l, p, at, right.width(), &name, Some(uri), size, true);
                }
            }
            y += small;
        }

        // The words, and the tick of a liked song beside them.
        let starting = self.music.starting.as_ref().map(|s| s.0.clone());
        let words_w = right.width() - small - l.gap;
        let title_at = pos2(right.left(), y + title_h / 2.0);
        let below_at = pos2(right.left(), y + title_h);
        let middle = Align2::LEFT_CENTER;
        match (&track, &starting) {
            (_, Some(title)) => {
                widgets::bold(
                    &painter, title_at, middle, title, title_size, p.text, words_w,
                );
                let at = below_at + vec2(0.0, small * 0.4);
                widgets::text(&painter, at, middle, "Starting…", l.body_text, p.text_dim);
            }
            (Some(track), None) => {
                let title = &track.title;
                // A long title gets a little smaller before it is cut.
                let whole = widgets::width_bold(&painter, title, title_size).max(1.0);
                let title_size = title_size * (words_w / whole * 0.98).clamp(0.72, 1.0);
                widgets::bold(
                    &painter, title_at, middle, title, title_size, p.text, words_w,
                );
                if let Some(name) = track.artist.clone().filter(|n| !n.trim().is_empty()) {
                    let uri = track.artist_uri.clone();
                    let size = l.body_text * 1.05;
                    self.draw_link(ui, l, p, below_at, words_w, &name, uri, size, false);
                }
            }
            (None, None) => {
                let title = "Nothing is playing";
                widgets::bold(
                    &painter, title_at, middle, title, title_size, p.text, words_w,
                );
            }
        }
        let like = Rect::from_min_size(
            pos2(right.right() - small, y + (title_h + small - small) / 2.0),
            vec2(small, small),
        );
        if loaded && !phone {
            paint_liked(&painter, like.center(), small * 0.46, liked, p);
            if widgets::hit(ui, like, "like").clicked() {
                a.push(send(MusicCommand::SetLiked { liked: !liked }));
            }
        }
        y += title_h + small + space;

        // Progress. A tap anywhere near the bar goes there.
        let duration = track.as_ref().and_then(|t| t.duration_ms).unwrap_or(0);
        let position = self
            .state
            .now_position_ms(crate::app::unix_ms())
            .filter(|_| loaded)
            .unwrap_or(0)
            .min(duration.max(1));
        let bar = Rect::from_min_size(pos2(right.left(), y), vec2(right.width(), bar_h));
        let corner = CornerRadius::same((bar_h / 2.0) as u8);
        painter.rect_filled(bar, corner, p.surface_hi);
        if duration > 0 {
            let share = (position as f32 / duration as f32).clamp(0.0, 1.0);
            let done = Rect::from_min_size(bar.min, vec2(bar.width() * share, bar_h));
            painter.rect_filled(done, corner, p.text);
            if !phone {
                painter.circle_filled(done.right_center(), bar_h * 1.4, p.text);
            }
        }
        let near = Rect::from_center_size(bar.center(), vec2(bar.width(), l.touch_px));
        let seek = widgets::hit(ui, near, "seek-bar");
        if seek.clicked()
            && !phone
            && duration > 0
            && let Some(at) = seek.interact_pointer_pos()
        {
            let share = ((at.x - bar.left()) / bar.width()).clamp(0.0, 1.0);
            let seconds = f64::from(share) * duration as f64 / 1000.0;
            a.push(send(MusicCommand::Seek {
                to: SeekTo::Absolute { seconds },
            }));
        }
        y += bar_h + l.gap;
        if duration > 0 {
            let size = l.body_text * 0.8;
            let gone = format::duration_ms(position);
            let rest = format!(
                "-{}",
                format::duration_ms(duration.saturating_sub(position))
            );
            for (x, align, time) in [
                (right.left(), Align2::LEFT_TOP, gone),
                (right.right(), Align2::RIGHT_TOP, rest),
            ] {
                widgets::text(&painter, pos2(x, y), align, &time, size, p.text_dim);
            }
        }
        y += times_h;

        // The buttons.
        let on = track.as_ref().is_some_and(|t| t.playing);
        let shuffle = track.as_ref().and_then(|t| t.shuffle) == Some(true);
        let repeat = track.as_ref().and_then(|t| t.repeat).unwrap_or_default();
        let lit = |on: bool| if on { p.accent } else { p.text };
        let step = right.width() / 5.0;
        let place = |i: f32| {
            // The outer two line up with the ends of the bar.
            let shift = (i - 2.0) / 2.0 * (step - big).max(0.0) / 2.0;
            Rect::from_center_size(
                pos2(right.left() + step * (i + 0.5) + shift, y + big / 2.0),
                vec2(big.min(step - 1.0).max(small.min(step)), big),
            )
        };
        // On is told by a dot as well, not by the colour alone.
        for (i, on) in [(0.0, shuffle), (4.0, repeat != RepeatMode::Off)] {
            if on {
                let at = place(i).center() + vec2(0.0, big * 0.36);
                painter.circle_filled(at, (l.gap * 0.3).max(2.5), p.accent);
            }
        }
        let again = match repeat {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        };
        for (i, icon, share, colour, command) in [
            (
                0.0,
                IconKind::Shuffle,
                0.44,
                lit(shuffle),
                MusicCommand::SetShuffle { on: !shuffle },
            ),
            (1.0, IconKind::Previous, 0.5, p.text, MusicCommand::Previous),
            (3.0, IconKind::Next, 0.5, p.text, MusicCommand::Next),
            (
                4.0,
                IconKind::Repeat,
                0.44,
                lit(repeat != RepeatMode::Off),
                MusicCommand::SetRepeat { mode: again },
            ),
        ] {
            let offered = !phone || matches!(command, MusicCommand::Previous | MusicCommand::Next);
            if offered && glyph(ui, place(i), icon, share, colour, loaded, p) {
                a.push(send(command));
            }
        }
        if repeat == RepeatMode::One {
            let at = place(4.0).center() + vec2(big * 0.2, -big * 0.17);
            painter.circle_filled(at, big * 0.12, p.accent);
            let size = big * 0.19;
            widgets::bold(
                &painter,
                at,
                Align2::CENTER_CENTER,
                "1",
                size,
                Color32::BLACK,
                big,
            );
        }
        let middle = place(2.0);
        let response = widgets::hit(ui, middle, "play");
        let fill = if !loaded {
            p.surface
        } else if response.is_pointer_button_down_on() {
            p.text_dim
        } else {
            Color32::WHITE
        };
        painter.circle_filled(middle.center(), big / 2.0, fill);
        let mark = Rect::from_center_size(middle.center(), vec2(big, big) * 0.44);
        let (icon, command) = if on {
            (IconKind::Pause, MusicCommand::Pause)
        } else {
            (IconKind::Play, MusicCommand::Resume)
        };
        let ink = if loaded { Color32::BLACK } else { p.text_dim };
        icons::paint(&painter, icon, mark, ink);
        if loaded && response.clicked() {
            a.push(send(command));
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
        let row = Rect::from_min_size(pos2(right.left(), y), vec2(right.width(), small));
        let extra = seed.as_ref().map(|_| (radio, IconKind::Radio));
        if self.draw_places(ui, l, p, row, extra)
            && let Some(uri) = seed
        {
            a.push(send(MusicCommand::Radio { uri }));
            let before = song_of(self);
            self.music.starting = Some((radio.to_owned(), now_ms, before));
        }
    }

    /// Home, the search and the library as round buttons, the visible one in
    /// green, and one more. Returns whether that one was tapped.
    fn draw_places(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        row: Rect,
        extra: Option<(&str, IconKind)>,
    ) -> bool {
        let painter = ui.painter().clone();
        let here = match self.music.spot() {
            Spot::Page { uri, .. } if uri == MusicPage::HOME => Some(0),
            Spot::Search { .. } => Some(1),
            Spot::Page { uri, .. } if uri == MusicPage::LIBRARY => Some(2),
            _ => None,
        };
        let mut places = vec![
            ("Home", IconKind::Home),
            ("Search", IconKind::Search),
            ("Your Library", IconKind::Library),
        ];
        places.extend(extra);
        let size = l.body_text * 0.86;
        let icon = l.touch_px * 0.36;
        let named = |text: &str| {
            let words = widgets::width_bold(&painter, text, size);
            words + icon + l.gap * 0.8 + l.touch_px * 0.62
        };
        let gaps = l.gap * (places.len() - 1) as f32;
        let words = places.iter().map(|(text, _)| named(text)).sum::<f32>() + gaps <= row.width();
        let alone = ((row.width() - gaps) / places.len() as f32).min(l.touch_px * 1.35);
        let mut x = row.left();
        let mut tapped = None;
        for (i, (text, kind)) in places.iter().enumerate() {
            let w = if words { named(text) } else { alone };
            let rect = Rect::from_min_size(pos2(x, row.top()), vec2(w, l.touch_px));
            x = rect.right() + l.gap;
            let response = widgets::hit(ui, rect, ("place", *text));
            let on = here == Some(i);
            let (fill, ink) = match (on, response.is_pointer_button_down_on()) {
                (true, _) => (p.accent, Color32::BLACK),
                (false, true) => (p.surface_hi, p.text),
                (false, false) => (p.surface, p.text),
            };
            let face = rect.shrink2(vec2(0.0, l.touch_px * 0.09));
            painter.rect_filled(face, CornerRadius::same((face.height() / 2.0) as u8), fill);
            let at = if words {
                pos2(
                    rect.left() + l.touch_px * 0.31 + icon / 2.0,
                    rect.center().y,
                )
            } else {
                rect.center()
            };
            icons::paint(
                &painter,
                *kind,
                Rect::from_center_size(at, vec2(icon, icon)),
                ink,
            );
            if words {
                let at = pos2(at.x + icon / 2.0 + l.gap * 0.8, at.y);
                widgets::bold(&painter, at, Align2::LEFT_CENTER, text, size, ink, w);
            }
            if response.clicked() {
                tapped = Some(i);
            }
        }
        match tapped {
            Some(0) if here != Some(0) => self.open_music_page(MusicPage::HOME),
            Some(2) if here != Some(2) => self.open_music_page(MusicPage::LIBRARY),
            Some(1) => self.open_music_search(),
            // Tapped where it is already: back to the top.
            Some(0 | 2) => {
                if let Some(at) = self.music.scroll() {
                    *at = Scroll::default();
                }
            }
            _ => {}
        }
        tapped == Some(3)
    }

    /// A name that leads to its page.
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
        size: f32,
        strong: bool,
    ) {
        let painter = ui.painter();
        let width = if strong {
            widgets::width_bold(painter, name, size)
        } else {
            widgets::width_of(painter, name, size)
        };
        let rect = Rect::from_min_size(
            at,
            vec2(
                (width + l.gap).clamp(l.touch_px.min(room), room),
                l.touch_px,
            ),
        );
        let mut pressed = false;
        if let Some(uri) = uri {
            let response = widgets::hit(ui, rect, ("link", at.x as i32, at.y as i32));
            pressed = response.is_pointer_button_down_on();
            if response.clicked() {
                self.open_music_page(&uri);
            }
        }
        // It stands close to the title above it.
        let left = pos2(rect.left(), rect.top() + l.touch_px * 0.4);
        if strong {
            let ink = if pressed { p.text_dim } else { p.text };
            let left = rect.left_center();
            widgets::bold(painter, left, Align2::LEFT_CENTER, name, size, ink, room);
        } else {
            let ink = if pressed { p.text } else { p.text_dim };
            let text = widgets::fit_text(painter, name, size, room);
            widgets::text(painter, left, Align2::LEFT_CENTER, &text, size, ink);
        }
    }

    /// The top of every page: where to go, and what plays. Returns its lower edge.
    fn draw_page_bar(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) -> f32 {
        let area = l.content_rect();
        let painter = ui.painter().clone();
        let w = (area.width() * 0.38).clamp(l.touch_px * 3.6, l.touch_px * 6.8);
        let rect = Rect::from_min_size(pos2(area.right() - w, area.top()), vec2(w, l.touch_px));
        let row = Rect::from_min_max(area.min, pos2(rect.left() - l.gap, rect.bottom()));
        self.draw_places(ui, l, p, row, None);
        let corner = CornerRadius::same((l.touch_px * 0.13) as u8);
        let button = Rect::from_min_max(pos2(rect.right() - l.touch_px, rect.top()), rect.max);
        let mark = Rect::from_center_size(button.center(), vec2(1.0, 1.0) * l.touch_px * 0.38);
        let Some(track) = self.song().cloned() else {
            // Takes over what the account played last, on whatever device.
            let response = widgets::hit(ui, rect, "continue");
            let down = response.is_pointer_button_down_on();
            let fill = if down { p.surface_hi } else { p.surface };
            painter.rect_filled(rect, corner, fill);
            icons::paint(&painter, IconKind::Play, mark, p.text);
            let at = pos2(rect.left() + l.gap * 1.6, rect.center().y);
            let room = button.left() - at.x;
            let size = l.body_text * 0.88;
            let text = "Continue listening";
            widgets::bold(&painter, at, Align2::LEFT_CENTER, text, size, p.text, room);
            if response.clicked() {
                a.push(send(MusicCommand::Resume));
                self.show_starting("Your last music", now_ms);
            }
            return rect.bottom();
        };
        // What plays, to get back to it.
        let body = Rect::from_min_max(rect.min, pos2(button.left(), rect.bottom()));
        let response = widgets::hit(ui, body, "mini-player");
        let toggle = widgets::hit(ui, button, "mini-play");
        let url = track.image_url.clone().unwrap_or_default();
        let cover = self.covers.get(&url, now_ms);
        let tint = cover.as_ref().map_or(BOX, |c| mixed(GROUND, c.tint, 0.8));
        let tint = if response.is_pointer_button_down_on() {
            mixed(tint, Color32::BLACK, 0.3)
        } else {
            tint
        };
        painter.rect_filled(rect, corner, tint);
        let side = l.touch_px * 0.72;
        let inset = (l.touch_px - side) / 2.0;
        let art = Rect::from_min_size(rect.min + vec2(inset, inset), vec2(side, side));
        if track.source == MediaSource::Phone {
            paint_phone(&painter, art, p);
        } else {
            paint_cover(&painter, cover.as_ref(), MusicKind::Track, "", art, p);
        }
        let x = art.right() + l.gap;
        let size = l.body_text * 0.8;
        let room = button.left() - x;
        let at = |dy: f32| pos2(x, rect.center().y + size * dy);
        let left = Align2::LEFT_CENTER;
        widgets::bold(&painter, at(-0.62), left, &track.title, size, p.text, room);
        let artist = track.artist.as_deref().unwrap_or_default();
        let artist = widgets::fit_text(&painter, artist, size * 0.88, room);
        widgets::text(&painter, at(0.62), left, &artist, size * 0.88, p.text_dim);
        let (icon, command) = if track.playing {
            (IconKind::Pause, MusicCommand::Pause)
        } else {
            (IconKind::Play, MusicCommand::Resume)
        };
        icons::paint(&painter, icon, mark, p.text);
        // The progress, along the lower edge.
        if let (Some(position), Some(whole @ 1..)) = (
            self.state.now_position_ms(crate::app::unix_ms()),
            track.duration_ms,
        ) {
            let share = (position as f32 / whole as f32).clamp(0.0, 1.0);
            let line = Rect::from_min_max(
                pos2(rect.left() + l.gap, rect.bottom() - 3.0),
                pos2(rect.right() - l.gap, rect.bottom()),
            );
            painter.rect_filled(line, 1.0, p.surface_hi);
            let done = Rect::from_min_size(line.min, vec2(line.width() * share, 3.0));
            painter.rect_filled(done, 1.0, p.text);
        }
        if toggle.clicked() {
            a.push(send(command));
        } else if response.clicked() {
            self.music.push(Spot::Player);
        }
        rect.bottom()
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
        let top = self.draw_page_bar(ui, l, p, a, now_ms) + l.gap;
        let mut list = Rect::from_min_max(
            pos2(content.left(), top),
            pos2(content.right(), l.screen().bottom()),
        );
        let own = uri != MusicPage::HOME && uri != MusicPage::LIBRARY;
        if let Some(Ok(page)) = &page
            && own
        {
            let height = content.bottom() - top;
            let panel = Rect::from_min_size(
                list.min,
                vec2((height * 0.68).min(content.width() * 0.29), height),
            );
            self.draw_page_panel(ui, l, p, a, page, panel, now_ms);
            list.min.x = panel.right() + l.touch_px * 0.45;
        }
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
        let big = l.touch_px * 1.1;
        let title_h = l.title_text * 1.35;
        let below_h = l.body_text * 1.35;
        let side = panel
            .width()
            .min(panel.height() - title_h - below_h - big - l.gap * 2.0)
            .max(1.0);
        let block = side + l.gap + title_h + below_h + l.gap + big;
        let top = panel.top() + ((panel.height() - block) / 2.0).max(0.0);
        let art = Rect::from_min_size(pos2(panel.left(), top), vec2(side, side));
        let url = page.image_url.clone().unwrap_or_default();
        let cover = self.covers.get(&url, now_ms);
        let kind = if artist {
            MusicKind::Artist
        } else {
            MusicKind::Album
        };
        paint_cover(&painter, cover.as_ref(), kind, &page.uri, art, p);
        let mut y = art.bottom() + l.gap;
        let left = Align2::LEFT_CENTER;
        let at = pos2(panel.left(), y + title_h / 2.0);
        let whole = widgets::width_bold(&painter, &page.title, l.title_text).max(1.0);
        let size = (l.title_text * panel.width() / whole).clamp(l.body_text * 1.1, l.title_text);
        let room = panel.width();
        widgets::bold(&painter, at, left, &page.title, size, p.text, room);
        y += title_h;
        let below = match &page.subtitle {
            Some(text) => text.as_str(),
            None if artist => "Artist",
            None => "",
        };
        let size = l.body_text * 0.84;
        let text = widgets::fit_text(&painter, below, size, room);
        let at = pos2(panel.left(), y + below_h * 0.4);
        widgets::text(&painter, at, left, &text, size, p.text_dim);
        y += below_h + l.gap;

        // Small buttons on the left, the big round one on the right.
        let start = page.play_uri.clone();
        let artist_uri = page.artist_uri.clone().filter(|u| *u != page.uri);
        let mut small = vec![(IconKind::Shuffle, start.is_some())];
        if page.radio {
            small.push((IconKind::Radio, true));
        }
        if artist_uri.is_some() {
            small.push((IconKind::Artist, true));
        }
        let shuffled = self.song().and_then(|t| t.shuffle) == Some(true);
        for (i, (icon, enabled)) in small.into_iter().enumerate() {
            let at = pos2(
                panel.left() + l.touch_px * i as f32,
                y + (big - l.touch_px) / 2.0,
            );
            let rect = Rect::from_min_size(at, vec2(l.touch_px, l.touch_px));
            let ink = if icon == IconKind::Shuffle && shuffled {
                p.accent
            } else {
                p.text
            };
            if !glyph(ui, rect, icon, 0.52, ink, enabled, p) {
                continue;
            }
            match (icon, &start, &artist_uri) {
                (IconKind::Shuffle, Some(uri), _) => {
                    a.push(play(uri_target(uri)));
                    a.push(send(MusicCommand::SetShuffle { on: true }));
                    self.show_starting(&page.title, now_ms);
                }
                (IconKind::Radio, ..) => {
                    let uri = page.uri.clone();
                    a.push(send(MusicCommand::Radio { uri }));
                    self.show_starting(&format!("{} radio", page.title), now_ms);
                }
                (IconKind::Artist, _, Some(uri)) => self.open_music_page(uri),
                _ => {}
            }
        }
        let Some(uri) = start else {
            return;
        };
        let rect = Rect::from_min_size(pos2(panel.right() - big, y), vec2(big, big));
        let response = widgets::hit(ui, rect, "play-page");
        let down = response.is_pointer_button_down_on();
        let size = if down { big * 0.94 } else { big };
        painter.circle_filled(rect.center(), size / 2.0, p.accent);
        let mark = Rect::from_center_size(rect.center(), vec2(big, big) * 0.46);
        icons::paint(&painter, IconKind::Play, mark, Color32::BLACK);
        if response.clicked() {
            a.push(play(uri_target(&uri)));
            self.show_starting(&page.title, now_ms);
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
        let columns = if area.width() > l.touch_px * 13.0 {
            4
        } else {
            2
        };
        let tile_h = l.touch_px * 1.02;
        // The things without a heading that are no songs: tiles beside each other.
        let is_grid =
            |s: &carlink_core::MusicSection| s.title.is_empty() && !s.items.iter().all(is_row);

        // Where everything is, from the top of the page.
        let mut tops = Vec::with_capacity(page.sections.len());
        let mut y = 0.0;
        for section in &page.sections {
            tops.push(y);
            if !section.title.is_empty() {
                y += heading_h;
            }
            y += if is_grid(section) {
                (tile_h + l.gap) * section.items.len().div_ceil(columns) as f32 - l.gap
            } else if section.items.iter().all(is_row) {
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
            .filter(|(_, s)| !s.items.iter().all(is_row) && !is_grid(s))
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
                    let size = l.body_text * 1.2;
                    let at = pos2(area.left(), y + heading_h * 0.5);
                    let (left, room) = (Align2::LEFT_CENTER, area.width());
                    widgets::bold(&painter, at, left, &section.title, size, p.text, room);
                }
                y += heading_h;
            }
            if is_grid(section) {
                let w = (area.width() - l.gap * (columns - 1) as f32) / columns as f32;
                for (n, item) in section.items.iter().enumerate() {
                    let at = vec2(
                        (w + l.gap) * (n % columns) as f32,
                        (tile_h + l.gap) * (n / columns) as f32,
                    );
                    let rect = Rect::from_min_size(pos2(area.left(), y) + at, vec2(w, tile_h));
                    if rect.bottom() < area.top() || rect.top() > area.bottom() {
                        continue;
                    }
                    let response = reach(rect).map(|seen| widgets::hit(ui, seen, ("tile", i, n)));
                    let down = response
                        .as_ref()
                        .is_some_and(egui::Response::is_pointer_button_down_on);
                    let fill = if down { p.surface_hi } else { p.surface };
                    let corner = CornerRadius::same((l.touch_px * 0.08) as u8);
                    painter.rect_filled(rect, corner, fill);
                    let art = Rect::from_min_size(rect.min, vec2(tile_h, tile_h));
                    let url = item.image_url.clone().unwrap_or_default();
                    let cover = self.covers.get(&url, now_ms);
                    paint_cover(&painter, cover.as_ref(), item.kind, &item.uri, art, p);
                    let words = Rect::from_min_max(
                        pos2(art.right() + l.gap, rect.top()),
                        pos2(rect.right() - l.gap * 0.6, rect.bottom()),
                    );
                    let size = l.body_text * 0.78;
                    widgets::bold_lines(&painter, words, &item.title, size, p.text);
                    if response.is_some_and(|r| r.clicked()) {
                        self.open_music_page(&item.uri);
                    }
                }
                continue;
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
                let at = |dy: f32| pos2(left, art.bottom() + l.body_text * dy);
                let align = Align2::LEFT_CENTER;
                let size = l.body_text * 0.84;
                widgets::bold(&painter, at(0.85), align, &item.title, size, p.text, card);
                let size = l.body_text * 0.76;
                let text = widgets::fit_text(&painter, below, size, card);
                widgets::text(&painter, at(1.95), align, &text, size, p.text_dim);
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
        // While typing on a short screen every row is needed for the keys.
        let top = if typing {
            content.top()
        } else {
            self.draw_page_bar(ui, l, p, a, now_ms) + l.gap
        };
        let field = Rect::from_min_size(
            pos2(content.left(), top),
            vec2(content.width(), l.touch_px * 1.05),
        );
        let mut input = field;
        let query = self.music_query.clone();
        self.draw_mic(ui, l, p, &mut input, Target::Music, &query, now_ms);
        let hint = "What do you want to listen to?";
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
    app.song().and_then(|t| t.uri.clone())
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
