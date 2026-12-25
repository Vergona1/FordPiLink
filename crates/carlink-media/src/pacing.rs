//! Frame pacing, keyframe scheduling and the video request state machine. Pure logic:
//! time is passed in as microseconds, so every rule is unit tested without a clock.

use carlink_core::media::{DisplayInfo, VideoRequest};

/// Decides when the next picture is asked for, so that the car gets about `fps` pictures
/// per second from a compositor that draws more often.
///
/// The compositor only copies a picture when it draws one. The time to ask is therefore
/// counted from the moment it drew the last one: three quarters of a frame interval later.
/// That is well before the drawing we want and well after the one before it, so a request
/// that is a little early or late still gets the same picture. A 60 Hz screen gives every
/// second picture this way.
///
/// The average is limited to 5 % above `fps`: "60 Hz" of the headless output are 62.5 Hz,
/// and leaving a picture out now and then would be seen.
#[derive(Debug, Clone)]
pub struct CapturePacer {
    interval_us: u64,
    /// When the next picture would come at the highest average rate.
    next_us: Option<u64>,
}

impl CapturePacer {
    /// A pacer for `fps` pictures per second, clamped to 1..=60.
    pub fn new(fps: u32) -> Self {
        Self {
            interval_us: frame_interval_us(fps),
            next_us: None,
        }
    }

    /// A picture was captured that the compositor drew at `drawn_us`.
    pub fn captured(&mut self, drawn_us: u64) {
        let from = self.next_us.map_or(drawn_us, |next| next.max(drawn_us));
        self.next_us = Some(from + self.interval_us * 19 / 20);
    }

    /// Microseconds until the next picture may be asked for.
    pub fn wait_us(&self, now_us: u64) -> u64 {
        self.next_us.map_or(0, |next| {
            next.saturating_sub(self.interval_us / 5)
                .saturating_sub(now_us)
        })
    }
}

/// Microseconds per frame at `fps`, clamped to 1..=60.
pub fn frame_interval_us(fps: u32) -> u64 {
    1_000_000 / u64::from(fps.clamp(1, 60))
}

/// Decides which frames are IDR frames: every `interval` frames when configured
/// (0 means never periodically), and any frame that was explicitly requested.
///
/// A request is consumed only by [`KeyframeSchedule::advance`], once the frame that
/// carries it has really been encoded. [`KeyframeSchedule::wants_key`] only peeks, so a
/// request survives an iteration in which no frame was produced.
#[derive(Debug, Clone)]
pub struct KeyframeSchedule {
    interval: u32,
    since_last: u32,
    pending: bool,
}

impl KeyframeSchedule {
    /// A schedule with the given interval in frames (0: only on request). The first
    /// frame is an IDR, so the schedule starts with a request.
    pub const fn new(interval: u32) -> Self {
        Self {
            interval,
            since_last: 0,
            pending: true,
        }
    }

    /// Asks for an IDR on the next frame that is encoded (car request, resume, dropped
    /// frame).
    pub fn request(&mut self) {
        self.pending = true;
    }

    /// `true` when the next encoded frame must be an IDR. Does not change the state.
    pub fn wants_key(&self) -> bool {
        let periodic = self.interval > 0 && self.since_last.saturating_add(1) >= self.interval;
        self.pending || periodic
    }

    /// Records one encoded frame: `key` says whether it was encoded as an IDR. A keyframe
    /// consumes the pending request and restarts the periodic count.
    pub fn advance(&mut self, key: bool) {
        if key {
            self.pending = false;
            self.since_last = 0;
        } else {
            self.since_last = self.since_last.saturating_add(1);
        }
    }

    /// Peeks and advances in one step, for callers that encode in the same step.
    pub fn next_is_key(&mut self) -> bool {
        let key = self.wants_key();
        self.advance(key);
        key
    }

    /// Records that the encoder actually produced an IDR (keeps the periodic count
    /// honest when the encoder decides on its own).
    pub fn note_encoder_keyframe(&mut self) {
        self.since_last = 0;
    }
}

/// Length of one [`VideoReport`] period, in microseconds.
const REPORT_EVERY_US: u64 = 10_000_000;

/// The median, 95th percentile and maximum of some durations, in microseconds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Spread {
    /// Median.
    pub p50: u64,
    /// 95th percentile.
    pub p95: u64,
    /// Longest.
    pub max: u64,
}

impl std::fmt::Display for Spread {
    /// Milliseconds as `p50/p95/max`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |us: u64| us as f64 / 1000.0;
        write!(
            f,
            "{:.1}/{:.1}/{:.1}",
            ms(self.p50),
            ms(self.p95),
            ms(self.max)
        )
    }
}

