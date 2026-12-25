//! Audio streams (spec 03 §7 and §11.2-11.3, spec 07 §5): format selection from
//! `/info.audioFormats`, SETUP and TEARDOWN bodies, RTP PCM packetizer and
//! depacketizer, bounded jitter buffers, and the `AudioStreamManager` that owns
//! the single MainAudio (type 100) stream with the priority telephony > speech >
//! alert > media (ARCHITECTURE 3.3).

use std::collections::{BTreeMap, VecDeque};

use carlink_core::media::{AudioFormat, AudioStreamKind};

use crate::bplist::Value;
use crate::crypto::{aead_open, aead_seal, nonce_from_counter};

/// Frames per PCM RTP packet (spec 03 §11.2).
pub const FRAMES_PER_PACKET: usize = 352;
/// RTP header length.
pub const RTP_HEADER: usize = 12;

/// One `audioFormats[]` entry of `/info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFormatEntry {
    /// Stream type (100, 101, 102).
    pub stream_type: i64,
    /// `audioType`, absent on old receivers.
    pub audio_type: Option<String>,
    /// Formats the car accepts as microphone input.
    pub input_mask: u64,
    /// Formats the car plays.
    pub output_mask: u64,
}

/// Parses `/info.audioFormats`. Tolerant: numbers may be strings (spec 03 §5.6);
/// entries without a stream type are skipped.
pub fn parse_audio_formats(list: Option<&[Value]>) -> Vec<AudioFormatEntry> {
    let Some(list) = list else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|v| {
            let stream_type = v.dict_i64("type")?;
            Some(AudioFormatEntry {
                stream_type,
                audio_type: v.dict_str("audioType").map(str::to_owned),
                input_mask: mask(v.get("audioInputFormats")),
                output_mask: mask(v.get("audioOutputFormats")),
            })
        })
        .collect()
}

/// A bit mask from `/info`: integer, or string in decimal or `0x` hex.
fn mask(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Int(i)) => u64::try_from(*i).unwrap_or(0),
        Some(Value::String(s)) => {
            let t = s.trim();
            if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).unwrap_or(0)
            } else {
                t.parse::<u64>().unwrap_or(0)
            }
        }
        _ => 0,
    }
}

/// PCM format of a `/info` format bit (spec 03 §7.2). Only the 16-bit PCM rows
/// are decoded here; 24-bit PCM and the compressed codecs are not used in v1.
pub fn pcm_format_of_bit(bit: u32) -> Option<AudioFormat> {
    let (rate, channels) = match bit {
        2 => (8_000, 1),
        3 => (8_000, 2),
        4 => (16_000, 1),
        5 => (16_000, 2),
        6 => (24_000, 1),
        7 => (24_000, 2),
        8 => (32_000, 1),
        9 => (32_000, 2),
        10 => (44_100, 1),
        11 => (44_100, 2),
        14 => (48_000, 1),
        15 => (48_000, 2),
        _ => return None,
    };
    Some(AudioFormat::new(rate, channels))
}

/// Mono format bit for a sample rate, for config preferences expressed as rates.
pub fn mono_bit_for_rate(rate: u32) -> Option<u32> {
    match rate {
        8_000 => Some(2),
        16_000 => Some(4),
        24_000 => Some(6),
        32_000 => Some(8),
        48_000 => Some(14),
        _ => None,
    }
}

/// Which stream and direction a format is needed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatRequest<'a> {
    /// Stream type (100 or 101).
    pub stream_type: i64,
    /// Preferred `audioType`; falls back to an entry without one.
    pub audio_type: &'a str,
    /// Need the car microphone too (duplex).
    pub duplex: bool,
}

/// The chosen format: the `/info` bit and what it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChosenFormat {
    /// Bit to put in `audioFormat`.
    pub bit: u32,
    /// Its PCM layout.
    pub format: AudioFormat,
}

/// Chooses the first usable PCM format. `prefer_bits` is tried in order; the
/// car's mask decides. `None` when the car lists no usable entry.
pub fn choose_format(
    entries: &[AudioFormatEntry],
    request: FormatRequest<'_>,
    prefer_bits: &[u32],
) -> Option<ChosenFormat> {
    let candidates = entries
        .iter()
        .filter(|e| e.stream_type == request.stream_type);
    let matching: Vec<&AudioFormatEntry> = candidates
        .clone()
        .filter(|e| e.audio_type.as_deref() == Some(request.audio_type))
        .collect();
    let entry = if matching.is_empty() {
        candidates
            .into_iter()
            .find(|e| matches!(e.audio_type.as_deref(), None | Some("compatibility")))?
    } else {
        *matching.first()?
    };
    let mask = if request.duplex {
        entry.output_mask & entry.input_mask
    } else {
        entry.output_mask
    };
    prefer_bits.iter().copied().find_map(|bit| {
        if mask & (1u64 << bit) == 0 {
            return None;
        }
        pcm_format_of_bit(bit).map(|format| ChosenFormat { bit, format })
    })
}

/// The `audioType` string of each stream kind (spec 03 §7.3).
pub fn audio_type_name(kind: AudioStreamKind) -> &'static str {
    match kind {
        AudioStreamKind::Media => "media",
        AudioStreamKind::NavPrompt => "default",
        AudioStreamKind::Alert => "alert",
        AudioStreamKind::Telephony => "telephony",
        AudioStreamKind::Speech => "speechRecognition",
    }
}

/// Parameters of one audio SETUP descriptor (spec 03 §7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSetup {
    /// Stream type.
    pub stream_type: i64,
    /// `streamConnectionID`: 0 unencrypted, random positive when paired.
    pub stream_id: u64,
    /// Chosen format bit.
    pub format_bit: u32,
    /// `audioType` string.
    pub audio_type: &'static str,
    /// Requested latency in ms; clamped to 32..=2000.
    pub latency_ms: u32,
    /// Microphone wanted.
    pub input: bool,
    /// Our UDP RTCP port.
    pub control_port: u16,
    /// Our UDP port for microphone RTP (only when `input`).
    pub data_port: Option<u16>,
}

/// The `{streams: [descriptor]}` body of an audio SETUP.
pub fn setup_body(s: &AudioSetup) -> Value {
    let mut desc = vec![
        ("type", Value::Int(s.stream_type)),
        (
            "streamConnectionID",
            Value::Int(stream_id_value(s.stream_id)),
        ),
        ("audioFormat", Value::Int(1i64 << s.format_bit)),
        ("audioType", Value::text(s.audio_type)),
        (
            "audioLatencyMs",
            Value::Int(i64::from(s.latency_ms.clamp(32, 2000))),
        ),
        ("input", Value::Bool(s.input)),
        ("controlPort", Value::Int(i64::from(s.control_port))),
        ("supportsRTPPacketRedundancy", Value::Bool(false)),
        ("supportsHighAccuracyTimestamps", Value::Bool(true)),
    ];
    if s.input
        && let Some(port) = s.data_port
    {
        desc.push(("dataPort", Value::Int(i64::from(port))));
    }
    Value::dict([("streams", Value::Array(vec![Value::dict(desc)]))])
}

/// `streamConnectionID` as a signed 64-bit plist integer (spec 03 §7.4): ids
/// are kept in `1..=2^63-1` so the sign bit is never set.
fn stream_id_value(id: u64) -> i64 {
    i64::try_from(id & (i64::MAX as u64)).unwrap_or(0)
}

/// The `{streams: [{type}]}` body of a TEARDOWN for one stream type.
pub fn teardown_body(stream_type: i64) -> Value {
    Value::dict([(
        "streams",
        Value::Array(vec![Value::dict([("type", Value::Int(stream_type))])]),
    )])
}

