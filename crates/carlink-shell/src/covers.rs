//! Cover pictures: asked for when a screen wants to draw one, unpacked on a thread
//! of their own, and kept while there is room.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};

use base64::Engine as _;
use egui::{Color32, ColorImage, Context, CornerRadius, Rect, TextureHandle, TextureOptions, Vec2};
use image::imageops::{self, FilterType};
use image::{ImageReader, Limits, RgbImage};

/// Requests on their way at one time.
const IN_FLIGHT: usize = 6;
/// Longest wait for an answer, ms.
const ANSWER_MS: u64 = 15_000;
/// A picture that could not be had is asked for again after this time, ms.
const RETRY_MS: u64 = 60_000;
/// Pictures kept. Each takes up to 1.6 MB.
const KEPT: usize = 90;
/// Longest edge of a kept picture, px.
const EDGE: u32 = 640;
/// Largest picture that is unpacked, px per edge.
const LARGEST: u32 = 3_000;
/// Edge of the soft copy that fills the background, px.
const SOFT_EDGE: u32 = 48;
/// The brightest spot of the soft copy, so that white text stands out on it.
const SOFT_PEAK: f32 = 74.0;

/// A picture that is ready to draw.
#[derive(Clone)]
pub struct Cover {
    /// The picture.
    pub sharp: TextureHandle,
    /// The same, blurred and dark.
    pub soft: TextureHandle,
    /// Its strongest colour, dark enough for white text.
    pub tint: Color32,
}

impl std::fmt::Debug for Cover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let edges = self.sharp.resolution();
        f.debug_struct("Cover").field("sharp", &edges).finish()
    }
}

enum Slot {
    Wanted,
    Asked(u64),
    Failed(u64),
    Ready(Cover),
}

struct Entry {
    slot: Slot,
    used_ms: u64,
}

struct Unpacked {
    url: String,
    images: Option<(ColorImage, ColorImage, Color32)>,
}

/// The pictures by address.
pub struct Covers {
    entries: HashMap<String, Entry>,
    done: (Sender<Unpacked>, Receiver<Unpacked>),
}

impl Default for Covers {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            done: channel(),
        }
    }
}

impl std::fmt::Debug for Covers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Covers")
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl Covers {
    /// The picture at `url`, or `None` while it is not there. Asking for it is what
    /// gets it loaded.
    pub fn get(&mut self, url: &str, now_ms: u64) -> Option<Cover> {
        if url.is_empty() {
            return None;
        }
        let entry = self.entries.entry(url.to_owned()).or_insert(Entry {
            slot: Slot::Wanted,
            used_ms: now_ms,
        });
        entry.used_ms = now_ms;
        match &entry.slot {
            Slot::Ready(cover) => Some(cover.clone()),
            _ => None,
        }
    }

    /// The addresses to ask the daemon for now.
    pub fn due(&mut self, now_ms: u64) -> Vec<String> {
        let mut asked = 0;
        for entry in self.entries.values_mut() {
            match entry.slot {
                Slot::Asked(since) if now_ms.saturating_sub(since) > ANSWER_MS => {
                    entry.slot = Slot::Failed(now_ms);
                }
                Slot::Asked(_) => asked += 1,
                Slot::Failed(since) if now_ms.saturating_sub(since) > RETRY_MS => {
                    entry.slot = Slot::Wanted;
                }
                _ => {}
            }
        }
        // What was drawn last comes first; what is no longer on screen can wait.
        let mut wanted: Vec<(&String, &mut Entry)> = self
            .entries
            .iter_mut()
            .filter(|(_, e)| matches!(e.slot, Slot::Wanted))
            .collect();
        wanted.sort_by_key(|(_, e)| std::cmp::Reverse(e.used_ms));
        wanted
            .into_iter()
            .take(IN_FLIGHT.saturating_sub(asked))
            .map(|(url, entry)| {
                entry.slot = Slot::Asked(now_ms);
                url.clone()
            })
            .collect()
    }

    /// Takes the daemon's answer: the file in base64, or `None`.
    pub fn answer(&mut self, url: String, data: Option<String>, now_ms: u64) {
        let Some(entry) = self.entries.get_mut(&url) else {
            return;
        };
        let Some(data) = data else {
            entry.slot = Slot::Failed(now_ms);
            return;
        };
        let done = self.done.0.clone();
        let spawned = std::thread::Builder::new()
            .name("cover".into())
            .spawn(move || {
                let images = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .ok()
                    .and_then(|bytes| unpack(&bytes));
                let _ = done.send(Unpacked { url, images });
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "no thread for a cover");
        }
    }

    /// Forgets what was asked of a daemon that is gone.
    pub fn ask_again(&mut self) {
        for entry in self.entries.values_mut() {
            if !matches!(entry.slot, Slot::Ready(_)) {
                entry.slot = Slot::Wanted;
            }
        }
    }

    /// Hands unpacked pictures to the graphics card and drops the oldest ones.
    pub fn receive(&mut self, ctx: &Context, now_ms: u64) {
        while let Ok(Unpacked { url, images }) = self.done.1.try_recv() {
            let Some(entry) = self.entries.get_mut(&url) else {
                continue;
            };
            entry.slot = match images {
                Some((sharp, soft, tint)) => {
                    let load = |image| ctx.load_texture("cover", image, TextureOptions::LINEAR);
                    Slot::Ready(Cover {
                        sharp: load(sharp),
                        soft: load(soft),
                        tint,
                    })
                }
                None => Slot::Failed(now_ms),
            };
        }
        if self.entries.len() > KEPT {
            let mut ages: Vec<u64> = self.entries.values().map(|e| e.used_ms).collect();
            ages.sort_unstable();
            let oldest = ages[ages.len() - KEPT];
            self.entries.retain(|_, e| e.used_ms >= oldest);
        }
    }
}

