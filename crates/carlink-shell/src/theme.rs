//! Colours of the two themes and of the app icons. The values are those of
//! `docs/design/tokens.json`. The car's night signal selects the theme when
//! `shell.theme = "auto"`.

use egui::Color32;

use carlink_core::AppId;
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
    /// Top of the landscape's sky.
    pub sky_top: Color32,
    /// Bottom of the sky.
    pub sky_bottom: Color32,
    /// The ridges, far to near.
    pub ridge_far: Color32,
    /// See `ridge_far`.
    pub ridge_mid: Color32,
    /// See `ridge_far`.
    pub ridge_near: Color32,
    /// Sun or moon.
    pub celestial: Color32,
}

/// How long day turns into night, ms.
pub const FADE_MS: u64 = 400;

/// Tile and glyph colour of an app's icon, the same by day and by night.
pub fn app_colours(app: &AppId) -> (Color32, Color32) {
    let rgb = Color32::from_rgb;
    match app {
        AppId::Search => (rgb(0xB3, 0x3F, 0x0C), Color32::WHITE),
        AppId::Waze => (rgb(0x33, 0xCC, 0xFF), rgb(0x0B, 0x2A, 0x36)),
        AppId::GoogleMaps => (Color32::WHITE, rgb(0x42, 0x85, 0xF4)),
        AppId::Spotify | AppId::NowPlaying => (rgb(0x1E, 0xD7, 0x60), rgb(0x08, 0x14, 0x0C)),
        AppId::YouTube => (rgb(0xFF, 0x00, 0x33), Color32::WHITE),
        AppId::Phone => (rgb(0x12, 0x80, 0x3F), Color32::WHITE),
        AppId::Assistant => (rgb(0x4B, 0x3B, 0x8F), Color32::WHITE),
        AppId::Settings => (rgb(0x5B, 0x6B, 0x73), Color32::WHITE),
        AppId::Home | AppId::Browser | AppId::Android(_) => (rgb(0x2D, 0x55, 0x65), Color32::WHITE),
    }
}

impl Palette {
    /// The colours on the way from `self` to `to`, `t` in `0.0..=1.0`.
    #[must_use]
    pub fn mix(&self, to: &Palette, t: f32) -> Palette {
        let m = |a: Color32, b: Color32| a.lerp_to_gamma(b, t);
        Palette {
            background: m(self.background, to.background),
            dock: m(self.dock, to.dock),
            surface: m(self.surface, to.surface),
            surface_hi: m(self.surface_hi, to.surface_hi),
            text: m(self.text, to.text),
            text_dim: m(self.text_dim, to.text_dim),
            accent: m(self.accent, to.accent),
            on_accent: m(self.on_accent, to.on_accent),
            warning: m(self.warning, to.warning),
            danger: m(self.danger, to.danger),
            ok: m(self.ok, to.ok),
            sky_top: m(self.sky_top, to.sky_top),
            sky_bottom: m(self.sky_bottom, to.sky_bottom),
            ridge_far: m(self.ridge_far, to.ridge_far),
            ridge_mid: m(self.ridge_mid, to.ridge_mid),
            ridge_near: m(self.ridge_near, to.ridge_near),
            celestial: m(self.celestial, to.celestial),
        }
    }

    /// Night.
    pub const DARK: Palette = Palette {
        background: Color32::from_rgb(9, 26, 36),
        dock: Color32::from_rgb(11, 27, 36),
        surface: Color32::from_rgb(29, 58, 71),
        surface_hi: Color32::from_rgb(45, 85, 101),
        text: Color32::from_rgb(242, 247, 248),
        text_dim: Color32::from_rgb(169, 192, 200),
        accent: Color32::from_rgb(255, 138, 76),
        on_accent: Color32::from_rgb(36, 16, 10),
        warning: Color32::from_rgb(255, 210, 94),
        danger: Color32::from_rgb(255, 111, 145),
        ok: Color32::from_rgb(111, 221, 160),
        sky_top: Color32::from_rgb(9, 26, 36),
        sky_bottom: Color32::from_rgb(27, 60, 74),
        ridge_far: Color32::from_rgb(29, 61, 74),
        ridge_mid: Color32::from_rgb(22, 49, 61),
        ridge_near: Color32::from_rgb(15, 37, 48),
        celestial: Color32::from_rgb(111, 141, 152),
    };

