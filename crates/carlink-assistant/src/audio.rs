//! Sample-level helpers: streaming resampler, earcon tones, level metering.
//!
//! Everything works on mono `i16` samples. The car's microphone and speaker
//! run at the rate the car's `/info` grants (16 or 24 kHz); OpenAI works at
//! `assistant.sample_rate`. Speech does not need band-limited resampling, so a
//! streaming linear interpolator is used (no extra dependency, no allocation
//! per chunk beyond the output).

use carlink_core::AudioFormat;

/// Streaming linear-interpolation resampler for mono samples.
///
/// Feed consecutive chunks with [`LinearResampler::process`]; the output is
/// continuous across calls. A rate of zero or equal input and output rates
/// makes it a pass-through.
#[derive(Debug, Clone)]
pub struct LinearResampler {
    step: f64,
    /// Position of the next output sample relative to the start of the next
    /// input chunk; may be in `[-1, 0)` right after a chunk boundary.
    pos: f64,
    /// Last input sample of the previous chunk.
    prev: f32,
}

impl LinearResampler {
    /// Creates a resampler from `from_hz` to `to_hz`.
    pub fn new(from_hz: u32, to_hz: u32) -> Self {
        let step = if from_hz == 0 || to_hz == 0 {
            1.0
        } else {
            f64::from(from_hz) / f64::from(to_hz)
        };
        Self {
            step,
            pos: 0.0,
            prev: 0.0,
        }
    }

    /// `true` when the rates are equal and no work is done.
    pub fn is_passthrough(&self) -> bool {
        (self.step - 1.0).abs() < f64::EPSILON
    }

    /// Appends the resampled version of `input` to `out`.
    pub fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        if input.is_empty() {
            return;
        }
        if self.is_passthrough() {
            out.extend_from_slice(input);
            self.prev = f32::from(input[input.len() - 1]);
            return;
        }
        let n = input.len() as isize;
        let sample = |i: isize| -> f32 {
            if i < 0 {
                self.prev
            } else {
                f32::from(input[i as usize])
            }
        };
        loop {
            let i = self.pos.floor() as isize;
            if i + 1 >= n {
                break;
            }
            let frac = (self.pos - i as f64) as f32;
            let v = sample(i) * (1.0 - frac) + sample(i + 1) * frac;
            out.push(v.round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16);
            self.pos += self.step;
        }
        self.prev = f32::from(input[input.len() - 1]);
        self.pos -= input.len() as f64;
    }

    /// Resamples a whole buffer in one call (for tests and short clips).
    pub fn resample_all(from_hz: u32, to_hz: u32, input: &[i16]) -> Vec<i16> {
        let mut r = Self::new(from_hz, to_hz);
        let mut out =
            Vec::with_capacity(input.len() * to_hz.max(1) as usize / from_hz.max(1) as usize + 1);
        r.process(input, &mut out);
        out
    }
}

/// A sine tone with short fades, mono, at `rate` Hz for `ms` milliseconds.
pub fn tone(rate: u32, freq_hz: f32, ms: u32, amplitude: f32) -> Vec<i16> {
    let n = (u64::from(rate) * u64::from(ms) / 1000) as usize;
    let fade = (n / 10).max(1);
    let amp = amplitude.clamp(0.0, 1.0) * f32::from(i16::MAX);
    (0..n)
        .map(|i| {
            let t = i as f32 / rate.max(1) as f32;
            let env = if i < fade {
                i as f32 / fade as f32
            } else if i + fade > n {
                (n - i) as f32 / fade as f32
            } else {
                1.0
            };
            let v = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp * env;
            v.round() as i16
        })
        .collect()
}

/// The earcons played on the car: listening, error and cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Earcon {
    /// Rising two-tone cue: the assistant is listening.
    Listening,
    /// Low double beep: something failed.
    Error,
    /// Falling tone: the session closed.
    Cancelled,
}

