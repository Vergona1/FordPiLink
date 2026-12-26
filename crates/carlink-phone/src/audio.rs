//! Call audio: the bridge between the HFP nodes of the phone and the CarPlay
//! telephony stream, the ringtone generator and the level meter used for the
//! bench acceptance test (both directions carry audio during a call).
//!
//! The bridge runs on channels only. The Linux service connects the channels
//! to PipeWire through `LocalAudio` and to the car through `SpeechAudio`, so
//! the forwarding logic here is tested without either.

use std::f64::consts::TAU;
use std::time::Duration;

use carlink_core::{AudioFormat, PcmChunk, SpeechCloseReason};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};

/// Rate of the HFP side of the bridge. The phone codec is mSBC (16 kHz) or
/// CVSD (8 kHz); PipeWire converts either to this rate, so the bridge does not
/// need to know which codec was negotiated.
pub const HFP_RATE: u32 = 16_000;

/// Length of the ringtone's on and off phases, ms (North American cadence).
pub const RING_ON_MS: u64 = 2_000;
/// See [`RING_ON_MS`].
pub const RING_OFF_MS: u64 = 4_000;

/// Interval between two level reports during a call.
pub const LEVEL_REPORT_INTERVAL: Duration = Duration::from_secs(5);
/// The same right after the call audio began or its link changed: a call that goes wrong
/// often does so then.
const FIRST_REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// How long the reports come that often.
const FIRST_REPORTS: Duration = Duration::from_secs(10);

/// Taps of the anti-alias filter used before decimation.
const LP_TAPS: usize = 15;
/// Cut-off of the anti-alias filter, as a fraction of the output rate.
const LP_CUTOFF: f64 = 0.45;

/// Streaming windowed-sinc low-pass FIR (Hamming window, unity DC gain).
#[derive(Debug, Clone)]
struct LowPass {
    coeffs: [f32; LP_TAPS],
    /// The last `LP_TAPS` input samples, newest first.
    history: [f32; LP_TAPS],
}

impl LowPass {
    /// A filter whose cut-off is `cutoff` cycles per input sample (0 to 0.5).
    fn new(cutoff: f64) -> Self {
        let mut coeffs = [0.0_f32; LP_TAPS];
        let centre = (LP_TAPS - 1) as f64 / 2.0;
        let mut sum = 0.0_f64;
        for (n, c) in coeffs.iter_mut().enumerate() {
            let m = n as f64 - centre;
            let sinc = if m.abs() < 1e-12 {
                2.0 * cutoff
            } else {
                (TAU * cutoff * m).sin() / (std::f64::consts::PI * m)
            };
            let window = 0.54 - 0.46 * (TAU * n as f64 / (LP_TAPS - 1) as f64).cos();
            let v = sinc * window;
            sum += v;
            *c = v as f32;
        }
        for c in &mut coeffs {
            *c = (f64::from(*c) / sum) as f32;
        }
        Self {
            coeffs,
            history: [0.0; LP_TAPS],
        }
    }

    /// Filters one sample.
    fn push(&mut self, sample: f32) -> f32 {
        self.history.copy_within(0..LP_TAPS - 1, 1);
        self.history[0] = sample;
        self.coeffs
            .iter()
            .zip(self.history.iter())
            .map(|(c, h)| c * h)
            .sum()
    }
}

/// Linear-interpolation sample-rate converter for mono 16-bit PCM.
///
/// Stateful: consecutive calls with consecutive blocks produce the same output
/// as one call with the concatenated input (up to the one-sample delay the
/// state keeps). When the rate drops, a low-pass filter runs first so content
/// above the new Nyquist does not fold back into the band. Good enough for
/// speech; the truck tuning may replace it.
#[derive(Debug, Clone)]
pub struct Resampler {
    /// Input samples advanced per output sample (`from / to`).
    step: f64,
    /// Position of the next output sample, relative to `tail[0]`.
    pos: f64,
    /// Input samples still needed by the next output (at most two or three).
    /// Reused between blocks so no allocation happens per block.
    tail: Vec<f32>,
    /// Anti-alias filter, present only when decimating.
    lowpass: Option<LowPass>,
}

impl Resampler {
    /// A converter from `from` Hz to `to` Hz. Rates of zero are treated as one.
    pub fn new(from: u32, to: u32) -> Self {
        let from = from.max(1);
        let to = to.max(1);
        let step = f64::from(from) / f64::from(to);
        let lowpass =
            (step > 1.0).then(|| LowPass::new(LP_CUTOFF * f64::from(to) / f64::from(from)));
        Self {
            step,
            pos: 0.0,
            tail: Vec::new(),
            lowpass,
        }
    }

