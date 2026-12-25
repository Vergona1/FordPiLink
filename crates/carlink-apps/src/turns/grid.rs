//! The rough shape of an icon, as our app in Android tells it (`IconShape.java`):
//! 16 x 16 cells from 0 (empty) to 3 (full), cut to the drawing.

use std::collections::BinaryHeap;

use carlink_core::nav::TurnKind;

const SIDE: usize = 16;
const CELLS: usize = SIDE * SIDE;

/// Two shapes this near are the same arrow: another size or another colour.
pub const SAME: f32 = 0.20;
/// A known arrow of another direction has to be this much farther away.
pub const CLEAR: f32 = 0.10;

/// See the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grid([u8; CELLS]);

impl Grid {
    /// Reads 256 digits from 0 to 3; `None` for anything else and for an empty shape.
    pub fn parse(text: &str) -> Option<Self> {
        let digits: [u8; CELLS] = text.as_bytes().try_into().ok()?;
        let good = digits.iter().all(|d| (b'0'..=b'3').contains(d));
        let cells = digits.map(|d| d.wrapping_sub(b'0'));
        (good && cells.iter().any(|c| *c > 1)).then_some(Self(cells))
    }

    /// The digits again, for the table of icons.
    pub fn digits(&self) -> String {
        self.0.iter().map(|c| char::from(b'0' + c)).collect()
    }

    /// 16 lines for the eye.
    pub fn rows(&self) -> impl Iterator<Item = String> {
        let sign = |c: &u8| [' ', '.', 'o', '#'][usize::from(*c)];
        self.0
            .chunks(SIDE)
            .map(move |r| r.iter().map(sign).collect())
    }

