//! Lists under the finger: they follow it, roll on when it is lifted, and stand
//! still at their ends. The lists of the music and all others move by this code.
//!
//! A finger that moved a list, or stopped one that rolled, taps nothing. It counts as
//! moving from the same distance on from which egui no longer takes it for a tap.

use std::ops::Range;

use egui::{Pos2, Rect, Vec2, pos2};

use crate::app::ShellApp;
use crate::motion::{Motion, Roll, Trail};
use crate::screen::grid::{EDGE, Pen, area};
use crate::sizes::{MIN_TOUCH, frame, lists};

/// Lower edge of the tabs, or of the title, of a screen: a list goes out of sight
/// there.
pub(crate) const TOP_BAR: f32 = frame::TITLE_CY + lists::MINI_HEIGHT / 2.0 + 3.0;

/// The bar beside a list without arrows: how long it stays after the last movement,
/// and how long it fades, ms.
const BAR_MS: u64 = 900;
const BAR_FADE_MS: f32 = 300.0;
/// Its width, from its left side to the edge of the screen, and its least height.
const BAR_WIDE: f32 = 6.0;
const BAR_RIGHT: f32 = 15.0;
const BAR_LEAST: f32 = 60.0;

/// What moves a list, in design pixels.
#[derive(Debug, Clone, PartialEq)]
enum By {
    /// The finger, and where it was last.
    Finger(Pos2, Trail),
    /// The roll after it.
    Itself(Roll),
}

/// Lists that a finger can move, one of them at a time.
pub(crate) trait Lists {
    type Key: Copy + PartialEq;
    /// How far this one is moved.
    fn place(&mut self, key: Self::Key) -> &mut f32;
    /// It moves to the side, and not up and down.
    fn sideways(key: Self::Key) -> bool;
}

/// Which of the lists moves now, and by what.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Rolling<K> {
    moving: Option<(K, By)>,
    /// The finger that is down stopped a roll: it taps nothing.
    caught: bool,
    /// The finger that is down came down on a card over the lists.
    on_card: bool,
}

impl<K> Default for Rolling<K> {
    fn default() -> Self {
        Self {
            moving: None,
            caught: false,
            on_card: false,
        }
    }
}

/// Where a finger moves something.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ground<'a> {
    /// In design pixels.
    pub list: Rect,
    /// From here on it is no tap, in window pixels.
    pub slop: f32,
    /// Something lies over the lists and has the finger.
    pub covered: bool,
    /// The cards over the lists in the last picture, in window pixels.
    pub cards: &'a [Rect],
}

impl<K: Copy + PartialEq> Rolling<K> {
    /// Something rolls on by itself.
    pub(crate) fn rolls(&self) -> bool {
        matches!(self.moving, Some((_, By::Itself(_))))
    }

    /// The finger that is down only stopped a list.
    pub(crate) fn caught(&self) -> bool {
        self.caught
    }

    /// Everything stays where it is.
    pub(crate) fn stop(&mut self) {
        self.moving = None;
    }

    /// Moves the lists by the finger, or lets them roll on. `which` names the one for
    /// a finger that came down at a place of the window and has moved so far.
    pub(crate) fn follow<L: Lists<Key = K>>(
        &mut self,
        pen: &Pen<'_>,
        motion: &mut Motion,
        ground: Ground<'_>,
        lists: &mut L,
        which: impl Fn(Pos2, Vec2) -> K,
    ) {
        let now = motion.now();
        let (pressed, down, released, origin, at) = pen.ui.input(|i| {
            let p = &i.pointer;
            let (pressed, released) = (p.primary_pressed(), p.primary_released());
            let (origin, at) = (p.press_origin(), p.latest_pos());
            (pressed, p.primary_down(), released, origin, at)
        });
        let list = pen.g.rect(ground.list);
        let on = |r: &Rect| origin.is_some_and(|origin| r.contains(origin));
        if pressed {
            // It stays so when the card goes or another one comes.
            self.on_card = ground.cards.iter().any(on);
        }
        let covered = ground.covered || self.on_card;
        // A finger beside the list does not stop it.
        let on_list = !covered && on(&list);
        if pressed {
            self.caught = on_list && self.rolls();
        } else if self.caught && !down {
            // The targets are back in the picture after the one it is lifted in.
            self.caught = released;
            pen.ui.ctx().request_repaint();
        }
        let held = down && !covered && (on_list || !self.rolls());
        if let (true, Some(origin), Some(at)) = (held, origin, at) {
            let moved = at - origin;
            match &mut self.moving {
                Some((key, By::Finger(last, trail))) => {
                    let by = (*last - at) / pen.g.px(1.0);
                    let place = lists.place(*key);
                    *place += if L::sideways(*key) { by.x } else { by.y };
                    trail.add(now, *place);
                    *last = at;
                }
                _ if on_list => {
                    // A finger that comes down stops the roll.
                    self.moving = None;
                    if moved.length() > ground.slop {
                        let key = which(origin, moved);
                        let mut trail = Trail::default();
                        trail.add(now, *lists.place(key));
                        self.moving = Some((key, By::Finger(at, trail)));
                    }
                }
                _ => {}
            }
        } else if let Some((key, by)) = &mut self.moving {
            let place = lists.place(*key);
            if let By::Finger(_, trail) = by {
                let since = trail.last().unwrap_or(now);
                *by = By::Itself(Roll::new(*place, trail.speed(now), since));
            }
            if let By::Itself(roll) = by {
                *place = roll.at(now);
                if roll.rests(now) {
                    self.moving = None;
                } else {
                    motion.moves();
                }
            }
        }
    }