    /// `true` when input and output rates are the same.
    pub fn is_identity(&self) -> bool {
        (self.step - 1.0).abs() < f64::EPSILON
    }

    /// Converts one block, appending the output to `out`. The output of a
    /// sequence of blocks equals the output of the concatenated input, up to
    /// floating-point rounding of the sub-sample position.
    pub fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        if input.is_empty() {
            return;
        }
        // Reuse the buffer: the samples kept from the last block come first.
        let mut x = std::mem::take(&mut self.tail);
        match self.lowpass.as_mut() {
            Some(lp) => x.extend(input.iter().map(|s| lp.push(f32::from(*s)))),
            None => x.extend(input.iter().map(|s| f32::from(*s))),
        }
        let n = x.len();
        let mut pos = self.pos;
        // An output at `pos` needs x[floor(pos)] and x[floor(pos) + 1].
        while pos < (n - 1) as f64 {
            let idx = pos as usize;
            let frac = (pos - idx as f64) as f32;
            let v = x[idx] * (1.0 - frac) + x[idx + 1] * frac;
            out.push(v.round().clamp(-32_768.0, 32_767.0) as i16);
            pos += self.step;
        }
        // Keep what the next output still needs; drop the rest in place.
        let keep = (pos.floor() as usize).min(n);
        x.drain(..keep);
        self.tail = x;
        self.pos = pos - keep as f64;
    }
}

/// Root-mean-square level of a stream, for the bench log.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LevelMeter {
    sum_squares: f64,
    samples: u64,
    nonzero: u64,
    peak: u16,
    /// Zeros at the end so far, and the most in a row.
    zeros: u64,
    longest_zeros: u64,
}

impl LevelMeter {
    /// Adds samples.
    pub fn add(&mut self, samples: &[i16]) {
        for s in samples {
            let v = f64::from(*s);
            self.sum_squares += v * v;
            if *s == 0 {
                self.zeros += 1;
                self.longest_zeros = self.longest_zeros.max(self.zeros);
            } else {
                self.nonzero += 1;
                self.zeros = 0;
            }
            self.peak = self.peak.max(s.unsigned_abs());
        }
        self.samples += samples.len() as u64;
    }

    /// Level in dBFS since the last reset; `None` when nothing was added.
    pub fn dbfs(&self) -> Option<f64> {
        if self.samples == 0 {
            return None;
        }
        let rms = (self.sum_squares / self.samples as f64).sqrt();
        Some(if rms <= 0.0 {
            f64::NEG_INFINITY
        } else {
            20.0 * (rms / 32_768.0).log10()
        })
    }

    /// What the log says of `rate` samples a second. A link that carries nothing gives
    /// zeros only, a codec that does not agree or a silent far end gives something small
    /// all the time, and a gap shows as a long run of zeros.
    fn describe(&self, rate: u32) -> String {
        if self.samples == 0 {
            return "nothing arrived".to_owned();
        }
        let ms = |samples: u64| samples * 1000 / u64::from(rate.max(1));
        format!(
            "{:.1} dBFS, peak {}, {:.1} % not zero, {} ms of zeros in a row, {} ms in all",
            self.dbfs().unwrap_or(f64::NEG_INFINITY),
            self.peak,
            self.nonzero as f64 * 100.0 / self.samples as f64,
            ms(self.longest_zeros),
            ms(self.samples),
        )
    }

    /// `true` when at least one non-zero sample arrived.
    pub const fn carried_audio(&self) -> bool {
        self.nonzero > 0
    }

    /// Clears the meter.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The two-tone ringtone (440 + 480 Hz, the North American cadence).
#[derive(Debug, Clone)]
pub struct RingTone {
    rate: u32,
    sample: u64,
}

impl RingTone {
    /// A generator at `rate` Hz, starting at the beginning of the cadence.
    pub fn new(rate: u32) -> Self {
        Self {
            rate: rate.max(1),
            sample: 0,
        }
    }

