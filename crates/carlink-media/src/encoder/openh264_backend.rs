//! OpenH264 back end. Compiled only with `--features openh264`, which builds Cisco's
//! C++ source and therefore needs a C++ toolchain (built on the Pi, not on Windows).
//!
//! Constrained Baseline, one thread and therefore one slice per picture (OpenH264 chooses its
//! slicing); IDR frames are requested with `force_intra_frame`, and a periodic IDR comes
//! from the intra period. The encoder is rebuilt for a bitrate change, which costs one IDR.

use bytes::Bytes;
use carlink_core::media::{EncodedVideo, PixelFormat, VideoFrame};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Level,
    Profile, RateControlMode, SpsPpsStrategy, UsageType,
};
use openh264::formats::YUVSlices;

use super::{EncoderSettings, ParameterSetTracker};
use crate::error::MediaError;

/// The OpenH264 encoder.
pub struct OpenH264Encoder {
    settings: EncoderSettings,
    encoder: Encoder,
    tracker: ParameterSetTracker,
}

impl std::fmt::Debug for OpenH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenH264Encoder")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl OpenH264Encoder {
    /// Creates the encoder for the given settings.
    pub fn new(settings: EncoderSettings) -> Result<Self, MediaError> {
        let encoder = build(&settings)?;
        Ok(Self {
            settings,
            encoder,
            tracker: ParameterSetTracker::default(),
        })
    }
}

fn build(s: &EncoderSettings) -> Result<Encoder, MediaError> {
    let level = if u64::from(s.width) * u64::from(s.height) <= 1280 * 720 && s.fps <= 30 {
        Level::Level_3_1
    } else {
        Level::Level_4_0
    };
    let period = if s.keyframe_interval > 0 {
        s.keyframe_interval
    } else {
        u32::MAX
    };
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(s.bitrate_kbps.saturating_mul(1000)))
        .max_frame_rate(FrameRate::from_hz(s.fps as f32))
        .usage_type(UsageType::CameraVideoRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .profile(Profile::Baseline)
        .level(level)
        .complexity(Complexity::Low)
        // Every picture is encoded: the USB link has room (spec 03 section 8.4), and a
        // skipped picture would only be shown late.
        .skip_frames(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(period))
        // One thread: OpenH264 uses one slice per picture when it runs single-threaded.
        // More threads would split each picture into slices, which the car decoder is not
        // specified to accept (spec 03). `media.encoder_threads` therefore has no effect here.
        .num_threads(1);
    Encoder::with_api_config(OpenH264API::from_source(), config)
        .map_err(|e| MediaError::NoEncoder(format!("OpenH264 start failed: {e:?}")))
}

impl super::H264Encoder for OpenH264Encoder {
    fn encode(
        &mut self,
        frame: &VideoFrame<'_>,
        force_keyframe: bool,
        out: &mut Vec<EncodedVideo>,
    ) -> Result<(), MediaError> {
        if frame.format != PixelFormat::I420
            || frame.width != self.settings.width
            || frame.height != self.settings.height
            || frame.stride != frame.width as usize
        {
            return Err(MediaError::InvalidFrame(
                "OpenH264 takes tightly packed I420 at the configured size".into(),
            ));
        }
        let w = frame.width as usize;
        let h = frame.height as usize;
        let cw = w / 2;
        let ch = h / 2;
        let y_len = w * h;
        let c_len = cw * ch;
        let data = frame.data;
        let (y, rest) = data.split_at(y_len);
        let (u, v) = rest.split_at(c_len);
        let source = YUVSlices::new((y, u, &v[..c_len]), (w, h), (w, cw, cw));
        if force_keyframe {
            self.encoder.force_intra_frame();
        }
        let stream = self
            .encoder
            .encode(&source)
            .map_err(|e| MediaError::Encoder(format!("OpenH264: {e:?}")))?;
        let keyframe = matches!(stream.frame_type(), FrameType::IDR);
        let mut annexb = Vec::new();
        stream.write_vec(&mut annexb);
        if annexb.is_empty() {
            return Ok(());
        }
        self.tracker.observe(&annexb, out);
        out.push(EncodedVideo::Frame {
            data: Bytes::from(annexb),
            keyframe,
            pts_us: frame.pts_us,
        });
        Ok(())
    }

