//! The `external` back end: an `ffmpeg` child process running libx264, fed with raw I420
//! on stdin and read as Annex-B on stdout.
//!
//! Limits of this path, all visible in the code below:
//! * ffmpeg has no runtime keyframe command, so a forced IDR moves the stream to a new
//!   process, whose first picture is an IDR. A standby process is started ahead of time so
//!   the change does not wait for a program start. The picture the old process still holds
//!   is discarded: the IDR shows the same screen or a newer one. Every change costs a
//!   process start in the background, so two are at least one second apart; a request that
//!   comes sooner stays pending (see `keyframe_available`).
//! * An access unit is complete only when the next one starts (access unit delimiters),
//!   so the output lags the input by one frame. `encode` waits up to half a frame for the
//!   output of the previous frame; the video loop repeats the last picture while idle so
//!   the newest frame comes out too.
//! * A bitrate change starts a new process with the new arguments (the standby has the old
//!   ones) and waits for it.
//! * Every picture is one slice (ARCHITECTURE section 5.4; the car's decoder is not known to
//!   take more). `media.encoder_threads` above 1 therefore means frame threads, and each
//!   extra thread holds back one more picture.
//! * A process that stops taking pictures, or takes them and puts nothing out, is reported as
//!   an error, so the supervisor replaces it. Pictures are written by a thread per process,
//!   because a pipe write cannot be given a time limit.
//! * ffmpeg's stderr is forwarded to the log (at most 50 lines per process).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use carlink_core::config::MediaConfig;
use carlink_core::media::{EncodedVideo, PixelFormat, VideoFrame};

use super::{EncoderSettings, H264Encoder, ParameterSetTracker};
use crate::avc;
use crate::error::MediaError;

/// Largest access unit we accept before declaring the stream broken (spec 03 section 8.1).
const MAX_ACCESS_UNIT_BYTES: usize = 4 * 1024 * 1024;
/// Minimum time between two process changes that exist only to produce an IDR.
const RESTART_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// ffmpeg stderr lines logged per process; the rest is drained and dropped.
const STDERR_LINE_LIMIT: usize = 50;
/// A process that has not taken a whole picture after this long is stuck. The first picture
/// also waits for the program to start, which can take seconds from a cold SD card.
const INPUT_STALL: Duration = Duration::from_secs(5);
/// Pictures a process may hold, beyond its normal lag, before it counts as stuck.
const MAX_HELD_PICTURES: usize = 120;

/// Splits an Annex-B byte stream into access units at access unit delimiters.
#[derive(Debug, Default)]
pub struct AccessUnitSplitter {
    buf: Vec<u8>,
}

impl AccessUnitSplitter {
    /// An empty splitter.
    pub const fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Appends stream bytes and moves every access unit that is now complete to `out`.
    /// The last access unit stays buffered until the next delimiter (or [`Self::finish`]).
    pub fn push(&mut self, data: &[u8], out: &mut Vec<Bytes>) -> Result<(), MediaError> {
        self.buf.extend_from_slice(data);
        let mut delimiters = Vec::new();
        let mut at = 0usize;
        while let Some((start, payload)) = find_start_code(&self.buf, at) {
            if self.buf.get(payload).map(|b| b & 0x1f) == Some(avc::NAL_AUD) {
                delimiters.push(unit_start(&self.buf, start));
            }
            at = payload;
        }
        if let Some(&last) = delimiters.last() {
            for pair in delimiters.windows(2) {
                out.push(Bytes::copy_from_slice(&self.buf[pair[0]..pair[1]]));
            }
            self.buf.drain(..last);
        } else if self.buf.len() > MAX_ACCESS_UNIT_BYTES {
            self.buf.clear();
            return Err(MediaError::ExternalEncoder(
                "encoder output has no access unit delimiter".into(),
            ));
        }
        if self.buf.len() > MAX_ACCESS_UNIT_BYTES {
            self.buf.clear();
            return Err(MediaError::ExternalEncoder(
                "access unit exceeds 4 MiB".into(),
            ));
        }
        Ok(())
    }

    /// The buffered access unit, if any. Used when the stream ends.
    pub fn finish(&mut self) -> Option<Bytes> {
        let has_au = self.buf.windows(3).any(|w| w == [0, 0, 1]);
        let au = has_au.then(|| Bytes::copy_from_slice(&self.buf));
        self.buf.clear();
        au
    }

    /// Discards everything buffered.
    pub fn reset(&mut self) {
        self.buf.clear();
    }
}