    /// Keeps a list between its ends. There it stands still.
    pub(crate) fn hold(&mut self, key: K, place: &mut f32, most: f32) {
        let end = place.clamp(0.0, most.max(0.0));
        if *place != end {
            match &mut self.moving {
                Some((k, By::Itself(_))) if *k == key => self.moving = None,
                // Else a finger that slows down beyond the end would throw it back.
                Some((k, By::Finger(_, trail))) if *k == key => trail.ends_at(end),
                _ => {}
            }
        }
        *place = end;
    }
}

/// The one list of a screen that is not the music: how far it is moved.
#[derive(Debug, Default)]
pub(crate) struct List {
    y: f32,
    rolling: Rolling<()>,
    /// Where it was in the last picture that moved it, and when that was.
    moved: Option<(f32, u64)>,
    /// How far it could be moved in the last picture, and where one saw it.
    #[cfg(test)]
    last: Option<(f32, Rect)>,
}

/// A list alone.
impl Lists for f32 {
    type Key = ();
    fn place(&mut self, (): ()) -> &mut f32 {
        self
    }
    fn sideways((): ()) -> bool {
        false
    }
}

impl List {
    /// One that was moved this far, in design pixels.
    pub(crate) fn at(y: f32) -> Self {
        Self {
            y,
            ..Self::default()
        }
    }

    /// How far it is moved.
    pub(crate) fn y(&self) -> f32 {
        self.y
    }

    /// Puts it somewhere at once.
    pub(crate) fn put(&mut self, y: f32) {
        self.y = y;
        self.rolling.stop();
    }

    #[cfg(test)]
    pub(crate) fn rolls(&self) -> bool {
        self.rolling.rolls()
    }

    #[cfg(test)]
    pub(crate) fn most(&self) -> f32 {
        self.last.expect("it was drawn").0
    }

    #[cfg(test)]
    pub(crate) fn seen(&self) -> Rect {
        self.last.expect("it was drawn").1
    }
}

/// The room of a list and what is in it, in design pixels.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Frame {
    /// Where one sees it and the finger moves it.
    pub seen: Rect,
    /// Where it begins and ends when it is not moved.
    pub rest: [f32; 2],
    /// Height of what stands above the rows and moves with them.
    pub head: f32,
    /// Height of a row.
    pub row: f32,
    /// How many of them are below each other.
    pub rows: usize,
}

impl Frame {
    /// A list whose rows begin at `left` and `top` and go down to the lower edge of
    /// the screen. Moved up it is seen from `under` on.
    pub(crate) fn down(pen: &Pen<'_>, left: f32, under: f32, top: f32) -> Self {
        let end = pos2(pen.g.width, pen.g.height);
        Self {
            seen: Rect::from_min_max(pos2(left - EDGE, under), end),
            rest: [top, pen.g.height - EDGE],
            head: 0.0,
            row: 1.0,
            rows: 0,
        }
    }

    /// A list that is seen in `room` only.
    pub(crate) fn within(room: Rect) -> Self {
        Self {
            seen: room,
            rest: [room.top(), room.bottom()],
            head: 0.0,
            row: 1.0,
            rows: 0,
        }
    }

    /// The same with `rows` of this height.
    pub(crate) fn of(self, row: f32, rows: usize) -> Self {
        Self { row, rows, ..self }
    }

    fn room(&self) -> f32 {
        self.rest[1] - self.rest[0]
    }

    /// How far it can be moved.
    fn most(&self) -> f32 {
        self.head + self.row * self.rows as f32 - self.room()
    }

    /// It does not fit, and has the arrows.
    pub(crate) fn is_long(&self) -> bool {
        self.most() > 0.5
    }

