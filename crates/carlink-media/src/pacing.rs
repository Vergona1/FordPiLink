//! Frame pacing, keyframe scheduling and the video request state machine. Pure logic:
//! time is passed in as microseconds, so every rule is unit tested without a clock.

use carlink_core::media::{DisplayInfo, VideoRequest};

/// Fixed-grid frame pacer. Frames are due on multiples of the frame interval; when the
/// caller falls more than one interval behind, the grid restarts at the current time
/// instead of firing a burst.
#[derive(Debug, Clone)]
pub struct FramePacer {
    interval_us: u64,
    next_due_us: Option<u64>,
}

impl FramePacer {
    /// A pacer for `fps` frames per second, clamped to 1..=60.
    pub fn new(fps: u32) -> Self {
        let fps = u64::from(fps.clamp(1, 60));
        Self {
            interval_us: 1_000_000 / fps,
            next_due_us: None,
        }
    }

    /// The frame interval in microseconds.
    pub const fn interval_us(&self) -> u64 {
        self.interval_us
    }

    /// `true` when a frame should be produced at `now_us`. Calling it with `true`
    /// advances the schedule.
    pub fn due(&mut self, now_us: u64) -> bool {
        let next = self.next_due_us.get_or_insert(now_us);
        if now_us < *next {
            return false;
        }
        let mut advanced = next.saturating_add(self.interval_us);
        if now_us.saturating_sub(advanced) >= self.interval_us {
            advanced = now_us.saturating_add(self.interval_us);
        }
        self.next_due_us = Some(advanced);
        true
    }

    /// Microseconds until the next frame is due (0 when one is due now or the pacer
    /// has not started).
    pub fn wait_us(&self, now_us: u64) -> u64 {
        self.next_due_us.map_or(0, |due| due.saturating_sub(now_us))
    }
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

    #[test]
    fn pacer_fires_on_the_grid() {
        let mut p = FramePacer::new(30);
        assert_eq!(p.interval_us(), 33_333);
        assert!(p.due(1_000_000));
        assert!(!p.due(1_020_000));
        assert_eq!(p.wait_us(1_020_000), 13_333);
        assert!(p.due(1_033_333));
        assert!(!p.due(1_050_000));
        assert!(p.due(1_066_666));
    }

    #[test]
    fn pacer_does_not_burst_after_a_stall() {
        let mut p = FramePacer::new(10);
        assert!(p.due(0));
        // Stalled for one second: one frame now, then the grid restarts from here.
        assert!(p.due(1_000_000));
        assert!(!p.due(1_000_001));
        assert!(p.due(1_100_000));
        assert!(!p.due(1_099_999));
    }

    #[test]
    fn pacer_clamps_fps() {
        assert_eq!(FramePacer::new(0).interval_us(), 1_000_000);
        assert_eq!(FramePacer::new(1000).interval_us(), 16_666);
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