/// The picture in a size to keep, and its soft copy.
fn unpack(bytes: &[u8]) -> Option<(ColorImage, ColorImage, Color32)> {
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(LARGEST);
    limits.max_image_height = Some(LARGEST);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let mut picture = reader.decode().ok()?.into_rgb8();
    if picture.width() == 0 || picture.height() == 0 {
        return None;
    }
    let longest = picture.width().max(picture.height());
    if longest > EDGE {
        let edge = |n: u32| (n * EDGE / longest).max(1);
        let (w, h) = (edge(picture.width()), edge(picture.height()));
        picture = imageops::resize(&picture, w, h, FilterType::Triangle);
    }
    let small = imageops::resize(&picture, SOFT_EDGE, SOFT_EDGE, FilterType::Triangle);
    let tint = strongest(&small);
    let mut soft = imageops::blur(&small, 4.5);
    let luma = |p: &image::Rgb<u8>| {
        0.299 * f32::from(p[0]) + 0.587 * f32::from(p[1]) + 0.114 * f32::from(p[2])
    };
    let peak = soft.pixels().map(luma).fold(1.0, f32::max);
    let dim = (SOFT_PEAK / peak).min(0.6);
    for pixel in soft.pixels_mut() {
        let grey = luma(pixel);
        for channel in &mut pixel.0 {
            // Blurring greys colours out; this brings them back.
            let vivid = grey + (f32::from(*channel) - grey) * 1.35;
            *channel = (vivid * dim).clamp(0.0, 255.0) as u8;
        }
    }
    Some((to_egui(&picture), to_egui(&soft), tint))
}

/// The colour that most of the vivid part of a picture has.
fn strongest(small: &RgbImage) -> Color32 {
    const HUES: usize = 12;
    let mut bins = [[0.0_f32; 4]; HUES];
    let mut all = [0.0_f32; 3];
    for pixel in small.pixels() {
        let c = pixel.0.map(|v| f32::from(v) / 255.0);
        for i in 0..3 {
            all[i] += c[i];
        }
        let hsva = egui::ecolor::Hsva::from_rgb(c);
        // Vivid pixels count, near-black and near-white ones hardly do.
        let weight = hsva.s * hsva.s * hsva.v;
        let bin = &mut bins[((hsva.h * HUES as f32) as usize).min(HUES - 1)];
        for i in 0..3 {
            bin[i] += c[i] * weight;
        }
        bin[3] += weight;
    }
    let count = (small.width() * small.height()).max(1) as f32;
    let best = bins.into_iter().max_by(|a, b| a[3].total_cmp(&b[3]));
    let mut rgb = match best {
        Some([r, g, b, weight]) if weight / count > 0.02 => [r / weight, g / weight, b / weight],
        _ => all.map(|v| v / count),
    };
    // White text needs a dark ground, and black would be no colour.
    let peak = rgb.iter().copied().fold(0.01, f32::max);
    if peak < 0.3 {
        rgb = rgb.map(|v| v * 0.3 / peak);
    }
    let to_colour = |rgb: [f32; 3]| {
        let [r, g, b] = rgb.map(|v| (v * 255.0).clamp(0.0, 255.0) as u8);
        Color32::from_rgb(r, g, b)
    };
    let mut tint = to_colour(rgb);
    while crate::theme::contrast(Color32::WHITE, tint) < 5.2 {
        rgb = rgb.map(|v| v * 0.94);
        tint = to_colour(rgb);
    }
    tint
}