    /// Where the arrows move it: the row that was cut comes to the top, or to the
    /// bottom on the way up.
    fn turned(&self, y: f32, by: i32) -> f32 {
        let row = |n: f32| self.head + self.row * n;
        let to = if by > 0 {
            let cut = ((y + self.room() - self.head) / self.row + 0.001).floor();
            // One that is higher than the room goes on by the room.
            let to = row(cut);
            if to > y + 1.0 { to } else { y + self.room() }
        } else {
            let first = ((y - self.head) / self.row - 0.001).ceil();
            row(first - (self.room() / self.row).floor().max(1.0))
        };
        to.clamp(0.0, self.most().max(0.0))
    }
}

/// A list as it lies in this picture.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Lying {
    frame: Frame,
    /// Where its upper end is now. That can be above the screen.
    pub top: f32,
    /// See [`Frame::seen`], without the arrows.
    pub seen: Rect,
    caught: bool,
}

impl Lying {
    /// Where the first row begins.
    pub(crate) fn first(&self) -> f32 {
        self.top + self.frame.head
    }

    /// The rows of which one sees something.
    pub(crate) fn shown(&self) -> Range<usize> {
        let at = |y: f32| ((y - self.first()) / self.frame.row).max(0.0);
        let end = (at(self.seen.bottom()).ceil() as usize).min(self.frame.rows);
        (at(self.seen.top()).floor() as usize).min(end)..end
    }

    /// The same for `count` things that stand in two columns.
    pub(crate) fn shown_pairs(&self, count: usize) -> Range<usize> {
        let rows = self.shown();
        (rows.start * 2).min(count)..(rows.end * 2).min(count)
    }

    /// The part of `r` that takes a tap: none when it is cut too short, or when the
    /// finger only stopped the list.
    pub(crate) fn reach(&self, r: Rect) -> Option<Rect> {
        let part = r.intersect(self.seen);
        let high = part.height() + 0.5 >= r.height().min(MIN_TOUCH);
        (high && part.width() > 0.0 && !self.caught).then_some(part)
    }
}

impl ShellApp {
    /// Something lies over the lists and has the finger.
    pub(crate) fn lists_are_covered(&self) -> bool {
        self.assistant_open || self.type_sheet.is_some() || self.setup.is_some()
    }

    /// Moves the list of this screen by the finger and by its arrows, which stand at
    /// `arrows` or else at their usual places.
    pub(crate) fn roll_list(
        &mut self,
        pen: &Pen<'_>,
        frame: Frame,
        arrows: Option<[Pos2; 2]>,
    ) -> Lying {
        let (long, most) = (frame.is_long(), frame.most());
        let places = arrows.unwrap_or_else(|| {
            let left = pen.g.width - lists::ARROW_HIT;
            lists::ARROW_CY.map(|cy| pos2(left, cy))
        });
        let mut seen = frame.seen;
        if long {
            seen.max.x = seen.max.x.min(places[0].x).min(places[1].x);
        }
        self.move_list(pen, seen, most);
        let List { y, rolling, .. } = &mut self.list;
        if long {
            let by = pen.arrows_at(places, *y > 0.5, *y < most - 0.5);
            if by != 0 {
                rolling.stop();
                *y = frame.turned(*y, by);
            }
        }
        self.lying(frame, seen)
    }

    /// The same without arrows. While it moves, and for a moment after that and after
    /// it came, a thin bar at the right edge says how much there is, if `bar`.
    pub(crate) fn roll_page(&mut self, pen: &Pen<'_>, frame: Frame, bar: bool) -> Lying {
        let most = frame.most();
        self.move_list(pen, frame.seen, most);
        let (y, now) = (self.list.y, self.motion.now());
        let since = match self.list.moved {
            Some((at, since)) if (at - y).abs() < 0.1 => since,
            _ => now,
        };
        self.list.moved = Some((y, since));
        if bar && frame.is_long() {
            let share = self.motion.lingers(since, BAR_MS, BAR_FADE_MS);
            if share > 0.0 {
                let track = [frame.seen.top() + EDGE, frame.seen.bottom() - EDGE];
                let room = track[1] - track[0];
                let part = frame.room() / (frame.room() + most);
                let high = (room * part).max(BAR_LEAST).min(room);
                let top = track[0] + (room - high) * (y / most);
                let r = area(pen.g.width - BAR_RIGHT, top, BAR_WIDE, high);
                let ink = pen.p.text_dim.gamma_multiply(0.7 * share);
                pen.fill(r, BAR_WIDE / 2.0, ink);
            }
        }
        self.lying(frame, frame.seen)
    }

