//! Our own icons. Each is a drawing on a grid of 24 with a stroke of 2, round ends
//! and round corners. It is turned into a picture once per size, with 4 x 4 samples
//! per pixel, and kept as a texture; after that it costs one rectangle.
//!
//! No artwork is copied from any platform or brand: the launcher tiles for Waze and
//! Google Maps have an arrow and a folded map of our own. The contact sheets are in
//! `assets/icons`.

use std::collections::HashMap;
use std::sync::Arc;

use egui::{
    Color32, ColorImage, Context, Id, Painter, Rect, Stroke, TextureHandle, TextureOptions, pos2,
    vec2,
};

use carlink_core::nav::TurnKind;

use crate::theme;

/// Every icon the shell draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconKind {
    /// Magnifier (destination search).
    Search,
    /// Flag (the destination app).
    Flag,
    /// House.
    Home,
    /// Left chevron.
    Back,
    /// Map pin (navigation).
    Pin,
    /// Music note.
    Music,
    /// Video frame with a play triangle.
    Video,
    /// Handset.
    Phone,
    /// Sparkle (assistant).
    Assistant,
    /// Microphone.
    Mic,
    /// Microphone, crossed out.
    MicOff,
    /// Gear.
    Settings,
    /// Play triangle.
    Play,
    /// Pause bars.
    Pause,
    /// Triangle against a bar: next track.
    Next,
    /// Bar against a triangle: previous track.
    Previous,
    /// Seek back (double chevron, used for seconds, not tracks).
    Rewind,
    /// Seek forward (double chevron, used for seconds, not tracks).
    Forward,
    /// Keyboard (the type-into-app fallback).
    Keyboard,
    /// Three rows of dots (the keys of a phone).
    Keypad,
    /// Heart, filled.
    Heart,
    /// Speaker with waves.
    Volume,
    /// Speaker with a slash.
    Mute,
    /// Fuel pump.
    Fuel,
    /// Wi-Fi arcs.
    Wifi,
    /// The lowest of them: a weak network.
    WifiWeak,
    /// Two of them.
    WifiFair,
    /// A closed padlock.
    Lock,
    /// A phone with waves: linked without a wire. Not the mark of the standard.
    Bluetooth,
    /// Clock face.
    Clock,
    /// Check mark.
    Check,
    /// Cross.
    Close,
    /// Plus.
    Plus,
    /// Minus.
    Minus,
    /// Backspace key.
    Backspace,
    /// Hang up (handset tilted down with a cross).
    HangUp,
    /// Magnifier with a plus.
    Zoom,
    /// Fullscreen corners.
    Fullscreen,
    /// Two arrows that meet: a smaller picture.
    Shrink,
    /// Two arrows that part: a larger picture.
    Expand,
    /// Thermometer.
    Thermometer,
    /// Gauge.
    Gauge,
    /// Battery.
    Battery,
    /// Circle dot (status: link).
    Link,
    /// Arrow that points the way (Waze launcher tile).
    Waze,
    /// Folded map with a pin (Google Maps launcher tile).
    Maps,
    /// Four rounded squares (any other Android app on the launcher).
    App,
    /// Circular arrow (load again).
    Refresh,
    /// Two arrows that cross: random order.
    Shuffle,
    /// Arrows that go round: repeat.
    Repeat,
    /// An arrow up and one down: the other one of two calls.
    Swap,
    /// Books on a shelf: the library.
    Library,
    /// A mast with waves: a radio made from an artist or a song.
    Radio,
    /// Head and shoulders.
    Artist,
    /// A phone, upright (set up with the phone).
    Smartphone,
    /// Triangle with an exclamation mark.
    Warning,
    /// Lines with a play triangle: what plays next.
    Queue,
    /// An arrow that bounces off: a missed call.
    Missed,
    /// An arrow that comes in: they called.
    CallIn,
    /// An arrow that goes out: we called.
    CallOut,
    /// Star, filled: the favourites.
    Star,
    /// A dish that hears a satellite (Starlink launcher tile).
    Dish,
}

impl IconKind {
    /// Every kind, for tests and galleries.
    pub const ALL: &'static [IconKind] = &[
        Self::Search,
        Self::Flag,
        Self::Home,
        Self::Back,
        Self::Pin,
        Self::Music,
        Self::Video,
        Self::Phone,
        Self::Assistant,
        Self::Mic,
        Self::MicOff,
        Self::Settings,
        Self::Play,
        Self::Pause,
        Self::Next,
        Self::Previous,
        Self::Rewind,
        Self::Forward,
        Self::Keyboard,
        Self::Keypad,
        Self::Heart,
        Self::Volume,
        Self::Mute,
        Self::Fuel,
        Self::Wifi,
        Self::WifiWeak,
        Self::WifiFair,
        Self::Lock,
        Self::Bluetooth,
        Self::Clock,
        Self::Check,
        Self::Close,
        Self::Plus,
        Self::Minus,
        Self::Backspace,
        Self::HangUp,
        Self::Zoom,
        Self::Fullscreen,
        Self::Shrink,
        Self::Expand,
        Self::Thermometer,
        Self::Gauge,
        Self::Battery,
        Self::Link,
        Self::Waze,
        Self::Maps,
        Self::App,
        Self::Refresh,
        Self::Shuffle,
        Self::Repeat,
        Self::Swap,
        Self::Library,
        Self::Radio,
        Self::Artist,
        Self::Smartphone,
        Self::Warning,
        Self::Queue,
        Self::Missed,
        Self::CallIn,
        Self::CallOut,
        Self::Star,
        Self::Dish,
    ];

    /// A short name for logs and accessibility labels.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Flag => "flag",
            Self::Home => "home",
            Self::Back => "back",
            Self::Pin => "pin",
            Self::Music => "music",
            Self::Video => "video",
            Self::Phone => "phone",
            Self::Assistant => "assistant",
            Self::Mic => "microphone",
            Self::MicOff => "microphone off",
            Self::Settings => "settings",
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::Rewind => "rewind",
            Self::Forward => "fast forward",
            Self::Keyboard => "keyboard",
            Self::Keypad => "keypad",
            Self::Heart => "like",
            Self::Volume => "volume",
            Self::Mute => "mute",
            Self::Fuel => "fuel",
            Self::Wifi => "wifi",
            Self::WifiWeak => "wifi weak",
            Self::WifiFair => "wifi fair",
            Self::Lock => "lock",
            Self::Bluetooth => "bluetooth",
            Self::Clock => "clock",
            Self::Check => "ok",
            Self::Close => "close",
            Self::Plus => "plus",
            Self::Minus => "minus",
            Self::Backspace => "backspace",
            Self::HangUp => "hang up",
            Self::Zoom => "zoom",
            Self::Fullscreen => "fullscreen",
            Self::Shrink => "shrink",
            Self::Expand => "expand",
            Self::Thermometer => "temperature",
            Self::Gauge => "gauge",
            Self::Battery => "battery",
            Self::Link => "link",
            Self::Waze => "navigation",
            Self::Maps => "map",
            Self::App => "app",
            Self::Shuffle => "shuffle",
            Self::Repeat => "repeat",
            Self::Swap => "swap",
            Self::Library => "library",
            Self::Radio => "radio",
            Self::Artist => "artist",
            Self::Refresh => "refresh",
            Self::Smartphone => "smartphone",
            Self::Warning => "warning",
            Self::Queue => "queue",
            Self::Missed => "missed call",
            Self::CallIn => "incoming call",
            Self::CallOut => "outgoing call",
            Self::Star => "favourites",
            Self::Dish => "satellite dish",
        }
    }
}

/// Middle of the grid.
const MID: f32 = 12.0;
/// Width of a stroke on the grid.
const STROKE: f32 = 2.0;
/// Of the small arrows beside a call.
const HEAVY: f32 = 2.7;
/// Width of the way of a turn: it is read while driving.
const WAY: f32 = 3.2;
/// Middle of a roundabout.
const ROUND: Point = (12.0, 10.2);
/// Its radius, up to the middle of the line.
const ROUND_R: f32 = 8.0;
/// How strong the road is that one leaves.
const ROAD: f32 = 0.45;
/// Steps along the cloth of the flag.
const WAVE: usize = 14;

/// A point on the grid, y downwards.
type Point = (f32, f32);

/// The ground form of a part, as straight pieces.
#[derive(Debug, Clone)]
enum Form {
    /// A closed outline and what is in it.
    Area(Vec<(Point, Point)>),
    /// Only the line.
    Line(Vec<(Point, Point)>),
}

impl Form {
    fn area(points: &[Point]) -> Self {
        let next = points.iter().cycle().skip(1);
        Self::Area(points.iter().copied().zip(next.copied()).collect())
    }

    fn line(points: &[Point]) -> Self {
        Self::Line(points.windows(2).map(|p| (p[0], p[1])).collect())
    }

    /// How far `p` is from the line, below 0 inside an area.
    fn distance(&self, p: Point) -> f32 {
        let (Self::Area(pieces) | Self::Line(pieces)) = self;
        let (mut nearest, mut inside) = (f32::MAX, false);
        for &(a, b) in pieces {
            nearest = nearest.min(to_piece(a, b, p));
            if (a.1 > p.1) != (b.1 > p.1) && p.0 < a.0 + (p.1 - a.1) / (b.1 - a.1) * (b.0 - a.0) {
                inside = !inside;
            }
        }
        let inside = inside && matches!(self, Self::Area(_));
        if inside {
            -nearest.sqrt()
        } else {
            nearest.sqrt()
        }
    }

