//! Colours of the two themes and of the app icons. The car's night signal selects
//! the theme when `shell.theme = "auto"`.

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
    /// The assistant while it listens or speaks, on the clock's pill.
    pub amber: Color32,
    /// Numbers and dots for news; white text goes on it.
    pub badge: Color32,
    /// A tile or pill on any background.
    pub raised: Color32,
    /// Lies over a control under the finger.
    pub pressed: Color32,
    /// The panel of the side bar.
    pub glass: Color32,
    /// Its edge.
    pub glass_edge: Color32,
    /// Behind the name of an app on the home picture.
    pub name_pill: Color32,
    /// The curves of the home picture.
    pub curves: [Color32; 3],
    /// The thin line along them.
    pub curve_line: Color32,
}

const AMBER: Color32 = Color32::from_rgb(0xF7, 0xB7, 0x31);

/// Buttons that take a call, and the phone's icon. White signs go on it.
pub const CALL: Color32 = Color32::from_rgb(0x1F, 0x9D, 0x46);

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
        AppId::Phone => (CALL, Color32::WHITE),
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
            amber: m(self.amber, to.amber),
            badge: m(self.badge, to.badge),
            raised: m(self.raised, to.raised),
            pressed: m(self.pressed, to.pressed),
            glass: m(self.glass, to.glass),
            glass_edge: m(self.glass_edge, to.glass_edge),
            name_pill: m(self.name_pill, to.name_pill),
            curves: std::array::from_fn(|i| m(self.curves[i], to.curves[i])),
            curve_line: m(self.curve_line, to.curve_line),
        }
    }

    /// Night.
    pub const DARK: Palette = Palette {
        background: Color32::from_rgb(0x0B, 0x0B, 0x14),
        dock: Color32::from_rgb(0x0B, 0x0B, 0x14),
        surface: Color32::from_rgb(0x1C, 0x1C, 0x24),
        surface_hi: Color32::from_rgb(0x41, 0x41, 0x48),
        text: Color32::WHITE,
        text_dim: Color32::from_rgb(0xB0, 0xB0, 0xB3),
        accent: Color32::from_rgb(0x5E, 0x8B, 0xFF),
        on_accent: Color32::from_rgb(0x0B, 0x0B, 0x14),
        warning: AMBER,
        danger: Color32::from_rgb(0xFF, 0x3B, 0x30),
        ok: Color32::from_rgb(0x34, 0xC7, 0x59),
        amber: AMBER,
        badge: Color32::from_rgb(0xE0, 0x26, 0x1C),
        raised: Color32::from_rgba_premultiplied(31, 31, 31, 31),
        pressed: Color32::from_rgba_premultiplied(31, 31, 31, 31),
        glass: Color32::from_rgba_premultiplied(32, 32, 48, 190),
        glass_edge: Color32::from_rgba_premultiplied(46, 46, 46, 46),
        name_pill: Color32::from_black_alpha(89),
        curves: [
            Color32::from_rgb(0x2A, 0x1E, 0x6E),
            Color32::from_rgb(0x4B, 0x3F, 0xD1),
            Color32::from_rgb(0x1B, 0x2B, 0x7A),
        ],
        curve_line: Color32::from_rgb(0xA9, 0xA2, 0xF0),
    };

    /// Day. The accents are darker here, because they carry text and signs too.
    pub const LIGHT: Palette = Palette {
        background: Color32::from_rgb(0xF2, 0xF2, 0xF7),
        dock: Color32::from_rgb(0xF2, 0xF2, 0xF7),
        surface: Color32::WHITE,
        surface_hi: Color32::from_rgb(0xDA, 0xDA, 0xE2),
        text: Color32::BLACK,
        text_dim: Color32::from_rgb(0x59, 0x59, 0x5C),
        accent: Color32::from_rgb(0x2A, 0x5B, 0xE0),
        on_accent: Color32::WHITE,
        warning: Color32::from_rgb(0x8A, 0x5A, 0x00),
        danger: Color32::from_rgb(0xC8, 0x1E, 0x14),
        ok: Color32::from_rgb(0x1B, 0x7A, 0x36),
        amber: AMBER,
        badge: Color32::from_rgb(0xE0, 0x26, 0x1C),
        raised: Color32::from_black_alpha(20),
        pressed: Color32::from_black_alpha(31),
        glass: Color32::from_rgba_premultiplied(184, 184, 190, 190),
        glass_edge: Color32::from_black_alpha(30),
        name_pill: Color32::from_rgba_premultiplied(170, 170, 170, 170),
        curves: [
            Color32::from_rgb(0xC6, 0xC0, 0xF3),
            Color32::from_rgb(0xAF, 0xA8, 0xF0),
            Color32::from_rgb(0xBE, 0xD2, 0xF8),
        ],
        curve_line: Color32::WHITE,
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
            for behind in p.curves.into_iter().chain([p.background]) {
                let pill = behind.blend(p.name_pill);
                assert!(contrast(p.text, pill) >= 7.0, "names on the home picture");
                let glass = behind.blend(p.glass);
                assert!(contrast(p.text, glass) >= 4.5, "signs in the side bar");
            }
            assert!(
                contrast(Color32::WHITE, p.badge) >= 4.5,
                "numbers on a badge"
            );
            assert!(contrast(Color32::BLACK, p.amber) >= 7.0, "the microphone");
            // Large signs and words of 38 px.
            for fill in [p.danger, CALL] {
                assert!(contrast(Color32::WHITE, fill) >= 3.0, "call buttons");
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
