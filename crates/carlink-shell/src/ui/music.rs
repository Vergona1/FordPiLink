//! Spotify: what plays now, and the pages behind it (start page, artist, album,
//! playlist, search).
//!
//! It is laid out as in CarPlay: the player on one dark colour of the cover, the
//! lists with tabs above them in the colours of day and night. Pages move under the
//! finger and roll on when it is lifted.

#[cfg(test)]
pub(crate) mod frame_tests;

use std::sync::Arc;

use egui::{Align2, Color32, FontId, Mesh, Painter, Pos2, Rect, Ui, Vec2, pos2, vec2};

use carlink_core::ipc::MusicCommand;
use carlink_core::{
    MediaSource, MusicItem, MusicKind, MusicPage, MusicSection, MusicTarget, NowPlaying,
    RepeatMode, SeekTo, ShellCommand, ToastLevel,
};

use crate::app::{ShellApp, UiAction};
use crate::covers::{self, Cover};
use crate::dictation::Target;
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::{Layout, TAP_SLOP_FACTOR};
use crate::motion::{self, Cross, Roll, Trail};
use crate::screen::grid::{EDGE, Grid, Pen, area, around, letters};
use crate::sizes::search::FIELD_HEIGHT;
use crate::sizes::{
    BODY, CONTROL, HEADING, HERO, MAIN_TOUCH, MIN_TOUCH, SMALL_TEXT, frame, lists, playing,
};
use crate::theme::Palette;
use crate::ui::search::rows::{self, Row, Wait};
use crate::ui::widgets::{self, Look};

/// Pages behind each other that Back goes through.
const DEPTH: usize = 12;
/// How long the name of what was asked for stays when nothing starts, ms.
const STARTING_MS: u64 = 15_000;
/// How long the player stays when nothing is loaded any more, ms.
const EMPTY_MS: u64 = 4_000;
/// Heading of what was played last, as the daemon calls it.
const RECENTS: &str = "Recently played";
/// Stands before the name of a section in a URI of our own, and after it.
const PART: char = '\u{1}';
/// Lower edge of the tabs and the small player.
const TOP_BAR: f32 = frame::TITLE_CY + lists::MINI_HEIGHT / 2.0 + 3.0;
/// Where the lists begin.
const LIST_TOP: f32 = frame::TOP;
/// Height of a section heading.
const HEADING_H: f32 = (lists::SHELF_TOP - lists::HEADING_CY) * 2.0;
/// How far the target of a heading goes up above it.
const HEADING_UP: f32 = MIN_TOUCH - HEADING_H;
/// Between a section and the heading of the next one: three rows of tiles put it
/// where [`lists::HEADING_CY`] says.
const SECTION_GAP: f32 =
    lists::SHELF_TOP - HEADING_H - (LIST_TOP + lists::TILE_PITCH * 2.0 + lists::TILE_HEIGHT);
/// Height of a shelf: the cover and two lines below it.
const SHELF_H: f32 = lists::SHELF_COVER + 92.0;
/// Height of a song in a list.
const ROW: f32 = 110.0;
/// A song in a list of this width or more shows how long it is.
const TIMED: f32 = 640.0;
/// Said when an answer takes too long.
const SLOW: &str = "Spotify has not answered yet.";
/// Room for the sign that a name leads on.
const CHEVRON: f32 = 40.0;
/// From one control of the lower row to the next.
const LOWER_STEP: f32 = 190.0;
/// Edge of the square in which the skip signs are as wide as
/// [`playing::SKIP_WIDTH`]; the same for the play sign and the height of the pause.
const SKIP_SIDE: f32 = playing::SKIP_WIDTH * 1.3;
const PLAY_SIDE: f32 = playing::PAUSE.y * 1.55;
/// How far from the progress bar a finger that began on it still moves it.
const SEEK_ROOM: f32 = 160.0;
/// The knob on the progress bar.
const KNOB: Vec2 = vec2(18.0, 42.0);
/// Between the bar and the times at its ends.
const TIME_GAP: f32 = 18.0;
/// How long the last cover stays while the next one is on its way, ms. Longer it
/// would be the wrong picture beside the words.
const COVER_KEPT_MS: u64 = 1_000;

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

/// A list that moves.
#[derive(Debug, Clone, PartialEq)]
struct Moving {
    shelf: Option<usize>,
    by: By,
}

/// What moves it, in design pixels.
#[derive(Debug, Clone, PartialEq)]
enum By {
    /// The finger, and where it was last.
    Finger(Pos2, Trail),
    /// The roll after it.
    Itself(Roll),
}

/// What stands for a song: its cover and the ground behind the player.
#[derive(Debug, Clone, PartialEq)]
struct Face {
    picture: Picture,
    ground: Color32,
}

#[derive(Clone, PartialEq)]
enum Picture {
    Cover(egui::TextureHandle),
    Sign(IconKind),
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cover(cover) => write!(f, "Cover({:?})", cover.id()),
            Self::Sign(icon) => write!(f, "Sign({icon:?})"),
        }
    }
}

impl Face {
    fn paint(&self, pen: &Pen<'_>, r: Rect) {
        let radius = playing::COVER_RADIUS;
        match &self.picture {
            Picture::Sign(icon) => paint_mark(pen, r, *icon, radius),
            Picture::Cover(cover) => {
                covers::paint(&pen.painter, cover, pen.g.rect(r), pen.g.px(radius));
            }
        }
    }
}

/// Something was asked to play and does not play yet.
#[derive(Debug, Clone, PartialEq)]
struct Starting {
    title: String,
    since_ms: u64,
    since_unix_ms: u64,
    /// The song before, and whether it played.
    before: Option<String>,
    played: bool,
}

