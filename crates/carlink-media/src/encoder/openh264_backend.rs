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
    Profile, QpRange, RateControlMode, SpsPpsStrategy, UsageType,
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
    start(config(s))
}

fn start(config: EncoderConfig) -> Result<Encoder, MediaError> {
    Encoder::with_api_config(OpenH264API::from_source(), config)
        .map_err(|e| MediaError::NoEncoder(format!("OpenH264 start failed: {e:?}")))
}

/// The finest step of the quantiser: what the encoder takes by itself.
const FINEST_QP: u8 = 12;

/// The steps of the quantiser. With a low limit for the coarsest one a turning map stays
/// clearer, and its pictures take more bits than the target. Nothing else bounds them: the
/// crate passes the target as the maximum bitrate too, but OpenH264 keeps to that only by
/// skipping pictures, which is off here.
fn quantiser(s: &EncoderSettings) -> QpRange {
    QpRange::new(FINEST_QP, s.max_qp.clamp(FINEST_QP, 51))
}

fn config(s: &EncoderSettings) -> EncoderConfig {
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
    EncoderConfig::new()
        .bitrate(BitRate::from_bps(s.bitrate_kbps.saturating_mul(1000)))
        .max_frame_rate(FrameRate::from_hz(s.fps as f32))
        .usage_type(UsageType::CameraVideoRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .qp(quantiser(s))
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
        .num_threads(1)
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
            max_qp: 42,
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
            max_qp: 42,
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
            max_qp: 42,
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

    /// A made-up map: roads, blocks and small text, seen from a slowly turning car, with a
    /// still side bar. Every `scene` but the first shows
    /// another part in reversed brightness.
    fn map_picture(w: usize, h: usize, frame: usize, scene: usize) -> Vec<u8> {
        let noise = |x: i32, y: i32| {
            let n = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77);
            (n ^ (n >> 15)).wrapping_mul(0x2C1B_3C6D) >> 24
        };
        let world = |x: i32, y: i32| -> f32 {
            let (in_x, in_y) = (x.rem_euclid(173), y.rem_euclid(131));
            if in_x < 14 || in_y < 9 {
                225.0
            } else if in_x < 90 && (40..52).contains(&in_y) {
                if noise(x / 2, y / 2) > 128 {
                    40.0
                } else {
                    170.0
                }
            } else {
                120.0 + (noise(x.div_euclid(173), y.div_euclid(131)) / 4) as f32
            }
        };
        let (sin, cos) = (frame as f32 * 0.004 + scene as f32).sin_cos();
        let ahead = frame as f32 * 5.3 + scene as f32 * 5000.0;
        let mut data = vec![128u8; w * h * 3 / 2];
        for y in 0..h {
            for x in 0..w {
                data[y * w + x] = if x < 148 {
                    if (x / 20 + y / 20) % 5 == 0 { 200 } else { 24 }
                } else {
                    let (dx, dy) = (x as f32 - w as f32 / 2.0, y as f32 - h as f32);
                    let u = dx * cos - dy * sin;
                    let v = dx * sin + dy * cos - ahead;
                    let (fu, fv) = (u - u.floor(), v - v.floor());
                    let (iu, iv) = (u.floor() as i32, v.floor() as i32);
                    let top = world(iu, iv) * (1.0 - fu) + world(iu + 1, iv) * fu;
                    let bottom = world(iu, iv + 1) * (1.0 - fu) + world(iu + 1, iv + 1) * fu;
                    let grey = (top * (1.0 - fv) + bottom * fv) as u8;
                    if scene == 0 { grey } else { 255 - grey }
                };
            }
        }
        data
    }

    /// Prints time, size and quality for the encoder's optional tools. Run in release mode:
    /// `cargo test -p carlink-media --release --features openh264 -- --ignored --nocapture
    /// encoder_tools`.
    #[test]
    #[ignore = "bench, run in release mode"]
    fn encoder_tools_bench() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        const FRAMES: usize = 90;
        type Change = fn(EncoderConfig) -> EncoderConfig;
        let variants: [(&str, Change); 9] = [
            ("today", |c| c),
            ("any quantiser", |c| c.qp(QpRange::new(0, 51))),
            ("any quantiser, 4000 kbit/s", |c| {
                c.qp(QpRange::new(0, 51))
                    .bitrate(BitRate::from_bps(4_000_000))
            }),
            ("quantiser to 32", |c| c.qp(QpRange::new(12, 32))),
            ("quantiser to 36", |c| c.qp(QpRange::new(12, 36))),
            ("no adaptive quantisation", |c| {
                c.adaptive_quantization(false)
            }),
            ("no background detection", |c| c.background_detection(false)),
            ("no scene detection", |c| c.scene_change_detect(false)),
            ("all three off", |c| {
                c.adaptive_quantization(false)
                    .background_detection(false)
                    .scene_change_detect(false)
            }),
        ];
        for (w, h) in [(1334usize, 882usize), (1920, 882)] {
            let settings = EncoderSettings {
                width: w as u32,
                height: h as u32,
                fps: 30,
                bitrate_kbps: 5500,
                keyframe_interval: 0,
                threads: 1,
                max_qp: 42,
            };
            // Another app comes to the front half way.
            let pictures: Vec<Vec<u8>> = (0..FRAMES)
                .map(|n| map_picture(w, h, n, n / (FRAMES / 2)))
                .collect();
            let mut best = [f64::MAX; 9];
            for round in 0..5 {
                for (at, (name, change)) in variants.iter().enumerate() {
                    let mut encoder = start(change(config(&settings))).unwrap();
                    let mut decoder = Decoder::new().unwrap();
                    let (mut spent, mut bytes, mut squares, mut idrs) =
                        (std::time::Duration::ZERO, 0, 0f64, 0);
                    for picture in &pictures {
                        let (y, rest) = picture.split_at(w * h);
                        let (u, v) = rest.split_at(w * h / 4);
                        let source = YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2));
                        let begun = std::time::Instant::now();
                        let stream = encoder.encode(&source).unwrap();
                        spent += begun.elapsed();
                        if round > 0 {
                            continue;
                        }
                        idrs += usize::from(matches!(stream.frame_type(), FrameType::IDR));
                        let annexb = stream.to_vec();
                        bytes += annexb.len();
                        let shown = decoder.decode(&annexb).unwrap().unwrap();
                        let stride = shown.strides().0;
                        for row in 0..h {
                            squares += y[row * w..(row + 1) * w]
                                .iter()
                                .zip(&shown.y()[row * stride..])
                                .map(|(a, b)| (f64::from(*a) - f64::from(*b)).powi(2))
                                .sum::<f64>();
                        }
                    }
                    best[at] = best[at].min(spent.as_secs_f64() * 1000.0 / FRAMES as f64);
                    if round == 0 {
                        let error = squares / (w * h * FRAMES) as f64;
                        println!(
                            "{w}x{h} {name}: luma PSNR {:.2} dB, {} kbit/s, {idrs} IDR",
                            10.0 * (255f64 * 255.0 / error).log10(),
                            bytes * 8 * 30 / FRAMES / 1000,
                        );
                    }
                }
            }
            for ((name, _), ms) in variants.iter().zip(best) {
                println!("{w}x{h} {name}: {ms:.2} ms per picture");
            }
        }
    }
}
