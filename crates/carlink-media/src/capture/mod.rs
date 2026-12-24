//! Screen capture. A [`FrameSource`] hands out frames of the headless compositor's output
//! through a callback, so the pixels stay in the capture buffer and are only borrowed.
//!
//! Back ends: `wlr-screencopy-unstable-v1` and `ext-image-copy-capture-v1` (Linux, the
//! `wayland` module) and a generated test pattern for the bench.

use std::time::{Duration, Instant};

use carlink_core::config::{CaptureBackend, MediaConfig};
use carlink_core::media::{PixelFormat, VideoFrame};

use crate::error::MediaError;

#[cfg(target_os = "linux")]
pub mod wayland;

/// The geometry the compositor output should have while capturing. The Wayland back end
/// asks the compositor for it (wlr-output-management); the test pattern is generated at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputMode {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Refresh rate in frames per second.
    pub fps: u32,
}

/// A source of captured frames.
pub trait FrameSource: Send {
    /// The back end name, for logs.
    fn name(&self) -> &'static str;

    /// Waits up to `timeout` for the next frame. When one arrives, `f` is called with it
    /// and with its y-invert flag (`true` when the first row in memory is the bottom row
    /// of the picture); the borrow ends when `f` returns, and the result is `Ok(true)`.
    /// `Ok(false)` means nothing changed in time, which is normal for a static screen.
    fn next_frame(
        &mut self,
        timeout: Duration,
        f: &mut dyn FnMut(VideoFrame<'_>, bool),
    ) -> Result<bool, MediaError>;
}

/// Failed captures in a row before a warning, repeated every this many.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const FAILURE_LOG_EVERY: u32 = 100;
/// Captures that fail this often and for this long in a row end the capture, so that
/// the supervisor opens a new one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const FAILURE_LIMIT: (u32, Duration) = (10, Duration::from_secs(3));

/// Failed captures since the last good one. A capture that merely times out on a
/// static screen is not a failure.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Default)]
struct FailureRun {
    count: u32,
    since: Option<Instant>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl FailureRun {
    /// Counts a failure at `now`; an error when they have lasted too long.
    fn failed(&mut self, what: &'static str, now: Instant) -> Result<(), MediaError> {
        let since = *self.since.get_or_insert(now);
        self.count = self.count.saturating_add(1);
        if self.count == 1 {
            tracing::debug!(what, "screen capture failed");
        } else if self.count.is_multiple_of(FAILURE_LOG_EVERY) {
            tracing::warn!(failures = self.count, what, "screen captures keep failing");
        }
        if self.count >= FAILURE_LIMIT.0 && now.duration_since(since) >= FAILURE_LIMIT.1 {
            return Err(MediaError::Capture(format!(
                "{what} {} times in a row",
                self.count
            )));
        }
        Ok(())
    }

    /// A good frame arrived.
    fn worked(&mut self) {
        if self.count >= FAILURE_LOG_EVERY {
            tracing::info!("screen captures succeed again");
        }
        *self = Self::default();
    }
}

/// Picks the output to capture: the one called `wanted`, else the first (also when no
/// output has a name, as on compositors with `wl_output` below version 4).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pick_output<'a, T>(outputs: &'a [(T, String)], wanted: &str) -> Option<&'a (T, String)> {
    outputs
        .iter()
        .find(|(_, name)| name == wanted)
        .or_else(|| outputs.first())
}

/// Opens the capture back end selected by `media.capture`, on the compositor output
/// `media.output_name`.
pub fn make_source(
    media: &MediaConfig,
    output: OutputMode,
) -> Result<Box<dyn FrameSource>, MediaError> {
    match media.capture {
        CaptureBackend::TestPattern => {
            TestPattern::new(output.width, output.height).map(|s| Box::new(s) as _)
        }
        CaptureBackend::Auto
        | CaptureBackend::ExtImageCopyCapture
        | CaptureBackend::WlrScreencopy => wayland_source(media, output),
    }
}

#[cfg(target_os = "linux")]
fn wayland_source(
    media: &MediaConfig,
    output: OutputMode,
) -> Result<Box<dyn FrameSource>, MediaError> {
    wayland::WaylandCapture::connect(media, output).map(|s| Box::new(s) as _)
}

#[cfg(not(target_os = "linux"))]
fn wayland_source(
    _media: &MediaConfig,
    _output: OutputMode,
) -> Result<Box<dyn FrameSource>, MediaError> {
    Err(MediaError::Unsupported("wayland screen capture"))
}

/// A generated picture (moving bar, gradient and a frame counter bar) for bench tests
/// without a compositor. Every call produces a new frame immediately.
#[derive(Debug)]
pub struct TestPattern {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    counter: u64,
    started: std::time::Instant,
}

impl TestPattern {
    /// A pattern source of the given even size.
    pub fn new(width: u32, height: u32) -> Result<Self, MediaError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(MediaError::Config(format!(
                "test pattern size {width}x{height} must be even and non-zero"
            )));
        }
        let len = width as usize * height as usize * 4;
        Ok(Self {
            width,
            height,
            pixels: vec![0; len],
            counter: 0,
            started: std::time::Instant::now(),
        })
    }

    /// Renders the pattern for frame `counter` into the pixel buffer.
    fn render(&mut self) {
        let w = self.width as usize;
        let bar = (self.counter as usize * 8) % w.max(1);
        let rows = self.height as usize;
        for y in 0..rows {
            let shade = (y * 255 / rows.max(1)) as u8;
            let row = &mut self.pixels[y * w * 4..(y + 1) * w * 4];
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let moving = x.abs_diff(bar) < 16;
                let (b, g, r) = if moving {
                    (255, 255, 255)
                } else {
                    (shade, 32, 255 - shade)
                };
                px.copy_from_slice(&[b, g, r, 0]);
            }
        }
    }
}