/// The music screen's own state.
#[derive(Debug, Default)]
pub(crate) struct MusicView {
    spots: Vec<Spot>,
    moving: Option<Moving>,
    /// The finger that is down stopped a roll: it taps nothing.
    caught: bool,
    /// The cover of the player and its ground. The ground stays until the cover of
    /// the next song is there, so that the screen does not go black in between.
    face: Cross<Face>,
    /// The picture that is wanted there, and since when, ms.
    wanted: (String, u64),
    /// Since when nothing is loaded.
    empty_since: Option<u64>,
    /// What was asked to play last, until it does.
    starting: Option<Starting>,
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
        let moving = self.moving.as_ref();
        moving.is_some_and(|m| matches!(m.by, By::Itself(_)))
    }

    /// How deep the page is that is shown, which one it is, and whether it has tabs.
    pub(crate) fn place(&self) -> (usize, String, bool) {
        let (part, tabs) = match self.spot() {
            Spot::Player => (String::new(), false),
            Spot::Page { uri, .. } => (uri.clone(), is_tab(uri)),
            Spot::Search { .. } => ("search".to_owned(), true),
        };
        (self.spots.len(), part, tabs)
    }

    /// Goes one step back; `false` at the first one.
    pub(crate) fn back(&mut self) -> bool {
        self.moving = None;
        if self.spots.len() > 1 {
            self.spots.pop();
            return true;
        }
        false
    }

    fn push(&mut self, spot: Spot) {
        self.moving = None;
        if self.spots.len() >= DEPTH {
            self.spots.remove(1);
        }
        self.spots.push(spot);
    }

    /// How far the page is moved down.
    #[cfg(test)]
    pub(crate) fn rolled(&mut self) -> f32 {
        self.scroll().map_or(0.0, |scroll| *scroll.of(None))
    }

    fn scroll(&mut self) -> Option<&mut Scroll> {
        match self.spots.last_mut()? {
            Spot::Page { at, .. } | Spot::Search { at, .. } => Some(at),
            Spot::Player => None,
        }
    }
}

/// The player has the colours of the night by day too, for the covers.
const PLAYER: Palette = Palette {
    text_dim: Color32::from_rgb(0xC8, 0xCA, 0xCE),
    ..Palette::DARK
};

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
    // Rows and tiles are raised: on that ground it must still be seen.
    pen.fill(r, radius, pen.p.surface_hi);
    let (c, small) = (r.center(), r.width() <= lists::TILE_COVER);
    let share = if small { 0.5 } else { 0.42 };
    pen.icon(icon, c.x, c.y, r.width() * share, pen.p.text_dim);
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

