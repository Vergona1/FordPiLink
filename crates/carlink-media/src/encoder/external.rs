//! The `external` back end: an `ffmpeg` child process running libx264, fed with raw I420
//! on stdin and read as Annex-B on stdout.
//!
//! Limits of this path, all visible in the code below:
//! * A forced IDR restarts the process (ffmpeg has no runtime keyframe command). The
//!   restart costs a few hundred milliseconds, so two restarts are at least one second
//!   apart; a request that comes sooner stays pending (see `keyframe_available`).
//! * An access unit is complete only when the next one starts (access unit delimiters),
//!   so the output lags the input by one frame. `encode` waits up to half a frame for the
//!   output of the previous frame; the video loop repeats the last picture while idle so
//!   the newest frame comes out too.
//! * Bitrate changes also restart the process.
//! * ffmpeg's stderr is forwarded to the log (at most 50 lines per process).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use carlink_core::media::{EncodedVideo, PixelFormat, VideoFrame};

use super::{EncoderSettings, H264Encoder, ParameterSetTracker};
use crate::avc;
use crate::error::MediaError;

/// Program name of the external encoder, looked up on `PATH`.
pub const FFMPEG_PROGRAM: &str = "ffmpeg";
/// Largest access unit we accept before declaring the stream broken (spec 03 section 8.1).
const MAX_ACCESS_UNIT_BYTES: usize = 4 * 1024 * 1024;
/// How long a restart waits for the last access unit to drain.
const FLUSH_WAIT: Duration = Duration::from_millis(500);
/// Minimum time between two process restarts that exist only to produce an IDR.
const RESTART_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// ffmpeg stderr lines logged per process; the rest is drained and dropped.
const STDERR_LINE_LIMIT: usize = 50;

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

