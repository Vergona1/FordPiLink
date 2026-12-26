//! Colours of the two themes and of the app icons. The car's night signal selects
//! the theme when `shell.theme = "auto"`.

use egui::Color32;

use carlink_core::AppId;
use carlink_core::config::ThemeMode;

/// One colour set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// The page.
    pub background: Color32,
    /// Dock and panels.
    pub dock: Color32,
    /// Rows and cards.
    pub surface: Color32,
    /// Keys and plain buttons; they have an [`Self::edge`].
    pub key: Color32,
    /// What is chosen. No coloured text on it: plain text and a sign.
    pub surface_hi: Color32,
    /// Primary text and icons.
    pub text: Color32,
    /// Secondary text.
    pub text_dim: Color32,
    /// Blue: what can be tapped or is chosen, and the main button.
    pub accent: Color32,
    /// Text drawn on the accent.
    pub on_accent: Color32,
    /// Something needs attention.
    pub warning: Color32,
    /// Red text and signs: missed calls and faults. Not on a key or a chosen tile.
    pub danger: Color32,
    /// A red button; white words go on it.
    pub danger_fill: Color32,
    /// Green text and signs.
    pub ok: Color32,
    /// The assistant while it listens or speaks, on the clock's pill.
    pub amber: Color32,
    /// Numbers and dots for news; white text goes on it.
    pub badge: Color32,
    /// The plain ground of a call, by night lighter than the page.
    pub call: Color32,
    /// A row, card or pill. On the page it looks like [`Self::surface`]; at night
    /// a picture shines through.
    pub raised: Color32,
    /// Lies over a plain ground under the finger. Bright and coloured grounds have
    /// their own, see [`Self::pressed_on`] and [`pressed_tile`].
    pub pressed: Color32,
    /// The panel of the side bar.
    pub glass: Color32,
    /// The thin edge of the bar and of keys, and the line between rows.
    pub edge: Color32,
    /// Behind the name of an app on the home picture.
    pub name_pill: Color32,
    /// The curves of the home picture.
    pub curves: [Color32; 3],
    /// The thin line along them.
    pub curve_line: Color32,
}

const AMBER: Color32 = Color32::from_rgb(0xF7, 0xB7, 0x31);

/// The phone's icon. A white sign goes on it.
pub const CALL: Color32 = Color32::from_rgb(0x1F, 0x9D, 0x46);

/// Buttons that take a call, by day and by night. White words go on it.
pub const ANSWER: Color32 = Color32::from_rgb(0x18, 0x70, 0x34);

/// Black 28 %, over a bright or coloured ground under the finger.
const PRESSED_BRIGHT: Color32 = Color32::from_black_alpha(71);
/// Black 35 %, over the assistant's icon.
const PRESSED_ASSISTANT: Color32 = Color32::from_black_alpha(89);
/// White 18 %, over a dark ground.
const PRESSED_DARK: Color32 = Color32::from_rgba_premultiplied(46, 46, 46, 46);
/// Black 18 %, over a plain ground by day.
const PRESSED_DAY: Color32 = Color32::from_black_alpha(46);
/// A ground with more light than this is bright.
const BRIGHT: f64 = 0.18;
/// Least contrast between a pressed control and a normal one.
pub const PRESS_CONTRAST: f64 = 1.35;

/// How long day turns into night, ms.
pub const FADE_MS: u64 = 400;

