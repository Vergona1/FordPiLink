//! Everything that moves by itself: how far, how long, and where it is now.
//!
//! A place is always worked out from the time that has passed, never from counted
//! pictures, so a late picture shows the right one. What moves by itself moves
//! [`MOST`] at most, with a fade; only a page that a finger has let go of goes
//! further. While something moves there is a picture every [`STEP`], and none after
//! that.
//!
//! The screens draw at their final places, where they also take their taps.
//! [`Motion`] then moves and fades what was drawn.

use std::collections::HashMap;
use std::time::Duration;

use carlink_core::AppId;
use egui::emath::TSTransform;
use egui::layers::ShapeIdx;
use egui::{Color32, Painter, Pos2, Rect, Shape, Ui, Vec2, vec2};

use crate::screen::{Screen, SettingsPage};

/// Between two pictures of something that moves: the car shows 30 a second.
pub const STEP: Duration = Duration::from_nanos(33_333_333);
const STEP_MS: f32 = 1_000.0 / 30.0;

/// Nothing goes further by itself, px in a picture 882 px high.
pub const MOST: f32 = 48.0;
/// From how far a screen comes, and a card from its edge.
const SCREEN_WAY: f32 = 40.0;
const CARD_WAY: f32 = 32.0;

/// How long each of them takes, ms.
pub const DEEPER_MS: f32 = 200.0;
/// One step back.
pub const BACK_MS: f32 = 133.0;
/// The pill of the chosen tab.
pub const TAB_MS: f32 = 167.0;
/// A page of the launcher that turns without a finger on it.
pub const TURN_MS: f32 = 167.0;
/// Icons that make room.
pub const ROOM_MS: f32 = 167.0;
/// An icon in the hand that gets the size of the side bar, or of the launcher.
pub const HELD_MS: f32 = 133.0;
/// A card that comes.
pub const CARD_IN_MS: f32 = 233.0;
/// A card that goes.
pub const CARD_OUT_MS: f32 = 133.0;
/// The next cover, and the ground behind it.
pub const COVER_MS: f32 = 233.0;
/// The clock's pill, when the assistant begins or ends.
pub const PILL_MS: f32 = 167.0;
/// The picture of an app that opens.
pub const OPENING_MS: f32 = 133.0;

/// The spokes of the sign that something takes a while, and how long each of them is
/// the brightest, ms: once around in a second.
pub const SPOKES: u32 = 8;
const SPOKE_MS: u64 = 125;

/// How fast a page settles: 2 % of its way are left after about 280 ms.
const SPRING: f32 = std::f32::consts::TAU / 0.30;
/// How fast a list that was let go slows down, per second.
const FRICTION: f32 = 3.2;
/// Less than this in one picture is not seen, px.
const STILL: f32 = 0.5;
/// The way of a finger that counts for its speed, ms.
const TRAIL_MS: u64 = 100;

/// Fast at first, then slowly to its end.
fn ease(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// How much of a change that began at `since` is done. The picture that begins it
/// already shows its first step.
fn done(since: u64, ms: f32, now: u64) -> f32 {
    let gone = now.saturating_sub(since) as f32 + STEP_MS;
    // The last step may miss its time by less than a millisecond.
    if gone + 1.0 >= ms {
        1.0
    } else {
        ease(gone / ms)
    }
}

/// How much one sees of the picture of an app that opens; it appears at `from`.
pub fn opening(from: u64, now: u64) -> f32 {
    if now < from {
        0.0
    } else {
        done(from, OPENING_MS, now)
    }
}

/// A share that goes to its end in a given time, from where it is.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Glide {
    from: f32,
    to: f32,
    since: u64,
    ms: f32,
}

impl Glide {
    const fn rest(at: f32) -> Self {
        Self {
            from: at,
            to: at,
            since: 0,
            ms: 1.0,
        }
    }

    const fn begin(since: u64, ms: f32) -> Self {
        Self {
            from: 0.0,
            to: 1.0,
            since,
            ms,
        }
    }