    /// Only the pieces that count within `reach` of `p`: those up to `far` away,
    /// and of an area also those to the right, which tell inside from outside.
    fn around(&self, p: Point, reach: f32, far: f32) -> Self {
        let near = |&&(a, b): &&(Point, Point)| to_piece(a, b, p) < far * far;
        match self {
            Self::Line(pieces) => Self::Line(pieces.iter().filter(near).copied().collect()),
            Self::Area(pieces) => {
                let right = |(a, b): &(Point, Point)| {
                    a.1.min(b.1) < p.1 + reach
                        && a.1.max(b.1) > p.1 - reach
                        && a.0.max(b.0) > p.0 - reach
                };
                let kept = pieces.iter().filter(|s| near(s) || right(s));
                Self::Area(kept.copied().collect())
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Part {
    form: Form,
    /// The form is this much larger all around, which also makes its corners round.
    grow: f32,
    /// Takes away from what was drawn before.
    cut: bool,
}

/// One colour of a drawing: parts that are added and cut out, in order.
#[derive(Debug, Clone, Default)]
struct Drawing {
    parts: Vec<Part>,
    cutting: bool,
}

impl Drawing {
    fn part(mut self, form: Form, grow: f32) -> Self {
        let cut = self.cutting;
        self.parts.push(Part { form, grow, cut });
        self
    }

    /// What follows is cut out.
    fn cut(mut self) -> Self {
        self.cutting = true;
        self
    }

    /// What follows is drawn again.
    fn draw(mut self) -> Self {
        self.cutting = false;
        self
    }

    fn line(self, points: &[Point]) -> Self {
        self.part(Form::line(points), STROKE / 2.0)
    }

    /// The same for a sign that is drawn small.
    fn heavy(self, points: &[Point]) -> Self {
        self.part(Form::line(points), HEAVY / 2.0)
    }

    /// A line whose corners have the radius `r`.
    fn bent(self, r: f32, points: &[Point]) -> Self {
        self.part(Form::line(&rounded(points, r, false)), STROKE / 2.0)
    }

    /// The same as wide as the way of a turn.
    fn way(self, r: f32, points: &[Point]) -> Self {
        self.part(Form::line(&rounded(points, r, false)), WAY / 2.0)
    }

    /// The point of such a way: at `tip`, for one that goes `turn` degrees off
    /// straight up, clockwise. Its sides go back by `long`.
    fn tip(self, tip: Point, turn: f32, long: f32) -> Self {
        let (sin, cos) = turn.to_radians().sin_cos();
        let side = |x: f32| (tip.0 + x * cos - long * sin, tip.1 + x * sin + long * cos);
        self.way(0.0, &[side(-long), tip, side(long)])
    }

    /// A closed line whose corners have the radius `r`.
    fn outline(self, r: f32, points: &[Point]) -> Self {
        let mut line = rounded(points, r, true);
        line.push(line[0]);
        self.part(Form::line(&line), STROKE / 2.0)
    }

    /// An area whose corners have the radius `r`.
    fn area(self, r: f32, points: &[Point]) -> Self {
        self.part(Form::area(&rounded(points, r, true)), 0.0)
    }

    /// An area of curves, larger by `grow`.
    fn shape(self, points: &[Point], grow: f32) -> Self {
        self.part(Form::area(points), grow)
    }

    fn disc(self, x: f32, y: f32, r: f32) -> Self {
        self.part(Form::line(&[(x, y); 2]), r)
    }

    /// Part of a circle, from `a` to `b` degrees, 0 to the right and 90 down.
    fn arc(self, x: f32, y: f32, r: f32, a: f32, b: f32) -> Self {
        self.part(Form::line(&arc(x, y, r, a, b)), STROKE / 2.0)
    }

    fn ring(self, x: f32, y: f32, r: f32) -> Self {
        self.arc(x, y, r, 0.0, 360.0)
    }

    /// A filled box with corners of the radius `r`.
    fn block(self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> Self {
        let inner = [
            (x0 + r, y0 + r),
            (x1 - r, y0 + r),
            (x1 - r, y1 - r),
            (x0 + r, y1 - r),
        ];
        self.part(Form::area(&inner), r)
    }

    /// The outline of a box; the numbers are for the middle of the line.
    fn frame(self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> Self {
        self.outline(r, &[(x0, y0), (x1, y0), (x1, y1), (x0, y1)])
    }

    /// Everything so far, with every point moved by `to`.
    fn each(mut self, to: impl Fn(Point) -> Point) -> Self {
        for part in &mut self.parts {
            let (Form::Area(pieces) | Form::Line(pieces)) = &mut part.form;
            for (a, b) in pieces {
                (*a, *b) = (to(*a), to(*b));
            }
        }
        self
    }

    /// Everything so far, left and right changed over.
    fn mirrored(self) -> Self {
        self.each(|(x, y)| (2.0 * MID - x, y))
    }

    /// How far `p` is from the edge, below 0 inside. Never more than the truth.
    fn distance(&self, p: Point) -> f32 {
        self.parts.iter().fold(f32::MAX, |d, part| {
            let own = part.form.distance(p) - part.grow;
            if part.cut { d.max(-own) } else { d.min(own) }
        })
    }

    /// Only what counts within `reach` of `p`. There the edges are where they were.
    fn around(&self, p: Point, reach: f32) -> Self {
        let mut near = Self::default();
        for part in &self.parts {
            let own = part.form.distance(p) - part.grow;
            if own > reach {
                continue;
            }
            // Everything here is in this part: what was before does not count.
            if own < -reach {
                near.parts.clear();
                if part.cut {
                    continue;
                }
            }
            near.parts.push(Part {
                form: part
                    .form
                    .around(p, reach, part.grow + 2.0 * reach + own.abs()),
                ..*part
            });
        }
        near
    }
}

/// Square of the distance from `p` to the line from `a` to `b`.
fn to_piece(a: Point, b: Point, p: Point) -> f32 {
    let (ex, ey) = (b.0 - a.0, b.1 - a.1);
    let (px, py) = (p.0 - a.0, p.1 - a.1);
    let length = ex * ex + ey * ey;
    let t = if length > 0.0 {
        ((px * ex + py * ey) / length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (dx, dy) = (px - ex * t, py - ey * t);
    dx * dx + dy * dy
}

fn arc(x: f32, y: f32, r: f32, a: f32, b: f32) -> Vec<Point> {
    // One step for 8 degrees: less than a tenth of a pixel off on any tile.
    let steps = ((b - a).abs() / 8.0).ceil().max(1.0);
    (0..=steps as usize)
        .map(|i| {
            let t = (a + (b - a) * i as f32 / steps).to_radians();
            (x + r * t.cos(), y + r * t.sin())
        })
        .collect()
}

/// Adds a curve with two handles, from the last point to `to`.
fn curve(points: &mut Vec<Point>, h1: Point, h2: Point, to: Point) {
    let Some(&from) = points.last() else { return };
    // A long curve needs more steps to look like one.
    let part = |a: Point, b: Point| (a.0 - b.0).hypot(a.1 - b.1);
    let length = part(from, h1) + part(h1, h2) + part(h2, to);
    let steps = (3.2 * length.sqrt()).ceil().clamp(1.0, 16.0);
    for i in 1..=steps as usize {
        let t = i as f32 / steps;
        let u = 1.0 - t;
        let w = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
        let at = |f: fn(Point) -> f32| f(from) * w[0] + f(h1) * w[1] + f(h2) * w[2] + f(to) * w[3];
        points.push((at(|p| p.0), at(|p| p.1)));
    }
}

/// `points` with corners of the radius `r`, less where the sides are too short.
fn rounded(points: &[Point], r: f32, closed: bool) -> Vec<Point> {
    let n = points.len();
    let mut out = Vec::new();
    for (i, &p) in points.iter().enumerate() {
        if !closed && (i == 0 || i == n - 1) {
            out.push(p);
            continue;
        }
        let side = |q: Point| {
            let (x, y) = (q.0 - p.0, q.1 - p.1);
            let length = x.hypot(y).max(1e-6);
            ((x / length, y / length), length)
        };
        let (a, la) = side(points[(i + n - 1) % n]);
        let (b, lb) = side(points[(i + 1) % n]);
        let angle = (a.0 * b.0 + a.1 * b.1).clamp(-1.0, 1.0).acos();
        let slope = (angle / 2.0).tan();
        let away = (r / slope).min(la.min(lb) * 0.499);
        // The handles that make a curve look like part of a circle.
        let turn = std::f32::consts::PI - angle;
        let handle = 4.0 / 3.0 * (turn / 4.0).tan() * away * slope;
        let along = |d: Point, far: f32| (p.0 + d.0 * far, p.1 + d.1 * far);
        out.push(along(a, away));
        let (h1, h2) = (along(a, away - handle), along(b, away - handle));
        curve(&mut out, h1, h2, along(b, away));
    }
    out
}

/// A handset seen from the side, its back to the top, turned by `turn` degrees
/// around `(x, y)`. One closed outline.
fn handset(x: f32, y: f32, turn: f32) -> Drawing {
    // The right half; the left one is the same.
    let mut half = vec![(0.0, -4.1)];
    curve(&mut half, (5.4, -4.1), (9.6, -2.6), (9.6, 0.9));
    half.push((9.6, 2.7));
    half.push((5.5, 2.7));
    curve(&mut half, (5.5, -0.6), (4.0, -1.6), (0.0, -1.6));
    let left = half.iter().rev().map(|&(x, y)| (-x, y));
    let outline: Vec<Point> = half.iter().copied().chain(left).collect();
    let (sin, cos) = turn.to_radians().sin_cos();
    Drawing::default()
        .shape(&outline, 1.1)
        .each(|(px, py)| (x + px * cos - py * sin, y + px * sin + py * cos))
}

/// A star with four points and sides that bend inwards.
fn star(x: f32, y: f32, r: f32) -> Drawing {
    let (r, near) = (r - 0.6, r * 0.16);
    let mut points = vec![(x, y - r)];
    let mut from: Point = (0.0, -1.0);
    for to in [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)] {
        let at = |a: f32, b: f32| (x + from.0 * a + to.0 * b, y + from.1 * a + to.1 * b);
        curve(
            &mut points,
            at(r * 0.42, near),
            at(near, r * 0.42),
            at(0.0, r),
        );
        from = to;
    }
    Drawing::default().shape(&points, 0.6)
}

/// The body of a gear with eight rounded teeth.
fn gear() -> Drawing {
    let mut points = Vec::new();
    for tooth in 0..8 {
        let middle = tooth as f32 * 45.0;
        for (angle, r) in [(-13.5, 6.9), (-8.6, 9.2), (8.6, 9.2), (13.5, 6.9)] {
            let a = f32::to_radians(middle + angle);
            points.push((MID + r * a.cos(), MID + r * a.sin()));
        }
    }
    Drawing::default().shape(&rounded(&points, 0.5, true), 0.8)
}

/// The cloth of the flag, from `x0` to `x1`.
fn cloth(x0: f32, x1: f32) -> Drawing {
    let wave = |x: f32| 4.1 + 1.25 * ((x - 5.0) / 15.6 * std::f32::consts::TAU).sin();
    let along = |i: usize| x0 + (x1 - x0) * i as f32 / WAVE as f32;
    let top = (0..=WAVE).map(|i| (along(i), wave(along(i))));
    let bottom = (0..=WAVE).rev().map(|i| (along(i), wave(along(i)) + 8.9));
    let outline: Vec<Point> = top.chain(bottom).collect();
    Drawing::default().shape(&outline, 0.8)
}

/// Two notes under one beam.
fn note() -> Drawing {
    let mut d = Drawing::default();
    let (sin, cos) = (-0.32_f32).sin_cos();
    for (x, y) in [(6.35, 18.1), (17.15, 15.9)] {
        // A head is an oval that leans.
        let round = arc(0.0, 0.0, 1.0, 0.0, 352.0).into_iter();
        let head = round.map(|(u, v)| {
            let (u, v) = (u * 3.75, v * 3.0);
            (x + u * cos - v * sin, y + u * sin + v * cos)
        });
        d = d.shape(&head.collect::<Vec<Point>>(), 0.0);
    }
    d.area(0.5, &[(8.0, 5.0), (10.1, 5.0), (10.1, 18.0), (8.0, 18.0)])
        .area(0.5, &[(18.8, 3.0), (20.9, 3.0), (20.9, 15.8), (18.8, 15.8)])
        .area(1.0, &[(8.0, 4.7), (20.9, 2.1), (20.9, 6.9), (8.0, 9.5)])
}

/// The speaker of the volume signs.
fn speaker() -> Drawing {
    let cone = [
        (2.0, 8.4),
        (6.0, 8.4),
        (12.0, 3.4),
        (12.0, 20.6),
        (6.0, 15.6),
        (2.0, 15.6),
    ];
    Drawing::default().area(1.1, &cone)
}

/// The glass of the search signs.
fn lens() -> Drawing {
    Drawing::default()
        .ring(10.4, 10.4, 7.0)
        .line(&[(15.5, 15.5), (20.6, 20.6)])
}

/// Head and shoulders.
fn person() -> Drawing {
    let mut body = vec![(5.0, 19.8)];
    curve(&mut body, (5.0, 16.2), (8.0, 14.8), (12.0, 14.8));
    curve(&mut body, (16.0, 14.8), (19.0, 16.2), (19.0, 19.8));
    Drawing::default().disc(12.0, 7.3, 4.6).shape(&body, 1.2)
}

fn heart() -> Drawing {
    let mut points = vec![(12.0, 6.6)];
    curve(&mut points, (13.4, 3.4), (20.6, 2.9), (20.6, 9.0));
    curve(&mut points, (20.6, 13.2), (15.4, 16.9), (12.0, 19.6));
    curve(&mut points, (8.6, 16.9), (3.4, 13.2), (3.4, 9.0));
    curve(&mut points, (3.4, 2.9), (10.6, 3.4), (12.0, 6.6));
    Drawing::default().shape(&points, 1.0)
}

/// The arrow that points the way.
fn arrow() -> Drawing {
    let outline = [(12.0, 0.8), (22.6, 22.0), (12.0, 17.4), (1.4, 22.0)];
    Drawing::default().area(1.3, &outline)
}

/// A pin with its middle at `(x, y)`, for a radius of `r`; the point is below.
fn pin(x: f32, y: f32, r: f32) -> Vec<Point> {
    let mut points = arc(x, y, r, -215.0, 35.0);
    let at = |a: f32, b: f32| (x + a * r, y + b * r);
    curve(&mut points, at(0.56, 1.03), at(0.19, 1.4), at(0.0, 1.75));
    let start = points[0];
    curve(&mut points, at(-0.19, 1.4), at(-0.56, 1.03), start);
    points
}

/// The drawing of a sign in one colour. Filled for what plays and what is chosen,
/// lines for plain actions.
fn sign(kind: IconKind) -> Drawing {
    let mut d = Drawing::default();
    match kind {
        IconKind::Search => lens(),
        IconKind::Zoom => lens()
            .line(&[(7.4, 10.4), (13.4, 10.4)])
            .line(&[(10.4, 7.4), (10.4, 13.4)]),
        IconKind::Flag => cloth(5.0, 20.6).line(&[(4.6, 3.6), (4.6, 21.0)]),
        IconKind::Home => {
            let house = [
                (12.0, 3.0),
                (20.5, 10.2),
                (20.5, 20.6),
                (3.5, 20.6),
                (3.5, 10.2),
            ];
            d.outline(2.0, &house).line(&[(12.0, 15.2), (12.0, 20.0)])
        }
        IconKind::Back => d.line(&[(15.2, 4.2), (7.4, 12.0), (15.2, 19.8)]),
        IconKind::Pin => d
            .shape(&pin(12.0, 9.4, 6.4), 1.0)
            .cut()
            .disc(12.0, 9.4, 2.8),
        IconKind::Music => note(),
        IconKind::Video => d
            .frame(3.0, 4.6, 21.0, 16.8, 2.0)
            .area(0.9, &[(9.2, 6.5), (16.4, 10.7), (9.2, 14.9)])
            .line(&[(8.4, 20.6), (15.6, 20.6)]),
        IconKind::Phone => handset(10.9, 13.1, -135.0),
        IconKind::HangUp => handset(12.0, 12.8, 0.0),
        IconKind::Assistant => star(12.0, 12.0, 10.4),
        IconKind::Mic => d
            .block(8.4, 2.0, 15.6, 14.4, 3.6)
            .arc(12.0, 10.8, 6.9, 0.0, 180.0)
            .line(&[(12.0, 17.7), (12.0, 21.0)])
            .line(&[(8.6, 21.0), (15.4, 21.0)]),
        IconKind::MicOff => sign(IconKind::Mic)
            .cut()
            .line(&[(5.0, 1.8), (21.6, 19.8)])
            .draw()
            .line(&[(3.4, 2.6), (20.6, 21.4)]),
        IconKind::Settings => gear().cut().disc(MID, MID, 3.4),
        IconKind::Play => d.area(1.8, &[(5.8, 2.4), (22.4, 12.0), (5.8, 21.6)]),
        IconKind::Pause => d
            .block(5.0, 3.4, 10.2, 20.6, 1.5)
            .block(13.8, 3.4, 19.0, 20.6, 1.5),
        IconKind::Next => d
            .area(1.5, &[(2.8, 3.4), (17.0, 12.0), (2.8, 20.6)])
            .block(17.4, 4.2, 21.0, 19.8, 1.4),
        IconKind::Previous => sign(IconKind::Next).mirrored(),
        IconKind::Forward => d
            .area(1.3, &[(1.4, 4.6), (12.6, 12.0), (1.4, 19.4)])
            .area(1.3, &[(12.2, 4.6), (23.4, 12.0), (12.2, 19.4)]),
        IconKind::Rewind => sign(IconKind::Forward).mirrored(),
        IconKind::Keypad => {
            for y in [5.0, 12.0, 19.0] {
                for x in [5.0, 12.0, 19.0] {
                    d = d.disc(x, y, 2.1);
                }
            }
            d
        }
        IconKind::Keyboard => {
            d = d.frame(2.6, 5.4, 21.4, 18.6, 2.0);
            for x in [6.9, 10.3, 13.7, 17.1] {
                d = d.disc(x, 10.0, 1.15);
            }
            d.line(&[(8.6, 14.5), (15.4, 14.5)])
        }
        IconKind::Heart => heart(),
        IconKind::Volume => speaker()
            .arc(11.4, 12.0, 5.0, -42.0, 42.0)
            .arc(11.4, 12.0, 9.2, -42.0, 42.0),
        // The line has a gap above it, as if it lay in front.
        IconKind::Mute => speaker()
            .each(|(x, y)| (x + 4.4, y))
            .cut()
            .line(&[(3.8, 1.2), (22.8, 20.2)])
            .draw()
            .line(&[(3.0, 3.2), (20.8, 21.0)]),
        IconKind::Fuel => {
            let hose = [
                (13.6, 12.6),
                (16.8, 12.6),
                (16.8, 17.8),
                (20.6, 17.8),
                (20.6, 8.4),
                (17.2, 5.0),
            ];
            d.frame(4.4, 3.4, 13.6, 20.6, 2.0)
                .line(&[(2.8, 20.6), (15.2, 20.6)])
                .line(&[(7.8, 8.6), (10.2, 8.6)])
                .bent(1.6, &hose)
        }
        IconKind::Wifi | IconKind::WifiFair | IconKind::WifiWeak => {
            let arcs = match kind {
                IconKind::WifiWeak => 1,
                IconKind::WifiFair => 2,
                _ => 3,
            };
            for r in [5.0, 9.2, 13.4].into_iter().take(arcs) {
                d = d.arc(12.0, 18.6, r, -135.0, -45.0);
            }
            d.disc(12.0, 18.6, 1.7)
        }
        IconKind::Lock => d
            .outline(2.4, &[(5.2, 10.8), (18.8, 10.8), (18.8, 21.0), (5.2, 21.0)])
            .line(&[(8.0, 10.4), (8.0, 7.4)])
            .arc(12.0, 7.4, 4.0, 180.0, 360.0)
            .line(&[(16.0, 7.4), (16.0, 10.4)])
            .disc(12.0, 15.9, 1.6),
        IconKind::Bluetooth => d
            .frame(3.2, 3.0, 12.4, 21.0, 2.0)
            .line(&[(7.2, 17.4), (8.4, 17.4)])
            .arc(12.0, 12.0, 5.2, -40.0, 40.0)
            .arc(12.0, 12.0, 9.2, -40.0, 40.0),
        IconKind::Clock => d
            .ring(MID, MID, 9.0)
            .line(&[(12.0, 6.6), (12.0, 12.2), (15.6, 14.4)]),
        IconKind::Check => d.line(&[(4.2, 12.6), (9.4, 17.8), (19.8, 6.6)]),
        IconKind::Close => d
            .line(&[(5.4, 5.4), (18.6, 18.6)])
            .line(&[(18.6, 5.4), (5.4, 18.6)]),
        IconKind::Plus => d
            .line(&[(3.8, 12.0), (20.2, 12.0)])
            .line(&[(12.0, 3.8), (12.0, 20.2)]),
        IconKind::Minus => d.line(&[(3.8, 12.0), (20.2, 12.0)]),
        IconKind::Backspace => {
            let key = [
                (8.4, 5.2),
                (21.4, 5.2),
                (21.4, 18.8),
                (8.4, 18.8),
                (2.2, 12.0),
            ];
            d.outline(2.0, &key)
                .line(&[(11.6, 9.2), (17.2, 14.8)])
                .line(&[(17.2, 9.2), (11.6, 14.8)])
        }
        IconKind::Fullscreen => {
            for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let at = |a: f32, b: f32| (MID + x * a, MID + y * b);
                d = d.bent(2.0, &[at(8.4, 3.2), at(8.4, 8.4), at(3.2, 8.4)]);
            }
            d
        }
        IconKind::Expand => d
            .line(&[(10.2, 10.2), (3.8, 3.8)])
            .line(&[(10.0, 3.8), (3.8, 3.8), (3.8, 10.0)])
            .line(&[(13.8, 13.8), (20.2, 20.2)])
            .line(&[(14.0, 20.2), (20.2, 20.2), (20.2, 14.0)]),
        IconKind::Shrink => d
            .line(&[(9.8, 9.8), (3.4, 3.4)])
            .line(&[(9.8, 3.6), (9.8, 9.8), (3.6, 9.8)])
            .line(&[(14.2, 14.2), (20.6, 20.6)])
            .line(&[(14.2, 20.4), (14.2, 14.2), (20.4, 14.2)]),
        IconKind::Thermometer => d
            .block(8.2, 2.0, 15.8, 18.0, 3.8)
            .disc(12.0, 16.8, 5.2)
            .cut()
            .block(10.2, 4.0, 13.8, 17.0, 1.8)
            .disc(12.0, 16.8, 3.2)
            .draw()
            .disc(12.0, 16.8, 1.7),
        IconKind::Gauge => d
            .arc(12.0, 13.6, 9.0, 150.0, 390.0)
            .line(&[(12.0, 13.6), (15.6, 9.0)])
            .disc(12.0, 13.6, 1.9),
        IconKind::Battery => d
            .frame(2.6, 6.8, 18.8, 17.2, 2.0)
            .block(20.8, 9.8, 22.6, 14.2, 0.8)
            .block(5.4, 9.6, 12.4, 14.4, 0.9),
        IconKind::Link => d.ring(MID, MID, 9.0).disc(MID, MID, 4.2),
        IconKind::Waze => arrow(),
        IconKind::Maps => {
            let sheet = [
                (3.0, 6.4),
                (9.0, 4.0),
                (15.0, 6.4),
                (21.0, 4.0),
                (21.0, 17.6),
                (15.0, 20.0),
                (9.0, 17.6),
                (3.0, 20.0),
            ];
            d.outline(1.0, &sheet)
                .line(&[(9.0, 4.2), (9.0, 17.4)])
                .line(&[(15.0, 6.6), (15.0, 19.8)])
        }
        IconKind::App => {
            for (x, y) in [(3.0, 3.0), (13.0, 3.0), (3.0, 13.0), (13.0, 13.0)] {
                d = d.block(x, y, x + 8.0, y + 8.0, 2.2);
            }
            d
        }
        IconKind::Refresh => {
            d.arc(12.0, 12.4, 8.4, -24.0, -330.0)
                .line(&[(20.2, 3.6), (20.2, 9.0), (14.8, 9.0)])
        }
        IconKind::Shuffle => {
            for up in [-1.0, 1.0] {
                let at = |x: f32, y: f32| (x, MID + up * y);
                let way = [at(2.8, 5.2), at(7.0, 5.2), at(14.2, -5.2), at(20.8, -5.2)];
                d = d
                    .bent(3.0, &way)
                    .line(&[at(18.0, -8.2), at(21.0, -5.2), at(18.0, -2.2)]);
            }
            d
        }
        IconKind::Repeat => {
            for s in [-1.0, 1.0] {
                let at = |x: f32, y: f32| (MID + s * x, MID + s * y);
                d = d
                    .bent(3.0, &[at(8.6, 0.6), at(8.6, 5.6), at(-8.0, 5.6)])
                    .line(&[at(-5.2, 2.6), at(-8.2, 5.6), at(-5.2, 8.6)]);
            }
            d
        }
        IconKind::Swap => {
            for s in [-1.0, 1.0] {
                let at = |x: f32, y: f32| (MID + s * x, MID + s * y);
                d = d.line(&[at(4.8, -8.4), at(4.8, 8.4)]).line(&[
                    at(0.6, 4.4),
                    at(4.8, 8.6),
                    at(9.0, 4.4),
                ]);
            }
            d
        }
        IconKind::Library => d
            .line(&[(4.2, 4.0), (4.2, 20.0)])
            .line(&[(9.6, 4.0), (9.6, 20.0)])
            .line(&[(14.8, 4.6), (20.0, 19.8)]),
        IconKind::Radio => {
            for r in [5.8, 9.8] {
                d = d
                    .arc(MID, MID, r, -42.0, 42.0)
                    .arc(MID, MID, r, 138.0, 222.0);
            }
            d.disc(MID, MID, 2.4)
        }
        IconKind::Artist => person(),
        IconKind::Smartphone => d
            .frame(6.2, 2.8, 17.8, 21.2, 2.4)
            .line(&[(11.2, 17.6), (12.8, 17.6)]),
        IconKind::Warning => d
            .outline(2.0, &[(12.0, 2.0), (22.6, 20.4), (1.4, 20.4)])
            .line(&[(12.0, 9.4), (12.0, 13.2)])
            .disc(12.0, 16.8, 1.25),
        IconKind::Queue => d
            .area(0.9, &[(2.0, 1.9), (9.4, 6.0), (2.0, 10.1)])
            .line(&[(12.6, 6.0), (21.0, 6.0)])
            .line(&[(3.0, 13.0), (21.0, 13.0)])
            .line(&[(3.0, 19.4), (21.0, 19.4)]),
        IconKind::Missed => d.heavy(&[(2.4, 7.8), (11.0, 16.4), (21.4, 6.0)]).heavy(&[
            (13.4, 6.0),
            (21.4, 6.0),
            (21.4, 14.0),
        ]),
        IconKind::CallIn => {
            d.heavy(&[(20.4, 3.6), (4.0, 20.0)])
                .heavy(&[(4.0, 8.4), (4.0, 20.0), (15.6, 20.0)])
        }
        IconKind::CallOut => {
            d.heavy(&[(3.6, 20.4), (20.0, 4.0)])
                .heavy(&[(8.4, 4.0), (20.0, 4.0), (20.0, 15.6)])
        }
        IconKind::Dish => {
            let mut bowl = arc(8.8, 14.4, 6.6, 45.0, 225.0);
            bowl.push(bowl[0]);
            d.area(0.9, &bowl)
                .line(&[(8.8, 14.4), (13.6, 9.6)])
                .disc(13.6, 9.6, 1.7)
                .arc(13.6, 9.6, 7.2, -84.0, -6.0)
        }
        IconKind::Star => {
            let point = |n: u8| {
                let turn = (f32::from(n) * 36.0 - 90.0).to_radians();
                let r = if n.is_multiple_of(2) { 10.9 } else { 5.1 };
                (MID + r * turn.cos(), 13.0 + r * turn.sin())
            };
            let points: Vec<Point> = (0..10).map(point).collect();
            d.area(1.2, &points)
        }
    }
}

/// The way of a turn, and the road that goes on without us. The ones to the left are
/// those to the right in a mirror. `None` where there is no arrow of its own: for a
/// turn that is not known, and the destination, which has the flag.
fn turn(kind: TurnKind) -> Option<(Drawing, Option<Drawing>)> {
    let d = Drawing::default;
    let mirrored =
        |kind| turn(kind).map(|(way, road)| (way.mirrored(), road.map(Drawing::mirrored)));
    let way = match kind {
        TurnKind::Unknown | TurnKind::Arrive => return None,
        TurnKind::Left => return mirrored(TurnKind::Right),
        TurnKind::SlightLeft => return mirrored(TurnKind::SlightRight),
        TurnKind::SharpLeft => return mirrored(TurnKind::SharpRight),
        TurnKind::ExitLeft => return mirrored(TurnKind::ExitRight),
        TurnKind::Straight => d()
            .way(0.0, &[(12.0, 21.0), (12.0, 4.0)])
            .tip((12.0, 3.6), 0.0, 5.4),
        TurnKind::Right => {
            d().way(4.0, &[(5.2, 21.0), (5.2, 9.0), (19.6, 9.0)])
                .tip((20.0, 9.0), 90.0, 5.4)
        }
        TurnKind::SlightRight => {
            d().way(3.0, &[(7.4, 21.0), (7.4, 14.2), (17.0, 4.6)])
                .tip((17.4, 4.2), 45.0, 5.4)
        }
        TurnKind::SharpRight => {
            d().way(1.6, &[(4.6, 21.0), (4.6, 2.4), (19.0, 16.8)])
                .tip((19.2, 17.0), 135.0, 4.8)
        }
        // To the left, where the other lanes are.
        TurnKind::UTurn => d()
            .way(5.6, &[(19.6, 21.0), (19.6, 3.6), (8.4, 3.6), (8.4, 17.0)])
            .tip((8.4, 17.4), 180.0, 5.0),
        TurnKind::ExitRight => {
            let way =
                d().way(3.0, &[(5.4, 21.0), (5.4, 17.4), (18.4, 7.0)])
                    .tip((18.8, 6.7), 51.0, 5.4);
            // It ends before the way, so that one sees which is ours.
            let road = d().way(0.0, &[(5.4, 11.6), (5.4, 3.0)]);
            return Some((way, Some(road)));
        }
        // The way in, and a ring that is the same on all sides: where the exit is on
        // it is not known, only its number, which stands in the middle.
        TurnKind::Roundabout { .. } => {
            let (x, y) = ROUND;
            d().way(0.0, &arc(x, y, ROUND_R, 90.0, 450.0))
                .way(0.0, &[(x, y + ROUND_R), (x, 21.8)])
        }
    };
    Some((way, None))
}

/// The colour of one layer on a tile.
#[derive(Debug, Clone, Copy)]
enum Ink {
    /// The colour of the glyph, this strong.
    Glyph(f32),
    /// Its own colour.
    Own(Color32),
}

/// The drawing on a tile, from back to front: filled forms that lie over each other.
fn glyph(kind: IconKind) -> Vec<(Drawing, Ink)> {
    let full = Ink::Glyph(1.0);
    let d = Drawing::default;
    match kind {
        IconKind::Flag => vec![
            (cloth(5.0, 20.6), Ink::Glyph(0.78)),
            (cloth(5.0, 12.0).line(&[(4.6, 3.6), (4.6, 21.0)]), full),
        ],
        IconKind::Phone => vec![
            (d().disc(14.6, 9.4, 7.4), Ink::Glyph(0.25)),
            (sign(kind), full),
        ],
        IconKind::Settings => vec![
            (d().disc(MID, MID, 5.4), Ink::Glyph(0.4)),
            (gear().cut().disc(MID, MID, 4.2), full),
        ],
        IconKind::Assistant => vec![
            (star(19.0, 5.0, 3.8), Ink::Glyph(0.72)),
            (star(10.6, 13.2, 9.4), full),
        ],
        IconKind::Video => vec![
            (d().block(3.0, 4.6, 21.0, 16.8, 2.0), Ink::Glyph(0.25)),
            (sign(kind), full),
        ],
        IconKind::Waze => {
            let right = [(12.0, 0.0), (24.0, 0.0), (24.0, 24.0), (12.0, 24.0)];
            vec![
                (arrow(), Ink::Glyph(0.62)),
                (arrow().cut().area(0.0, &right), full),
            ]
        }
        IconKind::App => {
            let two = |a: Point, b: Point| {
                d().block(a.0, a.1, a.0 + 8.0, a.1 + 8.0, 2.2).block(
                    b.0,
                    b.1,
                    b.0 + 8.0,
                    b.1 + 8.0,
                    2.2,
                )
            };
            vec![
                (two((3.0, 3.0), (13.0, 13.0)), full),
                (two((13.0, 3.0), (3.0, 13.0)), Ink::Glyph(0.6)),
            ]
        }
        IconKind::Maps => {
            let own = |r, g, b| Ink::Own(Color32::from_rgb(r, g, b));
            let sheet = [
                (2.0, 6.2),
                (8.7, 3.8),
                (15.3, 6.2),
                (22.0, 3.8),
                (22.0, 18.6),
                (15.3, 21.0),
                (8.7, 18.6),
                (2.0, 21.0),
            ];
            // The colours meet at the folds.
            let between = |x0: f32, x1: f32| {
                d().area(1.6, &sheet)
                    .cut()
                    .block(-2.0, 0.0, x0, 24.0, 0.0)
                    .block(x1, 0.0, 26.0, 24.0, 0.0)
            };
            let (x, y) = (13.6, 8.2);
            vec![
                (between(8.5, 15.5), own(0x34, 0xA8, 0x53)),
                (between(0.0, 8.7), own(0x42, 0x85, 0xF4)),
                (between(15.3, 24.0), own(0xFB, 0xBC, 0x04)),
                (d().shape(&pin(x, y, 3.9), 2.0), Ink::Own(Color32::WHITE)),
                (d().shape(&pin(x, y, 3.9), 0.9), own(0xEA, 0x43, 0x35)),
                (d().disc(x, y, 1.75), Ink::Own(Color32::WHITE)),
            ]
        }
        _ => vec![(sign(kind), full)],
    }
}

/// Part of a sign's place that the grid of 24 fills.
const SIGN_GRID: f32 = 0.96;
/// Part of a tile that the glyph fills: 20 of the 24 units.
const GLYPH: f32 = 0.54;
/// Samples along each edge of a pixel.
const SAMPLES: usize = 4;
/// Pixels along the edge of a block that is looked at in one go.
const BLOCK: usize = 8;
/// From the middle of a block to its corner, with a little to spare.
const CORNER: f32 = BLOCK as f32 * std::f32::consts::FRAC_1_SQRT_2 + 0.05;

/// How much of each pixel a form covers, for a square of `n` pixels. `around` gives,
/// for the block with its middle there, how far a place is from the edge of the
/// form: in pixels, below 0 inside, never too much.
fn cover<D: Fn(f32, f32) -> f32>(n: usize, around: impl Fn(f32, f32) -> D) -> Vec<f32> {
    let mut out = vec![0.0; n * n];
    let middle = BLOCK as f32 / 2.0;
    for by in (0..n).step_by(BLOCK) {
        for bx in (0..n).step_by(BLOCK) {
            let (mx, my) = (bx as f32 + middle, by as f32 + middle);
            let distance = around(mx, my);
            let d = distance(mx, my);
            if d > CORNER {
                continue;
            }
            for y in by..(by + BLOCK).min(n) {
                for x in bx..(bx + BLOCK).min(n) {
                    out[y * n + x] = if d < -CORNER {
                        1.0
                    } else {
                        pixel(x as f32, y as f32, &distance)
                    };
                }
            }
        }
    }
    out
}

/// How much of the pixel at `x`, `y` is covered.
fn pixel(x: f32, y: f32, distance: &impl Fn(f32, f32) -> f32) -> f32 {
    let d = distance(x + 0.5, y + 0.5);
    // Its corners are 0.71 away.
    if d.abs() > 0.75 {
        return if d < 0.0 { 1.0 } else { 0.0 };
    }
    let step = 1.0 / SAMPLES as f32;
    let at = |i: usize| (i as f32 + 0.5) * step;
    let hits = (0..SAMPLES * SAMPLES)
        .filter(|i| distance(x + at(i % SAMPLES), y + at(i / SAMPLES)) < 0.0)
        .count();
    hits as f32 * step * step
}

/// A drawing in the middle of a square of `n` pixels, `unit` pixels per grid step.
fn drawn(drawing: &Drawing, n: usize, unit: f32) -> Vec<f32> {
    let middle = n as f32 / 2.0;
    let place = move |x: f32, y: f32| (MID + (x - middle) / unit, MID + (y - middle) / unit);
    cover(n, |x, y| {
        let near = drawing.around(place(x, y), CORNER / unit);
        move |x, y| near.distance(place(x, y)) * unit
    })
}

/// A mask in white. Its colour comes when it is shown.
fn white(n: usize, mask: Vec<f32>) -> ColorImage {
    let white = |a: f32| Color32::from_white_alpha((a * 255.0).round() as u8);
    ColorImage::new([n, n], mask.into_iter().map(white).collect())
}

/// A sign for a place of `n` pixels.
fn sign_picture(kind: IconKind, n: usize) -> ColorImage {
    white(n, drawn(&sign(kind), n, n as f32 * SIGN_GRID / 24.0))
}

/// One layer of a turn for a place of `n` pixels.
fn turn_picture(kind: TurnKind, road: bool, n: usize) -> ColorImage {
    let layers = turn(kind).map(|(way, side)| if road { side } else { Some(way) });
    let layer = layers.flatten().unwrap_or_default();
    white(n, drawn(&layer, n, n as f32 * SIGN_GRID / 24.0))
}

/// How a tile looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileLook {
    /// Its colour.
    pub ground: Color32,
    /// What is on it, and the colour of that. Without one the tile is plain, to go
    /// under an app's own picture, whose edge must not be seen.
    pub glyph: Option<(IconKind, Color32)>,
    /// A thin light line all around, for a colour close to the home picture.
    pub edge: bool,
}

/// The shadow of a tile of [`TILE`] px: how strong, how far down, how wide, px.
const SHADOW: (f32, f32, f32) = (0.30, 6.0, 14.0);
/// The shadow of the glyph on it: how strong, how far down, px.
const GLYPH_SHADOW: (f32, f32) = (0.18, 1.5);
/// The size the numbers above are for, px.
const TILE: f32 = 170.0;
/// How much lighter a tile is at the top and darker at the bottom.
const GRADIENT: f32 = 0.08;
/// The light along the top edge.
const TOP_LIGHT: f32 = 0.22;

/// Room around a tile of `n` pixels for its shadow.
fn margin(n: usize) -> usize {
    ((SHADOW.1 + SHADOW.2) * n as f32 / TILE).ceil() as usize
}

/// Distance to the edge of a tile that is 2 wide, below 0 inside: |x|^5 + |y|^5 = 1.
fn tile_edge(x: f32, y: f32) -> f32 {
    let (x, y) = (x.abs(), y.abs());
    let sum = x.powi(5) + y.powi(5);
    if sum < 1e-6 {
        return -0.9;
    }
    let f = sum.powf(0.2);
    let slope = (x / f).powi(4).hypot((y / f).powi(4));
    // The slope is between 0.81 and 1. Never more than the truth.
    if f > 1.0 { f - 1.0 } else { (f - 1.0) / slope }
}

/// `over` on `under`, `a` strong.
fn lay(under: &mut [f32; 3], over: [f32; 3], a: f32) {
    for (u, o) in under.iter_mut().zip(over) {
        *u += (o - *u) * a;
    }
}

fn channels(c: Color32) -> [f32; 3] {
    [c.r(), c.g(), c.b()].map(f32::from)
}

/// The colour of a tile at a share of its height.
fn ground_at(ground: Color32, t: f32) -> [f32; 3] {
    let mut c = channels(ground);
    let light = GRADIENT * (1.0 - 2.0 * t.clamp(0.0, 1.0));
    lay(
        &mut c,
        [if light > 0.0 { 255.0 } else { 0.0 }; 3],
        light.abs(),
    );
    c
}

/// What all tiles of one size have in common.
#[derive(Debug, PartialEq)]
struct TileForm {
    /// Pixels along the tile, without its shadow.
    n: usize,
    /// How much of a pixel the tile covers.
    body: Vec<f32>,
    /// How much of a pixel the thin line inside its edge covers.
    line: Vec<f32>,
    /// How dark its shadow is.
    shadow: Vec<f32>,
}

impl TileForm {
    fn new(n: usize) -> Self {
        let size = n + 2 * margin(n);
        let (middle, half) = (size as f32 / 2.0, n as f32 / 2.0);
        let (down, wide) = (SHADOW.1 * half * 2.0 / TILE, SHADOW.2 * half * 2.0 / TILE);
        let edge = |x: f32, y: f32| tile_edge((x - middle) / half, (y - middle) / half) * half;
        let body = cover(size, |_, _| edge);
        let (mut line, mut shadow) = (vec![0.0; size * size], vec![0.0; size * size]);
        for (i, body) in body.iter().enumerate() {
            let (x, y) = ((i % size) as f32 + 0.5, (i / size) as f32 + 0.5);
            // Further in there is neither.
            if (x - middle).abs().max((y - middle).abs()) < half * 0.8 {
                continue;
            }
            if *body > 0.0 {
                line[i] = (1.0 - (edge(x, y) + 0.5).abs()).max(0.0);
            }
            if *body < 1.0 {
                let t = (0.5 - edge(x, y - down) / (2.0 * wide)).clamp(0.0, 1.0);
                shadow[i] = SHADOW.0 * t * t * (3.0 - 2.0 * t) * (1.0 - body);
            }
        }
        Self {
            n,
            body,
            line,
            shadow,
        }
    }
}

/// A whole tile with its glyph, and [`margin`] around it for its shadow.
fn tile_picture(look: TileLook, tile: &TileForm) -> ColorImage {
    let (room, side) = (margin(tile.n), tile.n as f32);
    let size = tile.n + 2 * room;
    let (middle, half) = (size as f32 / 2.0, side / 2.0);
    let unit = side * GLYPH / 20.0;
    let mut layers: Vec<(Vec<f32>, [f32; 3], f32)> = Vec::new();
    let mut lit = false;
    if let Some((kind, colour)) = look.glyph {
        for (drawing, ink) in glyph(kind) {
            let (colour, strength) = match ink {
                Ink::Glyph(strength) => (colour, strength),
                Ink::Own(colour) => (colour, 1.0),
            };
            layers.push((drawn(&drawing, size, unit), channels(colour), strength));
        }
        // Under a dark glyph a shadow would only look dirty.
        lit = theme::luminance(colour) > theme::luminance(look.ground);
    }
    // All layers together, for their shadow.
    let mut form = vec![0.0_f32; if lit { size * size } else { 0 }];
    for (mask, _, strength) in &layers {
        for (all, a) in form.iter_mut().zip(mask) {
            *all = all.max(a * strength);
        }
    }
    // It lies a little further down, between two rows of pixels.
    let down = GLYPH_SHADOW.1 * side / TILE;
    let (whole, part) = (down as usize, down.fract());
    let mut pixels = Vec::with_capacity(size * size);
    // The glyph and its shadow end before this, seen from the middle.
    let reach = unit * 13.0;
    for y in 0..size {
        let py = y as f32 + 0.5;
        let ground = match look.glyph {
            Some(_) => ground_at(look.ground, (py - room as f32) / side),
            None => channels(look.ground),
        };
        for x in 0..size {
            let i = y * size + x;
            let px = x as f32 + 0.5;
            let mut c = ground;
            if tile.line[i] > 0.0 {
                // Fades out where the top turns into the sides.
                let (up, across) = ((middle - py) / half, (px - middle) / half);
                let top = (up.max(0.0).powi(4) - across.powi(4)).clamp(0.0, 1.0);
                let light = if look.edge { 1.0 } else { top };
                lay(&mut c, [255.0; 3], TOP_LIGHT * light * tile.line[i]);
            }
            if (px - middle).abs().max((py - middle).abs()) < reach {
                if lit {
                    let above = i - whole * size;
                    let a = form[above] * (1.0 - part) + form[above - size] * part;
                    lay(&mut c, [0.0; 3], GLYPH_SHADOW.0 * a);
                }
                for (mask, colour, strength) in layers.iter().filter(|(m, ..)| m[i] > 0.0) {
                    lay(&mut c, *colour, mask[i] * strength);
                }
            }
            let body = tile.body[i];
            let [r, g, b] = c.map(|c| (c * body).round() as u8);
            let a = ((body + tile.shadow[i]) * 255.0).round() as u8;
            pixels.push(Color32::from_rgba_premultiplied(r, g, b, a));
        }
    }
    ColorImage::new([size, size], pixels)
}

/// The form of a tile of `n` pixels, for what lies over it.
fn wash_picture(n: usize) -> ColorImage {
    let half = n as f32 / 2.0;
    let edge = |x: f32, y: f32| tile_edge(x / half - 1.0, y / half - 1.0) * half;
    white(n, cover(n, |_, _| edge))
}

/// What a kept picture shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Picture {
    Sign(IconKind),
    /// The way of a turn, or the road that goes on (`true`).
    Turn(TurnKind, bool),
    Tile(TileLook),
    Wash,
}

/// The pictures made so far, with the size each was made for.
type Pictures = HashMap<Picture, Vec<(usize, TextureHandle)>>;

/// Most sizes kept of one picture. After that the nearest one is stretched.
const MOST_SIZES: usize = 12;
/// A picture this much larger than its place is still used: an icon that gets
/// smaller under the finger is not drawn again.
const REUSE: f32 = 1.08;

/// The texture of `picture` for a place of `n` pixels, and the size it was made for.
fn kept(ctx: &Context, picture: Picture, n: usize) -> (TextureHandle, usize) {
    let id = Id::unique("icon pictures");
    let known = ctx.data_mut(|d| {
        let pictures: &mut Pictures = d.get_temp_mut_or_default(id);
        let sizes = pictures.get(&picture)?;
        let larger = sizes.iter().filter(|(m, _)| *m >= n);
        let next = larger.min_by_key(|(m, _)| *m);
        let fits = next.filter(|(m, _)| *m as f32 <= n as f32 * REUSE);
        let full = sizes.len() >= MOST_SIZES;
        let any = || next.or_else(|| sizes.iter().max_by_key(|(m, _)| *m));
        let found = fits.or_else(|| if full { any() } else { None });
        found.map(|(m, texture)| (texture.clone(), *m))
    });
    if let Some(known) = known {
        return known;
    }
    let image = match picture {
        Picture::Sign(kind) => sign_picture(kind, n),
        Picture::Turn(kind, road) => turn_picture(kind, road, n),
        Picture::Tile(look) => tile_picture(look, &tile_form(ctx, n)),
        Picture::Wash => wash_picture(n),
    };
    // Not inside `data_mut`: loading a texture locks the context too.
    let texture = ctx.load_texture("icon", image, TextureOptions::LINEAR);
    ctx.data_mut(|d| {
        let pictures: &mut Pictures = d.get_temp_mut_or_default(id);
        let sizes = pictures.entry(picture).or_default();
        sizes.push((n, texture.clone()));
    });
    (texture, n)
}

/// The form of the tiles made last, which are mostly of one size.
fn tile_form(ctx: &Context, n: usize) -> Arc<TileForm> {
    let id = Id::unique("icon tile form");
    let last: Option<Arc<TileForm>> = ctx.data(|d| d.get_temp(id));
    if let Some(form) = last.filter(|form| form.n == n) {
        return form;
    }
    let form = Arc::new(TileForm::new(n));
    ctx.data_mut(|d| d.insert_temp(id, form.clone()));
    form
}

/// Shows `picture` in the middle of `rect`, dyed with `tint`. Pixel on pixel where
/// it was made for this size.
fn show(painter: &Painter, picture: Picture, rect: Rect, tint: Color32) {
    let scale = painter.ctx().pixels_per_point();
    let side = rect.width().min(rect.height()) * scale;
    if side.is_nan() || side < 1.0 || tint == Color32::TRANSPARENT {
        return;
    }
    // No icon is larger than this.
    let n = (side.round() as usize).min(1024);
    let (texture, made) = kept(painter.ctx(), picture, n);
    let whole = texture.resolution()[0] as f32;
    let mut size = whole * side / made as f32;
    let mut at = rect.center().to_vec2() * scale - vec2(size, size) / 2.0;
    if made == n {
        size = whole;
        at = (rect.center().to_vec2() * scale - vec2(size, size) / 2.0).round();
    }
    let place = Rect::from_min_size((at / scale).to_pos2(), vec2(size, size) / scale);
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    painter.image(texture.id(), place, uv, tint);
}

/// Draws an app's tile: superellipse, light from above, shadow and glyph. The
/// shadow lies outside of `rect`.
pub fn paint_tile(painter: &Painter, rect: Rect, look: TileLook, opacity: f32) {
    let tint = Color32::WHITE.gamma_multiply(opacity);
    show(painter, Picture::Tile(look), rect, tint);
}

/// Lays `colour` over a tile, in its form: the finger is on it.
pub fn paint_wash(painter: &Painter, rect: Rect, colour: Color32) {
    show(painter, Picture::Wash, rect, colour);
}

/// A line in the form of a tile: around one, or for a place without one.
pub fn paint_tile_line(painter: &Painter, rect: Rect, line: Stroke) {
    let half = rect.size() / 2.0;
    let along = |v: f32| v.signum() * v.abs().powf(0.4);
    let points = (0..96).map(|i| {
        let (y, x) = (i as f32 * std::f32::consts::TAU / 96.0).sin_cos();
        rect.center() + vec2(along(x) * half.x, along(y) * half.y)
    });
    painter.add(egui::Shape::closed_line(points.collect(), line));
}

/// Four bars that grow to the right, the first `lit` of them in `color` and the
/// rest in `dim`.
pub fn paint_signal(painter: &Painter, rect: Rect, lit: u8, color: Color32, dim: Color32) {
    let pitch = rect.width() / 4.0;
    for i in 0..4_u8 {
        let height = rect.height() * (0.4 + 0.2 * f32::from(i));
        let left = rect.left() + pitch * f32::from(i);
        let bar = Rect::from_min_max(
            pos2(left, rect.bottom() - height),
            pos2(left + pitch * 0.68, rect.bottom()),
        );
        let ink = if i < lit { color } else { dim };
        painter.rect_filled(bar, pitch * 0.2, ink);
    }
}

/// A line across `rect`: what is drawn there is missing. `ink` stands out from it.
pub fn paint_missing(painter: &Painter, rect: Rect, ink: Color32) {
    let away = vec2(1.0, 1.0) * rect.width().min(rect.height()) * 0.42;
    let c = rect.center();
    let line = Stroke::new((rect.height() * 0.12).max(2.0), ink);
    painter.line_segment([c - away, c + away], line);
}

/// Draws `kind` filling `rect` (a square is best) in `color`.
pub fn paint(painter: &Painter, kind: IconKind, rect: Rect, color: Color32) {
    show(painter, Picture::Sign(kind), rect, color);
}

/// The middle of the roundabout in `rect`, where its number goes.
pub fn roundabout_centre(rect: Rect) -> egui::Pos2 {
    let unit = rect.width() * SIGN_GRID / 24.0;
    rect.center() + vec2(ROUND.0 - MID, ROUND.1 - MID) * unit
}

/// Draws the arrow of a turn in `color`. [`TurnKind::Unknown`] has none.
pub fn paint_turn(painter: &Painter, kind: TurnKind, rect: Rect, color: Color32) {
    // Its number is not part of the drawing.
    let kind = match kind {
        TurnKind::Roundabout { .. } => TurnKind::Roundabout { exit: 0 },
        kind => kind,
    };
    let Some((_, road)) = turn(kind) else { return };
    if road.is_some() {
        let faint = color.gamma_multiply(ROAD);
        show(painter, Picture::Turn(kind, true), rect, faint);
    }
    show(painter, Picture::Turn(kind, false), rect, color);
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use carlink_core::AppId;

    use super::*;
    use crate::theme::{Palette, contrast};
    use crate::tiles::{icon_for, look_for};

    #[test]
    fn every_icon_has_a_distinct_label() {
        let mut labels: Vec<&str> = IconKind::ALL.iter().map(|k| k.label()).collect();
        let total = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), total);
        assert_eq!(total, 62);
    }

    /// The apps with a tile of our own drawing.
    fn apps() -> [AppId; 10] {
        [
            AppId::Search,
            AppId::Waze,
            AppId::GoogleMaps,
            AppId::Spotify,
            AppId::YouTube,
            AppId::Phone,
            AppId::Starlink,
            AppId::Assistant,
            AppId::Settings,
            AppId::Android("com.example.app".into()),
        ]
    }

    fn look(app: &AppId) -> TileLook {
        look_for(app, icon_for(app), None)
    }

    /// Puts `picture` on `sheet` with its corner at `x`, `y`, dyed with `tint`.
    fn stamp(sheet: &mut image::RgbImage, picture: &ColorImage, x: usize, y: usize, tint: Color32) {
        let w = picture.width();
        for (i, pixel) in picture.pixels().iter().enumerate() {
            let at = sheet.get_pixel_mut((x + i % w) as u32, (y + i / w) as u32);
            let (source, dye) = (channels(*pixel), channels(tint));
            let through = 1.0 - f32::from(pixel.a()) / 255.0;
            for c in 0..3 {
                let light = source[c] * dye[c] / 255.0 + f32::from(at.0[c]) * through;
                at.0[c] = light.round() as u8;
            }
        }
    }

    /// Draws the contact sheets again:
    /// `cargo test -p carlink-shell --lib contact_sheets -- --ignored`
    #[test]
    #[ignore = "writes the pictures in assets/icons"]
    fn contact_sheets() {
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons");
        std::fs::create_dir_all(&folder).unwrap();
        for (name, p) in [("night", Palette::DARK), ("day", Palette::LIGHT)] {
            // Tiles of 170 and 87 px, on the page and on the brightest curve.
            let mut sheet = image::RgbImage::new(10 * 200 + 20, 660);
            for (_, y, pixel) in sheet.enumerate_pixels_mut() {
                let ground = if y < 330 { p.background } else { p.curves[1] };
                pixel.0 = [ground.r(), ground.g(), ground.b()];
            }
            for (i, app) in apps().iter().enumerate() {
                for (n, x, y) in [(170, 25, 25), (87, 66, 218)] {
                    let picture = tile_picture(look(app), &TileForm::new(n));
                    let (x, y) = (i * 200 + x - margin(n), y - margin(n));
                    stamp(&mut sheet, &picture, x, y, Color32::WHITE);
                    stamp(&mut sheet, &picture, x, y + 330, Color32::WHITE);
                }
            }
            sheet
                .save(folder.join(format!("tiles-{name}.png")))
                .unwrap();

            // Signs as large as on both tiles, and as in a row of a list.
            let ground = [p.background.r(), p.background.g(), p.background.b()];
            let mut sheet = image::RgbImage::from_pixel(1840, 860, image::Rgb(ground));
            for (i, kind) in IconKind::ALL.iter().enumerate() {
                let (x, y) = (i % 13 * 140 + 24, i / 13 * 170 + 15);
                for (n, dx, dy) in [(92, 0, 0), (47, 0, 100), (30, 60, 108)] {
                    stamp(&mut sheet, &sign_picture(*kind, n), x + dx, y + dy, p.text);
                }
            }
            sheet
                .save(folder.join(format!("signs-{name}.png")))
                .unwrap();
        }
    }

    /// Every turn with an arrow.
    const TURNS: [TurnKind; 11] = [
        TurnKind::Straight,
        TurnKind::Left,
        TurnKind::Right,
        TurnKind::SlightLeft,
        TurnKind::SlightRight,
        TurnKind::SharpLeft,
        TurnKind::SharpRight,
        TurnKind::UTurn,
        TurnKind::ExitLeft,
        TurnKind::ExitRight,
        TurnKind::Roundabout { exit: 0 },
    ];

    /// The same for the arrows of the turns, in the two sizes they are shown in and
    /// a large one:
    /// `cargo test -p carlink-shell --lib turn_sheet -- --ignored`
    #[test]
    #[ignore = "writes the pictures in assets/icons"]
    fn turn_sheet() {
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons");
        for (name, p) in [("night", Palette::DARK), ("day", Palette::LIGHT)] {
            let ground = [p.background.r(), p.background.g(), p.background.b()];
            let mut sheet = image::RgbImage::from_pixel(11 * 180 + 20, 270, image::Rgb(ground));
            for (i, kind) in TURNS.into_iter().enumerate() {
                for (n, dx, dy) in [(160, 0, 0), (74, 0, 170), (64, 90, 175)] {
                    let (x, y) = (i * 180 + 20 + dx, 15 + dy);
                    let faint = p.background.lerp_to_gamma(p.text, ROAD);
                    for (road, ink) in [(true, faint), (false, p.text)] {
                        stamp(&mut sheet, &turn_picture(kind, road, n), x, y, ink);
                    }
                }
            }
            let file = folder.join(format!("turns-{name}.png"));
            sheet.save(file).unwrap();
        }
    }

    #[test]
    fn every_turn_but_the_unknown_one_has_its_own_arrow() {
        let ctx = Context::default();
        for kind in [TurnKind::Unknown, TurnKind::Arrive] {
            assert!(turn(kind).is_none(), "{kind:?}");
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                let place = Rect::from_min_size(pos2(0.0, 0.0), vec2(74.0, 74.0));
                paint_turn(ui.painter(), kind, place, Color32::WHITE);
            });
            full.textures_delta.clear();
            assert!(full.shapes.is_empty(), "{kind:?}");
        }
        let n = 240;
        let whole = |kind, n: usize| {
            let (way, road) = turn(kind).expect("an arrow");
            let mut mask = drawn(&way, n, n as f32 / 24.0);
            if let Some(road) = road {
                for (all, a) in mask.iter_mut().zip(drawn(&road, n, n as f32 / 24.0)) {
                    *all = all.max(a * ROAD);
                }
            }
            mask
        };
        for kind in TURNS {
            let mask = whole(kind, n);
            let seen = mask.iter().enumerate().filter(|(_, a)| **a > 0.2);
            let (mut low, mut high) = ([n; 2], [0; 2]);
            for (i, _) in seen {
                for (k, at) in [i % n, i / n].into_iter().enumerate() {
                    (low[k], high[k]) = (low[k].min(at), high[k].max(at + 1));
                }
            }
            for k in 0..2 {
                let (a, b) = (low[k] as f32 / 10.0, high[k] as f32 / 10.0);
                assert!(a >= 0.5 && b <= 23.5, "{kind:?}: {a} to {b}");
                assert!(((a + b) / 2.0 - MID).abs() < 1.3, "{kind:?}: {a} to {b}");
            }
        }
        // As large as in the side bar, and blurred by a glance.
        let masks = TURNS.map(|kind| blurred(&whole(kind, 74), 74, 3.0));
        for i in 0..masks.len() {
            for j in 0..i {
                let apart = difference(&masks[i], &masks[j]);
                assert!(apart > 0.15, "{:?} and {:?}: {apart}", TURNS[i], TURNS[j]);
            }
        }
    }