/// Tile and glyph colour of an app's icon, the same by day and by night.
pub fn app_colours(app: &AppId) -> (Color32, Color32) {
    let rgb = Color32::from_rgb;
    match app {
        AppId::Search => (rgb(0xB8, 0x43, 0x0C), Color32::WHITE),
        AppId::Waze => (rgb(0x33, 0xCC, 0xFF), rgb(0x0B, 0x2A, 0x36)),
        AppId::GoogleMaps => (Color32::WHITE, rgb(0x42, 0x85, 0xF4)),
        AppId::Spotify | AppId::NowPlaying => (rgb(0x1E, 0xD7, 0x60), rgb(0x08, 0x14, 0x0C)),
        AppId::YouTube => (rgb(0xFF, 0x00, 0x33), Color32::WHITE),
        AppId::Phone => (CALL, Color32::WHITE),
        AppId::Starlink | AppId::StarlinkAccount => (rgb(0x1E, 0x4F, 0xA3), Color32::WHITE),
        AppId::Assistant => (rgb(0x6A, 0x50, 0xE8), Color32::WHITE),
        AppId::Settings => (rgb(0x5B, 0x6B, 0x73), Color32::WHITE),
        AppId::Home | AppId::Browser | AppId::Android(_) => (rgb(0x2D, 0x55, 0x65), Color32::WHITE),
    }
}

/// The least contrast of `ink` on any of `grounds`.
fn clearest(ink: Color32, grounds: &[Color32]) -> f64 {
    let all = grounds.iter().map(|ground| contrast(ink, *ground));
    all.fold(f64::INFINITY, f64::min)
}

/// The see-through colour that looks like `seen` on `ground`.
fn glaze(seen: Color32, ground: Color32, alpha: u8) -> Color32 {
    let rest = 1.0 - f32::from(alpha) / 255.0;
    let part = |seen: u8, ground: u8| {
        let own = f32::from(seen) - f32::from(ground) * rest;
        (own.round() as u8).min(alpha)
    };
    Color32::from_rgba_premultiplied(
        part(seen.r(), ground.r()),
        part(seen.g(), ground.g()),
        part(seen.b(), ground.b()),
        alpha,
    )
}

/// `wash`, or `other` where `wash` could hardly be seen on `ground`.
fn seen_on(ground: Color32, wash: Color32, other: Color32) -> Color32 {
    let strength = |wash| contrast(ground, ground.blend(wash));
    if strength(wash) >= PRESS_CONTRAST || strength(wash) >= strength(other) {
        wash
    } else {
        other
    }
}

/// What lies over an app's icon under the finger. `ground` is the colour of its tile.
pub fn pressed_tile(app: &AppId, ground: Color32) -> Color32 {
    let wash = if *app == AppId::Assistant {
        PRESSED_ASSISTANT
    } else {
        PRESSED_BRIGHT
    };
    seen_on(ground, wash, PRESSED_DARK)
}

impl Palette {
    /// What lies over a control on the opaque colour `ground` under the finger.
    pub fn pressed_on(&self, ground: Color32) -> Color32 {
        let plain = [
            self.background,
            self.surface,
            self.key,
            self.surface_hi,
            self.raised,
        ];
        if plain.contains(&ground) {
            self.pressed
        } else if luminance(ground) > BRIGHT {
            seen_on(ground, PRESSED_BRIGHT, PRESSED_DARK)
        } else {
            seen_on(ground, PRESSED_DARK, PRESSED_BRIGHT)
        }
    }

    /// The colours on the way from `self` to `to`, `t` in `0.0..=1.0`. Grounds fade.
    /// What is written on them changes at once, when the new colour is the clearer
    /// one: half way, words and ground would be the same grey.
    #[must_use]
    pub fn mix(&self, to: &Palette, t: f32) -> Palette {
        if t <= 0.0 {
            return *self;
        }
        if t >= 1.0 {
            return *to;
        }
        let m = |a: Color32, b: Color32| a.lerp_to_gamma(b, t);
        let background = m(self.background, to.background);
        let surface = m(self.surface, to.surface);
        let surface_hi = m(self.surface_hi, to.surface_hi);
        let accent = m(self.accent, to.accent);
        let clearer = |a: Color32, b: Color32, grounds: &[Color32]| {
            clearest(b, grounds) > clearest(a, grounds)
        };
        let turned = clearer(self.text, to.text, &[background, surface, surface_hi]);
        let ink = |a: Color32, b: Color32| if turned { b } else { a };
        let on_accent = if clearer(self.on_accent, to.on_accent, &[accent]) {
            to.on_accent
        } else {
            self.on_accent
        };
        Palette {
            background,
            dock: m(self.dock, to.dock),
            surface,
            key: m(self.key, to.key),
            surface_hi,
            text: ink(self.text, to.text),
            text_dim: ink(self.text_dim, to.text_dim),
            accent,
            on_accent,
            warning: ink(self.warning, to.warning),
            danger: ink(self.danger, to.danger),
            danger_fill: m(self.danger_fill, to.danger_fill),
            ok: ink(self.ok, to.ok),
            amber: m(self.amber, to.amber),
            badge: m(self.badge, to.badge),
            call: m(self.call, to.call),
            raised: glaze(surface, background, m(self.raised, to.raised).a()),
            pressed: m(self.pressed, to.pressed),
            glass: m(self.glass, to.glass),
            edge: m(self.edge, to.edge),
            name_pill: m(self.name_pill, to.name_pill),
            curves: std::array::from_fn(|i| m(self.curves[i], to.curves[i])),
            curve_line: m(self.curve_line, to.curve_line),
        }
    }