/// Moves a start code's index back over the leading zero of a four-byte start code, so
/// that a unit begins with its full `00 00 00 01` prefix.
fn unit_start(data: &[u8], start: usize) -> usize {
    let mut s = start;
    while s > 0 && data[s - 1] == 0 {
        s -= 1;
    }
    s
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some((i, i + 3));
        }
        i += 1;
    }
    None
}

/// Command-line arguments of the ffmpeg child for these settings and x264 preset.
pub fn ffmpeg_args(s: &EncoderSettings, preset: &str) -> Vec<String> {
    let gop = if s.keyframe_interval > 0 {
        s.keyframe_interval
    } else {
        1_000_000
    };
    let kbps = format!("{}k", s.bitrate_kbps);
    let x264 = String::from(
        "aud=1:repeat-headers=1:scenecut=0:rc-lookahead=0:sliced-threads=0:slices=1:\
         colorprim=bt709:transfer=bt709:colormatrix=bt709",
    );
    [
        "-hide_banner",
        "-loglevel",
        "error",
        "-fflags",
        "nobuffer",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-s",
    ]
    .map(String::from)
    .into_iter()
    .chain([
        format!("{}x{}", s.width, s.height),
        "-r".into(),
        s.fps.to_string(),
        "-i".into(),
        "-".into(),
        "-an".into(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        preset.into(),
        "-tune".into(),
        "zerolatency".into(),
        "-profile:v".into(),
        "baseline".into(),
        "-bf".into(),
        "0".into(),
        "-g".into(),
        gop.to_string(),
        "-b:v".into(),
        kbps.clone(),
        "-maxrate".into(),
        kbps.clone(),
        "-bufsize".into(),
        kbps,
        "-threads".into(),
        s.threads.to_string(),
        "-x264-params".into(),
        x264,
        "-flush_packets".into(),
        "1".into(),
        "-f".into(),
        "h264".into(),
        "-".into(),
    ])
    .collect()
}

/// One encoder process: raw I420 in, Annex-B out. Dropping it kills and reaps the child.
struct Process {
    /// `None` only for the in-memory processes of the tests.
    child: Option<Child>,
    input: PictureWriter,
    output: Receiver<Vec<u8>>,
}

/// Writes pictures to a process on a thread of its own, so a process that stops reading
/// cannot block the video thread for good. The thread ends when this is dropped; a write it
/// is blocked in then fails because the child is killed.
struct PictureWriter {
    pictures: Sender<Vec<u8>>,
    /// The result of each write, with the buffer to use again.
    written: Receiver<std::io::Result<Vec<u8>>>,
    buffer: Vec<u8>,
}

impl PictureWriter {
    fn spawn(mut stdin: impl Write + Send + 'static) -> Result<Self, MediaError> {
        let (pictures, queue) = mpsc::channel::<Vec<u8>>();
        let (done, written) = mpsc::channel();
        std::thread::Builder::new()
            .name("carlink-ffmpeg-in".into())
            .spawn(move || {
                for picture in queue {
                    let result = stdin.write_all(&picture).map(|()| picture);
                    if done.send(result).is_err() {
                        break;
                    }
                }
            })
            .map_err(|source| MediaError::Io {
                what: "starting the encoder input writer",
                source,
            })?;
        Ok(Self {
            pictures,
            written,
            buffer: Vec::new(),
        })
    }

    /// Writes one picture and waits until the process has taken it, at most `stall`. After
    /// an error the process must not be used any more.
    fn write(&mut self, frame: &VideoFrame<'_>, stall: Duration) -> Result<(), MediaError> {
        let failed =
            |what: String| MediaError::ExternalEncoder(format!("writing to ffmpeg: {what}"));
        let ended = || failed("the writer has ended".into());
        let mut picture = std::mem::take(&mut self.buffer);
        picture.clear();
        write_i420(&mut picture, frame).map_err(|e| failed(e.to_string()))?;
        self.pictures.send(picture).map_err(|_| ended())?;
        match self.written.recv_timeout(stall) {
            Ok(Ok(buffer)) => {
                self.buffer = buffer;
                Ok(())
            }
            Ok(Err(e)) => Err(failed(e.to_string())),
            Err(RecvTimeoutError::Timeout) => Err(failed(format!(
                "it took no whole picture within {} ms",
                stall.as_millis()
            ))),
            Err(RecvTimeoutError::Disconnected) => Err(ended()),
        }
    }
}

impl Process {
    /// `false` when the child has ended.
    fn is_alive(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|child| matches!(child.try_wait(), Ok(None)))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Starts an encoder process for the given settings.
type Launcher = Box<dyn FnMut(&EncoderSettings) -> Result<Process, MediaError> + Send>;

/// The external ffmpeg/libx264 encoder.
pub struct FfmpegEncoder {
    settings: EncoderSettings,
    launch: Launcher,
    current: Process,
    /// Started ahead of time for the next IDR.
    standby: Option<Process>,
    /// The last standby could not be started; not tried again before the next change.
    standby_failed: bool,
    splitter: AccessUnitSplitter,
    pending_pts: VecDeque<u64>,
    tracker: ParameterSetTracker,
    /// Pictures given to and access units received from the current process.
    frames_in: u64,
    frames_out: u64,
    /// When the current process took over.
    since: Instant,
    units: Vec<Bytes>,
}

impl std::fmt::Debug for FfmpegEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegEncoder")
            .field("settings", &self.settings)
            .field("standby", &self.standby.is_some())
            .field("frames_in", &self.frames_in)
            .field("frames_out", &self.frames_out)
            .finish_non_exhaustive()
    }
}

