//! Colours of the two themes. Dark is the default; the car's night mode selects
//! the theme when `shell.theme = "auto"`.
//!
//! The palette is original: a near-black base with a single bright accent, large
//! rounded tiles and high-contrast text, which is what makes it read at a glance.

use egui::Color32;

use carlink_core::config::ThemeMode;

/// One colour set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// Screen background.
    pub background: Color32,
    /// Dock and panels.
    pub dock: Color32,
    /// Tiles, cards, keys.
    pub surface: Color32,
    /// Pressed or selected surface.
    pub surface_hi: Color32,
    /// Primary text and icons.
    pub text: Color32,
    /// Secondary text.
    pub text_dim: Color32,
    /// Accent: selected state, primary buttons.
    pub accent: Color32,
    /// Text drawn on the accent.
    pub on_accent: Color32,
    /// Something needs attention.
    pub warning: Color32,
    /// Error or destructive action.
    pub danger: Color32,
    /// Healthy connection.
    pub ok: Color32,
}

impl Palette {
    /// Dark theme.
    pub const DARK: Palette = Palette {
        background: Color32::from_rgb(10, 12, 16),
        dock: Color32::from_rgb(18, 21, 27),
        surface: Color32::from_rgb(34, 39, 48),
        surface_hi: Color32::from_rgb(52, 60, 74),
        text: Color32::from_rgb(244, 246, 250),
        text_dim: Color32::from_rgb(164, 172, 186),
        accent: Color32::from_rgb(64, 196, 255),
        on_accent: Color32::from_rgb(6, 14, 22),
        warning: Color32::from_rgb(255, 189, 72),
        danger: Color32::from_rgb(255, 99, 99),
        ok: Color32::from_rgb(92, 220, 140),
    };

    /// Light theme.
    pub const LIGHT: Palette = Palette {
        background: Color32::from_rgb(244, 246, 249),
        dock: Color32::from_rgb(226, 231, 238),
        surface: Color32::from_rgb(255, 255, 255),
        surface_hi: Color32::from_rgb(214, 222, 233),
        text: Color32::from_rgb(16, 20, 28),
        text_dim: Color32::from_rgb(78, 88, 104),
        accent: Color32::from_rgb(0, 109, 176),
        on_accent: Color32::from_rgb(255, 255, 255),
        warning: Color32::from_rgb(150, 92, 0),
        danger: Color32::from_rgb(176, 32, 32),
        ok: Color32::from_rgb(20, 120, 60),
    };

    /// The palette for a theme choice and the car's night flag.
    pub fn select(mode: ThemeMode, night: bool) -> Palette {
        match mode {
            ThemeMode::Dark => Self::DARK,
            ThemeMode::Light => Self::LIGHT,
            ThemeMode::Auto => {
                if night {
                    Self::DARK
                } else {
                    Self::LIGHT
                }
            }
        }
    }
}

/// Relative luminance of an sRGB colour (WCAG 2.x).
pub fn luminance(c: Color32) -> f64 {
    fn channel(v: u8) -> f64 {
        let v = f64::from(v) / 255.0;
        if v <= 0.039_28 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
}

/// WCAG contrast ratio between two colours, 1.0..=21.0.
pub fn contrast(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Applies the palette to the egui style.
pub fn apply(ctx: &egui::Context, palette: &Palette) {
    let mut visuals = if palette == &Palette::LIGHT {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    visuals.panel_fill = palette.background;
    visuals.window_fill = palette.surface;
    visuals.extreme_bg_color = palette.surface;
    visuals.override_text_color = Some(palette.text);
    visuals.selection.bg_fill = palette.accent;
    visuals.selection.stroke = egui::Stroke::new(1.0, palette.on_accent);
    visuals.hyperlink_color = palette.accent;
    ctx.set_visuals(visuals);

    ctx.global_style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(16.0, 10.0);
        style.spacing.interact_size.y = 40.0;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_readable_on_every_surface() {
        for p in [Palette::DARK, Palette::LIGHT] {
            assert!(contrast(p.text, p.background) >= 7.0, "text on background");
            assert!(contrast(p.text, p.surface) >= 7.0, "text on surface");
            assert!(
                contrast(p.text_dim, p.surface) >= 4.5,
                "dim text on surface"
            );
            assert!(contrast(p.on_accent, p.accent) >= 4.5, "label on accent");
            assert!(contrast(p.text, p.dock) >= 4.5, "text on dock");
        }
    }

    #[test]
    fn contrast_extremes() {
        let white = Color32::WHITE;
        let black = Color32::BLACK;
        assert!((contrast(white, black) - 21.0).abs() < 0.01);
        assert!((contrast(white, white) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn auto_follows_night_mode() {
        assert_eq!(Palette::select(ThemeMode::Auto, true), Palette::DARK);
        assert_eq!(Palette::select(ThemeMode::Auto, false), Palette::LIGHT);
        assert_eq!(Palette::select(ThemeMode::Light, true), Palette::LIGHT);
        assert_eq!(Palette::select(ThemeMode::Dark, false), Palette::DARK);
    }
}