/// Command-line arguments of the ffmpeg child for these settings.
pub fn ffmpeg_args(s: &EncoderSettings) -> Vec<String> {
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
        "superfast".into(),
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

/// The external ffmpeg/libx264 encoder.
#[derive(Debug)]
pub struct FfmpegEncoder {
    settings: EncoderSettings,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    output: Option<Receiver<Vec<u8>>>,
    splitter: AccessUnitSplitter,
    pending_pts: VecDeque<u64>,
    tracker: ParameterSetTracker,
    frames_since_start: u64,
    spawned_at: Instant,
    units: Vec<Bytes>,
}

impl FfmpegEncoder {
    /// Starts the child process. Fails with `NoEncoder` if the binary is not installed and
    /// with `ExternalEncoder` for any other start-up error.
    pub fn start(settings: EncoderSettings) -> Result<Self, MediaError> {
        let mut encoder = Self {
            settings,
            child: None,
            stdin: None,
            output: None,
            splitter: AccessUnitSplitter::new(),
            pending_pts: VecDeque::new(),
            tracker: ParameterSetTracker::default(),
            frames_since_start: 0,
            spawned_at: Instant::now(),
            units: Vec::new(),
        };
        encoder.spawn()?;
        Ok(encoder)
    }

    fn spawn(&mut self) -> Result<(), MediaError> {
        let mut child = Command::new(FFMPEG_PROGRAM)
            .args(ffmpeg_args(&self.settings))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(spawn_error)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| MediaError::ExternalEncoder("no stdin pipe".into()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| MediaError::ExternalEncoder("no stdout pipe".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| MediaError::ExternalEncoder("no stderr pipe".into()))?;
        spawn_stderr_logger(stderr)?;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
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
        self.child = Some(child);
        self.stdin = Some(stdin);
        self.output = Some(rx);
        self.splitter.reset();
        self.pending_pts.clear();
        self.tracker.reset();
        self.frames_since_start = 0;
        self.spawned_at = Instant::now();
        Ok(())
    }

    /// Collects every complete access unit now available, without blocking.
    fn collect(&mut self, out: &mut Vec<EncodedVideo>) -> Result<(), MediaError> {
        loop {
            let chunk = match self.output.as_ref().map(Receiver::try_recv) {
                Some(Ok(chunk)) => chunk,
                Some(Err(TryRecvError::Empty)) | None => break,
                Some(Err(TryRecvError::Disconnected)) => {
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

    /// Waits up to `wait` for ffmpeg's output, then collects whatever else is ready.
    fn wait_and_collect(
        &mut self,
        wait: Duration,
        out: &mut Vec<EncodedVideo>,
    ) -> Result<(), MediaError> {
        if let Some(rx) = self.output.as_ref() {
            match rx.recv_timeout(wait) {
                Ok(chunk) => self.splitter.push(&chunk, &mut self.units)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(MediaError::ExternalEncoder(
                        "ffmpeg closed its output".into(),
                    ));
                }
            }
        }
        self.collect(out)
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
        }
    }

    /// Ends the current process cleanly: closes its input so it flushes, emits the last
    /// access unit, then kills and reaps it.
    fn restart(&mut self, out: &mut Vec<EncodedVideo>) -> Result<(), MediaError> {
        drop(self.stdin.take());
        if let Some(rx) = self.output.take() {
            while let Ok(chunk) = rx.recv_timeout(FLUSH_WAIT) {
                self.splitter.push(&chunk, &mut self.units)?;
            }
        }
        self.emit_units(out);
        if let Some(au) = self.splitter.finish() {
            let pts_us = self.pending_pts.pop_front().unwrap_or(0);
            self.tracker.observe(&au, out);
            let keyframe = avc::contains_idr(&au);
            out.push(EncodedVideo::Frame {
                data: au,
                keyframe,
                pts_us,
            });
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.spawn()
    }

    /// `true` when a restart for an IDR is allowed now (no restart, or the last one is old
    /// enough).
    fn restart_allowed(&self) -> bool {
        self.frames_since_start == 0 || self.spawned_at.elapsed() >= RESTART_MIN_INTERVAL
    }
}

/// Maps a failure to start ffmpeg: a missing binary means no encoder is available, any
/// other failure is an external-encoder error.
fn spawn_error(e: std::io::Error) -> MediaError {
    if e.kind() == std::io::ErrorKind::NotFound {
        MediaError::NoEncoder(format!(
            "`{FFMPEG_PROGRAM}` is not installed or not on PATH"
        ))
    } else {
        MediaError::ExternalEncoder(format!("cannot start `{FFMPEG_PROGRAM}`: {e}"))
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

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Writes the three I420 planes of `frame` honouring its stride.
fn write_i420(stdin: &mut ChildStdin, frame: &VideoFrame<'_>) -> std::io::Result<()> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    for y in 0..h {
        if let Some(row) = frame.row(y as u32) {
            stdin.write_all(row)?;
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
                stdin.write_all(row)?;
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
        // The caller checks `keyframe_available` first; a restart that is too soon is
        // skipped here as well so the rate limit holds on every path.
        let force = force_keyframe && self.restart_allowed();
        if force && self.frames_since_start > 0 {
            self.restart(out)?;
        }
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| MediaError::ExternalEncoder("encoder process is not running".into()))?;
        write_i420(stdin, frame)
            .map_err(|e| MediaError::ExternalEncoder(format!("writing to ffmpeg: {e}")))?;
        self.pending_pts.push_back(frame.pts_us);
        self.frames_since_start += 1;
        let wait = Duration::from_micros(1_000_000 / u64::from(self.settings.fps.max(1)) / 2);
        self.wait_and_collect(wait, out)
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
        self.settings.bitrate_kbps = kbps;
        let mut discard = Vec::new();
        self.restart(&mut discard)
    }

    fn keyframe_available(&self) -> bool {
        self.restart_allowed()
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
        }
    }

    #[test]
    fn args_carry_geometry_rate_and_bitrate() {
        let args = ffmpeg_args(&settings());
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
        let args = ffmpeg_args(&settings());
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
    fn periodic_keyframes_set_the_gop() {
        let mut s = settings();
        s.keyframe_interval = 30;
        let args = ffmpeg_args(&s);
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
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(matches!(spawn_error(missing), MediaError::NoEncoder(_)));
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(matches!(
            spawn_error(denied),
            MediaError::ExternalEncoder(_)
        ));
    }

    fn idle_encoder(frames_since_start: u64) -> FfmpegEncoder {
        FfmpegEncoder {
            settings: settings(),
            child: None,
            stdin: None,
            output: None,
            splitter: AccessUnitSplitter::new(),
            pending_pts: VecDeque::new(),
            tracker: ParameterSetTracker::default(),
            frames_since_start,
            spawned_at: Instant::now(),
            units: Vec::new(),
        }
    }

    #[test]
    fn idr_restarts_are_rate_limited() {
        // Nothing has been encoded by this process yet, so no restart is needed.
        assert!(idle_encoder(0).keyframe_available());
        // A process that has encoded frames and was started just now must not restart.
        assert!(!idle_encoder(5).keyframe_available());
    }
}
