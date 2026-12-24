//! Screen geometry derived from the window and the size the car reports.
//!
//! Everything is computed in window pixels: the app sets `pixels_per_point` to 1
//! every frame, so one point is one pixel. The window size comes from the real
//! window; the car's `DisplayInfo` only supplies the physical size (for the touch
//! target density) and the `viewAreas` safe area, which becomes the origin and
//! size of the whole layout. A touch target is therefore at least
//! `shell.min_touch_target_mm` on the glass when the physical size is known.
//! Without a physical size the density is estimated from the height (about
//! 4.6 px/mm for an 8 inch 800x480 panel, 6.7 px/mm for a 12 inch 1920x720 one).

use carlink_core::media::Rect as StreamRect;
use egui::{Pos2, Rect, Vec2, pos2, vec2};

use crate::keyboard::{Key, KeyCell, ROWS, UNITS};

/// Smallest touch target, px (never shrink below this).
pub const MIN_TOUCH_PX: f32 = 48.0;
/// Largest touch target, px.
pub const MAX_TOUCH_PX: f32 = 160.0;
/// Screens this short or shorter use the compact arrangement.
pub const COMPACT_MAX_HEIGHT: u32 = 600;
/// Smallest edge of a safe area that is used, px. Nothing of ours fits a smaller one,
/// so it is taken for a wrong report from the car.
pub const MIN_SAFE_EDGE_PX: f32 = 200.0;
/// Columns of a launcher page.
pub const HOME_COLUMNS: usize = 4;
/// Icons on a launcher page.
pub const HOME_CELLS: usize = 8;
/// Room for the name under an icon, in touch targets.
const HOME_LABEL: f32 = 0.5;
/// Most suggestion rows ever shown.
pub const MAX_SUGGESTIONS: usize = 5;
/// Default tap movement allowance, as a share of the touch target.
pub const TAP_SLOP_FACTOR: f32 = 0.35;
/// Default longest press that still counts as a tap, seconds.
pub const TAP_MAX_S: f32 = 5.0;

/// Measurements of one screen layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    /// Top-left corner of the usable area inside the window, px (the car's safe
    /// area; zero for the full frame).
    pub origin: Pos2,
    /// Width of the usable area, px.
    pub width: f32,
    /// Height of the usable area, px.
    pub height: f32,
    /// Density used for millimetre sizes.
    pub px_per_mm: f32,
    /// Minimum touch target edge, px.
    pub touch_px: f32,
    /// Width of the side dock, px.
    pub dock_w: f32,
    /// Spacing between elements, px.
    pub gap: f32,
    /// Body text size, px.
    pub body_text: f32,
    /// Title text size, px.
    pub title_text: f32,
    /// Compact arrangement (short screens).
    pub compact: bool,
}