impl FfmpegEncoder {
    /// Starts `media.ffmpeg_path` with the preset `media.x264_preset`. Fails with
    /// `NoEncoder` if the binary is not installed and with `ExternalEncoder` for any other
    /// start-up error.
    pub fn start(settings: EncoderSettings, media: &MediaConfig) -> Result<Self, MediaError> {
        let program = media.ffmpeg_path.clone();
        let preset = media.x264_preset.clone();
        Self::with_launcher(
            settings,
            Box::new(move |settings| spawn_ffmpeg(&program, &ffmpeg_args(settings, &preset))),
        )
    }

    fn with_launcher(settings: EncoderSettings, mut launch: Launcher) -> Result<Self, MediaError> {
        let current = launch(&settings)?;
        Ok(Self {
            settings,
            launch,
            current,
            standby: None,
            standby_failed: false,
            splitter: AccessUnitSplitter::new(),
            pending_pts: VecDeque::new(),
            tracker: ParameterSetTracker::default(),
            frames_in: 0,
            frames_out: 0,
            since: Instant::now(),
            units: Vec::new(),
        })
    }

    /// Continues the stream with `next`. Whatever the old process still holds is
    /// discarded, which is safe because `next` begins with an IDR.
    fn install(&mut self, next: Process) {
        self.current = next;
        self.standby_failed = false;
        self.splitter.reset();
        self.units.clear();
        self.pending_pts.clear();
        self.tracker.reset();
        self.frames_in = 0;
        self.frames_out = 0;
        self.since = Instant::now();
    }

    /// Changes to the standby process, or to a new one when there is none.
    fn change_process(&mut self) -> Result<(), MediaError> {
        let mut standby = self.standby.take();
        let next = match standby.take_if(|process| process.is_alive()) {
            Some(process) => process,
            None => (self.launch)(&self.settings)?,
        };
        self.install(next);
        Ok(())
    }

    /// Starts the standby once the current process has put out a picture, so its start
    /// does not compete with the IDR the car is waiting for.
    fn prepare_standby(&mut self) {
        if self.standby.is_some() || self.standby_failed || self.frames_out == 0 {
            return;
        }
        match (self.launch)(&self.settings) {
            Ok(process) => self.standby = Some(process),
            Err(e) => {
                self.standby_failed = true;
                tracing::warn!(error = %e, "no standby encoder; the next IDR takes longer");
            }
        }
    }

