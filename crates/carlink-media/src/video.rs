//! The video pipeline: capture, convert to I420, encode, hand to the session.
//!
//! [`run_video`] is the async side. It applies the car's [`VideoRequest`]s through
//! [`VideoControl`] and supervises one worker thread at a time. The worker thread does the
//! CPU work (the Wayland dispatch, the colour conversion and the encoder run there, pinned
//! to `media.encoder_core`). Output is sent with `try_send`: when the session cannot keep
//! up, the frame is dropped, the following predicted frames are discarded and the next
//! frame is forced to an IDR, so latency never builds up.
//!
//! Keyframes are never lost to an idle screen: a pending IDR request is kept until a frame
//! has really been encoded, and while the screen is still the last picture is encoded
//! again with the IDR flag. A worker that fails (compositor gone, encoder crashed) is
//! restarted with a backoff; a `Stop` from the car cancels the retry. The restarted worker
//! is given the session's bitrate and pause state again.
//!
//! The capture wait is chosen per iteration: none while an IDR is pending (it is served at
//! once, from a new frame or from the stored picture), one frame interval while the encoder
//! still holds the newest frame, and [`IDLE_CAPTURE_WAIT`] otherwise.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use carlink_core::config::Config;
use carlink_core::media::{DisplayInfo, EncodedVideo, VideoFrame, VideoRequest};
use carlink_core::shutdown::Shutdown;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Sender, UnboundedSender};

use crate::capture::{self, FrameSource, OutputMode};
use crate::convert::{I420Buffer, to_i420};
use crate::encoder::{EncoderSettings, H264Encoder, make_encoder};
use crate::error::MediaError;
use crate::pacing::{FramePacer, KeyframeSchedule, VideoControl, WorkerCommand};

/// Delays before a failed worker is started again, in order; the last one repeats.
const RESTART_BACKOFF: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
/// A worker that ran at least this long before failing starts the backoff again.
const HEALTHY_RUN: Duration = Duration::from_secs(30);
/// How long a stopped worker may take to leave its thread before it is detached.
const RETIRE_WAIT: Duration = Duration::from_secs(2);
/// Longest wait for a screen change on an idle screen. Commands from the car are polled
/// between waits, so this bounds how late a keyframe request or a pause is seen.
const IDLE_CAPTURE_WAIT: Duration = Duration::from_millis(20);
/// Interval of the "captured frame does not fit" warning, in microseconds.
const MISMATCH_LOG_EVERY_US: u64 = 10_000_000;

/// Runs the video pipeline until shutdown or until the request channel closes.
pub async fn run_video(
    cfg: Arc<Config>,
    mut requests: tokio::sync::mpsc::Receiver<VideoRequest>,
    out: Sender<EncodedVideo>,
    mut shutdown: Shutdown,
) -> Result<(), MediaError> {
    let (ends_tx, mut ends_rx) = tokio::sync::mpsc::unbounded_channel::<WorkerEnd>();
    let mut sup = Supervisor::new(cfg, out, ends_tx);
    let mut control = VideoControl::new();
    let retry = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(retry);
    loop {
        tokio::select! {
            () = shutdown.wait() => break,
            request = requests.recv() => {
                let Some(request) = request else { break };
                let Some(command) = control.apply(request) else { continue };
                match command {
                    WorkerCommand::Start(display) => sup.start(display).await,
                    WorkerCommand::Stop => sup.stop().await,
                    other => {
                        sup.note(other);
                        sup.send(other);
                    }
                }
            }
            Some(end) = ends_rx.recv() => sup.worker_ended(end, control.is_running()).await,
            () = &mut retry, if sup.retry_at().is_some() => sup.retry().await,
        }
        if let Some(due) = sup.retry_at() {
            retry.as_mut().reset(due);
        }
    }
    sup.shutdown().await;
    Ok(())
}

/// How a worker thread ended, sent to the supervisor.
#[derive(Debug)]
struct WorkerEnd {
    id: u64,
    ran_for: Duration,
    result: Result<(), MediaError>,
}

/// Restart delays for a failing worker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RestartPolicy {
    attempt: usize,
}

impl RestartPolicy {
    /// The delay before the next start after a failure that happened after `ran_for`.
    /// A run that lasted [`HEALTHY_RUN`] resets the backoff first.
    fn next_delay(&mut self, ran_for: Duration) -> Duration {
        if ran_for >= HEALTHY_RUN {
            self.attempt = 0;
        }
        let delay = RESTART_BACKOFF[self.attempt.min(RESTART_BACKOFF.len() - 1)];
        self.attempt = self.attempt.saturating_add(1);
        delay
    }

    /// Forgets earlier failures; used when the car starts a new session.
    fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// Owns the worker thread and everything that starts or restarts it.
struct Supervisor {
    cfg: Arc<Config>,
    out: Sender<EncodedVideo>,
    ends: UnboundedSender<WorkerEnd>,
    worker: Option<Worker>,
    display: Option<DisplayInfo>,
    retry_at: Option<tokio::time::Instant>,
    policy: RestartPolicy,
    next_id: u64,
    /// The car holds the screen (`Pause` without a `Resume` in this session).
    paused: bool,
    /// The last bitrate the car asked for in this session, kbit/s.
    bitrate_kbps: Option<u32>,
}

impl Supervisor {
    fn new(cfg: Arc<Config>, out: Sender<EncodedVideo>, ends: UnboundedSender<WorkerEnd>) -> Self {
        Self {
            cfg,
            out,
            ends,
            worker: None,
            display: None,
            retry_at: None,
            policy: RestartPolicy::default(),
            next_id: 0,
            paused: false,
            bitrate_kbps: None,
        }
    }

