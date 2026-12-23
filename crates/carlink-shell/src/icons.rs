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
    /// Skip forward.
    Next,
    /// Skip back.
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
    /// Fullscreen corners.
    Fullscreen,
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
}

impl IconKind {
    /// Every kind, for tests and galleries.
    pub const ALL: &'static [IconKind] = &[
        Self::Search,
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
        Self::Fullscreen,
        Self::Thermometer,
        Self::Gauge,
        Self::Battery,
        Self::Link,
        Self::Waze,
        Self::Maps,
        Self::App,
    ];

    /// A short name for logs and accessibility labels.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Search => "search",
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
            Self::Fullscreen => "fullscreen",
            Self::Thermometer => "temperature",
            Self::Gauge => "gauge",
            Self::Battery => "battery",
            Self::Link => "link",
            Self::Waze => "navigation",
            Self::Maps => "map",
            Self::App => "app",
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
            let left = c + vec2(-r * 0.45, r * 0.55);
            let right = c + vec2(r * 0.55, r * 0.35);
            painter.circle_filled(left, r * 0.38, color);
            painter.circle_filled(right, r * 0.38, color);
            line(left + vec2(r * 0.33, 0.0), c + vec2(r * 0.33, -r * 0.9));
            line(right + vec2(r * 0.33, 0.0), c + vec2(r * 0.88, -r * 1.0));
            line(c + vec2(r * 0.33, -r * 0.9), c + vec2(r * 0.88, -r * 1.0));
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
        IconKind::Phone => {
            polyline(arc(c, r, PI * 1.1, PI * 1.9, 16));
            painter.circle_filled(c + vec2(-r * 0.95, -r * 0.1), r * 0.3, color);
            painter.circle_filled(c + vec2(r * 0.95, -r * 0.1), r * 0.3, color);
        }
        IconKind::HangUp => {
            polyline(arc(c, r, PI * 0.1, PI * 0.9, 16));
            painter.circle_filled(c + vec2(-r * 0.95, r * 0.1), r * 0.3, color);
            painter.circle_filled(c + vec2(r * 0.95, r * 0.1), r * 0.3, color);
        }
        IconKind::Assistant => {
            let mut points = Vec::with_capacity(16);
            for i in 0..16 {
                let a = -PI / 2.0 + TAU * i as f32 / 16.0;
                let radius = if i % 4 == 0 { r } else { r * 0.3 };
                points.push(c + vec2(radius * a.cos(), radius * a.sin()));
            }
            fill(points);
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
            painter.circle_stroke(c, r * 0.5, stroke);
            for i in 0..8 {
                let a = TAU * i as f32 / 8.0;
                let dir = vec2(a.cos(), a.sin());
                line(c + dir * r * 0.7, c + dir * r);
            }
            painter.circle_stroke(c, r * 0.85, Stroke::new(w * 0.5, color));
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
                c + vec2(-r, -r * 0.8),
                c + vec2(r * 0.3, 0.0),
                c + vec2(-r, r * 0.8),
            ]);
            fill(vec![
                c + vec2(0.0, -r * 0.8),
                c + vec2(r * 1.2, 0.0),
                c + vec2(0.0, r * 0.8),
            ]);
        }
        IconKind::Previous => {
            fill(vec![
                c + vec2(r, -r * 0.8),
                c + vec2(-r * 0.3, 0.0),
                c + vec2(r, r * 0.8),
            ]);
            fill(vec![
                c + vec2(0.0, -r * 0.8),
                c + vec2(-r * 1.2, 0.0),
                c + vec2(0.0, r * 0.8),
            ]);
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
                    let y = (row as f32 - 0.5) * r * 0.6;
                    painter.circle_filled(c + vec2(x, y), w * 0.6, color);
                }
            }
            line(c + vec2(-r * 0.6, r * 0.5), c + vec2(r * 0.6, r * 0.5));
        }
        IconKind::Heart => {
            let top = c + vec2(0.0, -r * 0.2);
            painter.circle_stroke(top + vec2(-r * 0.45, 0.0), r * 0.5, stroke);
            painter.circle_stroke(top + vec2(r * 0.45, 0.0), r * 0.5, stroke);
            polyline(vec![
                c + vec2(-r * 0.92, -r * 0.1),
                c + vec2(0.0, r * 0.95),
                c + vec2(r * 0.92, -r * 0.1),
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
        IconKind::Fullscreen => {
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let corner = c + vec2(sx * r, sy * r);
                line(corner, corner + vec2(-sx * r * 0.6, 0.0));
                line(corner, corner + vec2(0.0, -sy * r * 0.6));
            }
        }
        IconKind::Thermometer => {
            polyline(vec![c + vec2(-r * 0.25, -r), c + vec2(-r * 0.25, r * 0.4)]);
            polyline(vec![c + vec2(r * 0.25, -r), c + vec2(r * 0.25, r * 0.4)]);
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
        assert_eq!(total, 38);
    }
}