    /// 0 for the same shape, 1 for two that share nothing. An edge that lies half
    /// a cell elsewhere counts little.
    pub fn apart(&self, other: &Self) -> f32 {
        let (a, b) = (self.soft(), other.soft());
        let differ: u32 = a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b)).sum();
        let all: u32 = a.iter().zip(&b).map(|(a, b)| a.max(b)).sum();
        differ as f32 / all.max(1) as f32
    }

    /// Each cell with a part of its neighbours.
    fn soft(&self) -> [u32; CELLS] {
        std::array::from_fn(|i| {
            let near = around(i).map(|(j, straight)| {
                let weight = if straight { 2 } else { 1 };
                weight * u32::from(self.0[j])
            });
            4 * u32::from(self.0[i]) + near.sum::<u32>()
        })
    }

    /// The direction by geometry alone: where the arrow ends, seen from its stem at
    /// the bottom. Only written into the diagnostic, for comparing it with what the
    /// road was like. `None` for a roundabout, a fork, a turn of more than a right
    /// angle, and every angle between two directions.
    pub fn guess(&self) -> Option<TurnKind> {
        let ink = |i: usize| self.0[i] >= 2;
        let all = (0..CELLS).filter(|i| ink(*i)).count();
        if all < 20 || self.has_hole() {
            return None;
        }
        // The stem: one narrow foot in the lowest rows.
        let lowest = (0..CELLS).rev().find(|i| ink(*i))? / SIDE;
        let foot: Vec<usize> = (0..SIDE)
            .map(|x| (lowest - 1) * SIDE + x)
            .filter(|i| ink(*i))
            .collect();
        let (first, last) = (*foot.first()?, *foot.last()?);
        if lowest < SIDE - 2 || last - first + 1 != foot.len() || foot.len() > 5 {
            return None;
        }

        // The way along the ink from the foot to every cell.
        let mut way = [u32::MAX; CELLS];
        let mut next = BinaryHeap::new();
        for i in &foot {
            way[*i] = 0;
            next.push((std::cmp::Reverse(0), *i));
        }
        while let Some((std::cmp::Reverse(so_far), i)) = next.pop() {
            if so_far > way[i] {
                continue;
            }
            for (j, straight) in around(i).filter(|(j, _)| ink(*j)) {
                let to = so_far + if straight { 10 } else { 14 };
                if to < way[j] {
                    way[j] = to;
                    next.push((std::cmp::Reverse(to), j));
                }
            }
        }
        let reached = way.iter().filter(|w| **w != u32::MAX);
        if reached.clone().count() + 2 < all {
            return None;
        }
        let far = f64::from(*reached.max()?);
        let middle = |from: f64, to: f64| {
            let cells = (0..CELLS).filter(|i| {
                let w = f64::from(way[*i]);
                way[*i] != u32::MAX && w >= from * far && w <= to * far
            });
            let (mut n, mut x, mut y) = (0.0, 0.0, 0.0);
            for i in cells {
                n += 1.0;
                x += (i % SIDE) as f64;
                y += (i / SIDE) as f64;
            }
            (n > 0.0).then(|| (x / n, y / n))
        };
        // The head: the last part, in one piece and wider than the stem. The ways of
        // a fork end in two pieces.
        let is_head = |i: usize| way[i] != u32::MAX && f64::from(way[i]) >= 0.7 * far;
        let head: Vec<usize> = (0..CELLS).filter(|i| is_head(*i)).collect();
        let mut piece = vec![*head.first()?];
        let mut looked = 0;
        while let Some(i) = piece.get(looked).copied() {
            looked += 1;
            for (j, _) in around(i).filter(|(j, _)| is_head(*j)) {
                if !piece.contains(&j) {
                    piece.push(j);
                }
            }
        }
        let width = head.len() as f64 / (0.3 * far / 10.0);
        if piece.len() + 2 < head.len() || width < 1.3 * foot.len() as f64 {
            return None;
        }
        // It points from the way before it to its middle.
        let (tip, neck) = (middle(0.7, 1.0)?, middle(0.5, 0.65)?);
        let (dx, dy) = (tip.0 - neck.0, neck.1 - tip.1);
        if dx.hypot(dy) < 2.0 {
            return None;
        }
        let angle = dx.atan2(dy).to_degrees();
        // A sharp turn whose head touches the stem points up too, but lies on one side.
        let columns = (0..CELLS).filter(|i| ink(*i)).map(|i| i % SIDE);
        let (left, right) = (columns.clone().min()?, columns.max()?);
        let is_even = (first % SIDE - left).abs_diff(right - last % SIDE) <= 2;
        let side = |left, right| Some(if angle < 0.0 { left } else { right });
        match angle.abs() {
            a if a <= 10.0 && is_even => Some(TurnKind::Straight),
            a if (32.0..=58.0).contains(&a) => side(TurnKind::SlightLeft, TurnKind::SlightRight),
            a if (78.0..=102.0).contains(&a) => side(TurnKind::Left, TurnKind::Right),
            // A sharp turn and a U-turn look too much alike in so few cells.
            _ => None,
        }
    }

    /// Something empty with ink all around it.
    fn has_hole(&self) -> bool {
        let mut open = [false; CELLS];
        let edge = |i: &usize| {
            [i % SIDE, i / SIDE]
                .iter()
                .any(|at| *at == 0 || *at == SIDE - 1)
        };
        let mut next: Vec<usize> = (0..CELLS).filter(edge).collect();
        while let Some(i) = next.pop() {
            if self.0[i] < 2 && !std::mem::replace(&mut open[i], true) {
                next.extend(around(i).filter(|(_, straight)| *straight).map(|(j, _)| j));
            }
        }
        (0..CELLS).any(|i| self.0[i] < 2 && !open[i])
    }
}

/// The cells beside `i`, and whether they share an edge with it.
fn around(i: usize) -> impl Iterator<Item = (usize, bool)> {
    let (x, y) = ((i % SIDE) as i32, (i / SIDE) as i32);
    let steps = (-1..=1).flat_map(|dy| (-1..=1).map(move |dx| (dx, dy)));
    steps.filter_map(move |(dx, dy)| {
        let (x, y) = (x + dx, y + dy);
        let inside = |v: i32| (0..SIDE as i32).contains(&v);
        let good = (dx, dy) != (0, 0) && inside(x) && inside(y);
        good.then(|| ((y * SIDE as i32 + x) as usize, dx == 0 || dy == 0))
    })
}