/// What a SETUP reply gave us for one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamReply {
    /// The car's UDP port for our packets (playout) or the port it sends to.
    pub data_port: u16,
    /// The car's RTCP port, when given.
    pub control_port: Option<u16>,
    /// The `streamConnectionID` the car echoed, 0 when absent.
    pub stream_id: u64,
}

/// Finds the entry for `stream_type` in a SETUP reply. `None` when absent.
pub fn parse_setup_reply(reply: &Value, stream_type: i64) -> Option<StreamReply> {
    let entry = reply
        .dict_array("streams")?
        .iter()
        .find(|s| s.dict_i64("type") == Some(stream_type))?;
    let data_port = u16::try_from(entry.dict_i64("dataPort")?).ok()?;
    let control_port = entry
        .dict_i64("controlPort")
        .and_then(|p| u16::try_from(p).ok());
    let stream_id = entry
        .dict_i64("streamConnectionID")
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0);
    Some(StreamReply {
        data_port,
        control_port,
        stream_id,
    })
}

// ---------------------------------------------------------------------------
// RTP packetizer (phone to car)
// ---------------------------------------------------------------------------

/// Encryption of the PCM RTP payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioCipher {
    /// Plaintext payload (profile A).
    Plain,
    /// ChaCha20-Poly1305 with the DataStream Output key (profile B).
    ChaCha {
        /// Derived output key.
        key: [u8; 32],
    },
}

/// Fewest frames per packet accepted from configuration.
pub const MIN_FRAMES_PER_PACKET: usize = 64;
/// Most frames per packet accepted from configuration.
pub const MAX_FRAMES_PER_PACKET: usize = 1024;
/// Packets of samples kept waiting for a full packet before the oldest go.
pub const MAX_PENDING_PACKETS: usize = 8;

/// Builds PCM RTP packets: big-endian samples, 352 frames per packet by default
/// (spec 03 §11.2).
pub struct RtpPacketizer {
    payload_type: u8,
    channels: usize,
    frames_per_packet: usize,
    cipher: AudioCipher,
    seq: u16,
    timestamp: u32,
    counter: u64,
    pending: Vec<i16>,
}

impl std::fmt::Debug for RtpPacketizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpPacketizer")
            .field("payload_type", &self.payload_type)
            .field("seq", &self.seq)
            .field("timestamp", &self.timestamp)
            .finish_non_exhaustive()
    }
}

impl RtpPacketizer {
    /// A packetizer for stream `payload_type` with `channels` interleaved
    /// channels and `frames_per_packet` frames in each packet (clamped to
    /// 64..=1024; `carplay.audio.frames_per_packet`).
    pub fn new(
        payload_type: u8,
        channels: u8,
        frames_per_packet: usize,
        cipher: AudioCipher,
    ) -> Self {
        Self {
            payload_type,
            channels: usize::from(channels.max(1)),
            frames_per_packet: frames_per_packet
                .clamp(MIN_FRAMES_PER_PACKET, MAX_FRAMES_PER_PACKET),
            cipher,
            seq: 0,
            timestamp: 0,
            counter: 0,
            pending: Vec::new(),
        }
    }

    /// Adds samples and returns every complete packet now available, in order.
    /// Partial packets stay buffered for the next call.
    pub fn push(&mut self, samples: &[i16]) -> Vec<Vec<u8>> {
        let per_packet = self.frames_per_packet * self.channels;
        // Bounded: a source that runs ahead of the pacer loses its oldest audio
        // instead of growing the buffer.
        let cap = per_packet * MAX_PENDING_PACKETS;
        let samples = if samples.len() > cap {
            self.pending.clear();
            &samples[samples.len() - cap..]
        } else {
            samples
        };
        let overflow = (self.pending.len() + samples.len()).saturating_sub(cap);
        if overflow > 0 {
            // Whole frames only, so the channels stay aligned.
            let drop = overflow.div_ceil(self.channels) * self.channels;
            self.pending.drain(..drop.min(self.pending.len()));
        }
        self.pending.extend_from_slice(samples);
        let mut out = Vec::new();
        let mut at = 0usize;
        while self.pending.len() - at >= per_packet {
            let block = self.pending[at..at + per_packet].to_vec();
            at += per_packet;
            if let Some(packet) = self.build(&block) {
                out.push(packet);
            }
        }
        self.pending.drain(..at);
        out
    }

    /// Frames in each packet.
    pub fn frames_per_packet(&self) -> usize {
        self.frames_per_packet
    }

    /// Samples waiting for a full packet.
    pub fn pending_samples(&self) -> usize {
        self.pending.len()
    }

    /// The RTP timestamp the next packet will carry.
    pub fn next_timestamp(&self) -> u32 {
        self.timestamp
    }

    /// One packet of `frames` frames of silence, used to keep the stream alive.
    pub fn silence(&mut self) -> Option<Vec<u8>> {
        let block = vec![0i16; self.frames_per_packet * self.channels];
        self.build(&block)
    }

    fn build(&mut self, samples: &[i16]) -> Option<Vec<u8>> {
        let mut header = [0u8; RTP_HEADER];
        header[0] = 0x80;
        header[1] = self.payload_type;
        header[2..4].copy_from_slice(&self.seq.to_be_bytes());
        header[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        // SSRC stays zero.
        let mut payload = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            payload.extend_from_slice(&s.to_be_bytes());
        }
        let packet = match &self.cipher {
            AudioCipher::Plain => {
                let mut p = Vec::with_capacity(RTP_HEADER + payload.len());
                p.extend_from_slice(&header);
                p.extend_from_slice(&payload);
                p
            }
            AudioCipher::ChaCha { key } => {
                let nonce_bytes = self.counter.to_le_bytes();
                let nonce = nonce_from_counter(self.counter);
                let sealed = aead_seal(key, &nonce, &header[4..12], &payload).ok()?;
                let mut p = Vec::with_capacity(RTP_HEADER + sealed.len() + 8);
                p.extend_from_slice(&header);
                p.extend_from_slice(&sealed);
                p.extend_from_slice(&nonce_bytes);
                self.counter = self.counter.wrapping_add(1);
                p
            }
        };
        self.seq = self.seq.wrapping_add(1);
        self.timestamp = self
            .timestamp
            .wrapping_add(u32::try_from(self.frames_per_packet).unwrap_or(0));
        Some(packet)
    }
}

/// The optional 20-byte audio sync packet (spec 03 §11.2), sent to the car's
/// RTCP port once a second when `carplay.audio_sync_packets` is set:
/// `0x80 (|0x10 on the first) | 0xD4 | seq | current RTP time | NTP | next RTP time`.
pub fn sync_packet(first: bool, seq: u16, rtp_now: u32, ntp: u64, rtp_next: u32) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0] = if first { 0x90 } else { 0x80 };
    out[1] = 0xD4;
    out[2..4].copy_from_slice(&seq.to_be_bytes());
    out[4..8].copy_from_slice(&rtp_now.to_be_bytes());
    out[8..16].copy_from_slice(&ntp.to_be_bytes());
    out[16..20].copy_from_slice(&rtp_next.to_be_bytes());
    out
}

