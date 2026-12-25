//! Screen geometry derived from the window and the size the car reports.
//!
//! Everything is computed in window pixels: the app sets `pixels_per_point` to 1
//! every frame, so one point is one pixel. The window size comes from the real
//! window; the car's `DisplayInfo` only supplies the physical size and the
//! `viewAreas` safe area, which becomes the origin and size of the whole layout.
//!
//! The sizes are those of [`crate::sizes`], made for a picture 882 px high; another
//! height scales them ([`Layout::px`], [`Layout::text`], [`Layout::touch`]). A touch
//! target is at least `shell.min_touch_target_mm` on the glass when the physical
//! size is known, and never below what [`crate::sizes`] asks for.

use carlink_core::media::Rect as StreamRect;
use egui::{Pos2, Rect, Vec2, pos2, vec2};

use crate::keyboard::{Key, KeyCell, ROWS, UNITS};
use crate::sizes::{self, Sizes, bar, home};

/// Smallest touch target, px (never shrink below this).
pub const MIN_TOUCH_PX: f32 = 48.0;
/// Largest touch target, px.
pub const MAX_TOUCH_PX: f32 = 160.0;
/// Screens this short or shorter use the compact arrangement.
pub const COMPACT_MAX_HEIGHT: u32 = 600;
/// Smallest edge of a safe area that is used, px. Nothing of ours fits a smaller one,
/// so it is taken for a wrong report from the car.
pub const MIN_SAFE_EDGE_PX: f32 = 200.0;
/// A height this close to the one the sizes were made for uses them as they are.
const SAME_HEIGHT: f32 = 0.02;
/// Most suggestion rows ever shown.
pub const MAX_SUGGESTIONS: usize = sizes::search::SUGGESTIONS;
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
    /// `shell.scale`, for text.
    scale: f32,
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
        let mut layout = Self {
            origin: Pos2::ZERO,
            width,
            height,
            px_per_mm,
            touch_px: 0.0,
            dock_w: 0.0,
            gap: 0.0,
            body_text: 0.0,
            title_text: 0.0,
            compact: height_px <= COMPACT_MAX_HEIGHT,
            scale: factor.clamp(0.5, 2.0),
        };
        let least = layout.touch(sizes::MIN_TOUCH);
        layout.touch_px =
            (min_touch_mm.max(1.0) * px_per_mm * factor).clamp(least, MAX_TOUCH_PX.max(least));
        layout.gap = (layout.touch_px * 0.12).clamp(4.0, 14.0);
        layout.fit();
        layout
    }

    /// The sizes that follow from the height of the usable area.
    fn fit(&mut self) {
        self.dock_w = self.px(bar::WIDTH).round();
        self.body_text = self.text(sizes::BODY * self.scale);
        self.title_text = self.text(sizes::TITLE * self.scale);
    }

    /// How much taller the usable area is than the one the sizes were made for.
    fn tall(&self) -> f32 {
        let tall = self.height / sizes::DESIGN_HEIGHT;
        if (tall - 1.0).abs() < SAME_HEIGHT {
            1.0
        } else {
            tall
        }
    }

    /// A length of [`crate::sizes`] on this screen.
    pub fn px(&self, size: f32) -> f32 {
        // A screen that is higher than wide has no room for its height's sizes.
        size * self.tall().min(self.width / sizes::DESIGN_HEIGHT)
    }

    /// A text size of [`crate::sizes`] on this screen.
    pub fn text(&self, size: f32) -> f32 {
        self.px(size).max(sizes::SCALED_MIN_TEXT)
    }

    /// The edge of a hit area of [`crate::sizes`] on this screen.
    pub fn touch(&self, size: f32) -> f32 {
        self.px(size).max(sizes::SCALED_MIN_TOUCH)
    }

    /// A height on the screen of [`crate::sizes`], in window pixels.
    pub fn y(&self, y: f32) -> f32 {
        self.origin.y + y * self.tall()
    }

    /// A drawing of the side bar: `size` centred at the height `cy`.
    pub fn bar_place(&self, cy: f32, size: Vec2) -> Rect {
        let centre = pos2(self.origin.x + self.px(bar::CX), self.y(cy));
        Rect::from_center_size(centre, vec2(self.px(size.x), self.px(size.y)))
    }

    /// A hit area of the side bar: its whole width, `height` around `cy`.
    pub fn bar_hit(&self, cy: f32, height: f32) -> Rect {
        let height = (height * self.tall()).max(sizes::SCALED_MIN_TOUCH);
        let centre = pos2(self.origin.x + self.dock_w / 2.0, self.y(cy));
        let hit = Rect::from_center_size(centre, vec2(self.dock_w, height));
        let up = (self.dock_rect().bottom() - hit.bottom()).min(0.0);
        hit.translate(vec2(0.0, up))
    }

    /// Whether the wide arrangement is used.
    pub fn is_wide(&self) -> bool {
        self.width / self.tall() >= sizes::WIDE_FROM
    }

    /// What differs between the two widths.
    pub fn sizes(&self) -> &'static Sizes {
        if self.is_wide() {
            &sizes::WIDE
        } else {
            &sizes::SMALL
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
        self.fit();
        self
    }

    /// The usable area: the whole window, or the car's safe area.
    pub fn screen(&self) -> Rect {
        Rect::from_min_size(self.origin, vec2(self.width, self.height))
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

    /// The part of the screen beside the dock, up to its edges.
    pub fn beside_dock(&self) -> Rect {
        let mut rect = self.screen();
        rect.min.x += self.dock_w;
        rect
    }

    /// Geometry of the launcher: two rows of icons, with the bar for arranging
    /// above them and the page dots below.
    pub fn home(&self) -> HomeGeometry {
        let area = self.beside_dock();
        let sizes = self.sizes();
        let made_for = if self.is_wide() {
            sizes::WIDE_WIDTH
        } else {
            sizes::SMALL_WIDTH
        };
        // Another shape of screen spreads the columns over its width.
        let spread = area.width() / (made_for - bar::WIDTH);
        let columns: Vec<f32> = sizes
            .home_cx
            .iter()
            .map(|x| area.left() + (x - bar::WIDTH) * spread)
            .collect();
        let pitch = columns
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .fold(area.width(), f32::min);
        let icon = self.px(home::ICON).min(pitch * 0.85);
        let half = (pitch / 2.0).min(self.px(home::NAME_MAX_WIDTH) * 0.55);
        let name_below = self.px(home::NAME_BELOW);
        let edge = self.px(20.0);
        let icons: Vec<Pos2> = sizes
            .home_cy
            .iter()
            .flat_map(|y| columns.iter().map(|x| pos2(*x, self.y(*y))))
            .collect();
        let cells = icons
            .iter()
            .map(|c| {
                let below = name_below + self.px(home::NAME_HEIGHT) / 2.0 + edge;
                Rect::from_min_max(
                    pos2(c.x - half, c.y - icon / 2.0 - edge),
                    pos2(c.x + half, c.y + below),
                )
            })
            .collect();
        let dots_h = self.touch(sizes::MIN_TOUCH);
        let middle = columns.iter().sum::<f32>() / columns.len().max(1) as f32;
        let mut grid = area;
        grid.max.y -= dots_h;
        let bar_edge = self.px(12.0);
        HomeGeometry {
            bar: Rect::from_min_size(
                area.min + vec2(bar_edge, bar_edge / 2.0),
                vec2(area.width() - bar_edge * 2.0, dots_h),
            ),
            grid,
            icons,
            cells,
            dots: Rect::from_min_max(grid.left_bottom(), area.max),
            dots_c: pos2(middle, self.y(sizes.home_dots_cy)),
            icon,
            name_width: self.px(home::NAME_MAX_WIDTH).min(pitch * 0.96),
        }
    }

    /// How far a finger may move during a tap, px: [`TAP_SLOP_FACTOR`] of the touch
    /// target (about 4 mm at the default 12 mm target). A moving truck shakes a
    /// finger far more than a desk does.
    pub fn tap_slop(&self) -> f32 {
        self.touch_px * TAP_SLOP_FACTOR
    }

    /// Geometry of the destination search screen inside `content`.
    ///
    /// The keyboard and the field always get their room. The chip row is dropped
    /// (zero height) when keeping it would leave no room for a single result row,
    /// and `max_rows` is 0 when even then no row fits: a row is never placed over
    /// the keyboard.
    pub fn search(&self, content: Rect) -> SearchGeometry {
        let key_h = self.touch_px;
        let field_h = self.touch(sizes::search::FIELD_HEIGHT);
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
}

/// Places of the launcher.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeGeometry {
    /// The bar shown while arranging.
    pub bar: Rect,
    /// Where a finger swipes, taps and drags: all but the dots.
    pub grid: Rect,
    /// Centres of the icons of a page, row by row.
    pub icons: Vec<Pos2>,
    /// What belongs to each icon: itself and its name.
    pub cells: Vec<Rect>,
    /// The strip with the page dots.
    pub dots: Rect,
    /// The middle of the dots.
    pub dots_c: Pos2,
    /// Edge of an icon.
    pub icon: f32,
    /// The widest pill around a name.
    pub name_width: f32,
}