    /// The next `frames` mono frames of the ringtone.
    pub fn next_chunk(&mut self, frames: usize) -> PcmChunk {
        let rate = u64::from(self.rate);
        let on_samples = RING_ON_MS * rate / 1000;
        let cycle = (RING_ON_MS + RING_OFF_MS) * rate / 1000;
        let mut samples = Vec::with_capacity(frames);
        for _ in 0..frames {
            let phase_in_cycle = self.sample % cycle;
            let v = if phase_in_cycle < on_samples {
                let t = self.sample as f64 / f64::from(self.rate);
                let tone = (TAU * 440.0 * t).sin() + (TAU * 480.0 * t).sin();
                // Each tone at 0.3 of full scale, the pair stays below full scale.
                (tone * 0.5 * 0.3 * f64::from(i16::MAX)) as i16
            } else {
                0
            };
            samples.push(v);
            self.sample += 1;
        }
        PcmChunk::new(AudioFormat::new(self.rate, 1), samples)
    }
}

/// Queue depth above which the bridge logs a latency warning, ms.
pub const LATENCY_ALARM_MS: u32 = 150;

/// Everything the bridge loop needs; the service owns the other ends.
pub struct BridgeIo {
    /// Car microphone, at the car's rate.
    pub car_mic: mpsc::Receiver<PcmChunk>,
    /// Speaker towards the car, at the car's rate.
    pub car_speaker: mpsc::Sender<PcmChunk>,
    /// Sample rate of the car stream.
    pub car_rate: u32,
    /// Far-end voice from the phone, at [`HFP_RATE`].
    pub hfp_in: mpsc::Receiver<PcmChunk>,
    /// Microphone towards the phone, at [`HFP_RATE`].
    pub hfp_out: mpsc::Sender<PcmChunk>,
    /// `true` sends silence towards the far end.
    pub muted: watch::Receiver<bool>,
    /// The audio link to the phone; a change of it is a moment to look at the levels.
    pub link: watch::Receiver<bool>,
    /// Set to `true` by the service to stop the bridge.
    pub stop: watch::Receiver<bool>,
    /// The car side's close notification.
    pub closed: watch::Receiver<Option<SpeechCloseReason>>,
    /// Milliseconds of audio queued in the car stream (its playout latency).
    pub queued_ms: Box<dyn Fn() -> u32 + Send>,
}

impl std::fmt::Debug for BridgeIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeIo")
            .field("car_rate", &self.car_rate)
            .finish_non_exhaustive()
    }
}

/// Why the bridge ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeEnd {
    /// Stopped by the service.
    Stopped,
    /// The car closed the stream (or it was preempted).
    CarClosed(Option<SpeechCloseReason>),
    /// The phone's audio nodes went away.
    PhoneEnded,
}

/// The samples of `chunk` as mono. A mono chunk is returned as it is; a chunk
/// with more channels is mixed down into `scratch` by averaging each frame
/// (a trailing partial frame is dropped).
fn mono_samples<'a>(chunk: &'a PcmChunk, scratch: &'a mut Vec<i16>) -> &'a [i16] {
    let channels = usize::from(chunk.format.channels);
    if channels <= 1 {
        return &chunk.samples;
    }
    scratch.clear();
    scratch.extend(chunk.samples.chunks_exact(channels).map(|frame| {
        let sum: i32 = frame.iter().map(|s| i32::from(*s)).sum();
        // The mean of i16 values is an i16 value.
        (sum / channels as i32) as i16
    }));
    scratch
}