    fn at(&self, now: u64) -> f32 {
        if self.from == self.to {
            return self.to;
        }
        self.from + (self.to - self.from) * done(self.since, self.ms, now)
    }

    fn aim(&mut self, to: f32, ms: f32, now: u64) {
        if to != self.to {
            *self = Self {
                from: self.at(now),
                to,
                since: now,
                ms,
            };
        }
    }

    fn moves(&self, now: u64) -> bool {
        self.at(now) != self.to
    }
}

/// Where a finger was in the last moments, for the speed it lets go with.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Trail(Vec<(u64, f32)>);

impl Trail {
    pub(crate) fn add(&mut self, now: u64, at: f32) {
        self.0.retain(|(ms, _)| ms + TRAIL_MS >= now && *ms < now);
        self.0.push((now, at));
    }

    /// What it moved ends there: the last place is this one.
    pub(crate) fn ends_at(&mut self, end: f32) {
        if let Some((_, at)) = self.0.last_mut() {
            *at = end;
        }
    }

    /// Px a second; none when the finger rested before it was lifted.
    pub(crate) fn speed(&self, now: u64) -> f32 {
        let (Some(first), Some(last)) = (self.0.first(), self.0.last()) else {
            return 0.0;
        };
        if first == last || now > last.0 + TRAIL_MS {
            return 0.0;
        }
        (last.1 - first.1) * 1_000.0 / (last.0 - first.0).max(8) as f32
    }

    /// When it was seen last, ms.
    pub(crate) fn last(&self) -> Option<u64> {
        self.0.last().map(|(ms, _)| *ms)
    }
}

/// A page on its way to its place. It takes over the speed of the finger and never
/// swings past the place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Spring {
    to: f32,
    off: f32,
    speed: f32,
    since: u64,
}

impl Spring {
    pub(crate) fn new(from: f32, to: f32, speed: f32, since: u64) -> Self {
        let off = from - to;
        // Faster than this it would run past.
        let most = SPRING * off.abs();
        let speed = if off > 0.0 {
            speed.max(-most)
        } else {
            speed.min(most)
        };
        let speed = if off == 0.0 { 0.0 } else { speed };
        Self {
            to,
            off,
            speed,
            since,
        }
    }

    pub(crate) fn to(&self) -> f32 {
        self.to
    }

    pub(crate) fn at(&self, now: u64) -> f32 {
        let t = seconds(self.since, now);
        self.to + (self.off + (self.speed + SPRING * self.off) * t) * (-SPRING * t).exp()
    }

    /// What is left can not be seen any more.
    pub(crate) fn rests(&self, now: u64) -> bool {
        let left = (self.at(now) - self.to).abs();
        let next = (self.at(now + STEP_MS as u64) - self.to).abs();
        left < STILL && next < STILL
    }
}

/// A list that was let go.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Roll {
    from: f32,
    speed: f32,
    since: u64,
}

impl Roll {
    pub(crate) fn new(from: f32, speed: f32, since: u64) -> Self {
        Self { from, speed, since }
    }

    pub(crate) fn at(&self, now: u64) -> f32 {
        let t = seconds(self.since, now);
        self.from + self.speed / FRICTION * (1.0 - (-FRICTION * t).exp())
    }

    pub(crate) fn rests(&self, now: u64) -> bool {
        let speed = self.speed * (-FRICTION * seconds(self.since, now)).exp();
        speed.abs() * STEP_MS / 1_000.0 < STILL
    }
}

fn seconds(since: u64, now: u64) -> f32 {
    now.saturating_sub(since) as f32 / 1_000.0
}

/// Something that dissolves into the next. The next one waits until the last change
/// is done: three of them at once would be a blur.
#[derive(Debug, Clone)]
pub(crate) struct Cross<T> {
    before: Option<T>,
    shown: Option<T>,
    share: Glide,
    /// The picture it was shown in last.
    seen: u64,
}