/// Converts interleaved PCM between formats: channel count by duplicating or
/// averaging, sample rate by linear interpolation. Each call is independent, so
/// a chunk boundary may carry a tiny discontinuity; good enough for prompts,
/// speech and the rare car that only takes 44.1 kHz media.
pub fn convert_pcm(samples: &[i16], from: AudioFormat, to: AudioFormat) -> Vec<i16> {
    if from == to || !from.is_valid() || !to.is_valid() {
        return samples.to_vec();
    }
    let in_ch = usize::from(from.channels);
    let out_ch = usize::from(to.channels);
    let in_frames = samples.len() / in_ch;
    if in_frames == 0 {
        return Vec::new();
    }
    // One input frame as `out_ch` channels.
    let frame = |index: usize, ch: usize| -> i32 {
        let base = index.min(in_frames - 1) * in_ch;
        if in_ch == out_ch {
            i32::from(samples[base + ch])
        } else if out_ch == 1 {
            let sum: i32 = samples[base..base + in_ch]
                .iter()
                .map(|s| i32::from(*s))
                .sum();
            sum / in_ch as i32
        } else {
            i32::from(samples[base + ch.min(in_ch - 1)])
        }
    };
    let out_frames = if from.sample_rate == to.sample_rate {
        in_frames
    } else {
        let scaled = in_frames as u64 * u64::from(to.sample_rate) / u64::from(from.sample_rate);
        usize::try_from(scaled).unwrap_or(0).max(1)
    };
    let mut out = Vec::with_capacity(out_frames * out_ch);
    for n in 0..out_frames {
        // Position of output frame `n` on the input time line, in 1/65536 frames.
        let pos = n as u64 * u64::from(from.sample_rate) * 65_536 / u64::from(to.sample_rate);
        let index = usize::try_from(pos >> 16).unwrap_or(usize::MAX);
        let frac = (pos & 0xFFFF) as i32;
        for ch in 0..out_ch {
            let a = frame(index, ch);
            let b = frame(index.saturating_add(1), ch);
            let v = a + (((b - a) * frac) >> 16);
            out.push(v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16);
        }
    }
    out
}

/// Adds `other` into `base` sample by sample with saturation (prompts over media).
pub fn mix_into(base: &mut [i16], other: &[i16]) {
    for (b, o) in base.iter_mut().zip(other.iter()) {
        *b = b.saturating_add(*o);
    }
}

// ---------------------------------------------------------------------------
// RTP depacketizer (car microphone to phone)
// ---------------------------------------------------------------------------

/// One decoded microphone packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicPacket {
    /// RTP sequence number.
    pub seq: u16,
    /// RTP timestamp in frames.
    pub timestamp: u32,
    /// Interleaved samples (mono for telephony and speech).
    pub samples: Vec<i16>,
}

/// Why a microphone datagram was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpDrop {
    /// Shorter than the header (and nonce and tag when encrypted).
    Short,
    /// RTP version is not 2.
    Version,
    /// Payload type is not the stream's.
    PayloadType,
    /// Authentication failed.
    Auth,
}

/// Parses microphone RTP. Counts drops and logs the first and every hundredth.
#[derive(Debug)]
pub struct RtpDepacketizer {
    payload_type: u8,
    cipher: AudioCipher,
    dropped: u64,
}

impl RtpDepacketizer {
    /// A parser for stream `payload_type`.
    pub fn new(payload_type: u8, cipher: AudioCipher) -> Self {
        Self {
            payload_type,
            cipher,
            dropped: 0,
        }
    }

    /// Packets dropped so far.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Parses one datagram. A bad packet is counted and dropped, never fatal.
    pub fn parse(&mut self, datagram: &[u8]) -> Result<MicPacket, RtpDrop> {
        match self.try_parse(datagram) {
            Ok(p) => Ok(p),
            Err(reason) => {
                self.dropped += 1;
                if self.dropped == 1 || self.dropped.is_multiple_of(100) {
                    tracing::warn!(
                        dropped = self.dropped,
                        ?reason,
                        "microphone RTP packet dropped"
                    );
                }
                Err(reason)
            }
        }
    }

    fn try_parse(&self, datagram: &[u8]) -> Result<MicPacket, RtpDrop> {
        let (header, rest) = datagram
            .split_at_checked(RTP_HEADER)
            .ok_or(RtpDrop::Short)?;
        if header[0] >> 6 != 2 {
            return Err(RtpDrop::Version);
        }
        if header[1] & 0x7F != self.payload_type {
            return Err(RtpDrop::PayloadType);
        }
        let seq = u16::from_be_bytes([header[2], header[3]]);
        let timestamp = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let payload: Vec<u8> = match &self.cipher {
            AudioCipher::Plain => rest.to_vec(),
            AudioCipher::ChaCha { key } => {
                if rest.len() < 24 {
                    return Err(RtpDrop::Short);
                }
                let (body, tail) = rest.split_at(rest.len() - 8);
                let mut counter = [0u8; 8];
                counter.copy_from_slice(tail);
                let nonce = nonce_from_counter(u64::from_le_bytes(counter));
                aead_open(key, &nonce, &header[4..12], body).map_err(|_| RtpDrop::Auth)?
            }
        };
        let samples = payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_be_bytes([c[0], c[1]]))
            .collect();
        Ok(MicPacket {
            seq,
            timestamp,
            samples,
        })
    }
}

// ---------------------------------------------------------------------------
// Jitter buffers
// ---------------------------------------------------------------------------

/// Reorders microphone packets within a small window, concealing gaps with
/// silence (spec 03 §11.3, reorder window 3 in spec 07 §5.4).
#[derive(Debug)]
pub struct ReorderBuffer {
    window: usize,
    expected: Option<u16>,
    packets: BTreeMap<u16, Vec<i16>>,
    frame_len: usize,
    concealed: u64,
    resyncs: u64,
}

impl ReorderBuffer {
    /// A buffer that holds at most `window` packets ahead of the expected one.
    pub fn new(window: usize, frame_len: usize) -> Self {
        Self {
            window: window.max(1),
            expected: None,
            packets: BTreeMap::new(),
            frame_len: frame_len.max(1),
            concealed: 0,
            resyncs: 0,
        }
    }

    /// Packets concealed with silence so far.
    pub fn concealed(&self) -> u64 {
        self.concealed
    }

    /// Times the stream jumped so far that the buffer started over.
    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// Adds a packet and returns the samples that are now in order.
    pub fn push(&mut self, seq: u16, samples: Vec<i16>) -> Vec<i16> {
        let expected = *self.expected.get_or_insert(seq);
        let late = seq_before(seq, expected);
        let distance = if late {
            expected.wrapping_sub(seq)
        } else {
            seq.wrapping_sub(expected)
        };
        // A jump far beyond the window, either way, means the car restarted
        // its counter: start over, instead of concealing thousands of packets
        // or taking everything for late until the old number comes round.
        if usize::from(distance) > 4 * self.window {
            self.packets.clear();
            self.expected = Some(seq);
            self.resyncs += 1;
        } else if late {
            // Already played or concealed.
            return Vec::new();
        }
        self.packets.entry(seq).or_insert(samples);
        let mut out = Vec::new();
        while let Some(exp) = self.expected {
            if let Some(s) = self.packets.remove(&exp) {
                out.extend_from_slice(&s);
                self.expected = Some(exp.wrapping_add(1));
                continue;
            }
            // Gap: wait while the window allows, otherwise conceal one packet.
            if self.packets.len() >= self.window {
                out.extend(std::iter::repeat_n(0i16, self.frame_len));
                self.concealed += 1;
                self.expected = Some(exp.wrapping_add(1));
                continue;
            }
            break;
        }
        out
    }
}

/// Level of the microphone audio between two log lines (spec 07 §7.7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LevelMeter {
    peak: u16,
    sum_squares: u64,
    samples: u64,
}

impl LevelMeter {
    /// Adds samples.
    pub fn push(&mut self, samples: &[i16]) {
        for s in samples {
            let magnitude = s.unsigned_abs();
            self.peak = self.peak.max(magnitude);
            self.sum_squares += u64::from(magnitude) * u64::from(magnitude);
        }
        self.samples += samples.len() as u64;
    }