impl HomeGeometry {
    /// Icons on a page.
    pub fn per_page(&self) -> usize {
        self.icons.len().max(1)
    }

    /// The icon in place `cell` of a page; its name goes below.
    pub fn icon_rect(&self, cell: usize) -> Rect {
        let centre = self.icons.get(cell).copied();
        let centre = centre.unwrap_or(self.grid.center());
        Rect::from_center_size(centre, vec2(self.icon, self.icon))
    }

    /// The place closest to a point.
    pub fn nearest(&self, at: Pos2) -> usize {
        let distance = |i: &usize| self.icon_rect(*i).center().distance_sq(at);
        (0..self.icons.len())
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
        assert_eq!(small.touch_px, small.touch(sizes::MIN_TOUCH));
        assert!(small.touch_px >= MIN_TOUCH_PX);
        let bad = Layout::new(800, 480, 0, 12.0, Some(f32::NAN));
        assert_eq!(bad, Layout::new(800, 480, 0, 12.0, None));
    }

    #[test]
    fn launcher_icons_never_overlap_and_stay_inside() {
        for (w, h, mm) in [
            (1334, 882, 0),
            (1920, 882, 0),
            (800, 480, 0),
            (1920, 720, 288),
            (1280, 720, 0),
            (320, 320, 0),
        ] {
            let l = Layout::new(w, h, mm, 12.0, None);
            let g = l.home();
            assert_eq!(g.per_page(), if w == 1920 { 10 } else { 8 });
            assert!(inside(l.beside_dock(), g.dots) && inside(l.beside_dock(), g.bar));
            for i in 0..g.per_page() {
                let icon = g.icon_rect(i);
                assert!(inside(g.cells[i], icon), "{w}x{h} {i}: {icon:?}");
                assert!(inside(g.grid, g.cells[i]), "{w}x{h} {i}: {:?}", g.cells[i]);
                assert!(icon.top() >= g.bar.bottom(), "{w}x{h} {i}: {icon:?}");
                assert_eq!(g.nearest(icon.center()), i);
                for other in &g.cells[..i] {
                    let shared = other.intersect(g.cells[i]);
                    assert!(shared.width() < 0.1 || shared.height() < 0.1);
                }
            }
        }
    }