    /// Collects every complete access unit now available, without blocking.
    fn collect(&mut self, out: &mut Vec<EncodedVideo>) -> Result<(), MediaError> {
        loop {
            let chunk = match self.current.output.try_recv() {
                Ok(chunk) => chunk,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return Err(MediaError::ExternalEncoder(
                        "ffmpeg closed its output".into(),
                    ));
                }
            };
            self.splitter.push(&chunk, &mut self.units)?;
        }
        self.emit_units(out);
        Ok(())
    }

    /// Collects output until the process holds no more pictures than its normal lag, or
    /// until `wait` has passed. A large picture arrives in several chunks, so the first
    /// chunk is not the end of it.
    fn wait_and_collect(
        &mut self,
        wait: Duration,
        out: &mut Vec<EncodedVideo>,
    ) -> Result<(), MediaError> {
        let lag = usize::from(self.settings.threads.max(1));
        let deadline = Instant::now() + wait;
        loop {
            self.collect(out)?;
            let left = deadline.saturating_duration_since(Instant::now());
            if self.pending_pts.len() <= lag || left.is_zero() {
                break;
            }
            match self.current.output.recv_timeout(left) {
                Ok(chunk) => self.splitter.push(&chunk, &mut self.units)?,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(MediaError::ExternalEncoder(
                        "ffmpeg closed its output".into(),
                    ));
                }
            }
        }
        if self.pending_pts.len() > lag + MAX_HELD_PICTURES {
            return Err(MediaError::ExternalEncoder(
                "ffmpeg takes pictures but puts none out".into(),
            ));
        }
        Ok(())
    }

    fn emit_units(&mut self, out: &mut Vec<EncodedVideo>) {
        for au in std::mem::take(&mut self.units) {
            let pts_us = self.pending_pts.pop_front().unwrap_or(0);
            self.tracker.observe(&au, out);
            let keyframe = avc::contains_idr(&au);
            out.push(EncodedVideo::Frame {
                data: au,
                keyframe,
                pts_us,
            });
            self.frames_out += 1;
        }
    }

    /// `true` when a process change for an IDR is allowed now (the current process has
    /// encoded nothing yet, or it took over long enough ago).
    fn change_allowed(&self) -> bool {
        self.frames_in == 0 || self.since.elapsed() >= RESTART_MIN_INTERVAL
    }
}

/// Starts ffmpeg with threads that write its input, read its output and log its stderr. All
/// end with the process.
fn spawn_ffmpeg(program: &Path, args: &[String]) -> Result<Process, MediaError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(program, e))?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (tx, output) = mpsc::channel::<Vec<u8>>();
    let (Some(stdin), Some(mut stdout), Some(stderr)) = (stdin, stdout, stderr) else {
        return Err(MediaError::ExternalEncoder("no pipes to ffmpeg".into()));
    };
    let input = PictureWriter::spawn(stdin)?;
    // From here on an early return kills the child.
    let process = Process {
        child: Some(child),
        input,
        output,
    };
    spawn_stderr_logger(stderr)?;
    std::thread::Builder::new()
        .name("carlink-ffmpeg-out".into())
        .spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|e| MediaError::Io {
            what: "starting the encoder output reader",
            source: e,
        })?;
    Ok(process)
}

/// Maps a failure to start ffmpeg: a missing binary means no encoder is available, any
/// other failure is an external-encoder error.
fn spawn_error(program: &Path, e: std::io::Error) -> MediaError {
    let program = program.display();
    if e.kind() == std::io::ErrorKind::NotFound {
        MediaError::NoEncoder(format!("`{program}` is not installed (media.ffmpeg_path)"))
    } else {
        MediaError::ExternalEncoder(format!("cannot start `{program}`: {e}"))
    }
}

/// Forwards ffmpeg's stderr to the log. Lines beyond [`STDERR_LINE_LIMIT`] are drained
/// but not logged, so a chatty process cannot block on a full pipe.
fn spawn_stderr_logger(stderr: std::process::ChildStderr) -> Result<(), MediaError> {
    std::thread::Builder::new()
        .name("carlink-ffmpeg-err".into())
        .spawn(move || {
            let mut logged = 0usize;
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if logged < STDERR_LINE_LIMIT {
                    logged += 1;
                    tracing::warn!(target: "ffmpeg", "{line}");
                }
            }
        })
        .map(|_| ())
        .map_err(|e| MediaError::Io {
            what: "starting the encoder log reader",
            source: e,
        })
}

/// Writes the three I420 planes of `frame` honouring its stride.
fn write_i420(out: &mut dyn Write, frame: &VideoFrame<'_>) -> std::io::Result<()> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    for y in 0..h {
        if let Some(row) = frame.row(y as u32) {
            out.write_all(row)?;
        }
    }
    let cw = w / 2;
    let ch = h / 2;
    let cs = frame.stride.div_ceil(2);
    let u_base = frame.stride * h;
    let v_base = u_base + cs * ch;
    for plane_base in [u_base, v_base] {
        for y in 0..ch {
            let start = plane_base + y * cs;
            if let Some(row) = frame.data.get(start..start + cw) {
                out.write_all(row)?;
            }
        }
    }
    Ok(())
}