/// Arrows drawn by the tests; no icon of an app is in this repository.
#[cfg(test)]
pub(super) mod drawn {
    use super::*;

    /// A stem from the bottom to the middle, then a way at `angle` degrees with a
    /// head. `size` in points, `thick` is the width of the lines.
    pub fn arrow(angle: f64, thick: f64, size: usize) -> Grid {
        let (sin, cos) = angle.to_radians().sin_cos();
        cut(size, |x, y| {
            let stem = x.abs() <= thick / 2.0 && (0.0..=0.5).contains(&y);
            // Along and across the second part.
            let along = x * sin - y * cos;
            let across = (x * cos + y * sin).abs();
            let bend = x.hypot(y) <= thick / 2.0;
            let arm = (0.0..=0.3).contains(&along) && across <= thick / 2.0;
            let head = (0.25..=0.55).contains(&along) && across <= 0.55 - along;
            stem || bend || arm || head
        })
    }

    /// Around the top of the stem and down again beside it, to the left.
    pub fn u_turn(size: usize) -> Grid {
        cut(size, |x, y| {
            let ring = (x + 0.2).hypot(y);
            let bow = y <= 0.0 && (0.14..=0.26).contains(&ring);
            let stem = x.abs() <= 0.06 && (0.0..=0.5).contains(&y);
            let down = (x + 0.4).abs() <= 0.06 && (0.0..=0.15).contains(&y);
            let head = (0.12..=0.34).contains(&y) && (x + 0.4).abs() <= 0.34 - y;
            bow || stem || down || head
        })
    }

    /// A ring with a way in from below and one out at `angle`.
    pub fn roundabout(angle: f64, size: usize) -> Grid {
        let (sin, cos) = angle.to_radians().sin_cos();
        cut(size, |x, y| {
            let ring = (0.14..=0.24).contains(&x.hypot(y));
            let stem = x.abs() <= 0.05 && (0.2..=0.5).contains(&y);
            let along = x * sin - y * cos;
            let across = (x * cos + y * sin).abs();
            let out = (0.2..=0.35).contains(&along) && across <= 0.05;
            let head = (0.32..=0.5).contains(&along) && across <= 0.5 - along;
            ring || stem || out || head
        })
    }

    /// One stem with an arrow to each side.
    pub fn fork(size: usize) -> Grid {
        cut(size, |x, y| {
            let stem = x.abs() <= 0.06 && (0.0..=0.5).contains(&y);
            let x = x.abs();
            let along = (x - y) * 0.707;
            let across = (x + y).abs() * 0.707;
            let arm = (0.0..=0.3).contains(&along) && across <= 0.06;
            let head = (0.28..=0.45).contains(&along) && across <= 0.45 - along;
            stem || arm || head
        })
    }

