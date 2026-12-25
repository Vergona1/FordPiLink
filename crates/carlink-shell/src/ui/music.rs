//! Spotify: what plays now, and the pages behind it (start page, artist, album,
//! playlist, search).
//!
//! It is laid out as in CarPlay: the player on a still, blurred copy of the cover,
//! the lists on a dark ground with tabs above them. Pages move under the finger and
//! roll on when it is lifted; nothing else moves.

use std::sync::Arc;

use egui::{Align2, Color32, Mesh, Painter, Pos2, Rect, Ui, Vec2, pos2, vec2};

use carlink_core::ipc::MusicCommand;
use carlink_core::{
    MediaSource, MusicItem, MusicKind, MusicPage, MusicSection, MusicTarget, NowPlaying,
    RepeatMode, SeekTo, ShellCommand,
};

use crate::app::{ShellApp, UiAction};
use crate::covers::{self, Cover};
use crate::dictation::Target;
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::{Layout, TAP_SLOP_FACTOR};
use crate::screen::grid::{EDGE, Pen, area, around, letters};
use crate::sizes::search::FIELD_HEIGHT;
use crate::sizes::{
    BODY, CONTROL, HEADING, MAIN_TOUCH, MIN_TEXT, MIN_TOUCH, SMALL_TEXT, TITLE, lists, playing,
};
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
/// Heading of what was played last, as the daemon calls it.
const RECENTS: &str = "Recently played";
/// Stands before the name of a section in a URI of our own, and after it.
const PART: char = '\u{1}';
/// Lower edge of the tabs and the small player.
const TOP_BAR: f32 = lists::TABS_MIN.y + lists::TABS_HEIGHT + 4.0;
/// Where the lists begin.
const LIST_TOP: f32 = lists::TILE_FIRST_CY - lists::TILE_HEIGHT / 2.0;
/// Height of a section heading.
const HEADING_H: f32 = (lists::SHELF_TOP - lists::HEADING_CY) * 2.0;
/// Between a section and the heading of the next one: three rows of tiles put it
/// where [`lists::HEADING_CY`] says.
const SECTION_GAP: f32 =
    lists::SHELF_TOP - HEADING_H - (LIST_TOP + lists::TILE_PITCH * 2.0 + lists::TILE_HEIGHT);
/// Height of a shelf: the cover and two lines below it.
const SHELF_H: f32 = lists::SHELF_COVER + 86.0;
/// Height of a song in a list.
const ROW: f32 = 110.0;
/// Room for the sign that a name leads on.
const CHEVRON: f32 = 40.0;
/// From one control of the lower row to the next.
const LOWER_STEP: f32 = 190.0;
/// Edge of the square in which the skip signs are as wide as
/// [`playing::SKIP_WIDTH`]; the same for the play sign and the height of the pause.
const SKIP_SIDE: f32 = playing::SKIP_WIDTH * 1.3;
const PLAY_SIDE: f32 = playing::PAUSE.y * 1.55;
/// The knob on the progress bar.
const KNOB: Vec2 = vec2(18.0, 42.0);
/// Between the bar and the times at its ends, and the room for one.
const TIME_GAP: f32 = 18.0;
const TIME_ROOM: f32 = 124.0;
/// A roll slower than this has ended, design px/s.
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

/// How far a page is moved, in design pixels.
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
    /// Design px/s.
    speed: f32,
}