    /// Records the session state a command carries, so a restarted worker can be given
    /// it again. Commands without lasting state (a keyframe request) are ignored.
    fn note(&mut self, command: WorkerCommand) {
        match command {
            WorkerCommand::Pause => self.paused = true,
            WorkerCommand::Resume => self.paused = false,
            WorkerCommand::Bitrate(kbps) => self.bitrate_kbps = Some(kbps),
            WorkerCommand::Start(_) | WorkerCommand::Stop => self.clear_session_state(),
            WorkerCommand::ForceKeyframe => {}
        }
    }

    fn clear_session_state(&mut self) {
        self.paused = false;
        self.bitrate_kbps = None;
    }

    /// The commands that bring a fresh worker to the state of the session: the bitrate
    /// first, then the pause.
    fn replay_commands(&self) -> impl Iterator<Item = WorkerCommand> + use<> {
        [
            self.bitrate_kbps.map(WorkerCommand::Bitrate),
            self.paused.then_some(WorkerCommand::Pause),
        ]
        .into_iter()
        .flatten()
    }

    /// When the next restart is due, if one is scheduled.
    fn retry_at(&self) -> Option<tokio::time::Instant> {
        self.retry_at
    }

    /// A `Start` from the car: a new session, so earlier failures are forgotten.
    async fn start(&mut self, display: DisplayInfo) {
        self.policy.reset();
        self.clear_session_state();
        self.display = Some(display);
        self.retry_at = None;
        self.retire().await;
        self.spawn(display);
    }

    /// A `Stop` from the car: nothing runs and no restart is pending.
    async fn stop(&mut self) {
        self.clear_session_state();
        self.display = None;
        self.retry_at = None;
        self.retire().await;
    }

    fn send(&self, command: WorkerCommand) {
        if let Some(worker) = self.worker.as_ref() {
            worker.send(command);
        }
    }

    /// The worker sent its end; joins it and schedules a restart after a failure while
    /// the car still wants video. Reports from workers that were already replaced are
    /// ignored.
    async fn worker_ended(&mut self, end: WorkerEnd, running: bool) {
        if self.worker.as_ref().map(|w| w.id) != Some(end.id) {
            return;
        }
        self.retire().await;
        match end.result {
            Ok(()) => tracing::info!("video pipeline stopped"),
            Err(e) if running && self.display.is_some() => {
                let delay = self.policy.next_delay(end.ran_for);
                tracing::error!(
                    error = %e,
                    retry_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    "video pipeline failed; restarting it"
                );
                self.retry_at = Some(tokio::time::Instant::now() + delay);
            }
            Err(e) => tracing::error!(error = %e, "video pipeline failed"),
        }
    }

    /// Starts the worker again for the display of the current session and gives it the
    /// bitrate and pause state the car set earlier. The worker reads its commands before
    /// its first capture, so a paused session stays dark.
    async fn retry(&mut self) {
        self.retry_at = None;
        let Some(display) = self.display else { return };
        self.retire().await;
        self.spawn(display);
        if let Some(worker) = self.worker.as_ref() {
            for command in self.replay_commands() {
                worker.send(command);
            }
        }
    }

    async fn shutdown(&mut self) {
        self.display = None;
        self.retry_at = None;
        self.retire().await;
    }

    /// Starts a worker thread. A failure to create the thread schedules a retry instead.
    fn spawn(&mut self, display: DisplayInfo) {
        self.next_id = self.next_id.wrapping_add(1);
        match Worker::spawn(
            self.next_id,
            self.cfg.clone(),
            display,
            self.out.clone(),
            self.ends.clone(),
        ) {
            Ok(worker) => self.worker = Some(worker),
            Err(e) => {
                let delay = self.policy.next_delay(Duration::ZERO);
                tracing::error!(error = %e, "cannot start the video thread; retrying");
                self.retry_at = Some(tokio::time::Instant::now() + delay);
            }
        }
    }

    /// Stops the current worker, if any, and waits (bounded) for its thread to finish.
    async fn retire(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.retire().await;
        }
    }
}

/// Handle to the pipeline thread.
#[derive(Debug)]
struct Worker {
    id: u64,
    commands: std::sync::mpsc::Sender<WorkerCommand>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    fn spawn(
        id: u64,
        cfg: Arc<Config>,
        display: DisplayInfo,
        out: Sender<EncodedVideo>,
        ends: UnboundedSender<WorkerEnd>,
    ) -> Result<Self, MediaError> {
        let (commands, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = std::thread::Builder::new()
            .name("carlink-video".into())
            .spawn(move || {
                let started = Instant::now();
                // A panic must still be reported, or the supervisor would never restart
                // the worker and the session would silently stop getting video.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    video_thread(&cfg, display, &rx, &out, &thread_stop)
                }))
                .unwrap_or_else(|_| {
                    tracing::error!("video thread panicked; it will be restarted");
                    Err(MediaError::Capture("video thread panicked".into()))
                });
                // The supervisor may already be gone during shutdown; nothing to report to.
                let _ = ends.send(WorkerEnd {
                    id,
                    ran_for: started.elapsed(),
                    result,
                });
            })
            .map_err(|source| MediaError::Io {
                what: "starting the video thread",
                source,
            })?;
        Ok(Self {
            id,
            commands,
            stop,
            handle: Some(handle),
        })
    }

    fn send(&self, command: WorkerCommand) {
        // A closed channel means the thread already ended; nothing to do.
        let _ = self.commands.send(command);
    }

    /// Tells the thread to stop before it sends anything else, then waits for it. A thread
    /// that does not finish within [`RETIRE_WAIT`] is detached (it exits on its own at its
    /// next stop check).
    async fn retire(self) {
        self.stop.store(true, Ordering::Release);
        let Self {
            commands, handle, ..
        } = self;
        drop(commands);
        if let Some(handle) = handle {
            let joined = tokio::task::spawn_blocking(move || handle.join());
            if tokio::time::timeout(RETIRE_WAIT, joined).await.is_err() {
                tracing::warn!("video thread did not stop in time; detaching it");
            }
        }
    }
}

