//! Cover pictures: asked for when a screen wants to draw one, unpacked on a thread
//! of their own, and kept while there is room.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};

use base64::Engine as _;
use egui::{Color32, ColorImage, Context, CornerRadius, Rect, TextureHandle, TextureOptions};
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
/// Edge of the small copy that the ground is taken from, px.
const SMALL_EDGE: u32 = 48;
/// Most light of the ground, as a luminance: also the paler second line has a
/// contrast of 4.5 on it.
const GROUND_LIGHT: f64 = 0.08;

/// A picture that is ready to draw.
#[derive(Clone)]
pub struct Cover {
    /// The picture.
    pub sharp: TextureHandle,
    /// One dark colour of it, for the ground behind text.
    pub ground: Color32,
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
    images: Option<(ColorImage, Color32)>,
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

    /// The picture at `url` was asked for and may still come.
    pub fn waiting(&self, url: &str) -> bool {
        let entry = self.entries.get(url);
        entry.is_some_and(|e| matches!(e.slot, Slot::Wanted | Slot::Asked(_)))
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
                Some((sharp, ground)) => Slot::Ready(Cover {
                    sharp: ctx.load_texture("cover", sharp, TextureOptions::LINEAR),
                    ground,
                }),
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

/// The picture in a size to keep, and its ground.
fn unpack(bytes: &[u8]) -> Option<(ColorImage, Color32)> {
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
    let small = imageops::resize(&picture, SMALL_EDGE, SMALL_EDGE, FilterType::Triangle);
    Some((to_egui(&picture), ground_of(&small)))
}

/// The colour of a cover, dark enough for text. Its vivid parts count more than its
/// greys, which would turn every mixture into mud.
fn ground_of(small: &RgbImage) -> Color32 {
    let (mut sum, mut all) = ([0.0_f32; 3], 0.0_f32);
    for pixel in small.pixels() {
        let rgb = pixel.0.map(f32::from);
        let most = rgb.into_iter().fold(0.0, f32::max);
        let least = rgb.into_iter().fold(255.0, f32::min);
        let weight = 4.0 + (most - least);
        for (sum, c) in sum.iter_mut().zip(rgb) {
            *sum += c * weight;
        }
        all += weight;
    }
    let mean = sum.map(|c| c / all.max(1.0));
    let dimmed = |by: f32| {
        let [r, g, b] = mean.map(|c| (c * by) as u8);
        Color32::from_rgb(r, g, b)
    };
    let mut dim = 1.0;
    while crate::theme::luminance(dimmed(dim)) > GROUND_LIGHT {
        dim *= 0.97;
    }
    dimmed(dim)
}

fn to_egui(picture: &RgbImage) -> ColorImage {
    let size = [picture.width() as usize, picture.height() as usize];
    ColorImage::from_rgb(size, picture.as_raw())
}

/// The part of a picture that fills a space of the shape `aspect` (width over
/// height).
pub fn crop(texture: &TextureHandle, aspect: f32) -> Rect {
    let size = texture.resolution_vec2();
    let own = size.x / size.y.max(1.0);
    let part = if own > aspect {
        egui::vec2(aspect / own, 1.0)
    } else {
        egui::vec2(1.0, own / aspect.max(0.01))
    };
    Rect::from_center_size(egui::pos2(0.5, 0.5), part)
}

/// Paints `texture` into `rect` with round corners.
pub fn paint(painter: &egui::Painter, texture: &TextureHandle, rect: Rect, radius: f32) {
    let aspect = rect.width() / rect.height().max(1.0);
    let uv = crop(texture, aspect);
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
        assert!(covers.waiting("a"));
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
        let square = crop(&cover.sharp, 1.0);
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
        assert!(!covers.waiting("a") && !covers.waiting("other"));
        assert_eq!(covers.due(RETRY_MS + 2), ["a"]);
    }

    #[test]
    fn text_stands_out_on_the_ground_of_every_cover() {
        use crate::theme::{contrast, luminance};
        let second_line = Color32::from_rgb(0xC8, 0xCA, 0xCE);
        for colour in [
            [255; 3],
            [230, 20, 30],
            [250, 230, 20],
            [40, 90, 250],
            [0; 3],
        ] {
            let (_, ground) = unpack(&png(300, 300, colour)).expect("a picture");
            assert!(luminance(ground) <= 0.08, "{ground:?}");
            assert!(contrast(Color32::WHITE, ground) >= 7.0, "{ground:?}");
            assert!(contrast(second_line, ground) >= 4.5, "{ground:?}");
        }
        // A colour stays one, also when most of the cover is white.
        let picture = RgbImage::from_fn(60, 60, |x, _| {
            image::Rgb(if x < 15 { [230, 20, 30] } else { [250; 3] })
        });
        let red = ground_of(&picture);
        assert!(red.r() > red.g() * 2 && red.r() > 60, "{red:?}");
        assert!(unpack(b"not a picture").is_none());
    }
}
