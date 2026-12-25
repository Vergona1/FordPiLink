//! Video and audio types exchanged between capture, encoder and CarPlay session.
//!
//! RAM rule: raw frames are never owned by these types. A [`VideoFrame`]
//! borrows the capture buffer (the compositor's shm pool) for the duration of
//! one encoder call; encoded output travels as reference-counted [`Bytes`].

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// Pixel layouts we handle. Names follow DRM fourcc conventions: `Xrgb8888`
/// is a little-endian 32-bit word `0xXXRRGGBB`, i.e. bytes B, G, R, X in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PixelFormat {
    /// Bytes B, G, R, X.
    Xrgb8888,
    /// Bytes B, G, R, A.
    Argb8888,
    /// Bytes R, G, B, X.
    Xbgr8888,
    /// Bytes R, G, B, A.
    Abgr8888,
    /// Planar Y, then interleaved UV at half resolution.
    Nv12,
    /// Planar Y, U, V (4:2:0).
    I420,
}

impl PixelFormat {
    /// `true` for the packed 32-bit formats.
    pub const fn is_packed_rgb(self) -> bool {
        matches!(
            self,
            Self::Xrgb8888 | Self::Argb8888 | Self::Xbgr8888 | Self::Abgr8888
        )
    }

    /// Bytes per pixel of the first plane.
    pub const fn bytes_per_pixel(self) -> usize {
        if self.is_packed_rgb() { 4 } else { 1 }
    }

    /// Smallest valid stride (bytes per row of the first plane) for `width`.
    pub const fn min_stride(self, width: u32) -> usize {
        width as usize * self.bytes_per_pixel()
    }

    /// Smallest buffer that holds a frame with the given geometry, or `None`
    /// on arithmetic overflow. For the planar formats the chroma planes follow
    /// the luma plane directly, with chroma stride `stride` (NV12) or
    /// `stride / 2` (I420) and `ceil(height / 2)` rows.
    pub const fn min_len(self, stride: usize, height: u32) -> Option<usize> {
        let h = height as usize;
        let Some(luma) = stride.checked_mul(h) else {
            return None;
        };
        let chroma_rows = h.div_ceil(2);
        match self {
            Self::Xrgb8888 | Self::Argb8888 | Self::Xbgr8888 | Self::Abgr8888 => Some(luma),
            Self::Nv12 => match stride.checked_mul(chroma_rows) {
                Some(c) => luma.checked_add(c),
                None => None,
            },
            Self::I420 => match stride.div_ceil(2).checked_mul(chroma_rows) {
                Some(c) => match c.checked_mul(2) {
                    Some(c2) => luma.checked_add(c2),
                    None => None,
                },
                None => None,
            },
        }
    }
}

/// One raw frame, borrowing its pixels.
#[derive(Debug, Clone, Copy)]
pub struct VideoFrame<'a> {
    /// Pixel layout.
    pub format: PixelFormat,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bytes per row of the first plane.
    pub stride: usize,
    /// The pixels, at least `format.min_len(stride, height)` bytes.
    pub data: &'a [u8],
    /// Capture time, microseconds on the monotonic clock.
    pub pts_us: u64,
}

impl<'a> VideoFrame<'a> {
    /// Builds a frame after checking that the buffer matches the geometry.
    pub fn new(
        format: PixelFormat,
        width: u32,
        height: u32,
        stride: usize,
        data: &'a [u8],
        pts_us: u64,
    ) -> Result<Self, CoreError> {
        if width == 0 || height == 0 {
            return Err(CoreError::Invalid("video frame has zero size".into()));
        }
        if stride < format.min_stride(width) {
            return Err(CoreError::Invalid(format!(
                "stride {stride} is smaller than {} for width {width}",
                format.min_stride(width)
            )));
        }
        let need = format
            .min_len(stride, height)
            .ok_or_else(|| CoreError::Invalid("video frame size overflows".into()))?;
        if data.len() < need {
            return Err(CoreError::Invalid(format!(
                "video buffer holds {} bytes, {need} needed",
                data.len()
            )));
        }
        Ok(Self {
            format,
            width,
            height,
            stride,
            data,
            pts_us,
        })
    }