    #[test]
    fn a_roundabout_points_nowhere() {
        let n = 240;
        let (way, road) = turn(TurnKind::Roundabout { exit: 1 }).expect("a sign");
        assert!(road.is_none());
        let mask = drawn(&way, n, n as f32 / 24.0);
        for (i, a) in mask.iter().enumerate() {
            let (x, y) = (i % n, i / n);
            let other = mask[y * n + n - 1 - x];
            assert!((a - other).abs() < 0.01, "left and right at {x}, {y}");
        }
        // The ring is closed, and the way in is below it.
        let seen = |y: f32| mask[(y * 10.0) as usize * n + n / 2] > 0.5;
        assert!(seen(ROUND.1 - ROUND_R) && seen(ROUND.1 + ROUND_R));
        assert!(seen(22.5) && !seen(ROUND.1));
    }

    #[test]
    fn a_drawing_keeps_inside_its_grid_and_in_the_middle() {
        let n = 240;
        // These two lie on the whole sign, in the same place.
        let parts = [IconKind::WifiWeak, IconKind::WifiFair];
        for kind in IconKind::ALL.iter().filter(|kind| !parts.contains(kind)) {
            let mask = drawn(&sign(*kind), n, n as f32 / 24.0);
            let (mut low, mut high) = ([n; 2], [0; 2]);
            for (i, _) in mask.iter().enumerate().filter(|(_, a)| **a > 0.5) {
                for (k, at) in [i % n, i / n].into_iter().enumerate() {
                    (low[k], high[k]) = (low[k].min(at), high[k].max(at + 1));
                }
            }
            for k in 0..2 {
                let (a, b) = (low[k] as f32 / 10.0, high[k] as f32 / 10.0);
                assert!(a >= 1.0 && b <= 23.0, "{kind:?}: {a} to {b}");
                assert!(((a + b) / 2.0 - MID).abs() < 1.3, "{kind:?}: {a} to {b}");
            }
            let (w, h) = (high[0] - low[0], high[1] - low[1]);
            assert!(w.max(h) >= 150, "{kind:?} is small: {w} x {h}");
        }
    }

