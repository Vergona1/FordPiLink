//! Our own icons, drawn with egui shapes. No artwork is copied from any platform;
//! the launcher tiles for Waze and Google Maps use the generic `Waze` (navigation
//! face) and `Maps` (folded map) drawings below, not the brands' own marks.

use std::f32::consts::{PI, TAU};

use egui::epaint::PathStroke;
use egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, pos2, vec2};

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
    /// Heart outline or filled.
    Heart,
    /// Speaker with waves.
    Volume,
    /// Speaker with a slash.
    Mute,
    /// Fuel pump.
    Fuel,
    /// Wi-Fi arcs.
    Wifi,
    /// Bluetooth rune.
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
    /// Navigation face (Waze launcher tile).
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
        Self::Settings,
        Self::Play,
        Self::Pause,
        Self::Next,
        Self::Previous,
        Self::Rewind,
        Self::Forward,
        Self::Keyboard,
        Self::Heart,
        Self::Volume,
        Self::Mute,
        Self::Fuel,
        Self::Wifi,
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
        Self::Library,
        Self::Radio,
        Self::Artist,
        Self::Smartphone,
        Self::Warning,
        Self::Queue,
        Self::Missed,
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
            Self::Settings => "settings",
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::Rewind => "rewind",
            Self::Forward => "fast forward",
            Self::Keyboard => "keyboard",
            Self::Heart => "like",
            Self::Volume => "volume",
            Self::Mute => "mute",
            Self::Fuel => "fuel",
            Self::Wifi => "wifi",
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
            Self::Library => "library",
            Self::Radio => "radio",
            Self::Artist => "artist",
            Self::Refresh => "refresh",
            Self::Smartphone => "smartphone",
            Self::Warning => "warning",
            Self::Queue => "queue",
            Self::Missed => "missed call",
        }
    }
}

/// Points of an arc from `a0` to `a1` (radians) around `c`.
fn arc(c: Pos2, r: f32, a0: f32, a1: f32, steps: usize) -> Vec<Pos2> {
    (0..=steps)
        .map(|i| {
            let t = a0 + (a1 - a0) * i as f32 / steps as f32;
            pos2(c.x + r * t.cos(), c.y + r * t.sin())
        })
        .collect()
}

/// A telephone handset, bulging upwards, turned by `turn`.
fn handset(painter: &Painter, c: Pos2, r: f32, turn: f32, color: Color32) {
    let rot = egui::emath::Rot2::from_angle(turn);
    let at = |x: f32, y: f32| c + rot * vec2(x * r, y * r);
    // The grip.
    let grip: Vec<Pos2> = (0..=14)
        .map(|i| {
            let a = -PI / 2.0 + (i as f32 / 14.0 - 0.5) * 1.75;
            at(1.15 * a.cos(), 0.75 + 1.15 * a.sin())
        })
        .collect();
    painter.add(Shape::line(grip, PathStroke::new(r * 0.42, color)));
    // Earpiece and mouthpiece.
    for side in [-1.0, 1.0] {
        painter.add(Shape::convex_polygon(
            vec![
                at(side * 1.12, -0.12),
                at(side * 0.55, -0.12),
                at(side * 0.5, 0.42),
                at(side * 1.08, 0.5),
            ],
            color,
            Stroke::NONE,
        ));
    }
}