impl<T> Default for Cross<T> {
    fn default() -> Self {
        Self {
            before: None,
            shown: None,
            share: Glide::rest(1.0),
            seen: 0,
        }
    }
}

impl<T: Clone + PartialEq> Cross<T> {
    /// What is shown now, or was last.
    pub(crate) fn shown(&self) -> Option<&T> {
        self.shown.as_ref()
    }

    /// Shows `next`: what was there before, what is there now, and how much of it.
    pub(crate) fn show(&mut self, next: T, ms: f32, motion: &mut Motion) -> (T, T, f32) {
        let now = motion.now;
        let fresh = motion.instant || self.seen + 1 < motion.frame;
        self.seen = motion.frame;
        if fresh || self.shown.is_none() {
            (self.shown, self.before) = (Some(next.clone()), None);
            self.share = Glide::rest(1.0);
        } else if self.shown.as_ref() != Some(&next) && !self.share.moves(now) {
            self.before = self.shown.replace(next.clone());
            self.share = Glide::begin(now, ms);
        }
        let share = motion.watch(self.share);
        let shown = self.shown.clone().unwrap_or(next);
        let before = self.before.clone().unwrap_or_else(|| shown.clone());
        (before, shown, share)
    }
}

/// Which page of ours one sees.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Place {
    /// How deep it is: the screens, then the steps inside the last one.
    pub depth: (usize, usize),
    pub screen: Screen,
    pub page: SettingsPage,
    /// What is open on that screen.
    pub part: String,
    /// It has tabs at its top: between two of them the content is cut.
    pub tabs: bool,
    /// It is a call: that is there at once, and gone at once, whatever was there
    /// before or comes after it.
    pub call: bool,
}

/// A card that comes from an edge and goes back to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardKey {
    /// The assistant's answer.
    Assistant,
    /// The question about a destination.
    Arrival,
    /// The question about a usual place.
    Place,
    /// A call that rings.
    Call,
    /// A message, by the time it came and its place among those of that time.
    Toast(u64, usize),
}

/// The edge a card belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Top,
    Bottom,
}

#[derive(Debug)]
struct Card {
    key: CardKey,
    share: Glide,
    edge: Edge,
    /// What was drawn last. It goes away as it was.
    shapes: Vec<Shape>,
    seen: bool,
}

/// Where the next turn is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnPlace {
    /// In the side bar.
    Bar,
    /// Above the icons of the home screen.
    Home,
}

/// Something that takes another place among others of its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Settled(egui::Id);

#[derive(Debug, Clone, Copy)]
struct Settling {
    place: egui::Pos2,
    off: Vec2,
    share: Glide,
    seen: u64,
}

/// What moves on the screen now.
#[derive(Debug)]
pub struct Motion {
    now: u64,
    /// Counts the pictures.
    frame: u64,
    /// Screen pixels per design pixel.
    scale: f32,
    /// Fades only.
    reduced: bool,
    /// Everything is at its end at once.
    instant: bool,
    moving: bool,
    /// When a picture is needed although nothing moves before that, ms.
    wake: Option<u64>,
    place: Option<Place>,
    screen: Glide,
    /// Where the screen comes from: 1 is the right, -1 the left.
    from: f32,
    pill: Option<Glide>,
    /// How much one sees of the next turn in each [`TurnPlace`], and the picture it
    /// was asked for last.
    turns: [(Glide, u64); 2],
    /// How small the icon in the hand is: 1 is the size of the side bar.
    held: Glide,
    cards: Vec<Card>,
    /// The picture the cards were drawn in last.
    cards_seen: u64,
    settling: HashMap<Settled, Settling>,
    /// Where all of it is drawn.
    area: Rect,
}

impl Default for Motion {
    fn default() -> Self {
        Self {
            now: 0,
            frame: 0,
            scale: 1.0,
            reduced: false,
            instant: false,
            moving: false,
            wake: None,
            place: None,
            screen: Glide::rest(1.0),
            from: 1.0,
            pill: None,
            turns: [(Glide::rest(0.0), 0); 2],
            held: Glide::rest(0.0),
            cards: Vec::new(),
            cards_seen: 0,
            settling: HashMap::new(),
            area: Rect::NOTHING,
        }
    }
}

