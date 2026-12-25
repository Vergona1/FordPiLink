//! The audio task of a session (spec 03 §7, §11.2, §11.3; spec 07 §4.4, §7.3).
//!
//! One task per session, separate from video. It owns the three PCM inputs,
//! the single MainAudio (type 100) stream and the optional AltAudio (type 101)
//! stream. RTP is paced on an absolute schedule in the task's own loop; every
//! RTSP exchange (TEARDOWN, `modesChanged`, SETUP) runs in a helper task, so a
//! slow head unit never stalls a packet and never touches video. A refused or
//! unanswered audio SETUP is logged and retried later; it never ends the
//! session.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::config::link::CarPlayConfig;
use carlink_core::error::{ServiceError, ServiceResult};
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::media::{AudioFormat, AudioStreamKind, PcmChunk};
use carlink_core::services::{
    SpeechCloseReason, SpeechControl, SpeechDirection, SpeechKind, SpeechRequest, SpeechStream,
};
use tokio::net::UdpSocket;
use tokio::sync::{OwnedMutexGuard, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, sleep_until};

use crate::audio::{
    AudioAction, AudioCipher, AudioFormatEntry, AudioSetup, AudioStreamManager, ChosenFormat,
    FormatRequest, LevelMeter, PlayoutBuffer, ReorderBuffer, ReplyTally, RtpDepacketizer,
    RtpPacketizer, audio_type_name, choose_format, convert_pcm, mix_into, mono_bit_for_rate,
    parse_setup_reply, setup_body, sync_packet, teardown_body,
};
use crate::channel::{Control, command_request, decode_body, plist_request};
use crate::crypto::random_bytes;
use crate::modes::{Entity, ModesArbiter};
use crate::pairing::data_stream_keys;
use crate::timing::ntp_now;
use crate::{AirPlayError, Shared};

/// MainAudio stream type.
pub(crate) const MAIN_AUDIO: i64 = 100;
/// AltAudio stream type.
pub(crate) const ALT_AUDIO: i64 = 101;
/// Microphone packets tolerated out of order (spec 03 §11.3).
const MIC_REORDER_WINDOW: usize = 3;
/// Microphone chunks kept for a slow consumer before the oldest go.
const MIC_QUEUE: usize = 64;
/// Speaker chunks the consumer may queue ahead of the playout buffer.
const SPEAKER_QUEUE: usize = 16;
/// An alert stream with no audio for this long is released.
const ALERT_IDLE: Duration = Duration::from_millis(600);
/// First wait before a refused media or alert SETUP is tried again.
const RETRY_FIRST: Duration = Duration::from_secs(2);
/// Longest wait between such retries (spec 03 §9.4: "wait up to 60 s").
const RETRY_MAX: Duration = Duration::from_secs(60);
/// Lead of the music, whose blocks may come up to 100 ms late.
const MEDIA_TARGET_MS: u32 = 120;
/// Lead of prompts and the ringtone, which must be heard soon.
const PROMPT_TARGET_MS: u32 = 20;
/// The most that is kept of music, prompts and the ringtone each.
const MEDIA_MAX_MS: u32 = 500;
/// Music and calls that lie this much above their lead for this long go back to
/// it. Otherwise one stall would leave all that follows late.
const SURPLUS_MS: u32 = 80;
const SURPLUS_FOR_MS: u32 = 3_000;
/// Samples up to this are silence.
const QUIET: u16 = 64;
/// An app that begins to sound after this pause, and for no longer than that,
/// speaks. Music goes on.
const SPOKEN_AFTER: Duration = Duration::from_millis(500);
const SPOKEN_FOR: Duration = Duration::from_secs(12);
/// Playout counters are logged this often, when there is something to tell.
const STATS_PERIOD: Duration = Duration::from_secs(10);
/// A packet this late is worth a log line; less is normal timer jitter.
const LATE_TICK: Duration = Duration::from_millis(30);
/// Microphone statistics period during a turn (spec 07 §7.7).
const MIC_LOG_PERIOD: Duration = Duration::from_secs(2);
/// A pause this long between prompt chunks ends one prompt.
const PROMPT_GAP: Duration = Duration::from_millis(300);
/// Sync packet period (spec 03 §11.2).
const SYNC_PERIOD: Duration = Duration::from_secs(1);

/// The three PCM inputs of [`crate::SessionIo`], kept across sessions.
#[derive(Debug)]
pub(crate) struct AudioInputs {
    /// 48 kHz stereo from the media sink.
    pub(crate) media: mpsc::Receiver<PcmChunk>,
    /// Navigation prompts.
    pub(crate) nav: mpsc::Receiver<PcmChunk>,
    /// Ringtone.
    pub(crate) alert: mpsc::Receiver<PcmChunk>,
}

/// Requests to the audio task.
pub(crate) enum AudioCmd {
    /// `SpeechAudio::open`.
    Open {
        request: SpeechRequest,
        reply: oneshot::Sender<ServiceResult<SpeechStream>>,
    },
    /// `SpeechControl::set_direction`.
    Direction {
        id: u64,
        speaking: bool,
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    /// `SpeechControl::flush_playout`.
    Flush { id: u64, reply: oneshot::Sender<()> },
    /// `SpeechControl::close`, or the stream was dropped.
    Close {
        id: u64,
        reply: Option<oneshot::Sender<()>>,
    },
    /// A phone call became active: the assistant gives way.
    PhoneCall,
    /// The car took or borrowed MainAudio (the arbiter already says so).
    CarTookAudio,
    /// MainAudio came back, or something else changed: plan again.
    Replan,
    /// The session ends: stop, and say which stream types the car still has.
    Shutdown { reply: oneshot::Sender<Vec<i64>> },
}

impl std::fmt::Debug for AudioCmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Open { .. } => "Open",
            Self::Direction { .. } => "Direction",
            Self::Flush { .. } => "Flush",
            Self::Close { .. } => "Close",
            Self::PhoneCall => "PhoneCall",
            Self::CarTookAudio => "CarTookAudio",
            Self::Replan => "Replan",
            Self::Shutdown { .. } => "Shutdown",
        };
        f.write_str(name)
    }
}

/// What the task needs from the session.
pub(crate) struct AudioContext {
    pub(crate) cfg: CarPlayConfig,
    pub(crate) ctl: Arc<Control>,
    pub(crate) arbiter: Arc<Mutex<ModesArbiter>>,
    pub(crate) events: EventBus,
    pub(crate) shared: Arc<Shared>,
    /// `/info.audioFormats`.
    pub(crate) formats: Vec<AudioFormatEntry>,
    /// The pair-verify secret in profile B; `None` in profile A.
    pub(crate) secret: Option<[u8; 32]>,
    pub(crate) addr: IpAddr,
    pub(crate) ifindex: u32,
}

impl std::fmt::Debug for AudioContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioContext").finish_non_exhaustive()
    }
}

fn lock_arbiter(arbiter: &Mutex<ModesArbiter>) -> std::sync::MutexGuard<'_, ModesArbiter> {
    arbiter
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The duplex format for a speech kind: the caller's rate first, then the
/// configured order, limited to what the car both plays and records.
pub(crate) fn duplex_format(
    formats: &[AudioFormatEntry],
    cfg: &CarPlayConfig,
    kind: AudioStreamKind,
    preferred_rate: Option<u32>,
) -> Option<ChosenFormat> {
    let configured = match kind {
        AudioStreamKind::Telephony => &cfg.audio.telephony_rate_preference,
        _ => &cfg.audio.speech_rate_preference,
    };
    let bits: Vec<u32> = preferred_rate
        .into_iter()
        .chain(configured.iter().copied())
        .filter_map(mono_bit_for_rate)
        .collect();
    choose_format(
        formats,
        FormatRequest {
            stream_type: MAIN_AUDIO,
            audio_type: audio_type_name(kind),
            duplex: true,
        },
        &bits,
    )
}

/// The playback-only format of a kind (spec 03 §7.3 preference orders).
fn playback_format(formats: &[AudioFormatEntry], kind: AudioStreamKind) -> Option<ChosenFormat> {
    let (stream_type, bits): (i64, &[u32]) = match kind {
        AudioStreamKind::Media => (MAIN_AUDIO, &[15, 11]),
        AudioStreamKind::Alert => (MAIN_AUDIO, &[11, 15, 10, 14]),
        AudioStreamKind::NavPrompt => (ALT_AUDIO, &[15, 11, 14, 10, 7, 6, 5, 4]),
        _ => return None,
    };
    choose_format(
        formats,
        FormatRequest {
            stream_type,
            audio_type: audio_type_name(kind),
            duplex: false,
        },
        bits,
    )
}

