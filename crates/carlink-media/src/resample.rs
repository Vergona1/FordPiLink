//! Streaming PCM resampler with channel remixing.
//!
//! A Blackman-windowed sinc filter of 32 taps, evaluated from a 256-phase table, with
//! the cutoff lowered when decimating so that aliasing stays out of the band. The filter
//! keeps its history between calls, so feeding a signal in chunks gives exactly the same
//! output as feeding it at once. Used for 48 kHz media to 24 kHz speech, 24 kHz speech
//! to 16 kHz or 8 kHz telephony and back.

use carlink_core::media::{AudioFormat, PcmChunk};

use crate::convert::remix;
use crate::error::MediaError;

/// Filter half-length in input samples.
const HALF: usize = 16;
/// Taps per output sample.
const TAPS: usize = 2 * HALF;
/// Fractional-position resolution of the coefficient table.
const PHASES: usize = 256;

/// Streaming resampler from one PCM format to another.
#[derive(Debug)]
pub struct Resampler {
    from: AudioFormat,
    to: AudioFormat,
    /// Input frames consumed per output frame.
    step: f64,
    /// `PHASES` rows of `TAPS` coefficients, each row summing to one.
    table: Vec<f32>,
    /// Per output channel: input history (normalised to -1..1), starting with `HALF`
    /// zeros so the first output sample has a full filter.
    history: Vec<Vec<f32>>,
    /// Position of the next output sample, as an index into `history`.
    pos: f64,
    warned_format: bool,
}

impl Resampler {
    /// Builds a resampler. Both formats must be valid (8..=192 kHz, one or two channels).
    pub fn new(from: AudioFormat, to: AudioFormat) -> Result<Self, MediaError> {
        if !from.is_valid() || !to.is_valid() {
            return Err(MediaError::Config(format!(
                "unsupported PCM format {from:?} -> {to:?}"
            )));
        }
        let ratio = f64::from(to.sample_rate) / f64::from(from.sample_rate);
        let cutoff = ratio.min(1.0) * 0.5 * 0.95;
        let table = if from.sample_rate == to.sample_rate {
            Vec::new()
        } else {
            build_table(cutoff)
        };
        Ok(Self {
            from,
            to,
            step: f64::from(from.sample_rate) / f64::from(to.sample_rate),
            table,
            history: vec![vec![0.0; HALF]; usize::from(to.channels)],
            pos: HALF as f64,
            warned_format: false,
        })
    }

    /// The input format this resampler expects.
    pub const fn input_format(&self) -> AudioFormat {
        self.from
    }

    /// The output format.
    pub const fn output_format(&self) -> AudioFormat {
        self.to
    }

    /// Resamples one block. The block's format must equal [`Resampler::input_format`];
    /// any other block yields silence of the same duration in the output format and is
    /// logged once.
    pub fn process(&mut self, input: &PcmChunk) -> PcmChunk {
        if input.format != self.from {
            if !self.warned_format {
                self.warned_format = true;
                tracing::warn!(
                    expected = ?self.from,
                    got = ?input.format,
                    "resampler received a block in the wrong format; emitting silence"
                );
            }
            let frames = input.frames() as u64 * u64::from(self.to.sample_rate)
                / u64::from(input.format.sample_rate.max(1));
            return PcmChunk::silence(self.to, usize::try_from(frames).unwrap_or(0));
        }
        let mixed = remix(&input.samples, self.from.channels, self.to.channels);
        let out_ch = usize::from(self.to.channels);
        if self.table.is_empty() {
            return PcmChunk::new(self.to, mixed.into_owned());
        }
        let frames = mixed.len() / out_ch;
        for (c, hist) in self.history.iter_mut().enumerate() {
            hist.extend(
                mixed
                    .chunks_exact(out_ch)
                    .take(frames)
                    .map(|frame| f32::from(frame[c]) / 32768.0),
            );
        }
        let mut out = Vec::with_capacity(
            ((frames as f64) * f64::from(self.to.sample_rate) / f64::from(self.from.sample_rate))
                .ceil() as usize
                * out_ch
                + out_ch,
        );
        let len = self.history.first().map_or(0, Vec::len);
        while (self.pos.floor() as usize) + HALF < len {
            let i0 = self.pos.floor() as usize;
            let phase = ((self.pos - i0 as f64) * PHASES as f64) as usize % PHASES;
            let coeffs = &self.table[phase * TAPS..(phase + 1) * TAPS];
            for hist in &self.history {
                let first = i0 + 1 - HALF;
                let acc: f32 = coeffs
                    .iter()
                    .zip(&hist[first..first + TAPS])
                    .map(|(k, s)| k * s)
                    .sum();
                out.push(to_i16(acc));
            }
            self.pos += self.step;
        }
        // Discard history that no future output needs.
        let keep_from = ((self.pos.floor() as usize) + 1).saturating_sub(HALF);
        if keep_from > 0 {
            for hist in &mut self.history {
                hist.drain(..keep_from);
            }
            self.pos -= keep_from as f64;
        }
        PcmChunk::new(self.to, out)
    }
}