    /// RMS and peak in dBFS since the last call, and starts over. Silence, or
    /// no samples at all, is -96 dBFS.
    pub fn take(&mut self) -> (f32, f32) {
        let meter = std::mem::take(self);
        let dbfs = |v: f64| (20.0 * (v / 32_768.0).max(1e-9).log10()).max(-96.0) as f32;
        let rms = (meter.sum_squares as f64 / meter.samples.max(1) as f64).sqrt();
        (dbfs(rms), dbfs(f64::from(meter.peak)))
    }
}

/// `true` when `a` precedes `b` in 16-bit sequence arithmetic.
fn seq_before(a: u16, b: u16) -> bool {
    let d = a.wrapping_sub(b);
    d != 0 && d > 0x8000
}

/// What a [`PlayoutBuffer`] went through since the last look.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayoutStats {
    /// Holes in the sound: the buffer ran empty while it played. Sound that
    /// ended in silence is over; that is no hole.
    pub underruns: u64,
    /// The fewest samples left after a packet of sound.
    pub lowest: Option<usize>,
    /// Samples dropped because the buffer was full.
    pub dropped: u64,
    /// Samples cut out to get back to the target after a stall.
    pub cut: u64,
}

/// Length of the fades at a hole in the music, and of the joint where a part was
/// cut out: 5 ms at 48 kHz stereo.
const FADE: usize = 480;

/// How a buffer gets rid of what a stall has left in it.
#[derive(Debug, Clone, Copy)]
struct Settling {
    /// More than this above the target, all the time ...
    surplus: usize,
    /// ... while this many samples were played, is cut out.
    window: usize,
    /// Samples of one moment. Only whole frames are cut.
    channels: usize,
    played: usize,
    lowest: usize,
}

impl Settling {
    fn start_over(&mut self) {
        self.played = 0;
        self.lowest = usize::MAX;
    }
}

/// FIFO of PCM for playout (spec 07 §7.3, spec 03 §11.2). It gathers the target
/// before it plays, and gives zeros while it has nothing to play.
#[derive(Debug)]
pub struct PlayoutBuffer {
    samples: VecDeque<i16>,
    target: usize,
    max: usize,
    refill: bool,
    primed: bool,
    /// Samples pulled while less than the target waited here.
    waited: usize,
    last_silent: bool,
    /// The sound begins again after a hole.
    after_hole: bool,
    /// The last sample of each channel that was played.
    tail: [i16; 2],
    settling: Option<Settling>,
    stats: PlayoutStats,
}

impl PlayoutBuffer {
    /// Target and maximum in samples. Above the maximum the oldest audio goes:
    /// for live sound, where a late block is worthless.
    pub fn new(target: usize, max: usize) -> Self {
        Self {
            samples: VecDeque::new(),
            target,
            max: max.max(target.max(1)),
            refill: false,
            primed: false,
            waited: 0,
            last_silent: true,
            after_hole: false,
            tail: [0; 2],
            settling: None,
            stats: PlayoutStats::default(),
        }
    }

    /// A buffer that never drops audio. The caller stops reading its source
    /// when enough is queued.
    pub fn lossless(target: usize) -> Self {
        Self::new(target, usize::MAX)
    }

    /// After an underrun, gathers the target again before it plays on: one
    /// pause instead of a series of holes. For music, not for short sounds.
    pub fn refilling(mut self) -> Self {
        self.refill = true;
        self
    }

    /// Goes back to the target when a stall of the source has left more than
    /// `surplus` above it for as long as `window` samples took. Without this the
    /// sound would stay late.
    pub fn settling(mut self, surplus: usize, window: usize, channels: u8) -> Self {
        self.settling = Some(Settling {
            surplus,
            window,
            channels: usize::from(channels.max(1)),
            played: 0,
            lowest: usize::MAX,
        });
        self
    }

    /// Notes how full the buffer is, and cuts out what was left over all the time.
    fn settle(&mut self, taken: usize) {
        let left = self.samples.len();
        let Some(s) = &mut self.settling else {
            return;
        };
        s.played += taken;
        s.lowest = s.lowest.min(left);
        if s.played < s.window {
            return;
        }
        let extra = s.lowest.saturating_sub(self.target);
        let cut = if extra > s.surplus {
            extra - extra % s.channels
        } else {
            0
        };
        s.start_over();
        if cut > 0 {
            self.cut_out(cut);
        }
    }

    /// Takes out the next `cut` samples and joins the ends with a crossfade.
    fn cut_out(&mut self, cut: usize) {
        let joint = FADE.min(cut).min(self.samples.len() - cut);
        let before: Vec<i16> = self.samples.iter().take(joint).copied().collect();
        self.samples.drain(..cut);
        for (i, (after, before)) in self.samples.iter_mut().zip(before).enumerate() {
            let part = share(i, joint);
            *after = (f32::from(*after) * part + f32::from(before) * (1.0 - part)) as i16;
        }
        self.stats.cut += cut as u64;
    }

    /// Buffered samples.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// `true` when nothing is buffered.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// The counters since the last call, and starts them over.
    pub fn take_stats(&mut self) -> PlayoutStats {
        std::mem::take(&mut self.stats)
    }

    /// Appends audio, dropping the oldest samples beyond the maximum.
    pub fn push(&mut self, data: &[i16]) {
        self.samples.extend(data.iter().copied());
        let excess = self.samples.len().saturating_sub(self.max);
        self.samples.drain(..excess);
        self.stats.dropped += excess as u64;
        if !self.primed && self.samples.len() >= self.target {
            self.primed = true;
        }
    }

    /// Takes `n` samples, zero-filled when the buffer cannot supply them. A
    /// refilling buffer must be pulled when it is empty too.
    pub fn pull(&mut self, n: usize) -> Vec<i16> {
        if !self.primed {
            if self.samples.is_empty() {
                return vec![0; n];
            }
            // What stays shorter than the target is played too, a little later.
            self.waited += n;
            if self.waited <= self.target.saturating_mul(2) {
                return vec![0; n];
            }
            self.primed = true;
        }
        self.waited = 0;
        let take = n.min(self.samples.len());
        let mut out: Vec<i16> = self.samples.drain(..take).collect();
        self.settle(take);
        let silent = out.iter().all(|s| *s == 0);
        if std::mem::take(&mut self.after_hole) {
            fade_in(out.iter_mut());
        }
        if take < n {
            let over = if take == 0 { self.last_silent } else { silent };
            self.stats.underruns += u64::from(!over);
            self.primed = !self.refill;
            if self.refill {
                self.after_hole = true;
                // The sound ends without a click.
                if take >= FADE {
                    // The same backwards.
                    fade_in(out.iter_mut().rev());
                } else {
                    self.fall(&mut out, n);
                }
            }
        }
        if let [.., left, right] = out[..] {
            self.tail = [left, right];
        }
        if !silent {
            let left = self.samples.len();
            self.stats.lowest = Some(self.stats.lowest.map_or(left, |l| l.min(left)));
        }
        self.last_silent = silent;
        out.resize(n, 0);
        out
    }

    /// Too little is left to fade: goes on from the last sample down to 0.
    fn fall(&self, out: &mut Vec<i16>, n: usize) {
        let last = match out[..] {
            [.., left, right] => [left, right],
            _ => self.tail,
        };
        let length = FADE.min(n - out.len());
        for i in 0..length {
            let part = 1.0 - share(i, length);
            out.push((f32::from(last[i % 2]) * part) as i16);
        }
    }

    /// Forgets everything and waits for the target again (barge-in, new turn).
    pub fn flush(&mut self) {
        self.samples.clear();
        self.primed = false;
        self.waited = 0;
        self.last_silent = true;
        self.after_hole = false;
        self.tail = [0; 2];
        if let Some(settling) = &mut self.settling {
            settling.start_over();
        }
    }
}

/// How far sample `i` is through a fade of `length`: above 0 and below 1.
fn share(i: usize, length: usize) -> f32 {
    (i + 1) as f32 / (length + 1) as f32
}