    #[test]
    fn the_car_gets_the_sizes_as_they_are_in_both_widths() {
        for (w, sizes) in [(1334, &sizes::SMALL), (1920, &sizes::WIDE)] {
            // Also with a line or two more, and whatever the glass measures.
            for (h, mm) in [(882, 0), (886, 0), (882, w / 8)] {
                let l = Layout::new(w, h, mm, 12.0, None);
                assert_eq!(l.sizes(), sizes);
                assert_eq!((l.dock_w, l.body_text), (bar::WIDTH, sizes::BODY));
                assert!(l.touch_px >= sizes::MIN_TOUCH);
                let g = l.home();
                assert_eq!(g.icon, home::ICON);
                for (i, icon) in g.icons.iter().enumerate() {
                    let columns = sizes.home_cx.len();
                    let x = sizes.home_cx[i % columns];
                    let want = pos2(x, sizes.home_cy[i / columns]);
                    assert!(icon.distance(want) < 0.5, "{icon:?} {want:?}");
                }
                assert_eq!(
                    l.bar_place(bar::HOME_CY, vec2(46.0, 46.0)).center().y,
                    bar::HOME_CY
                );
            }
        }
    }

    #[test]
    fn hit_areas_of_the_side_bar_keep_apart_on_every_screen() {
        for (w, h) in [
            (1334, 882),
            (1920, 882),
            (1920, 720),
            (1280, 720),
            (800, 480),
        ] {
            let l = Layout::new(w, h, 0, 12.0, None);
            let mut hits = vec![
                l.bar_hit(bar::RESIZE_HIT.center().y, bar::RESIZE_HIT.height()),
                l.bar_hit(bar::CLOCK_HIT.center().y, bar::CLOCK_HIT.height()),
            ];
            hits.extend(bar::APP_CY.map(|cy| l.bar_hit(cy, bar::APP_HIT_HEIGHT)));
            hits.push(l.bar_hit(bar::TURN_HIT.center().y, bar::TURN_HIT.height()));
            hits.push(l.bar_hit(bar::SLOT_CY, bar::SLOT.y));
            hits.push(l.bar_hit(bar::HOME_HIT.center().y, bar::HOME_HIT.height()));
            for pair in hits.windows(2) {
                assert!(pair[0].bottom() <= pair[1].top() + 0.5, "{w}x{h} {pair:?}");
            }
            for hit in hits {
                assert!(hit.height() >= l.touch(sizes::MIN_TOUCH) - 0.01);
                assert!(inside(l.dock_rect(), hit), "{w}x{h} {hit:?}");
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
        // 800x480 with an 84 px touch target (8 px/mm, 10.5 mm).
        let l = Layout::new(800, 480, 100, 10.5, None);
        assert!((l.touch_px - 84.0).abs() < 0.01, "{}", l.touch_px);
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
            (800, 480, 100, 10.5),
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
        let l = Layout::new(800, 480, 100, 9.5, None);
        assert!((l.touch_px - 76.0).abs() < 0.01);
        let g = l.search(l.content_rect());
        assert!(!g.has_chips());
        assert_eq!(g.max_rows, 1);
        assert!(g.row_rect(g.suggestions, 0, l.gap).bottom() <= g.keyboard.top());
    }

    #[test]
    fn the_side_bar_follows_a_safe_area_that_starts_below_the_top() {
        let full = Layout::new(1920, 720, 288, 12.0, None);
        let l = full.with_safe_area(StreamRect {
            x: 40,
            y: 60,
            width: 1800,
            height: 600,
        });
        let dock = l.dock_rect();
        assert_eq!((dock.left(), dock.top()), (40.0, 60.0));
        let clock = l.bar_place(bar::CLOCK_CY, bar::CLOCK);
        assert!(inside(dock, clock) && clock.top() > 60.0 + l.px(50.0));
        assert!(inside(
            dock,
            l.bar_hit(bar::HOME_CY, bar::HOME_HIT.height())
        ));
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
        for cell in l.home().cells {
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
}