/// Takes the spread of `samples` and empties them; zero when there are none.
fn take_spread(samples: &mut Vec<u64>) -> Spread {
    samples.sort_unstable();
    // Nearest rank: the smallest sample that `percent` of all samples do not exceed.
    let rank = |percent: usize| (samples.len() * percent).div_ceil(100).max(1) - 1;
    let at = |i: usize| samples.get(i).copied().unwrap_or(0);
    let spread = Spread {
        p50: at(rank(50)),
        p95: at(rank(95)),
        max: samples.last().copied().unwrap_or(0),
    };
    samples.clear();
    spread
}

/// What the pipeline did in one period.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct VideoReport {
    /// Captured pictures per second.
    pub captured_fps: f64,
    /// Encoded pictures per second, repeated ones included.
    pub encoded_fps: f64,
    /// Pictures per second the session took.
    pub sent_fps: f64,
    /// From asking for a picture until it was there.
    pub capture_wait: Spread,
    /// Colour conversion.
    pub convert: Spread,
    /// Encoder call.
    pub encode: Spread,
    /// Time between two pictures the session took. A still screen makes it long.
    pub interval: Spread,
    /// IDR pictures the session took.
    pub idr: u32,
    /// Captured pictures that a newer one replaced before they were encoded.
    pub replaced: u32,
}

/// Collects the durations and counts of a [`VideoReport`].
#[derive(Debug, Default)]
pub struct VideoTimers {
    since_us: Option<u64>,
    last_sent_us: Option<u64>,
    captured: u32,
    replaced: u32,
    sent: u32,
    idr: u32,
    capture_wait: Vec<u64>,
    convert: Vec<u64>,
    encode: Vec<u64>,
    interval: Vec<u64>,
}

impl VideoTimers {
    /// A picture was captured `wait_us` after it was asked for.
    pub fn captured(&mut self, wait_us: u64) {
        self.captured += 1;
        self.capture_wait.push(wait_us);
    }

    /// Captured pictures were given up for newer ones.
    pub fn replaced(&mut self, count: u32) {
        self.replaced += count;
    }

    /// A captured picture was converted.
    pub fn converted(&mut self, took_us: u64) {
        self.convert.push(took_us);
    }

    /// A picture went through the encoder.
    pub fn encoded(&mut self, took_us: u64) {
        self.encode.push(took_us);
    }

    /// The session took a picture at `now_us`.
    pub fn sent(&mut self, now_us: u64, keyframe: bool) {
        self.sent += 1;
        self.idr += u32::from(keyframe);
        if let Some(last) = self.last_sent_us.replace(now_us) {
            self.interval.push(now_us.saturating_sub(last));
        }
    }

    /// Output was held back on purpose: the gap is not a frame interval.
    pub fn paused(&mut self) {
        self.last_sent_us = None;
    }

    /// The report of the last period, once it is over. `None` as well for a period in
    /// which nothing happened, so a still screen logs nothing.
    pub fn report(&mut self, now_us: u64) -> Option<VideoReport> {
        let since = *self.since_us.get_or_insert(now_us);
        let period = now_us.saturating_sub(since);
        if period < REPORT_EVERY_US {
            return None;
        }
        self.since_us = Some(now_us);
        if self.captured == 0 && self.encode.is_empty() {
            return None;
        }
        let per_second = |count: u32| f64::from(count) * 1_000_000.0 / period as f64;
        let encoded = u32::try_from(self.encode.len()).unwrap_or(u32::MAX);
        Some(VideoReport {
            captured_fps: per_second(std::mem::take(&mut self.captured)),
            encoded_fps: per_second(encoded),
            sent_fps: per_second(std::mem::take(&mut self.sent)),
            capture_wait: take_spread(&mut self.capture_wait),
            convert: take_spread(&mut self.convert),
            encode: take_spread(&mut self.encode),
            interval: take_spread(&mut self.interval),
            idr: std::mem::take(&mut self.idr),
            replaced: std::mem::take(&mut self.replaced),
        })
    }
}

/// Commands the video pipeline worker understands, derived from [`VideoRequest`]s.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WorkerCommand {
    /// Start (or restart on a new display) capture and encode.
    Start(DisplayInfo),
    /// Stop capture and encode.
    Stop,
    /// Change the target bitrate, kbit/s.
    Bitrate(u32),
    /// Produce an IDR on the next frame.
    ForceKeyframe,
    /// Stop producing frames; keep the thread and the encoder.
    Pause,
    /// Produce frames again, starting with an IDR.
    Resume,
}

