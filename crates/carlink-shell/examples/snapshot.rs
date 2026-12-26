//! Draws a screen of the demo into a picture file, without opening a window:
//!
//! `cargo run -p carlink-shell --example snapshot -- 1920x720 home night out.ppm`
//!
//! The screen is `app` (Waze, which draws the rest itself), `app-maps` (one without a place in the side bar), `home`, `arrange`,
//! `arrange-bar` (an app carried to the side bar), `arrange-order` (one moved inside it), `arrange-off` (one taken off it), `opening`, `assistant`, `arrival`, `continue` (the route of the last drive), `badge` (a
//! missed call), `no-signal` (a phone that does not tell it), `place`, `place-named` or `place-alone` (a usual place over
//! a map), `setup` (the phone setup sheet), `setup-expired`, one of [`PAGES`],
//! `turn-home-`, `turn-spotify-` or `turn-call-` with a word of `demo::turn` (the next turn),
//! `turn-app-`, `turn-appgap-` or `turn-appcall-` with one (the same beside the Android app of
//! Spotify; `app-spotify` is that app without a turn),
//! `video-full` (a video on the whole screen, which draws the rest itself) and the same with
//! `-touched`, `-call` or `-assistant`,
//! `call-` with a word of [`call`] or a name `--screen` knows; the colours are `day` or `night`. Tilted edges look rougher than on the car's
//! screen, and colours are blended a little differently. Where the package
//! `fonts-inter` is missing, `SNAPSHOT_INTER` can name a variable Inter font file, or a
//! folder with `Inter-Regular.otf` and `Inter-SemiBold.otf`.
//!
//! With `SNAPSHOT_UNDER=map.ppm` that picture of the same size is behind it, as an app is.
//!
//! With `SNAPSHOT_DRAG=-150` a finger moves the list of the screen up by that many pixels.
//!
//! With `SNAPSHOT_FILM=8` it writes the first 8 pictures of the way to that screen,
//! 33 ms apart, as `out-00.ppm` and so on. A name that `--screen` knows is there from
//! the start and has no way.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, bail};
use carlink_core::config::{Config, ThemeMode};
use carlink_core::ipc::PairingCommand;
use carlink_core::ipc::{SettingsSnapshot, ShellEvent};
use carlink_core::nav::Guidance;
use carlink_core::{
    AppId, CallState, CallStatus, Destination, DestinationSource, GeoPoint, ShellCommand,
    ToastLevel, WaitingCall,
};
use carlink_shell::app::{UiAction, demo_app};
use carlink_shell::args::Options;
use carlink_shell::screen::Screen;
use carlink_shell::sizes;
use eframe::App as _;
use egui::epaint::{ImageData, Primitive, Vertex};
use egui::{Event, PointerButton, Pos2, RawInput, Rect, TextureId, pos2, vec2};