/// A tick on a disc when the song is liked, else a plus in a ring.
fn paint_liked(pen: &Pen<'_>, cx: f32, cy: f32, side: f32, liked: bool) {
    let (centre, radius) = (pen.g.at(cx, cy), pen.g.px(side / 2.0));
    if liked {
        pen.painter.circle_filled(centre, radius, pen.p.text);
        pen.icon(IconKind::Check, cx, cy, side * 0.62, pen.p.background);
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
    /// Looks at what changed since the last picture, before it is drawn: where it
    /// starts, and what has begun or ended to play.
    pub(crate) fn begin_music(&mut self, now_ms: u64) {
        if self.music.spots.is_empty() {
            self.start_music();
        }
        let starting = self.music.starting.as_ref();
        if starting.is_some_and(|starting| self.has_started(starting, now_ms)) {
            self.music.starting = None;
        }
        let idle = self.song().is_none() && self.music.starting.is_none();
        if !idle || *self.music.spot() != Spot::Player {
            self.music.empty_since = None;
            return;
        }
        let since = *self.music.empty_since.get_or_insert(now_ms);
        if now_ms.saturating_sub(since) > EMPTY_MS {
            self.music.empty_since = None;
            if !self.music.back() {
                self.music.spots.clear();
                self.open_music_page(MusicPage::HOME);
            }
        }
    }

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

    /// The player is shown, or will be in the next picture, and not a list. It is
    /// dark by day too.
    pub(crate) fn player_shown(&self) -> bool {
        match self.music.spots.last() {
            Some(spot) => *spot == Spot::Player,
            None => self.song().is_some(),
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
        self.music.starting = Some(Starting {
            title: title.to_owned(),
            since_ms: now_ms,
            since_unix_ms: crate::app::unix_ms(),
            before: song_of(self),
            played: self.song().is_some_and(|t| t.playing),
        });
        self.music.push(Spot::Player);
    }

    /// The same for one song. The one that is loaded already has its player.
    fn show_song(&mut self, item: &MusicItem, now_ms: u64) {
        if song_of(self).as_deref() == Some(item.uri.as_str()) {
            self.music.starting = None;
            self.music.push(Spot::Player);
        } else {
            self.show_starting(&item.title, now_ms);
        }
    }

    /// It plays, it failed, or it takes too long.
    fn has_started(&self, starting: &Starting, now_ms: u64) -> bool {
        let waited = now_ms.saturating_sub(starting.since_ms);
        if waited > STARTING_MS || song_of(self) != starting.before {
            return true;
        }
        let mut news = self.state.toasts.iter();
        if news.any(|t| t.level == ToastLevel::Error && t.at_ms >= starting.since_ms) {
            return true;
        }
        // The same song from its beginning, as the first one of the list it is in.
        self.song().is_some_and(|t| {
            let since = t.updated_unix_ms.saturating_sub(starting.since_unix_ms);
            let fresh = t.position_ms.is_some_and(|at| at <= since + 1_500);
            t.playing && since > 0 && (!starting.played || fresh)
        })
    }

    /// The music screen. `p` has the colours of its lists.
    pub(crate) fn draw_music(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        self.begin_music(now_ms);
        self.draw_backdrop(ui.painter(), l, p);
        let mark = motion::mark(ui);
        let palette = if self.player_shown() { PLAYER } else { *p };
        let pen = &Pen::new(ui, l, &palette);
        match self.music.spot().clone() {
            Spot::Player => self.draw_player(pen, a, now_ms),
            Spot::Page { uri, .. } => self.draw_page(pen, l, a, &uri, now_ms),
            Spot::Search { typing, .. } => self.draw_music_search(pen, l, a, typing, now_ms),
        }
        self.motion.enter(ui, mark);
    }

    /// Behind the player a dark colour of the cover, behind a list the plain ground.
    /// The side bar can stand on it too.
    pub(crate) fn draw_backdrop(&mut self, painter: &Painter, l: &Layout, p: &Palette) {
        let area = l.screen();
        if !self.player_shown() {
            painter.rect_filled(area, 0.0, p.background);
            return;
        }
        let (before, now, share) = self.song_face();
        let ground = before.ground.lerp_to_gamma(now.ground, share);
        painter.rect_filled(area, 0.0, ground);
    }

    /// The face of the song: the one before, the one now, and how much of it.
    fn song_face(&mut self) -> (Face, Face, f32) {
        let now_ms = self.motion.now();
        let song = self.song();
        let phone = song.is_some_and(|t| t.source == MediaSource::Phone);
        let url = song.and_then(|t| t.image_url.clone()).unwrap_or_default();
        let sign = if phone {
            IconKind::Smartphone
        } else {
            IconKind::Music
        };
        if self.music.wanted.0 != url {
            self.music.wanted = (url.clone(), now_ms);
        }
        let shown = self.music.face.shown();
        let kept = shown.map_or(PLAYER.background, |face| face.ground);
        let mut next = match self.covers.get(&url, now_ms) {
            Some(cover) => Face {
                picture: Picture::Cover(cover.sharp),
                ground: cover.ground,
            },
            None if self.covers.waiting(&url) => {
                let waited = now_ms.saturating_sub(self.music.wanted.1);
                match shown {
                    Some(face) if waited < COVER_KEPT_MS => {
                        self.motion.wake_in(COVER_KEPT_MS - waited);
                        face.clone()
                    }
                    _ => Face {
                        picture: Picture::Sign(sign),
                        ground: kept,
                    },
                }
            }
            None => Face {
                picture: Picture::Sign(sign),
                ground: PLAYER.background,
            },
        };
        if self.music.starting.is_some() {
            // The place of the cover is grey then.
            next.picture = Picture::Sign(sign);
        }
        let face = &mut self.music.face;
        face.show(next, motion::COVER_MS, &mut self.motion)
    }

    /// What plays now, laid out as in CarPlay: the cover on the right, the words,
    /// the buttons and the progress beside it.
    fn draw_player(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, now_ms: u64) {
        let s = pen.g.sizes;
        if pen.back_circle() && !self.music.back() {
            self.open_music_page(MusicPage::HOME);
        }
        let track = self.song().cloned();
        if let Some(starting) = self.music.starting.clone() {
            let (title, since) = (&starting.title, starting.since_ms);
            return self.draw_starting(pen, track.as_ref(), title, since, a, now_ms);
        }
        let Some(track) = track else {
            // Only the way to some music: the rest would do nothing.
            let cx = (frame::LEFT + rows::right(&pen.g)) / 2.0;
            let cy = pen.g.height / 2.0 - 80.0;
            let middle = Align2::CENTER_CENTER;
            pen.bold(
                cx,
                cy,
                middle,
                "Nothing is playing",
                HERO,
                pen.p.text,
                900.0,
            );
            let r = around(cx, cy + 130.0, 380.0, MAIN_TOUCH);
            if pen.button(r, "Choose music", None, Look::Primary, true) {
                self.open_music_page(MusicPage::HOME);
            }
            return;
        };
        // The phone offers fewer buttons, and no pictures.
        let phone = track.source == MediaSource::Phone;
        let (before, now, share) = self.song_face();
        if share < 1.0 {
            before.paint(pen, s.cover);
        }
        let mark = motion::mark(pen.ui);
        now.paint(pen, s.cover);
        motion::shift(pen.ui, mark, Vec2::ZERO, share);

        // The list it plays from is what comes next; else its album.
        let list = track
            .context_uri
            .clone()
            .or_else(|| track.album_uri.clone());
        if let Some(uri) = list.filter(|_| !phone) {
            let (cx, side) = (
                pen.g.width - playing::QUEUE_ROUND_RIGHT,
                playing::QUEUE_ROUND,
            );
            let r = around(cx, frame::TITLE_CY, side, side);
            let response = pen.hit(r, "queue-page");
            pen.glass(r, side / 2.0);
            pen.press(r, side / 2.0, &response);
            pen.icon(IconKind::Queue, cx, frame::TITLE_CY, 52.0, pen.p.text);
            if response.clicked() {
                self.open_music_page(&uri);
            }
        }

        self.draw_words(pen, &track, phone);
        draw_transport(pen, &track, a);
        self.draw_progress(pen, &track, phone, a);
        if !phone {
            draw_lower_row(pen, &track, a);
        }
    }

    /// The player from the tap on something until it plays: its name at once. What
    /// is shown of a song and works on one waits for the new one.
    fn draw_starting(
        &mut self,
        pen: &Pen<'_>,
        before: Option<&NowPlaying>,
        title: &str,
        since: u64,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let s = pen.g.sizes;
        let wait = Wait::follow(pen.ui.ctx(), now_ms.saturating_sub(since));
        let two = [s.long_text_cy[0], s.long_text_cy[1]];
        let long = rows::hero(pen, s.text_cx, s.text_cy[0], two, title, s.text_width);
        let cy = if long {
            s.long_text_cy[2]
        } else {
            s.text_cy[1]
        };
        // What plays until then can still be stopped.
        if let Some(track) = before {
            draw_transport(pen, track, a);
        }
        let [left, right] = s.bar_x;
        let thick = playing::BAR_HEIGHT;
        let bar = area(left, s.bar_cy - thick / 2.0, right - left, thick);
        pen.fill(bar, thick / 2.0, Color32::from_white_alpha(70));
        if wait == Wait::Nothing {
            return;
        }
        rows::shapes(pen, [s.cover], playing::COVER_RADIUS);
        let (cx, middle) = (s.text_cx, Align2::CENTER_CENTER);
        if wait == Wait::Shapes {
            return rows::shapes(pen, [around(cx, cy, 260.0, 30.0)], 15.0);
        }
        let (size, ink) = (playing::ARTIST, pen.p.text_dim);
        pen.text(cx, cy, middle, "Starting…", size, ink, s.text_width);
        let r = area(cx - 190.0, cy + 26.0, 380.0, MIN_TOUCH);
        if wait == Wait::Button && pen.button(r, "Back to the list", None, Look::Ghost, true) {
            self.music.starting = None;
            if !self.music.back() {
                self.open_music_page(MusicPage::HOME);
            }
        }
    }

    /// Title, artist and album.
    fn draw_words(&mut self, pen: &Pen<'_>, track: &NowPlaying, phone: bool) {
        let s = pen.g.sizes;
        let (cx, room) = (s.text_cx, s.text_width);
        let two = [s.long_text_cy[0], s.long_text_cy[1]];
        let long = rows::hero(pen, cx, s.text_cy[0], two, &track.title, room);
        let [artist_cy, album_cy] = if long {
            [s.long_text_cy[2], s.long_text_cy[3]]
        } else {
            [s.text_cy[1], s.text_cy[2]]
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
        track: &NowPlaying,
        phone: bool,
        a: &mut Vec<UiAction>,
    ) {
        let (p, s) = (&pen.p, pen.g.sizes);
        let duration = track.duration_ms.unwrap_or(0);
        let position = self
            .state
            .now_position_ms(crate::app::unix_ms())
            .unwrap_or(0)
            .min(duration);
        let [left, right] = bar_ends(pen, duration);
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
        // The finger on the bar, as a part of the song. Far above or below it, it has
        // left it.
        let finger = seek.interact_pointer_pos().filter(|_| !phone).map(|at| {
            let (bar, room) = (pen.g.rect(bar), pen.g.px(SEEK_ROOM));
            let share = ((at.x - bar.left()) / bar.width()).clamp(0.0, 1.0);
            (share, (at.y - bar.center().y).abs() <= room)
        });
        let held = finger.filter(|(_, near)| *near && (seek.dragged() || seek.drag_stopped()));
        let position = match held {
            Some((share, _)) => (f64::from(share) * duration as f64) as u64,
            None => position,
        };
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
            pen.figures(x, s.bar_cy, align, &time, playing::TIME, p.text);
        }
        // One command, where the finger is lifted.
        if (seek.clicked() || seek.drag_stopped())
            && let Some((share, true)) = finger
        {
            let seconds = f64::from(share) * duration as f64 / 1000.0;
            a.push(send(MusicCommand::Seek {
                to: SeekTo::Absolute { seconds },
            }));
        }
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
        let mini = rows::right(&pen.g) - s.mini_width;
        if let Some(title) = title {
            if pen.back_circle() && !self.music.back() {
                self.music.spots.clear();
                self.open_music_page(MusicPage::HOME);
            }
            pen.title(title, true, mini - 30.0);
        } else {
            // Always all of them: nothing moves under a finger.
            let places = ["Home", "Recents", "Search", "Library"];
            let here = match self.music.spot() {
                Spot::Search { .. } => "Search",
                Spot::Page { uri, .. } if uri == MusicPage::LIBRARY => "Library",
                Spot::Page { uri, .. } if part_of(uri).is_some() => "Recents",
                _ => "Home",
            };
            let chosen = places.iter().position(|place| *place == here);
            let motion = &mut self.motion;
            if let Some(tapped) = widgets::tabs(pen, motion, "music", &places, chosen, s.tabs_width)
            {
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
        let top = frame::TITLE_CY - lists::MINI_HEIGHT / 2.0;
        let r = area(mini, top, s.mini_width, lists::MINI_HEIGHT);
        self.draw_mini(pen, r, s.mini_next, a, now_ms);
    }

    /// What plays, to get back to it.
    fn draw_mini(
        &mut self,
        pen: &Pen<'_>,
        r: Rect,
        skips: bool,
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
            let (x, room) = (r.left() + 104.0, r.width() - 134.0);
            let whole = "Continue listening";
            let words = if pen.width_bold(whole, BODY) <= room {
                whole
            } else {
                "Continue"
            };
            pen.bold(x, cy, Align2::LEFT_CENTER, words, BODY, p.text, room);
            if response.clicked() {
                a.push(send(MusicCommand::Resume));
                self.show_starting("Your last music", now_ms);
            }
            return;
        };
        // With one button only the title has all the rest.
        let (button, buttons, inset, space) = if skips {
            (120.0, 2.0, 34.0, 22.0)
        } else {
            (MAIN_TOUCH, 1.0, 26.0, 18.0)
        };
        let body = area(
            r.left(),
            r.top(),
            r.width() - button * buttons - 10.0,
            r.height(),
        );
        let response = pen.hit(body, "mini-player");
        pen.press(body, radius, &response);
        let side = lists::MINI_COVER;
        let art = around(r.left() + inset + side / 2.0, cy, side, side);
        if track.source == MediaSource::Phone {
            paint_mark(pen, art, IconKind::Smartphone, playing::COVER_RADIUS);
        } else {
            let url = track.image_url.clone().unwrap_or_default();
            let cover = self.covers.get(&url, now_ms);
            let radius = playing::COVER_RADIUS;
            paint_cover(pen, cover.as_ref(), MusicKind::Track, "", art, radius);
        }
        let (x, left) = (art.right() + space, Align2::LEFT_CENTER);
        pen.text(x, cy, left, &track.title, BODY, p.text, body.right() - x);
        let place = |i: f32| area(body.right() + button * i, r.top(), button, r.height());
        let pause = pen.hit(place(0.0), "mini-play");
        pen.press(place(0.0), radius, &pause);
        paint_pause(pen, place(0.0).center().x, cy, 0.62, track.playing, p.text);
        if pause.clicked() {
            a.push(send(play_or_pause(&track)));
        }
        if skips {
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
    ) {
        let s = pen.g.sizes;
        let page = self.page_at(uri);
        let tab = is_tab(uri);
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
        let say = |sentence: &str, button: Option<&str>| {
            rows::notice(pen, list.left(), list.top(), list.width(), sentence, button)
        };
        let again = match page {
            Some(Ok(page)) if page.sections.iter().all(|s| s.items.is_empty()) => {
                let recents = part_of(uri).is_some_and(|(title, _)| title == RECENTS);
                let sentence = if recents {
                    "Nothing played yet."
                } else {
                    "There is nothing here yet."
                };
                if say(sentence, Some("Search for music")) {
                    self.open_music_search();
                }
                false
            }
            Some(Ok(page)) => {
                self.draw_sections(pen, l, a, &page, list, now_ms);
                false
            }
            Some(Err(why)) => say(&sentence(&why), Some("Try again")),
            None => match self.page_wait(pen, whole, now_ms) {
                Wait::Nothing => false,
                Wait::Shapes => {
                    if tab {
                        rows::shapes(pen, tile_places(&pen.g), lists::TILE_RADIUS);
                    } else {
                        rows::row_shapes(pen, LIST_TOP);
                    }
                    false
                }
                Wait::Words => say("Waiting for Spotify.", None),
                Wait::Button => say(SLOW, Some("Try again")),
            },
        };
        if again {
            self.state.forget_music_page(whole);
            self.ask_music_page(whole);
        }
    }

    /// How long the page at `uri` has been on its way.
    fn page_wait(&self, pen: &Pen<'_>, uri: &str, now_ms: u64) -> Wait {
        let within = |ms: &u64| self.state.page_pending(uri, now_ms, *ms);
        let since = match Wait::FROM.iter().position(within) {
            Some(0) => 0,
            Some(step) => Wait::FROM[step - 1],
            None => return Wait::Button,
        };
        let soon = std::time::Duration::from_millis(if since == 0 { 100 } else { 500 });
        pen.ui.ctx().request_repaint_after(soon);
        Wait::after(since)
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
        // The radio of the page itself, else of who made it.
        let radio = if page.radio {
            Some((page.uri.clone(), format!("{} radio", page.title)))
        } else {
            let by = artist_uri.clone();
            by.map(|uri| (uri, "Artist radio".to_owned()))
        };
        if radio.is_some() {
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
                top + MAIN_TOUCH + frame::TILE_GAP,
                step - 8.0,
                MAIN_TOUCH,
            );
            let response = pen.hit(r, ("page", icon));
            let on = icon == IconKind::Shuffle && shuffled;
            let c = r.center();
            paint_control(pen, c.x, c.y, r.width(), icon, on, &response);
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
                    let Some((uri, name)) = radio.clone() else {
                        continue;
                    };
                    a.push(send(MusicCommand::Radio { uri }));
                    self.show_starting(&name, now_ms);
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
    ) {
        let now = self.motion.now();
        let covered = self.assistant_open || self.type_sheet.is_some() || self.setup.is_some();
        let (pressed, down, origin, at) = pen.ui.input(|i| {
            let p = &i.pointer;
            let pressed = p.primary_pressed();
            (pressed, p.primary_down(), p.press_origin(), p.latest_pos())
        });
        let list = pen.g.rect(list);
        // A finger beside the list does not stop it.
        let on_list = origin.is_some_and(|origin| list.contains(origin));
        if pressed {
            self.music.caught = on_list && self.music.rolling();
        } else if self.music.caught && !down {
            // The targets are back in the picture after the one it is lifted in.
            self.music.caught = pen.ui.input(|i| i.pointer.primary_released());
            pen.ui.ctx().request_repaint();
        }
        let slop = self.tap_slop(l);
        let held = down && !covered && (on_list || !self.music.rolling());
        let mut moving = self.music.moving.take();
        if let (true, Some(origin), Some(at)) = (held, origin, at) {
            let moved = at - origin;
            match &mut moving {
                Some(Moving {
                    shelf,
                    by: By::Finger(last, trail),
                }) => {
                    let by = (*last - at) / pen.g.px(1.0);
                    let along = if shelf.is_some() { by.x } else { by.y };
                    if let Some(scroll) = self.music.scroll() {
                        let place = scroll.of(*shelf);
                        *place += along;
                        trail.add(now, *place);
                    }
                    *last = at;
                }
                _ if on_list => {
                    // A finger that comes down stops the roll.
                    moving = None;
                    let shelf = shelves
                        .iter()
                        .find(|s| pen.g.rect(s.1).contains(origin))
                        .map(|s| s.0);
                    let sideways = shelf.is_some() && moved.x.abs() > moved.y.abs();
                    if moved.length() > slop {
                        let shelf = shelf.filter(|_| sideways);
                        let place = self.music.scroll().map(|scroll| *scroll.of(shelf));
                        let mut trail = Trail::default();
                        trail.add(now, place.unwrap_or_default());
                        moving = Some(Moving {
                            shelf,
                            by: By::Finger(at, trail),
                        });
                    }
                }
                _ => {}
            }
        } else if let Some(Moving { shelf, by }) = &mut moving {
            if let By::Finger(_, trail) = by {
                let place = self.music.scroll().map(|scroll| *scroll.of(*shelf));
                let since = trail.last().unwrap_or(now);
                let speed = trail.speed(now);
                *by = By::Itself(Roll::new(place.unwrap_or_default(), speed, since));
            }
            if let By::Itself(roll) = by {
                if let Some(scroll) = self.music.scroll() {
                    *scroll.of(*shelf) = roll.at(now);
                }
                if roll.rests(now) {
                    moving = None;
                } else {
                    self.motion.moves();
                }
            }
        }
        if let Some(scroll) = self.music.scroll() {
            let mut most = |place: Option<usize>, most: f32| {
                let at = scroll.of(place);
                let end = at.clamp(0.0, most.max(0.0));
                let ended = *at != end;
                *at = end;
                // At its end a list stands still.
                let rolls = |m: &Moving| m.shelf == place && matches!(m.by, By::Itself(_));
                if ended && moving.as_ref().is_some_and(rolls) {
                    moving = None;
                }
            };
            most(None, most_y);
            for (section, _, most_x) in shelves {
                most(Some(*section), *most_x);
            }
        }
        self.music.moving = moving;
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
    ) {
        // Two columns of tiles where the list has the whole width.
        let s = pen.g.sizes;
        let whole = list.width() > s.tile_width * 1.8;
        let columns = |songs: bool| match (whole, songs) {
            (false, _) => 1,
            (true, false) => 2,
            (true, true) => s.song_columns,
        };
        let wide = |columns| {
            if columns > 1 {
                s.tile_width
            } else {
                list.width()
            }
        };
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
                let rows = section.items.len().div_ceil(columns(false)) as f32;
                lists::TILE_PITCH * rows - (lists::TILE_PITCH - lists::TILE_HEIGHT)
            } else if section.items.iter().all(is_row) {
                ROW * section.items.len().div_ceil(columns(true)) as f32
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
            .map(|(i, section)| {
                let head = if section.title.is_empty() {
                    0.0
                } else {
                    HEADING_H
                };
                let top = list.top() + tops[i] + head - was;
                let r = area(list.left(), top, edge - list.left(), SHELF_H);
                let all = s.shelf_pitch * section.items.len() as f32;
                let most = all - (s.shelf_pitch - lists::SHELF_COVER) - r.width();
                (i, r, most)
            })
            .collect();
        self.move_page(pen, l, list, &shelves, most_y);
        let y = self.music.scroll().map_or(0.0, |s| s.y);
        match pen.arrows(y > 0.5, y < most_y - 0.5) {
            0 => {}
            by => {
                self.music.moving = None;
                if let Some(scroll) = self.music.scroll() {
                    let step = lists::TILE_PITCH * 4.0 * by as f32;
                    scroll.y = (scroll.y + step).clamp(0.0, most_y.max(0.0));
                }
            }
        }
        let at = self.music.scroll().cloned().unwrap_or_default();

        let clip = Rect::from_min_max(
            pos2(list.left() - EDGE, list.top().min(TOP_BAR)),
            pos2(edge, pen.g.height),
        );
        let ink = &pen.clipped(clip);
        // With a title above there are three sizes of text without this one.
        let titled = !page.title.is_empty() && !whole;
        let heading = if titled { CONTROL } else { HEADING };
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
                let r = area(list.left(), y - HEADING_UP, list.width(), MIN_TOUCH);
                if !gone(r) {
                    self.draw_heading(ink, page, section, r, heading, !rows, &reach);
                }
                y += HEADING_H;
            }
            let columns = columns(rows);
            let tile_w = wide(columns);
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
                // A card for each column.
                let all = section.items.len();
                let high = |side: usize| (all + columns - 1 - side) / columns;
                let cards: Vec<Rect> = (0..columns)
                    .map(|n| rows::card(ink, column(n), y, tile_w, ROW * high(n) as f32))
                    .collect();
                for (n, item) in section.items.iter().enumerate() {
                    let side = n % columns;
                    let row = Row::of(cards[side], ROW, n / columns, high(side));
                    if gone(row.rect) {
                        continue;
                    }
                    let on = playing.as_deref() == Some(item.uri.as_str());
                    self.draw_song(ink, a, page, item, (i, n), row, on, &reach, now_ms);
                }
                continue;
            }
            if gone(area(list.left(), y, list.width(), SHELF_H)) {
                continue;
            }
            let shift = at.x.get(i).copied().unwrap_or(0.0);
            let side = lists::SHELF_COVER;
            for (n, item) in section.items.iter().enumerate() {
                let left = list.left() + s.shelf_pitch * n as f32 - shift;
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
                // Half a name says nothing.
                if left >= clip.left() && art.right() <= clip.right() + 0.5 {
                    draw_caption(ink, art, s.shelf_pitch, item, &section.title);
                }
                let Some(response) = response else {
                    continue;
                };
                ink.press(whole, radius, &response);
                if response.clicked() {
                    if is_row(item) {
                        a.push(play(uri_target(&item.uri)));
                        self.show_song(item, now_ms);
                    } else {
                        self.open_music_page(&item.uri);
                    }
                }
            }
        }
    }

    /// The heading of a section. That of a shelf opens all of it as tiles.
    #[allow(clippy::too_many_arguments)]
    fn draw_heading(
        &mut self,
        ink: &Pen<'_>,
        page: &MusicPage,
        section: &MusicSection,
        r: Rect,
        size: f32,
        opens: bool,
        reach: &dyn Fn(Rect) -> Option<Rect>,
    ) {
        let p = &ink.p;
        let cy = r.top() + HEADING_UP + HEADING_H / 2.0;
        let title = &section.title;
        let room = r.width() - CHEVRON * 2.0;
        let words = ink.width_bold(title, size).min(room);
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
        ink.bold(r.left(), cy, left, title, size, p.text, room);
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
        let radius = playing::COVER_RADIUS;
        paint_cover(ink, cover.as_ref(), item.kind, &item.uri, art, radius);
        let words = Rect::from_min_max(
            pos2(art.right() + 24.0, r.top()),
            pos2(r.right() - 20.0, r.bottom()),
        );
        let (at, size) = (ink.g.rect(words), ink.g.text(CONTROL));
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
        row: Row,
        on: bool,
        reach: &dyn Fn(Rect) -> Option<Rect>,
        now_ms: u64,
    ) {
        let (p, r) = (&ink.p, row.rect);
        row.line(ink);
        let line = area(r.left(), r.top(), r.width() - MAIN_TOUCH, r.height());
        let queue = Rect::from_min_max(line.right_top(), r.max);
        let tapped = reach(line).map(|seen| ink.hit(seen, ("song", salt)));
        let queued = reach(queue).map(|seen| ink.hit(seen, ("queue", salt)));
        for (place, response) in [(line, &tapped), (queue, &queued)] {
            if let Some(response) = response {
                row.press(ink, place, response);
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
            let radius = playing::COVER_RADIUS;
            paint_cover(ink, cover.as_ref(), item.kind, &item.uri, art, radius);
            x = art.right() + 24.0;
        }
        let mut room = line.right() - 12.0 - x;
        if let Some(ms) = item.duration_ms.filter(|_| r.width() >= TIMED) {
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
            self.show_song(item, now_ms);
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
    ) {
        let (p, s) = (&pen.p, pen.g.sizes);
        self.draw_page_bar(pen, None, a, now_ms);
        let wide = rows::right(&pen.g) - frame::LEFT;
        let field = area(frame::LEFT, frame::TOP, wide, FIELD_HEIGHT);
        let mut input = pen.g.rect(field);
        let query = self.music_query.clone();
        self.draw_mic(pen.ui, l, p, &mut input, Target::Music, &query, now_ms);
        let hint = "Songs, artists, playlists";
        let (shown, size) = (&self.music_query, pen.g.text(CONTROL));
        widgets::text_field(&pen.painter, input, shown, hint, p, size, typing);
        if !typing && pen.hit(pen.g.back(input), "music-field").clicked() {
            self.set_typing(true);
        }

        let keyboard = l.search(rows::content(l)).keyboard;
        let bottom = if typing {
            pen.g.back(keyboard).top() - EDGE
        } else {
            pen.g.height
        };
        let top = field.bottom() + 24.0;
        let right = s.tile_x[1] + s.tile_width;
        let list = area(frame::LEFT, top, right - frame::LEFT, bottom - top);
        let results = self.state.music_results.clone();
        if !typing && !results.is_empty() {
            let page = results_page(results);
            self.draw_sections(pen, l, a, &page, list, now_ms);
        } else if !typing {
            self.draw_no_results(pen, a, list, now_ms);
        }
        if !typing {
            return;
        }

        let mut text = self.music_query.clone();
        self.keyboard.confirm = "Search";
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
        if out.submit && !self.music_query.trim().is_empty() {
            self.search_music(a);
            self.set_typing(false);
        }
    }

    fn search_music(&mut self, a: &mut Vec<UiAction>) {
        let request_id = self.request_id();
        let query = self.music_query.trim().to_owned();
        self.state.music_results.clear();
        a.push(send(MusicCommand::Search { request_id, query }));
    }

    /// The search while its answer is on its way, or without any result.
    fn draw_no_results(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>, list: Rect, now_ms: u64) {
        let (left, top, width) = (list.left(), list.top(), list.width());
        let ctx = pen.ui.ctx();
        let asked = self.state.expected.music;
        let since = rows::asked_ms(ctx, "music", asked, now_ms);
        if asked.is_none() {
            let (none, again) = ("Nothing found. Try other words.", Some("Search again"));
            if rows::notice(pen, left, top, width, none, again) {
                self.set_typing(true);
            }
            return;
        }
        match Wait::follow(ctx, now_ms.saturating_sub(since)) {
            Wait::Nothing => {}
            Wait::Shapes => rows::row_shapes(pen, top),
            Wait::Words => {
                rows::notice(pen, left, top, width, "Searching…", None);
            }
            Wait::Button => {
                if rows::notice(pen, left, top, width, SLOW, Some("Try again")) {
                    self.search_music(a);
                }
            }
        }
    }

    pub(crate) fn show_music_results(&mut self) {
        self.set_typing(false);
    }

    fn set_typing(&mut self, on: bool) {
        self.repeat.release();
        self.music.moving = None;
        if let Some(Spot::Search { typing, at }) = self.music.spots.last_mut() {
            *typing = on;
            *at = Scroll::default();
        }
    }

    fn tap_slop(&self, l: &Layout) -> f32 {
        self.tap_slop_px.unwrap_or(l.touch_px * TAP_SLOP_FACTOR)
    }
}

fn play_or_pause(track: &NowPlaying) -> MusicCommand {
    if track.playing {
        MusicCommand::Pause
    } else {
        MusicCommand::Resume
    }
}

/// The second line of something on a shelf, unless it only repeats what it is or
/// where it stands.
fn below_name<'i>(item: &'i MusicItem, shelf: &str) -> Option<&'i str> {
    let below = item.subtitle.as_deref()?.trim();
    let known = [kind_word(item.kind), shelf.trim()];
    let repeats = known.iter().any(|word| word.eq_ignore_ascii_case(below));
    (!below.is_empty() && !repeats).then_some(below)
}

/// The words below a cover of a shelf: a name and a line, or a name on two lines.
fn draw_caption(ink: &Pen<'_>, art: Rect, pitch: f32, item: &MusicItem, shelf: &str) {
    let (left, room) = (art.left(), pitch - lists::SHELF_NAME_GAP);
    let (align, p) = (Align2::LEFT_CENTER, &ink.p);
    let line = |y: f32, text: &str, size: f32, colour: Color32| {
        ink.text(left, art.bottom() + y, align, text, size, colour, room);
    };
    if let Some(below) = below_name(item, shelf) {
        line(28.0, &item.title, CONTROL, p.text);
        return line(68.0, below, SMALL_TEXT, p.text_dim);
    }
    let title = widgets::one_line(item.title.chars());
    let fits = |text: &str| ink.width(text, CONTROL) <= room;
    let (first, rest) = rows::split_line(title.trim(), fits);
    line(28.0, first, CONTROL, p.text);
    line(70.0, rest, CONTROL, p.text);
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
fn draw_transport(pen: &Pen<'_>, track: &NowPlaying, a: &mut Vec<UiAction>) {
    let (s, ink) = (pen.g.sizes, pen.p.text);
    let hit = playing::TRANSPORT_HIT;
    for (i, name) in ["previous", "play", "next"].into_iter().enumerate() {
        let (cx, cy) = (s.transport_cx[i], s.transport_cy);
        let response = pen.hit(around(cx, cy, hit.x, hit.y), name);
        pen.press_sign(cx, cy, &response);
        let command = match i {
            0 => {
                pen.icon(IconKind::Rewind, cx, cy, SKIP_SIDE, ink);
                MusicCommand::Previous
            }
            1 => {
                paint_pause(pen, cx, cy, 1.0, track.playing, ink);
                play_or_pause(track)
            }
            _ => {
                pen.icon(IconKind::Forward, cx, cy, SKIP_SIDE, ink);
                MusicCommand::Next
            }
        };
        if response.clicked() {
            a.push(send(command));
        }
    }
}

/// The ends of the time bar. They move in where the times of something long need
/// more room.
fn bar_ends(pen: &Pen<'_>, duration: u64) -> [f32; 2] {
    let s = pen.g.sizes;
    let font = FontId::proportional(pen.g.text(playing::TIME));
    let width = |time: &str| {
        let wide = widgets::figures_width(&pen.painter, time, &font);
        wide / pen.g.px(1.0) + TIME_GAP
    };
    let time = format::duration_ms(duration);
    let end = if s.cover.y_range().contains(s.bar_cy) {
        s.cover.left() - frame::TILE_GAP
    } else {
        rows::right(&pen.g)
    };
    [
        s.bar_x[0].max(frame::LEFT + width(&time)),
        s.bar_x[1].min(end - width(&format!("-{time}"))),
    ]
}

/// A control without words, on a pill no wider than `room`: the active one is dark
/// on a light pill, and the other way round by day.
fn paint_control(
    pen: &Pen<'_>,
    cx: f32,
    cy: f32,
    room: f32,
    icon: IconKind,
    on: bool,
    response: &egui::Response,
) {
    let pill = around(cx, cy, playing::LOWER.x.min(room), playing::LOWER.y);
    let radius = playing::LOWER.y / 2.0;
    let (fill, ink) = if on {
        pen.fill(pill, radius, pen.p.text);
        (pen.p.text, pen.p.background)
    } else {
        (pen.p.background, pen.p.text)
    };
    pen.press_on(pill, radius, response, fill);
    pen.icon(icon, cx, cy, 52.0, ink);
}

/// Like, shuffle and repeat.
fn draw_lower_row(pen: &Pen<'_>, track: &NowPlaying, a: &mut Vec<UiAction>) {
    let s = pen.g.sizes;
    let shuffle = track.shuffle == Some(true);
    let repeat = track.repeat.unwrap_or_default();
    let liked = track.liked == Some(true);
    let row = [
        (IconKind::Heart, liked),
        (IconKind::Shuffle, shuffle),
        (IconKind::Repeat, repeat != RepeatMode::Off),
    ];
    let first = (s.bar_x[0] + s.bar_x[1]) / 2.0 - LOWER_STEP;
    let (cy, room) = (s.lower_cy, playing::LOWER.x);
    for (i, (icon, on)) in row.into_iter().enumerate() {
        let cx = first + LOWER_STEP * i as f32;
        let hit = around(cx, cy, playing::LOWER_PITCH, MIN_TOUCH);
        let response = pen.hit(hit, ("lower", icon));
        if icon == IconKind::Heart {
            pen.press_sign(cx, cy, &response);
            paint_liked(pen, cx, cy, 60.0, on);
        } else {
            paint_control(pen, cx, cy, room, icon, on, &response);
        }
        if icon == IconKind::Repeat && repeat == RepeatMode::One {
            // The one song is told by a number, not by a sign too small to read.
            let (x, middle) = (cx + 44.0, Align2::CENTER_CENTER);
            pen.bold(x, cy, middle, "1", BODY, pen.p.background, 40.0);
        }
        if !response.clicked() {
            continue;
        }
        a.push(send(match icon {
            IconKind::Shuffle => MusicCommand::SetShuffle { on: !shuffle },
            IconKind::Heart => MusicCommand::SetLiked { liked: !liked },
            _ => MusicCommand::SetRepeat {
                mode: match repeat {
                    RepeatMode::Off => RepeatMode::All,
                    RepeatMode::All => RepeatMode::One,
                    RepeatMode::One => RepeatMode::Off,
                },
            },
        }));
    }
}

/// The places of the first tiles of a page.
fn tile_places(g: &Grid) -> impl Iterator<Item = Rect> {
    let s = g.sizes;
    (0..6).map(move |n| {
        let top = LIST_TOP + lists::TILE_PITCH * (n / 2) as f32;
        area(s.tile_x[n % 2], top, s.tile_width, lists::TILE_HEIGHT)
    })
}

/// A reason as one sentence.
fn sentence(why: &str) -> String {
    let why = why.trim();
    if why.ends_with(['.', '!', '?']) {
        why.to_owned()
    } else {
        format!("{why}.")
    }
}

fn song_of(app: &ShellApp) -> Option<String> {
    app.song().and_then(|t| t.uri.clone())
}

/// A page that has a tab.
fn is_tab(uri: &str) -> bool {
    uri == MusicPage::HOME
        || uri == MusicPage::LIBRARY
        || part_of(uri) == Some((RECENTS, MusicPage::HOME))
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