/// Turns the car's [`VideoRequest`]s into worker commands, dropping requests that make
/// no sense in the current state (a keyframe while stopped, a second pause, and so on).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VideoControl {
    running: bool,
    paused: bool,
}

impl VideoControl {
    /// A stopped control.
    pub const fn new() -> Self {
        Self {
            running: false,
            paused: false,
        }
    }

    /// `true` between `Start` and `Stop`.
    pub const fn is_running(&self) -> bool {
        self.running
    }

    /// `true` while the car holds the screen.
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Applies one request and returns the command for the worker, if any.
    pub fn apply(&mut self, request: VideoRequest) -> Option<WorkerCommand> {
        match request {
            VideoRequest::Start { display } => {
                self.running = true;
                self.paused = false;
                Some(WorkerCommand::Start(display))
            }
            VideoRequest::Stop => {
                let was_running = self.running;
                self.running = false;
                self.paused = false;
                was_running.then_some(WorkerCommand::Stop)
            }
            VideoRequest::SetBitrate { kbps } => {
                (self.running && kbps > 0).then_some(WorkerCommand::Bitrate(kbps))
            }
            VideoRequest::ForceKeyframe => self.running.then_some(WorkerCommand::ForceKeyframe),
            VideoRequest::Pause => {
                if self.running && !self.paused {
                    self.paused = true;
                    Some(WorkerCommand::Pause)
                } else {
                    None
                }
            }
            VideoRequest::Resume => {
                if self.running && self.paused {
                    self.paused = false;
                    Some(WorkerCommand::Resume)
                } else {
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY: DisplayInfo = DisplayInfo::new(1920, 720, 30);

    /// When the pictures were drawn that a compositor with a drawing every `tick_us` gives,
    /// when each is ready `copy_us` later.
    fn drawn(fps: u32, tick_us: u64, copy_us: u64) -> Vec<u64> {
        let mut pacer = CapturePacer::new(fps);
        let mut now = 0;
        let mut drawn = Vec::new();
        for _ in 0..300 {
            now += pacer.wait_us(now);
            let tick = now.next_multiple_of(tick_us);
            pacer.captured(tick);
            drawn.push(tick);
            now = tick + copy_us;
        }
        drawn
    }

    #[test]
    fn a_faster_screen_gives_an_even_picture_rate() {
        // 60 Hz, the 62.5 Hz of the headless output, 30 Hz and its real 33 ms.
        for (tick_us, copy_us, every) in [
            (16_667, 15_000, 33_334),
            (16_667, 1_000, 33_334),
            (16_000, 15_000, 32_000),
            (33_334, 20_000, 33_334),
            (33_000, 20_000, 33_000),
        ] {
            let times = drawn(30, tick_us, copy_us);
            assert!(
                times.windows(2).all(|t| t[1] - t[0] == every),
                "a drawing every {tick_us} us, copied in {copy_us} us"
            );
        }
    }

    #[test]
    fn the_average_rate_stays_near_the_limit() {
        // A drawing every 8 ms could be taken every 25 ms.
        let times = drawn(30, 8_000, 1_000);
        let average = (times[299] - times[0]) / 299;
        assert!((31_600..33_400).contains(&average), "{average} us");
    }

    #[test]
    fn a_still_screen_saves_no_pictures_up() {
        let mut pacer = CapturePacer::new(10);
        assert_eq!(
            pacer.wait_us(0),
            0,
            "the first picture is asked for at once"
        );
        pacer.captured(0);
        assert_eq!(pacer.wait_us(5_000), 70_000);
        pacer.captured(1_000_000);
        assert_eq!(pacer.wait_us(1_000_000), 75_000);
    }

    #[test]
    fn the_frame_interval_is_limited() {
        assert_eq!(frame_interval_us(0), 1_000_000);
        assert_eq!(frame_interval_us(30), 33_333);
        assert_eq!(frame_interval_us(1000), 16_666);
    }

    #[test]
    fn keyframe_schedule_periodic_and_requested() {
        let mut k = KeyframeSchedule::new(4);
        // The first frame is always an IDR, then every fourth frame.
        assert!(k.next_is_key());
        assert!(!k.next_is_key());
        assert!(!k.next_is_key());
        assert!(!k.next_is_key());
        assert!(k.next_is_key());
        // A request forces an IDR right away and restarts the count.
        k.request();
        assert!(k.next_is_key());
        assert!(!k.next_is_key());
    }

    #[test]
    fn keyframe_schedule_without_interval_only_on_request() {
        let mut k = KeyframeSchedule::new(0);
        assert!(k.next_is_key());
        for _ in 0..100 {
            assert!(!k.next_is_key());
        }
        k.request();
        assert!(k.next_is_key());
    }

    #[test]
    fn keyframe_request_survives_until_a_frame_is_encoded() {
        let mut k = KeyframeSchedule::new(0);
        assert!(k.next_is_key());
        k.request();
        // Peeking does not consume the request, however often it is asked.
        for _ in 0..10 {
            assert!(k.wants_key());
        }
        // A frame that was not produced (no advance) leaves it pending.
        assert!(k.wants_key());
        // The keyframe that really was encoded consumes it.
        k.advance(true);
        assert!(!k.wants_key());
    }

    #[test]
    fn periodic_count_follows_encoded_frames_only() {
        let mut k = KeyframeSchedule::new(3);
        k.advance(true);
        for _ in 0..5 {
            assert!(!k.wants_key(), "peeking never advances the count");
        }
        k.advance(false);
        assert!(!k.wants_key());
        k.advance(false);
        assert!(k.wants_key(), "third frame after the IDR is periodic");
    }

    #[test]
    fn the_report_covers_one_period() {
        let mut timers = VideoTimers::default();
        assert_eq!(timers.report(5_000_000), None);
        for n in 0..100u64 {
            timers.captured(1_000 * (n + 1));
            timers.converted(2_000);
            timers.encoded(3_000);
            timers.sent(5_000_000 + 33_000 * n, n == 0);
        }
        timers.replaced(4);
        assert_eq!(timers.report(14_999_999), None, "the period is not over");
        let report = timers.report(15_000_000).unwrap();
        assert_eq!(
            [report.captured_fps, report.encoded_fps, report.sent_fps],
            [10.0; 3]
        );
        assert_eq!((report.idr, report.replaced), (1, 4));
        assert_eq!(report.capture_wait.to_string(), "50.0/95.0/100.0");
        assert_eq!(report.convert.to_string(), "2.0/2.0/2.0");
        assert_eq!(report.interval.max, 33_000);

        // The next period starts empty, and one without pictures is not reported.
        assert_eq!(timers.report(25_000_000), None);
        timers.paused();
        timers.encoded(7_000);
        timers.sent(26_000_000, true);
        let report = timers.report(35_000_000).unwrap();
        assert_eq!(report.capture_wait, Spread::default());
        assert_eq!(report.interval, Spread::default(), "a pause is no interval");
        assert_eq!((report.idr, report.replaced), (1, 0));
    }

    #[test]
    fn control_ignores_requests_in_wrong_state() {
        let mut c = VideoControl::new();
        assert_eq!(c.apply(VideoRequest::ForceKeyframe), None);
        assert_eq!(c.apply(VideoRequest::Pause), None);
        assert_eq!(c.apply(VideoRequest::SetBitrate { kbps: 3000 }), None);
        assert_eq!(c.apply(VideoRequest::Stop), None);
        assert_eq!(
            c.apply(VideoRequest::Start { display: DISPLAY }),
            Some(WorkerCommand::Start(DISPLAY))
        );
        assert_eq!(
            c.apply(VideoRequest::SetBitrate { kbps: 3000 }),
            Some(WorkerCommand::Bitrate(3000))
        );
        assert_eq!(c.apply(VideoRequest::SetBitrate { kbps: 0 }), None);
        assert_eq!(c.apply(VideoRequest::Resume), None);
    }

    #[test]
    fn control_pause_resume_cycle() {
        let mut c = VideoControl::new();
        c.apply(VideoRequest::Start { display: DISPLAY });
        assert_eq!(c.apply(VideoRequest::Pause), Some(WorkerCommand::Pause));
        assert!(c.is_paused());
        assert_eq!(c.apply(VideoRequest::Pause), None);
        assert_eq!(c.apply(VideoRequest::Resume), Some(WorkerCommand::Resume));
        assert!(!c.is_paused());
        assert_eq!(c.apply(VideoRequest::Stop), Some(WorkerCommand::Stop));
        assert!(!c.is_running());
        assert_eq!(c.apply(VideoRequest::Stop), None);
    }

    #[test]
    fn restart_with_new_display_is_allowed() {
        let mut c = VideoControl::new();
        c.apply(VideoRequest::Start { display: DISPLAY });
        c.apply(VideoRequest::Pause);
        let other = DisplayInfo::new(1280, 720, 30);
        assert_eq!(
            c.apply(VideoRequest::Start { display: other }),
            Some(WorkerCommand::Start(other))
        );
        assert!(!c.is_paused());
    }
}