    #[test]
    fn a_glyph_is_seen_on_its_tile() {
        for app in apps() {
            let look = look(&app);
            let (kind, ink) = look.glyph.expect("a glyph");
            for t in [0.5 - GLYPH / 2.0, 0.5, 0.5 + GLYPH / 2.0] {
                let [r, g, b] = ground_at(look.ground, t).map(|c| c.round() as u8);
                let ground = Color32::from_rgb(r, g, b);
                // The map has its own colours; the pin is the sign.
                let ink = if kind == IconKind::Maps {
                    Color32::from_rgb(0xEA, 0x43, 0x35)
                } else {
                    ink
                };
                let seen = contrast(ground, ink);
                assert!(seen >= 3.0, "{app:?} at {t}: {seen:.2}");
            }
        }
    }

    /// `mask` of `n` x `n` pixels with a blur of `r` px.
    fn blurred(mask: &[f32], n: usize, r: f32) -> Vec<f32> {
        let reach = (r * 3.0).ceil() as isize;
        let weights: Vec<f32> = (-reach..=reach)
            .map(|i| (-(i * i) as f32 / (2.0 * r * r)).exp())
            .collect();
        let sum: f32 = weights.iter().sum();
        // Along the rows (step 1), then down the columns (step n).
        let pass = |from: &[f32], step: usize| -> Vec<f32> {
            let at = |i: usize| {
                let along = i / step % n;
                let start = i - along * step;
                let near = weights.iter().zip(along as isize - reach..);
                near.filter(|(_, k)| (0..n as isize).contains(k))
                    .map(|(w, k)| from[start + k as usize * step] * w)
                    .sum::<f32>()
                    / sum
            };
            (0..n * n).map(at).collect()
        };
        pass(&pass(mask, 1), n)
    }