fn fade_in<'a>(samples: impl ExactSizeIterator<Item = &'a mut i16>) {
    let length = FADE.min(samples.len());
    for (i, sample) in samples.take(length).enumerate() {
        *sample = (f32::from(*sample) * share(i, length)) as i16;
    }
}

/// What became of the audio of one spoken reply, in samples.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReplyTally {
    /// Came from the assistant or the phone.
    pub(crate) received: u64,
    /// Sent to the car.
    pub(crate) played: u64,
    /// Lost on our side.
    pub(crate) dropped: u64,
    /// Thrown away on purpose (barge-in, end of the stream).
    pub(crate) flushed: u64,
}

impl ReplyTally {
    /// The numbers of the reply that ends now, `None` when there was none.
    /// `queued` samples still wait and count for the next one.
    pub(crate) fn take(&mut self, queued: usize) -> Option<Self> {
        let queued = queued as u64;
        let next = Self {
            received: queued,
            ..Self::default()
        };
        let mut reply = std::mem::replace(self, next);
        reply.received = reply.received.saturating_sub(queued);
        (reply != Self::default()).then_some(reply)
    }
}

// ---------------------------------------------------------------------------
// Stream ownership
// ---------------------------------------------------------------------------

/// What the session must do to the car's MainAudio and AltAudio streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioAction {
    /// TEARDOWN the stream of this kind.
    Teardown(AudioStreamKind),
    /// SETUP a stream of this kind.
    Setup(AudioStreamKind),
}

/// Single owner of MainAudio (type 100). Only it decides what SETUP and TEARDOWN
/// to send for the MainAudio kinds. Priority: telephony > speech > alert > media.
#[derive(Debug, Default)]
pub struct AudioStreamManager {
    /// The kind currently set up on MainAudio.
    current: Option<AudioStreamKind>,
    /// Kinds that want MainAudio right now.
    wanted: Vec<AudioStreamKind>,
    /// Media is paused by a higher-priority stream.
    media_preempted: bool,
}

impl AudioStreamManager {
    /// The kind on the air now.
    pub fn current(&self) -> Option<AudioStreamKind> {
        self.current
    }

    /// `true` when a higher-priority stream displaced media (the apps should pause).
    pub fn media_interrupted(&self) -> bool {
        self.media_preempted
    }

    /// Declares that `kind` wants (or no longer wants) MainAudio. Returns `true`
    /// when the set changed.
    pub fn set_wanted(&mut self, kind: AudioStreamKind, wanted: bool) -> bool {
        if kind == AudioStreamKind::NavPrompt {
            return false;
        }
        let has = self.wanted.contains(&kind);
        match (has, wanted) {
            (false, true) => {
                self.wanted.push(kind);
                true
            }
            (true, false) => {
                self.wanted.retain(|k| *k != kind);
                true
            }
            _ => false,
        }
    }

    /// The highest-priority kind that wants MainAudio.
    pub fn desired(&self) -> Option<AudioStreamKind> {
        self.wanted
            .iter()
            .copied()
            .max_by_key(|k| k.main_audio_priority())
    }

    /// Computes the actions that move MainAudio towards the desired kind. Nothing
    /// is set up while the car holds MainAudio (`car_holds_audio`), and a
    /// teardown only happens when the current stream must stop.
    pub fn plan(&mut self, car_holds_audio: bool) -> Vec<AudioAction> {
        let mut actions = Vec::new();
        let desired = if car_holds_audio {
            None
        } else {
            self.desired()
        };
        if self.current == desired {
            return actions;
        }
        if let Some(cur) = self.current.take() {
            actions.push(AudioAction::Teardown(cur));
        }
        if let Some(want) = desired {
            actions.push(AudioAction::Setup(want));
            self.current = Some(want);
        }
        // Media paused exactly while a higher-priority kind holds the stream.
        self.media_preempted = match self.current {
            Some(cur) => {
                cur != AudioStreamKind::Media && self.wanted.contains(&AudioStreamKind::Media)
            }
            None => false,
        };
        actions
    }

    /// The car took the stream: forget it (no TEARDOWN can be sent while it
    /// is not ours). Returns `true` when a stream was dropped.
    pub fn car_took_audio(&mut self) -> bool {
        self.current.take().is_some()
    }

    /// The SETUP for the current kind was refused or timed out: nothing is on
    /// the air, the wishes stay as they are.
    pub fn setup_failed(&mut self) {
        self.current = None;
        self.media_preempted = false;
    }

    /// `true` when `kind` currently wants MainAudio.
    pub fn is_wanted(&self, kind: AudioStreamKind) -> bool {
        self.wanted.contains(&kind)
    }

    /// The SETUP for `current` failed or the session ended: forget everything.
    pub fn reset(&mut self) {
        self.current = None;
        self.wanted.clear();
        self.media_preempted = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        stream_type: i64,
        audio_type: Option<&str>,
        input: u64,
        output: u64,
    ) -> AudioFormatEntry {
        AudioFormatEntry {
            stream_type,
            audio_type: audio_type.map(str::to_owned),
            input_mask: input,
            output_mask: output,
        }
    }

    #[test]
    fn packet_bytes_for_known_pcm_block() {
        let mut p = RtpPacketizer::new(100, 1, FRAMES_PER_PACKET, AudioCipher::Plain);
        let samples: Vec<i16> = (0..FRAMES_PER_PACKET as i16).collect();
        let packets = p.push(&samples);
        assert_eq!(packets.len(), 1);
        let pkt = &packets[0];
        assert_eq!(pkt.len(), 12 + 704);
        assert_eq!(&pkt[0..4], &[0x80, 100, 0x00, 0x00]);
        assert_eq!(&pkt[4..8], &[0, 0, 0, 0]);
        assert_eq!(&pkt[8..12], &[0, 0, 0, 0]);
        // Sample 1 is big-endian 0x0001 at payload offset 2.
        assert_eq!(&pkt[14..16], &[0x00, 0x01]);
        // Second packet: sequence 1, timestamp 352.
        let second = p.push(&samples);
        assert_eq!(&second[0][2..4], &[0x00, 0x01]);
        assert_eq!(&second[0][4..8], &352u32.to_be_bytes());
    }

    #[test]
    fn partial_packets_wait_for_more_samples() {
        let mut p = RtpPacketizer::new(100, 2, FRAMES_PER_PACKET, AudioCipher::Plain);
        assert!(p.push(&vec![1i16; 500]).is_empty());
        assert_eq!(p.push(&vec![1i16; 500]).len(), 1);
    }

    #[test]
    fn chacha_packet_layout_and_round_trip() {
        let key = [0x33u8; 32];
        let mut tx = RtpPacketizer::new(100, 1, FRAMES_PER_PACKET, AudioCipher::ChaCha { key });
        let samples = vec![0x0102i16; FRAMES_PER_PACKET];
        let pkt = tx.push(&samples).pop().expect("packet");
        // header 12 | ciphertext 704 | tag 16 | nonce 8
        assert_eq!(pkt.len(), 12 + 704 + 16 + 8);
        assert_eq!(&pkt[pkt.len() - 8..], &0u64.to_le_bytes());
        let mut rx = RtpDepacketizer::new(100, AudioCipher::ChaCha { key });
        let got = rx.parse(&pkt).expect("opens with the same key");
        assert_eq!(got.samples, samples);
        // The wrong key is refused.
        let mut wrong = RtpDepacketizer::new(100, AudioCipher::ChaCha { key: [0x34; 32] });
        assert_eq!(wrong.parse(&pkt), Err(RtpDrop::Auth));
    }

