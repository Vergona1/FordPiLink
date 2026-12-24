//! Pixel conversion to 8-bit 4:2:0 (I420) and PCM channel remixing. Pure and
//! allocation-free after warm-up: [`I420Buffer`] is reused for every frame.
//!
//! The colour matrix is BT.709 with limited range (spec 03 section 8.4). The encoder
//! receives I420 only (spec 05 section 3.4: never hand RGB to x264).

use std::borrow::Cow;

use carlink_core::media::{PixelFormat, VideoFrame};

use crate::error::MediaError;

/// One reusable I420 picture: Y plane, then U, then V, tightly packed.
#[derive(Debug, Default)]
pub struct I420Buffer {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl I420Buffer {
    /// An empty buffer; [`I420Buffer::resize`] sizes it.
    pub const fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            data: Vec::new(),
        }
    }

    /// Sizes the buffer for `width` x `height`. Both must be non-zero and even. The
    /// allocation is kept when the size shrinks or stays the same.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), MediaError> {
        check_even(width, height)?;
        let len = i420_len(width, height);
        self.width = width;
        self.height = height;
        self.data.resize(len, 0);
        Ok(())
    }

    /// Width in pixels.
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// The pixels as a borrowed I420 frame with stride equal to the width.
    pub fn as_frame(&self, pts_us: u64) -> Result<VideoFrame<'_>, MediaError> {
        VideoFrame::new(
            PixelFormat::I420,
            self.width,
            self.height,
            self.width as usize,
            &self.data,
            pts_us,
        )
        .map_err(|e| MediaError::InvalidFrame(e.to_string()))
    }

    /// Copies `part` into this picture with its corner at `x`, `y` (even), the rest black.
    pub fn place(
        &mut self,
        part: &Self,
        (x, y): (u32, u32),
        (width, height): (u32, u32),
    ) -> Result<(), MediaError> {
        check_even(x + part.width, y + part.height)?;
        if x + part.width > width || y + part.height > height {
            return Err(MediaError::InvalidFrame(format!(
                "a {}x{} part at {x},{y} does not fit a {width}x{height} picture",
                part.width, part.height
            )));
        }
        self.resize(width, height)?;
        self.fill_black();
        let (mut from, mut to) = (0, 0);
        for half in [1, 2, 2] {
            let size = |v: u32| (v / half) as usize;
            for row in 0..size(part.height) {
                let source = from + row * size(part.width);
                let target = to + (size(y) + row) * size(width) + size(x);
                self.data[target..target + size(part.width)]
                    .copy_from_slice(&part.data[source..source + size(part.width)]);
            }
            from += size(part.width) * size(part.height);
            to += size(width) * size(height);
        }
        Ok(())
    }

    /// The raw bytes (Y, U, V planes).
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    /// Limited-range black.
    fn fill_black(&mut self) {
        let (y, u, v) = self.planes_mut();
        y.fill(16);
        u.fill(128);
        v.fill(128);
    }

    fn planes_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let w = self.width as usize;
        let h = self.height as usize;
        let (y, rest) = self.data.split_at_mut(w * h);
        let (u, v) = rest.split_at_mut(w / 2 * (h / 2));
        (y, u, v)
    }
}

/// Bytes of an I420 picture of the given size.
pub const fn i420_len(width: u32, height: u32) -> usize {
    let w = width as usize;
    let h = height as usize;
    w * h + 2 * (w / 2) * (h / 2)
}

fn check_even(width: u32, height: u32) -> Result<(), MediaError> {
    if width == 0 || height == 0 {
        return Err(MediaError::InvalidFrame("zero-sized picture".into()));
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(MediaError::InvalidFrame(format!(
            "{width}x{height} has an odd dimension; 4:2:0 needs even sizes"
        )));
    }
    Ok(())
}

/// Byte offsets of the colour channels inside a packed 32-bit pixel.
#[derive(Clone, Copy)]
struct RgbOrder {
    r: usize,
    g: usize,
    b: usize,
}