    /// Row `y` of the first plane, exactly `width * bytes_per_pixel` bytes.
    /// `None` when `y` is out of range.
    pub fn row(&self, y: u32) -> Option<&'a [u8]> {
        if y >= self.height {
            return None;
        }
        let start = self.stride.checked_mul(y as usize)?;
        let len = self.format.min_stride(self.width);
        self.data.get(start..start.checked_add(len)?)
    }
}

/// Output of the H.264 encoder, input of the screen-stream packetizer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodedVideo {
    /// Parameter sets, sent before the first frame and whenever they change.
    /// Raw NAL units without start codes or length prefixes.
    Config {
        /// Sequence parameter set.
        sps: Bytes,
        /// Picture parameter set.
        pps: Bytes,
    },
    /// One access unit in Annex-B form (start-code separated NAL units). The
    /// packetizer converts to the wire framing of spec 03 §8.
    Frame {
        /// The access unit.
        data: Bytes,
        /// `true` for an IDR frame.
        keyframe: bool,
        /// Capture time of the source frame, microseconds, monotonic.
        pts_us: u64,
    },
}

/// The car's screen as negotiated from `/info.displays[]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    /// Stream width in pixels.
    pub width_px: u32,
    /// Stream height in pixels.
    pub height_px: u32,
    /// Maximum frames per second.
    pub max_fps: u32,
    /// Physical width in millimetres (0 when unknown).
    pub width_mm: u32,
    /// Physical height in millimetres (0 when unknown).
    pub height_mm: u32,
    /// The part that nothing covers, full frame when unknown.
    pub safe_area: Rect,
    /// Set when the car shows our screen in a part of a larger stream (`viewAreas`): the
    /// corner of that part, and the size of the stream. All sizes above are of the part.
    #[serde(default)]
    pub stream: Option<Rect>,
    /// Width and height of the largest part the car may give us, so that Android starts
    /// large enough for all of them. `None` when the car names no parts.
    #[serde(default)]
    pub largest: Option<(u32, u32)>,
    /// The part the driver may switch to now, by its place in the car's list.
    #[serde(default)]
    pub other_area: Option<u8>,
}

impl DisplayInfo {
    /// A display with the full frame as safe area and unknown physical size.
    pub const fn new(width_px: u32, height_px: u32, max_fps: u32) -> Self {
        Self {
            width_px,
            height_px,
            max_fps,
            width_mm: 0,
            height_mm: 0,
            safe_area: Rect {
                x: 0,
                y: 0,
                width: width_px,
                height: height_px,
            },
            stream: None,
            largest: None,
            other_area: None,
        }
    }

    /// Width and height of the video stream.
    pub fn stream_size(&self) -> (u32, u32) {
        self.stream
            .map_or((self.width_px, self.height_px), |s| (s.width, s.height))
    }

    /// Where our screen starts in the stream.
    pub fn stream_corner(&self) -> (u32, u32) {
        self.stream.map_or((0, 0), |s| (s.x, s.y))
    }

    /// Pixels per millimetre, when the physical width is known.
    pub fn px_per_mm(&self) -> Option<f32> {
        (self.width_mm > 0).then(|| self.width_px as f32 / self.width_mm as f32)
    }
}

/// A rectangle in stream pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Rect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

impl Rect {
    /// `true` when the point lies inside the rectangle.
    pub const fn contains(&self, x: u32, y: u32) -> bool {
        x >= self.x && y >= self.y && x - self.x < self.width && y - self.y < self.height
    }
}

/// Requests from the CarPlay session to the capture/encode pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VideoRequest {
    /// (Re)start the pipeline for this display.
    Start {
        /// The negotiated display.
        display: DisplayInfo,
    },
    /// The next frame must be an IDR (the car asked, or the stream was reopened).
    ForceKeyframe,
    /// Change the target bitrate.
    SetBitrate {
        /// Kilobits per second.
        kbps: u32,
    },
    /// The car borrowed the screen: stop encoding, keep the stream.
    Pause,
    /// The screen is ours again; implies a keyframe.
    Resume,
    /// The session ended: stop capture and encoder.
    Stop,
}

/// PCM layout: signed 16-bit, native endian in memory, interleaved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AudioFormat {
    /// Frames per second.
    pub sample_rate: u32,
    /// 1 or 2.
    pub channels: u8,
}