    /// How different two masks are: 0 the same, 1 nothing in common.
    fn difference(a: &[f32], b: &[f32]) -> f32 {
        let apart: f32 = a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum();
        let all: f32 = a.iter().zip(b).map(|(a, b)| a + b).sum();
        apart / all
    }

    #[test]
    fn icons_are_told_apart_when_blurred() {
        // As large as on a tile of 87 px: the hardest case.
        let n = 47;
        let masks: Vec<Vec<f32>> = IconKind::ALL
            .iter()
            .map(|k| blurred(&drawn(&sign(*k), n, n as f32 / 24.0), n, 3.0))
            .collect();
        let closest = |masks: &[Vec<f32>], kinds: &[IconKind]| {
            let mut pairs = Vec::new();
            for i in 0..masks.len() {
                for j in 0..i {
                    pairs.push((difference(&masks[i], &masks[j]), kinds[i], kinds[j]));
                }
            }
            pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
            println!("closest: {:?}", &pairs[..8]);
            pairs[0]
        };
        let near = closest(&masks, IconKind::ALL);
        assert!(near.0 > 0.1, "{near:?}");
        // The drawings alone tell the apps apart, without the colours of the tiles.
        let tiles = apps().map(|app| icon_for(&app));
        let masks = tiles.map(|kind| {
            let mut whole = vec![0.0; n * n];
            for (drawing, ink) in glyph(kind) {
                let strength = if let Ink::Glyph(s) = ink { s } else { 1.0 };
                for (w, a) in whole.iter_mut().zip(drawn(&drawing, n, n as f32 / 24.0)) {
                    *w += (1.0 - *w) * a * strength;
                }
            }
            blurred(&whole, n, 3.0)
        });
        let near = closest(&masks, &tiles);
        assert!(near.0 > 0.15, "{near:?}");
    }