const fn packed_order(format: PixelFormat) -> Option<RgbOrder> {
    match format {
        PixelFormat::Xrgb8888 | PixelFormat::Argb8888 => Some(RgbOrder { r: 2, g: 1, b: 0 }),
        PixelFormat::Xbgr8888 | PixelFormat::Abgr8888 => Some(RgbOrder { r: 0, g: 1, b: 2 }),
        PixelFormat::Nv12 | PixelFormat::I420 => None,
    }
}

/// BT.709 limited-range luma of one RGB triple.
#[inline]
const fn luma(r: i32, g: i32, b: i32) -> u8 {
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8
}

/// BT.709 limited-range chroma of an averaged RGB triple: `(Cb, Cr)`.
#[inline]
fn chroma(r: i32, g: i32, b: i32) -> (u8, u8) {
    let cb = ((-26 * r - 87 * g + 113 * b + 128) >> 8) + 128;
    let cr = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
    (cb.clamp(16, 240) as u8, cr.clamp(16, 240) as u8)
}

/// Converts any supported layout to I420 in `out`. The output keeps the frame's size.
///
/// `flip` marks a y-inverted source (the screencopy `y_invert` flag): row 0 of the output
/// is the last row of the source. It is supported for packed RGB, which is what the
/// compositor produces; planar input with `flip` is refused rather than converted wrongly.
pub fn to_i420(frame: &VideoFrame<'_>, flip: bool, out: &mut I420Buffer) -> Result<(), MediaError> {
    to_i420_padded(frame, flip, frame.width, frame.height, out)
}

/// Like [`to_i420`], into a picture of `width` x `height`: the frame goes to the top-left
/// corner and the rest is black. The frame must not be larger than the picture.
pub fn to_i420_padded(
    frame: &VideoFrame<'_>,
    flip: bool,
    width: u32,
    height: u32,
    out: &mut I420Buffer,
) -> Result<(), MediaError> {
    check_even(frame.width, frame.height)?;
    if frame.width > width || frame.height > height {
        return Err(MediaError::InvalidFrame(format!(
            "a {}x{} frame does not fit a {width}x{height} picture",
            frame.width, frame.height
        )));
    }
    out.resize(width, height)?;
    if (frame.width, frame.height) != (width, height) {
        out.fill_black();
    }
    match frame.format {
        PixelFormat::I420 if flip => Err(flip_unsupported("I420")),
        PixelFormat::Nv12 if flip => Err(flip_unsupported("NV12")),
        PixelFormat::I420 => {
            copy_i420(frame, out);
            Ok(())
        }
        PixelFormat::Nv12 => {
            convert_nv12(frame, out);
            Ok(())
        }
        packed => {
            let order = packed_order(packed).ok_or_else(|| {
                MediaError::InvalidFrame("no converter for this pixel format".into())
            })?;
            convert_packed(frame, order, flip, out);
            Ok(())
        }
    }
}

fn flip_unsupported(format: &'static str) -> MediaError {
    MediaError::InvalidFrame(format!("y-inverted {format} frames are not supported"))
}

/// Converts a packed 32-bit RGB frame (XRGB, ARGB, XBGR or ABGR) to I420.
pub fn xrgb_to_i420(frame: &VideoFrame<'_>, out: &mut I420Buffer) -> Result<(), MediaError> {
    if !frame.format.is_packed_rgb() {
        return Err(MediaError::InvalidFrame(format!(
            "{:?} is not a packed RGB format",
            frame.format
        )));
    }
    to_i420(frame, false, out)
}

/// Sums the channels of one 4-byte pixel, in the order given by `order`.
#[inline]
fn rgb_of(px: &[u8], order: RgbOrder) -> (i32, i32, i32) {
    (
        i32::from(px[order.r]),
        i32::from(px[order.g]),
        i32::from(px[order.b]),
    )
}

