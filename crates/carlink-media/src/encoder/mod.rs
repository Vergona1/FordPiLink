//! H.264 encoding behind one trait.
//!
//! Input is always 8-bit I420 (spec 05 section 3.4). Output is Annex-B access units with
//! `EncodedVideo::Config` before the first frame and whenever SPS or PPS change.
//! Back ends:
//! * `openh264` (cargo feature, off by default; builds C++ source, so it needs a C++
//!   toolchain and is built on the Pi),
//! * `external`: an `ffmpeg` child process running libx264 (always compiled in; needs the
//!   binary on the Pi).

use bytes::Bytes;
use carlink_core::config::{Config, EncoderBackend, MediaConfig};
use carlink_core::media::{DisplayInfo, EncodedVideo, VideoFrame};

use crate::avc;
use crate::error::MediaError;

pub mod external;
#[cfg(feature = "openh264")]
pub mod openh264_backend;

/// An H.264 encoder: I420 pictures in, Annex-B access units out.
pub trait H264Encoder: Send {
    /// Encodes one I420 frame, appending zero or more outputs to `out` (a `Config` first
    /// when parameter sets are new or changed). `force_keyframe` asks for an IDR.
    ///
    /// Output may lag the input: a back end that buffers (the external process) emits a
    /// frame only when a later one arrives, so callers that need the newest frame out
    /// must keep feeding pictures (the video loop repeats the last picture while idle).
    fn encode(
        &mut self,
        frame: &VideoFrame<'_>,
        force_keyframe: bool,
        out: &mut Vec<EncodedVideo>,
    ) -> Result<(), MediaError>;

    /// Changes the target bitrate, kbit/s.
    fn set_bitrate(&mut self, kbps: u32) -> Result<(), MediaError>;

    /// `true` when a forced IDR can be produced on the next `encode` call. Back ends that
    /// need to restart their process to make an IDR return `false` while a restart is
    /// too recent; the caller then keeps the request pending and tries again later.
    fn keyframe_available(&self) -> bool {
        true
    }

    /// The back end name, for logs.
    fn name(&self) -> &'static str;
}

/// Geometry and rate settings shared by all back ends, derived from the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderSettings {
    /// Encoded width (even).
    pub width: u32,
    /// Encoded height (even).
    pub height: u32,
    /// Frames per second.
    pub fps: u32,
    /// Target bitrate, kbit/s.
    pub bitrate_kbps: u32,
    /// IDR interval in frames; 0 means only on request.
    pub keyframe_interval: u32,
    /// Encoder threads.
    pub threads: u8,
    /// The coarsest step of the quantiser, up to 51. Only OpenH264 has it.
    pub max_qp: u8,
}

/// Rounds a dimension down to the even value that 4:2:0 needs.
const fn even_down(v: u32) -> u32 {
    v & !1
}

/// The configured bitrate is meant for a picture of this many pixels.
const BITRATE_PIXELS: u64 = 1280 * 720;
/// A large picture gets no more than this by its size, kbit/s. More bits take more time to
/// encode, and at 1920 wide with 4000 kbit/s half of the pictures took 23 ms and 5 % of them
/// 33 ms or more, which is all the time there is. A guess until `encoder_tools` has run on
/// the Pi.
const MOST_KBPS: u64 = 5_500;

/// The bitrate for a picture of this size: each pixel gets the same share, up to
/// [`MOST_KBPS`]. Never less than what is configured.
fn bitrate_for(configured: u32, width: u32, height: u32) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    let scaled = (u64::from(configured) * pixels / BITRATE_PIXELS).min(MOST_KBPS);
    configured.max(u32::try_from(scaled).unwrap_or(configured))
}

