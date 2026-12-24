//! Client-side end-of-speech detection.
//!
//! The transcription model has no server-side turn detection in push-to-talk
//! mode, so the turn end is found here with an energy detector: speech starts
//! above a start threshold for `min_speech_ms`, and ends after `end_silence_ms`
//! below the end threshold. With `adaptive` set, the thresholds follow a
//! tracked noise floor so road noise does not keep the turn open.
//!
//! Cabin noise that is already above the start threshold when the microphone
//! opens (soft top at highway speed, unknown microphone gain) would otherwise
//! look like speech that never ends. Speech is never steady: its level swings
//! widely from frame to frame. So a level that stays inside a narrow band
//! ([`STEADY_RATIO`]) for `end_silence_ms` (at least [`MIN_STEADY_MS`]) is noise: the turn
//! ends, and the noise floor is seeded with that level.
//!
//! Bumps and rumble lift single frames of a moving car above the end threshold all the time.
//! They do not keep a turn open: the silence only starts again after [`VOICED_AGAIN_MS`] of
//! mostly loud frames.

use carlink_core::config::assistant::VadConfig;

use crate::audio::rms;

/// Something the detector noticed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VadEvent {
    /// Speech began (after `min_speech_ms` above the threshold).
    SpeechStart,
    /// Speech ended after `end_silence_ms` of quiet.
    SpeechEnd {
        /// Length of the detected speech including the leading run, ms.
        speech_ms: u32,
        /// `true` when everything since the start was one steady level: it was background
        /// noise above the start threshold, not a voice.
        noise_only: bool,
    },
}

/// A level whose loudest frame stays under this multiple of its quietest frame is steady
/// noise, not speech.
pub const STEADY_RATIO: f32 = 1.5;

/// A steady level must last at least this long to count as noise, however short
/// `end_silence_ms` is, ms.
pub const MIN_STEADY_MS: u32 = 1_600;

/// Loud frames, less the quiet ones between them, that count as the voice going on, ms.
pub const VOICED_AGAIN_MS: f32 = 80.0;

/// Energy-based voice activity detector for mono `i16` frames.
#[derive(Debug, Clone)]
pub struct EnergyVad {
    cfg: VadConfig,
    sample_rate: u32,
    noise_floor: f32,
    in_speech: bool,
    run_ms: f32,
    silence_ms: f32,
    speech_ms: f32,
    /// How much louder than the end threshold it has been lately, ms.
    loud_ms: f32,
    /// Loud frames that may be bumps, and are not counted as voice yet, ms.
    unsure_ms: f32,
    /// Lowest and highest frame level of the current steady run, and its length.
    band_min: f32,
    band_max: f32,
    band_ms: f32,
    /// Speech time that was not part of the current steady run.
    varied_ms: f32,
    /// Voice heard since the detector was created, and its value when the current speech began.
    voiced_ms: f32,
    voiced_before_ms: f32,
}

impl EnergyVad {
    /// Creates a detector for frames at `sample_rate`.
    pub fn new(cfg: VadConfig, sample_rate: u32) -> Self {
        Self {
            cfg,
            sample_rate: sample_rate.max(1),
            noise_floor: 0.0,
            in_speech: false,
            run_ms: 0.0,
            silence_ms: 0.0,
            speech_ms: 0.0,
            loud_ms: 0.0,
            unsure_ms: 0.0,
            band_min: 0.0,
            band_max: 0.0,
            band_ms: 0.0,
            varied_ms: 0.0,
            voiced_ms: 0.0,
            voiced_before_ms: 0.0,
        }
    }

    /// Total voice heard so far, ms: frames above the end threshold while in speech, without
    /// single bumps. Steady noise is taken out again once it is recognised, so the figure is only final when a
    /// [`VadEvent::SpeechEnd`] has been returned.
    pub fn voiced_ms(&self) -> f32 {
        self.voiced_ms
    }

    /// Forgets the speech in progress. The noise floor and the voice total are kept.
    pub fn reset(&mut self) {
        self.reset_run();
    }

    /// The voice total when the current or last speech began.
    pub fn voiced_before_ms(&self) -> f32 {
        self.voiced_before_ms
    }

    /// `true` while speech is in progress.
    pub fn in_speech(&self) -> bool {
        self.in_speech
    }

    /// Current tracked noise floor (0..1), for logging.
    pub fn noise_floor(&self) -> f32 {
        self.noise_floor
    }

    /// Thresholds in effect for the next frame: `(start, end)`.
    pub fn thresholds(&self) -> (f32, f32) {
        if self.cfg.adaptive {
            let margin = self.cfg.noise_margin.max(1.0);
            let start = self.cfg.start_threshold.max(self.noise_floor * margin);
            let end = self.cfg.end_threshold.max(self.noise_floor * margin * 0.6);
            (start, end.min(start))
        } else {
            (self.cfg.start_threshold, self.cfg.end_threshold)
        }
    }