impl H264Encoder for FfmpegEncoder {
    fn encode(
        &mut self,
        frame: &VideoFrame<'_>,
        force_keyframe: bool,
        out: &mut Vec<EncodedVideo>,
    ) -> Result<(), MediaError> {
        if frame.format != PixelFormat::I420
            || frame.width != self.settings.width
            || frame.height != self.settings.height
        {
            return Err(MediaError::InvalidFrame(format!(
                "external encoder takes I420 {}x{}, got {:?} {}x{}",
                self.settings.width, self.settings.height, frame.format, frame.width, frame.height
            )));
        }
        // The caller checks `keyframe_available` first; a change that is too soon is
        // skipped here as well so the rate limit holds on every path.
        if force_keyframe && self.frames_in > 0 && self.change_allowed() {
            self.change_process()?;
        }
        self.current.input.write(frame, INPUT_STALL)?;
        self.pending_pts.push_back(frame.pts_us);
        self.frames_in += 1;
        let wait = Duration::from_micros(1_000_000 / u64::from(self.settings.fps.max(1)) / 2);
        self.wait_and_collect(wait, out)?;
        self.prepare_standby();
        Ok(())
    }

    fn set_bitrate(&mut self, kbps: u32) -> Result<(), MediaError> {
        if kbps < 100 {
            return Err(MediaError::Config(
                "bitrate must be at least 100 kbit/s".into(),
            ));
        }
        if kbps == self.settings.bitrate_kbps {
            return Ok(());
        }
        let settings = EncoderSettings {
            bitrate_kbps: kbps,
            ..self.settings
        };
        // On a failure the current process goes on with the old bitrate.
        let next = (self.launch)(&settings)?;
        self.settings = settings;
        self.standby = None;
        self.install(next);
        Ok(())
    }

    fn keyframe_available(&self) -> bool {
        self.change_allowed()
    }

    fn name(&self) -> &'static str {
        "ffmpeg-libx264"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> EncoderSettings {
        EncoderSettings {
            width: 1920,
            height: 720,
            fps: 30,
            bitrate_kbps: 4000,
            keyframe_interval: 0,
            threads: 1,
            max_qp: 42,
        }
    }

    #[test]
    fn args_carry_geometry_rate_and_bitrate() {
        let args = ffmpeg_args(&settings(), "superfast");
        let pos = |flag: &str| args.iter().position(|a| a == flag).unwrap();
        assert_eq!(args[pos("-s") + 1], "1920x720");
        assert_eq!(args[pos("-r") + 1], "30");
        assert_eq!(args[pos("-b:v") + 1], "4000k");
        assert_eq!(args[pos("-g") + 1], "1000000");
        assert_eq!(args[pos("-threads") + 1], "1");
        assert!(args.iter().any(|a| a.contains("aud=1")));
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn args_ask_for_low_latency_io() {
        let args = ffmpeg_args(&settings(), "superfast");
        let input = args.iter().position(|a| a == "-i").unwrap();
        let before_input = &args[..input];
        assert_eq!(
            before_input
                .windows(2)
                .find(|w| w[0] == "-fflags")
                .map(|w| w[1].as_str()),
            Some("nobuffer")
        );
        assert!(before_input.windows(2).any(|w| w == ["-probesize", "32"]));
        assert!(
            before_input
                .windows(2)
                .any(|w| w == ["-analyzeduration", "0"])
        );
        let flush = args.iter().position(|a| a == "-flush_packets").unwrap();
        assert_eq!(args[flush + 1], "1");
        assert!(flush > input, "flush is an output option");
        assert_eq!(args[pos_of(&args, "-preset") + 1], "superfast");
    }

    fn pos_of(args: &[String], flag: &str) -> usize {
        args.iter().position(|a| a == flag).unwrap()
    }

    #[test]
    fn the_preset_comes_from_the_configuration() {
        let args = ffmpeg_args(&settings(), "veryfast");
        assert_eq!(args[pos_of(&args, "-preset") + 1], "veryfast");
    }

    #[test]
    fn a_picture_is_one_slice_with_any_number_of_threads() {
        for threads in [1, 4] {
            let args = ffmpeg_args(
                &EncoderSettings {
                    threads,
                    ..settings()
                },
                "superfast",
            );
            assert_eq!(args[pos_of(&args, "-threads") + 1], threads.to_string());
            let x264 = &args[pos_of(&args, "-x264-params") + 1];
            assert!(x264.contains("sliced-threads=0:slices=1"), "{x264}");
        }
    }

    #[test]
    fn periodic_keyframes_set_the_gop() {
        let mut s = settings();
        s.keyframe_interval = 30;
        let args = ffmpeg_args(&s, "superfast");
        let pos = args.iter().position(|a| a == "-g").unwrap();
        assert_eq!(args[pos + 1], "30");
    }

    #[test]
    fn splitter_emits_units_at_delimiters() {
        let aud = [0, 0, 0, 1, 0x09, 0xf0];
        let mut stream = Vec::new();
        stream.extend_from_slice(&aud);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 1, 2, 3]);
        stream.extend_from_slice(&[0, 0, 1, 0x65, 9]);
        stream.extend_from_slice(&aud);
        stream.extend_from_slice(&[0, 0, 1, 0x41, 7]);

