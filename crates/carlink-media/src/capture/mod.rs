//! Screen capture. A [`FrameSource`] hands out frames of the headless compositor's output.
//! The pixels stay in the capture buffer: a [`CapturedFrame`] keeps its buffer until it is
//! dropped, and the source captures into another one meanwhile.
//!
//! Back ends: `wlr-screencopy-unstable-v1` and `ext-image-copy-capture-v1` (Linux, the
//! `wayland` module) and a generated test pattern for the bench.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::config::{CaptureBackend, MediaConfig};
use carlink_core::media::{PixelFormat, Rect, VideoFrame};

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

/// The part of a picture that changed since the picture before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// No change.
    Nothing,
    /// Changes inside this rectangle only.
    Part(Rect),
    /// Everything may have changed.
    Whole,
}

impl Damage {
    /// A rectangle as the Wayland protocols send it. What lies left of or above the
    /// picture is cut off.
    pub fn part(x: i32, y: i32, width: i32, height: i32) -> Self {
        let span = |at: i32, len: i32| {
            let end = u32::try_from(at.saturating_add(len)).unwrap_or(0);
            let start = u32::try_from(at).unwrap_or(0);
            (start, end.saturating_sub(start))
        };
        let ((x, width), (y, height)) = (span(x, width), span(y, height));
        if width == 0 || height == 0 {
            return Self::Nothing;
        }
        Self::Part(Rect {
            x,
            y,
            width,
            height,
        })
    }

    /// Adds `other`: the result is the smallest rectangle around both.
    pub fn merge(&mut self, other: Self) {
        *self = match (*self, other) {
            (Self::Nothing, d) | (d, Self::Nothing) => d,
            (Self::Whole, _) | (_, Self::Whole) => Self::Whole,
            (Self::Part(a), Self::Part(b)) => {
                let (x, y) = (a.x.min(b.x), a.y.min(b.y));
                Self::Part(Rect {
                    x,
                    y,
                    width: (a.x + a.width).max(b.x + b.width) - x,
                    height: (a.y + a.height).max(b.y + b.height) - y,
                })
            }
        };
    }

    /// The changed rectangle of a picture of `width` x `height`; `None` when there is none.
    pub fn within(self, width: u32, height: u32) -> Option<Rect> {
        let whole = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let rect = match self {
            Self::Nothing => return None,
            Self::Whole => whole,
            Self::Part(r) => Rect {
                x: r.x,
                y: r.y,
                width: r.width.min(width.saturating_sub(r.x)),
                height: r.height.min(height.saturating_sub(r.y)),
            },
        };
        (rect.width > 0 && rect.height > 0).then_some(rect)
    }
}

/// The memory of a captured picture.
pub trait Pixels: Send + Sync {
    /// All bytes of the buffer.
    fn bytes(&self) -> &[u8];
}

impl Pixels for Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }
}

/// One captured picture. Its buffer is not written to while this exists.
pub struct CapturedFrame {
    /// The buffer that holds the picture.
    pub pixels: Arc<dyn Pixels>,
    /// Pixel layout.
    pub format: PixelFormat,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bytes per row.
    pub stride: usize,
    /// The first row in memory is the bottom row of the picture.
    pub flip: bool,
    /// What changed since the picture this source gave before.
    pub damage: Damage,
    /// When the compositor drew the picture.
    pub drawn_at: Instant,
}

impl std::fmt::Debug for CapturedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedFrame")
            .field("format", &self.format)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("damage", &self.damage)
            .finish_non_exhaustive()
    }
}

impl CapturedFrame {
    /// The picture with the time stamp `pts_us`.
    pub fn view(&self, pts_us: u64) -> Result<VideoFrame<'_>, MediaError> {
        VideoFrame::new(
            self.format,
            self.width,
            self.height,
            self.stride,
            self.pixels.bytes(),
            pts_us,
        )
        .map_err(|e| MediaError::InvalidFrame(e.to_string()))
    }
}

/// A source of captured frames.
pub trait FrameSource: Send {
    /// The back end name, for logs.
    fn name(&self) -> &'static str;

    /// Waits up to `timeout` for the next frame. `None` means nothing changed in time,
    /// which is normal for a static screen; the request then stays open for the next call.
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, MediaError>;
}

/// Capture buffers: one is being encoded, one waits with the newest picture, and the
/// compositor writes into the third.
const BUFFERS: usize = 3;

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

/// Books a frame that arrived in buffer `target` and differs by `damage` from the last one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mark_filled<'a>(stale: impl Iterator<Item = &'a mut Damage>, target: usize, damage: Damage) {
    for (index, stale) in stale.enumerate() {
        if index == target {
            *stale = Damage::Nothing;
        } else {
            stale.merge(damage);
        }
    }
}