impl AudioFormat {
    /// Media: 48 kHz stereo.
    pub const MEDIA: Self = Self::new(48_000, 2);
    /// Speech models: 24 kHz mono.
    pub const SPEECH_24K: Self = Self::new(24_000, 1);
    /// Wide-band telephony: 16 kHz mono.
    pub const SPEECH_16K: Self = Self::new(16_000, 1);
    /// Narrow-band telephony: 8 kHz mono.
    pub const TELEPHONY_8K: Self = Self::new(8_000, 1);

    /// Builds a format.
    pub const fn new(sample_rate: u32, channels: u8) -> Self {
        Self {
            sample_rate,
            channels,
        }
    }

    /// `true` for a rate between 8 kHz and 192 kHz with one or two channels.
    pub const fn is_valid(&self) -> bool {
        self.sample_rate >= 8_000
            && self.sample_rate <= 192_000
            && (self.channels == 1 || self.channels == 2)
    }

    /// Samples (not frames) in `ms` milliseconds.
    pub const fn samples_for_ms(&self, ms: u32) -> usize {
        (self.sample_rate as u64 * ms as u64 / 1000) as usize * self.channels as usize
    }
}

/// A block of PCM audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmChunk {
    /// Layout of `samples`.
    pub format: AudioFormat,
    /// Interleaved samples; `len()` is a multiple of `format.channels`.
    pub samples: Vec<i16>,
}

impl PcmChunk {
    /// Wraps samples, dropping a trailing partial frame.
    pub fn new(format: AudioFormat, mut samples: Vec<i16>) -> Self {
        let ch = usize::from(format.channels.max(1));
        let whole = samples.len() - samples.len() % ch;
        samples.truncate(whole);
        Self { format, samples }
    }

    /// `frames` frames of silence.
    pub fn silence(format: AudioFormat, frames: usize) -> Self {
        Self {
            format,
            samples: vec![0; frames * usize::from(format.channels.max(1))],
        }
    }

    /// Number of frames.
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.format.channels.max(1))
    }

    /// Duration in microseconds.
    pub fn duration_us(&self) -> u64 {
        if self.format.sample_rate == 0 {
            return 0;
        }
        self.frames() as u64 * 1_000_000 / u64::from(self.format.sample_rate)
    }

    /// `true` when there are no samples.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Decodes little-endian bytes (the OpenAI wire format); a trailing odd
    /// byte is ignored.
    pub fn from_le_bytes(format: AudioFormat, bytes: &[u8]) -> Self {
        let (pairs, _odd) = bytes.as_chunks::<2>();
        let samples = pairs.iter().map(|pair| i16::from_le_bytes(*pair)).collect();
        Self::new(format, samples)
    }

    /// Appends the samples as little-endian bytes to `out`.
    pub fn write_le_bytes(&self, out: &mut Vec<u8>) {
        out.reserve(self.samples.len() * 2);
        for s in &self.samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
    }

    /// Root-mean-square level, 0.0..=1.0 (voice-activity detection, logging).
    pub fn rms(&self) -> f32 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = self
            .samples
            .iter()
            .map(|s| f64::from(*s) * f64::from(*s))
            .sum();
        ((sum / self.samples.len() as f64).sqrt() / 32768.0) as f32
    }
}

/// The audio streams we can send to the car (spec 03 §7, spec 06 §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioStreamKind {
    /// Music and video sound: MainAudio, audioType `media`.
    Media,
    /// Guidance prompts mixed over media: AltAudio.
    NavPrompt,
    /// Ringtone and chimes: MainAudio, audioType `alert`.
    Alert,
    /// Phone call, duplex: MainAudio, audioType `telephony`.
    Telephony,
    /// Assistant, duplex: MainAudio, audioType `speechRecognition`.
    Speech,
}

impl AudioStreamKind {
    /// Priority on the single MainAudio stream: higher preempts lower.
    /// `NavPrompt` uses AltAudio and does not compete.
    pub const fn main_audio_priority(self) -> u8 {
        match self {
            Self::Telephony => 4,
            Self::Speech => 3,
            Self::Alert => 2,
            Self::Media => 1,
            Self::NavPrompt => 0,
        }
    }