impl Layout {
    /// Builds the layout for a display of `width_px` x `height_px`. `width_mm` is 0
    /// when unknown. `scale` is the optional `shell.scale` multiplier.
    pub fn new(
        width_px: u32,
        height_px: u32,
        width_mm: u32,
        min_touch_mm: f32,
        scale: Option<f32>,
    ) -> Self {
        let width = width_px.max(1) as f32;
        let height = height_px.max(1) as f32;
        let px_per_mm = if width_mm >= 20 {
            width / width_mm as f32
        } else {
            (height / 105.0).clamp(3.0, 8.0)
        };
        let factor = scale.filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0);
        let touch_px =
            (min_touch_mm.max(1.0) * px_per_mm * factor).clamp(MIN_TOUCH_PX, MAX_TOUCH_PX);
        let gap = (touch_px * 0.12).clamp(4.0, 14.0);
        let body_text = (touch_px * 0.36).clamp(15.0, 40.0);
        Self {
            origin: Pos2::ZERO,
            width,
            height,
            px_per_mm,
            touch_px,
            dock_w: (touch_px * 1.45).clamp(72.0, 220.0),
            gap,
            body_text,
            title_text: body_text * 1.5,
            compact: height_px <= COMPACT_MAX_HEIGHT,
        }
    }

    /// Limits the layout to the car's safe area (`viewAreas`, in stream pixels,
    /// UNCONFIRMED for SYNC 4). One that runs past the window edge is clamped to it.
    /// An empty area, one that starts outside the window, or one with less than
    /// [`MIN_SAFE_EDGE_PX`] left on a side, leaves the full frame. Everything else (dock, screen, overlays) is placed from the origin.
    pub fn with_safe_area(mut self, safe: StreamRect) -> Self {
        let (window_w, window_h) = (self.width, self.height);
        if safe.width == 0 || safe.height == 0 {
            return self;
        }
        if safe.x as f32 >= window_w || safe.y as f32 >= window_h {
            return self;
        }
        let left = safe.x as f32;
        let top = safe.y as f32;
        let right = (safe.x as f32 + safe.width as f32).min(window_w);
        let bottom = (safe.y as f32 + safe.height as f32).min(window_h);
        if right - left < MIN_SAFE_EDGE_PX || bottom - top < MIN_SAFE_EDGE_PX {
            return self;
        }
        self.origin = pos2(left, top);
        self.width = right - left;
        self.height = bottom - top;
        self
    }

    /// The usable area: the whole window, or the car's safe area.
    pub fn screen(&self) -> Rect {
        Rect::from_min_size(self.origin, vec2(self.width, self.height))
    }

    /// The handle that brings the dock back while it is away.
    pub fn handle_size(&self) -> Vec2 {
        let width = (self.touch_px * 0.6).max(MIN_TOUCH_PX);
        vec2(width.round(), (self.touch_px * 1.3).round())
    }

    /// The left dock, full height of the usable area.
    pub fn dock_rect(&self) -> Rect {
        Rect::from_min_size(self.origin, vec2(self.dock_w, self.height))
    }

    /// The free edge around the content: wide where there is room for it.
    pub fn margin(&self) -> f32 {
        if self.compact {
            self.gap
        } else {
            self.touch_px * 0.3
        }
    }

    /// The area right of the dock, inside the free edge.
    pub fn content_rect(&self) -> Rect {
        let edge = self.margin();
        Rect::from_min_max(
            pos2(self.origin.x + self.dock_w + edge, self.origin.y + edge),
            pos2(
                self.origin.x + self.width - edge,
                self.origin.y + self.height - edge,
            ),
        )
    }

    /// Geometry of the launcher inside `content`: four by two icons, on a wide
    /// screen a column of cards beside them, dots when there are more pages, and
    /// while `arranging` a bar on top.
    pub fn home(&self, content: Rect, arranging: bool, pages: usize) -> HomeGeometry {
        let mut grid = content;
        let side = (content.width() > content.height() * 2.2).then(|| {
            let width = self.touch_px * 5.2;
            grid.max.x -= width + self.gap * 2.0;
            Rect::from_min_max(pos2(content.right() - width, content.top()), content.max)
        });
        let mut bar = Rect::from_min_size(grid.min, vec2(grid.width(), 0.0));
        if arranging {
            bar.max.y += self.touch_px;
            grid.min.y = bar.bottom() + self.gap;
        }
        let mut dots = Rect::from_min_max(grid.left_bottom(), grid.max);
        if pages > 1 {
            dots.min.y -= self.touch_px;
            grid.max.y = dots.top();
        }
        let cell = vec2(
            grid.width() / HOME_COLUMNS as f32,
            grid.height() / (HOME_CELLS / HOME_COLUMNS) as f32,
        );
        let cells: Vec<Rect> = (0..HOME_CELLS)
            .map(|i| {
                let (col, row) = (i % HOME_COLUMNS, i / HOME_COLUMNS);
                let min = grid.min + vec2(cell.x * col as f32, cell.y * row as f32);
                Rect::from_min_size(min, cell)
            })
            .collect();
        let label = self.touch_px * HOME_LABEL;
        let icon = (self.touch_px * 1.35)
            .min(cell.x * 0.8)
            .min(cell.y - label)
            .max(16.0);
        HomeGeometry {
            bar,
            grid,
            cells,
            dots,
            side,
            icon,
            label,
        }
    }

    /// How far a finger may move during a tap, px: [`TAP_SLOP_FACTOR`] of the touch
    /// target (about 4 mm at the default 12 mm target). A moving truck shakes a
    /// finger far more than a desk does.
    pub fn tap_slop(&self) -> f32 {
        self.touch_px * TAP_SLOP_FACTOR
    }

    /// Height of the first dock line (the clock) inside `dock`, px.
    pub fn dock_header_y(&self, dock: Rect) -> f32 {
        dock.top() + self.gap * 2.0 + self.touch_px * 0.35
    }

    /// Geometry of the destination search screen inside `content`.
    ///
    /// The keyboard and the field always get their room. The chip row is dropped
    /// (zero height) when keeping it would leave no room for a single result row,
    /// and `max_rows` is 0 when even then no row fits: a row is never placed over
    /// the keyboard.
    pub fn search(&self, content: Rect) -> SearchGeometry {
        let key_h = self.touch_px;
        let field_h = self.touch_px * 1.05;
        let row_h = self.touch_px;
        let keyboard_h = ROWS as f32 * key_h;

        let keyboard = Rect::from_min_max(
            pos2(content.left(), content.bottom() - keyboard_h),
            content.right_bottom(),
        );
        let field = Rect::from_min_size(content.left_top(), vec2(content.width(), field_h));
        let sug_bottom = keyboard.top() - self.gap;
        let place = |chips_h: f32| {
            let chips = Rect::from_min_size(
                pos2(content.left(), field.bottom() + self.gap),
                vec2(content.width(), chips_h),
            );
            let sug_top = if chips_h > 0.0 {
                chips.bottom() + self.gap
            } else {
                chips.top()
            };
            let sug_h = (sug_bottom - sug_top).max(0.0);
            let rows = ((sug_h / row_h).floor() as usize).min(MAX_SUGGESTIONS);
            (chips, sug_top, rows)
        };
        let (mut chips, mut sug_top, mut max_rows) = place(self.touch_px);
        if max_rows == 0 {
            (chips, sug_top, max_rows) = place(0.0);
        }
        let suggestions = Rect::from_min_max(
            pos2(content.left(), sug_top),
            pos2(content.right(), sug_bottom.max(sug_top)),
        );
        SearchGeometry {
            field,
            chips,
            suggestions,
            max_rows,
            row_h,
            keyboard,
            key_h,
        }
    }

    /// Places the keys of `cells` inside the keyboard rectangle.
    pub fn keyboard_keys(&self, keyboard: Rect, cells: &[KeyCell]) -> Vec<(Key, Rect)> {
        let unit = keyboard.width() / UNITS;
        let row_h = keyboard.height() / ROWS as f32;
        let half = self.gap / 2.0;
        cells
            .iter()
            .map(|cell| {
                let min = pos2(
                    keyboard.left() + cell.x * unit + half,
                    keyboard.top() + cell.row as f32 * row_h + half,
                );
                let size = vec2(
                    (cell.width * unit - self.gap).max(1.0),
                    (row_h - self.gap).max(1.0),
                );
                (cell.key, Rect::from_min_size(min, size))
            })
            .collect()
    }

    /// Size of a dock button (square).
    pub fn dock_button(&self) -> Vec2 {
        vec2(
            self.dock_w - self.gap * 2.0,
            (self.touch_px * 1.1).max(MIN_TOUCH_PX),
        )
    }
}