    /// Runs `draw` in one picture. How many textures it made, and whether it asked
    /// for another picture.
    fn made(ctx: &Context, draw: impl Fn(&Painter)) -> (usize, bool) {
        let mut full = ctx.run_ui(egui::RawInput::default(), |ui| draw(ui.painter()));
        let count = full.textures_delta.set.len();
        let mut views = full.viewport_output.values();
        let again = views.any(|v| v.repaint_delay < std::time::Duration::from_secs(60));
        full.textures_delta.clear();
        (count, again)
    }

    #[test]
    fn a_picture_is_made_once_and_serves_the_pressed_icon_too() {
        let ctx = Context::default();
        let all = |side: f32| {
            move |painter: &Painter| {
                let rect = Rect::from_center_size(pos2(200.0, 200.0), vec2(side, side));
                paint_tile(painter, rect, look(&AppId::Phone), 1.0);
                paint_wash(painter, rect, Color32::from_black_alpha(71));
                paint(painter, IconKind::Mic, rect, Color32::WHITE);
            }
        };
        // Lets the first pictures of egui go by.
        for _ in 0..4 {
            made(&ctx, |_| {});
        }
        assert_eq!(made(&ctx, all(170.0)), (3, false));
        for side in [170.0, 166.4, 163.0, 159.8, 170.0] {
            assert_eq!(made(&ctx, all(side)), (0, false), "{side}");
        }
        assert_eq!(made(&ctx, all(87.0)), (3, false));
        // However many sizes are asked for, only so many are kept.
        for side in 1..60 {
            made(&ctx, all(side as f32 * 9.0));
        }
        let most = ctx.data_mut(|d| {
            let pictures: &mut Pictures = d.get_temp_mut_or_default(Id::unique("icon pictures"));
            pictures.values().map(Vec::len).max()
        });
        assert_eq!(most, Some(MOST_SIZES));
    }