impl Motion {
    /// The time of the picture that is drawn now, ms.
    pub(crate) fn now(&self) -> u64 {
        self.now
    }

    /// Sets the time without a new picture.
    pub(crate) fn set_now(&mut self, now: u64) {
        self.now = now;
    }

    /// A new picture begins.
    pub(crate) fn begin(&mut self, now: u64, scale: f32, reduced: bool) {
        self.now = now;
        self.frame += 1;
        self.scale = scale;
        self.reduced = reduced;
        self.moving = false;
        self.wake = None;
    }

    /// Tells where the screen is. On one of another size everything is simply there.
    pub(crate) fn fit(&mut self, area: Rect) {
        if self.area != area {
            self.area = area;
            self.settling.clear();
        }
    }

    /// Shows everything at its end at once, or not any more.
    #[cfg(test)]
    pub(crate) fn set_instant(&mut self, on: bool) {
        self.instant = on;
    }

    pub(crate) fn reduced(&self) -> bool {
        self.reduced
    }

    /// Something of its own moves: the next picture is needed soon.
    pub(crate) fn moves(&mut self) {
        self.moving = true;
    }

    /// A picture is needed `ms` from now.
    pub(crate) fn wake_in(&mut self, ms: u64) {
        let at = self.now + ms.max(1);
        self.wake = Some(self.wake.map_or(at, |wake| wake.min(at)));
    }

    /// How long until the next picture; `None` when all is at rest.
    pub(crate) fn wait(&self) -> Option<Duration> {
        let wake = self.wake.map(|at| at.saturating_sub(self.now).max(1));
        let wake = wake.map(Duration::from_millis);
        if self.moving {
            Some(wake.map_or(STEP, |wake| wake.min(STEP)))
        } else {
            wake
        }
    }

    fn watch(&mut self, share: Glide) -> f32 {
        self.moving |= share.moves(self.now);
        share.at(self.now)
    }

    fn way(&self, px: f32) -> f32 {
        if self.reduced { 0.0 } else { px * self.scale }
    }

    /// Tells which page is drawn, or that none of ours is seen. Its way in begins
    /// when it is another one than before.
    pub(crate) fn show(&mut self, place: Option<Place>) {
        if place == self.place {
            return;
        }
        let before = std::mem::replace(&mut self.place, place);
        self.screen = Glide::rest(1.0);
        let (Some(before), Some(place)) = (before, &self.place) else {
            // It was covered: it is simply there.
            return;
        };
        let tabs = before.screen == place.screen && before.tabs && place.tabs;
        if self.instant || tabs || before.call || place.call {
            return;
        }
        let back = place.depth < before.depth;
        self.from = if back { -1.0 } else { 1.0 };
        let ms = if back { BACK_MS } else { DEEPER_MS };
        self.screen = Glide::begin(self.now, ms);
    }

    /// Moves and fades the page that was drawn since `mark`.
    pub(crate) fn enter(&mut self, ui: &Ui, mark: ShapeIdx) {
        let share = self.watch(self.screen);
        let by = vec2(self.way(SCREEN_WAY) * self.from * (1.0 - share), 0.0);
        shift(ui, mark, by, share);
    }

    /// How much of its colour the clock's pill has while the assistant works.
    pub(crate) fn pill(&mut self, active: bool) -> f32 {
        let to = f32::from(u8::from(active));
        let (now, instant) = (self.now, self.instant);
        let pill = self.pill.get_or_insert(Glide::rest(to));
        if instant {
            *pill = Glide::rest(to);
        }
        pill.aim(to, PILL_MS, now);
        let pill = *pill;
        self.watch(pill)
    }