/// Converts packed RGB. Each 2x2 block becomes four luma samples and one chroma pair; the
/// slices are taken once per row pair so the inner loop has no bounds checks.
fn convert_packed(frame: &VideoFrame<'_>, order: RgbOrder, flip: bool, out: &mut I420Buffer) {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w / 2;
    let row_bytes = w * 4;
    let out_w = out.width as usize;
    let out_cw = out_w / 2;
    let (y_plane, u_plane, v_plane) = out.planes_mut();
    let source_row = |y: usize| if flip { h - 1 - y } else { y };
    for row_pair in 0..h / 2 {
        let (Some(top), Some(bottom)) = (
            frame.row(source_row(row_pair * 2) as u32),
            frame.row(source_row(row_pair * 2 + 1) as u32),
        ) else {
            continue;
        };
        let (Some(top), Some(bottom)) = (top.get(..row_bytes), bottom.get(..row_bytes)) else {
            continue;
        };
        let luma_pair = &mut y_plane[row_pair * 2 * out_w..(row_pair * 2 + 2) * out_w];
        let (luma_top, luma_bottom) = luma_pair.split_at_mut(out_w);
        let chroma_start = row_pair * out_cw;
        let u_row = &mut u_plane[chroma_start..chroma_start + cw];
        let v_row = &mut v_plane[chroma_start..chroma_start + cw];

        let blocks = top
            .as_chunks::<8>()
            .0
            .iter()
            .zip(bottom.as_chunks::<8>().0.iter())
            .zip(
                luma_top
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(luma_bottom.as_chunks_mut::<2>().0.iter_mut()),
            )
            .zip(u_row.iter_mut().zip(v_row.iter_mut()));
        for (((tp, bp), (yt, yb)), (u, v)) in blocks {
            let (ra, ga, ba) = rgb_of(&tp[..4], order);
            let (rb, gb, bb) = rgb_of(&tp[4..], order);
            let (rc, gc, bc) = rgb_of(&bp[..4], order);
            let (rd, gd, bd) = rgb_of(&bp[4..], order);
            yt[0] = luma(ra, ga, ba);
            yt[1] = luma(rb, gb, bb);
            yb[0] = luma(rc, gc, bc);
            yb[1] = luma(rd, gd, bd);
            let (cb, cr) = chroma(
                (ra + rb + rc + rd + 2) / 4,
                (ga + gb + gc + gd + 2) / 4,
                (ba + bb + bc + bd + 2) / 4,
            );
            *u = cb;
            *v = cr;
        }
    }
}

fn copy_i420(frame: &VideoFrame<'_>, out: &mut I420Buffer) {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w / 2;
    let ch = h / 2;
    let cs = frame.stride.div_ceil(2);
    let out_w = out.width as usize;
    let out_cw = out_w / 2;
    let (y_plane, u_plane, v_plane) = out.planes_mut();
    for y in 0..h {
        let at = y * out_w;
        if let (Some(src), Some(dst)) = (frame.row(y as u32), y_plane.get_mut(at..at + w)) {
            dst.copy_from_slice(src);
        }
    }
    let u_base = frame.stride * h;
    let v_base = u_base + cs * ch;
    for y in 0..ch {
        copy_chroma_row(
            frame.data,
            u_base + y * cs,
            cw,
            &mut u_plane[y * out_cw..y * out_cw + cw],
        );
        copy_chroma_row(
            frame.data,
            v_base + y * cs,
            cw,
            &mut v_plane[y * out_cw..y * out_cw + cw],
        );
    }
}