    #[test]
    fn a_tile_is_solid_inside_and_clear_outside() {
        for n in [87, 170] {
            let picture = tile_picture(look(&AppId::Phone), &TileForm::new(n));
            let size = picture.width();
            let at = |x: usize, y: usize| picture.pixels()[y * size + x];
            assert_eq!(at(0, 0), Color32::TRANSPARENT, "the shadow ends in time");
            assert_eq!(at(size / 2, size - 1).a(), 0);
            assert_eq!(at(size / 2, size / 2).a(), 255);
            // The corner is round: shadow only.
            assert!(at(margin(n) + 2, margin(n) + 2).a() < 60);
        }
        // Under an app's own picture it has one colour all over.
        let white = look_for(&AppId::Waze, IconKind::Waze, Some(Color32::WHITE));
        let picture = tile_picture(white, &TileForm::new(170));
        let size = picture.width();
        for y in [40, size / 2, size - 40] {
            assert_eq!(picture.pixels()[y * size + size / 2], Color32::WHITE);
        }
    }

    /// `cargo test --release -p carlink-shell --lib time_to_make -- --ignored --nocapture`
    #[test]
    #[ignore = "only measures"]
    fn time_to_make_the_pictures() {
        let time = |what: &str, work: &dyn Fn()| {
            let mut runs: Vec<f64> = (0..15)
                .map(|_| {
                    let start = Instant::now();
                    work();
                    start.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            runs.sort_by(f64::total_cmp);
            println!("{what}: {:.2} ms", runs[7]);
        };
        let tile = |app: &AppId, form: &TileForm| {
            std::hint::black_box(tile_picture(look(app), form));
        };
        let sign = |kind: &IconKind, n| {
            std::hint::black_box(sign_picture(*kind, n));
        };
        for n in [170, 87] {
            time(&format!("the form of a tile of {n}"), &|| {
                std::hint::black_box(TileForm::new(n));
            });
            let form = TileForm::new(n);
            for app in apps() {
                time(&format!("{app:?} {n}"), &|| tile(&app, &form));
            }
        }
        time("home: 8 tiles at 170, 3 at 87, 4 signs", &|| {
            let (large, small) = (TileForm::new(170), TileForm::new(87));
            apps()[..8].iter().for_each(|app| tile(app, &large));
            apps()[..3].iter().for_each(|app| tile(app, &small));
            IconKind::ALL[..4].iter().for_each(|kind| sign(kind, 48));
        });
        time("all signs at 48", &|| {
            IconKind::ALL.iter().for_each(|kind| sign(kind, 48));
        });
        time("the form for the press at 170", &|| {
            std::hint::black_box(wash_picture(170));
        });
    }
}