/// The folded map in four colours, for the Google Maps icon. Our own drawing.
pub fn paint_colour_map(painter: &Painter, rect: Rect, opacity: f32) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.4;
    let colours = [
        Color32::from_rgb(0x42, 0x85, 0xF4),
        Color32::from_rgb(0x34, 0xA8, 0x53),
        Color32::from_rgb(0xFB, 0xBC, 0x04),
    ];
    for (i, colour) in colours.into_iter().enumerate() {
        let left = -r + r * 2.0 / 3.0 * i as f32;
        let right = left + r * 2.0 / 3.0 - r * 0.05;
        // Every other fold leans the other way.
        let (a, b) = if i % 2 == 0 {
            (-0.75, -0.95)
        } else {
            (-0.95, -0.75)
        };
        let fold = vec![
            c + vec2(left, r * a),
            c + vec2(right, r * b),
            c + vec2(right, r * (b + 1.7)),
            c + vec2(left, r * (a + 1.7)),
        ];
        painter.add(Shape::convex_polygon(
            fold,
            colour.gamma_multiply(opacity),
            Stroke::NONE,
        ));
    }
    let red = Color32::from_rgb(0xEA, 0x43, 0x35).gamma_multiply(opacity);
    let head = c + vec2(0.0, -r * 0.3);
    painter.add(Shape::convex_polygon(
        vec![
            head + vec2(-r * 0.38, r * 0.16),
            head + vec2(r * 0.38, r * 0.16),
            head + vec2(0.0, r * 0.95),
        ],
        red,
        Stroke::NONE,
    ));
    painter.circle_filled(head, r * 0.42, red);
    painter.circle_filled(head, r * 0.16, Color32::WHITE.gamma_multiply(opacity));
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
    let c = rect.center();
    let s = rect.width().min(rect.height());
    let r = s * 0.36;
    let w = (s * 0.09).max(1.5);
    let stroke = Stroke::new(w, color);
    let line = |a: Pos2, b: Pos2| {
        painter.line_segment([a, b], stroke);
    };
    let polyline = |points: Vec<Pos2>| {
        painter.add(Shape::line(points, PathStroke::new(w, color)));
    };
    let fill = |points: Vec<Pos2>| {
        painter.add(Shape::convex_polygon(points, color, Stroke::NONE));
    };
    let round = w * 0.5;

    match kind {
        IconKind::Search => {
            let lens = c + vec2(-r * 0.2, -r * 0.2);
            painter.circle_stroke(lens, r * 0.7, stroke);
            let edge = lens + vec2(r * 0.7, r * 0.7) * 0.707;
            line(edge, c + vec2(r * 1.05, r * 1.05));
        }
        IconKind::Home => {
            polyline(vec![
                c + vec2(-r, -0.05 * s),
                c + vec2(0.0, -r),
                c + vec2(r, -0.05 * s),
            ]);
            polyline(vec![
                c + vec2(-r * 0.7, 0.0),
                c + vec2(-r * 0.7, r * 0.9),
                c + vec2(r * 0.7, r * 0.9),
                c + vec2(r * 0.7, 0.0),
            ]);
        }
        IconKind::Back => {
            polyline(vec![
                c + vec2(r * 0.4, -r),
                c + vec2(-r * 0.6, 0.0),
                c + vec2(r * 0.4, r),
            ]);
        }
        IconKind::Pin => {
            let head = c + vec2(0.0, -r * 0.25);
            polyline(arc(head, r * 0.7, 0.0, TAU - 0.0, 24));
            fill(vec![
                c + vec2(-r * 0.5, -r * 0.1),
                c + vec2(0.0, r * 1.0),
                c + vec2(r * 0.5, -r * 0.1),
            ]);
        }
        IconKind::Music => {
            let heads = [c + vec2(-r * 0.5, r * 0.7), c + vec2(r * 0.55, r * 0.5)];
            let tops = [c + vec2(-r * 0.2, -r * 0.65), c + vec2(r * 0.85, -r * 0.85)];
            for (head, top) in heads.into_iter().zip(tops) {
                painter.circle_filled(head, r * 0.32, color);
                line(pos2(top.x, head.y), top);
            }
            fill(vec![
                tops[0] - vec2(w * 0.5, w),
                tops[1] + vec2(w * 0.5, -w),
                tops[1] + vec2(w * 0.5, w),
                tops[0] + vec2(-w * 0.5, w),
            ]);
        }
        IconKind::Flag => {
            let pole = c + vec2(-r * 0.6, 0.0);
            line(pole + vec2(0.0, -r), pole + vec2(0.0, r));
            fill(vec![
                pole + vec2(0.0, -r),
                pole + vec2(r * 1.5, -r * 0.45),
                pole + vec2(0.0, r * 0.15),
            ]);
        }
        IconKind::Video => {
            painter.rect_stroke(
                Rect::from_center_size(c, vec2(r * 2.1, r * 1.5)),
                round * 3.0,
                stroke,
                egui::StrokeKind::Middle,
            );
            fill(vec![
                c + vec2(-r * 0.3, -r * 0.4),
                c + vec2(r * 0.45, 0.0),
                c + vec2(-r * 0.3, r * 0.4),
            ]);
        }
        // Lying across, earpiece at the top left.
        IconKind::Phone => handset(painter, c, r, -0.75 * PI, color),
        // On the hook.
        IconKind::HangUp => handset(painter, c, r, 0.0, color),
        IconKind::Assistant => {
            // Two slim diamonds.
            for (x, y) in [(1.0, 0.34), (0.34, 1.0)] {
                fill(vec![
                    c + vec2(-r * x, 0.0),
                    c + vec2(0.0, -r * y),
                    c + vec2(r * x, 0.0),
                    c + vec2(0.0, r * y),
                ]);
            }
        }
        IconKind::Mic => {
            painter.rect_filled(
                Rect::from_center_size(c + vec2(0.0, -r * 0.2), vec2(r * 0.9, r * 1.3)),
                r * 0.45,
                color,
            );
            polyline(
                arc(c + vec2(0.0, -r * 0.2), r * 0.7, 0.0, PI, 12)
                    .into_iter()
                    .map(|p| p + vec2(0.0, r * 0.1))
                    .collect(),
            );
            line(c + vec2(0.0, r * 0.7), c + vec2(0.0, r * 0.95));
            line(c + vec2(-r * 0.4, r * 0.95), c + vec2(r * 0.4, r * 0.95));
        }
        IconKind::Settings => {
            painter.circle_stroke(c, r * 0.56, Stroke::new(w * 1.4, color));
            let tooth = Stroke::new(w * 1.5, color);
            for i in 0..8 {
                let a = TAU * i as f32 / 8.0;
                let dir = vec2(a.cos(), a.sin());
                painter.line_segment([c + dir * r * 0.66, c + dir * r * 1.08], tooth);
            }
        }
        IconKind::Play => fill(vec![
            c + vec2(-r * 0.6, -r * 0.9),
            c + vec2(r * 0.9, 0.0),
            c + vec2(-r * 0.6, r * 0.9),
        ]),
        IconKind::Pause => {
            painter.rect_filled(
                Rect::from_center_size(c + vec2(-r * 0.4, 0.0), vec2(r * 0.4, r * 1.8)),
                round,
                color,
            );
            painter.rect_filled(
                Rect::from_center_size(c + vec2(r * 0.4, 0.0), vec2(r * 0.4, r * 1.8)),
                round,
                color,
            );
        }
        IconKind::Next => {
            fill(vec![
                c + vec2(-r * 0.85, -r * 0.85),
                c + vec2(r * 0.55, 0.0),
                c + vec2(-r * 0.85, r * 0.85),
            ]);
            painter.rect_filled(
                Rect::from_center_size(c + vec2(r * 0.75, 0.0), vec2(r * 0.3, r * 1.7)),
                round,
                color,
            );
        }
        IconKind::Previous => {
            fill(vec![
                c + vec2(r * 0.85, -r * 0.85),
                c + vec2(-r * 0.55, 0.0),
                c + vec2(r * 0.85, r * 0.85),
            ]);
            painter.rect_filled(
                Rect::from_center_size(c + vec2(-r * 0.75, 0.0), vec2(r * 0.3, r * 1.7)),
                round,
                color,
            );
        }
        IconKind::Forward => {
            fill(vec![
                c + vec2(-r, -r * 0.8),
                c + vec2(-r * 0.1, 0.0),
                c + vec2(-r, r * 0.8),
            ]);
            fill(vec![
                c + vec2(r * 0.1, -r * 0.8),
                c + vec2(r * 1.1, 0.0),
                c + vec2(r * 0.1, r * 0.8),
            ]);
        }
        IconKind::Rewind => {
            fill(vec![
                c + vec2(r, -r * 0.8),
                c + vec2(r * 0.1, 0.0),
                c + vec2(r, r * 0.8),
            ]);
            fill(vec![
                c + vec2(-r * 0.1, -r * 0.8),
                c + vec2(-r * 1.1, 0.0),
                c + vec2(-r * 0.1, r * 0.8),
            ]);
        }
        IconKind::Keyboard => {
            painter.rect_stroke(
                Rect::from_center_size(c, vec2(r * 2.4, r * 1.7)),
                round * 2.0,
                stroke,
                egui::StrokeKind::Middle,
            );
            for row in 0..2 {
                for col in 0..3 {
                    let x = (col as f32 - 1.0) * r * 0.7;
                    let y = (row as f32 - 1.0) * r * 0.45;
                    painter.circle_filled(c + vec2(x, y), w * 0.45, color);
                }
            }
            line(c + vec2(-r * 0.55, r * 0.45), c + vec2(r * 0.55, r * 0.45));
        }
        IconKind::Heart => {
            // Two lobes, and the body from where its sides touch them to the tip.
            for side in [-1.0, 1.0] {
                painter.circle_filled(c + vec2(side * r * 0.45, -r * 0.25), r * 0.5, color);
            }
            fill(vec![
                c + vec2(-r * 0.6, -r * 0.35),
                c + vec2(r * 0.6, -r * 0.35),
                c + vec2(r * 0.812, r * 0.095),
                c + vec2(0.0, r * 0.95),
                c + vec2(-r * 0.812, r * 0.095),
            ]);
        }
        IconKind::Volume => {
            fill(vec![
                c + vec2(-r, -r * 0.35),
                c + vec2(-r * 0.4, -r * 0.35),
                c + vec2(r * 0.3, -r * 0.9),
                c + vec2(r * 0.3, r * 0.9),
                c + vec2(-r * 0.4, r * 0.35),
                c + vec2(-r, r * 0.35),
            ]);
            polyline(arc(
                c + vec2(r * 0.3, 0.0),
                r * 0.6,
                -PI / 3.0,
                PI / 3.0,
                10,
            ));
            polyline(arc(
                c + vec2(r * 0.3, 0.0),
                r * 1.1,
                -PI / 3.0,
                PI / 3.0,
                10,
            ));
        }
        IconKind::Mute => {
            fill(vec![
                c + vec2(-r, -r * 0.35),
                c + vec2(-r * 0.4, -r * 0.35),
                c + vec2(r * 0.3, -r * 0.9),
                c + vec2(r * 0.3, r * 0.9),
                c + vec2(-r * 0.4, r * 0.35),
                c + vec2(-r, r * 0.35),
            ]);
            line(c + vec2(r * 0.55, -r * 0.5), c + vec2(r * 1.2, r * 0.5));
            line(c + vec2(r * 1.2, -r * 0.5), c + vec2(r * 0.55, r * 0.5));
        }
        IconKind::Fuel => {
            painter.rect_stroke(
                Rect::from_center_size(c + vec2(-r * 0.2, r * 0.1), vec2(r * 1.2, r * 1.8)),
                round * 2.0,
                stroke,
                egui::StrokeKind::Middle,
            );
            painter.rect_filled(
                Rect::from_center_size(c + vec2(-r * 0.2, -r * 0.35), vec2(r * 0.6, r * 0.45)),
                0.0,
                color,
            );
            line(c + vec2(-r * 1.0, r), c + vec2(r * 0.6, r));
            line(c + vec2(0.4 * r, -r * 0.7), c + vec2(0.8 * r, -r * 0.4));
            line(c + vec2(0.8 * r, -r * 0.4), c + vec2(0.8 * r, r * 0.6));
        }
        IconKind::Wifi => {
            for radius in [r * 0.5, r * 0.9, r * 1.3] {
                polyline(arc(
                    c + vec2(0.0, r * 0.6),
                    radius,
                    -PI * 0.75,
                    -PI * 0.25,
                    10,
                ));
            }
            painter.circle_filled(c + vec2(0.0, r * 0.6), w * 0.7, color);
        }
        IconKind::Bluetooth => {
            polyline(vec![
                c + vec2(-r * 0.5, -r * 0.5),
                c + vec2(r * 0.5, r * 0.5),
                c + vec2(0.0, r * 1.0),
                c + vec2(0.0, -r * 1.0),
                c + vec2(r * 0.5, -r * 0.5),
                c + vec2(-r * 0.5, r * 0.5),
            ]);
        }
        IconKind::Clock => {
            painter.circle_stroke(c, r, stroke);
            line(c, c + vec2(0.0, -r * 0.6));
            line(c, c + vec2(r * 0.45, r * 0.2));
        }
        IconKind::Check => polyline(vec![
            c + vec2(-r * 0.9, 0.0),
            c + vec2(-r * 0.2, r * 0.7),
            c + vec2(r, -r * 0.7),
        ]),
        IconKind::Close => {
            line(c + vec2(-r * 0.8, -r * 0.8), c + vec2(r * 0.8, r * 0.8));
            line(c + vec2(-r * 0.8, r * 0.8), c + vec2(r * 0.8, -r * 0.8));
        }
        IconKind::Plus => {
            line(c + vec2(-r, 0.0), c + vec2(r, 0.0));
            line(c + vec2(0.0, -r), c + vec2(0.0, r));
        }
        IconKind::Minus => line(c + vec2(-r, 0.0), c + vec2(r, 0.0)),
        IconKind::Backspace => {
            polyline(vec![
                c + vec2(-r * 0.4, -r * 0.7),
                c + vec2(r, -r * 0.7),
                c + vec2(r, r * 0.7),
                c + vec2(-r * 0.4, r * 0.7),
                c + vec2(-r * 1.0, 0.0),
                c + vec2(-r * 0.4, -r * 0.7),
            ]);
            line(c + vec2(-r * 0.1, -r * 0.3), c + vec2(r * 0.5, r * 0.3));
            line(c + vec2(r * 0.5, -r * 0.3), c + vec2(-r * 0.1, r * 0.3));
        }
        IconKind::Zoom => {
            let lens = c + vec2(-r * 0.2, -r * 0.2);
            painter.circle_stroke(lens, r * 0.75, stroke);
            line(lens + vec2(-r * 0.35, 0.0), lens + vec2(r * 0.35, 0.0));
            line(lens + vec2(0.0, -r * 0.35), lens + vec2(0.0, r * 0.35));
            line(
                lens + vec2(r * 0.75, r * 0.75) * 0.707,
                c + vec2(r * 1.05, r * 1.05),
            );
        }
        IconKind::Fullscreen => {
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let corner = c + vec2(sx * r, sy * r);
                line(corner, corner + vec2(-sx * r * 0.6, 0.0));
                line(corner, corner + vec2(0.0, -sy * r * 0.6));
            }
        }
        IconKind::Shrink | IconKind::Expand => {
            for side in [-1.0, 1.0] {
                let near = c + vec2(side, side) * r * 0.22;
                let far = c + vec2(side, side) * r * 1.05;
                line(near, far);
                let (tip, back) = if kind == IconKind::Shrink {
                    (near, side)
                } else {
                    (far, -side)
                };
                let wing = r * 0.62 * back;
                polyline(vec![tip + vec2(wing, 0.0), tip, tip + vec2(0.0, wing)]);
            }
        }
        IconKind::Thermometer => {
            let mut glass = vec![c + vec2(-r * 0.27, r * 0.45)];
            glass.extend(arc(c + vec2(0.0, -r * 0.7), r * 0.27, PI, TAU, 8));
            glass.push(c + vec2(r * 0.27, r * 0.45));
            polyline(glass);
            painter.circle_filled(c + vec2(0.0, r * 0.7), r * 0.4, color);
        }
        IconKind::Gauge => {
            polyline(arc(c + vec2(0.0, r * 0.2), r, PI, TAU, 16));
            line(c + vec2(0.0, r * 0.2), c + vec2(r * 0.6, -r * 0.5));
        }
        IconKind::Battery => {
            painter.rect_stroke(
                Rect::from_center_size(c, vec2(r * 1.9, r * 1.1)),
                round * 2.0,
                stroke,
                egui::StrokeKind::Middle,
            );
            painter.rect_filled(
                Rect::from_center_size(c + vec2(r * 1.15, 0.0), vec2(r * 0.25, r * 0.5)),
                0.0,
                color,
            );
        }
        IconKind::Link => {
            painter.circle_filled(c, r * 0.45, color);
            painter.circle_stroke(c, r * 0.9, Stroke::new(w * 0.6, color));
        }
        IconKind::Waze => {
            painter.circle_stroke(c, r, stroke);
            painter.circle_filled(c + vec2(-r * 0.35, -r * 0.2), r * 0.13, color);
            painter.circle_filled(c + vec2(r * 0.35, -r * 0.2), r * 0.13, color);
            polyline(arc(
                c + vec2(0.0, r * 0.05),
                r * 0.55,
                0.15 * PI,
                0.85 * PI,
                10,
            ));
        }
        IconKind::Maps => {
            polyline(vec![
                c + vec2(-r, -r * 0.7),
                c + vec2(-r * 0.35, -r * 0.9),
                c + vec2(r * 0.35, -r * 0.7),
                c + vec2(r, -r * 0.9),
                c + vec2(r, r * 0.7),
                c + vec2(r * 0.35, r * 0.9),
                c + vec2(-r * 0.35, r * 0.7),
                c + vec2(-r, r * 0.9),
                c + vec2(-r, -r * 0.7),
            ]);
            painter.circle_filled(c + vec2(0.0, -r * 0.15), r * 0.3, color);
        }
        IconKind::Shuffle => {
            for up in [-1.0_f32, 1.0] {
                let y = r * 0.62;
                polyline(vec![
                    c + vec2(-r, y * up),
                    c + vec2(-r * 0.45, y * up),
                    c + vec2(r * 0.3, -y * up),
                    c + vec2(r * 0.65, -y * up),
                ]);
                fill(vec![
                    c + vec2(r * 0.55, -y * up - r * 0.36),
                    c + vec2(r * 1.1, -y * up),
                    c + vec2(r * 0.55, -y * up + r * 0.36),
                ]);
            }
        }
        IconKind::Repeat => {
            // A round box, open where the arrow comes back in.
            let (x, y) = (r * 1.02, r * 0.74);
            polyline(vec![
                c + vec2(r * 0.05, y),
                c + vec2(x * 0.72, y),
                c + vec2(x, y * 0.66),
                c + vec2(x, -y * 0.66),
                c + vec2(x * 0.72, -y),
                c + vec2(-x * 0.72, -y),
                c + vec2(-x, -y * 0.66),
                c + vec2(-x, y * 0.66),
                c + vec2(-x * 0.72, y),
                c + vec2(-r * 0.62, y),
            ]);
            fill(vec![
                c + vec2(r * 0.12, y - r * 0.42),
                c + vec2(r * 0.12, y + r * 0.42),
                c + vec2(-r * 0.42, y),
            ]);
        }
        IconKind::Library => {
            line(
                c + vec2(-r * 0.85, -r * 0.95),
                c + vec2(-r * 0.85, r * 0.95),
            );
            line(
                c + vec2(-r * 0.25, -r * 0.95),
                c + vec2(-r * 0.25, r * 0.95),
            );
            polyline(vec![
                c + vec2(r * 0.32, r * 0.95),
                c + vec2(r * 0.32, -r * 0.95),
                c + vec2(r * 0.95, -r * 0.58),
                c + vec2(r * 0.95, r * 0.95),
                c + vec2(r * 0.32, r * 0.95),
            ]);
        }
        IconKind::Radio => {
            painter.circle_filled(c, r * 0.24, color);
            for radius in [r * 0.62, r * 1.05] {
                polyline(arc(c, radius, -PI * 0.28, PI * 0.28, 10));
                polyline(arc(c, radius, PI * 0.72, PI * 1.28, 10));
            }
        }
        IconKind::Artist => {
            painter.circle_filled(c + vec2(0.0, -r * 0.45), r * 0.46, color);
            let mut body = arc(c + vec2(0.0, r * 0.95), r * 0.85, -PI, 0.0, 16);
            body.push(c + vec2(r * 0.85, r * 0.95));
            fill(body);
        }
        IconKind::Refresh => {
            let from = -0.35 * PI;
            polyline(arc(c, r * 0.8, from, from + 1.6 * PI, 24));
            let end = c + vec2(from.cos(), from.sin()) * r * 0.8;
            fill(vec![
                end + vec2(-r * 0.55, -r * 0.42),
                end + vec2(r * 0.25, -r * 0.4),
                end + vec2(r * 0.12, r * 0.42),
            ]);
        }
        IconKind::Queue => {
            for (y, left) in [(-0.8, 0.05), (0.0, -1.0), (0.8, -1.0)] {
                line(c + vec2(r * left, r * y), c + vec2(r, r * y));
            }
            fill(vec![
                c + vec2(-r, -r * 1.2),
                c + vec2(-r * 0.3, -r * 0.8),
                c + vec2(-r, -r * 0.4),
            ]);
        }
        IconKind::Missed => {
            polyline(vec![
                c + vec2(-r * 1.05, -r * 0.55),
                c + vec2(-r * 0.05, r * 0.45),
                c + vec2(r * 1.05, -r * 0.65),
            ]);
            polyline(vec![
                c + vec2(r * 0.35, -r * 0.7),
                c + vec2(r * 1.1, -r * 0.7),
                c + vec2(r * 1.1, r * 0.05),
            ]);
        }
        IconKind::Warning => {
            let (top, side) = (c + vec2(0.0, -r), c + vec2(r * 1.1, r * 0.9));
            let other = pos2(2.0 * c.x - side.x, side.y);
            painter.add(Shape::closed_line(
                vec![top, side, other],
                PathStroke::new(w, color),
            ));
            line(c + vec2(0.0, -r * 0.3), c + vec2(0.0, r * 0.25));
            painter.circle_filled(c + vec2(0.0, r * 0.57), w * 0.55, color);
        }
        IconKind::Smartphone => {
            painter.rect_stroke(
                Rect::from_center_size(c, vec2(r * 1.25, r * 2.1)),
                round * 3.0,
                stroke,
                egui::StrokeKind::Middle,
            );
            painter.circle_filled(c + vec2(0.0, r * 0.68), w * 0.5, color);
        }
        IconKind::App => {
            let side = r * 0.8;
            let radius = egui::CornerRadius::same((side * 0.25).clamp(1.0, 40.0) as u8);
            for (dx, dy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let centre = c + vec2(dx * r * 0.55, dy * r * 0.55);
                painter.rect_filled(
                    Rect::from_center_size(centre, vec2(side, side)),
                    radius,
                    color,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_has_a_distinct_label() {
        let mut labels: Vec<&str> = IconKind::ALL.iter().map(|k| k.label()).collect();
        let total = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), total);
        assert_eq!(total, 52);
    }
}