fn to_i16(x: f32) -> i16 {
    (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

fn blackman(d: f64) -> f64 {
    let half = HALF as f64;
    if d.abs() >= half {
        return 0.0;
    }
    let x = std::f64::consts::PI * d / half;
    0.42 + 0.5 * x.cos() + 0.08 * (2.0 * x).cos()
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-12 {
        1.0
    } else {
        (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
    }
}

/// Builds the coefficient table. `cutoff` is in cycles per input sample (0..0.5).
fn build_table(cutoff: f64) -> Vec<f32> {
    let mut table = Vec::with_capacity(PHASES * TAPS);
    for phase in 0..PHASES {
        let frac = phase as f64 / PHASES as f64;
        let mut row: Vec<f64> = (0..TAPS)
            .map(|k| {
                // Distance from the fractional output position to input sample k.
                let d = frac + HALF as f64 - 1.0 - k as f64;
                2.0 * cutoff * sinc(2.0 * cutoff * d) * blackman(d)
            })
            .collect();
        let sum: f64 = row.iter().sum();
        if sum.abs() > 1e-12 {
            for c in &mut row {
                *c /= sum;
            }
        }
        table.extend(row.into_iter().map(|c| c as f32));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(format: AudioFormat, freq: f64, frames: usize, amp: f64) -> PcmChunk {
        let rate = f64::from(format.sample_rate);
        let mut samples = Vec::with_capacity(frames * usize::from(format.channels));
        for n in 0..frames {
            let v = (amp * (2.0 * std::f64::consts::PI * freq * n as f64 / rate).sin() * 32767.0)
                as i16;
            for _ in 0..format.channels {
                samples.push(v);
            }
        }
        PcmChunk::new(format, samples)
    }

    fn rms(samples: &[i16]) -> f64 {
        let sum: f64 = samples.iter().map(|s| f64::from(*s).powi(2)).sum();
        (sum / samples.len().max(1) as f64).sqrt() / 32768.0
    }

    #[test]
    fn identity_rate_is_a_copy() {
        let f = AudioFormat::MEDIA;
        let mut r = Resampler::new(f, f).unwrap();
        let input = sine(f, 440.0, 480, 0.5);
        let out = r.process(&input);
        assert_eq!(out.samples, input.samples);
    }

    #[test]
    fn identity_rate_with_channel_change() {
        let mut r =
            Resampler::new(AudioFormat::new(48_000, 2), AudioFormat::new(48_000, 1)).unwrap();
        let out = r.process(&PcmChunk::new(
            AudioFormat::new(48_000, 2),
            vec![100, 300, -50, 50],
        ));
        assert_eq!(out.samples, vec![200, 0]);
    }

    #[test]
    fn dc_passes_through_decimation() {
        let from = AudioFormat::new(48_000, 1);
        let to = AudioFormat::new(24_000, 1);
        let mut r = Resampler::new(from, to).unwrap();
        let dc = PcmChunk::new(from, vec![1000; 4800]);
        let out = r.process(&dc);
        // Skip the start-up transient.
        for s in &out.samples[40..] {
            assert!((i32::from(*s) - 1000).abs() <= 2, "sample {s}");
        }
        assert_eq!(out.format, to);
    }

    #[test]
    fn output_length_tracks_the_ratio() {
        let from = AudioFormat::MEDIA;
        let to = AudioFormat::SPEECH_24K;
        let mut r = Resampler::new(from, to).unwrap();
        let mut total = 0usize;
        for _ in 0..10 {
            total += r.process(&sine(from, 300.0, 480, 0.3)).frames();
        }
        // 4800 input frames become 2400 output frames, within one frame of rounding.
        // The filter looks HALF input frames ahead, so up to 8 output frames are still
        // pending at the end of the stream.
        assert!(total <= 2400 && 2400 - total <= 8, "frames {total}");
    }

    #[test]
    fn in_band_tone_keeps_its_amplitude() {
        let from = AudioFormat::MEDIA;
        let to = AudioFormat::SPEECH_24K;
        let mut r = Resampler::new(from, to).unwrap();
        let mut out = Vec::new();
        for _ in 0..8 {
            out.extend(r.process(&sine(from, 1000.0, 480, 0.5)).samples);
        }
        // Compare the second half, after the filter has settled.
        let tail = &out[out.len() / 2..];
        let level = rms(tail);
        let expected = 0.5 / 2f64.sqrt();
        assert!((level - expected).abs() < 0.02, "rms {level}");
    }

    #[test]
    fn decimation_removes_tones_above_the_new_band() {
        let from = AudioFormat::new(48_000, 1);
        let to = AudioFormat::new(16_000, 1);
        let mut r = Resampler::new(from, to).unwrap();
        let mut out = Vec::new();
        for _ in 0..8 {
            out.extend(r.process(&sine(from, 20_000.0, 480, 0.5)).samples);
        }
        let level = rms(&out[out.len() / 2..]);
        assert!(level < 0.02, "20 kHz alias level {level}");
    }

    #[test]
    fn chunking_does_not_change_the_output() {
        let from = AudioFormat::new(48_000, 2);
        let to = AudioFormat::new(16_000, 1);
        let signal = sine(from, 700.0, 4800, 0.4);
        let mut whole = Resampler::new(from, to).unwrap();
        let expected = whole.process(&signal).samples;

        let mut pieces = Resampler::new(from, to).unwrap();
        let mut got = Vec::new();
        let mut at = 0usize;
        for size in [7usize, 333, 1, 1024, 2000, 1_000_000].iter().cycle() {
            if at >= signal.frames() {
                break;
            }
            let end = (at + size).min(signal.frames());
            let chunk = PcmChunk::new(from, signal.samples[at * 2..end * 2].to_vec());
            got.extend(pieces.process(&chunk).samples);
            at = end;
        }
        assert_eq!(got, expected);
    }

    #[test]
    fn wrong_format_yields_silence_in_output_format() {
        let mut r = Resampler::new(AudioFormat::MEDIA, AudioFormat::SPEECH_24K).unwrap();
        let out = r.process(&PcmChunk::new(AudioFormat::SPEECH_16K, vec![7; 160]));
        assert_eq!(out.format, AudioFormat::SPEECH_24K);
        assert_eq!(out.frames(), 240, "10 ms in, 10 ms out");
        assert!(out.samples.iter().all(|s| *s == 0));

        let mut stereo = Resampler::new(AudioFormat::SPEECH_16K, AudioFormat::MEDIA).unwrap();
        let out = stereo.process(&PcmChunk::new(AudioFormat::MEDIA, vec![7; 960]));
        assert_eq!((out.frames(), out.samples.len()), (480, 960));
    }

    #[test]
    fn invalid_formats_are_refused() {
        assert!(Resampler::new(AudioFormat::new(4_000, 1), AudioFormat::MEDIA).is_err());
        assert!(Resampler::new(AudioFormat::MEDIA, AudioFormat::new(48_000, 6)).is_err());
    }

    #[test]
    fn coefficient_rows_sum_to_one() {
        let t = build_table(0.25);
        for row in t.chunks(TAPS) {
            let sum: f32 = row.iter().sum();
            assert!((sum - 1.0).abs() < 1e-4);
        }
    }
}