/// A 1..2^63-1 stream id (spec 03 §7.4).
pub(crate) fn random_stream_id() -> u64 {
    (u64::from_le_bytes(random_bytes::<8>()) >> 1).max(1)
}

/// The socket address of a car port; link-local IPv6 needs the link's scope.
pub(crate) fn socket_for(addr: IpAddr, ifindex: u32, port: u16) -> SocketAddr {
    match addr {
        IpAddr::V6(v6) => {
            let scope = if crate::discovery::is_link_local(&v6) {
                ifindex
            } else {
                0
            };
            SocketAddr::V6(std::net::SocketAddrV6::new(v6, port, 0, scope))
        }
        IpAddr::V4(_) => SocketAddr::new(addr, port),
    }
}

/// The wildcard address of the car's address family, any port.
pub(crate) fn ephemeral_bind(addr: IpAddr) -> &'static str {
    if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    }
}

// ---------------------------------------------------------------------------
// One stream on the air
// ---------------------------------------------------------------------------

struct OutStream {
    stream_type: i64,
    kind: AudioStreamKind,
    format: AudioFormat,
    /// RTP out; microphone RTP in when the stream is duplex.
    data: UdpSocket,
    /// Our RTCP port. Nothing useful arrives, but it must exist.
    rtcp: UdpSocket,
    car_data: SocketAddr,
    car_control: Option<SocketAddr>,
    packetizer: RtpPacketizer,
    mic_cipher: AudioCipher,
    samples_per_packet: usize,
    period: Duration,
    sync_seq: u16,
    setup_ms: u64,
}

impl OutStream {
    fn ticker(&self) -> Interval {
        let mut ticker = interval_at(Instant::now() + self.period, self.period);
        // Absolute schedule: a late tick is caught up, never stretched.
        ticker.set_missed_tick_behavior(MissedTickBehavior::Burst);
        ticker
    }

    /// Sends one packet: `samples` when given, silence otherwise. `false` when
    /// the packet was lost here.
    fn send(&mut self, samples: Option<&[i16]>) -> bool {
        let packet = match samples {
            Some(samples) => self.packetizer.push(samples).into_iter().next(),
            None => self.packetizer.silence(),
        };
        let Some(packet) = packet else {
            return false;
        };
        match self.data.try_send_to(&packet, self.car_data) {
            Ok(_) => true,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::WouldBlock {
                    tracing::debug!(%error, stream = self.stream_type, "audio RTP send failed");
                }
                false
            }
        }
    }

    fn send_sync(&mut self) {
        let Some(to) = self.car_control else {
            return;
        };
        let now = self.packetizer.next_timestamp();
        let frames = u32::try_from(self.packetizer.frames_per_packet()).unwrap_or(0);
        let packet = sync_packet(
            self.sync_seq == 0,
            self.sync_seq,
            now,
            ntp_now(),
            now.wrapping_add(frames),
        );
        self.sync_seq = self.sync_seq.wrapping_add(1);
        let _ = self.rtcp.try_send_to(&packet, to);
    }
}

// ---------------------------------------------------------------------------
// Control-plane transitions (run in a helper task)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModesOp {
    BeginVoice,
    EndVoice,
    BeginCall,
    EndCall,
}

#[derive(Debug, Clone, Copy)]
struct SetupSpec {
    kind: AudioStreamKind,
    stream_type: i64,
    chosen: ChosenFormat,
}

#[derive(Debug)]
struct Transition {
    teardown: bool,
    ops: Vec<ModesOp>,
    setup: Option<SetupSpec>,
}

#[derive(Debug)]
enum StepError {
    /// The car answered with this status, or left the stream out of its reply.
    Refused(u16),
    /// No reply within the timeout plus the late window.
    Timeout,
    /// `modesChanged` was not accepted, so no SETUP was sent.
    Modes,
    /// The car holds MainAudio: no SETUP may be sent.
    CarHoldsAudio,
    /// Local failure.
    Local(String),
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(status) => write!(f, "refused by the car (status {status})"),
            Self::Timeout => f.write_str("no reply from the car"),
            Self::Modes => f.write_str("modesChanged was not accepted"),
            Self::CarHoldsAudio => f.write_str("the car holds MainAudio"),
            Self::Local(what) => write!(f, "local failure: {what}"),
        }
    }
}

struct Outcome {
    tore_down: bool,
    applied: Vec<ModesOp>,
    target: Option<AudioStreamKind>,
    stream: Option<Result<OutStream, StepError>>,
}

fn post_op(ctx: &AudioContext, op: ModesOp) -> Result<crate::channel::Pending, AirPlayError> {
    // Mutate, build and queue under one lock: the wire order of every
    // `modesChanged` equals the order of the state changes.
    let mut arbiter = lock_arbiter(&ctx.arbiter);
    let envelope = match op {
        ModesOp::BeginVoice => arbiter.begin_voice_turn(),
        ModesOp::EndVoice => arbiter.end_voice_turn(),
        ModesOp::BeginCall => arbiter.begin_call_audio(),
        ModesOp::EndCall => arbiter.end_call_audio(ctx.shared.phone_call()),
    };
    tracing::info!(?op, state = ?arbiter.state(), "modesChanged for a duplex stream");
    ctx.shared.note_sound(&ctx.events, arbiter.sound_is_cars());
    ctx.ctl.send(command_request(&envelope)?)
}

async fn run_transition(ctx: Arc<AudioContext>, plan: Transition) -> Outcome {
    let wait = Duration::from_millis(ctx.cfg.request_timeout_ms.max(1));
    let mut outcome = Outcome {
        tore_down: false,
        applied: Vec::new(),
        target: plan.setup.map(|s| s.kind),
        stream: None,
    };
    // 1. TEARDOWN the old type-100 stream and wait for the reply.
    if plan.teardown {
        let body = teardown_body(MAIN_AUDIO);
        match ctx
            .ctl
            .plist("TEARDOWN", "/", Some(&body), wait, "audio TEARDOWN")
            .await
        {
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "audio TEARDOWN not confirmed"),
        }
        outcome.tore_down = true;
    }
    // 2. Ownership before the stream: each modesChanged is answered first.
    let mut modes_ok = true;
    for op in plan.ops {
        let begin = matches!(op, ModesOp::BeginVoice | ModesOp::BeginCall);
        let result = match post_op(&ctx, op) {
            Ok(pending) => pending.wait(&ctx.ctl, wait, "modesChanged").await,
            Err(error) => Err(error),
        };
        outcome.applied.push(op);
        match result {
            Ok(reply) if reply.is_success() => {}
            Ok(reply) => {
                tracing::warn!(status = reply.status, ?op, "modesChanged refused");
                modes_ok &= !begin;
            }
            Err(error) => {
                tracing::warn!(%error, ?op, "modesChanged not answered");
                modes_ok &= !begin;
            }
        }
    }
    // 3. SETUP, never while our last modesChanged gives MainAudio to the car.
    if let Some(spec) = plan.setup {
        let result = if !modes_ok {
            Err(StepError::Modes)
        } else if spec.stream_type == MAIN_AUDIO && lock_arbiter(&ctx.arbiter).audio_held_by_car() {
            Err(StepError::CarHoldsAudio)
        } else {
            setup_stream(&ctx, spec).await
        };
        outcome.stream = Some(result);
    }
    outcome
}