/// Output the worker could not deliver, kept so a lost parameter set can be replayed.
#[derive(Debug, Default)]
struct Delivery {
    config: Option<EncodedVideo>,
    config_lost: bool,
    /// Set after any drop: predicted frames are useless until the next keyframe.
    awaiting_idr: bool,
    dropped: u64,
}

impl Delivery {
    /// Books a unit the session did not take and asks for an IDR.
    fn drop_unit(&mut self, keys: &mut KeyframeSchedule) {
        self.dropped += 1;
        self.awaiting_idr = true;
        keys.request();
    }
}

fn video_thread(
    cfg: &Config,
    display: DisplayInfo,
    commands: &Receiver<WorkerCommand>,
    out: &Sender<EncodedVideo>,
    stop: &AtomicBool,
) -> Result<(), MediaError> {
    pin_to_core(cfg.media.encoder_core);
    let settings = EncoderSettings::for_display(cfg, display);
    let (stream_w, stream_h) = (display.width_px, display.height_px);
    if settings.width != stream_w || settings.height != stream_h {
        tracing::warn!(
            stream_width = stream_w,
            stream_height = stream_h,
            width = settings.width,
            height = settings.height,
            "odd display size rounded down to even for the encoder"
        );
    }
    let mode = OutputMode {
        width: settings.width,
        height: settings.height,
        fps: settings.fps,
    };
    let mut source = capture::make_source(
        cfg.media.capture,
        mode,
        &cfg.media.wayland_display,
        cfg.media.xdg_runtime_dir.as_deref(),
    )?;
    let mut encoder = make_encoder(cfg, display)?;
    tracing::info!(
        capture = source.name(),
        encoder = encoder.name(),
        width = settings.width,
        height = settings.height,
        fps = settings.fps,
        bitrate_kbps = settings.bitrate_kbps,
        "video pipeline started"
    );
    run_loop(
        &settings,
        source.as_mut(),
        encoder.as_mut(),
        commands,
        out,
        stop,
    )
}

/// Rate-limits the "captured size does not fit" warning.
#[derive(Debug, Default)]
struct MismatchLog {
    last_us: Option<u64>,
}

impl MismatchLog {
    /// `true` when the warning should be logged at `now_us`.
    fn should_log(&mut self, now_us: u64) -> bool {
        match self.last_us {
            Some(last) if now_us.saturating_sub(last) < MISMATCH_LOG_EVERY_US => false,
            _ => {
                self.last_us = Some(now_us);
                true
            }
        }
    }
}

