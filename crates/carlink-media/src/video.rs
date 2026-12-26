//! The video pipeline: capture, convert to I420, encode, hand to the session.
//!
//! [`run_video`] is the async side. It applies the car's [`VideoRequest`]s through
//! [`VideoControl`] and supervises one worker at a time. A worker is two threads:
//!
//! * the capture thread asks the compositor for a picture and hands it over ([`Feed`]). The
//!   next one is asked for in time for the next frame, whatever the encoder does;
//! * the encode thread (pinned to `media.encoder_core` when that is set) always takes the
//!   newest picture, converts what changed and encodes it. A picture that was not taken in
//!   time is replaced by a newer one.
//!
//! Output is sent with `try_send`: when the session cannot keep up, the frame is dropped, the
//! following predicted frames are discarded and the next frame is forced to an IDR, so
//! latency never builds up.
//!
//! Keyframes are never lost to an idle screen: a pending IDR request is kept until a frame
//! has really been encoded, and while the screen is still the last picture is encoded
//! again with the IDR flag. A worker that fails (compositor gone, encoder crashed) is
//! restarted with a backoff; a `Stop` from the car cancels the retry. The restarted worker
//! is given the session's bitrate and pause state again.
//!
//! When the car shows our screen in another part of the same stream, the encoder goes on:
//! only the capture is opened again, at the new size, and the stream continues with an IDR.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use carlink_core::config::{CarPlayVideoConfig, Config};
use carlink_core::media::{DisplayInfo, EncodedVideo, VideoFrame, VideoRequest};
use carlink_core::pictures::PictureMeter;
use carlink_core::shutdown::Shutdown;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Sender, UnboundedSender};

use crate::capture::{self, CapturedFrame, Damage, FrameSource, OutputMode};
use crate::convert::Canvas;
use crate::encoder::{EncoderSettings, H264Encoder, make_encoder};
use crate::error::MediaError;
use crate::pacing::{
    CapturePacer, KeyframeSchedule, VideoControl, VideoReport, VideoTimers, WorkerCommand,
    frame_interval_us,
};
use crate::priority::set_nice;