async fn setup_stream(ctx: &AudioContext, spec: SetupSpec) -> Result<OutStream, StepError> {
    let local = |e: std::io::Error| StepError::Local(e.to_string());
    let duplex = spec.kind.is_duplex();
    let bind = ephemeral_bind(ctx.addr);
    let data = UdpSocket::bind(bind).await.map_err(local)?;
    let rtcp = UdpSocket::bind(bind).await.map_err(local)?;
    let data_port = data.local_addr().map_err(local)?.port();
    let control_port = rtcp.local_addr().map_err(local)?.port();
    // The id keys the cipher in profile B; 0 means unencrypted (spec 03 §7.4).
    let stream_id = match ctx.secret {
        Some(_) => random_stream_id(),
        None => 0,
    };
    let body = setup_body(&AudioSetup {
        stream_type: spec.stream_type,
        stream_id,
        format_bit: spec.chosen.bit,
        audio_type: audio_type_name(spec.kind),
        latency_ms: ctx.cfg.audio.latency_ms,
        input: duplex,
        control_port,
        data_port: duplex.then_some(data_port),
    });
    let wait = Duration::from_millis(ctx.cfg.request_timeout_ms.max(1));
    let late = Duration::from_millis(ctx.cfg.voice.late_setup_window_ms);
    let started = Instant::now();
    let request =
        plist_request("SETUP", "/", Some(&body)).map_err(|e| StepError::Local(e.to_string()))?;
    let pending = ctx
        .ctl
        .send(request)
        .map_err(|e| StepError::Local(e.to_string()))?;
    let cseq = pending.cseq;
    let reply = match pending.wait(&ctx.ctl, wait, "audio SETUP").await {
        Ok(reply) => reply,
        // A slow head unit: the reply is still accepted for a while, by CSeq.
        Err(AirPlayError::Timeout(_)) => ctx
            .ctl
            .late_reply(cseq, late)
            .await
            .ok_or(StepError::Timeout)?,
        Err(error) => return Err(StepError::Local(error.to_string())),
    };
    let setup_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if !reply.is_success() {
        return Err(StepError::Refused(reply.status));
    }
    let value = decode_body(&reply).map_err(|e| StepError::Local(e.to_string()))?;
    let granted = parse_setup_reply(&value, spec.stream_type)
        .filter(|g| g.data_port != 0)
        .ok_or(StepError::Refused(reply.status))?;
    let (out_cipher, mic_cipher) = match &ctx.secret {
        Some(secret) => {
            let (output, input) = data_stream_keys(secret, stream_id);
            (
                AudioCipher::ChaCha { key: output },
                AudioCipher::ChaCha { key: input },
            )
        }
        None => (AudioCipher::Plain, AudioCipher::Plain),
    };
    let format = spec.chosen.format;
    let frames = usize::try_from(ctx.cfg.audio.frames_per_packet).unwrap_or(usize::MAX);
    let payload_type = u8::try_from(spec.stream_type).unwrap_or(100);
    let packetizer = RtpPacketizer::new(payload_type, format.channels, frames, out_cipher);
    let frames = packetizer.frames_per_packet();
    let period = Duration::from_nanos(
        (frames as u64).saturating_mul(1_000_000_000) / u64::from(format.sample_rate.max(1)),
    );
    tracing::info!(
        kind = ?spec.kind,
        stream_type = spec.stream_type,
        rate = format.sample_rate,
        channels = format.channels,
        car_data_port = granted.data_port,
        car_control_port = ?granted.control_port,
        setup_ms,
        "audio stream set up"
    );
    Ok(OutStream {
        stream_type: spec.stream_type,
        kind: spec.kind,
        format,
        data,
        rtcp,
        car_data: socket_for(ctx.addr, ctx.ifindex, granted.data_port),
        car_control: granted
            .control_port
            .filter(|p| *p != 0)
            .map(|p| socket_for(ctx.addr, ctx.ifindex, p)),
        packetizer,
        mic_cipher,
        samples_per_packet: frames * usize::from(format.channels.max(1)),
        period,
        sync_seq: 0,
        setup_ms,
    })
}

// ---------------------------------------------------------------------------
// The open speech or telephony session
// ---------------------------------------------------------------------------

/// Finds the prompts in the sound of the apps while that sound has no stream.
/// Waze plays into the same sink as the music, which is paused at that time.
/// Until the music has stopped the two cannot be told apart, so a prompt that
/// begins in the first moments of the radio is lost.
#[derive(Debug, Default)]
struct Spoken {
    loud_at: Option<Instant>,
    began: Option<Instant>,
}

impl Spoken {
    /// Sound that had its own stream. What goes on from it is no prompt.
    fn on_air(&mut self, now: Instant, loud: bool) {
        self.began = None;
        if loud {
            self.loud_at = Some(now);
        }
    }

    /// Whether the block that comes now belongs to a prompt.
    fn hear(&mut self, now: Instant, loud: bool) -> bool {
        let quiet = self
            .loud_at
            .is_none_or(|at| now.duration_since(at) >= SPOKEN_AFTER);
        if quiet {
            self.began = loud.then_some(now);
        }
        if loud {
            self.loud_at = Some(now);
        }
        self.began
            .is_some_and(|at| now.duration_since(at) < SPOKEN_FOR)
    }
}

struct Speech {
    id: u64,
    kind: AudioStreamKind,
    format: AudioFormat,
    closed: watch::Sender<Option<SpeechCloseReason>>,
    mic_tx: mpsc::Sender<PcmChunk>,
    mic_queue: VecDeque<PcmChunk>,
    speaker_rx: mpsc::Receiver<PcmChunk>,
    speaker_open: bool,
    playout: PlayoutBuffer,
    /// With this many samples queued, no more are read from the consumer.
    playout_max: usize,
    tally: ReplyTally,
    queued_ms: Arc<AtomicU32>,
    depack: RtpDepacketizer,
    reorder: Option<ReorderBuffer>,
    mic_packets: u64,
    mic_level: LevelMeter,
    mic_log_at: Instant,
    opened: Instant,
    first_mic_deadline: Option<Instant>,
}

impl Speech {
    fn log_mic(&mut self) {
        let (rms_dbfs, peak_dbfs) = self.mic_level.take();
        tracing::info!(
            packets = self.mic_packets,
            dropped = self.depack.dropped(),
            concealed = self.reorder.as_ref().map_or(0, ReorderBuffer::concealed),
            rms_dbfs,
            peak_dbfs,
            "microphone"
        );
    }

    fn close(&self, reason: SpeechCloseReason) {
        self.closed.send_if_modified(|slot| {
            if slot.is_none() {
                *slot = Some(reason);
                true
            } else {
                false
            }
        });
    }

    fn update_queued(&self) {
        let per_ms = (self.format.sample_rate / 1000).max(1) as usize
            * usize::from(self.format.channels.max(1));
        // Rounded up: 0 means that the last sample is on its way.
        let ms = self.playout.len().div_ceil(per_ms);
        self.queued_ms
            .store(u32::try_from(ms).unwrap_or(u32::MAX), Ordering::Relaxed);
    }

    fn queue(&mut self, chunk: &PcmChunk) {
        let samples = convert_pcm(&chunk.samples, chunk.format, self.format);
        self.tally.received += samples.len() as u64;
        self.playout.push(&samples);
        self.lose();
        self.update_queued();
    }

    /// Books what the buffer did not keep. Returns how much of it was cut out.
    fn lose(&mut self) -> u64 {
        let lost = self.playout.take_stats();
        self.tally.dropped += lost.dropped + lost.cut;
        lost.cut
    }

    /// Throws away all audio that waits, also what was not read yet.
    fn flush(&mut self) {
        while let Ok(chunk) = self.speaker_rx.try_recv() {
            self.queue(&chunk);
        }
        self.tally.flushed += self.playout.len() as u64;
        self.playout.flush();
        self.update_queued();
        self.log_reply();
    }

    /// Tells what became of the reply that ends now.
    fn log_reply(&mut self) {
        let Some(reply) = self.tally.take(self.playout.len()) else {
            return;
        };
        let ms = |samples| samples_to_ms(samples, self.format);
        let (received_ms, played_ms) = (ms(reply.received), ms(reply.played));
        let (dropped_ms, flushed_ms) = (ms(reply.dropped), ms(reply.flushed));
        if reply.dropped > 0 {
            tracing::warn!(
                kind = ?self.kind,
                received_ms,
                played_ms,
                dropped_ms,
                flushed_ms,
                "speech was lost on its way to the car"
            );
        } else {
            tracing::info!(
                kind = ?self.kind,
                received_ms,
                played_ms,
                dropped_ms,
                flushed_ms,
                "speech played"
            );
        }
    }
}

fn samples_to_ms(samples: u64, format: AudioFormat) -> u64 {
    let per_second = u64::from(format.sample_rate) * u64::from(format.channels);
    samples.saturating_mul(1_000) / per_second.max(1)
}

impl Drop for Speech {
    fn drop(&mut self) {
        // Whatever ended the task (teardown, abort), the consumer learns it.
        self.close(SpeechCloseReason::SessionLost);
        self.flush();
    }
}