/// Converts the compositor's time stamp, given the same moment on both clocks. A missing or
/// unlikely one becomes `now`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn drawn_at(stamp: Option<Duration>, monotonic: Duration, now: Instant) -> Instant {
    stamp
        .and_then(|stamp| monotonic.checked_sub(stamp))
        .filter(|age| *age < Duration::from_secs(1))
        .and_then(|age| now.checked_sub(age))
        .unwrap_or(now)
}

/// A time stamp as the protocols send it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn wire_time(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) -> Duration {
    let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
    Duration::from_secs(seconds).saturating_add(Duration::from_nanos(tv_nsec.into()))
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

impl OutputMode {
    /// Drawn `hz` times a second (`media.output_hz`), but never less often than wanted.
    fn at_least(self, hz: u32) -> Self {
        Self {
            fps: self.fps.max(hz),
            ..self
        }
    }
}

/// Whether an output with this width, height and refresh rate (mHz, 0 when it is not known)
/// is as `wanted`. Compositors round the rate.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn has_mode((width, height, refresh): (i32, i32, i32), wanted: OutputMode) -> bool {
    let size = (i64::from(width), i64::from(height));
    size == (i64::from(wanted.width), i64::from(wanted.height))
        && (i64::from(refresh) - i64::from(wanted.fps) * 1_000).abs() < 1_000
}

/// Lets `apply` set the output, and once more when it says so because someone else changed
/// the output meanwhile. That may have been for the car, so `wanted` is asked before each try.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn apply_twice(
    wanted: impl Fn() -> bool,
    mut apply: impl FnMut() -> Result<ControlFlow<()>, MediaError>,
) -> Result<(), MediaError> {
    for _ in 0..2 {
        if !wanted() {
            tracing::info!("this size of the output is no longer wanted; it is left as it is");
            return Ok(());
        }
        if apply()?.is_break() {
            return Ok(());
        }
    }
    tracing::error!("the output changed twice while its mode was set; it is left as it is");
    Ok(())
}

/// Opens the capture back end selected by `media.capture`, on the compositor output
/// `media.output_name`.
pub fn make_source(
    media: &MediaConfig,
    output: OutputMode,
) -> Result<Box<dyn FrameSource>, MediaError> {
    let output = output.at_least(media.output_hz);
    match media.capture {
        CaptureBackend::TestPattern => {
            TestPattern::new(output.width, output.height).map(|s| Box::new(s) as _)
        }
        CaptureBackend::Auto
        | CaptureBackend::ExtImageCopyCapture
        | CaptureBackend::WlrScreencopy => wayland_source(media, output),
    }
}