    /// Day.
    pub const LIGHT: Palette = Palette {
        background: Color32::from_rgb(237, 244, 242),
        dock: Color32::from_rgb(228, 239, 240),
        surface: Color32::from_rgb(255, 255, 255),
        surface_hi: Color32::from_rgb(213, 229, 232),
        text: Color32::from_rgb(16, 36, 44),
        text_dim: Color32::from_rgb(69, 96, 106),
        accent: Color32::from_rgb(179, 63, 12),
        on_accent: Color32::from_rgb(255, 255, 255),
        warning: Color32::from_rgb(122, 82, 0),
        danger: Color32::from_rgb(168, 18, 74),
        ok: Color32::from_rgb(27, 110, 67),
        sky_top: Color32::from_rgb(183, 213, 220),
        sky_bottom: Color32::from_rgb(237, 244, 242),
        ridge_far: Color32::from_rgb(195, 218, 221),
        ridge_mid: Color32::from_rgb(173, 203, 207),
        ridge_near: Color32::from_rgb(150, 186, 191),
        celestial: Color32::from_rgb(255, 246, 220),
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
    let mut visuals = if luminance(palette.background) > 0.5 {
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

/// Name of the bold font family.
pub const BOLD: &str = "bold";

/// Where the package `fonts-inter` puts its files.
const INTER_DIR: &str = "/usr/share/fonts/opentype/inter";

/// Uses Inter for all text when it is installed, with real bold letters. The
/// fonts that come with the program stay behind it, for what Inter lacks.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let usual = fonts.families.get(&egui::FontFamily::Proportional).cloned();
    let usual = usual.unwrap_or_default();
    let mut add = |file: &str| {
        let bytes = std::fs::read(format!("{INTER_DIR}/{file}.otf")).ok()?;
        let data = std::sync::Arc::new(egui::FontData::from_owned(bytes));
        fonts.font_data.insert(file.to_owned(), data);
        Some(file.to_owned())
    };
    let (text, bold) = (add("Inter-Medium"), add("Inter-Bold"));
    if text.is_none() || bold.is_none() {
        tracing::info!("the font Inter is not installed; using the built-in one");
    }
    let with = |first: Option<String>| first.into_iter().chain(usual.iter().cloned()).collect();
    let families = &mut fonts.families;
    families.insert(egui::FontFamily::Proportional, with(text));
    families.insert(egui::FontFamily::Name(BOLD.into()), with(bold));
    ctx.set_fonts(fonts);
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
            assert!(contrast(p.text, p.dock) >= 7.0, "text on dock");
            assert!(contrast(p.text_dim, p.dock) >= 4.5, "dim text on dock");
            assert!(contrast(p.text_dim, p.background) >= 4.5, "dim text");
            for behind in [
                p.sky_top,
                p.sky_bottom,
                p.ridge_far,
                p.ridge_mid,
                p.ridge_near,
            ] {
                assert!(contrast(p.text, behind) >= 7.0, "labels on the landscape");
            }
            for status in [p.warning, p.danger, p.ok, p.accent] {
                assert!(contrast(status, p.surface) >= 4.5, "status on surface");
            }
        }
    }

    #[test]
    fn a_fade_starts_and_ends_at_the_themes() {
        let (day, night) = (Palette::LIGHT, Palette::DARK);
        assert_eq!(day.mix(&night, 0.0), day);
        assert_eq!(day.mix(&night, 1.0), night);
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