    fn lying(&self, frame: Frame, seen: Rect) -> Lying {
        Lying {
            frame,
            top: frame.rest[0] - self.list.y,
            seen,
            caught: self.list.rolling.caught(),
        }
    }

    /// Moves the list by the finger, or lets it roll on.
    fn move_list(&mut self, pen: &Pen<'_>, seen: Rect, most: f32) {
        let ground = Ground {
            list: seen,
            // Whatever moves the list is no tap for egui.
            slop: pen.ui.ctx().options(|o| o.input_options.max_click_dist),
            covered: self.lists_are_covered(),
            cards: &self.card_rects,
        };
        #[cfg(test)]
        {
            self.list.last = Some((most, seen));
        }
        let List { y, rolling, .. } = &mut self.list;
        rolling.follow(pen, &mut self.motion, ground, y, |_, _| ());
        rolling.hold((), y, most);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;

    fn frame(head: f32, rows: usize) -> Frame {
        let room = Rect::from_min_size(pos2(100.0, 100.0), vec2(500.0, 350.0));
        Frame {
            head,
            ..Frame::within(room).of(100.0, rows)
        }
    }

    #[test]
    fn the_arrows_show_every_row_whole() {
        for head in [0.0, 80.0, 390.0, 900.0] {
            for rows in [4, 5, 9, 40] {
                let f = frame(head, rows);
                let whole = |y: f32, seen: &mut Vec<usize>| {
                    let fits = |n: &usize| {
                        let top = head + 100.0 * *n as f32 - y;
                        top >= -0.5 && top + 100.0 <= f.room() + 0.5
                    };
                    seen.extend((0..rows).filter(fits));
                };
                for by in [1, -1] {
                    let end = if by > 0 { f.most() } else { 0.0 };
                    let mut y = f.most() - end;
                    let mut seen = Vec::new();
                    whole(y, &mut seen);
                    for _ in 0..60 {
                        y = f.turned(y, by);
                        whole(y, &mut seen);
                    }
                    assert!((y - end).abs() < 0.5, "{head} {rows} {by}: {y}");
                    seen.sort_unstable();
                    seen.dedup();
                    assert_eq!(seen, (0..rows).collect::<Vec<_>>(), "{head} {by}");
                }
            }
        }
    }

    #[test]
    fn a_row_that_is_cut_short_takes_no_tap() {
        let f = frame(0.0, 9);
        let lying = |y: f32, caught| Lying {
            frame: f,
            top: 100.0 - y,
            seen: f.seen,
            caught,
        };
        let row = |l: &Lying, n: usize| {
            let top = l.first() + 100.0 * n as f32;
            Rect::from_min_size(pos2(100.0, top), vec2(500.0, 100.0))
        };
        let l = lying(5.0, false);
        assert_eq!(l.shown(), 0..4);
        assert_eq!(l.shown_pairs(7), 0..7);
        let first = l.reach(row(&l, 0)).expect("95 of 100 are there");
        assert!(f.seen.contains_rect(first));
        assert!(l.reach(row(&l, 1)).is_some());
        assert_eq!(l.reach(row(&l, 3)), None, "55 of 100");
        let l = lying(5.0, true);
        assert_eq!(l.reach(row(&l, 1)), None, "the finger stopped the list");
        // Far down only what is seen is drawn.
        assert_eq!(lying(f.most(), false).shown(), 5..9);
    }

    #[test]
    fn a_list_that_fits_does_not_move() {
        for rows in [0, 1, 3] {
            assert!(!frame(0.0, rows).is_long());
        }
        assert!(frame(0.0, 4).is_long());
        let mut rolling = Rolling::<()>::default();
        let mut y = 70.0;
        rolling.hold((), &mut y, -150.0);
        assert_eq!(y, 0.0);
    }

    #[test]
    fn a_finger_that_slows_down_beyond_the_end_does_not_throw_the_list_back() {
        let most = 60.0;
        let mut rolling = Rolling::<()> {
            moving: Some(((), By::Finger(Pos2::ZERO, Trail::default()))),
            ..Rolling::default()
        };
        let mut y = 0.0;
        for (n, step) in [40.0, 30.0, 20.0, 10.0, 5.0, 2.0].into_iter().enumerate() {
            y += step;
            let Some(((), By::Finger(_, trail))) = &mut rolling.moving else {
                panic!("the finger is down");
            };
            trail.add(n as u64 * 16, y);
            rolling.hold((), &mut y, most);
        }
        assert_eq!(y, most);
        let Some(((), By::Finger(_, trail))) = &rolling.moving else {
            panic!("the finger is down");
        };
        assert!(trail.speed(80) >= 0.0, "{}", trail.speed(80));
    }
}