impl EncoderSettings {
    /// Settings for a display, honouring `[carplay.video]` forced sizes and frame cap.
    /// Odd dimensions are rounded down to even ones (the caller logs the rounding); a
    /// zero dimension stays zero and is refused by validation.
    pub fn for_display(cfg: &Config, display: DisplayInfo) -> Self {
        let video = &cfg.carplay.video;
        let width = even_down(video.force_width.unwrap_or(display.stream_size().0));
        let height = even_down(video.force_height.unwrap_or(display.stream_size().1));
        Self {
            width,
            height,
            fps: video.max_fps.min(display.max_fps.max(1)).max(1),
            bitrate_kbps: bitrate_for(video.bitrate_kbps, width, height),
            keyframe_interval: video.keyframe_interval,
            threads: cfg.media.encoder_threads.max(1),
            max_qp: cfg.media.encoder_max_qp.min(51),
        }
    }
}

/// Remembers the last SPS/PPS pair and emits a `Config` whenever it changes.
#[derive(Debug, Default)]
pub struct ParameterSetTracker {
    last: Option<(Bytes, Bytes)>,
}

impl ParameterSetTracker {
    /// Looks at one access unit and pushes `Config` into `out` if its parameter sets are
    /// new. Call before pushing the frame itself.
    pub fn observe(&mut self, annexb: &[u8], out: &mut Vec<EncodedVideo>) {
        let Some((sps, pps)) = avc::extract_parameter_sets(annexb) else {
            return;
        };
        let changed = self
            .last
            .as_ref()
            .is_none_or(|(old_sps, old_pps)| *old_sps != sps || *old_pps != pps);
        if changed {
            out.push(EncodedVideo::Config {
                sps: sps.clone(),
                pps: pps.clone(),
            });
            self.last = Some((sps, pps));
        }
    }

    /// Forgets the parameter sets (a new encoder instance must send them again).
    pub fn reset(&mut self) {
        self.last = None;
    }
}

/// Chooses and starts the encoder selected by `media.encoder`.
pub fn make_encoder(
    cfg: &Config,
    display: DisplayInfo,
) -> Result<Box<dyn H264Encoder>, MediaError> {
    let settings = EncoderSettings::for_display(cfg, display);
    validate_settings(&settings)?;
    match cfg.media.encoder {
        EncoderBackend::External => external_encoder(&settings, &cfg.media),
        EncoderBackend::Openh264 => openh264_encoder(&settings),
        EncoderBackend::Auto => {
            if cfg!(feature = "openh264") {
                openh264_encoder(&settings)
            } else {
                external_encoder(&settings, &cfg.media)
            }
        }
    }
}

fn validate_settings(s: &EncoderSettings) -> Result<(), MediaError> {
    if s.width == 0 || s.height == 0 || !s.width.is_multiple_of(2) || !s.height.is_multiple_of(2) {
        return Err(MediaError::Config(format!(
            "encoder size {}x{} must be even and non-zero",
            s.width, s.height
        )));
    }
    if s.bitrate_kbps < 100 {
        return Err(MediaError::Config(
            "carplay.video.bitrate_kbps must be at least 100".into(),
        ));
    }
    Ok(())
}

fn external_encoder(
    settings: &EncoderSettings,
    media: &MediaConfig,
) -> Result<Box<dyn H264Encoder>, MediaError> {
    external::FfmpegEncoder::start(*settings, media).map(|e| Box::new(e) as Box<dyn H264Encoder>)
}

#[cfg(feature = "openh264")]
fn openh264_encoder(settings: &EncoderSettings) -> Result<Box<dyn H264Encoder>, MediaError> {
    openh264_backend::OpenH264Encoder::new(*settings).map(|e| Box::new(e) as Box<dyn H264Encoder>)
}