/// Gives the compositor output the mode `output` without capturing it, unless `wanted` has
/// ended before that. Nothing happens when it has that mode, or with the test pattern.
pub(crate) fn fit_output(
    media: &MediaConfig,
    output: OutputMode,
    wanted: impl Fn() -> bool,
) -> Result<(), MediaError> {
    let output = output.at_least(media.output_hz);
    if media.capture == CaptureBackend::TestPattern || !wanted() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    return wayland::fit_output(media, output, wanted);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = output;
        Err(MediaError::Unsupported("wayland output size"))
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
    buffers: Vec<Arc<Vec<u8>>>,
    counter: u64,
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
            buffers: (0..BUFFERS).map(|_| Arc::new(vec![0; len])).collect(),
            counter: 0,
        })
    }

    /// Renders the pattern for frame `counter` into `pixels`.
    fn render(&self, pixels: &mut [u8]) {
        let w = self.width as usize;
        let bar = (self.counter as usize * 8) % w.max(1);
        let rows = self.height as usize;
        for (y, row) in pixels.chunks_exact_mut(w * 4).enumerate() {
            let shade = (y * 255 / rows.max(1)) as u8;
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

    fn next_frame(&mut self, _timeout: Duration) -> Result<Option<CapturedFrame>, MediaError> {
        let free = self
            .buffers
            .iter_mut()
            .position(|b| Arc::get_mut(b).is_some());
        let Some(free) = free else { return Ok(None) };
        let mut buffer = self.buffers.swap_remove(free);
        if let Some(pixels) = Arc::get_mut(&mut buffer) {
            self.render(pixels);
        }
        self.buffers.push(buffer.clone());
        self.counter += 1;
        Ok(Some(CapturedFrame {
            pixels: buffer,
            format: PixelFormat::Xrgb8888,
            width: self.width,
            height: self.height,
            stride: self.width as usize * 4,
            flip: false,
            damage: Damage::Whole,
            drawn_at: Instant::now(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_that_is_no_longer_wanted_is_not_set_again() {
        // `after`: whether the car has asked for nothing while the first try went on.
        for (before, after, tries) in [(true, true, 2), (true, false, 1), (false, false, 0)] {
            let (wanted, count) = (std::cell::Cell::new(before), std::cell::Cell::new(0));
            let cancelled = || {
                count.set(count.get() + 1);
                wanted.set(after);
                Ok(ControlFlow::Continue(()))
            };
            apply_twice(|| wanted.get(), cancelled).unwrap();
            assert_eq!(count.get(), tries);
        }
        let mut count = 0;
        let done = || {
            count += 1;
            Ok(ControlFlow::Break(()))
        };
        apply_twice(|| true, done).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_pattern_delivers_valid_frames() {
        let mut src = TestPattern::new(64, 32).unwrap();
        for _ in 0..5 {
            let frame = src.next_frame(Duration::from_millis(1)).unwrap().unwrap();
            let view = frame.view(7).unwrap();
            assert_eq!((view.width, view.height, view.pts_us), (64, 32, 7));
            assert_eq!(view.format, PixelFormat::Xrgb8888);
            assert!(!frame.flip);
        }
        assert_eq!(src.name(), "test-pattern");
    }

    #[test]
    fn a_frame_keeps_its_pixels_while_later_ones_are_made() {
        let mut src = TestPattern::new(64, 2).unwrap();
        let mut next = || src.next_frame(Duration::ZERO).unwrap();
        let first = next().unwrap();
        let before = first.pixels.bytes().to_vec();
        let second = next().unwrap();
        assert_ne!(first.pixels.bytes(), second.pixels.bytes());
        let third = next().unwrap();
        assert_eq!(first.pixels.bytes(), before);
        assert!(next().is_none(), "every buffer is in use");
        drop((second, third));
        assert!(next().is_some());
        assert_eq!(first.pixels.bytes(), before);
    }

    #[test]
    fn damage_is_merged_and_cut_to_the_picture() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let mut damage = Damage::Nothing;
        assert_eq!(damage.within(100, 50), None);
        damage.merge(Damage::part(10, 20, 5, 5));
        damage.merge(Damage::Nothing);
        damage.merge(Damage::part(2, 30, 3, 40));
        assert_eq!(damage, Damage::Part(rect(2, 20, 13, 50)));
        assert_eq!(damage.within(100, 50), Some(rect(2, 20, 13, 30)));
        assert_eq!(damage.within(2, 50), None);
        assert_eq!(Damage::part(-4, -1, 6, 3), Damage::Part(rect(0, 0, 2, 2)));
        assert_eq!(Damage::part(5, 5, 0, 3), Damage::Nothing);
        assert_eq!(Damage::part(-5, 5, 5, 3), Damage::Nothing);
        assert_eq!(
            Damage::part(0, 0, i32::MAX, i32::MAX).within(100, 50),
            Damage::Whole.within(100, 50)
        );
        damage.merge(Damage::Whole);
        damage.merge(Damage::part(0, 0, 1, 1));
        assert_eq!(damage.within(100, 50), Some(rect(0, 0, 100, 50)));
    }

    #[test]
    fn test_pattern_rejects_odd_sizes() {
        assert!(TestPattern::new(63, 32).is_err());
        assert!(TestPattern::new(0, 32).is_err());
    }

    #[test]
    fn an_output_at_another_rate_is_not_as_wanted() {
        let wanted = OutputMode {
            width: 1334,
            height: 882,
            fps: 30,
        };
        assert!(has_mode((1334, 882, 30_000), wanted));
        assert!(has_mode((1334, 882, 29_970), wanted));
        assert!(!has_mode((1334, 882, 60_000), wanted));
        assert!(!has_mode((1334, 882, 0), wanted), "nobody knows its rate");
        assert!(!has_mode((1280, 882, 30_000), wanted));
        assert_eq!(wanted.at_least(0).fps, 30);
        assert!(has_mode((1334, 882, 60_000), wanted.at_least(60)));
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
    fn a_buffer_collects_what_it_missed() {
        let mut stale = [Damage::Whole; 3];
        mark_filled(stale.iter_mut(), 0, Damage::Whole);
        assert_eq!(stale, [Damage::Nothing, Damage::Whole, Damage::Whole]);
        mark_filled(stale.iter_mut(), 1, Damage::part(0, 0, 4, 4));
        mark_filled(stale.iter_mut(), 2, Damage::part(8, 0, 4, 4));
        // Buffer 0 missed both changes, buffer 1 the last one.
        assert_eq!(
            stale,
            [
                Damage::part(0, 0, 12, 4),
                Damage::part(8, 0, 4, 4),
                Damage::Nothing
            ]
        );
    }

    #[test]
    fn the_time_stamp_of_the_compositor_is_used_when_it_makes_sense() {
        let now = Instant::now();
        let clock = Duration::from_secs(5_000);
        let at = |stamp| drawn_at(stamp, clock, now);
        let recent = clock - Duration::from_millis(12);
        assert_eq!(now - at(Some(recent)), Duration::from_millis(12));
        assert_eq!(at(None), now);
        assert_eq!(at(Some(Duration::ZERO)), now);
        assert_eq!(at(Some(clock + Duration::from_secs(1))), now);
        assert_eq!(wire_time(1, 2, 3), Duration::new((1 << 32) + 2, 3));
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