/// Rectangles of the launcher.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeGeometry {
    /// The bar shown while arranging; no height otherwise.
    pub bar: Rect,
    /// All icons of a page.
    pub grid: Rect,
    /// The places of a page, row by row.
    pub cells: Vec<Rect>,
    /// The page dots; no height with a single page.
    pub dots: Rect,
    /// The cards beside the icons, on a wide screen.
    pub side: Option<Rect>,
    /// Edge of an icon.
    pub icon: f32,
    label: f32,
}

impl HomeGeometry {
    /// The icon in place `cell` of a page; its name goes below.
    pub fn icon_rect(&self, cell: usize) -> Rect {
        let centre = self
            .cells
            .get(cell)
            .map_or(self.grid.center(), Rect::center);
        Rect::from_center_size(
            centre - vec2(0.0, self.label / 2.0),
            vec2(self.icon, self.icon),
        )
    }

    /// The place closest to a point.
    pub fn nearest(&self, at: Pos2) -> usize {
        let distance = |i: &usize| self.icon_rect(*i).center().distance_sq(at);
        (0..self.cells.len())
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            .unwrap_or(0)
    }
}

/// Rectangles of the search screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchGeometry {
    /// Text field.
    pub field: Rect,
    /// Chip row (recents, fuel).
    pub chips: Rect,
    /// Autocomplete rows.
    pub suggestions: Rect,
    /// How many suggestion rows fit.
    pub max_rows: usize,
    /// Height of one suggestion row.
    pub row_h: f32,
    /// Keyboard area.
    pub keyboard: Rect,
    /// Height of one keyboard row.
    pub key_h: f32,
}