#[cfg(not(feature = "openh264"))]
fn openh264_encoder(_settings: &EncoderSettings) -> Result<Box<dyn H264Encoder>, MediaError> {
    Err(MediaError::NoEncoder(
        "this build has no OpenH264 support; rebuild with --features openh264 or use media.encoder = \"external\""
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 1];
    const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

    fn au(sps: &[u8], pps: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1];
        v.extend_from_slice(sps);
        v.extend_from_slice(&[0, 0, 0, 1]);
        v.extend_from_slice(pps);
        v.extend_from_slice(&[0, 0, 1, 0x65, 0x88]);
        v
    }

    #[test]
    fn tracker_emits_config_once_per_change() {
        let mut t = ParameterSetTracker::default();
        let mut out = Vec::new();
        t.observe(&au(SPS, PPS), &mut out);
        assert_eq!(out.len(), 1);
        t.observe(&au(SPS, PPS), &mut out);
        assert_eq!(
            out.len(),
            1,
            "unchanged parameter sets are not repeated here"
        );
        t.observe(&au(&[0x67, 0x42, 0xc0, 0x1f, 2], PPS), &mut out);
        assert_eq!(out.len(), 2);
        t.observe(&[0, 0, 1, 0x41, 1], &mut out);
        assert_eq!(
            out.len(),
            2,
            "access units without parameter sets add nothing"
        );
        t.reset();
        t.observe(&au(SPS, PPS), &mut out);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn settings_follow_the_display_and_overrides() {
        let mut cfg = Config::default();
        let display = DisplayInfo::new(1920, 720, 25);
        let s = EncoderSettings::for_display(&cfg, display);
        assert_eq!((s.width, s.height, s.fps), (1920, 720, 25));
        cfg.carplay.video.force_width = Some(1280);
        cfg.carplay.video.force_height = Some(720);
        cfg.carplay.video.max_fps = 30;
        let s = EncoderSettings::for_display(&cfg, display);
        assert_eq!((s.width, s.height, s.fps), (1280, 720, 25));
    }

    #[test]
    fn a_larger_picture_gets_more_bits() {
        assert_eq!(bitrate_for(4000, 1280, 720), 4000);
        assert_eq!(bitrate_for(4000, 1920, 886), 5500);
        assert_eq!(bitrate_for(4000, 800, 480), 4000, "never less");
        assert_eq!(bitrate_for(4000, 1334, 882), 5106);
        assert_eq!(bitrate_for(9000, 1920, 1080), 9000, "the owner's word");
        // Level 4.0 allows 245760 macroblocks a second and 20 Mbit/s.
        let blocks = 1920u32.div_ceil(16) * 886u32.div_ceil(16);
        assert!(blocks * 30 <= 245_760 && blocks <= 8192);
        let s = EncoderSettings::for_display(&Config::default(), DisplayInfo::new(1920, 886, 30));
        assert_eq!((s.bitrate_kbps, s.max_qp), (5500, 42));
        // The owner can take the limit away without a new build.
        let mut cfg = Config::default();
        cfg.media.encoder_max_qp = 51;
        let s = EncoderSettings::for_display(&cfg, DisplayInfo::new(1920, 886, 30));
        assert_eq!(s.max_qp, 51);
    }

    #[test]
    fn odd_sizes_are_rounded_down_to_even() {
        let cfg = Config::default();
        let s = EncoderSettings::for_display(&cfg, DisplayInfo::new(1921, 721, 30));
        assert_eq!((s.width, s.height), (1920, 720));
        assert!(validate_settings(&s).is_ok());
        let zero = EncoderSettings::for_display(&cfg, DisplayInfo::new(0, 720, 30));
        assert!(validate_settings(&zero).is_err());
    }

    #[test]
    fn invalid_settings_are_refused() {
        let base = EncoderSettings {
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 4000,
            keyframe_interval: 0,
            threads: 1,
            max_qp: 42,
        };
        assert!(validate_settings(&base).is_ok());
        assert!(
            validate_settings(&EncoderSettings {
                width: 1281,
                ..base
            })
            .is_err()
        );
        assert!(
            validate_settings(&EncoderSettings {
                bitrate_kbps: 50,
                ..base
            })
            .is_err()
        );
    }
}