/// Forwards call audio in both directions until it ends. Returns the reason.
///
/// Both directions are real time: a full queue drops the chunk (counted and
/// logged at each level report) instead of waiting, so a stalled car stream can
/// never hold up the microphone direction, the stop request or the close.
/// A chunk whose rate differs from the one the resampler was built for rebuilds
/// that resampler, so the conversion ratio always matches the data. The bridge
/// itself is mono: a chunk with more channels is mixed down first (one warning
/// per direction).
pub async fn run_bridge(mut io: BridgeIo) -> BridgeEnd {
    let mut down_from = HFP_RATE;
    let mut up_from = io.car_rate;
    let mut down = Resampler::new(down_from, io.car_rate);
    let mut up = Resampler::new(up_from, HFP_RATE);
    let mut down_meter = LevelMeter::default();
    let mut up_meter = LevelMeter::default();
    let mut dropped_down: u64 = 0;
    let mut dropped_up: u64 = 0;
    let mut down_mix_warned = false;
    let mut up_mix_warned = false;
    let mut mix = Vec::new();
    let began = Instant::now();
    let mut often_until = began + FIRST_REPORTS;
    let mut next_report = began + FIRST_REPORT_INTERVAL;
    let mut link_is_told = true;
    let mut buf = Vec::new();

    let end = loop {
        tokio::select! {
            biased;
            changed = io.stop.changed() => {
                if changed.is_err() || *io.stop.borrow() {
                    break BridgeEnd::Stopped;
                }
            }
            changed = io.closed.changed() => {
                if changed.is_err() || io.closed.borrow().is_some() {
                    break BridgeEnd::CarClosed(*io.closed.borrow());
                }
            }
            changed = io.link.changed(), if link_is_told => {
                if changed.is_err() {
                    link_is_told = false;
                    continue;
                }
                let up = *io.link.borrow();
                tracing::info!(up, "call audio up to a change of the link");
                log_levels(&mut down_meter, &mut up_meter, down_from, &mut dropped_down, &mut dropped_up);
                let now = Instant::now();
                often_until = now + FIRST_REPORTS;
                next_report = now + FIRST_REPORT_INTERVAL;
            }
            // Before the sound, which is always ready again soon.
            () = sleep_until(next_report) => {
                let now = Instant::now();
                let often = now < often_until;
                next_report = now + if often { FIRST_REPORT_INTERVAL } else { LEVEL_REPORT_INTERVAL };
                let queued = (io.queued_ms)();
                if queued > LATENCY_ALARM_MS {
                    tracing::warn!(queued_ms = queued, "car audio queue is above the latency alarm");
                }
                log_levels(&mut down_meter, &mut up_meter, down_from, &mut dropped_down, &mut dropped_up);
            }
            chunk = io.hfp_in.recv() => {
                let Some(chunk) = chunk else { break BridgeEnd::PhoneEnded };
                if chunk.format.sample_rate == 0 { continue; }
                if chunk.format.sample_rate != down_from {
                    tracing::warn!(
                        from = chunk.format.sample_rate,
                        previous = down_from,
                        "far-end audio rate changed; resampler rebuilt"
                    );
                    down_from = chunk.format.sample_rate;
                    down = Resampler::new(down_from, io.car_rate);
                }
                if chunk.format.channels > 1 && !down_mix_warned {
                    down_mix_warned = true;
                    tracing::warn!(
                        channels = chunk.format.channels,
                        "far-end audio is not mono; mixing it down"
                    );
                }
                buf.clear();
                let heard = mono_samples(&chunk, &mut mix);
                // As it came from the phone: converted to another rate, a zero is none.
                down_meter.add(heard);
                down.process(heard, &mut buf);
                if buf.is_empty() { continue; }
                let out = PcmChunk::new(AudioFormat::new(io.car_rate, 1), std::mem::take(&mut buf));
                match io.car_speaker.try_send(out) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => dropped_down += 1,
                    Err(mpsc::error::TrySendError::Closed(_)) => break BridgeEnd::CarClosed(None),
                }
            }
            chunk = io.car_mic.recv() => {
                let Some(chunk) = chunk else { break BridgeEnd::CarClosed(None) };
                if chunk.format.sample_rate == 0 { continue; }
                if chunk.format.sample_rate != up_from {
                    tracing::warn!(
                        from = chunk.format.sample_rate,
                        previous = up_from,
                        "car microphone rate changed; resampler rebuilt"
                    );
                    up_from = chunk.format.sample_rate;
                    up = Resampler::new(up_from, HFP_RATE);
                }
                if chunk.format.channels > 1 && !up_mix_warned {
                    up_mix_warned = true;
                    tracing::warn!(
                        channels = chunk.format.channels,
                        "car microphone audio is not mono; mixing it down"
                    );
                }
                buf.clear();
                up.process(mono_samples(&chunk, &mut mix), &mut buf);
                if *io.muted.borrow() {
                    buf.iter_mut().for_each(|s| *s = 0);
                }
                up_meter.add(&buf);
                if buf.is_empty() { continue; }
                let out = PcmChunk::new(AudioFormat::new(HFP_RATE, 1), std::mem::take(&mut buf));
                // Real time: drop rather than queue behind a stalled phone.
                match io.hfp_out.try_send(out) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => dropped_up += 1,
                    Err(mpsc::error::TrySendError::Closed(_)) => break BridgeEnd::PhoneEnded,
                }
            }
        }
    };
    log_levels(
        &mut down_meter,
        &mut up_meter,
        down_from,
        &mut dropped_down,
        &mut dropped_up,
    );
    end
}