    /// `true` when the stream also carries the car microphone.
    pub const fn is_duplex(self) -> bool {
        matches!(self, Self::Telephony | Self::Speech)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_geometry_is_checked() {
        let buf = vec![0u8; 8 * 4 * 2];
        let f = VideoFrame::new(PixelFormat::Xrgb8888, 8, 2, 32, &buf, 7).unwrap();
        assert_eq!(f.row(1).unwrap().len(), 32);
        assert!(f.row(2).is_none());
        assert!(VideoFrame::new(PixelFormat::Xrgb8888, 8, 3, 32, &buf, 0).is_err());
        assert!(VideoFrame::new(PixelFormat::Xrgb8888, 9, 2, 32, &buf, 0).is_err());
        assert!(VideoFrame::new(PixelFormat::Xrgb8888, 0, 2, 32, &buf, 0).is_err());
    }

    #[test]
    fn padded_stride_rows() {
        let mut buf = vec![0u8; 40 * 2];
        buf[40] = 9;
        let f = VideoFrame::new(PixelFormat::Argb8888, 8, 2, 40, &buf, 0).unwrap();
        let row = f.row(1).unwrap();
        assert_eq!(row.len(), 32);
        assert_eq!(row[0], 9);
    }

    #[test]
    fn planar_sizes() {
        assert_eq!(PixelFormat::Nv12.min_len(16, 4), Some(16 * 4 + 16 * 2));
        assert_eq!(PixelFormat::I420.min_len(16, 4), Some(16 * 4 + 8 * 2 * 2));
        assert_eq!(PixelFormat::I420.min_len(15, 3), Some(15 * 3 + 8 * 2 * 2));
        assert_eq!(PixelFormat::Nv12.min_len(usize::MAX, 4), None);
    }

    #[test]
    fn pcm_helpers() {
        let c = PcmChunk::new(AudioFormat::MEDIA, vec![1, 2, 3, 4, 5]);
        assert_eq!(c.frames(), 2);
        assert_eq!(c.samples.len(), 4);
        let s = PcmChunk::silence(AudioFormat::SPEECH_24K, 480);
        assert_eq!(s.duration_us(), 20_000);
        assert_eq!(s.rms(), 0.0);
        let mut bytes = Vec::new();
        PcmChunk::new(AudioFormat::SPEECH_16K, vec![1, -2, 300]).write_le_bytes(&mut bytes);
        assert_eq!(bytes, [1, 0, 0xfe, 0xff, 0x2c, 0x01]);
        let back = PcmChunk::from_le_bytes(AudioFormat::SPEECH_16K, &bytes);
        assert_eq!(back.samples, vec![1, -2, 300]);
        assert_eq!(AudioFormat::MEDIA.samples_for_ms(10), 960);
        let loud = PcmChunk::new(AudioFormat::SPEECH_16K, vec![i16::MAX; 160]);
        assert!(loud.rms() > 0.99);
    }

    #[test]
    fn stream_priorities() {
        assert!(
            AudioStreamKind::Telephony.main_audio_priority()
                > AudioStreamKind::Speech.main_audio_priority()
        );
        assert!(
            AudioStreamKind::Speech.main_audio_priority()
                > AudioStreamKind::Media.main_audio_priority()
        );
        assert!(AudioStreamKind::Speech.is_duplex());
        assert!(!AudioStreamKind::Media.is_duplex());
    }

    #[test]
    fn a_display_without_the_new_fields_is_still_read() {
        let mut json = serde_json::to_value(DisplayInfo::new(1334, 882, 30)).unwrap();
        for key in ["stream", "largest", "other_area"] {
            json.as_object_mut().unwrap().remove(key).unwrap();
        }
        let display: DisplayInfo = serde_json::from_value(json).unwrap();
        assert_eq!(display, DisplayInfo::new(1334, 882, 30));
    }

    #[test]
    fn rect_contains() {
        let r = Rect {
            x: 10,
            y: 10,
            width: 5,
            height: 5,
        };
        assert!(r.contains(10, 10));
        assert!(r.contains(14, 14));
        assert!(!r.contains(15, 10));
        assert!(!r.contains(9, 10));
    }
}