    /// How much one sees of the next turn. It is there or gone at once when its place
    /// was not on the screen before, or is taken by something else (`at_once`).
    pub(crate) fn turn(&mut self, place: TurnPlace, on: bool, at_once: bool) -> f32 {
        let to = f32::from(u8::from(on));
        let (share, seen) = &mut self.turns[place as usize];
        let covered = *seen + 1 < self.frame;
        *seen = self.frame;
        if covered || at_once || self.instant {
            *share = Glide::rest(to);
        }
        let ms = if on { CARD_IN_MS } else { CARD_OUT_MS };
        share.aim(to, ms, self.now);
        let share = *share;
        self.watch(share)
    }

    /// How far something is from its place that comes from the top edge.
    pub(crate) fn below_top(&self, share: f32) -> Vec2 {
        self.to_edge(Edge::Top, share)
    }

    /// How far the icon in the hand is from its size in the launcher (0) to the one
    /// of the side bar (1).
    pub(crate) fn held(&mut self, small: bool, at_once: bool) -> f32 {
        let to = f32::from(u8::from(small));
        if at_once || self.instant || self.reduced {
            self.held = Glide::rest(to);
        }
        self.held.aim(to, HELD_MS, self.now);
        self.watch(self.held)
    }

    /// How much one sees of something that stays for `stay` ms after `since` and then
    /// fades.
    pub(crate) fn lingers(&mut self, since: u64, stay: u64, fade: f32) -> f32 {
        let age = self.now.saturating_sub(since);
        if self.instant {
            return 0.0;
        }
        if age < stay {
            self.wake_in(stay - age);
            return 1.0;
        }
        let share = 1.0 - (age - stay) as f32 / fade;
        self.moving |= share > 0.0;
        share.max(0.0)
    }

    /// Where the pill of the chosen tab is, from its place, and how much one sees.
    pub(crate) fn tab(&mut self, tabs: &str, place: egui::Pos2) -> (Vec2, f32) {
        let key = Settled(egui::Id::unique(("tab", tabs)));
        self.settle(key, place, TAB_MS, true)
    }

    /// The same for an icon of the launcher. It moves only while apps are arranged.
    pub(crate) fn icon(&mut self, app: &AppId, place: egui::Pos2, moves: bool) -> (Vec2, f32) {
        let key = Settled(egui::Id::unique(("icon", app)));
        self.settle(key, place, ROOM_MS, moves)
    }

    /// The same for an app of the side bar. One that was not in the picture before is
    /// at once at its place, and so is one that does not move (`moves`).
    pub(crate) fn bar_icon(&mut self, app: &AppId, place: egui::Pos2, moves: bool) -> (Vec2, f32) {
        let key = Settled(egui::Id::unique(("bar-icon", app)));
        self.settle(key, place, ROOM_MS, moves)
    }

    fn settle(&mut self, key: Settled, place: egui::Pos2, ms: f32, moves: bool) -> (Vec2, f32) {
        let (now, frame, most) = (self.now, self.frame, self.way(MOST));
        let before = self.settling.get(&key).copied();
        let known = before.filter(|s| moves && !self.instant && s.seen + 1 >= frame);
        let mut settling = known.unwrap_or(Settling {
            place,
            off: Vec2::ZERO,
            share: Glide::rest(1.0),
            seen: frame,
        });
        settling.seen = frame;
        if settling.place != place {
            // From where it is, or from as near as a short way allows.
            let at = settling.place + settling.off * (1.0 - settling.share.at(now));
            let way = at - place;
            settling.off = way * (most / way.length().max(0.01)).min(1.0);
            settling.place = place;
            settling.share = Glide::begin(now, ms);
        }
        self.settling.insert(key, settling);
        let share = self.watch(settling.share);
        ((settling.off * (1.0 - share)).round(), share)
    }

    /// How much one sees of a page of the launcher that turned at `since`.
    pub(crate) fn turned(&mut self, since: u64) -> f32 {
        if self.instant {
            return 1.0;
        }
        self.watch(Glide::begin(since, TURN_MS))
    }