    fn set_bitrate(&mut self, kbps: u32) -> Result<(), MediaError> {
        if kbps < 100 {
            return Err(MediaError::Config(
                "bitrate must be at least 100 kbit/s".into(),
            ));
        }
        self.settings.bitrate_kbps = kbps;
        self.encoder = build(&self.settings)?;
        self.tracker.reset();
        Ok(())
    }

    fn name(&self) -> &'static str {
        "openh264"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::H264Encoder;

    fn gray_frame(w: u32, h: u32) -> Vec<u8> {
        let luma = (w * h) as usize;
        let chroma = (w / 2 * (h / 2)) as usize;
        let mut data = vec![128u8; luma + 2 * chroma];
        data[..luma].fill(96);
        data
    }

    #[test]
    fn first_picture_is_an_idr_with_parameter_sets() {
        let settings = EncoderSettings {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 1000,
            keyframe_interval: 0,
            threads: 1,
        };
        let mut enc = OpenH264Encoder::new(settings).unwrap();
        let data = gray_frame(64, 64);
        let frame = VideoFrame::new(PixelFormat::I420, 64, 64, 64, &data, 7).unwrap();
        let mut out = Vec::new();
        enc.encode(&frame, false, &mut out).unwrap();
        assert!(out.iter().any(|u| matches!(u, EncodedVideo::Config { .. })));
        assert!(out.iter().any(|u| matches!(
            u,
            EncodedVideo::Frame {
                keyframe: true,
                pts_us: 7,
                ..
            }
        )));
    }

    #[test]
    fn no_picture_is_skipped_at_a_starved_bitrate() {
        let (w, h) = (320u32, 240u32);
        let settings = EncoderSettings {
            width: w,
            height: h,
            fps: 30,
            bitrate_kbps: 100,
            keyframe_interval: 0,
            threads: 1,
        };
        let mut enc = OpenH264Encoder::new(settings).unwrap();
        let mut data = gray_frame(w, h);
        let mut noise = 1u32;
        let mut frames = 0;
        for n in 0..30u64 {
            // Noise cannot be predicted, so the rate control is far over its budget.
            for byte in &mut data[..(w * h) as usize] {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *byte = (noise >> 24) as u8;
            }
            let frame = VideoFrame::new(PixelFormat::I420, w, h, w as usize, &data, n).unwrap();
            let mut out = Vec::new();
            enc.encode(&frame, false, &mut out).unwrap();
            frames += out
                .iter()
                .filter(|u| matches!(u, EncodedVideo::Frame { .. }))
                .count();
        }
        assert_eq!(frames, 30);
    }

    #[test]
    fn forced_keyframe_and_bitrate_change_work() {
        let settings = EncoderSettings {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 1000,
            keyframe_interval: 0,
            threads: 1,
        };
        let mut enc = OpenH264Encoder::new(settings).unwrap();
        let data = gray_frame(64, 64);
        let frame = VideoFrame::new(PixelFormat::I420, 64, 64, 64, &data, 0).unwrap();
        let mut out = Vec::new();
        enc.encode(&frame, false, &mut out).unwrap();
        out.clear();
        enc.encode(&frame, false, &mut out).unwrap();
        assert!(
            out.iter()
                .all(|u| !matches!(u, EncodedVideo::Frame { keyframe: true, .. }))
        );
        out.clear();
        enc.encode(&frame, true, &mut out).unwrap();
        assert!(
            out.iter()
                .any(|u| matches!(u, EncodedVideo::Frame { keyframe: true, .. }))
        );
        enc.set_bitrate(2000).unwrap();
        out.clear();
        enc.encode(&frame, false, &mut out).unwrap();
        assert!(
            out.iter()
                .any(|u| matches!(u, EncodedVideo::Frame { keyframe: true, .. }))
        );
    }
}