struct PendingOpen {
    kind: AudioStreamKind,
    chosen: ChosenFormat,
    reply: oneshot::Sender<ServiceResult<SpeechStream>>,
}

/// The control half handed to the consumer of a speech stream.
struct SpeechCtl {
    id: u64,
    cmds: mpsc::Sender<AudioCmd>,
    queued_ms: Arc<AtomicU32>,
    closed: watch::Receiver<Option<SpeechCloseReason>>,
}

#[async_trait]
impl SpeechControl for SpeechCtl {
    async fn set_direction(&self, direction: SpeechDirection) -> ServiceResult<()> {
        if self.closed.borrow().is_some() {
            return Err(ServiceError::unavailable("the speech stream is closed"));
        }
        let (reply, done) = oneshot::channel();
        self.cmds
            .send(AudioCmd::Direction {
                id: self.id,
                speaking: direction == SpeechDirection::Speaking,
                reply,
            })
            .await
            .map_err(|_| ServiceError::unavailable("CarPlay session ended"))?;
        done.await
            .map_err(|_| ServiceError::unavailable("CarPlay session ended"))?
    }

    async fn flush_playout(&self) -> ServiceResult<()> {
        // Waits until it is done: what the consumer says next must not be
        // thrown away with the rest.
        let (reply, done) = oneshot::channel();
        self.cmds
            .send(AudioCmd::Flush { id: self.id, reply })
            .await
            .map_err(|_| ServiceError::unavailable("CarPlay session ended"))?;
        done.await
            .map_err(|_| ServiceError::unavailable("CarPlay session ended"))
    }

    fn queued_ms(&self) -> u32 {
        self.queued_ms.load(Ordering::Relaxed)
    }

    async fn close(&self) -> ServiceResult<()> {
        if self.closed.borrow().is_some() {
            return Ok(());
        }
        let (reply, done) = oneshot::channel();
        if self
            .cmds
            .send(AudioCmd::Close {
                id: self.id,
                reply: Some(reply),
            })
            .await
            .is_ok()
        {
            let _ = done.await;
        }
        Ok(())
    }

    fn closed(&self) -> watch::Receiver<Option<SpeechCloseReason>> {
        self.closed.clone()
    }
}