    /// The spoke of the waiting sign that is the brightest now, of [`SPOKES`]. It steps
    /// on, so it needs few pictures.
    pub(crate) fn spoke(&mut self) -> u32 {
        if self.reduced {
            return 0;
        }
        self.wake_in(SPOKE_MS - self.now % SPOKE_MS);
        (self.now / SPOKE_MS % u64::from(SPOKES)) as u32
    }

    /// Keeps a place below the cards for those that go away.
    pub(crate) fn begin_cards(&mut self, ui: &Ui) -> ShapeIdx {
        if self.cards_seen + 1 < self.frame {
            // They were covered: what was there then does not go away now.
            self.cards.clear();
        }
        self.cards_seen = self.frame;
        for card in &mut self.cards {
            card.seen = false;
        }
        ui.painter().add(Shape::Noop)
    }

    /// Moves and fades the card that was drawn since `mark`. Over a map (`still`)
    /// nothing moves.
    pub(crate) fn card(&mut self, ui: &Ui, key: CardKey, edge: Edge, mark: ShapeIdx, still: bool) {
        let now = self.now;
        let place = match self.cards.iter().position(|c| c.key == key) {
            Some(place) => place,
            None => {
                self.cards.push(Card {
                    key,
                    share: Glide::rest(0.0),
                    edge,
                    shapes: Vec::new(),
                    seen: true,
                });
                self.cards.len() - 1
            }
        };
        let at_once = still || self.instant;
        let card = &mut self.cards[place];
        card.share.aim(1.0, CARD_IN_MS, now);
        if at_once {
            card.share = Glide::rest(1.0);
        }
        (card.seen, card.edge) = (true, edge);
        card.shapes = drawn(ui, mark);
        let share = card.share;
        let share = self.watch(share);
        shift(ui, mark, self.to_edge(edge, share), share);
    }

    /// Draws the cards that go away, in the place that was kept for them.
    pub(crate) fn end_cards(&mut self, ui: &Ui, kept: ShapeIdx, still: bool) {
        let now = self.now;
        if still || self.instant {
            self.cards.retain(|card| card.seen);
            return;
        }
        let mut leaving = Vec::new();
        let mut cards = std::mem::take(&mut self.cards);
        cards.retain_mut(|card| {
            if card.seen {
                return true;
            }
            card.share.aim(0.0, CARD_OUT_MS, now);
            let share = self.watch(card.share);
            if share <= 0.0 {
                return false;
            }
            let by = self.to_edge(card.edge, share);
            for shape in &card.shapes {
                let mut shape = shape.clone();
                shape.translate(by);
                fade(&mut shape, share);
                leaving.push(shape);
            }
            true
        });
        self.cards = cards;
        if !leaving.is_empty() {
            ui.painter().set(kept, Shape::Vec(leaving));
        }
    }

    /// How far a card is from its place.
    fn to_edge(&self, edge: Edge, share: f32) -> Vec2 {
        let way = (self.way(CARD_WAY) * (1.0 - share)).round();
        match edge {
            Edge::Top => vec2(0.0, -way),
            Edge::Bottom => vec2(0.0, way),
        }
    }
}

/// The end of what has been drawn so far.
pub(crate) fn mark(ui: &Ui) -> ShapeIdx {
    mark_on(ui.painter())
}

/// The same for what `painter` draws on.
pub(crate) fn mark_on(painter: &Painter) -> ShapeIdx {
    let layer = painter.layer_id();
    painter.ctx().graphics_mut(|g| g.entry(layer).next_idx())
}

/// Stretches what was drawn since `mark` around `middle`.
pub(crate) fn scale(painter: &Painter, mark: ShapeIdx, middle: Pos2, by: f32) {
    if by == 1.0 {
        return;
    }
    let all = TSTransform::new(middle.to_vec2() * (1.0 - by), by);
    painter.ctx().graphics_mut(|g| {
        let list = g.entry(painter.layer_id());
        for i in mark.0..list.next_idx().0 {
            list.mutate_shape(ShapeIdx(i), |clipped| clipped.shape.transform(all));
        }
    });
}