fn convert_nv12(frame: &VideoFrame<'_>, out: &mut I420Buffer) {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w / 2;
    let ch = h / 2;
    let out_w = out.width as usize;
    let out_cw = out_w / 2;
    let (y_plane, u_plane, v_plane) = out.planes_mut();
    for y in 0..h {
        let at = y * out_w;
        if let (Some(src), Some(dst)) = (frame.row(y as u32), y_plane.get_mut(at..at + w)) {
            dst.copy_from_slice(src);
        }
    }
    let uv_base = frame.stride * h;
    for y in 0..ch {
        let row_start = uv_base + y * frame.stride;
        let Some(row) = frame.data.get(row_start..row_start + 2 * cw) else {
            continue;
        };
        for x in 0..cw {
            u_plane[y * out_cw + x] = row[2 * x];
            v_plane[y * out_cw + x] = row[2 * x + 1];
        }
    }
}

fn copy_chroma_row(data: &[u8], start: usize, len: usize, dst: &mut [u8]) {
    if let Some(src) = data.get(start..start + len) {
        dst.copy_from_slice(src);
    }
}

/// Converts interleaved PCM between mono and stereo (or leaves it unchanged).
/// Stereo to mono averages the two channels; mono to stereo duplicates the sample.
pub fn remix(samples: &[i16], from: u8, to: u8) -> Cow<'_, [i16]> {
    match (from, to) {
        (1, 2) => {
            let mut out = Vec::with_capacity(samples.len() * 2);
            for &s in samples {
                out.push(s);
                out.push(s);
            }
            Cow::Owned(out)
        }
        (2, 1) => Cow::Owned(
            samples
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| ((i32::from(p[0]) + i32::from(p[1])) / 2) as i16)
                .collect(),
        ),
        _ => Cow::Borrowed(samples),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(format: PixelFormat, w: u32, h: u32, stride: usize, data: &[u8]) -> VideoFrame<'_> {
        VideoFrame::new(format, w, h, stride, data, 0).unwrap()
    }

    fn y_at(buf: &I420Buffer, x: usize, y: usize) -> u8 {
        buf.bytes()[y * buf.width() as usize + x]
    }

    #[test]
    fn a_part_lands_at_its_corner_and_the_rest_is_black() {
        let mut part = I420Buffer::new();
        part.resize(2, 2).unwrap();
        part.data.copy_from_slice(&[200, 201, 202, 203, 90, 91]);
        let mut whole = I420Buffer::new();
        whole.place(&part, (2, 0), (4, 4)).unwrap();
        let luma = [
            16, 16, 200, 201, 16, 16, 202, 203, 16, 16, 16, 16, 16, 16, 16, 16,
        ];
        assert_eq!(whole.data[..16], luma);
        assert_eq!(whole.data[16..], [128, 90, 128, 128, 128, 91, 128, 128]);
        assert!(whole.place(&part, (4, 0), (4, 4)).is_err());
    }

    #[test]
    fn a_small_frame_is_padded_with_black_in_every_layout() {
        for (format, stride, data) in [
            (PixelFormat::Xrgb8888, 8, vec![255u8; 16]),
            (PixelFormat::I420, 2, vec![235, 235, 235, 235, 128, 128]),
            (PixelFormat::Nv12, 2, vec![235, 235, 235, 235, 128, 128]),
        ] {
            let mut out = I420Buffer::new();
            // Old content must not shine through the padding.
            out.resize(4, 4).unwrap();
            out.data.fill(200);
            to_i420_padded(&frame(format, 2, 2, stride, &data), false, 4, 4, &mut out).unwrap();
            assert_eq!((out.width(), out.height()), (4, 4));
            assert_eq!(out.bytes()[..4], [235, 235, 16, 16], "{format:?}");
            assert_eq!(out.bytes()[4..8], [235, 235, 16, 16], "{format:?}");
            assert_eq!(out.bytes()[8..16], [16; 8], "{format:?}");
            assert_eq!(out.bytes()[16..], [128; 8], "{format:?}");
        }
        let big = vec![0u8; 4 * 4 * 4];
        let big = frame(PixelFormat::Xrgb8888, 4, 4, 16, &big);
        assert!(to_i420_padded(&big, false, 2, 4, &mut I420Buffer::new()).is_err());
    }

    #[test]
    fn white_and_black_map_to_limited_range() {
        let white = vec![255u8; 4 * 4 * 4];
        let mut out = I420Buffer::new();
        xrgb_to_i420(&frame(PixelFormat::Xrgb8888, 4, 4, 16, &white), &mut out).unwrap();
        assert_eq!(y_at(&out, 0, 0), 235);
        let cb_start = 16;
        assert_eq!(out.bytes()[cb_start], 128);
        assert_eq!(out.bytes()[cb_start + 4], 128);

        let black = vec![0u8; 4 * 4 * 4];
        xrgb_to_i420(&frame(PixelFormat::Xrgb8888, 4, 4, 16, &black), &mut out).unwrap();
        assert_eq!(y_at(&out, 3, 3), 16);
        assert_eq!(out.bytes()[cb_start], 128);
    }

    #[test]
    fn pure_red_has_expected_luma_and_chroma() {
        // XRGB bytes are B, G, R, X: red is [0, 0, 255, 0].
        let red: Vec<u8> = [0u8, 0, 255, 0].repeat(4);
        let mut out = I420Buffer::new();
        xrgb_to_i420(&frame(PixelFormat::Xrgb8888, 2, 2, 8, &red), &mut out).unwrap();
        let y = y_at(&out, 0, 0);
        assert!((62..=64).contains(&y), "luma {y}");
        let cb = out.bytes()[4];
        let cr = out.bytes()[5];
        assert!(cb < 128, "red has negative Cb, got {cb}");
        assert!(cr > 200, "red has high Cr, got {cr}");
    }

    #[test]
    fn channel_orders_agree() {
        // The same colour, stored as XRGB and as XBGR, must convert identically.
        let xrgb: Vec<u8> = [30u8, 200, 90, 0].repeat(16); // B=30 G=200 R=90
        let xbgr: Vec<u8> = [90u8, 200, 30, 0].repeat(16); // R=90 G=200 B=30
        let mut a = I420Buffer::new();
        let mut b = I420Buffer::new();
        xrgb_to_i420(&frame(PixelFormat::Xrgb8888, 4, 4, 16, &xrgb), &mut a).unwrap();
        xrgb_to_i420(&frame(PixelFormat::Xbgr8888, 4, 4, 16, &xbgr), &mut b).unwrap();
        assert_eq!(a.bytes(), b.bytes());
    }

    #[test]
    fn padded_stride_is_honoured() {
        // 2x2 picture, stride 16 bytes (8 bytes of pixels, 8 bytes of padding per row).
        // Row 0 is white, row 1 is black; the padding must not leak into the picture.
        let mut data = vec![0x80u8; 16 * 2];
        data[..8].fill(255);
        data[16..24].fill(0);
        let mut out = I420Buffer::new();
        xrgb_to_i420(&frame(PixelFormat::Xrgb8888, 2, 2, 16, &data), &mut out).unwrap();
        assert_eq!(y_at(&out, 0, 0), 235);
        assert_eq!(y_at(&out, 0, 1), 16);
    }

    #[test]
    fn y_inverted_source_is_read_bottom_up() {
        // Source row 0 is white, row 1 is black. Flipped, output row 0 is black.
        let mut data = vec![0u8; 8 * 2];
        data[..8].fill(255);
        let mut normal = I420Buffer::new();
        let mut flipped = I420Buffer::new();
        to_i420(
            &frame(PixelFormat::Xrgb8888, 2, 2, 8, &data),
            false,
            &mut normal,
        )
        .unwrap();
        to_i420(
            &frame(PixelFormat::Xrgb8888, 2, 2, 8, &data),
            true,
            &mut flipped,
        )
        .unwrap();
        assert_eq!(y_at(&normal, 0, 0), 235);
        assert_eq!(y_at(&flipped, 0, 0), 16);
        assert_eq!(y_at(&flipped, 0, 1), 235);
    }

    #[test]
    fn flipped_planar_input_is_refused() {
        let data = vec![0u8; 16 * 2];
        let mut out = I420Buffer::new();
        assert!(to_i420(&frame(PixelFormat::Nv12, 4, 2, 4, &data), true, &mut out).is_err());
    }

    #[test]
    fn nv12_and_i420_pass_through() {
        let w = 4usize;
        let h = 2usize;
        let mut nv12 = vec![7u8; w * h];
        nv12.extend_from_slice(&[10, 20, 30, 40]); // one chroma row, interleaved U V
        let mut out = I420Buffer::new();
        to_i420(&frame(PixelFormat::Nv12, 4, 2, 4, &nv12), false, &mut out).unwrap();
        assert_eq!(y_at(&out, 0, 0), 7);
        assert_eq!(&out.bytes()[8..10], &[10, 30]); // U
        assert_eq!(&out.bytes()[10..12], &[20, 40]); // V

        let mut i420 = vec![1u8; w * h];
        i420.extend_from_slice(&[2, 2]); // U
        i420.extend_from_slice(&[3, 3]); // V
        to_i420(&frame(PixelFormat::I420, 4, 2, 4, &i420), false, &mut out).unwrap();
        assert_eq!(&out.bytes()[8..10], &[2, 2]);
        assert_eq!(&out.bytes()[10..12], &[3, 3]);
    }

    #[test]
    fn odd_sizes_are_refused() {
        let data = vec![0u8; 3 * 4 * 4];
        let mut out = I420Buffer::new();
        assert!(xrgb_to_i420(&frame(PixelFormat::Xrgb8888, 3, 4, 12, &data), &mut out).is_err());
        assert!(out.resize(4, 3).is_err());
        assert!(out.resize(0, 4).is_err());
    }

    #[test]
    fn planar_input_is_not_packed_rgb() {
        let data = vec![0u8; 16 * 2];
        let mut out = I420Buffer::new();
        assert!(xrgb_to_i420(&frame(PixelFormat::Nv12, 4, 2, 4, &data), &mut out).is_err());
    }

    #[test]
    fn buffer_reuse_keeps_capacity() {
        let mut out = I420Buffer::new();
        out.resize(1920, 720).unwrap();
        let cap = out.data.capacity();
        out.resize(800, 480).unwrap();
        assert_eq!(out.data.capacity(), cap);
        assert_eq!(out.bytes().len(), i420_len(800, 480));
        let f = out.as_frame(5).unwrap();
        assert_eq!(f.stride, 800);
    }

    #[test]
    fn remix_mono_stereo() {
        let stereo = [100i16, 300, -50, 50];
        assert_eq!(remix(&stereo, 2, 1).as_ref(), &[200, 0]);
        let mono = [5i16, -7];
        assert_eq!(remix(&mono, 1, 2).as_ref(), &[5, 5, -7, -7]);
        assert!(matches!(remix(&mono, 1, 1), Cow::Borrowed(_)));
    }

    /// Prints the conversion cost of one 1920x720 frame. Run on the Pi in release mode:
    /// `cargo test -p carlink-media --release -- --ignored --nocapture convert_timing`.
    #[test]
    #[ignore = "timing probe, run on the Pi in release mode"]
    fn convert_timing_1920x720() {
        let (w, h) = (1920u32, 720u32);
        let data = vec![0x7fu8; w as usize * h as usize * 4];
        let f = frame(PixelFormat::Xrgb8888, w, h, w as usize * 4, &data);
        let mut out = I420Buffer::new();
        to_i420(&f, false, &mut out).unwrap();
        let runs = 50u32;
        let start = std::time::Instant::now();
        for _ in 0..runs {
            to_i420(&f, false, &mut out).unwrap();
        }
        let per_frame = start.elapsed().as_secs_f64() * 1000.0 / f64::from(runs);
        println!("convert 1920x720 XRGB -> I420: {per_frame:.3} ms per frame");
    }
}