    /// Night.
    pub const DARK: Palette = Palette {
        background: Color32::from_rgb(0x0B, 0x0B, 0x14),
        dock: Color32::from_rgb(0x0B, 0x0B, 0x14),
        surface: Color32::from_rgb(0x2C, 0x2C, 0x36),
        key: Color32::from_rgb(0x34, 0x34, 0x3F),
        surface_hi: Color32::from_rgb(0x4A, 0x4A, 0x58),
        text: Color32::WHITE,
        text_dim: Color32::from_rgb(0xBE, 0xBE, 0xC4),
        accent: Color32::from_rgb(0x82, 0xA6, 0xFF),
        on_accent: Color32::from_rgb(0x0B, 0x0B, 0x14),
        warning: AMBER,
        danger: Color32::from_rgb(0xFF, 0x6B, 0x62),
        danger_fill: Color32::from_rgb(0xD9, 0x2D, 0x23),
        ok: Color32::from_rgb(0x34, 0xC7, 0x59),
        amber: AMBER,
        badge: Color32::from_rgb(0xE0, 0x26, 0x1C),
        call: Color32::from_rgb(0x32, 0x32, 0x38),
        raised: Color32::from_rgba_premultiplied(35, 35, 37, 37),
        pressed: PRESSED_DARK,
        glass: Color32::from_rgba_premultiplied(32, 32, 48, 190),
        edge: Color32::from_rgba_premultiplied(36, 36, 36, 36),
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
        background: Color32::from_rgb(0xE9, 0xE9, 0xEF),
        dock: Color32::from_rgb(0xE9, 0xE9, 0xEF),
        surface: Color32::WHITE,
        key: Color32::WHITE,
        surface_hi: Color32::from_rgb(0xD6, 0xD6, 0xDE),
        text: Color32::BLACK,
        text_dim: Color32::from_rgb(0x55, 0x55, 0x5A),
        accent: Color32::from_rgb(0x24, 0x56, 0xDA),
        on_accent: Color32::WHITE,
        warning: Color32::from_rgb(0x82, 0x54, 0x00),
        danger: Color32::from_rgb(0xC2, 0x1A, 0x12),
        danger_fill: Color32::from_rgb(0xC2, 0x1A, 0x12),
        ok: Color32::from_rgb(0x18, 0x70, 0x34),
        amber: AMBER,
        badge: Color32::from_rgb(0xE0, 0x26, 0x1C),
        call: Color32::from_rgb(0xE9, 0xE9, 0xEF),
        raised: Color32::WHITE,
        pressed: PRESSED_DAY,
        glass: Color32::from_rgba_premultiplied(184, 184, 190, 190),
        edge: Color32::from_black_alpha(26),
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
    fn every_text_is_readable_on_its_grounds() {
        for p in [Palette::DARK, Palette::LIGHT] {
            let page_and_rows = [p.background, p.dock, p.surface, p.call];
            for ground in page_and_rows.into_iter().chain([p.key, p.surface_hi]) {
                assert!(contrast(p.text, ground) >= 7.0, "text on {ground:?}");
                assert!(contrast(p.text_dim, ground) >= 4.5, "dim on {ground:?}");
            }
            // Coloured text stands on the page and on rows only.
            for ground in page_and_rows {
                for ink in [p.warning, p.danger, p.ok, p.accent] {
                    assert!(contrast(ink, ground) >= 4.5, "{ink:?} on {ground:?}");
                }
            }
            for (ink, fill) in [
                (p.on_accent, p.accent),
                (Color32::WHITE, p.danger_fill),
                (Color32::WHITE, ANSWER),
                (Color32::WHITE, p.badge),
                (Color32::BLACK, p.amber),
            ] {
                assert!(contrast(ink, fill) >= 4.5, "{ink:?} on {fill:?}");
            }
            for behind in p.curves.into_iter().chain([p.background]) {
                let pill = behind.blend(p.name_pill);
                assert!(contrast(p.text, pill) >= 7.0, "names on the home picture");
                let glass = behind.blend(p.glass);
                assert!(contrast(p.text, glass) >= 4.5, "signs in the side bar");
            }
        }
    }

    #[test]
    fn a_row_on_the_page_has_the_colour_of_a_card() {
        for p in [Palette::DARK, Palette::LIGHT] {
            assert_eq!(p.background.blend(p.raised), p.surface);
        }
    }

    #[test]
    fn a_press_is_seen_on_every_icon_and_ground() {
        let seen = |ground: Color32, wash: Color32| {
            let ratio = contrast(ground, ground.blend(wash));
            assert!(
                ratio >= PRESS_CONTRAST,
                "{wash:?} on {ground:?}: {ratio:.2}"
            );
        };
        for app in [
            AppId::Search,
            AppId::Waze,
            AppId::GoogleMaps,
            AppId::Spotify,
            AppId::YouTube,
            AppId::Phone,
            AppId::Starlink,
            AppId::Assistant,
            AppId::Settings,
            AppId::Browser,
        ] {
            let tile = app_colours(&app).0;
            seen(tile, pressed_tile(&app, tile));
        }
        // An installed app brings any colour.
        let other = AppId::Android("com.example.app".into());
        for grey in 0..=255 {
            let ground = Color32::from_gray(grey);
            seen(ground, pressed_tile(&other, ground));
        }
        for p in [Palette::DARK, Palette::LIGHT] {
            for ground in [p.background, p.surface, p.key, p.surface_hi] {
                assert_eq!(p.pressed_on(ground), p.pressed);
                seen(ground, p.pressed);
            }
            for fill in [p.accent, p.danger_fill, ANSWER, p.amber] {
                seen(fill, p.pressed_on(fill));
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
    fn words_stay_readable_while_day_and_night_cross_over() {
        for (from, to) in [
            (Palette::LIGHT, Palette::DARK),
            (Palette::DARK, Palette::LIGHT),
        ] {
            let mut last = from;
            for step in 0..=100 {
                let p = from.mix(&to, step as f32 / 100.0);
                let raised = p.background.blend(p.raised);
                for ground in [p.background, p.surface, p.surface_hi, raised] {
                    let ratio = contrast(p.text, ground);
                    assert!(ratio >= 3.0, "{step}: {ratio:.2} on {ground:?}");
                }
                for behind in p.curves {
                    let ratio = contrast(p.text, behind.blend(p.name_pill));
                    assert!(ratio >= 3.0, "{step}: {ratio:.2} for a name");
                }
                assert!(contrast(p.on_accent, p.accent) >= 3.0, "{step}");
                // A pill fades with its ground, and nothing jumps.
                assert!(raised.r().abs_diff(p.surface.r()) <= 2, "{step}");
                assert!(p.raised.a().abs_diff(last.raised.a()) <= 4, "{step}");
                assert!(p.raised.r().abs_diff(last.raised.r()) <= 6, "{step}");
                last = p;
            }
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