/// Renders an earcon at `format` (mono only).
pub fn earcon(kind: Earcon, format: AudioFormat) -> Vec<i16> {
    let rate = format.sample_rate;
    match kind {
        Earcon::Listening => {
            let mut v = tone(rate, 660.0, 110, 0.25);
            v.extend(tone(rate, 880.0, 150, 0.25));
            v
        }
        Earcon::Error => {
            let mut v = tone(rate, 220.0, 160, 0.3);
            v.extend(vec![0; (rate / 25) as usize]);
            v.extend(tone(rate, 220.0, 160, 0.3));
            v
        }
        Earcon::Cancelled => {
            let mut v = tone(rate, 520.0, 90, 0.2);
            v.extend(tone(rate, 390.0, 120, 0.2));
            v
        }
    }
}

/// RMS level of mono samples, 0.0..=1.0.
pub fn rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples
        .iter()
        .map(|s| {
            let x = f64::from(*s);
            x * x
        })
        .sum();
    ((sum / samples.len() as f64).sqrt() / 32768.0) as f32
}

/// Decodes base64 little-endian PCM16 (the OpenAI wire format). A trailing odd byte is dropped.
pub fn decode_pcm_b64(encoded: &str) -> Option<Vec<i16>> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    Some(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| i16::from_le_bytes([p[0], p[1]]))
            .collect(),
    )
}

/// Encodes samples as base64 little-endian PCM16.
pub fn encode_pcm_b64(samples: &[i16]) -> String {
    use base64::Engine as _;
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_is_exact() {
        let input: Vec<i16> = (0..100).map(|i| i as i16 * 7).collect();
        assert_eq!(LinearResampler::resample_all(24_000, 24_000, &input), input);
    }

    #[test]
    fn downsampling_halves_the_length_across_chunks() {
        let mut r = LinearResampler::new(24_000, 16_000);
        let mut out = Vec::new();
        let input: Vec<i16> = vec![1000; 2400];
        for chunk in input.chunks(480) {
            r.process(chunk, &mut out);
        }
        // 2400 input samples at 24 kHz are 100 ms, which is 1600 samples at 16 kHz.
        assert!((out.len() as i64 - 1600).abs() <= 1, "len {}", out.len());
        assert!(out.iter().all(|s| (*s - 1000).abs() <= 1));
    }

    #[test]
    fn chunked_equals_whole_buffer() {
        let input: Vec<i16> = (0..960).map(|i| ((i * 37) % 2000) as i16 - 1000).collect();
        let whole = LinearResampler::resample_all(16_000, 24_000, &input);
        let mut r = LinearResampler::new(16_000, 24_000);
        let mut chunked = Vec::new();
        for c in input.chunks(37) {
            r.process(c, &mut chunked);
        }
        assert_eq!(whole, chunked);
    }

    #[test]
    fn upsampling_interpolates() {
        let out = LinearResampler::resample_all(8_000, 16_000, &[0, 1000, 2000]);
        assert_eq!(&out[..4], &[0, 500, 1000, 1500]);
    }

    #[test]
    fn zero_rate_does_not_panic() {
        let out = LinearResampler::resample_all(0, 24_000, &[1, 2, 3]);
        assert_eq!(out, vec![1, 2, 3]);
    }

    #[test]
    fn tone_has_length_and_fades() {
        let t = tone(24_000, 440.0, 100, 0.5);
        assert_eq!(t.len(), 2400);
        assert!(t[0].abs() < 50, "fade in starts near zero");
        assert!(t[t.len() - 1].abs() < 50, "fade out ends near zero");
        assert!(rms(&t) > 0.05);
    }

    #[test]
    fn earcons_are_non_empty() {
        for kind in [Earcon::Listening, Earcon::Error, Earcon::Cancelled] {
            let e = earcon(kind, AudioFormat::SPEECH_24K);
            assert!(e.len() > 2000, "{kind:?}");
        }
    }

    #[test]
    fn base64_round_trip() {
        let samples = vec![0, 1, -1, i16::MAX, i16::MIN, 1234];
        let enc = encode_pcm_b64(&samples);
        assert_eq!(decode_pcm_b64(&enc).unwrap(), samples);
        assert!(decode_pcm_b64("***not base64***").is_none());
    }

    #[test]
    fn rms_bounds() {
        assert_eq!(rms(&[]), 0.0);
        assert!((rms(&[i16::MAX; 8]) - 1.0).abs() < 0.001);
    }
}