/// Delays before a failed worker is started again, in order; the last one repeats. Short at
/// first: when the car starts the Pi, the compositor is ready a moment after the car.
const RESTART_BACKOFF: [Duration; 9] = [
    Duration::from_millis(300),
    Duration::from_millis(300),
    Duration::from_millis(400),
    Duration::from_millis(500),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
/// A worker that ran at least this long before failing starts the backoff again.
const HEALTHY_RUN: Duration = Duration::from_secs(30);
/// How long a stopped worker may take to leave its thread before it is detached.
const RETIRE_WAIT: Duration = Duration::from_secs(2);
/// How often a stopping worker is checked.
const RETIRE_POLL: Duration = Duration::from_millis(5);
/// Longest wait for a screen change on an idle screen. Commands from the car are polled
/// between waits, so this bounds how late a keyframe request or a pause is seen.
const IDLE_CAPTURE_WAIT: Duration = Duration::from_millis(20);
/// How long a paused worker sleeps between two looks at its commands.
const PAUSE_POLL: Duration = Duration::from_millis(20);
/// Nice value of the encode and the capture thread: before the apps, which only make the next picture late,
/// and behind the sound, where a late packet is a hole.
const ENCODE_NICE: i32 = -5;
/// While the compositor has no socket yet, it is looked for this often, for this long. An
/// attempt that finds none costs next to nothing.
const COMPOSITOR_POLL: Duration = Duration::from_millis(200);
const COMPOSITOR_WAIT: Duration = Duration::from_secs(60);
/// Pictures a second without a car, as in deploy/bin/wait-wayland.
const STANDBY_FPS: u32 = 30;
/// Longest wait for the compositor before the first request of the car is taken.
const FIT_WAIT: Duration = Duration::from_secs(3);
/// Interval of the "captured frame does not fit" warning, in microseconds.
const MISMATCH_LOG_EVERY_US: u64 = 10_000_000;

/// Runs the video pipeline until shutdown or until the request channel closes. `meter`
/// counts how smoothly the picture moves.
pub async fn run_video(
    cfg: Arc<Config>,
    requests: tokio::sync::mpsc::Receiver<VideoRequest>,
    out: Sender<EncodedVideo>,
    meter: Arc<PictureMeter>,
    shutdown: Shutdown,
) -> Result<(), MediaError> {
    let media = cfg.media.clone();
    let fit = move |mode, wanted: &dyn Fn() -> bool| capture::fit_output(&media, mode, wanted);
    run_video_with(cfg, requests, out, meter, shutdown, fit).await
}

/// [`run_video`], with what sets the size of the output.
async fn run_video_with(
    cfg: Arc<Config>,
    mut requests: tokio::sync::mpsc::Receiver<VideoRequest>,
    out: Sender<EncodedVideo>,
    meter: Arc<PictureMeter>,
    mut shutdown: Shutdown,
    fit: impl FnOnce(OutputMode, &dyn Fn() -> bool) -> Result<(), MediaError> + Send + 'static,
) -> Result<(), MediaError> {
    let (ends_tx, mut ends_rx) = tokio::sync::mpsc::unbounded_channel::<WorkerEnd>();
    // Before the first request is taken: the size the car wants has to come last.
    let standby = standby_mode(&cfg);
    tokio::select! {
        () = shutdown.wait() => return Ok(()),
        () = fit_first(move |wanted| fit(standby, wanted), FIT_WAIT) => {}
    }
    let mut sup = Supervisor::new(cfg, out, ends_tx);
    sup.meter = meter;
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

/// The compositor output without a car: what a car with the standby size will want, so that
/// its first picture changes nothing.
fn standby_mode(cfg: &Config) -> OutputMode {
    let standby = DisplayInfo::new(cfg.shell.dev_width, cfg.shell.dev_height, STANDBY_FPS);
    output_mode(&EncoderSettings::for_display(cfg, standby), standby)
}

/// The compositor outlives this daemon, so its output may still have the size of another
/// session, while the shell and Android are laid out for the standby size. `fit` sets it, on
/// a thread of its own. After `wait` it is left behind, and must not set it any more.
async fn fit_first(
    fit: impl FnOnce(&dyn Fn() -> bool) -> Result<(), MediaError> + Send + 'static,
    wait: Duration,
) {
    let wanted = Arc::new(AtomicBool::new(true));
    let (done, end) = tokio::sync::oneshot::channel();
    let still = wanted.clone();
    let thread = std::thread::Builder::new()
        .name("carlink-output".into())
        .spawn(move || {
            let _ = done.send(fit(&|| still.load(Ordering::Acquire)));
        });
    if let Err(e) = thread {
        tracing::warn!(error = %e, "no thread for the size of the output");
        return;
    }
    match tokio::time::timeout(wait, end).await {
        Ok(Ok(Ok(()))) => {}
        // It gets the size of the last car when it starts (deploy/bin/wait-wayland).
        Ok(Ok(Err(e))) => tracing::info!(error = %e, "the output keeps its size for now"),
        Ok(Err(_)) => tracing::error!("setting the size of the output ended early"),
        Err(_) => {
            wanted.store(false, Ordering::Release);
            tracing::warn!("the compositor is slow; the output keeps its size for now");
        }
    }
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
    /// Since when the compositor has not been there.
    absent_since: Option<Instant>,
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

    /// The compositor is not there at `now`. The pause until the next look, `None` when it
    /// has been away for so long that the usual delays apply.
    fn compositor_absent(&mut self, now: Instant) -> Option<Duration> {
        let since = *self.absent_since.get_or_insert(now);
        (now.duration_since(since) < COMPOSITOR_WAIT).then_some(COMPOSITOR_POLL)
    }

    /// Forgets earlier failures; used when the car starts a new session.
    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Owns the worker thread and everything that starts or restarts it.
struct Supervisor {
    cfg: Arc<Config>,
    out: Sender<EncodedVideo>,
    ends: UnboundedSender<WorkerEnd>,
    meter: Arc<PictureMeter>,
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
            meter: Arc::default(),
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

    /// A `Start` from the car: a new session, so earlier failures are forgotten. When only
    /// the place of our screen in the running stream is new, the worker keeps its encoder,
    /// and with it the bitrate.
    async fn start(&mut self, display: DisplayInfo) {
        self.policy.reset();
        let same_stream = self.display.is_some_and(|old| {
            EncoderSettings::for_display(&self.cfg, old)
                == EncoderSettings::for_display(&self.cfg, display)
        });
        if same_stream && self.worker.as_ref().is_some_and(Worker::is_running) {
            self.paused = false;
            self.display = Some(display);
            self.send(WorkerCommand::Start(display));
            return;
        }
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
                if e.is_compositor_absent() {
                    let first = self.policy.absent_since.is_none();
                    if let Some(pause) = self.policy.compositor_absent(Instant::now()) {
                        if first {
                            tracing::info!("the compositor is not there yet; waiting for it");
                        }
                        self.retry_at = Some(tokio::time::Instant::now() + pause);
                        return;
                    }
                } else {
                    self.policy.absent_since = None;
                }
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
            self.meter.clone(),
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
        meter: Arc<PictureMeter>,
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
                let result = catch_unwind(AssertUnwindSafe(|| {
                    video_thread(&cfg, display, &rx, &out, &thread_stop, meter)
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

    fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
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
            // Polled rather than joined on a blocking task: the runtime waits for its
            // blocking tasks when it shuts down, so a hung thread would hold up the daemon.
            let deadline = tokio::time::Instant::now() + RETIRE_WAIT;
            while !handle.is_finished() {
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!("video thread did not stop in time; detaching it");
                    return;
                }
                tokio::time::sleep(RETIRE_POLL).await;
            }
            // A panic was already caught and reported by the thread itself.
            let _ = handle.join();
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
    /// The pictures the session took, `true` for an IDR, until the loop has counted them.
    sent: Vec<bool>,
}

impl Delivery {
    /// Books a unit the session did not take and asks for an IDR.
    fn drop_unit(&mut self, keys: &mut KeyframeSchedule) {
        self.dropped += 1;
        self.awaiting_idr = true;
        keys.request();
    }

    /// The stream goes on with an IDR, and the parameter sets before it: the car may have
    /// a new decoder.
    fn start_again(&mut self, keys: &mut KeyframeSchedule) {
        self.config_lost = self.config.is_some();
        self.awaiting_idr = true;
        keys.request();
    }
}

/// The newest captured picture, on its way from the capture thread to the encode thread.
#[derive(Default)]
struct Feed {
    state: Mutex<FeedState>,
    changed: Condvar,
    meter: Arc<PictureMeter>,
}

#[derive(Default)]
struct FeedState {
    newest: Option<CapturedFrame>,
    /// Nothing can be sent at the moment, so nothing is captured.
    held: bool,
    /// The capture is to be opened again with this output.
    reopen: Option<OutputMode>,
    /// Counts the reopenings. A picture asked for before the last one is not used.
    round: u64,
    /// The encode thread has ended.
    stopped: bool,
    /// The capture thread has ended.
    ended: Option<MediaError>,
    /// For the timers: how long each captured picture took, and how many were replaced.
    waits_us: Vec<u64>,
    replaced: u32,
}

/// What the capture thread does next.
enum CaptureJob {
    Capture { round: u64 },
    Reopen(OutputMode),
    Held,
    Stop,
}

impl Feed {
    fn lock(&self) -> MutexGuard<'_, FeedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets the capture thread work, or keeps it from asking for more pictures.
    fn hold(&self, held: bool) {
        let mut state = self.lock();
        if state.held != held {
            state.held = held;
            self.changed.notify_all();
        }
    }

    /// Opens the capture again. Pictures of the old one are not used any more.
    fn reopen(&self, mode: OutputMode) {
        let mut state = self.lock();
        state.newest = None;
        state.round += 1;
        state.reopen = Some(mode);
        self.changed.notify_all();
    }

    fn stop(&self) {
        self.lock().stopped = true;
        self.changed.notify_all();
    }

    /// Takes the newest picture, waiting for one up to `timeout`. The error of the capture
    /// thread when it has ended.
    fn take(&self, timeout: Duration) -> Result<Option<CapturedFrame>, MediaError> {
        let nothing = |s: &mut FeedState| s.newest.is_none() && s.ended.is_none();
        let (mut state, _) = self
            .changed
            .wait_timeout_while(self.lock(), timeout, nothing)
            .unwrap_or_else(PoisonError::into_inner);
        match (state.newest.take(), state.ended.take()) {
            (Some(frame), ended) => {
                state.ended = ended;
                Ok(Some(frame))
            }
            (None, Some(error)) => Err(error),
            (None, None) => Ok(None),
        }
    }

    /// Moves the counts since the last call to `timers`.
    fn count_into(&self, timers: &mut VideoTimers) {
        let mut state = self.lock();
        state.waits_us.drain(..).for_each(|us| timers.captured(us));
        timers.replaced(std::mem::take(&mut state.replaced));
    }

    fn next_job(&self) -> CaptureJob {
        let mut state = self.lock();
        if state.held && !state.stopped && state.reopen.is_none() {
            state = self
                .changed
                .wait_timeout(state, PAUSE_POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if state.stopped {
            CaptureJob::Stop
        } else if let Some(mode) = state.reopen.take() {
            CaptureJob::Reopen(mode)
        } else if state.held {
            CaptureJob::Held
        } else {
            CaptureJob::Capture { round: state.round }
        }
    }

    /// Hands over a picture that was asked for in `round`. One that is still waiting is
    /// replaced; what had changed in it counts as changed in the new one.
    fn publish(&self, mut frame: CapturedFrame, round: u64, wait: Duration) {
        let mut state = self.lock();
        if round != state.round {
            return;
        }
        let wait = u64::try_from(wait.as_micros()).unwrap_or(u64::MAX);
        state.waits_us.push(wait);
        let most = covers_most(&frame);
        if most {
            self.meter.drawn(frame.drawn_at);
        }
        if let Some(old) = state.newest.take() {
            frame.damage.merge(old.damage);
            state.replaced += 1;
            if most {
                self.meter.replaced();
            }
        }
        state.newest = Some(frame);
        self.changed.notify_all();
    }

    fn end(&self, error: MediaError) {
        self.lock().ended = Some(error);
        self.changed.notify_all();
    }
}

/// At least half of the picture changed: an app that moves, not the clock beside it.
fn covers_most(frame: &CapturedFrame) -> bool {
    let whole = u64::from(frame.width) * u64::from(frame.height);
    let changed = frame.damage.within(frame.width, frame.height);
    changed.is_some_and(|r| u64::from(r.width) * u64::from(r.height) * 2 >= whole)
}

/// Stops the capture thread when the encode thread leaves, also by a panic.
struct StopOnDrop<'a>(&'a Feed);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Opens a screen capture with the given output geometry.
type OpenSource<'a> = dyn Fn(OutputMode) -> Result<Box<dyn FrameSource>, MediaError> + Sync + 'a;

/// The capture thread: keeps the newest picture in `feed` until it is told to stop.
fn capture_loop(
    source: Box<dyn FrameSource>,
    open: &OpenSource<'_>,
    fps: u32,
    feed: &Feed,
) -> Result<(), MediaError> {
    let epoch = Instant::now();
    let mut source = source;
    let mut pacer = CapturePacer::new(fps);
    let mut asked: Option<Instant> = None;
    loop {
        let round = match feed.next_job() {
            CaptureJob::Stop => return Ok(()),
            CaptureJob::Held => {
                feed.meter.broke_off();
                asked = None;
                continue;
            }
            CaptureJob::Reopen(mode) => {
                tracing::info!(
                    width = mode.width,
                    height = mode.height,
                    "our screen has a new place in the stream; opening the capture again"
                );
                feed.meter.broke_off();
                source = open(mode)?;
                asked = None;
                continue;
            }
            CaptureJob::Capture { round } => round,
        };
        let early = Duration::from_micros(pacer.wait_us(micros_since(epoch)));
        if asked.is_none() && !early.is_zero() {
            // Slept, not waited for on the condition: only a sleep is exact on every system.
            std::thread::sleep(early.min(IDLE_CAPTURE_WAIT));
            continue;
        }
        let since = *asked.get_or_insert_with(Instant::now);
        if let Some(frame) = source.next_frame(IDLE_CAPTURE_WAIT)? {
            let drawn = frame.drawn_at.saturating_duration_since(epoch);
            pacer.captured(u64::try_from(drawn.as_micros()).unwrap_or(u64::MAX));
            asked = None;
            feed.publish(frame, round, since.elapsed());
        }
    }
}

/// Runs `encode` on this thread and the capture on another one. Both have ended when this
/// returns.
fn with_capture<R>(
    source: Box<dyn FrameSource>,
    open: &OpenSource<'_>,
    fps: u32,
    meter: Arc<PictureMeter>,
    encode: impl FnOnce(&Feed) -> Result<R, MediaError>,
) -> Result<R, MediaError> {
    let feed = Feed {
        meter,
        ..Feed::default()
    };
    // A capture before this one has ended.
    feed.meter.broke_off();
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&feed);
        std::thread::Builder::new()
            .name("carlink-capture".into())
            .spawn_scoped(scope, || {
                // It works for a moment for each picture. When a busy app makes it wait,
                // the picture misses its turn for the car.
                set_nice(ENCODE_NICE, "video capture");
                let result =
                    catch_unwind(AssertUnwindSafe(|| capture_loop(source, open, fps, &feed)));
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => feed.end(e),
                    Err(_) => feed.end(MediaError::Capture("capture thread panicked".into())),
                }
            })
            .map_err(|source| MediaError::Io {
                what: "starting the capture thread",
                source,
            })?;
        encode(&feed)
    })
}

/// The compositor output for our screen in the stream.
fn output_mode(settings: &EncoderSettings, shown: DisplayInfo) -> OutputMode {
    let (width, height) = if shown.stream.is_some() {
        // With view areas our screen is smaller than the stream.
        let (x, y) = shown.stream_corner();
        let part = |own: u32, at: u32, whole: u32| (own.max(2) & !1).min(whole.saturating_sub(at));
        (
            part(shown.width_px, x, settings.width),
            part(shown.height_px, y, settings.height),
        )
    } else {
        (settings.width, settings.height)
    };
    OutputMode {
        width,
        height,
        fps: settings.fps,
    }
}

fn video_thread(
    cfg: &Config,
    display: DisplayInfo,
    commands: &Receiver<WorkerCommand>,
    out: &Sender<EncodedVideo>,
    stop: &AtomicBool,
    meter: Arc<PictureMeter>,
) -> Result<(), MediaError> {
    let settings = EncoderSettings::for_display(cfg, display);
    let open = |mode| capture::make_source(&cfg.media, mode);
    let source = open(output_mode(&settings, display))?;
    log_stream_size(&cfg.carplay.video, display, &settings);
    let capture = source.name();
    with_capture(source, &open, settings.fps, meter, |feed| {
        // Only now: the capture thread would inherit both, and an encoder process should.
        pin_to_core(cfg.media.encoder_core);
        set_nice(ENCODE_NICE, "video encoder");
        let mut encoder = make_encoder(cfg, display)?;
        tracing::info!(
            capture,
            encoder = encoder.name(),
            width = settings.width,
            height = settings.height,
            fps = settings.fps,
            bitrate_kbps = settings.bitrate_kbps,
            "video pipeline started"
        );
        run_loop(
            &settings,
            display,
            feed,
            encoder.as_mut(),
            commands,
            out,
            stop,
        )
    })
}

/// How the encoded size came about, when it is not simply the display size.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SizeNotes {
    /// `carplay.video.force_width` or `force_height` replaced a display dimension.
    forced: bool,
    /// An odd dimension was rounded down.
    rounded: bool,
}

fn size_notes(
    video: &CarPlayVideoConfig,
    display: DisplayInfo,
    settings: &EncoderSettings,
) -> SizeNotes {
    let wanted = (
        video.force_width.unwrap_or(display.stream_size().0),
        video.force_height.unwrap_or(display.stream_size().1),
    );
    SizeNotes {
        forced: wanted != display.stream_size(),
        rounded: wanted != (settings.width, settings.height),
    }
}

fn log_stream_size(video: &CarPlayVideoConfig, shown: DisplayInfo, settings: &EncoderSettings) {
    let notes = size_notes(video, shown, settings);
    if notes.forced {
        tracing::info!(
            display_width = shown.width_px,
            display_height = shown.height_px,
            width = settings.width,
            height = settings.height,
            "forced stream size"
        );
    }
    if notes.rounded {
        tracing::warn!(
            display_width = shown.width_px,
            display_height = shown.height_px,
            width = settings.width,
            height = settings.height,
            "odd stream size rounded down to even for the encoder"
        );
    }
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

    fn warn(&mut self, now_us: u64, frame: &CapturedFrame, settings: &EncoderSettings) {
        if self.should_log(now_us) {
            tracing::warn!(
                captured_width = frame.width,
                captured_height = frame.height,
                expected_width = settings.width,
                expected_height = settings.height,
                "captured frames are smaller than the encoder size; the rest is black"
            );
        }
    }
}

fn log_report(report: &VideoReport) {
    tracing::info!(
        captured_fps = %format_args!("{:.1}", report.captured_fps),
        encoded_fps = %format_args!("{:.1}", report.encoded_fps),
        sent_fps = %format_args!("{:.1}", report.sent_fps),
        capture_wait_ms = %report.capture_wait,
        convert_ms = %report.convert,
        encode_ms = %report.encode,
        interval_ms = %report.interval,
        idr = report.idr,
        replaced = report.replaced,
        "video timing (p50/p95/max)"
    );
}

/// The encode loop of one worker. Returns `Ok` when the worker is stopped or the session
/// ends, and `Err` when capture or encoding fails (the supervisor then restarts it).
fn run_loop(
    settings: &EncoderSettings,
    mut shown: DisplayInfo,
    feed: &Feed,
    encoder: &mut dyn H264Encoder,
    commands: &Receiver<WorkerCommand>,
    out: &Sender<EncodedVideo>,
    stop: &AtomicBool,
) -> Result<(), MediaError> {
    let epoch = Instant::now();
    let interval = Duration::from_micros(frame_interval_us(settings.fps));
    // Periodic IDRs come from the encoder's own GOP setting; this schedule carries only
    // explicit requests (car request, resume, dropped frame), so it has no interval.
    let mut keys = KeyframeSchedule::new(0);
    keys.request();
    // The last picture handed to the encoder stays in `canvas` and is re-encoded while the
    // screen is idle, so a pending IDR and the newest frame of a lagging encoder still go out.
    let mut canvas = Canvas::default();
    // When the encoder was given the picture in `canvas`; `None` while there is none.
    let mut last_encode: Option<Instant> = None;
    // The time stamp of the newest picture the car still has to see: a captured one, or a
    // repeated one that carries a requested IDR. Cleared when the encoder puts out that
    // picture or a later one, so a frame the encoder swallows is made up for once and
    // leaves no lasting debt.
    let mut unshown: Option<u64> = None;
    let mut units: Vec<EncodedVideo> = Vec::with_capacity(4);
    let mut delivery = Delivery::default();
    let mut paused = false;
    let mut mismatch = MismatchLog::default();
    let mut timers = VideoTimers::default();

    loop {
        feed.count_into(&mut timers);
        if let Some(report) = timers.report(micros_since(epoch)) {
            log_report(&report);
        }
        loop {
            match commands.try_recv() {
                Ok(WorkerCommand::Stop) | Err(TryRecvError::Disconnected) => return Ok(()),
                Ok(WorkerCommand::Start(display)) => {
                    paused = false;
                    delivery.start_again(&mut keys);
                    let old = (shown.stream_corner(), output_mode(settings, shown));
                    let new = (display.stream_corner(), output_mode(settings, display));
                    shown = display;
                    if new != old {
                        // The stored picture is for the old place. A new capture gives the
                        // whole screen at once, also when it is still.
                        last_encode = None;
                        unshown = None;
                        feed.reopen(new.1);
                    }
                }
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
                    // The IDR may have to wait for the encoder; nothing goes out before it.
                    delivery.awaiting_idr = true;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if stop.load(Ordering::Acquire) || out.is_closed() {
            return Ok(());
        }
        // While the session is not taking frames, capture and encoding wait. Nothing is lost,
        // so the next frame may be a predicted one.
        let full = out.capacity() == 0;
        feed.hold(paused || full);
        if paused {
            timers.paused();
            std::thread::sleep(PAUSE_POLL);
            continue;
        }
        if full {
            std::thread::sleep(interval);
            continue;
        }

        let force = keys.wants_key() && encoder.keyframe_available();
        let repeat = last_encode
            .filter(|_| force || unshown.is_some())
            .map(|at| repeat_wait(at.elapsed(), interval));
        let frame = feed.take(repeat.map_or(IDLE_CAPTURE_WAIT, |w| w.min(IDLE_CAPTURE_WAIT)))?;
        units.clear();
        if let Some(frame) = frame {
            // Captured and repeated pictures share the loop's clock, so time stamps never
            // go backwards.
            let pts = micros_since(epoch);
            if frame.width < shown.width_px.min(settings.width)
                || frame.height < shown.height_px.min(settings.height)
            {
                mismatch.warn(pts, &frame, settings);
            }
            let view = frame.view(pts)?;
            // The output may still have its old size; what does not belong to our part of the
            // stream is cut off.
            let place = output_mode(settings, shown);
            let Some(fitted) = fit_frame(&view, frame.flip, (place.width, place.height)) else {
                continue;
            };
            // An IDR also repairs whatever the damage of the compositor may have left out.
            let damage = if force { Damage::Whole } else { frame.damage };
            let size = (settings.width, settings.height);
            canvas.draw(&fitted, frame.flip, shown.stream_corner(), size, damage)?;
            drop(frame);
            let converted = micros_since(epoch);
            timers.converted(converted - pts);
            last_encode = Some(Instant::now());
            encoder.encode(&canvas.picture().as_frame(pts)?, force, &mut units)?;
            timers.encoded(micros_since(epoch) - converted);
            keys.advance(force);
            unshown = Some(pts);
        } else if repeat.is_some_and(|wait| wait <= IDLE_CAPTURE_WAIT) {
            // Idle: repeat the last picture to carry a pending IDR, or to push out a frame
            // the encoder still holds (ffmpeg emits a frame when the next one arrives).
            let pts = micros_since(epoch);
            last_encode = Some(Instant::now());
            encoder.encode(&canvas.picture().as_frame(pts)?, force, &mut units)?;
            timers.encoded(micros_since(epoch) - pts);
            keys.advance(force);
            if force {
                unshown = Some(pts);
            }
        }
        if let Some(owed) = unshown
            && units
                .iter()
                .any(|u| matches!(u, EncodedVideo::Frame { pts_us, .. } if *pts_us >= owed))
        {
            unshown = None;
        }
        if units.is_empty() {
            continue;
        }
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !deliver(units.drain(..), out, &mut delivery, &mut keys) {
            return Ok(());
        }
        let now = micros_since(epoch);
        for keyframe in delivery.sent.drain(..) {
            timers.sent(now, keyframe);
        }
        if delivery.dropped > 0 && delivery.dropped % 300 == 1 {
            tracing::debug!(dropped = delivery.dropped, "session is not keeping up");
        }
    }
}

/// How long to wait for a new picture before the last one is encoded again, `since` the
/// encoder got it. One and a half frame intervals: while the screen moves, the next picture
/// is there by then and no repetition is needed. On a still screen the time has long passed,
/// and a requested IDR is made at once (spec 03 section 8.5).
fn repeat_wait(since: Duration, interval: Duration) -> Duration {
    (interval * 3 / 2).saturating_sub(since)
}

/// The part of a captured frame that the encoder uses: at most the top-left region of
/// `size` (width, height), with even sides. A smaller capture is returned whole
/// (the conversion pads it). `None` when fewer than 2x2 pixels are left.
///
/// `flip` says the frame is y-inverted (the first row in memory is the bottom row of the
/// picture). The top rows of the picture are then the last rows in memory, so the crop
/// starts as many rows into the buffer as are cut off.
fn fit_frame<'a>(frame: &VideoFrame<'a>, flip: bool, size: (u32, u32)) -> Option<VideoFrame<'a>> {
    let width = frame.width.min(size.0) & !1;
    let height = frame.height.min(size.1) & !1;
    if width == 0 || height == 0 {
        return None;
    }
    let skipped_rows = if flip {
        (frame.height - height) as usize
    } else {
        0
    };
    let data = frame.data.get(skipped_rows.checked_mul(frame.stride)?..)?;
    VideoFrame::new(
        frame.format,
        width,
        height,
        frame.stride,
        data,
        frame.pts_us,
    )
    .ok()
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
                        delivery.sent.push(keyframe);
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
    use crate::convert::{I420Buffer, to_i420};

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
        let delays: Vec<Duration> = (0..10).map(|_| policy.next_delay(short)).collect();
        assert!(delays.is_sorted());
        assert!(delays[..5].iter().sum::<Duration>() <= Duration::from_secs(2));
        assert_eq!(delays[8..], [Duration::from_secs(10); 2]);
    }

    #[test]
    fn a_compositor_that_is_not_there_yet_is_looked_for_often() {
        let mut policy = RestartPolicy::default();
        let start = Instant::now();
        for s in [0, 10, 59] {
            let pause = policy.compositor_absent(start + Duration::from_secs(s));
            assert_eq!(pause, Some(COMPOSITOR_POLL), "after {s} s");
        }
        let later = start + COMPOSITOR_WAIT;
        assert_eq!(policy.compositor_absent(later), None);
        // The looks do not count as failures.
        assert_eq!(policy.next_delay(Duration::ZERO), RESTART_BACKOFF[0]);
        policy.reset();
        assert_eq!(policy.compositor_absent(later), Some(COMPOSITOR_POLL));
    }

    #[tokio::test]
    async fn only_a_missing_socket_shortens_the_pause() {
        let failed = |kind: std::io::ErrorKind| {
            Err(MediaError::Io {
                what: crate::error::CONNECTING,
                source: kind.into(),
            })
        };
        for (result, pause) in [
            (failed(std::io::ErrorKind::NotFound), COMPOSITOR_POLL),
            (
                failed(std::io::ErrorKind::ConnectionRefused),
                COMPOSITOR_POLL,
            ),
            (
                failed(std::io::ErrorKind::PermissionDenied),
                RESTART_BACKOFF[6],
            ),
            (Err(MediaError::Capture("gone".into())), RESTART_BACKOFF[6]),
        ] {
            let (out, _out_rx) = tokio::sync::mpsc::channel(1);
            let (ends, _ends_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut sup = Supervisor::new(Arc::new(Config::default()), out, ends);
            sup.display = Some(DisplayInfo::new(64, 64, 30));
            sup.policy.attempt = 6;
            sup.worker = Some(Worker {
                id: 7,
                commands: std_mpsc::channel().0,
                stop: Arc::default(),
                handle: None,
            });
            let before = tokio::time::Instant::now();
            let end = WorkerEnd {
                id: 7,
                ran_for: Duration::ZERO,
                result,
            };
            sup.worker_ended(end, true).await;
            let after = tokio::time::Instant::now();
            let at = sup.retry_at().unwrap();
            assert!(before + pause <= at && at <= after + pause, "{pause:?}");
        }
    }

    #[test]
    fn a_healthy_run_resets_the_backoff() {
        let mut policy = RestartPolicy::default();
        policy.next_delay(Duration::ZERO);
        policy.next_delay(Duration::ZERO);
        assert_eq!(
            policy.next_delay(HEALTHY_RUN),
            RESTART_BACKOFF[0],
            "a run of at least 30 s starts the backoff again"
        );
        policy.reset();
        assert_eq!(policy.next_delay(Duration::ZERO), RESTART_BACKOFF[0]);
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
        let data = vec![0u8; 4 * 4 * 4];
        let big = VideoFrame::new(PixelFormat::Xrgb8888, 4, 4, 16, &data, 9).unwrap();
        let cropped = fit_frame(&big, false, (2, 2)).unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(cropped.stride, 16);
        let tiny = VideoFrame::new(PixelFormat::Xrgb8888, 1, 1, 4, &data[..4], 0).unwrap();
        assert!(fit_frame(&tiny, false, (2, 2)).is_none());
        assert!(fit_frame(&tiny, true, (2, 2)).is_none());
    }

    #[test]
    fn a_capture_smaller_than_the_stream_keeps_its_even_part() {
        // 3x5: too narrow and too tall for 4x4. Memory row `r` has the grey value 40 * r.
        let mut data = vec![0u8; 3 * 4 * 5];
        for (row, bytes) in data.chunks_mut(12).enumerate() {
            bytes.fill(40 * row as u8);
        }
        let odd = VideoFrame::new(PixelFormat::Xrgb8888, 3, 5, 12, &data, 0).unwrap();
        let upright = fit_frame(&odd, false, (W, H)).unwrap();
        assert_eq!((upright.width, upright.height), (2, 4));
        assert_eq!(upright.data[0], 0);
        let flipped = fit_frame(&odd, true, (W, H)).unwrap();
        assert_eq!((flipped.width, flipped.height), (2, 4));
        assert_eq!(flipped.data[0], 40, "the bottom picture row is cut off");
    }

    #[test]
    fn the_size_log_tells_forced_from_rounded() {
        let mut cfg = Config::default();
        let notes = |cfg: &Config, w, h| {
            let display = DisplayInfo::new(w, h, 30);
            let settings = EncoderSettings::for_display(cfg, display);
            size_notes(&cfg.carplay.video, display, &settings)
        };
        let plain = SizeNotes::default();
        assert_eq!(notes(&cfg, 1920, 720), plain);
        let rounded = SizeNotes {
            rounded: true,
            ..plain
        };
        assert_eq!(notes(&cfg, 1921, 720), rounded);
        cfg.carplay.video.force_width = Some(1280);
        let forced = SizeNotes {
            forced: true,
            ..plain
        };
        assert_eq!(notes(&cfg, 1920, 720), forced);
        assert_eq!(notes(&cfg, 1921, 720), forced, "the odd width is not used");
    }

    #[test]
    fn a_y_inverted_capture_is_cropped_from_the_top_of_the_picture() {
        // 4x4, every pixel of memory row `r` has the grey value 40 * (r + 1). The frame is
        // y-inverted: memory row 3 is the top row of the picture.
        let mut data = vec![0u8; 4 * 4 * 4];
        for (row, bytes) in data.as_chunks_mut::<16>().0.iter_mut().enumerate() {
            bytes.fill(40 * (row as u8 + 1));
        }
        let big = VideoFrame::new(PixelFormat::Xrgb8888, 4, 4, 16, &data, 9).unwrap();

        let upright = fit_frame(&big, false, (2, 2)).unwrap();
        assert_eq!(
            upright.data[0], 40,
            "upright: the crop starts at memory row 0"
        );

        let cropped = fit_frame(&big, true, (2, 2)).unwrap();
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
    fn the_last_picture_is_repeated_when_no_new_one_comes() {
        let ms = Duration::from_millis;
        assert_eq!(repeat_wait(ms(0), ms(20)), ms(30));
        assert_eq!(repeat_wait(ms(12), ms(20)), ms(18));
        assert_eq!(repeat_wait(ms(500), ms(20)), Duration::ZERO);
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
        /// Width and height of the captured frames.
        size: (u32, u32),
        taken: Arc<AtomicUsize>,
        /// When the last frame was handed out.
        taken_at: Arc<Mutex<Option<Instant>>>,
        data: Vec<u8>,
    }

    impl FrameSource for FakeSource {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, MediaError> {
            if self.budget == 0 {
                // Like a real source on a static screen: the whole timeout passes.
                if !timeout.is_zero() {
                    std::thread::sleep(timeout);
                }
                return Ok(None);
            }
            self.budget -= 1;
            self.taken.fetch_add(1, Ordering::SeqCst);
            *self.taken_at.lock().unwrap() = Some(Instant::now());
            Ok(Some(picture(self.size, self.data.clone())))
        }
    }

    fn picture((width, height): (u32, u32), pixels: Vec<u8>) -> CapturedFrame {
        CapturedFrame {
            pixels: Arc::new(pixels),
            format: PixelFormat::Xrgb8888,
            width,
            height,
            stride: width as usize * 4,
            flip: false,
            damage: Damage::Whole,
            drawn_at: Instant::now(),
        }
    }

    fn no_other_source(_: OutputMode) -> Result<Box<dyn FrameSource>, MediaError> {
        Err(MediaError::Unsupported("another capture"))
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
            max_qp: 42,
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
        encoder: impl H264Encoder + 'static,
        calls: Arc<Mutex<Vec<bool>>>,
    ) -> Harness {
        run_fake_sized((W, H), budget, capacity, encoder, calls)
    }

    fn run_fake_sized(
        size: (u32, u32),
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
        let source = FakeSource {
            budget,
            size,
            taken: taken.clone(),
            taken_at: taken_at.clone(),
            data: vec![255u8; (size.0 * size.1 * 4) as usize],
        };
        let thread = std::thread::spawn(move || {
            let settings = loop_settings();
            let shown = DisplayInfo::new(settings.width, settings.height, 30);
            with_capture(
                Box::new(source),
                &no_other_source,
                settings.fps,
                Arc::default(),
                |feed| {
                    run_loop(
                        &settings,
                        shown,
                        feed,
                        &mut encoder,
                        &cmd_rx,
                        &out_tx,
                        &stop,
                    )
                },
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
        let interval = Duration::from_micros(frame_interval_us(loop_settings().fps));
        // The best of a few runs: a busy machine can delay one of them, while a loop that
        // waits too long is late every time.
        let best = (0..5).map(|_| lagging_flush_time()).min().unwrap();
        assert!(
            best <= interval * 3,
            "the captured frame took {best:?} to come out (frame interval {interval:?})"
        );
    }

    /// How long the only frame of an idle screen takes to leave a lagging encoder.
    fn lagging_flush_time() -> Duration {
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
        let took = arrived.duration_since(taken_at);
        // Nothing else is pending: the duplicate stays in the encoder and the loop idles.
        assert!(next_unit(&mut h.out, Duration::from_millis(100)).is_none());
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
        took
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
        // The second one may have been asked for before the queue was full.
        assert!(
            h.taken.load(Ordering::SeqCst) <= 2,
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
    fn a_hold_without_a_drop_does_not_cost_an_idr() {
        // The configuration and the first IDR fill both slots; nothing is dropped.
        let mut h = run_fake(2, 2);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(h.calls.lock().unwrap().len(), 1, "capture is held");
        let _config = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        assert!(is_key(
            &next_unit(&mut h.out, Duration::from_secs(3)).unwrap()
        ));
        let next = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        assert!(!is_key(&next), "the reference chain is intact");
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    /// Time stamp and pixels of every picture an encoder was given.
    type Pictures = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;

    /// Encoder that swallows some pictures, can refuse IDRs for a while, and records what
    /// it is given.
    struct ScriptedEncoder {
        calls: Arc<Mutex<Vec<bool>>>,
        pictures: Pictures,
        /// `true` for a call (counted from 1) that produces no output.
        swallow: fn(usize) -> bool,
        /// After the first call no IDR is available until this many calls were made.
        idr_after: usize,
    }

    impl H264Encoder for ScriptedEncoder {
        fn encode(
            &mut self,
            frame: &VideoFrame<'_>,
            force_keyframe: bool,
            out: &mut Vec<EncodedVideo>,
        ) -> Result<(), MediaError> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(force_keyframe);
            self.pictures
                .lock()
                .unwrap()
                .push((frame.pts_us, frame.data.to_vec()));
            if !(self.swallow)(calls.len()) {
                out.push(if force_keyframe {
                    key_unit(frame.pts_us)
                } else {
                    p_unit(frame.pts_us)
                });
            }
            Ok(())
        }

        fn set_bitrate(&mut self, _kbps: u32) -> Result<(), MediaError> {
            Ok(())
        }

        fn keyframe_available(&self) -> bool {
            let calls = self.calls.lock().unwrap().len();
            calls == 0 || calls >= self.idr_after
        }

        fn name(&self) -> &'static str {
            "scripted"
        }
    }

    fn run_scripted(
        size: (u32, u32),
        budget: u32,
        swallow: fn(usize) -> bool,
        idr_after: usize,
    ) -> (Harness, Pictures) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let pictures = Pictures::default();
        let encoder = ScriptedEncoder {
            calls: calls.clone(),
            pictures: pictures.clone(),
            swallow,
            idr_after,
        };
        (run_fake_sized(size, budget, 256, encoder, calls), pictures)
    }

    /// Runs `budget` captured frames, lets the screen go idle, and returns the number of
    /// encoder calls beyond the captured frames.
    fn extra_calls(budget: u32, swallow: fn(usize) -> bool) -> usize {
        let (h, pictures) = run_scripted((W, H), budget, swallow, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while h.taken.load(Ordering::SeqCst) < budget as usize {
            assert!(Instant::now() < deadline, "the frames were not captured");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(400));
        let extra = h.calls.lock().unwrap().len() - budget as usize;
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
        let pictures = pictures.lock().unwrap();
        assert!(
            pictures.windows(2).all(|p| p[0].0 <= p[1].0),
            "time stamps never go backwards"
        );
        assert!(
            pictures.iter().all(|p| p.0 < 60_000_000),
            "time stamps come from the loop's clock"
        );
        extra
    }

    #[test]
    fn swallowed_frames_do_not_add_up_on_an_idle_screen() {
        assert!(extra_calls(30, |call| call % 3 == 0) <= 2);
        // One lost output, as after a bitrate change.
        assert_eq!(extra_calls(30, |call| call == 10), 0);
        assert_eq!(
            extra_calls(30, |call| call == 30),
            1,
            "the last picture is repeated until it is out"
        );
    }

    #[test]
    fn a_requested_idr_comes_out_of_a_lagging_encoder_on_an_idle_screen() {
        let encoder = LaggingEncoder {
            held: None,
            first: true,
        };
        let mut h = run_fake_with(1, 16, encoder, Arc::new(Mutex::new(Vec::new())));
        assert!(is_key(
            &next_unit(&mut h.out, Duration::from_secs(3)).unwrap()
        ));
        std::thread::sleep(Duration::from_millis(50));
        h.commands.send(WorkerCommand::ForceKeyframe).unwrap();
        let mut keys = 0;
        while let Some(unit) = next_unit(&mut h.out, Duration::from_millis(300)) {
            keys += usize::from(is_key(&unit));
        }
        assert_eq!(keys, 1, "the IDR must not stay inside the encoder");
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[test]
    fn nothing_precedes_the_idr_after_a_resume() {
        // The encoder can make no second IDR before its 60th call.
        let (mut h, _) = run_scripted((W, H), u32::MAX, |_| false, 60);
        assert!(is_key(
            &next_unit(&mut h.out, Duration::from_secs(3)).unwrap()
        ));
        h.commands.send(WorkerCommand::Pause).unwrap();
        // Pausing takes effect at the next poll; empty the queue after that.
        std::thread::sleep(Duration::from_millis(100));
        while h.out.try_recv().is_ok() {}
        let before = h.calls.lock().unwrap().len();
        assert!(before < 50, "too slow for this test: {before} calls");
        h.commands.send(WorkerCommand::Resume).unwrap();
        let first = next_unit(&mut h.out, Duration::from_secs(5)).unwrap();
        assert!(is_key(&first), "a predicted frame went out before the IDR");
        assert!(h.calls.lock().unwrap().len() >= 60);
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[test]
    fn a_small_capture_is_shown_with_a_black_border() {
        let (mut h, pictures) = run_scripted((2, 2), 1, |_| false, 0);
        assert!(is_key(
            &next_unit(&mut h.out, Duration::from_secs(3)).unwrap()
        ));
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
        let pictures = pictures.lock().unwrap();
        let picture = &pictures[0].1;
        assert_eq!(picture.len(), 24, "a full 4x4 picture");
        assert_eq!(picture[..8], [235, 235, 16, 16, 235, 235, 16, 16]);
        assert_eq!(picture[8..16], [16; 8]);
        assert_eq!(picture[16..], [128; 8]);
    }

    #[test]
    fn a_stopped_worker_ends_its_loop() {
        let h = run_fake(u32::MAX, 16);
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[test]
    fn a_hung_worker_does_not_hold_up_the_runtime() {
        let (release, hang) = std_mpsc::channel::<()>();
        let (commands, _rx) = std_mpsc::channel();
        let worker = Worker {
            id: 1,
            commands,
            stop: Arc::new(AtomicBool::new(false)),
            handle: Some(std::thread::spawn(move || {
                let _ = hang.recv_timeout(Duration::from_secs(20));
            })),
        };
        let started = Instant::now();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(worker.retire());
        drop(runtime);
        let took = started.elapsed();
        assert!(took >= RETIRE_WAIT, "the thread gets its time: {took:?}");
        assert!(took < Duration::from_secs(10), "shutdown took {took:?}");
        drop(release);
    }

    /// A compositor with a steady refresh. It copies a picture at the first refresh after it
    /// was asked for one, and hands it over `copy` later. Its pictures are numbered: one grey
    /// value per refresh.
    struct TickingSource {
        started: Instant,
        tick: Duration,
        copy: Duration,
        /// The open request: the refresh that serves it.
        serving: Option<u32>,
        size: (u32, u32),
    }

    impl FrameSource for TickingSource {
        fn name(&self) -> &'static str {
            "ticking"
        }

        fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, MediaError> {
            let now = self.started.elapsed();
            let tick = *self
                .serving
                .get_or_insert_with(|| now.div_duration_f64(self.tick) as u32 + 1);
            let left = (self.tick * tick + self.copy).saturating_sub(now);
            std::thread::sleep(left.min(timeout));
            if left > timeout {
                return Ok(None);
            }
            self.serving = None;
            let pixels = vec![(tick % 200) as u8; (self.size.0 * self.size.1 * 4) as usize];
            Ok(Some(CapturedFrame {
                drawn_at: self.started + self.tick * tick,
                ..picture(self.size, pixels)
            }))
        }
    }

    /// An encoder that takes its time.
    struct SlowEncoder {
        takes: Duration,
        pictures: Pictures,
    }

    impl H264Encoder for SlowEncoder {
        fn encode(
            &mut self,
            frame: &VideoFrame<'_>,
            force_keyframe: bool,
            out: &mut Vec<EncodedVideo>,
        ) -> Result<(), MediaError> {
            std::thread::sleep(self.takes);
            let mut pictures = self.pictures.lock().unwrap();
            pictures.push((frame.pts_us, frame.data.to_vec()));
            out.push(if force_keyframe {
                key_unit(frame.pts_us)
            } else {
                p_unit(frame.pts_us)
            });
            Ok(())
        }

        fn set_bitrate(&mut self, _kbps: u32) -> Result<(), MediaError> {
            Ok(())
        }

        fn name(&self) -> &'static str {
            "slow"
        }
    }

    /// What the car got from a moving screen: pictures per second and the 95th percentile of
    /// the time between two of them.
    fn moving_screen() -> (f64, Duration) {
        let settings = EncoderSettings {
            fps: 30,
            ..loop_settings()
        };
        let source = TickingSource {
            started: Instant::now(),
            tick: Duration::from_micros(16_667),
            copy: Duration::from_millis(15),
            serving: None,
            size: (W, H),
        };
        let pictures = Pictures::default();
        let mut encoder = SlowEncoder {
            takes: Duration::from_millis(20),
            pictures: pictures.clone(),
        };
        let (commands, cmd_rx) = std_mpsc::channel();
        let (out_tx, mut out) = tokio::sync::mpsc::channel(256);
        let thread = std::thread::spawn(move || {
            with_capture(
                Box::new(source),
                &no_other_source,
                30,
                Arc::default(),
                |feed| {
                    let stop = AtomicBool::new(false);
                    let shown = DisplayInfo::new(W, H, 30);
                    run_loop(
                        &settings,
                        shown,
                        feed,
                        &mut encoder,
                        &cmd_rx,
                        &out_tx,
                        &stop,
                    )
                },
            )
        });
        let mut arrived = Vec::new();
        while arrived.len() < 91 {
            next_unit(&mut out, Duration::from_secs(3)).expect("the screen moves");
            arrived.push(Instant::now());
        }
        commands.send(WorkerCommand::Stop).unwrap();
        assert!(thread.join().unwrap().is_ok());

        // The grey value of a picture is the number of its refresh.
        let numbers: Vec<u8> = pictures.lock().unwrap().iter().map(|p| p.1[0]).collect();
        assert!(
            numbers.windows(2).all(|n| n[0] <= n[1]),
            "an older picture after a newer one: {numbers:?}"
        );
        let fps = 90.0 / (arrived[90] - arrived[0]).as_secs_f64();
        let mut gaps: Vec<Duration> = arrived.windows(2).map(|a| a[1] - a[0]).collect();
        gaps.sort();
        (fps, gaps[85])
    }

    #[test]
    fn a_moving_screen_reaches_the_car_at_full_rate() {
        // A busy machine can spoil a run, a pipeline that works step by step spoils all.
        let mut seen = Vec::new();
        for _ in 0..4 {
            let (fps, p95) = moving_screen();
            if fps >= 29.0 && p95 < Duration::from_millis(40) {
                assert!(fps < 32.0, "more than the car asked for: {fps}");
                return;
            }
            seen.push((fps, p95));
        }
        panic!("too slow in every run: {seen:?}");
    }

    #[test]
    fn only_a_picture_that_is_mostly_new_counts_as_movement() {
        let feed = Feed::default();
        let start = Instant::now();
        let show = |ms, damage| {
            let frame = CapturedFrame {
                damage,
                drawn_at: start + Duration::from_millis(ms),
                ..picture((8, 8), vec![0; 256])
            };
            feed.publish(frame, 0, Duration::ZERO);
        };
        // A clock beside a map that stands still.
        for n in 0..10 {
            show(n * 33, Damage::part(0, 0, 2, 2));
        }
        assert_eq!(feed.meter.take().drawn, 0);
        // The map beside the side bar, and nobody takes the pictures.
        show(400, Damage::part(1, 0, 7, 8));
        show(440, Damage::Whole);
        show(480, Damage::part(1, 0, 7, 8));
        let seen = feed.meter.take();
        assert_eq!((seen.drawn, seen.replaced), (2, 3));
        assert_eq!(seen.moving, Duration::from_millis(80));
    }

    #[test]
    fn a_replaced_picture_leaves_its_damage_to_the_newer_one() {
        let feed = Feed::default();
        let with = |x| CapturedFrame {
            damage: Damage::part(x, 0, 2, 2),
            ..picture((8, 8), vec![x as u8; 256])
        };
        feed.publish(with(0), 0, Duration::ZERO);
        feed.publish(with(4), 0, Duration::ZERO);
        let frame = feed.take(Duration::ZERO).unwrap().unwrap();
        assert_eq!(frame.pixels.bytes()[0], 4, "the newest one");
        assert_eq!(frame.damage, Damage::part(0, 0, 6, 2));
        assert!(feed.take(Duration::ZERO).unwrap().is_none());

        // A picture that was asked for before the capture was opened again is not used.
        let mode = OutputMode {
            width: 8,
            height: 8,
            fps: 30,
        };
        feed.publish(with(1), 0, Duration::ZERO);
        feed.reopen(mode);
        feed.publish(with(2), 0, Duration::ZERO);
        assert!(feed.take(Duration::ZERO).unwrap().is_none());
        assert!(matches!(feed.next_job(), CaptureJob::Reopen(m) if m == mode));
        assert!(matches!(feed.next_job(), CaptureJob::Capture { round: 1 }));
        feed.publish(with(3), 1, Duration::ZERO);
        assert!(feed.take(Duration::ZERO).unwrap().is_some());
    }

    #[test]
    fn a_capture_that_fails_or_panics_ends_the_worker() {
        struct Failing(bool);
        impl FrameSource for Failing {
            fn name(&self) -> &'static str {
                "failing"
            }
            fn next_frame(&mut self, _: Duration) -> Result<Option<CapturedFrame>, MediaError> {
                assert!(!self.0, "the capture panics in this test");
                Err(MediaError::Capture("gone".into()))
            }
        }
        for panics in [false, true] {
            let (_commands, cmd_rx) = std_mpsc::channel();
            let (out, _rx) = tokio::sync::mpsc::channel(4);
            let mut encoder = FakeEncoder {
                calls: Arc::default(),
                first: true,
            };
            let source = Box::new(Failing(panics));
            let result = with_capture(source, &no_other_source, 30, Arc::default(), |feed| {
                let stop = AtomicBool::new(false);
                let shown = DisplayInfo::new(W, H, 30);
                run_loop(
                    &loop_settings(),
                    shown,
                    feed,
                    &mut encoder,
                    &cmd_rx,
                    &out,
                    &stop,
                )
            });
            let error = result.unwrap_err().to_string();
            let expected = if panics { "panicked" } else { "gone" };
            assert!(error.contains(expected), "{error}");
        }
    }

    /// Our screen of `size` at `corner` of the 4x4 test stream.
    fn part_of_stream(corner: (u32, u32), size: (u32, u32)) -> DisplayInfo {
        DisplayInfo {
            stream: Some(carlink_core::media::Rect {
                x: corner.0,
                y: corner.1,
                width: W,
                height: H,
            }),
            ..DisplayInfo::new(size.0, size.1, 30)
        }
    }

    #[test]
    fn another_place_in_the_stream_keeps_the_encoder() {
        let pictures = Pictures::default();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut encoder = ScriptedEncoder {
            calls: calls.clone(),
            pictures: pictures.clone(),
            swallow: |_| false,
            idr_after: 0,
        };
        let (commands, cmd_rx) = std_mpsc::channel();
        let (out_tx, mut out) = tokio::sync::mpsc::channel(64);
        let opened = Arc::new(Mutex::new(Vec::new()));
        let modes = opened.clone();
        // Every capture shows a still screen: one picture, then nothing.
        let still = |mode: OutputMode| -> Result<Box<dyn FrameSource>, MediaError> {
            let size = (mode.width, mode.height);
            Ok(Box::new(FakeSource {
                budget: 1,
                size,
                taken: Arc::default(),
                taken_at: Arc::default(),
                data: vec![255u8; (size.0 * size.1 * 4) as usize],
            }))
        };
        let settings = loop_settings();
        let first = part_of_stream((0, 0), (2, 4));
        let thread = std::thread::spawn(move || {
            let open = |mode: OutputMode| {
                modes.lock().unwrap().push((mode.width, mode.height));
                still(mode)
            };
            let source = still(output_mode(&settings, first)).unwrap();
            with_capture(source, &open, settings.fps, Arc::default(), |feed| {
                let stop = AtomicBool::new(false);
                run_loop(
                    &settings,
                    first,
                    feed,
                    &mut encoder,
                    &cmd_rx,
                    &out_tx,
                    &stop,
                )
            })
        });
        let mut only_an_idr = |what: &str| {
            assert!(
                is_key(&next_unit(&mut out, Duration::from_secs(3)).unwrap()),
                "{what}"
            );
            let more = next_unit(&mut out, Duration::from_millis(150));
            assert!(more.is_none(), "{what}: a still screen sends nothing more");
        };
        only_an_idr("start");
        let place = |display| commands.send(WorkerCommand::Start(display)).unwrap();
        place(part_of_stream((2, 2), (2, 2)));
        only_an_idr("another place");
        // The same place again: the car wants a fresh picture, the capture goes on.
        place(part_of_stream((2, 2), (2, 2)));
        only_an_idr("the same place");
        commands.send(WorkerCommand::Stop).unwrap();
        assert!(thread.join().unwrap().is_ok());

        assert_eq!(*opened.lock().unwrap(), [(2, 2)], "one new capture");
        let pictures = pictures.lock().unwrap();
        let luma: Vec<&[u8]> = pictures.iter().map(|p| &p.1[..16]).collect();
        assert_eq!(luma[0], [235, 235, 16, 16].repeat(4));
        let moved = [[16; 8], [16, 16, 235, 235, 16, 16, 235, 235]].concat();
        assert_eq!(luma[1], moved, "the area outside is black");
        assert_eq!(luma[2], moved);
        assert_eq!(luma.len(), 3);
    }

    #[test]
    fn an_output_that_keeps_its_old_size_is_cut_to_our_part() {
        // The capture gives 4x4 pictures, our part of the stream is 2x2 at its far corner.
        let (commands, cmd_rx) = std_mpsc::channel();
        let (out, mut units) = tokio::sync::mpsc::channel(16);
        let pictures = Pictures::default();
        let mut encoder = SlowEncoder {
            takes: Duration::ZERO,
            pictures: pictures.clone(),
        };
        let source = FakeSource {
            budget: 1,
            size: (W, H),
            taken: Arc::default(),
            taken_at: Arc::default(),
            data: vec![255u8; (W * H * 4) as usize],
        };
        let thread = std::thread::spawn(move || {
            with_capture(
                Box::new(source),
                &no_other_source,
                30,
                Arc::default(),
                |feed| {
                    run_loop(
                        &loop_settings(),
                        part_of_stream((2, 2), (2, 2)),
                        feed,
                        &mut encoder,
                        &cmd_rx,
                        &out,
                        &AtomicBool::new(false),
                    )
                },
            )
        });
        assert!(next_unit(&mut units, Duration::from_secs(3)).is_some_and(|u| is_key(&u)));
        commands.send(WorkerCommand::Stop).unwrap();
        assert!(thread.join().unwrap().is_ok());
        let expected = [[16; 8], [16, 16, 235, 235, 16, 16, 235, 235]].concat();
        assert_eq!(pictures.lock().unwrap()[0].1[..16], expected);
    }

    #[test]
    fn a_new_place_repeats_the_same_parameter_sets_before_the_idr() {
        let mut h = run_fake(1, 16);
        let config = next_unit(&mut h.out, Duration::from_secs(3)).unwrap();
        assert!(matches!(config, EncodedVideo::Config { .. }));
        assert!(is_key(
            &next_unit(&mut h.out, Duration::from_secs(3)).unwrap()
        ));
        h.commands.send(WorkerCommand::Pause).unwrap();
        let same = DisplayInfo::new(W, H, 30);
        h.commands.send(WorkerCommand::Start(same)).unwrap();
        assert_eq!(next_unit(&mut h.out, Duration::from_secs(3)), Some(config));
        assert!(is_key(
            &next_unit(&mut h.out, Duration::from_secs(3)).unwrap()
        ));
        h.commands.send(WorkerCommand::Stop).unwrap();
        assert!(h.thread.join().unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_start_in_the_same_stream_keeps_the_worker() {
        let mut sup = idle_supervisor();
        let (release, hang) = std_mpsc::channel::<()>();
        let (commands, received) = std_mpsc::channel();
        sup.worker = Some(Worker {
            id: 41,
            commands,
            stop: Arc::default(),
            handle: Some(std::thread::spawn(move || {
                let _ = hang.recv_timeout(Duration::from_secs(20));
            })),
        });
        let place = |x, width, height| DisplayInfo {
            stream: Some(carlink_core::media::Rect {
                x,
                y: 2,
                width: 64,
                height: 32,
            }),
            ..DisplayInfo::new(width, height, 30)
        };
        sup.display = Some(place(0, 40, 28));
        sup.note(WorkerCommand::Pause);
        sup.note(WorkerCommand::Bitrate(2500));
        let next = place(4, 60, 28);
        sup.start(next).await;
        assert_eq!(sup.worker.as_ref().map(|w| w.id), Some(41));
        assert_eq!(received.try_recv(), Ok(WorkerCommand::Start(next)));
        // A restart after a failure comes back at the new place, with the same bitrate.
        assert_eq!(sup.display, Some(next));
        assert_eq!(
            sup.replay_commands().collect::<Vec<_>>(),
            vec![WorkerCommand::Bitrate(2500)]
        );
        // Another stream size needs another encoder.
        release.send(()).unwrap();
        sup.start(DisplayInfo::new(32, 32, 30)).await;
        assert_ne!(sup.worker.as_ref().map(|w| w.id), Some(41));
        assert_eq!(sup.bitrate_kbps, None);
        sup.shutdown().await;
    }

    #[test]
    fn a_car_of_the_standby_size_finds_the_output_as_it_wants_it() {
        let mut cfg = Config::default();
        for (w, h) in [(1334, 882), (1920, 882), (1280, 721)] {
            (cfg.shell.dev_width, cfg.shell.dev_height) = (w, h);
            let standby = standby_mode(&cfg);
            assert_eq!((standby.width, standby.height), (w, h & !1));
            // Alone in its stream, or as a part of a wider one.
            let alone = DisplayInfo::new(w, h, 30);
            let part = DisplayInfo {
                stream: Some(carlink_core::media::Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: h,
                }),
                ..alone
            };
            for car in [alone, part] {
                let wanted = output_mode(&EncoderSettings::for_display(&cfg, car), car);
                assert_eq!(wanted, standby, "{car:?}");
            }
        }
    }

    #[tokio::test]
    async fn the_standby_size_is_set_before_the_car_is_heard_or_not_at_all() {
        let set = Arc::new(AtomicBool::new(false));
        let was = set.clone();
        fit_first(
            move |wanted| {
                was.store(wanted(), Ordering::Release);
                Ok(())
            },
            FIT_WAIT,
        )
        .await;
        assert!(set.load(Ordering::Acquire), "it is over when this returns");

        // A compositor that hangs is left behind, and then its answer is too late.
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let (tell, told) = std::sync::mpsc::channel();
        fit_first(
            move |wanted| {
                let _ = gate.recv();
                let _ = tell.send(wanted());
                Ok(())
            },
            Duration::from_millis(20),
        )
        .await;
        go.send(()).unwrap();
        assert_eq!(told.recv(), Ok(false));
    }

    #[tokio::test]
    async fn the_pipeline_sets_the_standby_size_before_it_takes_a_request() {
        let cfg = Config::default();
        let standby = standby_mode(&cfg);
        let (req_tx, req_rx) = tokio::sync::mpsc::channel(1);
        req_tx.send(VideoRequest::Stop).await.unwrap();
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(4);
        let (_handle, shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let (tell, told) = std::sync::mpsc::channel();
        // The queue has one place: it stays taken until the request is.
        let queue = req_tx.clone();
        let fit = move |mode, wanted: &dyn Fn() -> bool| {
            std::thread::sleep(Duration::from_millis(100));
            tell.send((mode, wanted(), queue.capacity())).unwrap();
            Ok(())
        };
        let task = tokio::spawn(run_video_with(
            Arc::new(cfg),
            req_rx,
            out_tx,
            Arc::default(),
            shutdown,
            fit,
        ));
        drop(req_tx);
        let end = tokio::time::timeout(Duration::from_secs(10), task).await;
        end.expect("it ends with its requests").unwrap().unwrap();
        assert_eq!(told.try_iter().collect::<Vec<_>>(), [(standby, true, 0)]);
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
        let task = tokio::spawn(run_video(
            Arc::new(cfg),
            req_rx,
            out_tx,
            Arc::default(),
            shutdown,
        ));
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