/// The music screen's own state.
#[derive(Debug, Default)]
pub(crate) struct MusicView {
    spots: Vec<Spot>,
    motion: Option<Motion>,
    /// The finger that is down stopped a roll: it taps nothing.
    caught: bool,
    last_ms: u64,
    /// The cover behind the player. It stays until the one of the next song is
    /// there, so that the screen does not go black in between.
    backdrop: Option<Cover>,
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
        *self = Self::default();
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

/// Always the colours of the night, for the covers; what is on is green.
fn colours() -> Palette {
    let (green, on_green) = theme::app_colours(&carlink_core::AppId::Spotify);
    Palette {
        text_dim: Color32::from_rgb(0xC8, 0xCA, 0xCE),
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

/// Stands for a cover: a sign on a rounded tile.
fn paint_mark(pen: &Pen<'_>, r: Rect, icon: IconKind, radius: f32) {
    pen.fill(r, radius, pen.p.surface);
    pen.fill(r, radius, pen.p.raised);
    let c = r.center();
    pen.icon(icon, c.x, c.y, r.width() * 0.42, pen.p.text_dim);
}

/// Draws the cover, or something in its place.
fn paint_cover(
    pen: &Pen<'_>,
    cover: Option<&Cover>,
    kind: MusicKind,
    uri: &str,
    r: Rect,
    radius: f32,
) {
    let radius = if kind == MusicKind::Artist {
        r.width() / 2.0
    } else {
        radius
    };
    if uri == MusicPage::LIKED {
        paint_liked_cover(&pen.painter, pen.g.rect(r), pen.g.px(radius));
    } else if let Some(cover) = cover {
        covers::paint(&pen.painter, &cover.sharp, pen.g.rect(r), pen.g.px(radius));
    } else {
        paint_mark(pen, r, IconKind::Music, radius);
    }
}

/// The liked songs: violet above, pale blue below on the right, and a heart.
fn paint_liked_cover(painter: &Painter, rect: Rect, radius: f32) {
    let (dark, light) = (
        Color32::from_rgb(0x4A, 0x24, 0xE0),
        Color32::from_rgb(0xA6, 0xCB, 0xDC),
    );
    let inner = rect.shrink(radius);
    let mut mesh = Mesh::default();
    let mut corner = |at: Pos2| {
        let far = (at - rect.min) / rect.size();
        mesh.colored_vertex(at, dark.lerp_to_gamma(light, (far.x + far.y) / 2.0));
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
    let mark = Rect::from_center_size(rect.center(), rect.size() * 0.42);
    icons::paint(painter, IconKind::Heart, mark, Color32::WHITE);
}

/// A tick on green when the song is liked, else a plus in a ring.
fn paint_liked(pen: &Pen<'_>, cx: f32, cy: f32, side: f32, liked: bool) {
    let (centre, radius) = (pen.g.at(cx, cy), pen.g.px(side / 2.0));
    if liked {
        pen.painter.circle_filled(centre, radius, pen.p.accent);
        pen.icon(IconKind::Check, cx, cy, side * 0.62, Color32::BLACK);
    } else {
        let ring = egui::Stroke::new((radius * 0.14).max(1.5), pen.p.text);
        let radius = radius - ring.width / 2.0;
        pen.painter.circle_stroke(centre, radius, ring);
        pen.icon(IconKind::Plus, cx, cy, side * 0.62, pen.p.text);
    }
}

fn send(command: MusicCommand) -> UiAction {
    UiAction::Send(ShellCommand::Music(command))
}

fn play(target: MusicTarget) -> UiAction {
    send(MusicCommand::Play { target })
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

    /// Opens one section of a page as a page of its own.
    fn open_music_part(&mut self, uri: &str, title: &str) {
        self.music.push(Spot::Page {
            uri: format!("{PART}{title}{PART}{uri}"),
            at: Scroll::default(),
        });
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
            self.ask_music_page(part_of(&uri).map_or(&uri, |(_, whole)| whole));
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
        let dt = now_ms.saturating_sub(self.music.last_ms).min(250) as f32 / 1000.0;
        self.music.last_ms = now_ms;
        let playing = song_of(self);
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
        self.draw_backdrop(ui.painter(), l, now_ms);
        let pen = &Pen::new(ui, l, &colours());
        match self.music.spot().clone() {
            Spot::Player => self.draw_player(pen, a, now_ms),
            Spot::Page { uri, .. } => self.draw_page(pen, l, a, &uri, now_ms, dt),
            Spot::Search { typing, .. } => self.draw_music_search(pen, l, a, typing, now_ms, dt),
        }
    }

    /// Behind the player the blurred cover, as large as the screen and always
    /// still; behind a list the plain ground. The side bar can stand on it too.
    pub(crate) fn draw_backdrop(&mut self, painter: &Painter, l: &Layout, now_ms: u64) {
        let area = l.screen();
        painter.rect_filled(area, 0.0, colours().background);
        if *self.music.spot() != Spot::Player {
            return;
        }
        let url = self.song().and_then(|t| t.image_url.clone());
        let url = url.unwrap_or_default();
        let cover = self.covers.get(&url, now_ms);
        if cover.is_some() || !self.covers.waiting(&url) {
            self.music.backdrop = cover;
        }
        let Some(cover) = &self.music.backdrop else {
            return;
        };
        let aspect = area.width() / area.height().max(1.0);
        let uv = covers::crop(&cover.soft, aspect);
        painter.image(cover.soft.id(), area, uv, Color32::WHITE);
    }

    /// What plays now, laid out as in CarPlay: the cover on the right, the words,
    /// the buttons and the progress beside it.
    fn draw_player(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, now_ms: u64) {
        let (p, s) = (&pen.p, pen.g.sizes);
        let track = self.song().cloned();
        let loaded = track.is_some();
        // The phone offers fewer buttons, and no pictures.
        let phone = track
            .as_ref()
            .is_some_and(|t| t.source == MediaSource::Phone);

        let url = track.as_ref().and_then(|t| t.image_url.clone());
        let cover = url.and_then(|url| self.covers.get(&url, now_ms));
        let radius = playing::COVER_RADIUS;
        if phone {
            paint_mark(pen, s.cover, IconKind::Smartphone, radius);
        } else {
            paint_cover(pen, cover.as_ref(), MusicKind::Track, "", s.cover, radius);
        }

        if pen.back_circle() && !self.music.back() {
            self.open_music_page(MusicPage::HOME);
        }
        // The list it plays from is what comes next; else its album.
        let list = track
            .as_ref()
            .and_then(|t| t.context_uri.clone().or_else(|| t.album_uri.clone()));
        if let Some(uri) = list.filter(|_| !phone) {
            let size = playing::QUEUE;
            let left = pen.g.width - playing::QUEUE_RIGHT - size.x;
            let r = area(left, playing::QUEUE_CY - size.y / 2.0, size.x, size.y);
            let response = pen.hit(r, "queue-page");
            pen.glass(r, size.y / 2.0);
            pen.press(r, size.y / 2.0, &response);
            let (c, middle) = (r.center(), Align2::CENTER_CENTER);
            pen.bold(c.x, c.y, middle, "Queue", CONTROL, p.text, size.x);
            if response.clicked() {
                self.open_music_page(&uri);
            }
        }

        self.draw_words(pen, track.as_ref(), phone);
        draw_transport(pen, track.as_ref(), a);
        self.draw_progress(pen, track.as_ref(), phone, a);
        if let Some(track) = track.as_ref().filter(|_| !phone)
            && let Some((radio, uri)) = draw_lower_row(pen, track, a)
        {
            a.push(send(MusicCommand::Radio { uri }));
            let before = song_of(self);
            self.music.starting = Some((radio.to_owned(), now_ms, before));
        }
        if !loaded && self.music.starting.is_none() {
            let (cx, cy) = (s.text_cx, s.text_cy[1]);
            let text = "Choose something from the music lists";
            let size = playing::ARTIST;
            let middle = Align2::CENTER_CENTER;
            pen.text(cx, cy, middle, text, size, p.text_dim, s.text_width);
        }
    }

    /// Title, artist and album.
    fn draw_words(&mut self, pen: &Pen<'_>, track: Option<&NowPlaying>, phone: bool) {
        let (p, s) = (&pen.p, pen.g.sizes);
        let (cx, room, middle) = (s.text_cx, s.text_width, Align2::CENTER_CENTER);
        let [title_cy, artist_cy, album_cy] = s.text_cy;
        let starting = self.music.starting.as_ref().map(|s| s.0.clone());
        let title = match (&starting, track) {
            (Some(title), _) => title.as_str(),
            (None, Some(track)) => track.title.as_str(),
            (None, None) => "Nothing is playing",
        };
        pen.bold(cx, title_cy, middle, title, TITLE, p.text, room);
        if starting.is_some() {
            let size = playing::ARTIST;
            return pen.text(cx, artist_cy, middle, "Starting…", size, p.text_dim, room);
        }
        let Some(track) = track else {
            return;
        };
        let named = |name: &Option<String>| name.clone().filter(|n| !n.trim().is_empty());
        // The two lines are close: each takes the taps on its side of the middle.
        let between = (artist_cy + album_cy) / 2.0;
        if let Some(name) = named(&track.artist) {
            let r = area(cx - room / 2.0, between - MIN_TOUCH, room, MIN_TOUCH);
            let uri = track.artist_uri.clone();
            self.draw_link(pen, r, artist_cy, &name, uri, false);
        }
        let from = phone.then(|| "From your phone".to_owned());
        if let Some(name) = named(&track.album).or(from) {
            let r = area(cx - room / 2.0, between, room, MIN_TOUCH);
            let uri = track.album_uri.clone();
            self.draw_link(pen, r, album_cy, &name, uri, true);
        }
    }

    /// A name in the middle of `r` that leads to its page. The album has a chevron
    /// behind it, and both together stand in the middle.
    fn draw_link(
        &mut self,
        pen: &Pen<'_>,
        r: Rect,
        cy: f32,
        name: &str,
        uri: Option<String>,
        album: bool,
    ) {
        let (size, ink) = if album {
            (playing::ALBUM, pen.p.text_dim)
        } else {
            (playing::ARTIST, pen.p.text)
        };
        let cx = r.center().x;
        let Some(uri) = uri else {
            return pen.text(cx, cy, Align2::CENTER_CENTER, name, size, ink, r.width());
        };
        let room = r.width() - CHEVRON * 2.0;
        let half = pen.width(name, size).min(room) / 2.0;
        let words = Rect::from_x_y_ranges(
            (cx - half - CHEVRON).max(r.left())..=(cx + half + CHEVRON).min(r.right()),
            r.y_range(),
        );
        let wide = (MIN_TOUCH - words.width()).max(0.0) / 2.0;
        let words = words.expand2(vec2(wide, 0.0));
        let response = pen.hit(words, ("link", r.top() as i32));
        pen.press(words, 20.0, &response);
        let cx = if album { cx - CHEVRON / 2.0 } else { cx };
        pen.text(cx, cy, Align2::CENTER_CENTER, name, size, ink, room);
        if album {
            pen.leads_on(cx + half + CHEVRON / 2.0 + 4.0, cy + 2.0, ink);
        }
        if response.clicked() {
            self.open_music_page(&uri);
        }
    }

    /// The bar with the times at its ends. A tap anywhere near it goes there.
    fn draw_progress(
        &mut self,
        pen: &Pen<'_>,
        track: Option<&NowPlaying>,
        phone: bool,
        a: &mut Vec<UiAction>,
    ) {
        let (p, s) = (&pen.p, pen.g.sizes);
        let duration = track.and_then(|t| t.duration_ms).unwrap_or(0);
        let position = self
            .state
            .now_position_ms(crate::app::unix_ms())
            .filter(|_| track.is_some())
            .unwrap_or(0)
            .min(duration);
        let [left, right] = s.bar_x;
        let (width, thick) = (right - left, playing::BAR_HEIGHT);
        let bar = area(left, s.bar_cy - thick / 2.0, width, thick);
        pen.fill(bar, thick / 2.0, Color32::from_white_alpha(70));
        let near = area(
            left,
            s.bar_cy - playing::BAR_HIT_HEIGHT / 2.0,
            width,
            playing::BAR_HIT_HEIGHT,
        );
        let seek = pen.hit(near, "seek-bar");
        if duration == 0 {
            return;
        }
        let share = (position as f32 / duration as f32).clamp(0.0, 1.0);
        // The filled part is never shorter than its round ends.
        let done = (width * share).max(thick);
        pen.fill(area(left, bar.top(), done, thick), thick / 2.0, p.text);
        if !phone {
            let knob = if seek.is_pointer_button_down_on() {
                vec2(28.0, 54.0)
            } else {
                KNOB
            };
            let x = (left + width * share).clamp(left + knob.x / 2.0, right - knob.x / 2.0);
            pen.fill(around(x, s.bar_cy, knob.x, knob.y), knob.x / 2.0, p.text);
        }
        let gone = format::duration_ms(position);
        let rest = format!(
            "-{}",
            format::duration_ms(duration.saturating_sub(position))
        );
        for (x, align, time) in [
            (left - TIME_GAP, Align2::RIGHT_CENTER, gone),
            (right + TIME_GAP, Align2::LEFT_CENTER, rest),
        ] {
            pen.text(x, s.bar_cy, align, &time, playing::TIME, p.text, TIME_ROOM);
        }
        if seek.clicked()
            && !phone
            && let Some(at) = seek.interact_pointer_pos()
        {
            let bar = pen.g.rect(bar);
            let share = ((at.x - bar.left()) / bar.width()).clamp(0.0, 1.0);
            let seconds = f64::from(share) * duration as f64 / 1000.0;
            a.push(send(MusicCommand::Seek {
                to: SeekTo::Absolute { seconds },
            }));
        }
    }

    /// The start page is there and knows what was played last.
    fn has_recents(&self) -> bool {
        self.state
            .music_page(MusicPage::HOME)
            .and_then(|page| page.as_ref().ok())
            .is_some_and(|page| page.sections.iter().any(|s| s.title == RECENTS))
    }

    /// The page at `uri`, or the section of a page that it names.
    fn page_at(&self, uri: &str) -> Option<Result<Arc<MusicPage>, String>> {
        let Some((title, whole)) = part_of(uri) else {
            return self.state.music_page(uri).cloned();
        };
        let page = match self.state.music_page(whole)? {
            Ok(page) => page,
            Err(why) => return Some(Err(why.clone())),
        };
        let items = page.sections.iter().find(|s| s.title == title);
        let items = items.map(|s| s.items.clone()).unwrap_or_default();
        Some(Ok(Arc::new(MusicPage {
            uri: uri.to_owned(),
            title: title.to_owned(),
            sections: vec![MusicSection {
                title: String::new(),
                items,
            }],
            ..MusicPage::default()
        })))
    }

    /// The top of every list: the places to go to, or the way back and the name of
    /// the page, and what plays.
    fn draw_page_bar(
        &mut self,
        pen: &Pen<'_>,
        title: Option<&str>,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let s = pen.g.sizes;
        let mini = pen.g.width - EDGE - s.mini_width;
        if let Some(title) = title {
            if pen.back_circle() && !self.music.back() {
                self.music.spots.clear();
                self.open_music_page(MusicPage::HOME);
            }
            pen.title(title, true, mini - 30.0);
        } else {
            let mut places = vec!["Home"];
            if self.has_recents() {
                places.push("Recents");
            }
            places.extend(["Search", "Library"]);
            let here = match self.music.spot() {
                Spot::Search { .. } => "Search",
                Spot::Page { uri, .. } if uri == MusicPage::LIBRARY => "Library",
                Spot::Page { uri, .. } if part_of(uri).is_some() => "Recents",
                _ => "Home",
            };
            let width = s.tabs_width * places.len() as f32 / 4.0;
            let chosen = places.iter().position(|place| *place == here);
            if let Some(tapped) = pen.tabs(&places, chosen, width) {
                match places[tapped] {
                    "Search" => self.open_music_search(),
                    // Tapped where it is already: back to the top.
                    place if place == here => {
                        if let Some(at) = self.music.scroll() {
                            *at = Scroll::default();
                        }
                    }
                    "Recents" => self.open_music_part(MusicPage::HOME, RECENTS),
                    "Library" => self.open_music_page(MusicPage::LIBRARY),
                    _ => self.open_music_page(MusicPage::HOME),
                }
            }
        }
        let r = area(mini, lists::MINI_TOP, s.mini_width, lists::MINI_HEIGHT);
        self.draw_mini(pen, r, s.mini_title, a, now_ms);
    }

    /// What plays, to get back to it.
    fn draw_mini(
        &mut self,
        pen: &Pen<'_>,
        r: Rect,
        titled: bool,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let p = &pen.p;
        let (radius, cy) = (r.height() / 2.0, r.center().y);
        pen.glass(r, radius);
        let Some(track) = self.song().cloned() else {
            // Takes over what the account played last, on whatever device.
            let response = pen.hit(r, "continue");
            pen.press(r, radius, &response);
            pen.icon(IconKind::Play, r.left() + 62.0, cy, 48.0, p.text);
            let words = if titled {
                "Continue listening"
            } else {
                "Continue"
            };
            let (x, room) = (r.left() + 104.0, r.width() - 134.0);
            pen.bold(x, cy, Align2::LEFT_CENTER, words, BODY, p.text, room);
            if response.clicked() {
                a.push(send(MusicCommand::Resume));
                self.show_starting("Your last music", now_ms);
            }
            return;
        };
        let button = 120.0;
        let buttons = if titled { 2.0 } else { 1.0 };
        let body = area(
            r.left(),
            r.top(),
            r.width() - button * buttons - 10.0,
            r.height(),
        );
        let response = pen.hit(body, "mini-player");
        pen.press(body, radius, &response);
        let side = lists::MINI_COVER;
        let art = around(r.left() + 34.0 + side / 2.0, cy, side, side);
        if track.source == MediaSource::Phone {
            paint_mark(pen, art, IconKind::Smartphone, 8.0);
        } else {
            let url = track.image_url.clone().unwrap_or_default();
            let cover = self.covers.get(&url, now_ms);
            paint_cover(pen, cover.as_ref(), MusicKind::Track, "", art, 8.0);
        }
        if titled {
            let (x, left) = (art.right() + 22.0, Align2::LEFT_CENTER);
            pen.text(x, cy, left, &track.title, BODY, p.text, body.right() - x);
        }
        let place = |i: f32| area(body.right() + button * i, r.top(), button, r.height());
        let pause = pen.hit(place(0.0), "mini-play");
        pen.press(place(0.0), radius, &pause);
        paint_pause(pen, place(0.0).center().x, cy, 0.62, track.playing, p.text);
        if pause.clicked() {
            a.push(send(play_or_pause(&track)));
        }
        if titled {
            let next = pen.hit(place(1.0), "mini-next");
            pen.press(place(1.0), radius, &next);
            let cx = place(1.0).center().x - 6.0;
            pen.icon(IconKind::Forward, cx, cy, 56.0, p.text);
            if next.clicked() {
                a.push(send(MusicCommand::Next));
            }
        }
        if response.clicked() {
            self.music.push(Spot::Player);
        }
    }

    /// The start page, an artist, an album or a playlist.
    fn draw_page(
        &mut self,
        pen: &Pen<'_>,
        l: &Layout,
        a: &mut Vec<UiAction>,
        uri: &str,
        now_ms: u64,
        dt: f32,
    ) {
        let s = pen.g.sizes;
        let page = self.page_at(uri);
        let tab = uri == MusicPage::HOME
            || uri == MusicPage::LIBRARY
            || part_of(uri) == Some((RECENTS, MusicPage::HOME));
        let title = match &page {
            _ if tab => None,
            Some(Ok(page)) => Some(page.title.clone()),
            _ => Some(String::new()),
        };
        self.draw_page_bar(pen, title.as_deref(), a, now_ms);
        let right = s.tile_x[1] + s.tile_width;
        let mut list = area(
            s.tile_x[0],
            LIST_TOP,
            right - s.tile_x[0],
            pen.g.height - LIST_TOP,
        );
        let whole = part_of(uri).map_or(uri, |(_, whole)| whole);
        if let Some(Ok(page)) = &page
            && !tab
            && part_of(uri).is_none()
        {
            let panel = area(list.left(), LIST_TOP, (list.width() * 0.3).min(420.0), 0.0);
            self.draw_page_panel(pen, a, page, panel, now_ms);
            list.min.x = panel.right() + 40.0;
        }
        let p = &pen.p;
        match page {
            Some(Ok(page)) if page.sections.iter().all(|s| s.items.is_empty()) => {
                pen.paragraph(list, "There is nothing here yet.", BODY, p.text_dim);
            }
            Some(Ok(page)) => self.draw_sections(pen, l, a, &page, list, now_ms, dt),
            None if self.state.page_pending(whole, now_ms, PAGE_MS) => {
                let (at, middle) = (list.center(), Align2::CENTER_CENTER);
                pen.text(at.x, at.y, middle, "Loading…", BODY, p.text_dim, 400.0);
            }
            failed => {
                let why = match failed {
                    Some(Err(why)) => why,
                    _ => "Spotify did not answer.".to_owned(),
                };
                let text = area(list.left(), list.top(), list.width(), 150.0);
                pen.paragraph(text, &why, BODY, p.text);
                let again = area(list.left(), text.bottom() + 20.0, 320.0, MAIN_TOUCH);
                let icon = Some(IconKind::Refresh);
                if pen.button(again, "Try again", icon, Look::Primary, true) {
                    self.state.forget_music_page(whole);
                    self.ask_music_page(whole);
                }
            }
        }
    }

    /// The left side of a page: its picture, what it is and what starts it.
    fn draw_page_panel(
        &mut self,
        pen: &Pen<'_>,
        a: &mut Vec<UiAction>,
        page: &MusicPage,
        panel: Rect,
        now_ms: u64,
    ) {
        let p = &pen.p;
        let artist = page.uri.starts_with("spotify:artist:");
        let side = panel.width();
        let art = area(panel.left(), panel.top(), side, side);
        let url = page.image_url.clone().unwrap_or_default();
        let cover = self.covers.get(&url, now_ms);
        let kind = if artist {
            MusicKind::Artist
        } else {
            MusicKind::Album
        };
        let radius = playing::COVER_RADIUS;
        paint_cover(pen, cover.as_ref(), kind, &page.uri, art, radius);
        let below = match &page.subtitle {
            Some(text) => text.as_str(),
            None if artist => "Artist",
            None => "",
        };
        let (cx, middle) = (art.center().x, Align2::CENTER_CENTER);
        let cy = art.bottom() + 34.0;
        pen.text(cx, cy, middle, below, SMALL_TEXT, p.text_dim, side);

        // What starts it, and below that what goes with it.
        let start = page.play_uri.clone();
        let top = art.bottom() + 68.0;
        if let Some(uri) = &start {
            let r = area(panel.left(), top, side, MAIN_TOUCH);
            let icon = Some(IconKind::Play);
            if pen.button(r, "Play", icon, Look::Primary, true) {
                a.push(play(uri_target(uri)));
                self.show_starting(&page.title, now_ms);
            }
        }
        let artist_uri = page.artist_uri.clone().filter(|u| *u != page.uri);
        let mut more = Vec::new();
        if start.is_some() {
            more.push(IconKind::Shuffle);
        }
        if page.radio {
            more.push(IconKind::Radio);
        }
        if artist_uri.is_some() {
            more.push(IconKind::Artist);
        }
        let shuffled = self.song().and_then(|t| t.shuffle) == Some(true);
        let step = side / more.len().max(1) as f32;
        for (i, icon) in more.into_iter().enumerate() {
            let r = area(
                panel.left() + step * i as f32,
                top + MAIN_TOUCH + 12.0,
                step - 8.0,
                MAIN_TOUCH,
            );
            let response = pen.hit(r, ("page", icon));
            let on = icon == IconKind::Shuffle && shuffled;
            paint_control(pen, r.center().x, r.center().y, icon, on, &response);
            if !response.clicked() {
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
    }

    /// Moves the page under the finger, and lets it roll on.
    fn move_page(
        &mut self,
        pen: &Pen<'_>,
        l: &Layout,
        list: Rect,
        shelves: &[(usize, Rect, f32)],
        most_y: f32,
        dt: f32,
    ) {
        let covered = self.assistant_open || self.type_sheet.is_some() || self.setup.is_some();
        let (pressed, down, origin, at) = pen.ui.input(|i| {
            let p = &i.pointer;
            let pressed = p.primary_pressed();
            (pressed, p.primary_down(), p.press_origin(), p.latest_pos())
        });
        if pressed {
            self.music.caught = self.music.rolling();
        } else if self.music.caught && !down {
            // The targets are back in the picture after the one it is lifted in.
            self.music.caught = pen.ui.input(|i| i.pointer.primary_released());
            pen.ui.ctx().request_repaint();
        }
        let slop = self.tap_slop(l);
        let list = pen.g.rect(list);
        let mut motion = self.music.motion;
        if let (true, false, Some(origin), Some(at)) = (down, covered, origin, at) {
            let moved = at - origin;
            match motion {
                Some(m) if m.finger.is_some() => {
                    let by = m.finger.map_or(egui::Vec2::ZERO, |f| f - at) / pen.g.px(1.0);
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
                _ if list.contains(origin) => {
                    // A finger that comes down stops the roll.
                    motion = None;
                    let shelf = shelves
                        .iter()
                        .find(|s| pen.g.rect(s.1).contains(origin))
                        .map(|s| s.0);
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
            pen.ui.ctx().request_repaint();
        }
    }

    /// The songs and shelves of a page.
    #[allow(clippy::too_many_arguments)]
    fn draw_sections(
        &mut self,
        pen: &Pen<'_>,
        l: &Layout,
        a: &mut Vec<UiAction>,
        page: &MusicPage,
        list: Rect,
        now_ms: u64,
        dt: f32,
    ) {
        // Two columns of tiles where the list has the whole width.
        let s = pen.g.sizes;
        let whole = list.width() > s.tile_width * 1.8;
        let columns = if whole { 2 } else { 1 };
        let tile_w = if whole { s.tile_width } else { list.width() };
        let column = |n: usize| list.left() + (s.tile_x[1] - s.tile_x[0]) * n as f32;
        // The things without a heading that are no songs: tiles beside each other.
        let is_grid = |s: &MusicSection| s.title.is_empty() && !s.items.iter().all(is_row);

        // Where everything is, from the top of the page.
        let mut tops = Vec::with_capacity(page.sections.len());
        let mut y = 0.0;
        for section in &page.sections {
            tops.push(y);
            if !section.title.is_empty() {
                y += HEADING_H;
            }
            y += if is_grid(section) {
                let rows = section.items.len().div_ceil(columns) as f32;
                lists::TILE_PITCH * rows - (lists::TILE_PITCH - lists::TILE_HEIGHT)
            } else if section.items.iter().all(is_row) {
                ROW * section.items.len() as f32
            } else {
                SHELF_H
            };
            y += SECTION_GAP;
        }
        let most_y = y - SECTION_GAP + EDGE * 2.0 - list.height();
        let was = self.music.scroll().map_or(0.0, |s| s.y);
        // The covers of a shelf run on up to the arrows.
        let edge = pen.g.width - lists::ARROW_HIT - 4.0;
        let shelves: Vec<(usize, Rect, f32)> = page
            .sections
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.items.iter().all(is_row) && !is_grid(s))
            .map(|(i, s)| {
                let head = if s.title.is_empty() { 0.0 } else { HEADING_H };
                let top = list.top() + tops[i] + head - was;
                let r = area(list.left(), top, edge - list.left(), SHELF_H);
                let all = lists::SHELF_PITCH * s.items.len() as f32;
                let most = all - (lists::SHELF_PITCH - lists::SHELF_COVER) - r.width();
                (i, r, most)
            })
            .collect();
        self.move_page(pen, l, list, &shelves, most_y, dt);
        let y = self.music.scroll().map_or(0.0, |s| s.y);
        match pen.arrows(y > 0.5, y < most_y - 0.5) {
            0 => {}
            by => {
                self.music.motion = None;
                if let Some(scroll) = self.music.scroll() {
                    let step = lists::TILE_PITCH * 4.0 * by as f32;
                    scroll.y = (scroll.y + step).clamp(0.0, most_y.max(0.0));
                }
            }
        }
        let at = self.music.scroll().cloned().unwrap_or_default();

        let p = &pen.p;
        let clip = Rect::from_min_max(
            pos2(list.left() - EDGE, list.top().min(TOP_BAR)),
            pos2(edge, pen.g.height),
        );
        let ink = &pen.clipped(clip);
        let playing = song_of(self);
        let caught = self.music.caught;
        // Targets that are cut too short are left out: move the page to reach them.
        let reach = |r: Rect| {
            let seen = r.intersect(clip);
            let large = seen.width() >= MIN_TOUCH && seen.height() >= MIN_TOUCH;
            (large && !caught).then_some(seen)
        };
        let gone = |r: Rect| r.bottom() < clip.top() || r.top() > clip.bottom();
        for (i, section) in page.sections.iter().enumerate() {
            let mut y = list.top() + tops[i] - at.y;
            let rows = section.items.iter().all(is_row);
            if !section.title.is_empty() {
                let r = area(list.left(), y - 15.0, list.width(), HEADING_H + 15.0);
                if !gone(r) {
                    self.draw_heading(ink, page, section, r, !rows, &reach);
                }
                y += HEADING_H;
            }
            if is_grid(section) {
                for (n, item) in section.items.iter().enumerate() {
                    let top = y + lists::TILE_PITCH * (n / columns) as f32;
                    let r = area(column(n % columns), top, tile_w, lists::TILE_HEIGHT);
                    if !gone(r) {
                        self.draw_tile(ink, item, r, reach(r), (i, n), now_ms);
                    }
                }
                continue;
            }
            if rows {
                for (n, item) in section.items.iter().enumerate() {
                    let r = area(list.left(), y + ROW * n as f32, list.width(), ROW);
                    if gone(r) {
                        continue;
                    }
                    let on = playing.as_deref() == Some(item.uri.as_str());
                    self.draw_song(ink, a, page, item, (i, n), r, on, &reach, now_ms);
                }
                continue;
            }
            if gone(area(list.left(), y, list.width(), SHELF_H)) {
                continue;
            }
            let shift = at.x.get(i).copied().unwrap_or(0.0);
            let side = lists::SHELF_COVER;
            for (n, item) in section.items.iter().enumerate() {
                let left = list.left() + lists::SHELF_PITCH * n as f32 - shift;
                let art = area(left, y, side, side);
                if art.right() < clip.left() || left > clip.right() {
                    continue;
                }
                let whole = area(left, y, side, SHELF_H);
                let response = reach(whole).map(|seen| pen.hit(seen, ("card", i, n)));
                let url = item.image_url.clone().unwrap_or_default();
                let cover = self.covers.get(&url, now_ms);
                let radius = playing::COVER_RADIUS;
                paint_cover(ink, cover.as_ref(), item.kind, &item.uri, art, radius);
                let below = item.subtitle.as_deref();
                let below = below.unwrap_or_else(|| kind_word(item.kind));
                let (align, cy) = (Align2::LEFT_CENTER, art.bottom());
                let title = &item.title;
                ink.text(left, cy + 26.0, align, title, SMALL_TEXT, p.text, side);
                ink.text(left, cy + 62.0, align, below, MIN_TEXT, p.text_dim, side);
                let Some(response) = response else {
                    continue;
                };
                ink.press(whole, radius, &response);
                if response.clicked() {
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

    /// The heading of a section. That of a shelf opens all of it as tiles.
    fn draw_heading(
        &mut self,
        ink: &Pen<'_>,
        page: &MusicPage,
        section: &MusicSection,
        r: Rect,
        opens: bool,
        reach: &dyn Fn(Rect) -> Option<Rect>,
    ) {
        let p = &ink.p;
        let cy = r.top() + 15.0 + HEADING_H / 2.0;
        let title = &section.title;
        let room = r.width() - CHEVRON * 2.0;
        let words = ink.width_bold(title, HEADING).min(room);
        // Search results are no page that could be opened in part.
        let opens = opens && !page.uri.is_empty();
        if opens {
            let hit = area(r.left(), r.top(), words + CHEVRON * 2.0, r.height());
            if let Some(response) = reach(hit).map(|seen| ink.hit(seen, ("heading", title))) {
                ink.press(hit, 20.0, &response);
                if response.clicked() {
                    self.open_music_part(&page.uri, title);
                }
            }
            ink.leads_on(r.left() + words + CHEVRON * 0.8, cy + 2.0, p.text);
        }
        let left = Align2::LEFT_CENTER;
        ink.bold(r.left(), cy, left, title, HEADING, p.text, room);
    }

    fn draw_tile(
        &mut self,
        ink: &Pen<'_>,
        item: &MusicItem,
        r: Rect,
        seen: Option<Rect>,
        salt: (usize, usize),
        now_ms: u64,
    ) {
        let response = seen.map(|seen| ink.hit(seen, ("tile", salt)));
        ink.fill(r, lists::TILE_RADIUS, ink.p.raised);
        let side = lists::TILE_COVER;
        let inset = (r.height() - side) / 2.0;
        let art = area(r.left() + inset, r.top() + inset, side, side);
        let url = item.image_url.clone().unwrap_or_default();
        let cover = self.covers.get(&url, now_ms);
        paint_cover(ink, cover.as_ref(), item.kind, &item.uri, art, 10.0);
        let words = Rect::from_min_max(
            pos2(art.right() + 24.0, r.top()),
            pos2(r.right() - 20.0, r.bottom()),
        );
        let (at, size) = (ink.g.rect(words), ink.g.text(BODY));
        widgets::bold_lines(&ink.painter, at, &item.title, size, ink.p.text);
        if let Some(response) = response {
            ink.press(r, lists::TILE_RADIUS, &response);
            if response.clicked() {
                self.open_music_page(&item.uri);
            }
        }
    }

    /// One song of a list, with a button that queues it.
    #[allow(clippy::too_many_arguments)]
    fn draw_song(
        &mut self,
        ink: &Pen<'_>,
        a: &mut Vec<UiAction>,
        page: &MusicPage,
        item: &MusicItem,
        salt: (usize, usize),
        r: Rect,
        on: bool,
        reach: &dyn Fn(Rect) -> Option<Rect>,
        now_ms: u64,
    ) {
        let p = &ink.p;
        let line = area(r.left(), r.top(), r.width() - MAIN_TOUCH, r.height());
        let queue = Rect::from_min_max(line.right_top(), r.max);
        let tapped = reach(line).map(|seen| ink.hit(seen, ("song", salt)));
        let queued = reach(queue).map(|seen| ink.hit(seen, ("queue", salt)));
        for (place, response) in [(line, &tapped), (queue, &queued)] {
            if let Some(response) = response {
                ink.press(place, lists::TILE_RADIUS, response);
            }
        }
        let (cy, left) = (line.center().y, Align2::LEFT_CENTER);
        // On an album every song has the same picture, which is beside the list.
        let mut x = line.left() + 12.0;
        if page.uri.starts_with("spotify:album:") {
            let number = (salt.1 + 1).to_string();
            let (cx, middle) = (x + 24.0, Align2::CENTER_CENTER);
            ink.text(cx, cy, middle, &number, SMALL_TEXT, p.text_dim, 60.0);
            x += 72.0;
        } else {
            let side = lists::TILE_COVER;
            let art = area(x, cy - side / 2.0, side, side);
            let url = item.image_url.clone().unwrap_or_default();
            let cover = self.covers.get(&url, now_ms);
            paint_cover(ink, cover.as_ref(), item.kind, &item.uri, art, 10.0);
            x = art.right() + 24.0;
        }
        let mut room = line.right() - 12.0 - x;
        if let Some(ms) = item.duration_ms {
            let time = format::duration_ms(ms);
            let (right, align) = (line.right() - 12.0, Align2::RIGHT_CENTER);
            ink.text(right, cy, align, &time, SMALL_TEXT, p.text_dim, 120.0);
            room -= ink.width(&time, SMALL_TEXT) + 24.0;
        }
        let colour = if on { p.accent } else { p.text };
        let title = &item.title;
        if let Some(by) = &item.subtitle {
            ink.text(x, cy - 24.0, left, title, CONTROL, colour, room);
            ink.text(x, cy + 24.0, left, by, SMALL_TEXT, p.text_dim, room);
        } else {
            ink.text(x, cy, left, title, CONTROL, colour, room);
        }
        let c = queue.center();
        ink.icon(IconKind::Plus, c.x, c.y, 40.0, p.text_dim);

        if queued.is_some_and(|r| r.clicked()) {
            let target = uri_target(&item.uri);
            a.push(send(MusicCommand::Queue { target }));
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
    fn draw_music_search(
        &mut self,
        pen: &Pen<'_>,
        l: &Layout,
        a: &mut Vec<UiAction>,
        typing: bool,
        now_ms: u64,
        dt: f32,
    ) {
        let (p, s) = (&pen.p, pen.g.sizes);
        self.draw_page_bar(pen, None, a, now_ms);
        let right = s.tile_x[1] + s.tile_width;
        let wide = right - s.tile_x[0];
        let field = area(s.tile_x[0], TOP_BAR + 8.0, wide, FIELD_HEIGHT);
        let mut input = pen.g.rect(field);
        let query = self.music_query.clone();
        self.draw_mic(pen.ui, l, p, &mut input, Target::Music, &query, now_ms);
        let hint = "Songs, artists, playlists";
        let (shown, size) = (&self.music_query, pen.g.text(CONTROL));
        widgets::text_field(&pen.painter, input, shown, hint, p, size, typing);
        if !typing && pen.hit(pen.g.back(input), "music-field").clicked() {
            self.set_typing(true);
        }

        let keyboard = l.search(l.content_rect()).keyboard;
        let bottom = if typing {
            pen.g.back(keyboard).top() - EDGE
        } else {
            pen.g.height
        };
        let top = field.bottom() + 24.0;
        let list = area(s.tile_x[0], top, wide, bottom - top);
        let results = self.state.music_results.clone();
        if !typing && !results.is_empty() {
            let page = results_page(results);
            self.draw_sections(pen, l, a, &page, list, now_ms, dt);
        } else if !typing {
            let text = if self.state.expected.music.is_some() {
                "Searching…"
            } else {
                "Nothing found. Try other words."
            };
            let (at, middle) = (list.center(), Align2::CENTER_CENTER);
            pen.text(at.x, at.y, middle, text, BODY, p.text_dim, wide);
        }
        if !typing {
            return;
        }

        let mut text = self.music_query.clone();
        let out = widgets::gated_keyboard(
            pen.ui,
            keyboard,
            &letters(l),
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

    pub(crate) fn show_music_results(&mut self) {
        self.set_typing(false);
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

    /// Whether the music screen needs the next picture soon, and how soon, ms.
    pub(crate) fn music_repaint_ms(&self) -> Option<u64> {
        self.music.rolling().then_some(16)
    }
}

fn play_or_pause(track: &NowPlaying) -> MusicCommand {
    if track.playing {
        MusicCommand::Pause
    } else {
        MusicCommand::Resume
    }
}

/// Two bars, or a triangle; `size` 1 is that of the player.
fn paint_pause(pen: &Pen<'_>, cx: f32, cy: f32, size: f32, playing: bool, ink: Color32) {
    if !playing {
        return pen.icon(IconKind::Play, cx, cy, PLAY_SIDE * size, ink);
    }
    let (whole, bar) = (playing::PAUSE * size, 19.0 * size);
    for x in [cx - whole.x / 2.0, cx + whole.x / 2.0 - bar] {
        pen.fill(area(x, cy - whole.y / 2.0, bar, whole.y), 5.0 * size, ink);
    }
}

/// Previous, pause and next.
fn draw_transport(pen: &Pen<'_>, track: Option<&NowPlaying>, a: &mut Vec<UiAction>) {
    let s = pen.g.sizes;
    let ink = if track.is_some() {
        pen.p.text
    } else {
        pen.p.text_dim.gamma_multiply(0.45)
    };
    let hit = playing::TRANSPORT_HIT;
    for (i, name) in ["previous", "play", "next"].into_iter().enumerate() {
        let (cx, cy) = (s.transport_cx[i], s.transport_cy);
        let r = around(cx, cy, hit.x, hit.y);
        let response = pen.hit(r, name);
        if track.is_some() {
            pen.press(r, hit.y / 2.0, &response);
        }
        let command = match i {
            0 => {
                pen.icon(IconKind::Rewind, cx, cy, SKIP_SIDE, ink);
                MusicCommand::Previous
            }
            1 => {
                paint_pause(pen, cx, cy, 1.0, track.is_some_and(|t| t.playing), ink);
                track.map_or(MusicCommand::Resume, play_or_pause)
            }
            _ => {
                pen.icon(IconKind::Forward, cx, cy, SKIP_SIDE, ink);
                MusicCommand::Next
            }
        };
        if track.is_some() && response.clicked() {
            a.push(send(command));
        }
    }
}

/// A control of the lower row: the active one is dark on a light pill.
fn paint_control(
    pen: &Pen<'_>,
    cx: f32,
    cy: f32,
    icon: IconKind,
    on: bool,
    response: &egui::Response,
) {
    let pill = around(cx, cy, playing::LOWER.x, playing::LOWER.y);
    let radius = playing::LOWER.y / 2.0;
    let ink = if on {
        pen.fill(pill, radius, Color32::from_gray(232));
        Color32::BLACK
    } else {
        pen.p.text
    };
    pen.press(pill, radius, response);
    pen.icon(icon, cx, cy, 52.0, ink);
}

/// Like, shuffle, repeat and radio. Returns the name and the seed of a radio that
/// was asked for.
fn draw_lower_row(
    pen: &Pen<'_>,
    track: &NowPlaying,
    a: &mut Vec<UiAction>,
) -> Option<(&'static str, String)> {
    let s = pen.g.sizes;
    let seed = match (&track.artist_uri, &track.uri) {
        (Some(uri), _) => Some(("Artist radio", uri.clone())),
        (None, Some(uri)) => Some(("Song radio", uri.clone())),
        (None, None) => None,
    };
    let shuffle = track.shuffle == Some(true);
    let repeat = track.repeat.unwrap_or_default();
    let liked = track.liked == Some(true);
    let mut row = vec![
        (IconKind::Heart, liked),
        (IconKind::Shuffle, shuffle),
        (IconKind::Repeat, repeat != RepeatMode::Off),
    ];
    if seed.is_some() {
        row.push((IconKind::Radio, false));
    }
    let middle = (s.bar_x[0] + s.bar_x[1]) / 2.0;
    let first = middle - LOWER_STEP * (row.len() - 1) as f32 / 2.0;
    let mut radio = false;
    for (i, (icon, on)) in row.into_iter().enumerate() {
        let cx = first + LOWER_STEP * i as f32;
        let hit = around(cx, s.lower_cy, playing::LOWER_PITCH, MIN_TOUCH);
        let response = pen.hit(hit, ("lower", icon));
        if icon == IconKind::Repeat && repeat == RepeatMode::One {
            // The one song is told by a number, not by a sign too small to read.
            paint_control(pen, cx, s.lower_cy, icon, true, &response);
            let (x, middle) = (cx + 44.0, Align2::CENTER_CENTER);
            pen.bold(x, s.lower_cy, middle, "1", BODY, Color32::BLACK, 40.0);
        } else if icon == IconKind::Heart {
            let pill = around(cx, s.lower_cy, playing::LOWER.x, playing::LOWER.y);
            pen.press(pill, playing::LOWER.y / 2.0, &response);
            paint_liked(pen, cx, s.lower_cy, 60.0, on);
        } else {
            paint_control(pen, cx, s.lower_cy, icon, on, &response);
        }
        if !response.clicked() {
            continue;
        }
        let command = match icon {
            IconKind::Shuffle => MusicCommand::SetShuffle { on: !shuffle },
            IconKind::Repeat => MusicCommand::SetRepeat {
                mode: match repeat {
                    RepeatMode::Off => RepeatMode::All,
                    RepeatMode::All => RepeatMode::One,
                    RepeatMode::One => RepeatMode::Off,
                },
            },
            IconKind::Heart => MusicCommand::SetLiked { liked: !liked },
            _ => {
                radio = true;
                continue;
            }
        };
        a.push(send(command));
    }
    seed.filter(|_| radio)
}

fn song_of(app: &ShellApp) -> Option<String> {
    app.song().and_then(|t| t.uri.clone())
}

/// The name of a section and the URI of its page, if `uri` stands for one.
fn part_of(uri: &str) -> Option<(&str, &str)> {
    uri.strip_prefix(PART)?.split_once(PART)
}

/// Search results as a page: the songs first, then a shelf for each other kind.
fn results_page(items: Vec<MusicItem>) -> MusicPage {
    let mut sections: Vec<MusicSection> = Vec::new();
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
            sections.push(MusicSection {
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