/// A texture: width and premultiplied RGBA.
type Texture = (usize, usize, Vec<[f32; 4]>);

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [size, screen, colours, out] = args.as_slice() else {
        bail!("usage: snapshot WxH SCREEN day|night FILE.ppm");
    };
    let (w, h) = size.split_once('x').context("size")?;
    let (w, h): (usize, usize) = (w.parse()?, h.parse()?);

    let mut config = Config::default();
    config.shell.theme = if colours == "day" {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    let mut argv = vec!["carlink-shell", "--demo", "--size", size.as_str()];
    let setup = screen.starts_with("setup");
    if setup {
        argv.extend(["--screen", "settings"]);
    } else if !matches!(
        screen.as_str(),
        "app"
            | "app-maps"
            | "app-spotify"
            | "arrange-bar"
            | "arrange-order"
            | "arrange-off"
            | "home"
            | "home-phone"
            | "arrange"
            | "opening"
            | "opening-start"
            | "opening-restart"
            | "opening-stuck"
            | "assistant"
            | "arrival"
            | "continue"
            | "place"
            | "place-named"
            | "place-alone"
            | "badge"
            | "no-signal"
    ) && !PAGES.contains(&screen.as_str())
        && !screen.starts_with("video-full")
        && call(screen).is_none()
        && turn(screen).is_none()
    {
        let name = if screen.starts_with("music") {
            "now-playing"
        } else {
            screen.as_str()
        };
        argv.extend(["--screen", name]);
    }
    let options = Options::parse_from(argv).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let mut app = demo_app(&options, Arc::new(config.clone()));
    app.send(ShellCommand::SetSetting {
        key: "shell.theme".into(),
        value: serde_json::to_value(config.shell.theme)?,
    });

    let ctx = egui::Context::default();
    match std::env::var_os("SNAPSHOT_INTER") {
        Some(path) => ctx.set_fonts(inter(std::path::Path::new(&path)).context("SNAPSHOT_INTER")?),
        None => carlink_shell::theme::install_fonts(&ctx),
    }
    let mut frame = eframe::Frame::_new_kittest();
    let mut textures: HashMap<TextureId, Texture> = HashMap::new();
    let mut shapes = Vec::new();
    // Something to hold: the second icon of the first row.
    let at = if w as f32 > h as f32 * 2.2 {
        pos2(w as f32 * 0.29, h as f32 * 0.22)
    } else {
        pos2(w as f32 * 0.36, h as f32 * 0.25)
    };
    let holding = screen == "arrange";
    let carried = carry(screen, at, h as f32);
    let film: Option<u64> = match std::env::var("SNAPSHOT_FILM") {
        Ok(pictures) => Some(pictures.parse().context("SNAPSHOT_FILM")?),
        Err(_) => None,
    };
    let drag: Option<f32> = match std::env::var("SNAPSHOT_DRAG") {
        Ok(way) => Some(way.parse().context("SNAPSHOT_DRAG")?),
        Err(_) => None,
    };
    // The screen is asked for in picture 2, and an icon is carried away in picture 18.
    // The clock is ours: a slow PC draws the same pictures.
    let start = if carried.is_some() { 18 } else { 2 };
    let rest = if carried.is_some() { 26 } else { 16 };
    let mut now = 10_000;
    for i in 0..film.map_or(rest, |pictures| pictures + start) {
        now += if film.is_some() && i >= start { 33 } else { 60 };
        app.set_clock(now);
        let mut events = Vec::new();
        if let Some((from, to)) = carried {
            // A hold starts arranging; then the finger goes to where it carries from.
            let button = |pos, pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            events.extend(match i {
                1 => vec![Event::PointerMoved(at), button(at, true)],
                14 if from != at => vec![button(at, false)],
                16 if from != at => vec![Event::PointerMoved(from), button(from, true)],
                18.. => vec![Event::PointerMoved(to)],
                _ => vec![],
            });
        }
        if let Some(way) = drag.filter(|_| (7..=11).contains(&i)) {
            // First it goes far enough to be no tap. It rests before it is lifted, so
            // that the list does not roll on.
            let from = pos2(w as f32 * 0.4, h as f32 * 0.5);
            let begun = from + vec2(0.0, 40.0 * way.signum());
            let to = begun + vec2(0.0, way);
            let button = |pos, pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            events.extend(match i {
                7 => vec![Event::PointerMoved(from), button(from, true)],
                8 => vec![Event::PointerMoved(begun)],
                9 | 10 => vec![Event::PointerMoved(to)],
                _ => vec![button(to, false), Event::PointerGone],
            });
        }
        if screen == "phone-letters" && i == 6 {
            // A finger on the strip of letters.
            let on = pos2(w as f32 - h as f32 * 0.06, h as f32 * 0.55);
            events.push(Event::PointerMoved(on));
            events.push(Event::PointerButton {
                pos: on,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
        }
        if holding && i >= 1 {
            let along = vec2(i as f32 * w as f32 * 0.012, h as f32 * 0.02 * i as f32);
            events.push(Event::PointerMoved(if i > 12 { at + along } else { at }));
        }
        if holding && i == 1 {
            events.push(Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
        }
        // Late, so that the last picture is still the one of the app that opens.
        if screen == "opening" && i == 14 {
            app.show_event(ShellEvent::Foreground { app: AppId::Waze });
        }
        if screen == "app" && i == 2 {
            app.show_event(ShellEvent::Foreground { app: AppId::Waze });
        }
        if i == 2 && (screen == "place" || screen.starts_with("place-")) {
            app.show_event(ShellEvent::Foreground { app: AppId::Waze });
            let mut card = carlink_shell::demo::place_card();
            if screen != "place" {
                card.first.guess = None;
                card.on_the_way = true;
            }
            if screen == "place-alone" {
                card.first.name.clear();
                card.others.clear();
            }
            app.show_event(ShellEvent::PlaceCard { card: Some(card) });
        }
        if screen == "app-maps" && i == 2 {
            let app_id = AppId::GoogleMaps;
            app.show_event(ShellEvent::Foreground { app: app_id });
        }
        if (screen == "app-spotify" || screen.starts_with("turn-app")) && i == 2 {
            let app_id = AppId::Android("com.spotify.music".into());
            app.show_event(ShellEvent::Foreground { app: app_id });
        }
        if let Some(what) = screen.strip_prefix("video-full") {
            full_video(&mut app, what, i)?;
            let press = |pressed| Event::PointerButton {
                pos: pos2(40.0, 620.0),
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            if what == "-touched" && i == 10 {
                events.extend([press(true), press(false)]);
            }
        }
        if i == 2 {
            app.show_page(screen);
            if let Some(event) = over_home(screen)? {
                app.show_event(event);
            }
            if screen == "toast-app" {
                app.show_event(ShellEvent::Foreground { app: AppId::Waze });
            }
            if screen == "unsure" {
                app.show_event(ShellEvent::Settings(SettingsSnapshot {
                    online: Some(false),
                    clock_unsure: true,
                    ..SettingsSnapshot::default()
                }));
            }
            if screen == "no-signal" {
                // Another phone, so that nothing is left of the first one's signal.
                app.show_event(ShellEvent::Call(CallState::default()));
            }
            if screen == "badge" {
                let ringing = |status| CallState {
                    phone_connected: true,
                    status,
                    ..CallState::default()
                };
                app.show_event(ShellEvent::Call(ringing(CallStatus::Incoming)));
                app.show_event(ShellEvent::Call(ringing(CallStatus::Idle)));
            }
            match screen.as_str() {
                "music-home" | "music-home-phone" => {
                    app.open_music_page(carlink_core::MusicPage::HOME)
                }
                "music-library" => app.open_music_page(carlink_core::MusicPage::LIBRARY),
                "music-liked" => app.open_music_page(carlink_core::MusicPage::LIKED),
                "music-artist" => app.open_music_page("spotify:artist:demo"),
                "music-album" => app.open_music_page("spotify:album:demo"),
                "music-playlist" => app.open_music_page("spotify:playlist:demo"),
                "music-search" => app.open_music_search(),
                _ => {}
            }
        }
        if i == 3 && screen == "no-signal" {
            app.show_event(ShellEvent::Call(CallState {
                phone_connected: true,
                ..CallState::default()
            }));
        }
        if i == 12
            && screen == "call-lost-map"
            && let Some((call, _)) = call(screen)
        {
            app.show_event(ShellEvent::Call(call));
        }
        if i == 12 && screen.starts_with("toast") {
            let words = [
                "No route in Google Maps. Choose a destination",
                "Phone connected",
            ];
            let truck = "Your iPhone refuses calls here. See Settings, iPhone";
            let words = match screen == "toast-truck" {
                true => [truck, ""],
                false => words,
            };
            for text in words
                .into_iter()
                .take(if screen == "toast" { 2 } else { 1 })
            {
                app.show_event(ShellEvent::Toast {
                    level: ToastLevel::Warning,
                    text: text.into(),
                });
            }
        }
        if i == 3 && screen.ends_with("-phone") {
            let now = serde_json::json!({
                "source": "phone", "title": "A Video From The Phone", "artist": "Demo Channel",
                "duration_ms": 215_000, "position_ms": 61_000, "playing": true,
            });
            app.show_event(ShellEvent::NowPlaying {
                now: serde_json::from_value(now).ok(),
            });
        }
        if let Some((place, guidance)) = turn(screen) {
            if i == 2 {
                match place {
                    "spotify" => app.open(Screen::NowPlaying),
                    "call" | "appcall" => app.show_event(ShellEvent::Call(CallState {
                        phone_connected: true,
                        status: CallStatus::Active,
                        name: Some("Alex Demo".into()),
                        audio_in_car: Some(true),
                        ..CallState::default()
                    })),
                    _ => {}
                }
                app.show_event(ShellEvent::Turns {
                    guidance: Some(guidance),
                });
            }
            if i == 5 && screen == "turn-call-home" {
                app.apply(UiAction::Home);
            }
            // The daemon has none for a moment.
            if i + 3 == rest && place.ends_with("gap") {
                app.show_event(ShellEvent::Turns { guidance: None });
            }
        }
        if let Some((state, beside)) = call(screen) {
            if i == 2 && beside {
                app.show_event(ShellEvent::Foreground { app: AppId::Waze });
            }
            if i == 3 {
                // Beside the map it gets out of reach later, with a note.
                let near = screen == "call-lost-map";
                app.show_event(ShellEvent::Call(CallState {
                    link_lost: state.link_lost && !near,
                    phone_connected: state.phone_connected || near,
                    ..state
                }));
            }
            if i == 5 && screen == "call-home" {
                app.apply(UiAction::Home);
            }
            if i == 5 && screen == "call-ring" {
                app.apply(UiAction::Open(Screen::Phone));
            }
            // The third of four round buttons.
            let scale = h as f32 / 882.0;
            let wide = w as f32 / scale - 200.0;
            let keypad = pos2(168.0 + wide / 2.0 + (wide / 4.0).min(300.0) / 2.0, 590.0);
            let keypad = (keypad.to_vec2() * scale).to_pos2();
            let add = keypad + vec2((wide / 4.0).min(300.0) * scale, 0.0);
            let keypad = if screen == "call-add" { add } else { keypad };
            if matches!(screen.as_str(), "call-keypad" | "call-add") && matches!(i, 13 | 14) {
                events.push(Event::PointerMoved(keypad));
                events.push(Event::PointerButton {
                    pos: keypad,
                    button: PointerButton::Primary,
                    pressed: i == 13,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        if setup && i == 2 {
            app.apply(UiAction::PhoneSetup(true));
        }
        if screen == "setup-expired" && i == 5 {
            app.send(ShellCommand::Pairing(PairingCommand::CancelHttpPairing));
        }
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                vec2(w as f32, h as f32),
            )),
            time: Some(now as f64 / 1_000.0),
            events,
            ..RawInput::default()
        };
        let mut full = ctx.run_ui(input, |ui| app.ui(ui, &mut frame));
        let set = std::mem::take(&mut full.textures_delta.set);
        for (id, delta) in set
            .into_iter()
            .flat_map(|(id, all)| all.into_iter().map(move |d| (id, d)))
        {
            let ImageData::Color(image) = &delta.image;
            let [iw, ih] = image.resolution();
            let pixels = image.pixels().iter().map(|c| c.to_array().map(f32::from));
            match delta.pos {
                None => {
                    textures.insert(id, (iw, ih, pixels.collect()));
                }
                Some([x, y]) => {
                    if let Some((tw, _, data)) = textures.get_mut(&id) {
                        for (i, pixel) in pixels.enumerate() {
                            data[(y + i / iw) * *tw + x + i % iw] = pixel;
                        }
                    }
                }
            }
        }
        full.textures_delta.clear();
        shapes = ctx.tessellate(full.shapes, 1.0);
        if film.is_some() && i >= start {
            let out = out.strip_suffix(".ppm").unwrap_or(out);
            write_picture(
                &format!("{out}-{:02}.ppm", i - start),
                &shapes,
                &textures,
                w,
                h,
            )?;
        }
        // The covers are made beside.
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
    if film.is_none() {
        write_picture(out, &shapes, &textures, w, h)?;
    }
    Ok(())
}

fn write_picture(
    out: &str,
    shapes: &[egui::ClippedPrimitive],
    textures: &HashMap<TextureId, Texture>,
    w: usize,
    h: usize,
) -> anyhow::Result<()> {
    let mut picture = vec![[0.0_f32; 3]; w * h];
    if let Some(under) = std::env::var_os("SNAPSHOT_UNDER") {
        let file = std::fs::read(under)?;
        let at = file.len().checked_sub(w * h * 3).context("under: size")?;
        for (pixel, rgb) in picture.iter_mut().zip(file[at..].as_chunks::<3>().0) {
            *pixel = rgb.map(f32::from);
        }
    }
    for clipped in shapes {
        let Primitive::Mesh(mesh) = &clipped.primitive else {
            continue;
        };
        let Some(texture) = textures.get(&mesh.texture_id) else {
            continue;
        };
        for t in mesh.indices.as_chunks::<3>().0 {
            let corner = |i: usize| mesh.vertices[t[i] as usize];
            let corners = [corner(0), corner(1), corner(2)];
            triangle(&mut picture, w, h, clipped.clip_rect, corners, texture);
        }
    }
    let mut file = format!("P6\n{w} {h}\n255\n").into_bytes();
    file.extend(picture.iter().flatten().map(|v| v.clamp(0.0, 255.0) as u8));
    std::fs::write(out, file)?;
    Ok(())
}

/// From where to where an icon is carried on an `arrange-` screen.
fn carry(screen: &str, icon: Pos2, h: f32) -> Option<(Pos2, Pos2)> {
    let place = |slot: usize| {
        let scale = h / sizes::DESIGN_HEIGHT;
        pos2(sizes::bar::CX, sizes::bar::APP_CY[slot]) * scale
    };
    Some(match screen {
        "arrange-bar" => (icon, place(2)),
        "arrange-order" => (place(3), place(1) + vec2(12.0, 20.0)),
        "arrange-off" => (place(1), icon + vec2(0.0, 160.0)),
        _ => return None,
    })
}

/// The letters of the car: medium and bold from one variable font, or the two of a
/// folder that come nearest.
fn inter(path: &std::path::Path) -> std::io::Result<egui::FontDefinitions> {
    let mut fonts = egui::FontDefinitions::default();
    let usual = fonts.families[&egui::FontFamily::Proportional].clone();
    let bold = egui::FontFamily::Name(carlink_shell::theme::BOLD.into());
    for (family, name, weight) in [
        (egui::FontFamily::Proportional, "medium", 500.0),
        (bold, "bold", 700.0),
    ] {
        let data = if path.is_dir() {
            let file = if name == "bold" {
                "SemiBold"
            } else {
                "Regular"
            };
            egui::FontData::from_owned(std::fs::read(path.join(format!("Inter-{file}.otf")))?)
        } else {
            let mut data = egui::FontData::from_owned(std::fs::read(path)?);
            data.tweak.coords = egui::epaint::text::VariationCoords::new([(b"wght", weight)]);
            data
        };
        fonts.font_data.insert(name.to_owned(), Arc::new(data));
        let names = std::iter::once(name.to_owned()).chain(usual.iter().cloned());
        fonts.families.insert(family, names.collect());
    }
    Ok(fonts)
}

/// The pages that `ShellApp::show_page` knows.
/// `toast` (two messages), `toast-app` (one over an app) and `unsure` (no clock, no
/// internet) are made here.
const PAGES: [&str; 62] = [
    "starlink-off",
    "starlink-new",
    "starlink-asking",
    "starlink-trouble",
    "places",
    "places-none",
    "places-off",
    "places-asks",
    "places-one",
    "places-guess",
    "places-name",
    "wifi-typed",
    "wifi-off",
    "wifi-alone",
    "wifi-no-internet",
    "wifi-joined",
    "wifi-network",
    "wifi-moving",
    "wifi-password",
    "wifi-wrong",
    "wifi-joining",
    "wifi-old-password",
    "wifi-old-password-moving",
    "wifi-other",
    "cover",
    "layout-reset",
    "forget-asks",
    "toast",
    "toast-app",
    "toast-truck",
    "unsure",
    "side-bar",
    "iphone",
    "iphone-turned-down",
    "iphone-no-contacts",
    "videos",
    "phone-numbers",
    "bluetooth-switches",
    "apps",
    "apps-asks",
    "apps-route",
    "driving",
    "spotify",
    "vehicle",
    "about",
    "phone-contacts",
    "phone-contacts-alone",
    "phone-contacts-waiting",
    "phone-letters",
    "phone-contact",
    "phone-add",
    "phone-recents",
    "phone-recents-waiting",
    "phone-number",
    "phone-alone",
    "phone-off",
    "phone-no-favourites",
    "phone-no-calls",
    "phone-waiting",
    "phone-keypad",
    "phone-filter",
    "music-results",
];

/// What the daemon says for the cards over the home screen.
fn over_home(screen: &str) -> anyhow::Result<Option<ShellEvent>> {
    Ok(match screen {
        "assistant" => Some(ShellEvent::Assistant(serde_json::from_value(
            serde_json::json!({
                "phase": "speaking",
                "assistant_text": "Starting the route to Lakeside Park. It takes about twelve minutes.",
            }),
        )?)),
        "arrival" => Some(ShellEvent::Arrival {
            destination: Destination::from_coords(
                "Lakeside Park",
                GeoPoint::new(30.26, -97.75),
                DestinationSource::Shortcut,
            ),
            timeout_s: 20,
        }),
        "continue" => Some(ShellEvent::ContinueRoute {
            destination: Destination::from_coords(
                "Lakeside Park",
                GeoPoint::new(30.26, -97.75),
                DestinationSource::Shortcut,
            ),
            timeout_s: 60,
        }),
        _ => None,
    })
}

/// A video that fills the screen, and in picture 8 what comes over it.
fn full_video(app: &mut carlink_shell::app::ShellApp, what: &str, i: u64) -> anyhow::Result<()> {
    let event = match (i, what) {
        (2, _) => {
            app.show_event(ShellEvent::Foreground {
                app: AppId::YouTube,
            });
            ShellEvent::Video(carlink_core::VideoStatus {
                open: true,
                playing: true,
                fullscreen: true,
                ..carlink_core::VideoStatus::default()
            })
        }
        (8, "-call") => ShellEvent::Call(CallState {
            phone_connected: true,
            status: CallStatus::Incoming,
            name: Some("Alex Demo".into()),
            ..CallState::default()
        }),
        (8, "-assistant") => match over_home("assistant")? {
            Some(event) => event,
            None => return Ok(()),
        },
        _ => return Ok(()),
    };
    app.show_event(event);
    Ok(())
}

/// Where the turn of a `turn-` screen is seen, and what the daemon says of it.
fn turn(screen: &str) -> Option<(&str, Guidance)> {
    let (place, word) = screen.strip_prefix("turn-")?.split_once('-')?;
    let word = if word == "home" { "turn" } else { word };
    Some((place, carlink_shell::demo::turn(word)?))
}

/// The call of a `call-` screen, and whether a map is in front beside it.
fn call(screen: &str) -> Option<(CallState, bool)> {
    let party = |name: &str| {
        Some(WaitingCall {
            name: Some(name.into()),
            ..WaitingCall::default()
        })
    };
    let word = screen.strip_prefix("call-")?;
    let status = match word {
        "dialing" | "second" => CallStatus::Dialing,
        "ringing" => CallStatus::Alerting,
        "incoming" | "incoming-map" | "ring" => CallStatus::Incoming,
        "held" => CallStatus::Held,
        "active" | "muted" | "long" | "unknown" | "keypad" | "add" | "home" | "two" | "waiting"
        | "three" | "map" | "waiting-map" | "phone" | "two-phone" | "lost" | "lost-map" => {
            CallStatus::Active
        }
        _ => return None,
    };
    let since = carlink_shell::app::unix_ms().saturating_sub(83_000);
    let connected = matches!(status, CallStatus::Active | CallStatus::Held);
    let call = CallState {
        phone_connected: !word.starts_with("lost"),
        link_lost: word.starts_with("lost"),
        status,
        name: match word {
            "unknown" => None,
            "long" => Some("Dr. Bartholomew Featherstonehaugh von und zu Hohenschwangau".into()),
            _ => Some("Alex Demo".into()),
        },
        muted: word == "muted",
        audio_in_car: (status == CallStatus::Active).then_some(!word.ends_with("phone")),
        active_since_unix_ms: connected.then_some(since),
        held: matches!(word, "two" | "two-phone" | "second" | "three")
            .then(|| party("Sam Sample"))
            .flatten(),
        waiting: match word {
            "three" => party("Kim Example"),
            _ if word.starts_with("waiting") => party("Sam Sample"),
            _ => None,
        },
        can_add: true,
        ..CallState::default()
    };
    Some((call, word.ends_with("map")))
}

fn triangle(
    picture: &mut [[f32; 3]],
    w: usize,
    h: usize,
    clip: Rect,
    v: [Vertex; 3],
    (tw, th, texels): &Texture,
) {
    let [a, b, c] = v.map(|v| v.pos);
    let area = (b - a).x * (c - a).y - (b - a).y * (c - a).x;
    if area.abs() < 1e-6 {
        return;
    }
    let bounds = Rect::from_points(&[a, b, c])
        .intersect(clip)
        .intersect(Rect::from_min_size(
            egui::Pos2::ZERO,
            vec2(w as f32, h as f32),
        ));
    if !bounds.is_positive() {
        return;
    }
    for y in bounds.top() as usize..(bounds.bottom().ceil() as usize).min(h) {
        for x in bounds.left() as usize..(bounds.right().ceil() as usize).min(w) {
            let p = pos2(x as f32 + 0.5, y as f32 + 0.5);
            if !clip.contains(p) {
                continue;
            }
            let side = |a: egui::Pos2, b: egui::Pos2| {
                ((b - a).x * (p - a).y - (b - a).y * (p - a).x) / area
            };
            let k = [side(b, c), side(c, a), side(a, b)];
            // Points on a shared edge belong to the triangle to the right of it, or
            // below it.
            let has = |k: f32, from: egui::Pos2, to: egui::Pos2| {
                let way = (to - from) * area.signum();
                k > 0.0 || (k == 0.0 && (way.y < 0.0 || (way.y == 0.0 && way.x > 0.0)))
            };
            if !(has(k[0], b, c) && has(k[1], c, a) && has(k[2], a, b)) {
                continue;
            }
            let mix = |f: fn(&Vertex) -> f32| k[0] * f(&v[0]) + k[1] * f(&v[1]) + k[2] * f(&v[2]);
            let (u, q) = (mix(|v| v.uv.x), mix(|v| v.uv.y));
            // Between four texels, as the graphics card does it.
            let along = |t: f32, n: usize| {
                let at = (t * n as f32 - 0.5).clamp(0.0, n as f32 - 1.0);
                (at as usize, (at as usize + 1).min(n - 1), at.fract())
            };
            let ((x0, x1, fx), (y0, y1, fy)) = (along(u, *tw), along(q, *th));
            let texel: [f32; 4] = std::array::from_fn(|i| {
                let row =
                    |y: usize| texels[y * tw + x0][i] * (1.0 - fx) + texels[y * tw + x1][i] * fx;
                row(y0) * (1.0 - fy) + row(y1) * fy
            });
            let colour = [
                mix(|v| f32::from(v.color.r())),
                mix(|v| f32::from(v.color.g())),
                mix(|v| f32::from(v.color.b())),
                mix(|v| f32::from(v.color.a())),
            ];
            let alpha = colour[3] * texel[3] / 65_025.0;
            let pixel = &mut picture[y * w + x];
            for i in 0..3 {
                pixel[i] = pixel[i] * (1.0 - alpha) + colour[i] * texel[i] / 255.0;
            }
        }
    }
}
