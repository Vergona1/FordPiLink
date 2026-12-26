//! How large Android draws. Its picture is smaller than its place on the screen,
//! and Android enlarges it to fill its window: drawing the map of Waze in full size
//! takes the whole GPU of the Pi. The density shrinks with it, so everything has the
//! size and the place it had.
//!
//! Touches come through the window, so Android converts them itself. The places that
//! our app in Android tells ([`crate::app_screen::Node::bounds`]) are in the pixels of
//! the small picture; they are only compared with each other, and elements are
//! pressed, not places.

use std::ops::RangeInclusive;

/// The scales that are taken, per cent. Below that text gets soft.
pub const SCALES: RangeInclusive<u16> = 60..=100;
/// How large the owner may want everything, per cent.
pub const ZOOMS: RangeInclusive<u16> = 50..=200;
/// An area this wide is the wide part of the car's screen, px.
const WIDE: u32 = 1500;
/// A picture with a side below this is not made smaller, px.
const SMALLEST: u32 = 240;

/// What Android is told: `wm size` and `wm density`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drawing {
    /// Width, px.
    pub width: u32,
    /// Height, px.
    pub height: u32,
    /// Dots per inch.
    pub density: u32,
}

/// The one of the two configured scales that belongs to an area this wide.
pub fn scale_for(width: u32, usual: u16, wide: u16) -> u16 {
    if is_wide(width) { wide } else { usual }
}

/// An area this wide is the wide part of the screen.
pub const fn is_wide(width: u32) -> bool {
    width >= WIDE
}

impl Drawing {
    /// For an area of the screen, the owner's `zoom` and a `scale`, both per cent.
    pub fn of(area: (u32, u32), zoom: u16, scale: u16) -> Self {
        let (w, h) = area;
        let full = density(w, h) * u32::from(zoom) / 100;
        let height = even(h * u32::from(scale), 100);
        // From the height: Android enlarges until that fills the window. Not wider
        // than the area, or it would reach below the side bar.
        let width = w * height / h.max(1) / 2 * 2;
        if scale >= 100 || width.min(height) < SMALLEST {
            return Self {
                width: w,
                height: h,
                density: full.max(72),
            };
        }
        Self {
            width,
            height,
            // Android takes none below 72.
            density: ((full * height + h / 2) / h).max(72),
        }
    }
}

/// The density that suits an area in full size: 270 dpi when it is 882 px high,
/// less on a lower one, so that a prompt has room for its buttons; never below 140,
/// where text gets too small. And no more than 1187 dp wide: above that Google Play
/// squeezes the page of an app until its Install button is gone.
fn density(width: u32, height: u32) -> u32 {
    let suits = (height * 270 / 882).clamp(140, 270);
    suits.max((width * 160).div_ceil(1187))
}

/// The even number next to a fraction.
fn even(top: u32, bottom: u32) -> u32 {
    (top + bottom) / (2 * bottom) * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawing(area: (u32, u32), zoom: u16, scale: u16) -> (u32, u32, u32) {
        let d = Drawing::of(area, zoom, scale);
        (d.width, d.height, d.density)
    }

    #[test]
    fn the_sizes_that_were_measured_on_the_pi() {
        assert_eq!(drawing((1186, 882), 100, 100), (1186, 882, 270));
        assert_eq!(drawing((1186, 882), 100, 80), (948, 706, 216));
        assert_eq!(drawing((1772, 882), 100, 70), (1240, 618, 189));
    }

    #[test]
    fn the_density_suits_the_area() {
        let density = |area, zoom| Drawing::of(area, zoom, 100).density;
        assert_eq!(density((1772, 882), 100), 270);
        assert_eq!(density((1186, 882), 125), 337);
        assert_eq!(density((684, 480), 100), 146);
        assert_eq!(density((600, 300), 100), 140);
        assert_eq!(density((2100, 882), 100), 284);
    }

    #[test]
    fn apps_keep_their_layout_and_the_picture_fills_its_place() {
        for area in [(1186, 882), (1772, 882), (1132, 720), (1772, 1080)] {
            for zoom in [75, 100, 150] {
                let full = Drawing::of(area, zoom, 100);
                for scale in SCALES {
                    let d = Drawing::of(area, zoom, scale);
                    assert!(d.width.is_multiple_of(2) || scale == 100);
                    // In dp, which is what apps lay out by.
                    let dp = |px: u32, density: u32| f64::from(px * 160) / f64::from(density);
                    let (a, b) = (dp(d.width, d.density), dp(full.width, full.density));
                    assert!(
                        (a / b - 1.0).abs() < 0.007,
                        "{area:?} {zoom} {scale}: {a} {b}"
                    );
                    // Enlarged to the full height it is hardly narrower than its place.
                    let shown = f64::from(d.width) * f64::from(area.1) / f64::from(d.height);
                    let gap = f64::from(area.0) - shown;
                    assert!((0.0..3.5).contains(&gap), "{area:?} {scale}: {gap}");
                }
            }
        }
    }

    #[test]
    fn a_small_screen_is_not_made_smaller_still() {
        assert_eq!(drawing((400, 300), 100, 60), (400, 300, 140));
        assert_eq!(drawing((684, 480), 50, 60), (410, 288, 72));
    }

    #[test]
    fn the_wide_part_has_a_scale_of_its_own() {
        assert_eq!(scale_for(1186, 80, 70), 80);
        assert_eq!(scale_for(1772, 80, 70), 70);
    }
}