    /// Feeds one frame of mono samples; returns an event when the state changes.
    pub fn push(&mut self, frame: &[i16]) -> Option<VadEvent> {
        if frame.is_empty() {
            return None;
        }
        let dur_ms = frame.len() as f32 * 1000.0 / self.sample_rate as f32;
        let level = rms(frame);
        let (start, end) = self.thresholds();

        if !self.in_speech && self.cfg.adaptive && level < start {
            // Track the floor only while nobody is speaking.
            self.noise_floor = if self.noise_floor == 0.0 {
                level
            } else {
                self.noise_floor * 0.97 + level * 0.03
            };
        }

        if self.in_speech {
            self.speech_ms += dur_ms;
            let loud = level >= end;
            self.loud_ms = if loud {
                (self.loud_ms + dur_ms).min(VOICED_AGAIN_MS)
            } else {
                (self.loud_ms - dur_ms).max(0.0)
            };
            if loud {
                self.unsure_ms += dur_ms;
            }
            if self.loud_ms >= VOICED_AGAIN_MS {
                self.voiced_ms += std::mem::take(&mut self.unsure_ms);
            } else if self.loud_ms <= 0.0 {
                self.unsure_ms = 0.0;
            }
            if !loud || self.loud_ms < VOICED_AGAIN_MS {
                self.silence_ms += dur_ms;
                if self.silence_ms >= self.cfg.end_silence_ms as f32 {
                    let speech_ms = self.speech_ms as u32;
                    self.reset_run();
                    return Some(VadEvent::SpeechEnd {
                        speech_ms,
                        noise_only: false,
                    });
                }
            } else {
                self.silence_ms = 0.0;
            }
            if self.steady(level, dur_ms) {
                // The level has not moved for a long time: this is the cabin, not a voice.
                let speech_ms = self.speech_ms as u32;
                let noise_only = self.varied_ms < self.cfg.min_speech_ms as f32;
                self.voiced_ms = if noise_only {
                    self.voiced_before_ms
                } else {
                    (self.voiced_ms - self.band_ms).max(self.voiced_before_ms)
                };
                if self.cfg.adaptive {
                    self.noise_floor = (self.band_min + self.band_max) / 2.0;
                }
                self.reset_run();
                return Some(VadEvent::SpeechEnd {
                    speech_ms,
                    noise_only,
                });
            }
            return None;
        }

        if level >= start {
            self.run_ms += dur_ms;
            if self.run_ms >= self.cfg.min_speech_ms as f32 {
                self.in_speech = true;
                self.speech_ms = self.run_ms;
                self.voiced_before_ms = self.voiced_ms;
                self.voiced_ms += self.run_ms;
                self.silence_ms = 0.0;
                self.loud_ms = VOICED_AGAIN_MS;
                self.unsure_ms = 0.0;
                self.run_ms = 0.0;
                self.band_ms = 0.0;
                self.varied_ms = 0.0;
                return Some(VadEvent::SpeechStart);
            }
        } else {
            self.run_ms = 0.0;
        }
        None
    }

    /// Follows the steady run while in speech. Returns `true` once the level has stayed inside
    /// the [`STEADY_RATIO`] band for `end_silence_ms`, and at least [`MIN_STEADY_MS`].
    fn steady(&mut self, level: f32, dur_ms: f32) -> bool {
        let min = self.band_min.min(level);
        let max = self.band_max.max(level);
        if self.band_ms > 0.0 && min > 0.0 && max <= min * STEADY_RATIO {
            self.band_min = min;
            self.band_max = max;
            self.band_ms += dur_ms;
        } else {
            // The level moved: what came before was not one steady run.
            self.varied_ms += self.band_ms;
            self.band_min = level;
            self.band_max = level;
            self.band_ms = dur_ms;
        }
        self.band_ms >= self.cfg.end_silence_ms.max(MIN_STEADY_MS) as f32
    }