impl Drop for SpeechCtl {
    fn drop(&mut self) {
        if self.closed.borrow().is_none() {
            let _ = self.cmds.try_send(AudioCmd::Close {
                id: self.id,
                reply: None,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// The task
// ---------------------------------------------------------------------------

struct Engine {
    ctx: Arc<AudioContext>,
    cmd_tx: mpsc::Sender<AudioCmd>,
    mgr: AudioStreamManager,
    media_fmt: Option<ChosenFormat>,
    alert_fmt: Option<ChosenFormat>,
    alt_fmt: Option<ChosenFormat>,
    // MainAudio.
    main: Option<OutStream>,
    main_ticker: Option<Interval>,
    busy: Option<oneshot::Receiver<Outcome>>,
    replan_needed: bool,
    /// The car still has a type-100 stream we no longer feed.
    stale: bool,
    /// ... and it must be torn down now, not at the next SETUP.
    stale_urgent: bool,
    voice_on: bool,
    call_on: bool,
    retry_at: Option<Instant>,
    retry_wait: Duration,
    // AltAudio.
    alt: Option<OutStream>,
    alt_ticker: Option<Interval>,
    alt_busy: Option<oneshot::Receiver<Outcome>>,
    alt_failed: bool,
    // Sources.
    media_buf: PlayoutBuffer,
    mix_buf: PlayoutBuffer,
    alert_buf: PlayoutBuffer,
    alt_buf: PlayoutBuffer,
    alert_last: Option<Instant>,
    spoken: Spoken,
    nav_last: Option<Instant>,
    /// The rest of a prompt that a voice turn interrupted is not played.
    nav_muted: bool,
    // Speech.
    speech: Option<Speech>,
    pending_open: Option<PendingOpen>,
    next_id: u64,
    interrupted: bool,
    next_sync: Instant,
    mic_buf: Vec<u8>,
    // Counters since the last log line.
    stats_at: Instant,
    latest_tick: Duration,
    unsent_packets: u64,
}

fn buffer_for(format: Option<ChosenFormat>, target_ms: u32) -> PlayoutBuffer {
    let format = format.map_or(AudioFormat::new(48_000, 2), |f| f.format);
    PlayoutBuffer::new(
        format.samples_for_ms(target_ms),
        format.samples_for_ms(MEDIA_MAX_MS),
    )
}

/// The music, which waits for late blocks and catches up after a stall.
fn music_buffer(format: Option<ChosenFormat>) -> PlayoutBuffer {
    settling(
        buffer_for(format, MEDIA_TARGET_MS).refilling(),
        format.map_or(AudioFormat::new(48_000, 2), |f| f.format),
    )
}

fn settling(buffer: PlayoutBuffer, format: AudioFormat) -> PlayoutBuffer {
    buffer.settling(
        format.samples_for_ms(SURPLUS_MS),
        format.samples_for_ms(SURPLUS_FOR_MS),
        format.channels,
    )
}

/// Starts the audio task of a session, on `runtime` when there is one for it.
pub(crate) fn spawn(
    ctx: AudioContext,
    inputs: Arc<tokio::sync::Mutex<AudioInputs>>,
    cmd_tx: mpsc::Sender<AudioCmd>,
    cmd_rx: mpsc::Receiver<AudioCmd>,
    runtime: Option<&tokio::runtime::Handle>,
) -> JoinHandle<()> {
    let task = async move {
        // The previous session's task has been stopped before this one starts.
        let inputs = inputs.lock_owned().await;
        let media_fmt = ctx
            .cfg
            .audio
            .media_enabled
            .then(|| playback_format(&ctx.formats, AudioStreamKind::Media))
            .flatten();
        let alert_fmt = playback_format(&ctx.formats, AudioStreamKind::Alert);
        let alt_fmt = ctx
            .cfg
            .audio
            .alt_audio_enabled
            .then(|| playback_format(&ctx.formats, AudioStreamKind::NavPrompt))
            .flatten();
        if ctx.cfg.audio.media_enabled && media_fmt.is_none() {
            tracing::warn!("the car lists no usable media PCM format; no media stream");
        }
        let engine = Engine {
            ctx: Arc::new(ctx),
            cmd_tx,
            mgr: AudioStreamManager::default(),
            media_fmt,
            alert_fmt,
            alt_fmt,
            main: None,
            main_ticker: None,
            busy: None,
            replan_needed: false,
            stale: false,
            stale_urgent: false,
            voice_on: false,
            call_on: false,
            retry_at: None,
            retry_wait: RETRY_FIRST,
            alt: None,
            alt_ticker: None,
            alt_busy: None,
            alt_failed: false,
            media_buf: music_buffer(media_fmt),
            mix_buf: buffer_for(media_fmt, PROMPT_TARGET_MS),
            alert_buf: buffer_for(alert_fmt, PROMPT_TARGET_MS),
            alt_buf: buffer_for(alt_fmt, PROMPT_TARGET_MS),
            alert_last: None,
            spoken: Spoken::default(),
            nav_last: None,
            nav_muted: false,
            speech: None,
            pending_open: None,
            next_id: 1,
            interrupted: false,
            next_sync: Instant::now() + SYNC_PERIOD,
            mic_buf: vec![0u8; 2048],
            stats_at: Instant::now() + STATS_PERIOD,
            latest_tick: Duration::ZERO,
            unsent_packets: 0,
        };
        engine.run(inputs, cmd_rx).await;
    };
    match runtime {
        Some(runtime) => runtime.spawn(task),
        None => tokio::spawn(task),
    }
}

/// Waits for the next packet time and returns how late it is by now.
async fn tick(ticker: Option<&mut Interval>) -> Duration {
    match ticker {
        Some(ticker) => ticker.tick().await.elapsed(),
        None => std::future::pending().await,
    }
}

async fn finished(busy: &mut Option<oneshot::Receiver<Outcome>>) -> Option<Outcome> {
    match busy {
        Some(rx) => rx.await.ok(),
        None => std::future::pending().await,
    }
}

async fn recv_mic(stream: Option<&OutStream>, buf: &mut [u8]) -> usize {
    match stream {
        Some(stream) if stream.kind.is_duplex() => match stream.data.recv_from(buf).await {
            Ok((n, _)) => n,
            Err(_) => {
                // A transient ICMP error must not spin the loop.
                tokio::time::sleep(Duration::from_millis(20)).await;
                0
            }
        },
        _ => std::future::pending().await,
    }
}

/// The next chunk of speech, once there is room for it. Until then the consumer
/// waits, so nothing is lost.
async fn recv_speaker(speech: Option<&mut Speech>) -> Option<PcmChunk> {
    match speech {
        Some(speech) if speech.speaker_open && speech.playout.len() < speech.playout_max => {
            speech.speaker_rx.recv().await
        }
        _ => std::future::pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl Engine {
    async fn run(
        mut self,
        mut inputs: OwnedMutexGuard<AudioInputs>,
        mut cmd_rx: mpsc::Receiver<AudioCmd>,
    ) {
        let AudioInputs { media, nav, alert } = &mut *inputs;
        let (mut media_open, mut nav_open, mut alert_open) = (true, true, true);
        if self.media_fmt.is_some() {
            self.mgr.set_wanted(AudioStreamKind::Media, true);
        }
        self.replan();
        loop {
            let deadline = self.next_deadline();
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(AudioCmd::Shutdown { reply }) => {
                        let _ = reply.send(self.shutdown());
                        return;
                    }
                    Some(cmd) => self.on_command(cmd),
                    None => {
                        self.shutdown();
                        return;
                    }
                },
                outcome = finished(&mut self.busy) => {
                    self.busy = None;
                    if let Some(outcome) = outcome {
                        self.on_outcome(outcome);
                    }
                    self.replan();
                }
                outcome = finished(&mut self.alt_busy) => {
                    self.alt_busy = None;
                    self.on_alt_outcome(outcome);
                }
                late = tick(self.main_ticker.as_mut()) => {
                    self.latest_tick = self.latest_tick.max(late);
                    self.send_main();
                }
                late = tick(self.alt_ticker.as_mut()) => {
                    self.latest_tick = self.latest_tick.max(late);
                    self.send_alt();
                }
                n = recv_mic(self.main.as_ref(), &mut self.mic_buf) => self.on_mic(n),
                chunk = recv_speaker(self.speech.as_mut()) => self.on_speaker(chunk),
                chunk = media.recv(), if media_open => match chunk {
                    Some(chunk) => self.on_media(&chunk),
                    None => media_open = false,
                },
                chunk = nav.recv(), if nav_open => match chunk {
                    Some(chunk) => self.on_nav(&chunk),
                    None => nav_open = false,
                },
                chunk = alert.recv(), if alert_open => match chunk {
                    Some(chunk) => self.on_alert(&chunk),
                    None => alert_open = false,
                },
                () = sleep_until_opt(deadline) => self.on_timer(),
            }
        }
    }

    // ----- planning ---------------------------------------------------------

    /// The car holds MainAudio in a way that forbids a SETUP now. A duplex
    /// stream may still borrow it from a car that owns it outright; the
    /// `modesChanged` before the SETUP says so (spec 07 §7.3 Opening).
    fn car_holds(&self) -> bool {
        let arbiter = lock_arbiter(&self.ctx.arbiter);
        if !arbiter.audio_held_by_car() {
            return false;
        }
        let duplex_wanted = self.mgr.desired().is_some_and(AudioStreamKind::is_duplex);
        !(duplex_wanted && arbiter.state().audio.permanent == Entity::Accessory)
    }

    fn replan(&mut self) {
        if self.busy.is_some() {
            self.replan_needed = true;
            return;
        }
        self.replan_needed = false;
        let desired = self.mgr.desired();
        let gated = self.retry_at.is_some() && !desired.is_some_and(AudioStreamKind::is_duplex);
        let actions = self.mgr.plan(self.car_holds() || gated);
        let mut teardown = false;
        let mut target = None;
        for action in actions {
            match action {
                AudioAction::Teardown(_) => {
                    // Stop feeding the stream before the TEARDOWN goes out.
                    self.main_ticker = None;
                    if self.main.take().is_some() {
                        teardown = true;
                    }
                }
                AudioAction::Setup(kind) => target = Some(kind),
            }
        }
        if self.stale && (target.is_some() || self.stale_urgent) {
            teardown = true;
        }
        // A turn ends when its kind no longer holds (or is about to get) the
        // stream, not merely because this plan has nothing to set up.
        let holder = self.mgr.current();
        let mut ops = Vec::new();
        if self.voice_on && holder != Some(AudioStreamKind::Speech) {
            ops.push(ModesOp::EndVoice);
        }
        if self.call_on && holder != Some(AudioStreamKind::Telephony) {
            ops.push(ModesOp::EndCall);
        }
        if target == Some(AudioStreamKind::Speech) && !self.voice_on {
            ops.push(ModesOp::BeginVoice);
        }
        if target == Some(AudioStreamKind::Telephony) && !self.call_on {
            ops.push(ModesOp::BeginCall);
        }
        let setup = target.and_then(|kind| {
            let chosen = match kind {
                AudioStreamKind::Media => self.media_fmt,
                AudioStreamKind::Alert => self.alert_fmt,
                _ => self
                    .pending_open
                    .as_ref()
                    .filter(|p| p.kind == kind)
                    .map(|p| p.chosen),
            }?;
            Some(SetupSpec {
                kind,
                stream_type: MAIN_AUDIO,
                chosen,
            })
        });
        if let (Some(kind), None) = (target, setup) {
            // Nothing to set up for this kind after all (its opener is gone):
            // drop the wish and plan again, keeping a teardown that is owed.
            if teardown {
                self.stale = true;
                self.stale_urgent = true;
            }
            self.mgr.setup_failed();
            self.mgr.set_wanted(kind, false);
            return self.replan();
        }
        self.publish_interrupted();
        if !teardown && ops.is_empty() && setup.is_none() {
            return;
        }
        let plan = Transition {
            teardown,
            ops,
            setup,
        };
        tracing::debug!(?plan, "audio transition");
        let (tx, rx) = oneshot::channel();
        let ctx = Arc::clone(&self.ctx);
        tokio::spawn(async move {
            let _ = tx.send(run_transition(ctx, plan).await);
        });
        self.busy = Some(rx);
    }

    fn on_outcome(&mut self, outcome: Outcome) {
        for op in &outcome.applied {
            match op {
                ModesOp::BeginVoice => self.voice_on = true,
                ModesOp::EndVoice => self.voice_on = false,
                ModesOp::BeginCall => self.call_on = true,
                ModesOp::EndCall => self.call_on = false,
            }
        }
        if outcome.tore_down {
            self.stale = false;
            self.stale_urgent = false;
        }
        let (Some(kind), Some(result)) = (outcome.target, outcome.stream) else {
            return;
        };
        match result {
            Ok(stream) => {
                let still_wanted = self.mgr.current() == Some(kind) && self.mgr.is_wanted(kind);
                if !still_wanted || self.car_holds() {
                    // Overtaken while the SETUP was on its way.
                    tracing::info!(?kind, "audio stream no longer wanted; releasing it");
                    drop(stream);
                    self.stale = true;
                    self.stale_urgent = true;
                    if self.mgr.current() == Some(kind) && self.car_holds() {
                        self.mgr.car_took_audio();
                    }
                    self.fail_open(kind, ServiceError::denied("the car took MainAudio"));
                    return;
                }
                self.retry_at = None;
                self.retry_wait = RETRY_FIRST;
                self.install_main(stream);
            }
            Err(error) => {
                tracing::warn!(?kind, %error, "audio stream not set up; the session goes on");
                // A SETUP that timed out may still be honoured by the car.
                if matches!(error, StepError::Timeout) {
                    self.stale = true;
                }
                self.mgr.setup_failed();
                if kind.is_duplex() {
                    let reason = match error {
                        StepError::Timeout => {
                            ServiceError::timeout("the car did not answer the audio SETUP")
                        }
                        StepError::CarHoldsAudio => ServiceError::denied("the car holds MainAudio"),
                        other => {
                            ServiceError::unavailable(format!("audio stream not opened: {other}"))
                        }
                    };
                    self.fail_open(kind, reason);
                } else {
                    self.retry_at = Some(Instant::now() + self.retry_wait);
                    self.retry_wait = (self.retry_wait * 2).min(RETRY_MAX);
                }
            }
        }
    }

    fn fail_open(&mut self, kind: AudioStreamKind, error: ServiceError) {
        if let Some(pending) = self.pending_open.take_if(|p| p.kind == kind) {
            let _ = pending.reply.send(Err(error));
            self.mgr.set_wanted(kind, false);
        }
    }

    fn install_main(&mut self, stream: OutStream) {
        let kind = stream.kind;
        self.main_ticker = Some(stream.ticker());
        if kind.is_duplex() {
            match self.pending_open.take_if(|p| p.kind == kind) {
                Some(pending) => self.open_speech(&stream, pending),
                None => {
                    // The opener went away while the SETUP ran.
                    self.mgr.set_wanted(kind, false);
                    self.replan_needed = true;
                }
            }
        }
        match kind {
            AudioStreamKind::Media => {
                self.media_buf.flush();
                self.mix_buf.flush();
            }
            AudioStreamKind::Alert => {}
            _ => {}
        }
        self.main = Some(stream);
        self.publish_interrupted();
    }

    fn open_speech(&mut self, stream: &OutStream, pending: PendingOpen) {
        let format = stream.format;
        let id = self.next_id;
        self.next_id += 1;
        let (mic_tx, mic_rx) = mpsc::channel(MIC_QUEUE);
        let (speaker_tx, speaker_rx) = mpsc::channel(SPEAKER_QUEUE);
        let (closed_tx, closed_rx) = watch::channel(None);
        let queued_ms = Arc::new(AtomicU32::new(0));
        let target = format.samples_for_ms(self.ctx.cfg.audio.jitter_target_ms);
        let max = format
            .samples_for_ms(self.ctx.cfg.audio.jitter_max_ms)
            .max(target + stream.samples_per_packet);
        let first_mic = self.ctx.cfg.voice.first_mic_timeout_ms;
        let now = Instant::now();
        // A reply comes faster than it is spoken, and all of it is heard. A call is
        // live: what waits too long only makes the two talk over each other.
        let (playout, playout_max) = if stream.kind == AudioStreamKind::Telephony {
            (
                settling(PlayoutBuffer::new(target, max), format),
                usize::MAX,
            )
        } else {
            (PlayoutBuffer::lossless(target), max)
        };
        let speech = Speech {
            id,
            kind: stream.kind,
            format,
            closed: closed_tx,
            mic_tx,
            mic_queue: VecDeque::new(),
            speaker_rx,
            speaker_open: true,
            playout,
            playout_max,
            tally: ReplyTally::default(),
            queued_ms: Arc::clone(&queued_ms),
            depack: RtpDepacketizer::new(
                u8::try_from(stream.stream_type).unwrap_or(100),
                stream.mic_cipher.clone(),
            ),
            reorder: None,
            mic_packets: 0,
            mic_level: LevelMeter::default(),
            mic_log_at: now + MIC_LOG_PERIOD,
            opened: now,
            first_mic_deadline: (first_mic > 0).then(|| now + Duration::from_millis(first_mic)),
        };
        let control = Arc::new(SpeechCtl {
            id,
            cmds: self.cmd_tx.clone(),
            queued_ms,
            closed: closed_rx,
        });
        tracing::info!(kind = ?stream.kind, rate = format.sample_rate, setup_ms = stream.setup_ms, "speech stream open");
        self.speech = Some(speech);
        let handed = pending.reply.send(Ok(SpeechStream {
            format,
            mic: mic_rx,
            speaker: speaker_tx,
            control,
        }));
        if handed.is_err() {
            // Nobody is waiting any more: close what was just opened.
            self.close_speech(SpeechCloseReason::Done);
        }
    }

    fn close_speech(&mut self, reason: SpeechCloseReason) {
        if let Some(speech) = self.speech.take() {
            tracing::info!(kind = ?speech.kind, ?reason, mic_packets = speech.mic_packets, "speech stream closed");
            speech.close(reason);
            self.mgr.set_wanted(speech.kind, false);
            self.replan();
        }
    }

    fn publish_interrupted(&mut self) {
        // Media is interrupted exactly while a higher-priority kind has, or is
        // about to get, the MainAudio stream.
        let now = matches!(self.mgr.current(), Some(kind) if kind != AudioStreamKind::Media);
        if now != self.interrupted {
            self.interrupted = now;
            self.ctx.events.publish(CoreEvent::MediaInterrupted(now));
        }
    }

    // ----- commands ---------------------------------------------------------

    fn on_command(&mut self, cmd: AudioCmd) {
        match cmd {
            AudioCmd::Open { request, reply } => self.on_open(request, reply),
            AudioCmd::Direction {
                id,
                speaking,
                reply,
            } => self.on_direction(id, speaking, reply),
            AudioCmd::Flush { id, reply } => {
                if let Some(speech) = self.speech.as_mut().filter(|s| s.id == id) {
                    speech.flush();
                }
                let _ = reply.send(());
            }
            AudioCmd::Close { id, reply } => {
                if self.speech.as_ref().is_some_and(|s| s.id == id) {
                    self.close_speech(SpeechCloseReason::Done);
                }
                if let Some(reply) = reply {
                    let _ = reply.send(());
                }
            }
            AudioCmd::PhoneCall => {
                if self
                    .speech
                    .as_ref()
                    .is_some_and(|s| s.kind == AudioStreamKind::Speech)
                {
                    self.close_speech(SpeechCloseReason::Preempted);
                }
                self.fail_open(
                    AudioStreamKind::Speech,
                    ServiceError::denied("a phone call is active"),
                );
                self.replan();
            }
            AudioCmd::CarTookAudio => self.on_car_took_audio(),
            AudioCmd::Replan => {
                // MainAudio is back: no reason to keep waiting for a retry.
                self.retry_at = None;
                self.retry_wait = RETRY_FIRST;
                self.replan();
            }
            AudioCmd::Shutdown { reply } => {
                let _ = reply.send(self.shutdown());
            }
        }
    }

    fn on_open(
        &mut self,
        request: SpeechRequest,
        reply: oneshot::Sender<ServiceResult<SpeechStream>>,
    ) {
        let kind = match request.kind {
            SpeechKind::Assistant => AudioStreamKind::Speech,
            SpeechKind::Telephony => AudioStreamKind::Telephony,
        };
        let refuse = |reply: oneshot::Sender<ServiceResult<SpeechStream>>, error| {
            let _ = reply.send(Err(error));
        };
        if self.pending_open.is_some() {
            return refuse(
                reply,
                ServiceError::denied("another speech stream is opening"),
            );
        }
        // Telephony > speech > alert > media: an equal or higher kind wins.
        let blocking = self
            .mgr
            .desired()
            .filter(|d| d.is_duplex() && d.main_audio_priority() >= kind.main_audio_priority());
        if let Some(active) = blocking {
            return refuse(
                reply,
                ServiceError::denied(format!("a {active:?} stream holds MainAudio")),
            );
        }
        {
            let arbiter = lock_arbiter(&self.ctx.arbiter);
            let audio = arbiter.state().audio;
            if arbiter.audio_held_by_car() && audio.permanent != Entity::Accessory {
                return refuse(reply, ServiceError::denied("the car borrowed MainAudio"));
            }
            if kind == AudioStreamKind::Speech && arbiter.phone_call_active() {
                return refuse(reply, ServiceError::denied("a phone call is active"));
            }
        }
        let preferred = (request.preferred_rate > 0).then_some(request.preferred_rate);
        let Some(chosen) = duplex_format(&self.ctx.formats, &self.ctx.cfg, kind, preferred) else {
            return refuse(
                reply,
                ServiceError::not_supported("the car lists no usable duplex PCM format"),
            );
        };
        // A lower-priority speech stream gives way.
        if let Some(speech) = self.speech.take() {
            speech.close(SpeechCloseReason::Preempted);
            self.mgr.set_wanted(speech.kind, false);
        }
        if kind == AudioStreamKind::Speech {
            // The end of a prompt that is still queued stays unheard.
            self.alt_buf.flush();
        }
        self.mgr.set_wanted(kind, true);
        self.pending_open = Some(PendingOpen {
            kind,
            chosen,
            reply,
        });
        self.replan();
    }

    fn on_direction(&mut self, id: u64, speaking: bool, reply: oneshot::Sender<ServiceResult<()>>) {
        let Some(speech) = self.speech.as_mut().filter(|s| s.id == id) else {
            let _ = reply.send(Err(ServiceError::unavailable(
                "the speech stream is closed",
            )));
            return;
        };
        if speech.kind != AudioStreamKind::Speech {
            // A call has no speaking/listening indication.
            let _ = reply.send(Ok(()));
            return;
        }
        if !speaking {
            speech.log_reply();
        }
        let queued = {
            let mut arbiter = lock_arbiter(&self.ctx.arbiter);
            arbiter.set_speaking(speaking).map(|envelope| {
                tracing::info!(speaking, "modesChanged: speech mode of the voice turn");
                command_request(&envelope).and_then(|request| self.ctx.ctl.send(request))
            })
        };
        match queued {
            None => {
                let _ = reply.send(Ok(()));
            }
            Some(Err(error)) => {
                let _ = reply.send(Err(ServiceError::unavailable(error.to_string())));
            }
            Some(Ok(pending)) => {
                // A failure here is a failed voice turn, never a failed session.
                let ctx = Arc::clone(&self.ctx);
                let wait = Duration::from_millis(ctx.cfg.request_timeout_ms.max(1));
                tokio::spawn(async move {
                    let result = match pending.wait(&ctx.ctl, wait, "modesChanged").await {
                        Ok(r) if r.is_success() => Ok(()),
                        Ok(r) => Err(ServiceError::unavailable(format!(
                            "the car refused the speech mode with status {}",
                            r.status
                        ))),
                        Err(AirPlayError::Timeout(_)) => {
                            Err(ServiceError::timeout("the car did not answer modesChanged"))
                        }
                        Err(e) => Err(ServiceError::unavailable(e.to_string())),
                    };
                    let _ = reply.send(result);
                });
            }
        }
    }

    fn on_car_took_audio(&mut self) {
        let had_duplex = self.main.as_ref().is_some_and(|s| s.kind.is_duplex());
        if let Some(speech) = self.speech.take() {
            tracing::info!(kind = ?speech.kind, "speech stream preempted by the car");
            speech.close(SpeechCloseReason::Preempted);
            self.mgr.set_wanted(speech.kind, false);
        }
        if let Some(pending) = self.pending_open.take() {
            let _ = pending
                .reply
                .send(Err(ServiceError::denied("the car took MainAudio")));
            self.mgr.set_wanted(pending.kind, false);
        }
        self.main_ticker = None;
        if self.main.take().is_some() {
            // The car keeps its end of the stream. A duplex stream is torn
            // down at once (spec 07 §7.3 Closing); a playback stream before
            // the next SETUP, when MainAudio is ours again.
            self.stale = true;
            self.stale_urgent = had_duplex;
        }
        self.mgr.car_took_audio();
        self.replan();
    }

    /// Stops everything. Returns the stream types the car still has open.
    fn shutdown(&mut self) -> Vec<i64> {
        let mut open = Vec::new();
        if self.main.is_some() || self.stale {
            open.push(MAIN_AUDIO);
        }
        if self.alt.is_some() {
            open.push(ALT_AUDIO);
        }
        if let Some(speech) = self.speech.take() {
            speech.close(SpeechCloseReason::SessionLost);
        }
        if let Some(pending) = self.pending_open.take() {
            let _ = pending
                .reply
                .send(Err(ServiceError::unavailable("CarPlay session ended")));
        }
        self.main = None;
        self.main_ticker = None;
        self.alt = None;
        self.alt_ticker = None;
        self.mgr.reset();
        if self.interrupted {
            self.interrupted = false;
            self.ctx.events.publish(CoreEvent::MediaInterrupted(false));
        }
        open
    }

    // ----- data plane -------------------------------------------------------

    fn send_main(&mut self) {
        let Some(stream) = self.main.as_mut() else {
            return;
        };
        let n = stream.samples_per_packet;
        let sent = match stream.kind {
            AudioStreamKind::Media => {
                // Pulled when it is empty too: that is how the refill starts.
                let mut samples = self.media_buf.pull(n);
                if !self.mix_buf.is_empty() {
                    mix_into(&mut samples, &self.mix_buf.pull(n));
                }
                stream.send(Some(&samples))
            }
            AudioStreamKind::Alert => {
                if self.alert_buf.is_empty() {
                    stream.send(None)
                } else {
                    stream.send(Some(&self.alert_buf.pull(n)))
                }
            }
            _ => match self.speech.as_mut() {
                Some(speech) if !speech.playout.is_empty() => {
                    let before = speech.playout.len();
                    let samples = speech.playout.pull(n);
                    let cut = speech.lose();
                    let taken = (before - speech.playout.len()) as u64 - cut;
                    speech.update_queued();
                    let sent = stream.send(Some(&samples));
                    if sent {
                        speech.tally.played += taken;
                    } else {
                        speech.tally.dropped += taken;
                    }
                    sent
                }
                _ => stream.send(None),
            },
        };
        self.unsent_packets += u64::from(!sent);
    }

    fn send_alt(&mut self) {
        let Some(stream) = self.alt.as_mut() else {
            return;
        };
        let sent = if self.alt_buf.is_empty() {
            stream.send(None)
        } else {
            stream.send(Some(&self.alt_buf.pull(stream.samples_per_packet)))
        };
        self.unsent_packets += u64::from(!sent);
    }

    fn on_media(&mut self, chunk: &PcmChunk) {
        let now = Instant::now();
        let loud = chunk.samples.iter().any(|s| s.unsigned_abs() > QUIET);
        if let Some(stream) = self
            .main
            .as_ref()
            .filter(|s| s.kind == AudioStreamKind::Media)
        {
            self.spoken.on_air(now, loud);
            self.media_buf
                .push(&convert_pcm(&chunk.samples, chunk.format, stream.format));
            return;
        }
        // The radio plays, or a call goes on: only the way is told.
        if self.spoken.hear(now, loud)
            && self.ctx.shared.turn_by_turn()
            && self.others_have_main_audio()
        {
            self.on_nav(chunk);
        }
    }

    /// The car, a call or the ringtone has MainAudio. The assistant is left out:
    /// nothing talks over it.
    fn others_have_main_audio(&self) -> bool {
        match self.mgr.current() {
            Some(AudioStreamKind::Telephony | AudioStreamKind::Alert) => true,
            Some(_) => false,
            None => self.car_holds(),
        }
    }

    fn on_nav(&mut self, chunk: &PcmChunk) {
        // No prompt talks over a voice turn (spec 07 §10), and one that began
        // during the turn does not start in the middle of a sentence after it.
        let now = Instant::now();
        let new_prompt = self
            .nav_last
            .replace(now)
            .is_none_or(|last| now.duration_since(last) >= PROMPT_GAP)
            || chunk.samples.iter().all(|s| *s == 0);
        if self.mgr.desired() == Some(AudioStreamKind::Speech) {
            if !self.nav_muted {
                tracing::info!("navigation prompt held back during the voice turn");
            }
            self.nav_muted = true;
            self.alt_buf.flush();
            return;
        }
        if self.nav_muted && !new_prompt {
            return;
        }
        self.nav_muted = false;
        if let Some(stream) = self.alt.as_ref() {
            self.alt_buf
                .push(&convert_pcm(&chunk.samples, chunk.format, stream.format));
            return;
        }
        if self.alt_fmt.is_some() && !self.alt_failed && self.alt_busy.is_none() {
            self.start_alt();
        }
        if self
            .main
            .as_ref()
            .is_some_and(|s| s.kind == AudioStreamKind::Media)
        {
            self.mix_into_media(chunk);
        } else if self.alt_busy.is_some()
            && let Some(alt) = self.alt_fmt
        {
            // The first word waits for the stream.
            self.alt_buf
                .push(&convert_pcm(&chunk.samples, chunk.format, alt.format));
        }
    }

    /// Prompts without a stream of their own play over the media stream.
    fn mix_into_media(&mut self, chunk: &PcmChunk) {
        if let Some(stream) = self
            .main
            .as_ref()
            .filter(|s| s.kind == AudioStreamKind::Media)
        {
            self.mix_buf
                .push(&convert_pcm(&chunk.samples, chunk.format, stream.format));
        }
    }

    fn on_alert(&mut self, chunk: &PcmChunk) {
        let Some(format) = self.alert_fmt else {
            // No alert format on this car: the ringtone plays over media.
            self.mix_into_media(chunk);
            return;
        };
        // Silence is no reason to take the music away.
        if !self.mgr.is_wanted(AudioStreamKind::Alert) && chunk.samples.iter().all(|s| *s == 0) {
            return;
        }
        self.alert_last = Some(Instant::now());
        self.alert_buf
            .push(&convert_pcm(&chunk.samples, chunk.format, format.format));
        if self.mgr.set_wanted(AudioStreamKind::Alert, true) {
            self.replan();
        }
    }

    fn on_speaker(&mut self, chunk: Option<PcmChunk>) {
        let Some(speech) = self.speech.as_mut() else {
            return;
        };
        match chunk {
            Some(chunk) => speech.queue(&chunk),
            None => {
                // The consumer dropped the stream: that closes the session.
                speech.speaker_open = false;
                self.close_speech(SpeechCloseReason::Done);
            }
        }
    }

    fn on_mic(&mut self, len: usize) {
        let (Some(stream), Some(speech)) = (self.main.as_ref(), self.speech.as_mut()) else {
            return;
        };
        let Some(datagram) = self.mic_buf.get(..len).filter(|d| !d.is_empty()) else {
            return;
        };
        let Ok(packet) = speech.depack.parse(datagram) else {
            return;
        };
        if speech.mic_packets == 0 {
            tracing::info!(
                after_ms = u64::try_from(speech.opened.elapsed().as_millis()).unwrap_or(u64::MAX),
                samples = packet.samples.len(),
                "first microphone packet"
            );
            speech.first_mic_deadline = None;
        }
        speech.mic_packets += 1;
        speech.mic_level.push(&packet.samples);
        let frame_len = packet.samples.len();
        let reorder = speech
            .reorder
            .get_or_insert_with(|| ReorderBuffer::new(MIC_REORDER_WINDOW, frame_len));
        let samples = reorder.push(packet.seq, packet.samples);
        if samples.is_empty() {
            return;
        }
        speech
            .mic_queue
            .push_back(PcmChunk::new(stream.format, samples));
        // A slow consumer loses the oldest audio, never the newest.
        while speech.mic_queue.len() > MIC_QUEUE {
            speech.mic_queue.pop_front();
        }
        while let Some(chunk) = speech.mic_queue.pop_front() {
            match speech.mic_tx.try_send(chunk) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(chunk)) => {
                    speech.mic_queue.push_front(chunk);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
    }

    // ----- AltAudio ---------------------------------------------------------

    fn start_alt(&mut self) {
        let Some(chosen) = self.alt_fmt else {
            return;
        };
        let plan = Transition {
            teardown: false,
            ops: Vec::new(),
            setup: Some(SetupSpec {
                kind: AudioStreamKind::NavPrompt,
                stream_type: ALT_AUDIO,
                chosen,
            }),
        };
        let (tx, rx) = oneshot::channel();
        let ctx = Arc::clone(&self.ctx);
        tokio::spawn(async move {
            let _ = tx.send(run_transition(ctx, plan).await);
        });
        self.alt_busy = Some(rx);
    }

    fn on_alt_outcome(&mut self, outcome: Option<Outcome>) {
        match outcome.and_then(|o| o.stream) {
            Some(Ok(stream)) => {
                self.alt_ticker = Some(stream.ticker());
                self.alt = Some(stream);
            }
            other => {
                let error = other
                    .and_then(Result::err)
                    .map_or_else(|| "helper task failed".to_owned(), |e| e.to_string());
                tracing::warn!(%error, "AltAudio stream not set up; prompts stay mixed into media");
                self.alt_failed = true;
                self.alt_buf.flush();
            }
        }
    }

    // ----- timers -----------------------------------------------------------

    fn next_deadline(&self) -> Option<Instant> {
        let alert_idle = self
            .mgr
            .is_wanted(AudioStreamKind::Alert)
            .then(|| self.alert_last.map(|t| t + ALERT_IDLE))
            .flatten();
        let first_mic = self.speech.as_ref().and_then(|s| s.first_mic_deadline);
        let mic_log = self.speech.as_ref().map(|s| s.mic_log_at);
        let sync = (self.ctx.cfg.audio_sync_packets && (self.main.is_some() || self.alt.is_some()))
            .then_some(self.next_sync);
        let stats = Some(self.stats_at);
        [self.retry_at, alert_idle, first_mic, mic_log, sync, stats]
            .into_iter()
            .flatten()
            .min()
    }

    /// Says how the playout went, when it did not go smoothly.
    fn log_stats(&mut self) {
        let music = self.media_buf.take_stats();
        let latest_tick = std::mem::take(&mut self.latest_tick);
        let unsent_packets = std::mem::take(&mut self.unsent_packets);
        let lost = music.dropped + music.cut;
        let smooth = music.underruns == 0 && lost == 0 && unsent_packets == 0;
        if smooth && latest_tick < LATE_TICK {
            return;
        }
        let format = self.media_fmt.map_or(AudioFormat::MEDIA, |f| f.format);
        tracing::info!(
            underruns = music.underruns,
            lowest_fill_ms = ?music.lowest.map(|l| samples_to_ms(l as u64, format)),
            dropped_ms = samples_to_ms(music.dropped, format),
            cut_ms = samples_to_ms(music.cut, format),
            unsent_packets,
            latest_tick_ms = u64::try_from(latest_tick.as_millis()).unwrap_or(u64::MAX),
            "audio playout"
        );
    }

    fn on_timer(&mut self) {
        let now = Instant::now();
        if self.stats_at <= now {
            self.stats_at = now + STATS_PERIOD;
            self.log_stats();
        }
        if self.retry_at.is_some_and(|at| at <= now) {
            self.retry_at = None;
            self.replan();
        }
        if self.mgr.is_wanted(AudioStreamKind::Alert)
            && self.alert_last.is_some_and(|t| t + ALERT_IDLE <= now)
        {
            if self.alert_buf.is_empty() {
                self.mgr.set_wanted(AudioStreamKind::Alert, false);
                self.alert_last = None;
                self.replan();
            } else {
                // Still draining: look again shortly.
                self.alert_last = Some(now);
            }
        }
        if let Some(speech) = self.speech.as_mut().filter(|s| s.mic_log_at <= now) {
            speech.mic_log_at = now + MIC_LOG_PERIOD;
            speech.log_mic();
        }
        if self
            .speech
            .as_ref()
            .and_then(|s| s.first_mic_deadline)
            .is_some_and(|at| at <= now)
        {
            tracing::warn!("no microphone packet from the car; closing the speech stream");
            self.close_speech(SpeechCloseReason::NoMic);
        }
        if self.ctx.cfg.audio_sync_packets && self.next_sync <= now {
            self.next_sync = now + SYNC_PERIOD;
            if let Some(stream) = self.main.as_mut() {
                stream.send_sync();
            }
            if let Some(stream) = self.alt.as_mut() {
                stream.send_sync();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blocks of 10 ms: `loud` tells for each whether it can be heard. Returns
    /// which of them count as a prompt.
    fn prompts(spoken: &mut Spoken, start: Instant, loud: &[bool]) -> Vec<bool> {
        let at = |i: usize| start + Duration::from_millis(10 * i as u64);
        loud.iter()
            .enumerate()
            .map(|(i, loud)| spoken.hear(at(i), *loud))
            .collect()
    }

    #[test]
    fn a_sound_after_a_pause_is_a_prompt_and_music_is_not() {
        let start = Instant::now();
        let mut spoken = Spoken::default();
        // Music played when the car took MainAudio, and goes on for a second.
        spoken.on_air(start, true);
        let mut blocks = vec![true; 100];
        // It is paused. Then two words with a short gap between them.
        blocks.extend([false; 60]);
        blocks.extend([true; 30]);
        blocks.extend([false; 20]);
        blocks.extend([true; 30]);
        let heard = prompts(&mut spoken, start, &blocks);
        assert!(heard[..160].iter().all(|p| !p));
        assert!(heard[160..].iter().all(|p| *p), "the gap belongs to it");
    }

    #[test]
    fn a_sound_that_does_not_end_is_no_prompt() {
        let mut spoken = Spoken::default();
        let heard = prompts(&mut spoken, Instant::now(), &[true; 2_000]);
        let limit = usize::try_from(SPOKEN_FOR.as_millis() / 10).unwrap_or(0);
        assert_eq!(heard.iter().filter(|p| **p).count(), limit);
        assert!(!heard[1_999]);
    }
}