/// The frame loop of one worker. Returns `Ok` when the worker is stopped or the session
/// ends, and `Err` when capture or encoding fails (the supervisor then restarts it).
fn run_loop(
    settings: &EncoderSettings,
    source: &mut dyn FrameSource,
    encoder: &mut dyn H264Encoder,
    commands: &Receiver<WorkerCommand>,
    out: &Sender<EncodedVideo>,
    stop: &AtomicBool,
) -> Result<(), MediaError> {
    let epoch = Instant::now();
    let mut pacer = FramePacer::new(settings.fps);
    let frame_wait = Duration::from_micros(pacer.interval_us());
    // Periodic IDRs come from the encoder's own GOP setting; this schedule carries only
    // explicit requests (car request, resume, dropped frame), so it has no interval.
    let mut keys = KeyframeSchedule::new(0);
    keys.request();
    let mut i420 = I420Buffer::new();
    // The last picture handed to the encoder stays in `i420` and is re-encoded while the
    // screen is idle, so a pending IDR and the newest frame of a lagging encoder still go out.
    let mut have_picture = false;
    // Encoder calls so far, and the calls whose frame is known to be out (`emitted`).
    // `newest_real` is the call index of the last captured frame.
    let mut submitted: u64 = 0;
    let mut emitted: u64 = 0;
    let mut newest_real: u64 = 0;
    let mut units: Vec<EncodedVideo> = Vec::with_capacity(4);
    let mut delivery = Delivery::default();
    let mut paused = false;
    let mut mismatch = MismatchLog::default();

    loop {
        loop {
            match commands.try_recv() {
                Ok(WorkerCommand::Stop) | Err(TryRecvError::Disconnected) => return Ok(()),
                Ok(WorkerCommand::Start(_)) => {}
                Ok(WorkerCommand::Bitrate(kbps)) => {
                    if let Err(e) = encoder.set_bitrate(kbps) {
                        tracing::warn!(error = %e, "bitrate change refused");
                    }
                }
                Ok(WorkerCommand::ForceKeyframe) => keys.request(),
                Ok(WorkerCommand::Pause) => paused = true,
                Ok(WorkerCommand::Resume) => {
                    paused = false;
                    keys.request();
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if stop.load(Ordering::Acquire) || out.is_closed() {
            return Ok(());
        }
        if paused {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        if out.capacity() == 0 {
            // The session is not taking frames: capture and encoding wait, and the next
            // frame that does get through is an IDR.
            keys.request();
            std::thread::sleep(frame_wait);
            continue;
        }
        let now = micros_since(epoch);
        if !pacer.due(now) {
            let wait = pacer.wait_us(now).clamp(200, 20_000);
            std::thread::sleep(Duration::from_micros(wait));
            continue;
        }

        let force = keys.wants_key() && encoder.keyframe_available();
        let capture_wait =
            capture_timeout(have_picture && force, emitted < newest_real, frame_wait);
        let mut captured = false;
        let mut failure: Option<MediaError> = None;
        let mut mismatched: Option<(u32, u32)> = None;
        units.clear();
        source.next_frame(capture_wait, &mut |frame, flip| {
            if failure.is_some() || captured {
                return;
            }
            let Some(fitted) = fit_frame(&frame, flip, settings) else {
                mismatched = Some((frame.width, frame.height));
                return;
            };
            match encode_one(&fitted, flip, &mut i420, encoder, force, &mut units) {
                Ok(()) => {
                    have_picture = true;
                    keys.advance(force);
                    submitted += 1;
                    newest_real = submitted;
                    captured = true;
                }
                Err(e) => failure = Some(e),
            }
        })?;
        if let Some(e) = failure {
            return Err(e);
        }
        if let Some((width, height)) = mismatched
            && mismatch.should_log(now)
        {
            tracing::warn!(
                captured_width = width,
                captured_height = height,
                expected_width = settings.width,
                expected_height = settings.height,
                "captured frames are smaller than the encoder size; dropping them"
            );
        }
        if !captured && have_picture {
            // Idle: repeat the last picture to carry a pending IDR, or to push out a frame
            // the encoder still holds (ffmpeg emits a frame when the next one arrives).
            let want_key = keys.wants_key() && encoder.keyframe_available();
            if want_key || emitted < newest_real {
                let picture = i420.as_frame(micros_since(epoch))?;
                encoder.encode(&picture, want_key, &mut units)?;
                keys.advance(want_key);
                submitted += 1;
            }
        }
        emitted += units
            .iter()
            .filter(|u| matches!(u, EncodedVideo::Frame { .. }))
            .count() as u64;
        if units.is_empty() {
            continue;
        }
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !deliver(units.drain(..), out, &mut delivery, &mut keys) {
            return Ok(());
        }
        if delivery.dropped > 0 && delivery.dropped % 300 == 1 {
            tracing::debug!(dropped = delivery.dropped, "session is not keeping up");
        }
    }
}

/// How long to wait for a new captured frame in one iteration of the frame loop.
///
/// * `idr_ready`: an IDR is pending, the encoder can make one and a picture is stored. No
///   wait: the IDR is made from a new frame if one is ready, else from the stored picture
///   (spec 03 section 8.5: at once).
/// * `encoder_lagging`: the encoder still holds the newest captured frame. One frame
///   interval, after which a duplicate pushes it out.
/// * otherwise [`IDLE_CAPTURE_WAIT`], so commands are polled at least that often.
fn capture_timeout(idr_ready: bool, encoder_lagging: bool, frame_wait: Duration) -> Duration {
    if idr_ready {
        Duration::ZERO
    } else if encoder_lagging {
        frame_wait
    } else {
        IDLE_CAPTURE_WAIT
    }
}

/// The part of a captured frame that the encoder uses: the top-left `width` x `height`
/// region of the picture. `None` when the capture is smaller than the encoder size.
///
/// `flip` says the frame is y-inverted (the first row in memory is the bottom row of the
/// picture). The top rows of the picture are then the last rows in memory, so the crop
/// starts `frame.height - height` rows into the buffer.
fn fit_frame<'a>(
    frame: &VideoFrame<'a>,
    flip: bool,
    settings: &EncoderSettings,
) -> Option<VideoFrame<'a>> {
    if frame.width < settings.width || frame.height < settings.height {
        return None;
    }
    let skipped_rows = if flip {
        (frame.height - settings.height) as usize
    } else {
        0
    };
    let data = frame.data.get(skipped_rows.checked_mul(frame.stride)?..)?;
    VideoFrame::new(
        frame.format,
        settings.width,
        settings.height,
        frame.stride,
        data,
        frame.pts_us,
    )
    .ok()
}

/// Converts one captured frame and runs the encoder on it.
fn encode_one(
    frame: &VideoFrame<'_>,
    flip: bool,
    i420: &mut I420Buffer,
    encoder: &mut dyn H264Encoder,
    force: bool,
    units: &mut Vec<EncodedVideo>,
) -> Result<(), MediaError> {
    to_i420(frame, flip, i420)?;
    let picture = i420.as_frame(frame.pts_us)?;
    encoder.encode(&picture, force, units)
}

/// Sends encoder output without blocking. Returns `false` when the session is gone.
///
/// A unit that does not fit is dropped and an IDR is requested. Until a keyframe gets
/// through, every predicted frame is discarded as well, because it references a picture
/// the session never received (spec 03 section 8.2 rule 7).
fn deliver(
    units: std::vec::Drain<'_, EncodedVideo>,
    out: &Sender<EncodedVideo>,
    delivery: &mut Delivery,
    keys: &mut KeyframeSchedule,
) -> bool {
    for unit in units {
        match unit {
            EncodedVideo::Config { .. } => {
                delivery.config = Some(unit.clone());
                match out.try_send(unit) {
                    Ok(()) => delivery.config_lost = false,
                    Err(TrySendError::Closed(_)) => return false,
                    Err(TrySendError::Full(_)) => {
                        delivery.config_lost = true;
                        delivery.drop_unit(keys);
                    }
                }
            }
            EncodedVideo::Frame { keyframe, .. } => {
                if !keyframe && delivery.awaiting_idr {
                    delivery.dropped += 1;
                    continue;
                }
                // A lost parameter set must be repeated before the next picture the
                // decoder can use; an IDR is the only safe point to replay it.
                if keyframe
                    && delivery.config_lost
                    && let Some(cfg) = delivery.config.clone()
                {
                    match out.try_send(cfg) {
                        Ok(()) => delivery.config_lost = false,
                        Err(TrySendError::Closed(_)) => return false,
                        Err(TrySendError::Full(_)) => {
                            delivery.drop_unit(keys);
                            continue;
                        }
                    }
                }
                if delivery.config_lost {
                    delivery.drop_unit(keys);
                    continue;
                }
                match out.try_send(unit) {
                    Ok(()) => {
                        if keyframe {
                            delivery.awaiting_idr = false;
                        }
                    }
                    Err(TrySendError::Full(_)) => delivery.drop_unit(keys),
                    Err(TrySendError::Closed(_)) => return false,
                }
            }
        }
    }
    true
}

fn micros_since(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Pins the calling thread to one CPU core (Linux only; a no-op elsewhere).
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn pin_to_core(core: Option<usize>) {
    let Some(core) = core else { return };
    if core >= libc::CPU_SETSIZE as usize {
        tracing::warn!(core, "encoder core is beyond the CPU set; not pinned");
        return;
    }
    // SAFETY: `set` is a zeroed cpu_set_t that we fill with CPU_SET before use, and
    // sched_setaffinity(0, ..) only affects the calling thread.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(core, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
            tracing::warn!(core, "could not pin the encoder thread");
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn pin_to_core(_core: Option<usize>) {}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc as std_mpsc;

    use bytes::Bytes;
    use carlink_core::media::PixelFormat;

    use super::*;

    const W: u32 = 4;
    const H: u32 = 4;

    fn key_unit(pts_us: u64) -> EncodedVideo {
        EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            keyframe: true,
            pts_us,
        }
    }

    fn p_unit(pts_us: u64) -> EncodedVideo {
        EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 0, 1, 0x41]),
            keyframe: false,
            pts_us,
        }
    }

    #[test]
    fn delivery_drops_without_blocking_when_full() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EncodedVideo>(1);
        let mut delivery = Delivery::default();
        let mut keys = KeyframeSchedule::new(0);
        let mut batch = vec![key_unit(1), p_unit(2), p_unit(3)];
        assert!(deliver(batch.drain(..), &tx, &mut delivery, &mut keys));
        assert_eq!(delivery.dropped, 2);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn predicted_frames_are_discarded_after_a_drop_until_an_idr() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EncodedVideo>(1);
        let mut delivery = Delivery::default();
        let mut keys = KeyframeSchedule::new(0);
        // Queue full: the predicted frame is dropped and an IDR is requested.
        tx.try_send(key_unit(0)).unwrap();
        let mut batch = vec![p_unit(1)];
        assert!(deliver(batch.drain(..), &tx, &mut delivery, &mut keys));
        assert!(delivery.awaiting_idr);
        assert!(keys.wants_key());
        rx.try_recv().unwrap();
        // Room again: the next predicted frame is still discarded, the IDR goes out.
        let mut batch = vec![p_unit(2), key_unit(3)];
        assert!(deliver(batch.drain(..), &tx, &mut delivery, &mut keys));
        assert!(!delivery.awaiting_idr);
        assert!(matches!(
            rx.try_recv().unwrap(),
            EncodedVideo::Frame {
                keyframe: true,
                pts_us: 3,
                ..
            }
        ));
        assert!(rx.try_recv().is_err(), "the predicted frame was not sent");
    }

    #[test]
    fn delivery_reports_a_closed_session() {
        let (tx, rx) = tokio::sync::mpsc::channel::<EncodedVideo>(1);
        drop(rx);
        let mut delivery = Delivery::default();
        let mut keys = KeyframeSchedule::new(0);
        let mut batch = vec![key_unit(0)];
        assert!(!deliver(batch.drain(..), &tx, &mut delivery, &mut keys));
    }

    #[test]
    fn lost_config_is_replayed_on_the_next_idr() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EncodedVideo>(2);
        let config = EncodedVideo::Config {
            sps: Bytes::from_static(&[0x67, 1, 2, 3]),
            pps: Bytes::from_static(&[0x68, 1]),
        };
        let mut delivery = Delivery::default();
        let mut keys = KeyframeSchedule::new(0);
        // Fill the queue, then offer a config that cannot fit.
        tx.try_send(key_unit(0)).unwrap();
        tx.try_send(key_unit(1)).unwrap();
        let mut batch = vec![config.clone()];
        assert!(deliver(batch.drain(..), &tx, &mut delivery, &mut keys));
        assert!(delivery.config_lost);
        rx.try_recv().unwrap();
        rx.try_recv().unwrap();
        // The next IDR is preceded by the replayed configuration.
        let mut batch = vec![key_unit(2)];
        assert!(deliver(batch.drain(..), &tx, &mut delivery, &mut keys));
        assert!(!delivery.config_lost);
        assert_eq!(rx.try_recv().unwrap(), config);
        assert!(matches!(
            rx.try_recv().unwrap(),
            EncodedVideo::Frame { keyframe: true, .. }
        ));
    }

    #[test]
    fn restart_backoff_grows_and_is_capped() {
        let mut policy = RestartPolicy::default();
        let short = Duration::from_secs(1);
        let delays: Vec<Duration> = (0..5).map(|_| policy.next_delay(short)).collect();
        assert_eq!(
            delays,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(5),
                Duration::from_secs(10),
                Duration::from_secs(10),
            ]
        );
    }

    #[test]
    fn a_healthy_run_resets_the_backoff() {
        let mut policy = RestartPolicy::default();
        policy.next_delay(Duration::ZERO);
        policy.next_delay(Duration::ZERO);
        assert_eq!(
            policy.next_delay(HEALTHY_RUN),
            Duration::from_secs(1),
            "a run of at least 30 s starts the backoff again"
        );
        policy.reset();
        assert_eq!(policy.next_delay(Duration::ZERO), Duration::from_secs(1));
    }

    #[test]
    fn mismatch_warning_is_repeated_every_ten_seconds() {
        let mut log = MismatchLog::default();
        assert!(log.should_log(0));
        assert!(!log.should_log(5_000_000));
        assert!(log.should_log(10_000_000));
    }

    #[test]
    fn oversized_captures_are_cropped_to_the_encoder_size() {
        let settings = EncoderSettings {
            width: 2,
            height: 2,
            fps: 30,
            bitrate_kbps: 1000,
            keyframe_interval: 0,
            threads: 1,
        };
        let data = vec![0u8; 4 * 4 * 4];
        let big = VideoFrame::new(PixelFormat::Xrgb8888, 4, 4, 16, &data, 9).unwrap();
        let cropped = fit_frame(&big, false, &settings).unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(cropped.stride, 16);
        let small = VideoFrame::new(PixelFormat::Xrgb8888, 1, 1, 4, &data[..4], 0).unwrap();
        assert!(fit_frame(&small, false, &settings).is_none());
        assert!(fit_frame(&small, true, &settings).is_none());
    }

    #[test]
    fn a_y_inverted_capture_is_cropped_from_the_top_of_the_picture() {
        let settings = EncoderSettings {
            width: 2,
            height: 2,
            fps: 30,
            bitrate_kbps: 1000,
            keyframe_interval: 0,
            threads: 1,
        };
        // 4x4, every pixel of memory row `r` has the grey value 40 * (r + 1). The frame is
        // y-inverted: memory row 3 is the top row of the picture.
        let mut data = vec![0u8; 4 * 4 * 4];
        for (row, bytes) in data.as_chunks_mut::<16>().0.iter_mut().enumerate() {
            bytes.fill(40 * (row as u8 + 1));
        }
        let big = VideoFrame::new(PixelFormat::Xrgb8888, 4, 4, 16, &data, 9).unwrap();

        let upright = fit_frame(&big, false, &settings).unwrap();
        assert_eq!(
            upright.data[0], 40,
            "upright: the crop starts at memory row 0"
        );

        let cropped = fit_frame(&big, true, &settings).unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(cropped.data.len(), 2 * 16, "memory rows 2 and 3 remain");
        assert_eq!(cropped.data[0], 120);
        assert_eq!(cropped.data[16], 160);

        // Converted with the flip, picture row 0 is memory row 3 (the brightest) and
        // picture row 1 is memory row 2.
        let mut i420 = I420Buffer::new();
        to_i420(&cropped, true, &mut i420).unwrap();
        let picture = i420.as_frame(0).unwrap();
        let top = picture.data[0];
        let second = picture.data[picture.stride];
        assert!(top > second, "top row {top} must be brighter than {second}");
        // The same picture built upright (top row 160, then 120) converts identically.
        let mut upright_data = vec![160u8; 8];
        upright_data.extend_from_slice(&[120u8; 8]);
        let expected = VideoFrame::new(PixelFormat::Xrgb8888, 2, 2, 8, &upright_data, 0).unwrap();
        let mut reference = I420Buffer::new();
        to_i420(&expected, false, &mut reference).unwrap();
        assert_eq!(picture.data, reference.as_frame(0).unwrap().data);
    }

    #[test]
    fn capture_wait_depends_on_what_is_pending() {
        let interval = Duration::from_millis(33);
        assert_eq!(capture_timeout(true, false, interval), Duration::ZERO);
        assert_eq!(capture_timeout(true, true, interval), Duration::ZERO);
        assert_eq!(capture_timeout(false, true, interval), interval);
        assert_eq!(capture_timeout(false, false, interval), IDLE_CAPTURE_WAIT);
        assert!(IDLE_CAPTURE_WAIT <= Duration::from_millis(20));
    }

    fn idle_supervisor() -> Supervisor {
        let (out, _out_rx) = tokio::sync::mpsc::channel(1);
        let (ends, _ends_rx) = tokio::sync::mpsc::unbounded_channel();
        Supervisor::new(Arc::new(Config::default()), out, ends)
    }

    #[tokio::test]
    async fn the_supervisor_keeps_pause_and_bitrate_for_a_restarted_worker() {
        let mut sup = idle_supervisor();
        assert_eq!(sup.replay_commands().count(), 0);

        sup.note(WorkerCommand::Bitrate(3000));
        sup.note(WorkerCommand::ForceKeyframe);
        sup.note(WorkerCommand::Pause);
        sup.note(WorkerCommand::Bitrate(1500));
        assert_eq!(
            sup.replay_commands().collect::<Vec<_>>(),
            vec![WorkerCommand::Bitrate(1500), WorkerCommand::Pause],
            "the newest bitrate first, then the pause"
        );

        sup.note(WorkerCommand::Resume);
        assert_eq!(
            sup.replay_commands().collect::<Vec<_>>(),
            vec![WorkerCommand::Bitrate(1500)]
        );

        // A stop ends the session: nothing is carried into the next one.
        sup.note(WorkerCommand::Pause);
        sup.stop().await;
        assert!(!sup.paused);
        assert_eq!(sup.bitrate_kbps, None);
        assert_eq!(sup.replay_commands().count(), 0);
    }

    #[tokio::test]
    async fn a_new_session_starts_unpaused_with_the_configured_bitrate() {
        let mut cfg = Config::default();
        cfg.media.capture = carlink_core::config::CaptureBackend::TestPattern;
        let (out, _out_rx) = tokio::sync::mpsc::channel(4);
        let (ends, _ends_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut sup = Supervisor::new(Arc::new(cfg), out, ends);
        sup.note(WorkerCommand::Pause);
        sup.note(WorkerCommand::Bitrate(900));
        sup.start(DisplayInfo::new(64, 32, 30)).await;
        assert!(!sup.paused);
        assert_eq!(sup.bitrate_kbps, None);
        sup.note(WorkerCommand::Pause);
        assert_eq!(
            sup.replay_commands().collect::<Vec<_>>(),
            vec![WorkerCommand::Pause]
        );
        sup.shutdown().await;
    }

    /// Frame source that hands out `budget` frames, then reports an idle screen.
    struct FakeSource {
        budget: u32,
        taken: Arc<AtomicUsize>,
        /// When the last frame was handed out.
        taken_at: Arc<Mutex<Option<Instant>>>,
        data: Vec<u8>,
    }

    impl FrameSource for FakeSource {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn next_frame(
            &mut self,
            timeout: Duration,
            f: &mut dyn FnMut(VideoFrame<'_>, bool),
        ) -> Result<bool, MediaError> {
            if self.budget == 0 {
                // Like a real source on a static screen: the whole timeout passes.
                if !timeout.is_zero() {
                    std::thread::sleep(timeout);
                }
                return Ok(false);
            }
            self.budget -= 1;
            self.taken.fetch_add(1, Ordering::SeqCst);
            *self.taken_at.lock().unwrap() = Some(Instant::now());
            let frame = VideoFrame::new(PixelFormat::Xrgb8888, W, H, W as usize * 4, &self.data, 1)
                .map_err(|e| MediaError::InvalidFrame(e.to_string()))?;
            f(frame, false);
            Ok(true)
        }
    }

    /// Encoder that emits a configuration and an IDR on the first picture or when forced,
    /// and records the force flag of every call.
    struct FakeEncoder {
        calls: Arc<Mutex<Vec<bool>>>,
        first: bool,
    }

    impl H264Encoder for FakeEncoder {
        fn encode(
            &mut self,
            frame: &VideoFrame<'_>,
            force_keyframe: bool,
            out: &mut Vec<EncodedVideo>,
        ) -> Result<(), MediaError> {
            self.calls.lock().unwrap().push(force_keyframe);
            let key = force_keyframe || self.first;
            if self.first {
                out.push(EncodedVideo::Config {
                    sps: Bytes::from_static(&[0x67, 1]),
                    pps: Bytes::from_static(&[0x68, 1]),
                });
                self.first = false;
            }
            out.push(EncodedVideo::Frame {
                data: Bytes::from_static(&[0, 0, 0, 1, 0x41]),
                keyframe: key,
                pts_us: frame.pts_us,
            });
            Ok(())
        }

        fn set_bitrate(&mut self, _kbps: u32) -> Result<(), MediaError> {
            Ok(())
        }

        fn name(&self) -> &'static str {
            "fake"
        }
    }

    /// Encoder with the one-frame lag of the ffmpeg back end: the frame of call N comes
    /// out during call N + 1. The first frame is an IDR.
    struct LaggingEncoder {
        held: Option<EncodedVideo>,
        first: bool,
    }

    impl H264Encoder for LaggingEncoder {
        fn encode(
            &mut self,
            frame: &VideoFrame<'_>,
            force_keyframe: bool,
            out: &mut Vec<EncodedVideo>,
        ) -> Result<(), MediaError> {
            if let Some(previous) = self.held.take() {
                out.push(previous);
            }
            self.held = Some(EncodedVideo::Frame {
                data: Bytes::from_static(&[0, 0, 0, 1, 0x41]),
                keyframe: force_keyframe || self.first,
                pts_us: frame.pts_us,
            });
            self.first = false;
            Ok(())
        }

        fn set_bitrate(&mut self, _kbps: u32) -> Result<(), MediaError> {
            Ok(())
        }

        fn name(&self) -> &'static str {
            "lagging"
        }
    }

    fn loop_settings() -> EncoderSettings {
        EncoderSettings {
            width: W,
            height: H,
            fps: 100,
            bitrate_kbps: 1000,
            keyframe_interval: 0,
            threads: 1,
        }
    }

    struct Harness {
        commands: std_mpsc::Sender<WorkerCommand>,
        out: tokio::sync::mpsc::Receiver<EncodedVideo>,
        calls: Arc<Mutex<Vec<bool>>>,
        taken: Arc<AtomicUsize>,
        taken_at: Arc<Mutex<Option<Instant>>>,
        thread: JoinHandle<Result<(), MediaError>>,
    }

    fn run_fake(budget: u32, capacity: usize) -> Harness {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let encoder = FakeEncoder {
            calls: calls.clone(),
            first: true,
        };
        run_fake_with(budget, capacity, encoder, calls)
    }

    fn run_fake_with(
        budget: u32,
        capacity: usize,
        mut encoder: impl H264Encoder + 'static,
        calls: Arc<Mutex<Vec<bool>>>,
    ) -> Harness {
        let (commands, cmd_rx) = std_mpsc::channel();
        let (out_tx, out) = tokio::sync::mpsc::channel(capacity);
        let taken = Arc::new(AtomicUsize::new(0));
        let taken_at = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let mut source = FakeSource {
            budget,
            taken: taken.clone(),
            taken_at: taken_at.clone(),
            data: vec![0u8; (W * H * 4) as usize],
        };
        let thread = std::thread::spawn(move || {
            run_loop(
                &loop_settings(),
                &mut source,
                &mut encoder,
                &cmd_rx,
                &out_tx,
                &stop,
            )
        });
        Harness {
            commands,
            out,
            calls,
            taken,
            taken_at,
            thread,
        }
    }

    /// Waits for the next unit of the session, up to `timeout`.
    fn next_unit(
        rx: &mut tokio::sync::mpsc::Receiver<EncodedVideo>,
        timeout: Duration,
    ) -> Option<EncodedVideo> {
        let deadline = Instant::now() + timeout;
        loop {
            match rx.try_recv() {
                Ok(unit) => return Some(unit),
                Err(_) if Instant::now() >= deadline => return None,
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    fn is_key(unit: &EncodedVideo) -> bool {
        matches!(unit, EncodedVideo::Frame { keyframe: true, .. })
    }

    #[test]
    fn forced_keyframe_on_an_idle_screen_is_produced() {
        let mut h = run_fake(1, 16);
        let first = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        assert!(matches!(first, EncodedVideo::Config { .. }));
        assert!(is_key(
            &next_unit(&mut h.out, Duration::from_secs(3)).unwrap()
        ));
        // The screen does not change any more: the request must still produce an IDR.
        h.commands.send(WorkerCommand::ForceKeyframe).unwrap();
        let idr = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        assert!(is_key(&idr));
        assert!(h.calls.lock().unwrap().contains(&true));
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[test]
    fn a_forced_keyframe_on_an_idle_screen_arrives_within_50_ms() {
        let mut h = run_fake(1, 16);
        assert!(matches!(
            next_unit(&mut h.out, Duration::from_secs(3)).unwrap(),
            EncodedVideo::Config { .. }
        ));
        assert!(is_key(
            &next_unit(&mut h.out, Duration::from_secs(3)).unwrap()
        ));
        for round in 0..3 {
            // Let the loop settle into its idle wait, at a different phase each round.
            std::thread::sleep(Duration::from_millis(40 + 7 * round));
            assert!(h.out.try_recv().is_err(), "an idle screen sends nothing");
            let asked = Instant::now();
            h.commands.send(WorkerCommand::ForceKeyframe).unwrap();
            let idr = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
            let took = asked.elapsed();
            assert!(is_key(&idr));
            assert!(
                took < Duration::from_millis(50),
                "round {round}: the IDR took {took:?}"
            );
        }
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[test]
    fn a_lagging_encoder_is_flushed_within_three_frame_intervals() {
        let encoder = LaggingEncoder {
            held: None,
            first: true,
        };
        let mut h = run_fake_with(1, 16, encoder, Arc::new(Mutex::new(Vec::new())));
        // The only captured frame is still inside the encoder after its own call; the
        // duplicate that pushes it out must follow after one frame interval, not after an
        // idle capture timeout.
        let unit = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        let arrived = Instant::now();
        assert!(is_key(&unit));
        let taken_at = h.taken_at.lock().unwrap().expect("a frame was captured");
        let interval = Duration::from_micros(FramePacer::new(loop_settings().fps).interval_us());
        let took = arrived.duration_since(taken_at);
        assert!(
            took <= interval * 3,
            "the captured frame took {took:?} to come out (frame interval {interval:?})"
        );
        // Nothing else is pending: the duplicate stays in the encoder and the loop idles.
        assert!(next_unit(&mut h.out, Duration::from_millis(100)).is_none());
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[test]
    fn resume_on_an_idle_screen_starts_with_an_idr() {
        let mut h = run_fake(1, 16);
        // The configuration unit comes first, then the IDR of the first picture.
        let mut saw_key = false;
        for _ in 0..2 {
            saw_key |= is_key(&next_unit(&mut h.out, Duration::from_secs(3)).unwrap());
        }
        assert!(saw_key);
        h.commands.send(WorkerCommand::Pause).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        h.commands.send(WorkerCommand::Resume).unwrap();
        let unit = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        assert!(is_key(&unit));
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[test]
    fn a_full_session_queue_holds_capture_until_it_drains() {
        // One slot: the configuration fills it, the IDR that follows is dropped.
        let mut h = run_fake(u32::MAX, 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            h.taken.load(Ordering::SeqCst),
            1,
            "no capture while the queue is full"
        );
        assert_eq!(h.calls.lock().unwrap().len(), 1);
        // Drain: the next frame out is an IDR, never a predicted frame.
        let config = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        assert!(matches!(config, EncodedVideo::Config { .. }));
        let next = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        assert!(is_key(&next), "the dropped IDR is requested again");
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[test]
    fn a_stopped_worker_ends_its_loop() {
        let h = run_fake(u32::MAX, 16);
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[tokio::test]
    async fn video_pipeline_runs_with_the_test_pattern() {
        let mut cfg = Config::default();
        cfg.media.capture = carlink_core::config::CaptureBackend::TestPattern;
        cfg.media.encoder = carlink_core::config::EncoderBackend::External;
        // Without ffmpeg installed the worker fails; the supervisor retries after a
        // backoff, and the Stop below cancels the retry. The pipeline must end cleanly.
        let (req_tx, req_rx) = tokio::sync::mpsc::channel(4);
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(4);
        let (_handle, shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let task = tokio::spawn(run_video(Arc::new(cfg), req_rx, out_tx, shutdown));
        req_tx
            .send(VideoRequest::Start {
                display: DisplayInfo::new(64, 32, 30),
            })
            .await
            .unwrap();
        req_tx.send(VideoRequest::Stop).await.unwrap();
        drop(req_tx);
        let result = tokio::time::timeout(Duration::from_secs(10), task).await;
        assert!(
            result.is_ok(),
            "run_video must finish once its requests end"
        );
    }
}