impl FrameSource for TestPattern {
    fn name(&self) -> &'static str {
        "test-pattern"
    }

    fn next_frame(
        &mut self,
        _timeout: Duration,
        f: &mut dyn FnMut(VideoFrame<'_>, bool),
    ) -> Result<bool, MediaError> {
        self.render();
        self.counter += 1;
        let pts_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let frame = VideoFrame::new(
            PixelFormat::Xrgb8888,
            self.width,
            self.height,
            self.width as usize * 4,
            &self.pixels,
            pts_us,
        )
        .map_err(|e| MediaError::InvalidFrame(e.to_string()))?;
        f(frame, false);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_delivers_valid_frames() {
        let mut src = TestPattern::new(64, 32).unwrap();
        let mut seen = 0;
        for _ in 0..3 {
            let got = src
                .next_frame(Duration::from_millis(1), &mut |frame, flip| {
                    assert_eq!(frame.width, 64);
                    assert_eq!(frame.height, 32);
                    assert_eq!(frame.format, PixelFormat::Xrgb8888);
                    assert!(!flip);
                    seen += 1;
                })
                .unwrap();
            assert!(got);
        }
        assert_eq!(seen, 3);
        assert_eq!(src.name(), "test-pattern");
    }

    #[test]
    fn test_pattern_moves_between_frames() {
        let mut src = TestPattern::new(64, 2).unwrap();
        let mut first = Vec::new();
        src.next_frame(Duration::ZERO, &mut |f, _| first = f.data.to_vec())
            .unwrap();
        let mut second = Vec::new();
        src.next_frame(Duration::ZERO, &mut |f, _| second = f.data.to_vec())
            .unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn test_pattern_rejects_odd_sizes() {
        assert!(TestPattern::new(63, 32).is_err());
        assert!(TestPattern::new(0, 32).is_err());
    }

    #[test]
    fn factory_builds_the_bench_source() {
        let output = OutputMode {
            width: 128,
            height: 64,
            fps: 30,
        };
        let media = MediaConfig {
            capture: CaptureBackend::TestPattern,
            ..MediaConfig::default()
        };
        let src = make_source(&media, output).unwrap();
        assert_eq!(src.name(), "test-pattern");
    }

    #[test]
    fn only_lasting_failures_end_the_capture() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut run = FailureRun::default();
        // Many failures in a short time, or a few far apart, are no reason.
        for ms in 0..200 {
            run.failed("copy failed", at(ms)).unwrap();
        }
        run.worked();
        for n in 0..9 {
            run.failed("copy failed", at(10_000 * n)).unwrap();
        }
        assert!(run.failed("copy failed", at(90_000)).is_err());
        // A good frame starts the count again.
        run.worked();
        run.failed("copy failed", at(91_000)).unwrap();
    }

    #[test]
    fn the_configured_output_is_captured() {
        let outputs = [(1, "HDMI-A-1".to_string()), (2, "HEADLESS-2".to_string())];
        assert_eq!(pick_output(&outputs, "HEADLESS-2").unwrap().0, 2);
        assert_eq!(pick_output(&outputs, "HEADLESS-1").unwrap().0, 1);
        assert_eq!(
            pick_output(&[(7, String::new())], "HEADLESS-1").unwrap().0,
            7
        );
        assert!(pick_output::<u8>(&[], "HEADLESS-1").is_none());
    }
}