        // Feed it one byte at a time: the result must not depend on chunking.
        let mut s = AccessUnitSplitter::new();
        let mut out = Vec::new();
        for b in &stream {
            s.push(&[*b], &mut out).unwrap();
        }
        assert_eq!(out.len(), 1, "only the first unit is complete");
        assert!(out[0].starts_with(&aud));
        assert!(out[0].ends_with(&[0, 0, 1, 0x65, 9]));
        let last = s.finish().unwrap();
        assert!(last.starts_with(&aud));
        assert!(last.ends_with(&[0, 0, 1, 0x41, 7]));
        assert!(s.finish().is_none());
    }

    #[test]
    fn splitter_two_chunks_match_one() {
        let mut stream = Vec::new();
        for i in 0..3u8 {
            stream.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xf0]);
            stream.extend_from_slice(&[0, 0, 1, 0x41, i]);
        }
        let mut whole = AccessUnitSplitter::new();
        let mut a = Vec::new();
        whole.push(&stream, &mut a).unwrap();

        let mut parts = AccessUnitSplitter::new();
        let mut b = Vec::new();
        parts.push(&stream[..5], &mut b).unwrap();
        parts.push(&stream[5..], &mut b).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn splitter_refuses_runaway_output() {
        let mut s = AccessUnitSplitter::new();
        let mut out = Vec::new();
        let junk = vec![0x55u8; MAX_ACCESS_UNIT_BYTES / 2 + 1];
        assert!(s.push(&junk, &mut out).is_ok());
        assert!(s.push(&junk, &mut out).is_err());
        assert!(s.finish().is_none());
    }

    #[test]
    fn missing_binary_is_reported_as_no_encoder() {
        let media = MediaConfig {
            ffmpeg_path: "/nonexistent/carlink-test-ffmpeg".into(),
            ..MediaConfig::default()
        };
        let err = FfmpegEncoder::start(settings(), &media).unwrap_err();
        assert!(matches!(&err, MediaError::NoEncoder(m) if m.contains("carlink-test-ffmpeg")));
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(matches!(
            spawn_error(Path::new("ffmpeg"), denied),
            MediaError::ExternalEncoder(_)
        ));
    }

    /// Input side of an in-memory encoder process with x264's output pattern: parameter
    /// sets and an IDR first, then predicted pictures, each after a delimiter.
    struct FakeStdin {
        frame_len: usize,
        received: usize,
        tag: u8,
        output: mpsc::Sender<Vec<u8>>,
    }

    impl Write for FakeStdin {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let before = self.received / self.frame_len;
            self.received += buf.len();
            for frame in before..self.received / self.frame_len {
                let mut au = vec![0, 0, 0, 1, 0x09, 0xf0];
                if frame == 0 {
                    au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, self.tag]);
                    au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
                    au.extend_from_slice(&[0, 0, 1, 0x65, self.tag]);
                } else {
                    au.extend_from_slice(&[0, 0, 1, 0x41, self.tag]);
                }
                let _ = self.output.send(au);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The bitrates of the processes started so far.
    type Launches = std::sync::Arc<std::sync::Mutex<Vec<u32>>>;

    fn small() -> EncoderSettings {
        EncoderSettings {
            width: 4,
            height: 4,
            fps: 1000,
            ..settings()
        }
    }

    /// An encoder on in-memory processes. The `n`th launch (from 1) fails if `fails(n)`.
    fn fake_encoder(fails: fn(usize) -> bool) -> (FfmpegEncoder, Launches) {
        let launches = Launches::default();
        let log = launches.clone();
        let encoder = FfmpegEncoder::with_launcher(
            small(),
            Box::new(move |s| {
                let mut log = log.lock().unwrap();
                log.push(s.bitrate_kbps);
                if fails(log.len()) {
                    return Err(MediaError::ExternalEncoder("refused".into()));
                }
                let (tx, output) = mpsc::channel();
                Ok(Process {
                    child: None,
                    input: PictureWriter::spawn(FakeStdin {
                        frame_len: 24,
                        received: 0,
                        tag: log.len() as u8,
                        output: tx,
                    })?,
                    output,
                })
            }),
        )
        .unwrap();
        (encoder, launches)
    }

    /// Encodes one picture and returns `(keyframe, pts)` of the frames that came out.
    fn encode(encoder: &mut FfmpegEncoder, pts: u64, force: bool) -> Vec<(bool, u64)> {
        let data = [0u8; 24];
        let frame = VideoFrame::new(PixelFormat::I420, 4, 4, 4, &data, pts).unwrap();
        let mut out = Vec::new();
        encoder.encode(&frame, force, &mut out).unwrap();
        out.iter()
            .filter_map(|u| match u {
                EncodedVideo::Frame {
                    keyframe, pts_us, ..
                } => Some((*keyframe, *pts_us)),
                EncodedVideo::Config { .. } => None,
            })
            .collect()
    }

    /// Makes the current process old enough to be changed for an IDR.
    fn age(encoder: &mut FfmpegEncoder) {
        encoder.since = Instant::now()
            .checked_sub(RESTART_MIN_INTERVAL)
            .expect("the host has been up for a second");
    }

    #[test]
    fn a_forced_idr_uses_the_standby_process() {
        let (mut enc, launches) = fake_encoder(|_| false);
        assert!(encode(&mut enc, 1, false).is_empty(), "one picture of lag");
        assert_eq!(
            launches.lock().unwrap().len(),
            1,
            "no standby before output"
        );
        assert_eq!(encode(&mut enc, 2, false), [(true, 1)]);
        assert_eq!(launches.lock().unwrap().len(), 2, "the standby is ready");

        // Too soon: the picture is encoded, without an IDR and without a new process.
        assert!(!enc.keyframe_available());
        assert_eq!(encode(&mut enc, 3, true), [(false, 2)]);
        assert_eq!(launches.lock().unwrap().len(), 2);

        age(&mut enc);
        assert!(enc.keyframe_available());
        // Picture 3 stays behind in the old process; nothing had to be started.
        assert!(encode(&mut enc, 4, true).is_empty());
        assert_eq!(launches.lock().unwrap().len(), 2);
        assert_eq!(encode(&mut enc, 5, false), [(true, 4)]);
        assert_eq!(launches.lock().unwrap().len(), 3, "the next standby");
    }

    #[test]
    fn a_missing_standby_only_costs_a_start() {
        let (mut enc, launches) = fake_encoder(|n| n == 2);
        encode(&mut enc, 1, false);
        encode(&mut enc, 2, false);
        encode(&mut enc, 3, false);
        assert_eq!(
            launches.lock().unwrap().len(),
            2,
            "one failed try, no retries"
        );
        age(&mut enc);
        encode(&mut enc, 4, true);
        assert_eq!(encode(&mut enc, 5, false), [(true, 4)]);
        assert_eq!(
            launches.lock().unwrap().len(),
            4,
            "a start and a new standby"
        );
    }

    #[test]
    fn a_bitrate_change_replaces_the_standby_too() {
        let (mut enc, launches) = fake_encoder(|n| n == 5);
        encode(&mut enc, 1, false);
        encode(&mut enc, 2, false);
        enc.set_bitrate(2000).unwrap();
        encode(&mut enc, 3, false);
        assert_eq!(encode(&mut enc, 4, false), [(true, 3)]);
        assert_eq!(*launches.lock().unwrap(), [4000, 4000, 2000, 2000]);
        // The same value again changes nothing.
        enc.set_bitrate(2000).unwrap();
        assert_eq!(launches.lock().unwrap().len(), 4);
        // A process that does not start leaves the running one in place.
        assert!(enc.set_bitrate(3000).is_err());
        assert_eq!(enc.settings.bitrate_kbps, 2000);
        assert_eq!(encode(&mut enc, 5, false), [(false, 4)]);
    }

    /// Blocks in `write` until the other end of the channel is dropped, like the pipe of a
    /// process that has stopped reading.
    struct StuckStdin(mpsc::Receiver<()>);

    impl Write for StuckStdin {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_process_that_stops_reading_is_an_error_not_a_hang() {
        let (kill, killed) = mpsc::channel();
        let mut input = PictureWriter::spawn(StuckStdin(killed)).unwrap();
        let data = [0u8; 24];
        let frame = VideoFrame::new(PixelFormat::I420, 4, 4, 4, &data, 1).unwrap();
        let started = Instant::now();
        let err = input.write(&frame, Duration::from_millis(50)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(err.to_string().contains("no whole picture"), "{err}");
        // Killing the child breaks the pipe, which ends the blocked write.
        drop(kill);
        let end = input.written.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(end.is_err());
    }

    /// An encoder whose process output is sent by the test. It waits 500 ms for output.
    fn encoder_with_output() -> (FfmpegEncoder, mpsc::Sender<Vec<u8>>) {
        let (tx, output) = mpsc::channel();
        let mut output = Some(output);
        let encoder = FfmpegEncoder::with_launcher(
            EncoderSettings { fps: 1, ..small() },
            Box::new(move |_| {
                Ok(Process {
                    child: None,
                    input: PictureWriter::spawn(std::io::sink())?,
                    output: output
                        .take()
                        .ok_or_else(|| MediaError::ExternalEncoder("one process only".into()))?,
                })
            }),
        )
        .unwrap();
        (encoder, tx)
    }

    #[test]
    fn a_picture_in_several_chunks_comes_out_in_the_same_call() {
        let (mut enc, tx) = encoder_with_output();
        let started = Instant::now();
        assert!(encode(&mut enc, 1, false).is_empty());
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "no output is due after the first picture, so there is no wait"
        );
        let writer = std::thread::spawn(move || {
            for chunk in [
                &[0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x65][..],
                &[1, 2, 3],
                &[0, 0, 0, 1, 0x09, 0xf0],
            ] {
                std::thread::sleep(Duration::from_millis(20));
                tx.send(chunk.to_vec()).unwrap();
            }
            tx
        });
        assert_eq!(encode(&mut enc, 2, false), [(true, 1)]);
        drop(writer.join().unwrap());
    }

    #[test]
    fn a_process_that_puts_nothing_out_is_an_error() {
        let (mut enc, _tx) = encoder_with_output();
        enc.settings.fps = 100_000;
        let data = [0u8; 24];
        let frame = VideoFrame::new(PixelFormat::I420, 4, 4, 4, &data, 1).unwrap();
        let mut out = Vec::new();
        let calls = (0..1000)
            .take_while(|_| enc.encode(&frame, false, &mut out).is_ok())
            .count();
        assert_eq!(calls, 1 + MAX_HELD_PICTURES);
        assert!(out.is_empty());
    }

    /// Runs the real ffmpeg on `PATH`. Run it with `--ignored --nocapture`, on the Pi in
    /// release mode, to see the cost of a forced IDR.
    #[test]
    #[ignore = "needs ffmpeg with libx264 on PATH"]
    fn real_ffmpeg_makes_single_slice_pictures_and_quick_idrs() {
        let (w, h) = (1920usize, 720usize);
        let mut enc = FfmpegEncoder::start(settings(), &MediaConfig::default()).unwrap();
        let mut data = vec![128u8; w * h * 3 / 2];
        let interval = Duration::from_millis(33);
        let mut asked: Option<Instant> = None;
        let mut idr_pts = Vec::new();
        let mut last_pts = 0;
        for n in 1..=150u64 {
            let started = Instant::now();
            for (i, y) in data[..w * h].iter_mut().enumerate() {
                *y = (i / w + (i % w) + n as usize * 8) as u8;
            }
            let frame =
                VideoFrame::new(PixelFormat::I420, w as u32, h as u32, w, &data, n).unwrap();
            let force = n == 60 || n == 120;
            if force {
                assert!(enc.standby.is_some() && enc.keyframe_available());
                asked = Some(Instant::now());
            }
            let mut out = Vec::new();
            enc.encode(&frame, force, &mut out).unwrap();
            for unit in &out {
                let EncodedVideo::Frame {
                    data,
                    keyframe,
                    pts_us,
                } = unit
                else {
                    continue;
                };
                assert!(*pts_us > last_pts, "{pts_us} after {last_pts}");
                last_pts = *pts_us;
                let mut slices = 0;
                let mut at = 0;
                while let Some((_, payload)) = find_start_code(data, at) {
                    slices += usize::from(matches!(data[payload] & 0x1f, 1 | 5));
                    at = payload;
                }
                assert_eq!(slices, 1, "slices in picture {pts_us}");
                if *keyframe {
                    idr_pts.push(*pts_us);
                    if let Some(asked) = asked.take() {
                        println!("forced IDR of picture {pts_us} after {:?}", asked.elapsed());
                    }
                }
            }
            std::thread::sleep(interval.saturating_sub(started.elapsed()));
        }
        assert_eq!(
            idr_pts,
            [1, 60, 120],
            "IDRs only at the start and on request"
        );
        assert!(last_pts >= 148, "output keeps up: {last_pts}");
    }
}