/// Logs the level meters and the chunks dropped in each direction since the
/// last report, then resets the counters.
fn log_levels(
    down: &mut LevelMeter,
    up: &mut LevelMeter,
    far_end_rate: u32,
    dropped_down: &mut u64,
    dropped_up: &mut u64,
) {
    tracing::info!(
        far_end = down.describe(far_end_rate),
        car_mic = up.describe(HFP_RATE),
        "call audio levels"
    );
    if *dropped_down > 0 {
        tracing::warn!(
            dropped_chunks = *dropped_down,
            "car playout was behind; far-end audio dropped"
        );
        *dropped_down = 0;
    }
    if *dropped_up > 0 {
        tracing::warn!(
            dropped_chunks = *dropped_up,
            "the phone link was behind; car microphone audio dropped"
        );
        *dropped_up = 0;
    }
    down.reset();
    up.reset();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f64, frames: usize) -> Vec<i16> {
        (0..frames)
            .map(|i| {
                let t = i as f64 / f64::from(rate);
                ((TAU * freq * t).sin() * 16_000.0) as i16
            })
            .collect()
    }

    #[test]
    fn identity_passes_samples_through_without_delay() {
        let mut r = Resampler::new(8_000, 8_000);
        assert!(r.is_identity());
        let mut out = Vec::new();
        r.process(&[1, 2, 3, 4], &mut out);
        // The last sample waits: the next output needs its right neighbour.
        assert_eq!(out, vec![1, 2, 3]);
        out.clear();
        r.process(&[5, 6], &mut out);
        assert_eq!(out, vec![4, 5]);
    }

    #[test]
    fn blocks_join_seamlessly() {
        let input = sine(16_000, 300.0, 960);
        let mut whole = Vec::new();
        Resampler::new(16_000, 24_000).process(&input, &mut whole);

        let mut parts = Vec::new();
        let mut r = Resampler::new(16_000, 24_000);
        for block in input.chunks(160) {
            r.process(block, &mut parts);
        }
        // Accumulated float positions may round differently by one LSB.
        assert_eq!(parts.len(), whole.len());
        let worst = parts
            .iter()
            .zip(&whole)
            .map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs())
            .max()
            .unwrap_or(0);
        assert!(worst <= 1, "worst difference {worst}");
    }

    #[test]
    fn downsampling_halves_the_length_and_keeps_the_tone() {
        let rate_in = 16_000;
        let input = sine(rate_in, 400.0, 16_000);
        let mut out = Vec::new();
        let mut r = Resampler::new(rate_in, 8_000);
        for block in input.chunks(320) {
            r.process(block, &mut out);
        }
        assert!((out.len() as i64 - 8_000).abs() <= 2, "len {}", out.len());
        // 400 Hz at 8 kHz: about 100 zero crossings per 2000 samples.
        let crossings = out.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
        let per_second = crossings as f64 / (out.len() as f64 / 8_000.0);
        assert!((per_second - 800.0).abs() < 20.0, "{per_second}");
    }

    #[test]
    fn upsampling_doubles_the_length() {
        let input = sine(8_000, 200.0, 800);
        let mut out = Vec::new();
        Resampler::new(8_000, 16_000).process(&input, &mut out);
        assert!((out.len() as i64 - 1_600).abs() <= 2, "len {}", out.len());
    }

    #[test]
    fn empty_input_produces_nothing() {
        let mut out = Vec::new();
        Resampler::new(16_000, 48_000).process(&[], &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn meter_reports_level_and_activity() {
        let mut m = LevelMeter::default();
        assert_eq!(m.dbfs(), None);
        m.add(&[0, 0, 0]);
        assert_eq!(m.dbfs(), Some(f64::NEG_INFINITY));
        assert!(!m.carried_audio());
        m.reset();
        m.add(&[16_384, -16_384]);
        let db = m.dbfs().unwrap();
        assert!((db - (-6.02)).abs() < 0.05, "{db}");
        assert!(m.carried_audio());
    }

    #[test]
    fn silence_a_blip_and_faint_noise_read_differently() {
        let line = |samples: &[i16]| {
            let mut meter = LevelMeter::default();
            for block in samples.chunks(160) {
                meter.add(block);
            }
            meter.describe(16_000)
        };
        assert_eq!(line(&[]), "nothing arrived");
        let mut sound = vec![0; 16_000];
        let zeros = line(&sound);
        assert!(zeros.contains("peak 0, 0.0 % not zero, 1000 ms of zeros"));
        // One blip among zeros, and steady noise of the same level.
        sound[8_000] = 126;
        let blip = line(&sound);
        assert!(blip.contains("peak 126, 0.0 % not zero, 500 ms"), "{blip}");
        let noise: Vec<i16> = (0..16_000)
            .map(|i| if i % 2 == 0 { 1 } else { -1 })
            .collect();
        let noise = line(&noise);
        assert!(noise.contains("peak 1, 100.0 % not zero, 0 ms"), "{noise}");
        let level = |line: &str| line.split(' ').next().map(str::to_owned);
        assert_eq!(level(&blip), level(&noise), "the level alone does not tell");
    }

    #[test]
    fn ringtone_follows_the_cadence() {
        let mut ring = RingTone::new(8_000);
        let on = ring.next_chunk(RING_ON_MS as usize * 8);
        assert!(on.samples.iter().any(|s| *s != 0));
        assert!(on.samples.iter().all(|s| s.unsigned_abs() <= 16_000));
        let off = ring.next_chunk(RING_OFF_MS as usize * 8);
        assert!(off.samples.iter().all(|s| *s == 0));
        // The next cycle starts ringing again.
        let again = ring.next_chunk(8_000);
        assert!(again.samples.iter().any(|s| *s != 0));
        assert_eq!(again.format, AudioFormat::new(8_000, 1));
    }

    #[tokio::test]
    async fn bridge_forwards_both_directions_and_stops() {
        let (car_mic_tx, car_mic_rx) = mpsc::channel(8);
        let (car_spk_tx, mut car_spk_rx) = mpsc::channel(8);
        let (hfp_in_tx, hfp_in_rx) = mpsc::channel(8);
        let (hfp_out_tx, mut hfp_out_rx) = mpsc::channel(8);
        let (_muted_tx, muted) = watch::channel(false);
        let (stop_tx, stop) = watch::channel(false);
        let (_closed_tx, closed) = watch::channel(None);
        let io = BridgeIo {
            car_mic: car_mic_rx,
            car_speaker: car_spk_tx,
            car_rate: 24_000,
            hfp_in: hfp_in_rx,
            hfp_out: hfp_out_tx,
            muted,
            stop,
            closed,
            link: watch::channel(true).1,
            queued_ms: Box::new(|| 0),
        };
        let task = tokio::spawn(run_bridge(io));

        hfp_in_tx
            .send(PcmChunk::new(AudioFormat::SPEECH_16K, vec![1000; 160]))
            .await
            .unwrap();
        let down = car_spk_rx.recv().await.unwrap();
        assert_eq!(down.format, AudioFormat::new(24_000, 1));
        assert!(
            down.frames() > 200 && down.frames() < 245,
            "{}",
            down.frames()
        );

        car_mic_tx
            .send(PcmChunk::new(AudioFormat::new(24_000, 1), vec![500; 240]))
            .await
            .unwrap();
        let up = hfp_out_rx.recv().await.unwrap();
        assert_eq!(up.format, AudioFormat::new(HFP_RATE, 1));
        assert!(up.frames() > 150 && up.frames() < 170);

        stop_tx.send(true).unwrap();
        assert_eq!(task.await.unwrap(), BridgeEnd::Stopped);
    }

    #[tokio::test]
    async fn bridge_mutes_uplink_with_silence() {
        let (car_mic_tx, car_mic_rx) = mpsc::channel(8);
        let (car_spk_tx, _car_spk_rx) = mpsc::channel(8);
        let (_hfp_in_tx, hfp_in_rx) = mpsc::channel::<PcmChunk>(8);
        let (hfp_out_tx, mut hfp_out_rx) = mpsc::channel(8);
        let (muted_tx, muted) = watch::channel(true);
        let (_stop_tx, stop) = watch::channel(false);
        let (_closed_tx, closed) = watch::channel(None);
        let task = tokio::spawn(run_bridge(BridgeIo {
            car_mic: car_mic_rx,
            car_speaker: car_spk_tx,
            car_rate: 16_000,
            hfp_in: hfp_in_rx,
            hfp_out: hfp_out_tx,
            muted,
            stop,
            closed,
            link: watch::channel(true).1,
            queued_ms: Box::new(|| 0),
        }));
        car_mic_tx
            .send(PcmChunk::new(AudioFormat::SPEECH_16K, vec![900; 160]))
            .await
            .unwrap();
        let up = hfp_out_rx.recv().await.unwrap();
        assert!(up.samples.iter().all(|s| *s == 0));
        muted_tx.send(false).unwrap();
        car_mic_tx
            .send(PcmChunk::new(AudioFormat::SPEECH_16K, vec![900; 160]))
            .await
            .unwrap();
        let up = hfp_out_rx.recv().await.unwrap();
        assert!(up.samples.iter().any(|s| *s != 0));
        drop(car_mic_tx);
        assert_eq!(task.await.unwrap(), BridgeEnd::CarClosed(None));
    }

    #[tokio::test]
    async fn bridge_ends_when_the_car_closes_the_stream() {
        let (_car_mic_tx, car_mic_rx) = mpsc::channel::<PcmChunk>(8);
        let (car_spk_tx, _car_spk_rx) = mpsc::channel(8);
        let (_hfp_in_tx, hfp_in_rx) = mpsc::channel::<PcmChunk>(8);
        let (hfp_out_tx, _hfp_out_rx) = mpsc::channel(8);
        let (_muted_tx, muted) = watch::channel(false);
        let (_stop_tx, stop) = watch::channel(false);
        let (closed_tx, closed) = watch::channel(None);
        let task = tokio::spawn(run_bridge(BridgeIo {
            car_mic: car_mic_rx,
            car_speaker: car_spk_tx,
            car_rate: 16_000,
            hfp_in: hfp_in_rx,
            hfp_out: hfp_out_tx,
            muted,
            stop,
            closed,
            link: watch::channel(true).1,
            queued_ms: Box::new(|| 0),
        }));
        closed_tx.send_replace(Some(SpeechCloseReason::Preempted));
        assert_eq!(
            task.await.unwrap(),
            BridgeEnd::CarClosed(Some(SpeechCloseReason::Preempted))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn full_car_queue_never_holds_up_the_bridge() {
        let (_car_mic_tx, car_mic_rx) = mpsc::channel::<PcmChunk>(8);
        // Capacity one and never read: the speaker queue is full from the
        // first chunk on. The receiver stays alive, so it is full, not closed.
        let (car_spk_tx, _car_spk_rx) = mpsc::channel(1);
        let (hfp_in_tx, hfp_in_rx) = mpsc::channel(8);
        let (hfp_out_tx, _hfp_out_rx) = mpsc::channel(8);
        let (_muted_tx, muted) = watch::channel(false);
        let (stop_tx, stop) = watch::channel(false);
        let (_closed_tx, closed) = watch::channel(None);
        let task = tokio::spawn(run_bridge(BridgeIo {
            car_mic: car_mic_rx,
            car_speaker: car_spk_tx,
            car_rate: 16_000,
            hfp_in: hfp_in_rx,
            hfp_out: hfp_out_tx,
            muted,
            stop,
            closed,
            link: watch::channel(true).1,
            queued_ms: Box::new(|| 0),
        }));
        for _ in 0..20 {
            hfp_in_tx
                .send(PcmChunk::new(AudioFormat::SPEECH_16K, vec![1000; 160]))
                .await
                .unwrap();
        }
        stop_tx.send(true).unwrap();
        assert_eq!(task.await.unwrap(), BridgeEnd::Stopped);
    }

    #[tokio::test]
    async fn a_chunk_at_another_rate_rebuilds_the_downlink_resampler() {
        let (_car_mic_tx, car_mic_rx) = mpsc::channel::<PcmChunk>(8);
        let (car_spk_tx, mut car_spk_rx) = mpsc::channel(8);
        let (hfp_in_tx, hfp_in_rx) = mpsc::channel(8);
        let (hfp_out_tx, _hfp_out_rx) = mpsc::channel(8);
        let (_muted_tx, muted) = watch::channel(false);
        let (_stop_tx, stop) = watch::channel(false);
        let (_closed_tx, closed) = watch::channel(None);
        let _task = tokio::spawn(run_bridge(BridgeIo {
            car_mic: car_mic_rx,
            car_speaker: car_spk_tx,
            car_rate: 24_000,
            hfp_in: hfp_in_rx,
            hfp_out: hfp_out_tx,
            muted,
            stop,
            closed,
            link: watch::channel(true).1,
            queued_ms: Box::new(|| 0),
        }));
        // 100 ms at 8 kHz must become about 100 ms at 24 kHz (2400 frames), not
        // the 1600 a stale 16 kHz ratio would give.
        hfp_in_tx
            .send(PcmChunk::new(AudioFormat::new(8_000, 1), vec![1000; 800]))
            .await
            .unwrap();
        let down = car_spk_rx.recv().await.unwrap();
        assert!(
            down.frames() > 2300 && down.frames() < 2420,
            "{}",
            down.frames()
        );
    }

    #[tokio::test]
    async fn stereo_chunks_are_mixed_down_to_mono_in_both_directions() {
        let (car_mic_tx, car_mic_rx) = mpsc::channel(8);
        let (car_spk_tx, mut car_spk_rx) = mpsc::channel(8);
        let (hfp_in_tx, hfp_in_rx) = mpsc::channel(8);
        let (hfp_out_tx, mut hfp_out_rx) = mpsc::channel(8);
        let (_muted_tx, muted) = watch::channel(false);
        let (_stop_tx, stop) = watch::channel(false);
        let (_closed_tx, closed) = watch::channel(None);
        let _task = tokio::spawn(run_bridge(BridgeIo {
            car_mic: car_mic_rx,
            car_speaker: car_spk_tx,
            car_rate: 16_000,
            hfp_in: hfp_in_rx,
            hfp_out: hfp_out_tx,
            muted,
            stop,
            closed,
            link: watch::channel(true).1,
            queued_ms: Box::new(|| 0),
        }));
        // 160 stereo frames: left 1000, right 3000. As mono that is 160 frames
        // of 2000; read as interleaved mono it would be 320 samples of 1000 and
        // 3000 in turn.
        let stereo: Vec<i16> = (0..160).flat_map(|_| [1000_i16, 3000]).collect();
        hfp_in_tx
            .send(PcmChunk::new(AudioFormat::new(16_000, 2), stereo.clone()))
            .await
            .unwrap();
        let down = car_spk_rx.recv().await.unwrap();
        assert_eq!(down.format, AudioFormat::new(16_000, 1));
        assert_eq!(down.samples.len(), 159, "one sample waits in the resampler");
        assert!(down.samples.iter().all(|s| *s == 2000));

        car_mic_tx
            .send(PcmChunk::new(AudioFormat::new(16_000, 2), stereo))
            .await
            .unwrap();
        let up = hfp_out_rx.recv().await.unwrap();
        assert_eq!(up.format, AudioFormat::new(HFP_RATE, 1));
        assert_eq!(up.samples.len(), 159);
        assert!(up.samples.iter().all(|s| *s == 2000));
    }

    #[test]
    fn mixdown_averages_frames_and_leaves_mono_alone() {
        let mut scratch = Vec::new();
        let mono = PcmChunk::new(AudioFormat::new(16_000, 1), vec![1, 2, 3]);
        assert_eq!(mono_samples(&mono, &mut scratch), &[1, 2, 3]);
        let stereo = PcmChunk::new(
            AudioFormat::new(16_000, 2),
            vec![i16::MAX, i16::MAX, i16::MIN, i16::MIN, -100, 100],
        );
        assert_eq!(
            mono_samples(&stereo, &mut scratch),
            &[i16::MAX, i16::MIN, 0]
        );
    }

    #[tokio::test]
    async fn bridge_ends_when_the_phone_stops_taking_microphone_audio() {
        let (car_mic_tx, car_mic_rx) = mpsc::channel(8);
        let (car_spk_tx, _car_spk_rx) = mpsc::channel(8);
        // The far-end direction stays open; only the phone's sink is gone.
        let (_hfp_in_tx, hfp_in_rx) = mpsc::channel::<PcmChunk>(8);
        let (hfp_out_tx, hfp_out_rx) = mpsc::channel(8);
        let (_muted_tx, muted) = watch::channel(false);
        let (_stop_tx, stop) = watch::channel(false);
        let (_closed_tx, closed) = watch::channel(None);
        let task = tokio::spawn(run_bridge(BridgeIo {
            car_mic: car_mic_rx,
            car_speaker: car_spk_tx,
            car_rate: 16_000,
            hfp_in: hfp_in_rx,
            hfp_out: hfp_out_tx,
            muted,
            stop,
            closed,
            link: watch::channel(true).1,
            queued_ms: Box::new(|| 0),
        }));
        drop(hfp_out_rx);
        car_mic_tx
            .send(PcmChunk::new(AudioFormat::SPEECH_16K, vec![900; 160]))
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), BridgeEnd::PhoneEnded);
    }

    #[tokio::test(start_paused = true)]
    async fn full_phone_queue_drops_microphone_audio_without_ending_the_bridge() {
        let (car_mic_tx, car_mic_rx) = mpsc::channel(8);
        let (car_spk_tx, _car_spk_rx) = mpsc::channel(8);
        let (_hfp_in_tx, hfp_in_rx) = mpsc::channel::<PcmChunk>(8);
        // Capacity one and never read: full, not closed.
        let (hfp_out_tx, _hfp_out_rx) = mpsc::channel(1);
        let (_muted_tx, muted) = watch::channel(false);
        let (stop_tx, stop) = watch::channel(false);
        let (_closed_tx, closed) = watch::channel(None);
        let task = tokio::spawn(run_bridge(BridgeIo {
            car_mic: car_mic_rx,
            car_speaker: car_spk_tx,
            car_rate: 16_000,
            hfp_in: hfp_in_rx,
            hfp_out: hfp_out_tx,
            muted,
            stop,
            closed,
            link: watch::channel(true).1,
            queued_ms: Box::new(|| 0),
        }));
        for _ in 0..20 {
            car_mic_tx
                .send(PcmChunk::new(AudioFormat::SPEECH_16K, vec![900; 160]))
                .await
                .unwrap();
        }
        stop_tx.send(true).unwrap();
        assert_eq!(task.await.unwrap(), BridgeEnd::Stopped);
    }

    #[test]
    fn decimation_attenuates_tones_above_the_new_nyquist() {
        // 10 kHz at 24 kHz folds to 6 kHz at 16 kHz if nothing filters it first.
        let input = sine(24_000, 10_000.0, 24_000);
        let mut out = Vec::new();
        Resampler::new(24_000, 16_000).process(&input, &mut out);
        // Skip the filter's start-up transient.
        let settled = &out[200..];
        let mean_square = settled
            .iter()
            .map(|s| f64::from(*s) * f64::from(*s))
            .sum::<f64>()
            / settled.len() as f64;
        let level = mean_square.sqrt();
        // A full-scale 16000 peak sine has an rms of 16000 / sqrt(2).
        let reference = 16_000.0 / std::f64::consts::SQRT_2;
        let db = 20.0 * (level / reference).log10();
        assert!(db <= -20.0, "attenuation only {db:.1} dB");
    }
}