fn to_egui(picture: &RgbImage) -> ColorImage {
    let size = [picture.width() as usize, picture.height() as usize];
    ColorImage::from_rgb(size, picture.as_raw())
}

/// The part of a picture that fills a space of the shape `aspect` (width over
/// height), enlarged `zoom` times (1 or more) and moved by `shift` (-1 to 1) of what
/// is left over.
pub fn crop(texture: &TextureHandle, aspect: f32, zoom: f32, shift: Vec2) -> Rect {
    let size = texture.resolution_vec2();
    let own = size.x / size.y.max(1.0);
    let part = if own > aspect {
        egui::vec2(aspect / own, 1.0)
    } else {
        egui::vec2(1.0, own / aspect.max(0.01))
    } / zoom.max(1.0);
    let free = (Vec2::splat(1.0) - part) / 2.0;
    Rect::from_center_size(egui::pos2(0.5, 0.5) + free * shift, part)
}

/// Paints `texture` into `rect` with round corners.
pub fn paint(painter: &egui::Painter, texture: &TextureHandle, rect: Rect, radius: f32) {
    let aspect = rect.width() / rect.height().max(1.0);
    let uv = crop(texture, aspect, 1.0, Vec2::ZERO);
    let corner = CornerRadius::same(radius.clamp(0.0, 255.0) as u8);
    painter.add(
        egui::epaint::RectShape::filled(rect, corner, Color32::WHITE)
            .with_texture(texture.id(), uv),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, colour: [u8; 3]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        RgbImage::from_pixel(w, h, image::Rgb(colour))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .expect("png");
        bytes.into_inner()
    }

    #[test]
    fn a_picture_is_asked_for_once_and_then_there() {
        let ctx = Context::default();
        let mut covers = Covers::default();
        assert!(covers.get("a", 1).is_none());
        assert_eq!(covers.due(1), ["a"]);
        assert!(covers.due(2).is_empty(), "it is on its way");
        let data = base64::engine::general_purpose::STANDARD.encode(png(80, 40, [255; 3]));
        covers.answer("a".into(), Some(data), 3);
        for _ in 0..200 {
            covers.receive(&ctx, 4);
            if covers.get("a", 4).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let cover = covers.get("a", 5).expect("ready");
        assert_eq!(cover.sharp.resolution(), [80, 40]);
        let square = crop(&cover.sharp, 1.0, 1.0, Vec2::ZERO);
        assert!((square.width() - 0.5).abs() < 0.01 && square.height() > 0.99);
        // Whatever is in the context must be gone before it is dropped.
        ctx.tex_manager().write().take_delta().clear();
    }

    #[test]
    fn what_fails_is_tried_again_later_and_few_are_asked_at_once() {
        let mut covers = Covers::default();
        for i in 0..20 {
            covers.get(&format!("u{i}"), 1);
        }
        assert_eq!(covers.due(1).len(), IN_FLIGHT);
        assert!(covers.due(1).is_empty());

        let mut covers = Covers::default();
        covers.get("a", 1);
        covers.due(1);
        covers.answer("a".into(), None, 1);
        assert!(covers.due(2).is_empty());
        assert_eq!(covers.due(RETRY_MS + 2), ["a"]);
    }

    #[test]
    fn a_white_cover_leaves_a_dark_background() {
        let (_, soft, tint) = unpack(&png(300, 300, [255; 3])).expect("a picture");
        assert!(crate::theme::contrast(Color32::WHITE, tint) >= 5.0);
        let (_, _, red) = unpack(&png(30, 30, [230, 20, 30])).expect("a picture");
        assert!(red.r() > 100 && red.g() < 40, "{red:?}");
        assert!(soft.pixels().iter().all(|c| c.r() < 80));
        assert!(unpack(b"not a picture").is_none());
    }
}
