//! The still picture behind the home screen: large smooth curves on the
//! background colour. It is worked out once per size and colour set.

use egui::epaint::{Mesh, PathStroke};
use egui::{Painter, Pos2, Rect, Shape, Vec2, vec2};

use crate::theme::Palette;

/// Time between two pictures of something that moves slowly, ms. Every picture is
/// also captured, encoded and sent to the car.
pub const FRAME_MS: u64 = 125;

/// Steps along one curve.
const STEPS: usize = 72;

/// A curve with colour below it.
struct Curve {
    /// Ends and control points, as shares of the picture.
    path: [(f32, f32); 4],
    /// Which way the colour runs out and how far, in shares of the height.
    fade: (f32, f32),
    /// Its place in [`Palette::curves`].
    colour: usize,
}

/// From back to front.
const CURVES: [Curve; 4] = [
    Curve {
        path: [(-0.05, 0.62), (0.22, 0.02), (0.55, 0.42), (1.05, -0.12)],
        fade: (0.10, 0.62),
        colour: 0,
    },
    Curve {
        path: [(0.30, 1.05), (0.38, 0.30), (0.78, 0.62), (1.05, 0.10)],
        fade: (0.22, 0.52),
        colour: 1,
    },
    Curve {
        path: [(-0.05, 0.98), (0.18, 0.52), (0.42, 0.86), (0.62, 1.06)],
        fade: (-0.10, 0.46),
        colour: 2,
    },
    Curve {
        path: [(0.66, 1.05), (0.72, 0.62), (0.90, 0.72), (1.05, 0.50)],
        fade: (0.18, 0.42),
        colour: 1,
    },
];

/// How strong the colour is at a share of the way it runs out.
const FADE: [(f32, f32); 5] = [
    (0.0, 0.92),
    (0.2, 0.62),
    (0.45, 0.3),
    (0.7, 0.1),
    (1.0, 0.0),
];

/// The picture, once it is worked out.
#[derive(Default)]
pub struct Wallpaper {
    cache: Option<(Rect, Palette, Vec<Shape>)>,
}

impl std::fmt::Debug for Wallpaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wallpaper").finish_non_exhaustive()
    }
}

impl Wallpaper {
    /// Draws the picture, which fills `rect`; `painter` may show only a part of it.
    pub fn paint(&mut self, painter: &Painter, rect: Rect, p: &Palette) {
        let known = |(at, colours, _): &(Rect, Palette, Vec<Shape>)| *at == rect && colours == p;
        if !self.cache.as_ref().is_some_and(known) {
            self.cache = Some((rect, *p, build(rect, p)));
        }
        if let Some((_, _, shapes)) = &self.cache {
            painter.extend(shapes.iter().cloned());
        }
    }
}

/// A point of the curve, `t` in `0.0..=1.0`.
fn along(path: &[(f32, f32); 4], t: f32) -> Vec2 {
    let u = 1.0 - t;
    let weights = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
    path.iter()
        .zip(weights)
        .fold(Vec2::ZERO, |sum, ((x, y), w)| sum + vec2(*x, *y) * w)
}

fn build(rect: Rect, p: &Palette) -> Vec<Shape> {
    let mut shapes = vec![Shape::rect_filled(rect, 0.0, p.background)];
    for curve in &CURVES {
        let colour = p.curves[curve.colour];
        let edge: Vec<Pos2> = (0..=STEPS)
            .map(|i| rect.min + along(&curve.path, i as f32 / STEPS as f32) * rect.size())
            .collect();
        let away = vec2(curve.fade.0, curve.fade.1) * rect.height();
        let mut mesh = Mesh::default();
        for point in &edge {
            for (far, strength) in FADE {
                mesh.colored_vertex(*point + away * far, colour.gamma_multiply(strength));
            }
        }
        let row = FADE.len() as u32;
        for i in 0..STEPS as u32 {
            for j in 0..row - 1 {
                let k = i * row + j;
                mesh.add_triangle(k, k + 1, k + row);
                mesh.add_triangle(k + 1, k + row + 1, k + row);
            }
        }
        shapes.push(Shape::mesh(mesh));
        // A line is smoothed at its sides, the edge of a mesh is not.
        let width = (rect.height() * 0.0028).max(1.5);
        let line = p.curve_line.gamma_multiply(0.75);
        shapes.push(Shape::line(edge, PathStroke::new(width, line)));
    }
    shapes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_is_worked_out_once_and_again_for_another_size() {
        let ctx = egui::Context::default();
        let mut wallpaper = Wallpaper::default();
        let small = Rect::from_min_size(Pos2::ZERO, vec2(1334.0, 882.0));
        let wide = Rect::from_min_size(Pos2::ZERO, vec2(1920.0, 882.0));
        let mut meshes = Vec::new();
        let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
            for rect in [small, small, wide] {
                wallpaper.paint(ui.painter(), rect, &Palette::DARK);
                let (_, _, shapes) = wallpaper.cache.as_ref().expect("the picture");
                meshes.push(shapes.iter().find_map(|s| match s {
                    Shape::Mesh(mesh) => Some(mesh.clone()),
                    _ => None,
                }));
            }
        });
        full.textures_delta.clear();
        let [Some(a), Some(b), Some(c)] = meshes.as_slice() else {
            panic!("a mesh in each");
        };
        assert!(std::sync::Arc::ptr_eq(a, b), "not worked out again");
        assert!(c.calc_bounds().width() > a.calc_bounds().width() * 1.4);
    }
}
