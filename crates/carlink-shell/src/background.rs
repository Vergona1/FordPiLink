//! Ridgeline: the landscape that drifts behind the home screen.
//!
//! Three ridge layers move sideways at different speeds under a sun or a moon.
//! Their shapes are worked out once per size and colour set, and after that only
//! moved. When the landscape is covered it stands still and later goes on from
//! where it was.

use std::f32::consts::TAU;
use std::sync::Arc;

use egui::epaint::{Mesh, PathStroke};
use egui::{Color32, Painter, Pos2, Rect, Shape, pos2, vec2};

use crate::theme::Palette;

/// Time between two pictures, ms. Every picture is also captured, encoded and
/// sent to the car, so this is kept low on purpose.
pub const FRAME_MS: u64 = 125;

/// A longer pause between two pictures was no drift but a covered screen.
const LONGEST_STEP_MS: u64 = 400;

/// Steps across one screen width.
const STEPS: usize = 96;

/// One layer: height of its base, height of its hills (both of the screen
/// height), speed in px per second, and the shape number.
const LAYERS: [(f32, f32, f32, f32); 3] = [
    (0.50, 0.150, 2.0, 1.0),
    (0.64, 0.130, 5.0, 2.0),
    (0.79, 0.110, 9.0, 3.0),
];

/// Height of a ridge above its base, `0.0..1.0` around the screen once.
fn hill(turn: f32, n: f32) -> f32 {
    let u = turn * TAU;
    (u * n + n).sin() * 0.5
        + (u * (n * 2.0 + 1.0) + n * 2.0).sin() * 0.28
        + (u * (n + 3.0)).sin().abs() * 0.34
}

struct Cache {
    rect: Rect,
    palette: Palette,
    sky: Arc<Mesh>,
    /// Body and top edge of each layer, two screens wide.
    ridges: Vec<(Mesh, Vec<Pos2>, Color32)>,
}

/// The landscape and how far it has drifted.
#[derive(Default)]
pub struct Ridgeline {
    /// Seconds of movement so far.
    drift_s: f32,
    last_ms: Option<u64>,
    cache: Option<Cache>,
}

impl std::fmt::Debug for Ridgeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ridgeline")
            .field("drift_s", &self.drift_s)
            .finish_non_exhaustive()
    }
}

impl Ridgeline {
    /// Draws the landscape into `rect`, with the sun or moon at `light_x`.
    pub fn paint(
        &mut self,
        painter: &Painter,
        rect: Rect,
        light_x: f32,
        p: &Palette,
        now_ms: u64,
        moving: bool,
    ) {
        self.advance(now_ms, moving);
        if self
            .cache
            .as_ref()
            .is_none_or(|c| c.rect != rect || c.palette != *p)
        {
            self.cache = Some(build(rect, p));
        }
        let Some(cache) = &self.cache else { return };
        let painter = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
        painter.add(Shape::Mesh(cache.sky.clone()));
        painter.circle_filled(
            pos2(light_x, rect.top() + rect.height() * 0.465),
            rect.height() * 0.075,
            p.celestial,
        );
        for ((body, edge, colour), layer) in cache.ridges.iter().zip(LAYERS) {
            let by = vec2(-(self.drift_s * layer.2) % rect.width(), 0.0);
            let mut body = body.clone();
            body.translate(by);
            painter.add(Shape::mesh(body));
            // A line is smoothed at its sides, the edge of a mesh is not.
            let edge: Vec<Pos2> = edge.iter().map(|at| *at + by).collect();
            painter.add(Shape::line(edge, PathStroke::new(1.5, *colour)));
        }
    }

    fn advance(&mut self, now_ms: u64, moving: bool) {
        let step = self.last_ms.map_or(0, |last| now_ms.saturating_sub(last));
        self.last_ms = Some(now_ms);
        if moving && step <= LONGEST_STEP_MS {
            self.drift_s += step as f32 / 1000.0;
        }
        // Every layer is back at its start after a width at its whole speed; far
        // beyond any screen this keeps the number small enough to stay exact.
        if self.drift_s > 1.0e6 {
            self.drift_s = 0.0;
        }
    }
}

fn build(rect: Rect, p: &Palette) -> Cache {
    let mut sky = Mesh::default();
    for (at, colour) in [
        (rect.left_top(), p.sky_top),
        (rect.right_top(), p.sky_top),
        (rect.right_bottom(), p.sky_bottom),
        (rect.left_bottom(), p.sky_bottom),
    ] {
        sky.colored_vertex(at, colour);
    }
    sky.add_triangle(0, 1, 2);
    sky.add_triangle(0, 2, 3);

    let colours = [p.ridge_far, p.ridge_mid, p.ridge_near];
    let ridges = LAYERS
        .iter()
        .zip(colours)
        .map(|((base, height, _, n), colour)| {
            let mut mesh = Mesh::default();
            let mut edge = Vec::with_capacity(STEPS * 2 + 1);
            for i in 0..=STEPS * 2 {
                let turn = i as f32 / STEPS as f32;
                let x = rect.left() + turn * rect.width();
                let y = rect.top() + rect.height() * (base - height * hill(turn % 1.0, *n));
                edge.push(pos2(x, y));
                mesh.colored_vertex(pos2(x, y), colour);
                mesh.colored_vertex(pos2(x, rect.bottom()), colour);
                if i > 0 {
                    let k = i as u32 * 2;
                    mesh.add_triangle(k - 2, k - 1, k);
                    mesh.add_triangle(k - 1, k + 1, k);
                }
            }
            (mesh, edge, colour)
        })
        .collect();
    Cache {
        rect,
        palette: *p,
        sky: Arc::new(sky),
        ridges,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ridges_repeat_without_a_seam() {
        for (_, _, _, n) in LAYERS {
            assert!((hill(0.0, n) - hill(1.0, n)).abs() < 1e-3);
        }
    }

    #[test]
    fn a_covered_or_still_landscape_goes_on_from_where_it_was() {
        let mut r = Ridgeline::default();
        for ms in [0, 125, 250] {
            r.advance(ms, true);
        }
        let before = r.drift_s;
        assert!((before - 0.25).abs() < 1e-6);
        // An app was in front for a minute, then the owner turned it off.
        r.advance(60_000, true);
        r.advance(60_125, false);
        assert_eq!(r.drift_s, before);
        r.advance(60_250, true);
        assert!(r.drift_s > before);
    }
}