    /// What `IconShape.java` makes of a drawing on -0.6 to 0.6, y downwards.
    fn cut(size: usize, inside: impl Fn(f64, f64) -> bool) -> Grid {
        let at = |i: usize| (i as f64 + 0.5) / size as f64 * 1.2 - 0.6;
        let ink: Vec<bool> = (0..size * size)
            .map(|i| inside(at(i % size), at(i / size)))
            .collect();
        let of = |f: fn(usize, usize) -> usize| {
            let all = (0..size * size)
                .filter(|i| ink[*i])
                .map(move |i| f(i, size));
            (all.clone().min().unwrap(), all.max().unwrap())
        };
        let (left, right) = of(|i, size| i % size);
        let (top, bottom) = of(|i, size| i / size);
        let side = (right - left).max(bottom - top) + 1;
        let x0 = (left + right + 1) as f64 / 2.0 - side as f64 / 2.0;
        let y0 = (top + bottom + 1) as f64 / 2.0 - side as f64 / 2.0;
        let step = side as f64 / 64.0;
        Grid(std::array::from_fn(|cell| {
            let hits = (0..16).filter(|p| {
                let x = x0 + ((cell % SIDE * 4 + p % 4) as f64 + 0.5) * step;
                let y = y0 + ((cell / SIDE * 4 + p / 4) as f64 + 0.5) * step;
                let (x, y) = (x.floor() as isize, y.floor() as isize);
                let good = |v: isize| (0..size as isize).contains(&v);
                good(x) && good(y) && ink[y as usize * size + x as usize]
            });
            (hits.count() as f64 * 3.0 / 16.0).round() as u8
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drawn::{arrow, fork, roundabout, u_turn};

    const KINDS: [(f64, TurnKind); 7] = [
        (0.0, TurnKind::Straight),
        (45.0, TurnKind::SlightRight),
        (90.0, TurnKind::Right),
        (135.0, TurnKind::SharpRight),
        (-45.0, TurnKind::SlightLeft),
        (-90.0, TurnKind::Left),
        (-135.0, TurnKind::SharpLeft),
    ];

    #[test]
    fn only_a_whole_shape_is_read() {
        let text = arrow(90.0, 0.12, 96).digits();
        assert_eq!(Grid::parse(&text).unwrap().digits(), text);
        assert_eq!(Grid::parse(&text).unwrap().rows().count(), SIDE);
        assert!(Grid::parse(&text[1..]).is_none());
        assert!(Grid::parse(&text.replace('3', "4")).is_none());
        assert!(Grid::parse(&"0".repeat(CELLS)).is_none());
        assert!(Grid::parse("").is_none());
    }

    #[test]
    fn one_arrow_is_near_itself_and_far_from_all_others() {
        let shapes = |size| {
            let arrows = KINDS.map(|(angle, _)| arrow(angle, 0.12, size));
            let more = [u_turn(size), fork(size), roundabout(90.0, size)];
            arrows.into_iter().chain(more).collect::<Vec<_>>()
        };
        let known = shapes(96);
        for size in [48, 64, 81, 108] {
            for (i, shape) in shapes(size).iter().enumerate() {
                for (j, other) in known.iter().enumerate() {
                    let apart = shape.apart(other);
                    let good = if i == j {
                        apart <= SAME
                    } else {
                        apart >= SAME + CLEAR
                    };
                    assert!(good, "{i} {j} at {size}: {apart}");
                }
            }
        }
    }

    #[test]
    fn the_guess_is_right_for_every_plain_arrow_up_to_a_right_angle() {
        for size in [48, 81, 96, 130] {
            for thick in [0.1, 0.12, 0.15] {
                for (angle, kind) in KINDS {
                    let kind = (angle.abs() < 100.0).then_some(kind);
                    let shape = arrow(angle, thick, size);
                    let rows: Vec<String> = shape.rows().collect();
                    let rows = rows.join("\n");
                    assert_eq!(shape.guess(), kind, "{angle} {thick} {size}\n{rows}");
                }
            }
            assert_eq!(u_turn(size).guess(), None);
        }
    }

    #[test]
    fn the_guess_never_takes_one_direction_for_another() {
        for angle in -179..180 {
            for thick in [0.1, 0.12, 0.15] {
                let guess = arrow(f64::from(angle), thick, 81).guess();
                let allowed = match guess {
                    None => continue,
                    Some(TurnKind::Straight) => -22..=22,
                    Some(TurnKind::SlightRight) => 23..=67,
                    Some(TurnKind::Right) => 68..=112,
                    Some(TurnKind::SlightLeft) => -67..=-23,
                    Some(TurnKind::Left) => -112..=-68,
                    Some(other) => panic!("{other:?} at {angle}"),
                };
                assert!(allowed.contains(&angle), "{guess:?} at {angle}");
            }
        }
    }

    #[test]
    fn a_junction_with_more_than_one_way_has_no_guess() {
        for size in [48, 81, 96] {
            assert_eq!(fork(size).guess(), None);
            for angle in [-135.0, -90.0, -45.0, 0.0, 45.0, 90.0, 135.0] {
                assert_eq!(roundabout(angle, size).guess(), None, "{angle} {size}");
            }
        }
        assert_eq!(Grid([3; CELLS]).guess(), None);
    }
}