impl SearchGeometry {
    /// The rectangle of result row `index` inside `area` (the suggestion area, or
    /// what is left of it under a notice line), with `gap` between rows.
    pub fn row_rect(&self, area: Rect, index: usize, gap: f32) -> Rect {
        Rect::from_min_size(
            pos2(area.left(), area.top() + self.row_h * index as f32),
            vec2(area.width(), (self.row_h - gap).max(1.0)),
        )
    }

    /// How many rows fit in `area`, never more than [`Self::max_rows`].
    pub fn rows_in(&self, area: Rect) -> usize {
        ((area.height().max(0.0) / self.row_h).floor() as usize).min(self.max_rows)
    }

    /// Whether the chip row is shown.
    pub fn has_chips(&self) -> bool {
        self.chips.height() >= 1.0
    }
}

/// The key under `pos`, if any. Keys are checked in order; the first hit wins.
pub fn hit_test(keys: &[(Key, Rect)], pos: Pos2) -> Option<Key> {
    keys.iter()
        .find(|(_, rect)| rect.contains(pos))
        .map(|(key, _)| *key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyboard::Keyboard;

    fn inside(outer: Rect, inner: Rect) -> bool {
        inner.left() >= outer.left() - 0.5
            && inner.top() >= outer.top() - 0.5
            && inner.right() <= outer.right() + 0.5
            && inner.bottom() <= outer.bottom() + 0.5
    }

    #[test]
    fn eight_inch_panel_estimated_density() {
        let l = Layout::new(800, 480, 0, 12.0, None);
        assert!(l.compact);
        assert!((l.px_per_mm - 480.0 / 105.0).abs() < 1e-3);
        assert!(l.touch_px >= 50.0 && l.touch_px <= 60.0, "{}", l.touch_px);
        assert!(l.dock_w >= 72.0 && l.dock_w <= 100.0);
    }

    #[test]
    fn twelve_inch_panel_uses_physical_size() {
        // 12 inch 1920x720 panel, about 288 mm wide.
        let l = Layout::new(1920, 720, 288, 12.0, None);
        assert!(!l.compact);
        assert!((l.px_per_mm - 1920.0 / 288.0).abs() < 1e-3);
        assert!((l.touch_px - 80.0).abs() < 1.0, "{}", l.touch_px);
        assert!(l.touch_px > Layout::new(800, 480, 0, 12.0, None).touch_px);
    }

    #[test]
    fn scale_override_is_clamped() {
        let big = Layout::new(800, 480, 0, 12.0, Some(10.0));
        assert_eq!(big.touch_px, MAX_TOUCH_PX);
        let small = Layout::new(800, 480, 0, 1.0, Some(0.1));
        assert_eq!(small.touch_px, MIN_TOUCH_PX);
        let bad = Layout::new(800, 480, 0, 12.0, Some(f32::NAN));
        assert_eq!(bad, Layout::new(800, 480, 0, 12.0, None));
    }

    #[test]
    fn launcher_icons_never_overlap_and_stay_inside() {
        for (w, h, mm) in [
            (800, 480, 0),
            (1920, 720, 288),
            (1280, 720, 0),
            (320, 240, 0),
        ] {
            let l = Layout::new(w, h, mm, 12.0, None);
            let content = l.content_rect();
            for (arranging, pages) in [(false, 1), (true, 3)] {
                let g = l.home(content, arranging, pages);
                assert_eq!(g.side.is_some(), w == 1920);
                if pages > 1 {
                    assert!(g.dots.height() >= l.touch_px - 0.01, "{:?}", g.dots);
                    assert!(inside(content, g.dots));
                }
                for i in 0..HOME_CELLS {
                    let icon = g.icon_rect(i);
                    assert!(inside(g.cells[i], icon), "{w}x{h} {i}: {icon:?}");
                    assert!(inside(content, g.cells[i]));
                    assert_eq!(g.nearest(icon.center()), i);
                }
                if arranging {
                    assert!(g.bar.height() >= l.touch_px - 0.01);
                    assert!(g.bar.bottom() < g.grid.top());
                }
            }
        }
    }

    #[test]
    fn search_geometry_fits_and_keyboard_keys_are_large() {
        for (w, h, mm) in [(800, 480, 0), (1920, 720, 288)] {
            let l = Layout::new(w, h, mm, 12.0, None);
            let content = l.content_rect();
            let g = l.search(content);
            assert!(inside(content, g.field));
            assert!(inside(content, g.chips));
            assert!(inside(content, g.keyboard));
            assert!(g.field.bottom() <= g.chips.top());
            assert!(g.chips.bottom() <= g.keyboard.top());
            assert!(g.max_rows >= 1 && g.max_rows <= MAX_SUGGESTIONS);
            let keys = l.keyboard_keys(g.keyboard, &Keyboard::new().rows().concat());
            let smallest = keys
                .iter()
                .map(|(_, r)| r.height().min(r.width()))
                .fold(f32::MAX, f32::min);
            // The square key edge is at least the touch target minus the spacing.
            assert!(smallest >= l.touch_px - l.gap - 1.0, "{w}x{h}: {smallest}");
        }
    }

    #[test]
    fn eight_inch_shows_two_suggestion_rows() {
        let l = Layout::new(800, 480, 0, 12.0, None);
        let g = l.search(l.content_rect());
        assert_eq!(g.max_rows, 2);
    }

    #[test]
    fn a_large_touch_target_on_a_short_screen_never_puts_rows_on_the_keyboard() {
        // 800x480 with a 76 px touch target (8 px/mm, 9.5 mm).
        let l = Layout::new(800, 480, 100, 9.5, None);
        assert!((l.touch_px - 76.0).abs() < 0.01, "{}", l.touch_px);
        let content = l.content_rect();
        let g = l.search(content);
        assert_eq!(g.max_rows, 0, "no room for a row above a 4-row keyboard");
        assert!(!g.has_chips(), "the chips give way before the rows do");
        assert!(!g.field.intersects(g.keyboard));
        assert!(g.suggestions.bottom() <= g.keyboard.top());
        for i in 0..g.rows_in(g.suggestions) {
            let row = g.row_rect(g.suggestions, i, l.gap);
            assert!(!row.intersects(g.keyboard), "row {i}: {row:?}");
        }

        // Every size: the rows that are offered stay between the chips and the keyboard.
        for (w, h, mm, touch_mm) in [
            (800, 480, 0, 12.0),
            (800, 480, 100, 8.0),
            (800, 480, 100, 9.5),
            (1920, 720, 288, 12.0),
            (1920, 720, 288, 20.0),
            (1280, 720, 0, 12.0),
            (320, 240, 0, 12.0),
        ] {
            let l = Layout::new(w, h, mm, touch_mm, None);
            let g = l.search(l.content_rect());
            assert!(g.max_rows <= MAX_SUGGESTIONS);
            for i in 0..g.max_rows {
                let row = g.row_rect(g.suggestions, i, l.gap);
                assert!(
                    row.bottom() < g.keyboard.top() && row.top() >= g.chips.bottom(),
                    "{w}x{h} touch {}: row {i} {row:?}",
                    l.touch_px
                );
            }
        }
    }

    #[test]
    fn chips_are_dropped_to_keep_one_row() {
        // Room for a row only without the chip row: the chips go, one row stays.
        let l = Layout::new(800, 480, 100, 8.0, None);
        assert!((l.touch_px - 64.0).abs() < 0.01);
        let g = l.search(l.content_rect());
        assert!(!g.has_chips());
        assert_eq!(g.max_rows, 1);
        assert!(g.row_rect(g.suggestions, 0, l.gap).bottom() <= g.keyboard.top());
    }

    #[test]
    fn the_dock_header_follows_a_safe_area_that_starts_below_the_top() {
        let full = Layout::new(1920, 720, 288, 12.0, None);
        let l = full.with_safe_area(StreamRect {
            x: 40,
            y: 60,
            width: 1800,
            height: 600,
        });
        let dock = l.dock_rect();
        assert_eq!(dock.top(), 60.0);
        assert_eq!(dock.left(), 40.0);
        let y = l.dock_header_y(dock);
        assert!(
            y > dock.top() + l.gap && y < dock.top() + l.touch_px,
            "the clock sits just under the top of the dock, not of the window: {y}"
        );
        assert_eq!(y - dock.top(), full.dock_header_y(full.dock_rect()));
        assert!(inside(l.screen(), dock));
        assert!(inside(l.screen(), l.content_rect()));
        assert!(inside(l.screen(), l.search(l.content_rect()).keyboard));
    }

    #[test]
    fn tap_slop_scales_with_the_touch_target() {
        let small = Layout::new(800, 480, 0, 12.0, None);
        let large = Layout::new(1920, 720, 288, 12.0, None);
        assert!(
            (large.tap_slop() - 28.0).abs() < 0.5,
            "{}",
            large.tap_slop()
        );
        assert!(
            small.tap_slop() > 6.0 * 2.5,
            "well above egui's 6 px default"
        );
        assert!(small.tap_slop() < small.touch_px / 2.0);
    }

    #[test]
    fn hit_test_finds_the_key_under_the_finger() {
        let l = Layout::new(800, 480, 0, 12.0, None);
        let g = l.search(l.content_rect());
        let keys = l.keyboard_keys(g.keyboard, &Keyboard::new().rows().concat());
        let (key, rect) = keys[0];
        assert_eq!(hit_test(&keys, rect.center()), Some(key));
        assert_eq!(hit_test(&keys, pos2(-10.0, -10.0)), None);
    }

    #[test]
    fn safe_area_places_everything_inside_it() {
        let full = Layout::new(1920, 720, 288, 12.0, None);
        let l = full.with_safe_area(StreamRect {
            x: 60,
            y: 0,
            width: 1800,
            height: 720,
        });
        assert_eq!(l.origin, pos2(60.0, 0.0));
        assert_eq!(
            l.screen(),
            Rect::from_min_size(pos2(60.0, 0.0), vec2(1800.0, 720.0))
        );
        let content = l.content_rect();
        assert!(inside(l.screen(), content));
        assert!(inside(l.screen(), l.dock_rect()));
        let g = l.search(content);
        assert!(inside(l.screen(), g.keyboard));
        assert!(inside(l.screen(), g.field));
        for cell in l.home(content, false, 1).cells {
            assert!(inside(l.screen(), cell));
        }
    }

    #[test]
    fn empty_or_out_of_range_safe_area_keeps_the_full_frame() {
        let full = Layout::new(1920, 720, 288, 12.0, None);
        for safe in [
            StreamRect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            StreamRect {
                x: 5000,
                y: 0,
                width: 10,
                height: 10,
            },
            StreamRect {
                x: 0,
                y: 900,
                width: 10,
                height: 10,
            },
        ] {
            assert_eq!(full.with_safe_area(safe), full, "{safe:?}");
        }
    }

    #[test]
    fn oversized_safe_area_is_clamped_to_the_window() {
        let full = Layout::new(1920, 720, 288, 12.0, None);
        let big = full.with_safe_area(StreamRect {
            x: 100,
            y: 0,
            width: 5000,
            height: 5000,
        });
        assert_eq!(big.origin, pos2(100.0, 0.0));
        assert_eq!(big.width, 1820.0);
        assert_eq!(big.height, 720.0);
    }

    #[test]
    fn dock_button_is_inside_dock() {
        let l = Layout::new(800, 480, 0, 12.0, None);
        let size = l.dock_button();
        assert!(size.x <= l.dock_w && size.y <= l.height);
    }
}