    fn reset_run(&mut self) {
        self.in_speech = false;
        self.run_ms = 0.0;
        self.silence_ms = 0.0;
        self.speech_ms = 0.0;
        self.band_ms = 0.0;
        self.varied_ms = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(level: i16, ms: u32, rate: u32) -> Vec<i16> {
        vec![level; (rate * ms / 1000) as usize]
    }

    fn cfg() -> VadConfig {
        VadConfig {
            start_threshold: 0.05,
            end_threshold: 0.02,
            adaptive: false,
            noise_margin: 2.5,
            min_speech_ms: 200,
            end_silence_ms: 800,
            preroll_ms: 300,
        }
    }

    #[test]
    fn bumps_on_the_road_do_not_keep_a_turn_open() {
        let cfg = VadConfig {
            end_silence_ms: 2_000,
            ..VadConfig::default()
        };
        let mut vad = EnergyVad::new(cfg, 24_000);
        for _ in 0..100 {
            vad.push(&frame(450, 10, 24_000));
        }
        let started = (0..60).filter_map(|_| vad.push(&frame(4_000, 10, 24_000)));
        assert_eq!(started.collect::<Vec<_>>(), [VadEvent::SpeechStart]);
        // Every tenth of a second a bump of two frames.
        let ended = (0..260).position(|i| {
            let level = if i % 10 < 2 { 2_500 } else { 450 };
            matches!(
                vad.push(&frame(level, 10, 24_000)),
                Some(VadEvent::SpeechEnd { .. })
            )
        });
        assert!(ended.is_some_and(|i| i < 215), "{ended:?}");
        // They are no voice either: that would make a reply that is held back outdated.
        assert!(vad.voiced_ms() < 650.0, "{}", vad.voiced_ms());
    }

    #[test]
    fn silence_produces_no_events() {
        let mut vad = EnergyVad::new(cfg(), 16_000);
        for _ in 0..100 {
            assert_eq!(vad.push(&frame(10, 20, 16_000)), None);
        }
        assert!(!vad.in_speech());
    }

    #[test]
    fn speech_then_silence_gives_start_and_end() {
        let mut vad = EnergyVad::new(cfg(), 16_000);
        let mut events = Vec::new();
        for _ in 0..25 {
            events.extend(vad.push(&frame(8000, 20, 16_000)));
        }
        for _ in 0..50 {
            events.extend(vad.push(&frame(0, 20, 16_000)));
        }
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0], VadEvent::SpeechStart);
        match events[1] {
            VadEvent::SpeechEnd {
                speech_ms,
                noise_only,
            } => {
                assert!(speech_ms >= 500, "{speech_ms}");
                assert!(!noise_only);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn short_click_is_ignored() {
        let mut vad = EnergyVad::new(cfg(), 16_000);
        let mut events = Vec::new();
        for _ in 0..3 {
            events.extend(vad.push(&frame(8000, 20, 16_000)));
        }
        for _ in 0..100 {
            events.extend(vad.push(&frame(0, 20, 16_000)));
        }
        assert!(events.is_empty());
    }

    #[test]
    fn brief_pause_does_not_end_speech() {
        let mut vad = EnergyVad::new(cfg(), 16_000);
        let mut events = Vec::new();
        for _ in 0..20 {
            events.extend(vad.push(&frame(8000, 20, 16_000)));
        }
        for _ in 0..20 {
            events.extend(vad.push(&frame(0, 20, 16_000)));
        }
        for _ in 0..20 {
            events.extend(vad.push(&frame(8000, 20, 16_000)));
        }
        assert_eq!(events, vec![VadEvent::SpeechStart]);
    }

    #[test]
    fn adaptive_floor_follows_road_noise() {
        let adaptive = VadConfig {
            adaptive: true,
            ..cfg()
        };
        let mut vad = EnergyVad::new(adaptive, 16_000);
        // Steady noise at ~0.03 RMS must not count as speech once the floor has learned it.
        let noise = (0.03 * 32767.0) as i16;
        for _ in 0..500 {
            vad.push(&frame(noise, 20, 16_000));
        }
        assert!(vad.noise_floor() > 0.02, "floor {}", vad.noise_floor());
        let mut events = Vec::new();
        for _ in 0..50 {
            events.extend(vad.push(&frame(noise, 20, 16_000)));
        }
        assert!(events.is_empty(), "{events:?}");
        // A loud voice still starts a turn.
        for _ in 0..20 {
            events.extend(vad.push(&frame(12_000, 20, 16_000)));
        }
        assert_eq!(events, vec![VadEvent::SpeechStart]);
    }

    #[test]
    fn loud_steady_noise_from_the_first_frame_ends_the_turn() {
        // Default thresholds: 0.05 RMS is above the 0.02 start threshold from the first frame.
        for adaptive in [true, false] {
            let cfg = VadConfig {
                adaptive,
                ..VadConfig::default()
            };
            let mut vad = EnergyVad::new(cfg, 16_000);
            let noise = (0.05 * 32767.0) as i16;
            let mut events = Vec::new();
            let mut ended_at_ms = None;
            for i in 0..250u32 {
                if let Some(e) = vad.push(&frame(noise, 20, 16_000)) {
                    events.push(e);
                    if matches!(e, VadEvent::SpeechEnd { .. }) {
                        ended_at_ms = Some((i + 1) * 20);
                        break;
                    }
                }
            }
            assert_eq!(events[0], VadEvent::SpeechStart, "{events:?}");
            assert!(
                matches!(
                    events.get(1),
                    Some(VadEvent::SpeechEnd {
                        noise_only: true,
                        ..
                    })
                ),
                "adaptive {adaptive}: {events:?}"
            );
            let at = ended_at_ms.unwrap();
            assert!(at <= 3_000, "ended after {at} ms");
            if adaptive {
                // The floor was learned, so the same noise no longer starts a turn.
                assert!(vad.noise_floor() > 0.04, "floor {}", vad.noise_floor());
                for _ in 0..100 {
                    assert_eq!(vad.push(&frame(noise, 20, 16_000)), None);
                }
                // A voice well above the noise still does.
                let mut later = Vec::new();
                for _ in 0..20 {
                    later.extend(vad.push(&frame(12_000, 20, 16_000)));
                }
                assert_eq!(later, vec![VadEvent::SpeechStart]);
            }
        }
    }

    #[test]
    fn a_voice_over_steady_noise_ends_as_speech() {
        let cfg = VadConfig {
            adaptive: true,
            ..VadConfig::default()
        };
        let mut vad = EnergyVad::new(cfg, 16_000);
        let noise = (0.05 * 32767.0) as i16;
        let mut events = Vec::new();
        // One second of a voice whose level swings, then the steady cabin noise again.
        for i in 0..50 {
            let level = if i % 2 == 0 { 12_000 } else { 5_000 };
            events.extend(vad.push(&frame(level, 20, 16_000)));
        }
        for _ in 0..120 {
            events.extend(vad.push(&frame(noise, 20, 16_000)));
        }
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(
            matches!(
                events[1],
                VadEvent::SpeechEnd {
                    noise_only: false,
                    ..
                }
            ),
            "{events:?}"
        );
    }

    #[test]
    fn a_varying_level_is_never_called_steady() {
        let mut vad = EnergyVad::new(cfg(), 16_000);
        let mut events = Vec::new();
        for i in 0..500 {
            let level = if i % 3 == 0 { 9_000 } else { 4_000 };
            events.extend(vad.push(&frame(level, 20, 16_000)));
        }
        assert_eq!(events, vec![VadEvent::SpeechStart]);
    }

    #[test]
    fn the_default_waits_two_seconds_of_quiet_before_ending_the_turn() {
        // Quiet cabin, and a cabin whose steady noise is above the end threshold.
        for after in [0, (0.05 * 32767.0) as i16] {
            let mut vad = EnergyVad::new(VadConfig::default(), 16_000);
            for i in 0..50 {
                let level = if i % 2 == 0 { 12_000 } else { 5_000 };
                vad.push(&frame(level, 20, 16_000));
            }
            assert!(vad.in_speech());
            let ended = (1..=200u32).find(|_| vad.push(&frame(after, 20, 16_000)).is_some());
            assert_eq!(ended.map(|n| n * 20), Some(2_000), "level {after}");
        }
    }

    #[test]
    fn the_voice_total_counts_words_but_neither_pauses_nor_steady_noise() {
        let noise = (0.05 * 32767.0) as i16;
        // Noise from the first frame: not a voice at all.
        let mut vad = EnergyVad::new(VadConfig::default(), 16_000);
        while !matches!(
            vad.push(&frame(noise, 20, 16_000)),
            Some(VadEvent::SpeechEnd { .. })
        ) {}
        assert_eq!(vad.voiced_ms(), 0.0);

        let mut vad = EnergyVad::new(VadConfig::default(), 16_000);
        let voice = |vad: &mut EnergyVad| {
            for i in 0..50 {
                let level = if i % 2 == 0 { 12_000 } else { 5_000 };
                vad.push(&frame(level, 20, 16_000));
            }
        };
        voice(&mut vad);
        assert_eq!(vad.voiced_ms(), 1_000.0);
        for _ in 0..50 {
            vad.push(&frame(0, 20, 16_000));
        }
        assert_eq!(vad.voiced_ms(), 1_000.0, "a pause");
        voice(&mut vad);
        assert!(vad.in_speech());
        while vad.push(&frame(noise, 20, 16_000)).is_none() {}
        assert_eq!(vad.voiced_ms(), 2_000.0, "the noise after the words");
        vad.reset();
        voice(&mut vad);
        vad.reset();
        assert!(!vad.in_speech());
        assert_eq!(vad.voiced_ms(), 3_000.0);
    }

    #[test]
    fn empty_frame_is_harmless() {
        let mut vad = EnergyVad::new(cfg(), 24_000);
        assert_eq!(vad.push(&[]), None);
    }
}