    #[test]
    fn truncated_and_bad_rtp_is_dropped_without_panic() {
        let mut rx = RtpDepacketizer::new(100, AudioCipher::Plain);
        assert_eq!(rx.parse(&[0x80, 100, 0]), Err(RtpDrop::Short));
        assert_eq!(
            rx.parse(&[0x40, 100, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(RtpDrop::Version)
        );
        assert_eq!(
            rx.parse(&[0x80, 96, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(RtpDrop::PayloadType)
        );
        assert_eq!(rx.dropped(), 3);
        let ok = rx
            .parse(&[0x80, 100, 0, 5, 0, 0, 0, 9, 0, 0, 0, 0, 0x01, 0x02, 0x03])
            .expect("valid");
        assert_eq!(ok.seq, 5);
        assert_eq!(ok.samples, vec![0x0102]);
    }

    #[test]
    fn format_choice_prefers_spec_order_and_respects_masks() {
        let entries = vec![
            entry(100, Some("media"), 0, 0x8000),
            entry(100, Some("telephony"), 0x54, 0x54),
            entry(100, Some("speechRecognition"), 0x40, 0x40),
        ];
        let speech = FormatRequest {
            stream_type: 100,
            audio_type: "speechRecognition",
            duplex: true,
        };
        assert_eq!(
            choose_format(&entries, speech, &[6, 4]),
            Some(ChosenFormat {
                bit: 6,
                format: AudioFormat::new(24_000, 1)
            })
        );
        let media = FormatRequest {
            stream_type: 100,
            audio_type: "media",
            duplex: false,
        };
        assert_eq!(
            choose_format(&entries, media, &[15, 11]).map(|c| c.bit),
            Some(15)
        );
        // Missing entry: nothing usable.
        let alert = FormatRequest {
            stream_type: 100,
            audio_type: "alert",
            duplex: false,
        };
        assert_eq!(choose_format(&entries, alert, &[11]), None);
    }

    #[test]
    fn format_mask_parses_hex_and_decimal_strings() {
        let list = vec![Value::dict([
            ("type", Value::Int(100)),
            ("audioType", Value::text("telephony")),
            ("audioInputFormats", Value::text("0x54")),
            ("audioOutputFormats", Value::text("84")),
        ])];
        let parsed = parse_audio_formats(Some(&list));
        assert_eq!(parsed[0].input_mask, 0x54);
        assert_eq!(parsed[0].output_mask, 84);
    }

    #[test]
    fn setup_and_teardown_bodies() {
        let body = setup_body(&AudioSetup {
            stream_type: 100,
            stream_id: 0,
            format_bit: 6,
            audio_type: "speechRecognition",
            latency_ms: 100,
            input: true,
            control_port: 6001,
            data_port: Some(6000),
        });
        let s = &body.dict_array("streams").expect("streams")[0];
        assert_eq!(s.dict_i64("audioFormat"), Some(1 << 6));
        assert_eq!(s.dict_str("audioType"), Some("speechRecognition"));
        assert_eq!(s.dict_bool("input"), Some(true));
        assert_eq!(s.dict_i64("dataPort"), Some(6000));
        assert!(s.get("uuid").is_none());
        let no_input = setup_body(&AudioSetup {
            stream_type: 100,
            stream_id: 0,
            format_bit: 15,
            audio_type: "media",
            latency_ms: 10,
            input: false,
            control_port: 6001,
            data_port: Some(6000),
        });
        let s = &no_input.dict_array("streams").expect("streams")[0];
        assert!(s.get("dataPort").is_none());
        assert_eq!(
            s.dict_i64("audioLatencyMs"),
            Some(32),
            "latency clamps to 32"
        );
        assert_eq!(
            teardown_body(100).dict_array("streams").expect("s")[0].dict_i64("type"),
            Some(100)
        );
    }

    #[test]
    fn stream_reply_lookup() {
        let reply = Value::dict([(
            "streams",
            Value::Array(vec![
                Value::dict([("type", Value::Int(110)), ("dataPort", Value::Int(7000))]),
                Value::dict([("type", Value::Int(100)), ("dataPort", Value::text("7100"))]),
            ]),
        )]);
        assert_eq!(
            parse_setup_reply(&reply, 100).expect("found").data_port,
            7100
        );
        assert!(parse_setup_reply(&reply, 101).is_none());
        assert!(parse_setup_reply(&Value::Int(1), 100).is_none());
    }

    #[test]
    fn reorder_buffer_orders_and_conceals_loss() {
        let mut rb = ReorderBuffer::new(2, 2);
        assert_eq!(rb.push(10, vec![1, 1]), vec![1, 1]);
        // 12 arrives before 11: held.
        assert!(rb.push(12, vec![3, 3]).is_empty());
        // 11 arrives: 11 and 12 come out in order.
        assert_eq!(rb.push(11, vec![2, 2]), vec![2, 2, 3, 3]);
        // 13 is lost; 14 and 15 fill the window, so 13 is concealed.
        assert!(rb.push(14, vec![4, 4]).is_empty());
        assert_eq!(rb.push(15, vec![5, 5]), vec![0, 0, 4, 4, 5, 5]);
        assert_eq!(rb.concealed(), 1);
        // A packet from the past is dropped.
        assert!(rb.push(11, vec![9, 9]).is_empty());
    }

    #[test]
    fn playout_buffer_primes_drops_oldest_and_zero_fills() {
        let mut pb = PlayoutBuffer::new(4, 8);
        pb.push(&[1, 2]);
        assert_eq!(pb.pull(2), vec![0, 0], "not primed yet");
        pb.push(&[3, 4]);
        assert_eq!(pb.pull(2), vec![1, 2]);
        pb.push(&[5, 6, 7, 8, 9, 10, 11, 12, 13]);
        assert_eq!(pb.len(), 8, "bounded: oldest dropped");
        assert_eq!(pb.take_stats().dropped, 3);
        assert_eq!(pb.pull(3), vec![6, 7, 8]);
        pb.flush();
        assert!(pb.is_empty());
        assert_eq!(pb.pull(3), vec![0; 3], "silent at once");
    }

    #[test]
    fn a_lossless_buffer_keeps_every_sample() {
        let mut pb = PlayoutBuffer::lossless(4);
        let sent: Vec<i16> = (1..=30_000).collect();
        for chunk in sent.chunks(2_400) {
            pb.push(chunk);
        }
        let mut heard = Vec::new();
        while !pb.is_empty() {
            heard.extend(pb.pull(352));
        }
        heard.truncate(sent.len());
        assert!(heard == sent);
        assert_eq!(pb.take_stats().dropped, 0);
    }

    #[test]
    fn a_sound_shorter_than_the_target_is_played() {
        for mut pb in [
            PlayoutBuffer::lossless(100),
            PlayoutBuffer::new(100, 500).refilling(),
        ] {
            pb.push(&[700; 30]);
            let heard: Vec<i16> = (0..20).flat_map(|_| pb.pull(20)).collect();
            assert_eq!(heard.iter().filter(|s| **s == 700).count(), 30);
            assert_eq!(heard[..200], [0; 200], "it waits for more first");
        }
    }

    /// Plays blocks of 480 samples made every 10 ms, which arrive `delay_ms`
    /// late but in order, in packets of 352 at 48 kHz mono. Returns what is
    /// heard from the first sound to the last one, and the counters.
    fn play_late(blocks: u64, delay_ms: impl Fn(u64) -> u64) -> (Vec<i16>, PlayoutStats) {
        // 120 ms and 500 ms.
        let mut pb = PlayoutBuffer::new(5_760, 24_000).refilling();
        let (mut heard, mut next, mut arrives_us) = (Vec::new(), 0u64, delay_ms(0) * 1_000);
        for tick in 0..blocks * 2 + 200 {
            let now_us = tick * 352 * 1_000 / 48;
            while next < blocks && arrives_us <= now_us {
                // Loud enough that a fade leaves no zero.
                pb.push(&[1_000 + next as i16; 480]);
                next += 1;
                arrives_us = arrives_us.max((next * 10 + delay_ms(next)) * 1_000);
            }
            heard.extend(pb.pull(352));
        }
        let first = heard.iter().position(|s| *s != 0).unwrap();
        let last = heard.iter().rposition(|s| *s != 0).unwrap();
        (heard[first..=last].to_vec(), pb.take_stats())
    }

    #[test]
    fn music_blocks_up_to_100_ms_late_leave_no_hole() {
        // Uneven delays, single late blocks, and waves of them.
        let delays: [fn(u64) -> u64; 3] = [
            |i| (i * 7_919 + i * i * 31) % 101,
            |i| if i % 50 == 40 { 100 } else { 0 },
            |i| if i / 30 % 2 == 1 { 100 } else { 0 },
        ];
        for (case, delay) in delays.into_iter().enumerate() {
            let (heard, stats) = play_late(1_000, delay);
            // The end falls after the last sample.
            let extra = heard.len().checked_sub(480_000);
            assert!(extra.is_some_and(|e| e <= FADE), "case {case}");
            assert!(!heard.contains(&0), "case {case}");
            assert_eq!(stats.dropped, 0, "case {case}");
        }
    }

    #[test]
    fn a_longer_gap_in_the_music_is_one_pause() {
        // After the gap every block is as late as the first one after it, so
        // only the refill builds a cushion again.
        let (heard, stats) = play_late(400, |i| match i {
            0..200 => 0,
            _ => 300 + i % 3 * 20,
        });
        let pauses = heard.windows(2).filter(|w| w[0] != 0 && w[1] == 0);
        assert_eq!(pauses.count(), 1);
        let sound = heard.iter().filter(|s| **s != 0).count();
        assert!((400 * 480..=400 * 480 + 2 * FADE).contains(&sound));
        assert_eq!(stats.underruns, 2, "the gap, and the end of the music");
    }

    #[test]
    fn music_that_ran_out_at_a_packet_edge_refills_too() {
        let mut pb = PlayoutBuffer::new(8, 100).refilling();
        pb.push(&[1; 8]);
        assert_eq!(pb.pull(8), vec![1; 8]);
        assert_eq!(pb.pull(8), vec![0; 8]);
        pb.push(&[900; 4]);
        assert_eq!(pb.pull(4), vec![0; 4], "half the target is not enough");
        pb.push(&[900; 4]);
        assert!(!pb.pull(8).contains(&0));
        assert_eq!(pb.take_stats().underruns, 1);
    }

    #[test]
    fn a_hole_in_the_music_has_no_hard_edges() {
        let mut pb = PlayoutBuffer::new(1_000, 9_000).refilling();
        pb.push(&[10_000; 1_500]);
        assert_eq!(pb.pull(1_000), vec![10_000; 1_000], "nothing to fade yet");
        let mut heard = pb.pull(1_000);
        pb.push(&[10_000; 2_000]);
        heard.extend(pb.pull(1_000));
        assert!(heard[500..1_000].iter().all(|s| *s == 0));
        assert_eq!((heard[0], heard[1_999]), (10_000, 10_000));
        let steps = heard.windows(2).map(|w| (w[1] - w[0]).abs());
        assert!(steps.max().unwrap() <= 21, "a click");
    }

    #[test]
    fn music_that_runs_out_near_a_packet_edge_has_none_either() {
        for left in [0, 2, 100] {
            let mut pb = PlayoutBuffer::new(1_000, 9_000).refilling();
            pb.push(&vec![10_000; 1_000 + left]);
            let mut heard = pb.pull(1_000);
            heard.extend(pb.pull(1_000));
            heard.extend(pb.pull(1_000));
            assert!(heard[..1_000 + left].iter().all(|s| *s == 10_000));
            assert!(heard[1_000 + left + FADE..].iter().all(|s| *s == 0));
            let steps = heard.windows(2).map(|w| (w[1] - w[0]).abs());
            assert!(steps.max().unwrap() <= 21, "a click with {left} left");
        }
        // Each channel falls from where it was.
        let mut pb = PlayoutBuffer::new(1_000, 9_000).refilling();
        pb.push(&[8_000, 0].repeat(500));
        pb.pull(1_000);
        let end = pb.pull(1_000);
        assert!(end[0] > 7_900 && end.iter().skip(1).step_by(2).all(|s| *s == 0));
    }

    #[test]
    fn music_does_not_stay_late_after_a_stall() {
        let (target, surplus, second) = (11_520, 7_680, 96_000);
        let mut pb =
            PlayoutBuffer::new(target, 48_000)
                .refilling()
                .settling(surplus, 3 * second, 2);
        let run = |pb: &mut PlayoutBuffer, seconds: usize| -> Vec<i16> {
            (0..seconds * 100)
                .flat_map(|_| {
                    pb.push(&[5_000; 960]);
                    pb.pull(960)
                })
                .collect()
        };
        pb.push(&vec![5_000; target]);
        run(&mut pb, 10);
        assert_eq!((pb.len(), pb.take_stats().cut), (target, 0));
        // Nothing for 300 ms, then all of it at once.
        for _ in 0..30 {
            pb.pull(960);
        }
        pb.push(&vec![5_000; 30 * 960]);
        assert!(pb.len() > target + surplus);
        let heard = run(&mut pb, 7);
        assert_eq!(pb.len(), target);
        let stats = pb.take_stats();
        assert_eq!((stats.cut, stats.dropped), (17_280, 0));
        assert!(heard[960..].iter().all(|s| (4_998..=5_000).contains(s)));
    }

    #[test]
    fn delays_that_come_and_go_are_not_cut_out() {
        let mut pb = PlayoutBuffer::new(5_760, 24_000)
            .refilling()
            .settling(3_840, 144_000, 1);
        pb.push(&[5_000; 5_760]);
        for i in 0..2_000 {
            // Every second one block is 200 ms late and brings the others along.
            match i % 100 {
                0..20 => {}
                20 => pb.push(&[5_000; 21 * 480]),
                _ => pb.push(&[5_000; 480]),
            }
            pb.pull(480);
        }
        assert_eq!(pb.take_stats().cut, 0);
    }

    #[test]
    fn music_that_ends_in_silence_is_no_underrun() {
        let mut pb = PlayoutBuffer::new(4, 100).refilling();
        pb.push(&[1, 1, 1, 1, 0, 0, 0, 0]);
        for _ in 0..5 {
            pb.pull(4);
        }
        let stats = pb.take_stats();
        assert_eq!((stats.underruns, stats.lowest), (0, Some(4)));
    }

    #[test]
    fn a_reply_is_tallied_once() {
        let mut tally = ReplyTally::default();
        assert_eq!(tally.take(0), None, "nothing was said");
        tally.received = 100;
        tally.played = 70;
        let first = tally.take(30).unwrap();
        assert_eq!((first.received, first.played), (70, 70));
        tally.flushed = 30;
        let rest = tally.take(0).unwrap();
        assert_eq!((rest.received, rest.flushed), (30, 30));
        assert_eq!(tally.take(0), None);
    }

    #[test]
    fn preemption_order_on_main_audio() {
        let mut m = AudioStreamManager::default();
        m.set_wanted(AudioStreamKind::Media, true);
        assert_eq!(
            m.plan(false),
            vec![AudioAction::Setup(AudioStreamKind::Media)]
        );
        assert!(!m.media_interrupted());

        m.set_wanted(AudioStreamKind::Telephony, true);
        assert_eq!(
            m.plan(false),
            vec![
                AudioAction::Teardown(AudioStreamKind::Media),
                AudioAction::Setup(AudioStreamKind::Telephony)
            ]
        );
        assert!(m.media_interrupted());

        m.set_wanted(AudioStreamKind::Telephony, false);
        assert_eq!(
            m.plan(false),
            vec![
                AudioAction::Teardown(AudioStreamKind::Telephony),
                AudioAction::Setup(AudioStreamKind::Media)
            ]
        );
        assert!(!m.media_interrupted());
    }

    #[test]
    fn speech_beats_alert_and_alert_beats_media() {
        let mut m = AudioStreamManager::default();
        m.set_wanted(AudioStreamKind::Media, true);
        m.plan(false);
        m.set_wanted(AudioStreamKind::Alert, true);
        assert_eq!(
            m.plan(false),
            vec![
                AudioAction::Teardown(AudioStreamKind::Media),
                AudioAction::Setup(AudioStreamKind::Alert)
            ]
        );
        m.set_wanted(AudioStreamKind::Speech, true);
        assert_eq!(
            m.plan(false),
            vec![
                AudioAction::Teardown(AudioStreamKind::Alert),
                AudioAction::Setup(AudioStreamKind::Speech)
            ]
        );
    }

    #[test]
    fn nothing_is_set_up_while_the_car_holds_audio() {
        let mut m = AudioStreamManager::default();
        m.set_wanted(AudioStreamKind::Speech, true);
        assert!(
            m.plan(true).is_empty(),
            "no SETUP while the car owns MainAudio"
        );
        assert_eq!(
            m.plan(false),
            vec![AudioAction::Setup(AudioStreamKind::Speech)]
        );
        assert!(m.car_took_audio());
        assert_eq!(m.current(), None);
    }

    #[test]
    fn nav_prompts_do_not_use_main_audio() {
        let mut m = AudioStreamManager::default();
        assert!(!m.set_wanted(AudioStreamKind::NavPrompt, true));
        assert!(m.desired().is_none());
    }

    #[test]
    fn reorder_buffer_resyncs_on_a_far_jump_instead_of_concealing() {
        let mut rb = ReorderBuffer::new(3, 352);
        assert_eq!(rb.push(10, vec![1; 352]).len(), 352);
        // The car restarts its counter far ahead: one packet out, no flood of zeros.
        let out = rb.push(5_000, vec![2; 352]);
        assert_eq!(out, vec![2; 352]);
        assert_eq!(rb.resyncs(), 1);
        assert_eq!(rb.concealed(), 0);
        // The stream goes on in order from the new position.
        assert_eq!(rb.push(5_001, vec![3; 352]), vec![3; 352]);
        // A jump just inside 4 x window is still treated as loss.
        let mut rb = ReorderBuffer::new(3, 2);
        rb.push(0, vec![1, 1]);
        assert!(rb.push(12, vec![2, 2]).is_empty());
        assert_eq!(rb.resyncs(), 0);
    }

    #[test]
    fn packetizer_honours_frames_per_packet_and_bounds_pending() {
        let mut p = RtpPacketizer::new(100, 1, 480, AudioCipher::Plain);
        assert_eq!(p.frames_per_packet(), 480);
        let packets = p.push(&vec![7i16; 960]);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].len(), 12 + 960);
        assert_eq!(&packets[1][4..8], &480u32.to_be_bytes());
        // Clamped to 64..=1024.
        assert_eq!(
            RtpPacketizer::new(100, 1, 1, AudioCipher::Plain).frames_per_packet(),
            64
        );
        assert_eq!(
            RtpPacketizer::new(100, 1, 9_999, AudioCipher::Plain).frames_per_packet(),
            1024
        );
        // More than 8 packets in one push: only the newest 8 packets survive.
        let mut p = RtpPacketizer::new(100, 2, 64, AudioCipher::Plain);
        let flood: Vec<i16> = (0..(64 * 2 * 20)).map(|i| i as i16).collect();
        let packets = p.push(&flood);
        assert_eq!(packets.len(), MAX_PENDING_PACKETS);
        assert_eq!(p.pending_samples(), 0);
        let first = i16::from_be_bytes([packets[0][12], packets[0][13]]);
        assert_eq!(
            first,
            (64 * 2 * 12) as i16,
            "the oldest 12 packets were dropped"
        );
    }

    #[test]
    fn sync_packet_layout() {
        let p = sync_packet(true, 0x0102, 0x0A0B0C0D, 0x1122_3344_5566_7788, 0x0A0B0D6D);
        assert_eq!(p[0], 0x90);
        assert_eq!(p[1], 0xD4);
        assert_eq!(&p[2..4], &[0x01, 0x02]);
        assert_eq!(&p[4..8], &[0x0A, 0x0B, 0x0C, 0x0D]);
        assert_eq!(&p[8..16], &0x1122_3344_5566_7788u64.to_be_bytes());
        assert_eq!(&p[16..20], &[0x0A, 0x0B, 0x0D, 0x6D]);
        assert_eq!(sync_packet(false, 0, 0, 0, 0)[0], 0x80);
    }

    #[test]
    fn pcm_conversion_changes_channels_and_rate() {
        let stereo = AudioFormat::new(48_000, 2);
        let mono = AudioFormat::new(48_000, 1);
        assert_eq!(convert_pcm(&[10, 20, 30, 50], stereo, mono), vec![15, 40]);
        assert_eq!(convert_pcm(&[7, 9], mono, stereo), vec![7, 7, 9, 9]);
        // 24 kHz to 48 kHz doubles the frames and interpolates between them.
        let up = convert_pcm(&[0, 100], AudioFormat::new(24_000, 1), mono);
        assert_eq!(up, vec![0, 50, 100, 100]);
        // 48 kHz to 16 kHz keeps every third frame.
        let down = convert_pcm(&[1, 2, 3, 4, 5, 6], mono, AudioFormat::new(16_000, 1));
        assert_eq!(down, vec![1, 4]);
        assert!(convert_pcm(&[], mono, stereo).is_empty());
        let mut base = vec![i16::MAX, 5, -5];
        mix_into(&mut base, &[10, 10, 10]);
        assert_eq!(base, vec![i16::MAX, 15, 5]);
    }

    #[test]
    fn failed_setup_keeps_the_wish_but_not_the_stream() {
        let mut m = AudioStreamManager::default();
        m.set_wanted(AudioStreamKind::Media, true);
        m.plan(false);
        m.setup_failed();
        assert_eq!(m.current(), None);
        assert!(m.is_wanted(AudioStreamKind::Media));
        assert_eq!(
            m.plan(false),
            vec![AudioAction::Setup(AudioStreamKind::Media)]
        );
    }

    #[test]
    fn a_counter_that_restarts_backwards_resyncs_at_once() {
        let mut rb = ReorderBuffer::new(3, 2);
        assert_eq!(rb.push(5_000, vec![1, 1]), [1, 1]);
        // Late by less than four windows: dropped.
        assert!(rb.push(4_995, vec![9, 9]).is_empty());
        assert_eq!(rb.resyncs(), 0);
        // The car started again from a low number: played from there on.
        assert_eq!(rb.push(7, vec![2, 2]), [2, 2]);
        assert_eq!(rb.push(8, vec![3, 3]), [3, 3]);
        assert_eq!((rb.resyncs(), rb.concealed()), (1, 0));
    }

    #[test]
    fn level_meter_reads_dbfs_and_starts_over() {
        let mut m = LevelMeter::default();
        m.push(&[i16::MIN; 10]);
        assert_eq!(m.take(), (0.0, 0.0));
        assert_eq!(m.take(), (-96.0, -96.0));
        m.push(&[16_384, 0, 0, 0]);
        let (rms, peak) = m.take();
        assert!((peak + 6.02).abs() < 0.01 && (rms + 12.04).abs() < 0.01);
    }
}