/// What was drawn since `mark`.
fn drawn(ui: &Ui, mark: ShapeIdx) -> Vec<Shape> {
    let layer = ui.layer_id();
    ui.ctx().graphics(|g| {
        let list = g.get(layer);
        let shapes = list.map(|list| list.all_entries().skip(mark.0));
        let shapes = shapes.into_iter().flatten();
        shapes.map(|s| s.shape.clone()).collect()
    })
}

/// Moves what was drawn since `mark` by whole pixels, inside the picture of `ui`,
/// and leaves a `share` of it to see.
pub(crate) fn shift(ui: &Ui, mark: ShapeIdx, by: Vec2, share: f32) {
    let by = by.round();
    if by == Vec2::ZERO && share >= 1.0 {
        return;
    }
    let (layer, bounds) = (ui.layer_id(), ui.clip_rect());
    ui.ctx().graphics_mut(|g| {
        let list = g.entry(layer);
        for i in mark.0..list.next_idx().0 {
            list.mutate_shape(ShapeIdx(i), |clipped| {
                clipped.shape.translate(by);
                let clip: Rect = clipped.clip_rect.translate(by);
                clipped.clip_rect = clip.intersect(bounds);
                fade(&mut clipped.shape, share);
            });
        }
    });
}

/// Leaves a `share` of a shape to see.
fn fade(shape: &mut Shape, share: f32) {
    if share >= 1.0 {
        return;
    }
    match shape {
        Shape::Vec(shapes) => shapes.iter_mut().for_each(|s| fade(s, share)),
        // Its letters are shared with the text that is kept from picture to picture.
        Shape::Text(text) => text.opacity_factor *= share,
        shape => egui::epaint::shape_transform::adjust_colors(shape, move |colour| {
            if *colour != Color32::PLACEHOLDER {
                *colour = colour.gamma_multiply(share);
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY: [f32; 11] = [
        DEEPER_MS,
        BACK_MS,
        TAB_MS,
        TURN_MS,
        ROOM_MS,
        HELD_MS,
        CARD_IN_MS,
        CARD_OUT_MS,
        COVER_MS,
        PILL_MS,
        OPENING_MS,
    ];

    #[test]
    fn a_change_begins_at_once_and_ends_in_time() {
        for ms in EVERY {
            let share = Glide::begin(1_000, ms);
            let first = share.at(1_000);
            assert!(first > 0.0 && first < 1.0, "{ms}: {first}");
            let mut last = first;
            for now in 1_001..1_000 + ms as u64 {
                assert!(share.at(now) >= last);
                last = share.at(now);
            }
            assert!(!share.moves(1_000 + ms as u64), "{ms}");
            assert_eq!(share.at(1_000 + ms as u64), 1.0);
        }
        // Nothing moves further than allowed.
        const { assert!(SCREEN_WAY <= MOST && CARD_WAY <= MOST) };
    }

    #[test]
    fn a_change_that_is_called_back_does_not_jump() {
        let mut share = Glide::begin(0, 233.0);
        let before = share.at(66);
        share.aim(0.0, 133.0, 67);
        assert!(share.at(67) <= before && share.at(67) > 0.2 * before);
        let same = share;
        share.aim(0.0, 133.0, 90);
        assert_eq!(share, same, "the same end does not start it again");
        assert_eq!(share.at(200), 0.0);
    }

    #[test]
    fn a_page_goes_on_with_its_speed_and_never_past_its_place() {
        for speed in [-9_000.0, -900.0, 0.0, 900.0, 3_000.0, 20_000.0] {
            for from in [10.0, 300.0, 700.0, 1_300.0] {
                let spring = Spring::new(from, 1_000.0, speed, 500);
                assert!((spring.at(500) - from).abs() < 0.01);
                let side = (from - 1_000.0).signum();
                let mut at = 500;
                while !spring.rests(at) {
                    let off = (spring.at(at) - 1_000.0) * side;
                    assert!(off > -STILL, "{from} at {speed}: {off} at {at}");
                    at += 1;
                    assert!(at < 1_300, "{from} at {speed} never rests");
                }
                // Afterwards it stays there.
                for later in at..at + 500 {
                    assert!((spring.at(later) - 1_000.0).abs() < STILL);
                }
            }
        }
        // The first moment has the speed of the finger.
        let spring = Spring::new(950.0, 1_000.0, 900.0, 0);
        let speed = (spring.at(1) - 950.0) * 1_000.0;
        assert!((speed - 900.0).abs() < 30.0, "{speed}");
    }

    #[test]
    fn a_list_rolls_out_wherever_its_pictures_fall() {
        let roll = Roll::new(100.0, 2_000.0, 0);
        assert_eq!(roll.at(0), 100.0);
        let mut now = 0;
        while !roll.rests(now) {
            now += 1;
        }
        assert!((1_000..2_500).contains(&now), "{now}");
        assert!(roll.at(now) < 100.0 + 2_000.0 / FRICTION);
        // It lost as much speed as 3.2 per second takes.
        let speed = (roll.at(1_001) - roll.at(1_000)) * 1_000.0;
        assert!((speed - 2_000.0 * (-3.2_f32).exp()).abs() < 15.0, "{speed}");
    }

    #[test]
    fn a_finger_that_rested_has_no_speed() {
        let mut trail = Trail::default();
        for i in 0..5 {
            trail.add(i * 20, i as f32 * 20.0);
        }
        assert!((trail.speed(80) - 1_000.0).abs() < 1.0);
        assert_eq!(trail.speed(300), 0.0);
        // Held still, and then lifted.
        trail.add(250, 80.0);
        assert_eq!(trail.speed(255), 0.0);
        assert_eq!(Trail::default().speed(0), 0.0);
    }

    #[test]
    fn a_change_waits_for_the_one_before() {
        let mut motion = Motion::default();
        let mut cross = Cross::default();
        let mut show = |now, what: u8| {
            motion.begin(now, 1.0, false);
            let seen = cross.show(what, COVER_MS, &mut motion);
            (seen, motion.wait())
        };
        assert_eq!(show(0, 1), ((1, 1, 1.0), None));
        let ((before, next, share), wait) = show(33, 2);
        assert_eq!((before, next, wait), (1, 2, Some(STEP)));
        assert!(share > 0.0 && share < 1.0);
        assert_eq!(show(66, 3).0.1, 2);
        assert_eq!(show(266, 3).0.1, 3);
        assert_eq!(show(500, 3), ((2, 3, 1.0), None));
    }

    #[test]
    fn icons_and_pills_come_a_short_way() {
        let mut motion = Motion::default();
        motion.begin(0, 1.0, false);
        let place = |x: f32| egui::pos2(x, 0.0);
        assert_eq!(motion.tab("t", place(0.0)), (Vec2::ZERO, 1.0));
        motion.begin(33, 1.0, false);
        let (off, share) = motion.tab("t", place(900.0));
        assert!(off.x < 0.0 && off.x >= -MOST && share < 1.0, "{off:?}");
        motion.begin(66, 1.0, false);
        let before = 900.0 + motion.tab("t", place(900.0)).0.x;
        motion.begin(67, 1.0, false);
        let after = 860.0 + motion.tab("t", place(860.0)).0.x;
        assert!((after - before).abs() < 30.0, "{before} {after}");
        motion.begin(400, 1.0, false);
        assert_eq!(motion.tab("t", place(860.0)), (Vec2::ZERO, 1.0));
        assert_eq!(motion.wait(), None);
        // Not drawn for a while: it is simply there.
        motion.begin(433, 1.0, false);
        motion.begin(466, 1.0, false);
        assert_eq!(motion.tab("t", place(0.0)), (Vec2::ZERO, 1.0));
    }
}
