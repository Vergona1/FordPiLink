//! How fine the maps are drawn with the map quality "Automatic": as fine as they
//! can be, and less fine only when a map stays below 20 pictures a second.
//!
//! It only thinks: [`crate::sharpness_watch`] tells it once a second what is on the
//! screen, and does what it decides. One step costs the driver a short pause of the
//! map, so it takes minutes before it moves, remembers what it found for each app and
//! each part of the screen, and tries nothing twice that did not help.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use carlink_core::CoreError;
use carlink_core::config::MapQuality;
use carlink_core::nav::NavApp;
use carlink_core::pictures::Pictures;
use serde::{Deserialize, Serialize};

/// Below this the letters of the maps get soft. It is also the least that the
/// configuration allows.
pub const FLOOR: u16 = 60;
/// Scales are multiples of this, per cent.
pub const STEP: u16 = 5;
/// The owner takes a sharp map as long as it does not stay below this.
const GOOD: f64 = 20.0;
/// Below this two steps are taken at once: that is one pause of the map instead of two.
const FAR: f64 = 17.0;
/// A lower scale has to bring so many pictures a second, or it is not worth it.
const GAIN: f64 = 1.0;
/// So many seconds of a moving map make one window ...
const WINDOW: u32 = 30;
/// ... and so many windows a judgement. Single minutes at the same scale differed by
/// 3 pictures a second in the logs, so their middle counts.
const WINDOWS: usize = 4;
/// Before something is given up for good it is watched for twice as long.
const IN_DOUBT: usize = 8;
/// What was seen longer ago says nothing about now.
const OLD: Duration = Duration::from_secs(600);
/// The map has to move for so much of a second.
const MOVING: Duration = Duration::from_millis(700);
/// With so much quick movement in a second its longer gaps are a map that hangs. A map
/// that stands still while the car drives has hardly any. A guess between the two.
const SURELY: Duration = Duration::from_millis(300);
/// Pause after anything that disturbs the picture.
const SETTLE: Duration = Duration::from_secs(10);
/// The Pi slows itself down from 80 degrees on.
const HOT_C: f32 = 79.0;
const HOT_FOR: Duration = Duration::from_secs(60);
/// What a hot Pi draws less, until the next start.
const COOLER: u16 = 10;
/// After so much smooth driving the next start tries one step more.
const SMOOTH_S: u32 = 600;
/// A scale that was too slow may only have met a bad moment. After so many starts, each
/// with that much smooth driving before it, it is tried again; after each failure of such
/// a try twice as many, up to eight times.
const AGAIN: u8 = 5;

/// What has a scale of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    /// The app.
    pub app: NavApp,
    /// The wide part of the screen.
    pub wide: bool,
}

const fn name(app: NavApp) -> &'static str {
    match app {
        NavApp::Waze => "waze",
        NavApp::GoogleMaps => "google_maps",
    }
}

impl Key {
    /// For the file and the log.
    pub fn name(self) -> String {
        let part = if self.wide { "wide" } else { "usual" };
        format!("{} {part}", name(self.app))
    }
}

/// Where a lower scale came from, to see whether it helped.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Test {
    from: u16,
    fps: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Found {
    /// The scale, per cent; 0 before anything was found.
    scale: u16,
    test: Option<Test>,
    /// A lower scale did not help.
    stuck: bool,
    /// A higher one is tried since the start; this one was good.
    trial_from: Option<u16>,
    /// This one was not smooth: the next starts do not go up to it, see [`AGAIN`].
    too_high: Option<u16>,
    /// Starts that could have.
    waited: u8,
    /// Tries that failed.
    failed: u8,
    /// Smooth driving with this scale, up to [`SMOOTH_S`].
    smooth_s: u32,
}

/// What is kept from drive to drive. No places and no times.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    /// The highest clock of the processor with which it was found.
    cpu_khz: Option<u32>,
    found: BTreeMap<String, Found>,
    /// Apps that lost their route when their scale changed.
    loses_route: BTreeSet<String>,
}

impl Memory {
    /// Reads the file. One that is missing or damaged is an empty one.
    pub fn load(file: &Path) -> Self {
        let text = std::fs::read(file).unwrap_or_default();
        serde_json::from_slice(&text).unwrap_or_default()
    }

    /// Writes the file.
    pub fn store(&self, file: &Path) -> Result<(), CoreError> {
        let text = serde_json::to_vec(self).map_err(|e| CoreError::Invalid(e.to_string()))?;
        carlink_core::fsutil::write_atomic(file, &text)
    }
}

/// One second.
#[derive(Debug, Clone, Copy, Default)]
pub struct Look {
    /// The map in front, `None` for anything else.
    pub key: Option<Key>,
    /// The scale with which Android draws.
    pub scale: Option<u16>,
    /// No app opens, no size changes, no call and no assistant, the car shows us.
    pub calm: bool,
    /// The car moves, and so should the map.
    pub driving: bool,
    /// Temperature of the processor.
    pub temperature_c: Option<f32>,
    /// The highest clock it is allowed.
    pub cpu_khz: Option<u32>,
    /// What the car got.
    pub pictures: Pictures,
}

/// Why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// 20 pictures a second or more.
    Smooth,
    /// Not smooth: less fine.
    TooSlow,
    /// Less fine did not help: back.
    NoGain,
    /// Not smooth, and a lower scale is known not to help.
    LowerDoesNotHelp,
    /// Not smooth at the lowest scale.
    Lowest,
    /// The step that was tried since the start is not smooth: back.
    TrialFailed,
    /// The Pi is too hot.
    Hot,
}

impl Why {
    /// For the log.
    pub const fn text(self) -> &'static str {
        match self {
            Self::Smooth => "smooth",
            Self::TooSlow => "too slow, less fine",
            Self::NoGain => "less fine did not help, back",
            Self::LowerDoesNotHelp => "too slow, less fine does not help",
            Self::Lowest => "too slow at the lowest scale",
            Self::TrialFailed => "one step finer is too slow, back",
            Self::Hot => "too hot, less fine until the next start",
        }
    }
}

/// One judgement, also when nothing changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    /// For what.
    pub key: Key,
    /// The scale so far.
    pub from: u16,
    /// The scale from now on.
    pub to: u16,
    /// Why.
    pub why: Why,
    /// Pictures a second, `None` when they did not count.
    pub fps: Option<f64>,
    /// Those of the scale before it.
    pub fps_before: Option<f64>,
    /// Seconds of movement that were judged.
    pub seconds: u32,
    /// Pictures that the encoder was too slow for.
    pub replaced: u32,
}

#[derive(Debug, Clone, Copy)]
struct Window {
    fps: f64,
    replaced: u32,
    at: Instant,
}

/// The controller.
#[derive(Debug)]
pub struct Sharpness {
    memory: Memory,
    /// Where it begins, and the finest: the usual and the wide part.
    start: (u16, u16),
    top: (u16, u16),
    changed: bool,
    key: Option<Key>,
    settled_at: Option<Instant>,
    now: (u32, Pictures),
    windows: Vec<Window>,
    hot_since: Option<Instant>,
    /// What a hot Pi draws less.
    cooler: u16,
}

impl Sharpness {
    /// `usual` and `wide` are the scales of the configuration. Call it once for each
    /// start: a step finer is tried only here, before a map is open.
    pub fn new(memory: Memory, usual: u16, wide: u16) -> Self {
        let mut this = Self {
            memory,
            start: MapQuality::Automatic.scales(usual, wide),
            top: MapQuality::Sharp.scales(usual, wide),
            changed: false,
            key: None,
            settled_at: None,
            now: Default::default(),
            windows: Vec::new(),
            hot_since: None,
            cooler: 0,
        };
        for app in [NavApp::Waze, NavApp::GoogleMaps] {
            for wide in [false, true] {
                this.try_finer(Key { app, wide });
            }
        }
        this
    }

    fn top(&self, key: Key) -> u16 {
        if key.wide { self.top.1 } else { self.top.0 }
    }

    fn found(&self, key: Key) -> Found {
        let mut found = self.memory.found.get(&key.name()).cloned();
        let found = found.get_or_insert_default();
        if found.scale == 0 {
            found.scale = if key.wide { self.start.1 } else { self.start.0 };
        }
        found.scale = found.scale.clamp(FLOOR, self.top(key).max(FLOOR));
        found.clone()
    }

    fn keep(&mut self, key: Key, found: Found) {
        self.memory.found.insert(key.name(), found);
        self.changed = true;
    }

    fn try_finer(&mut self, key: Key) {
        let mut found = self.found(key);
        let next = found.scale + STEP;
        let busy = found.test.is_some() || found.trial_from.is_some();
        if busy || next > self.top(key) || found.smooth_s < SMOOTH_S {
            return;
        }
        if found.too_high.is_some_and(|high| next >= high) {
            (found.waited, found.smooth_s) = (found.waited + 1, 0);
            if found.waited < AGAIN << found.failed.min(3) {
                self.keep(key, found);
                return;
            }
            found.too_high = None;
        }
        found.waited = 0;
        found.trial_from = Some(found.scale);
        (found.scale, found.smooth_s) = (next, 0);
        self.keep(key, found);
    }

    /// The scale that this map should have.
    pub fn wanted(&self, key: Key) -> u16 {
        let scale = self.found(key).scale;
        scale.saturating_sub(self.cooler).max(FLOOR)
    }

    /// The owner chose "Automatic" again: it begins anew.
    pub fn forget(&mut self) {
        self.memory.found.clear();
        self.windows.clear();
        self.now = Default::default();
        (self.cooler, self.hot_since, self.changed) = (0, None, true);
    }

    /// This app has lost its route when its scale changed.
    pub fn note_lost_route(&mut self, app: NavApp) {
        self.changed |= self.memory.loses_route.insert(name(app).to_owned());
    }

    /// Whether it is known to lose its route.
    pub fn loses_route(&self, app: NavApp) -> bool {
        self.memory.loses_route.contains(name(app))
    }

    /// What has to be stored, once for each change.
    pub fn take_changes(&mut self) -> Option<Memory> {
        std::mem::take(&mut self.changed).then(|| self.memory.clone())
    }

    /// Something else is on the screen, or it changes.
    pub fn disturbed(&mut self, now: Instant) {
        self.settled_at = Some(now + SETTLE);
        self.now = Default::default();
    }

    /// Takes in one second.
    pub fn tick(&mut self, now: Instant, look: &Look) -> Option<Decision> {
        self.note_clock(look.cpu_khz);
        let hot = look.temperature_c.is_some_and(|t| t >= HOT_C);
        self.hot_since = hot.then(|| self.hot_since.unwrap_or(now));
        let Some(key) = look.key else {
            self.disturbed(now);
            return None;
        };
        if self.key != Some(key) {
            self.key = Some(key);
            self.windows.clear();
            self.disturbed(now);
        }
        let wanted = self.wanted(key);
        if !look.calm || look.scale != Some(wanted) {
            self.disturbed(now);
            return None;
        }
        // After that nothing is learned: the scale is not the one that was found.
        if self.cooler > 0 {
            return None;
        }
        if let Some(since) = self.hot_since {
            self.disturbed(now);
            let long = now.saturating_duration_since(since) >= HOT_FOR;
            return (long && wanted > FLOOR).then(|| self.cool_down(key, wanted));
        }
        let settled = self.settled_at.is_none_or(|at| now >= at);
        let mut pictures = look.pictures;
        if pictures.moving >= SURELY {
            pictures = pictures.with_hanging();
        }
        if !settled || !look.driving || pictures.moving < MOVING {
            return None;
        }
        self.now.0 += 1;
        self.now.1.add(pictures);
        if self.now.0 < WINDOW {
            return None;
        }
        let (_, seen) = std::mem::take(&mut self.now);
        self.windows
            .retain(|w| now.saturating_duration_since(w.at) < OLD);
        self.windows.push(Window {
            fps: seen.fps(),
            replaced: seen.replaced,
            at: now,
        });
        self.judge(key)
    }

    /// Another limit of the clock makes everything that was found doubtful.
    fn note_clock(&mut self, khz: Option<u32>) {
        if khz.is_none() || khz == self.memory.cpu_khz {
            return;
        }
        if self.memory.cpu_khz.is_some() {
            for found in self.memory.found.values_mut() {
                (found.stuck, found.too_high, found.test) = (false, None, None);
                (found.waited, found.failed) = (0, 0);
            }
            self.windows.clear();
        }
        self.memory.cpu_khz = khz;
        self.changed = true;
    }

    fn cool_down(&mut self, key: Key, from: u16) -> Decision {
        self.cooler = COOLER;
        Decision {
            key,
            from,
            to: self.wanted(key),
            why: Why::Hot,
            fps: None,
            fps_before: None,
            seconds: 0,
            replaced: 0,
        }
    }

    fn judge(&mut self, key: Key) -> Option<Decision> {
        let count = self.windows.len();
        if count < WINDOWS {
            return None;
        }
        let fps = middle(self.windows.iter().map(|w| w.fps).collect());
        let mut found = self.found(key);
        let (from, before) = (found.scale, found.test);
        let smooth = fps >= GOOD;
        let helped = before.is_none_or(|t| fps - t.fps >= GAIN);
        let gives_up = !helped || (!smooth && found.trial_from.is_some());
        if gives_up && count < IN_DOUBT {
            return None;
        }
        let why = if smooth && helped {
            if found.trial_from.is_some() {
                found.failed = 0;
            }
            (found.test, found.trial_from) = (None, None);
            let seconds = u32::try_from(count).unwrap_or(0) * WINDOW;
            // No more: each change is written to the card.
            found.smooth_s = found.smooth_s.saturating_add(seconds).min(SMOOTH_S);
            Why::Smooth
        } else if let Some(good) = found.trial_from.take() {
            found.too_high = Some(found.scale);
            found.failed = found.failed.saturating_add(1);
            found.scale = good;
            Why::TrialFailed
        } else if let Some(test) = found.test.take_if(|_| !helped) {
            (found.scale, found.stuck) = (test.from, true);
            Why::NoGain
        } else {
            found.test = None;
            if found.stuck {
                Why::LowerDoesNotHelp
            } else if found.scale <= FLOOR {
                Why::Lowest
            } else {
                let step = if fps < FAR { 2 * STEP } else { STEP };
                found.too_high = Some(found.scale);
                found.test = Some(Test {
                    from: found.scale,
                    fps,
                });
                found.scale = found.scale.saturating_sub(step).max(FLOOR);
                Why::TooSlow
            }
        };
        if from != found.scale {
            found.smooth_s = 0;
        }
        let to = found.scale;
        if self.memory.found.get(&key.name()) != Some(&found) {
            self.keep(key, found);
        }
        let replaced = self.windows.iter().map(|w| w.replaced).sum();
        self.windows.clear();
        Some(Decision {
            key,
            from,
            to,
            why,
            fps: Some(fps),
            fps_before: before.map(|t| t.fps),
            seconds: u32::try_from(count).unwrap_or(0) * WINDOW,
            replaced,
        })
    }
}

/// The median: one window with a tunnel or a stop does not count.
fn middle(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let half = values.len() / 2;
    match values.len() {
        0 => 0.0,
        n if n % 2 == 1 => values[half],
        _ => f64::midpoint(values[half - 1], values[half]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAZE: Key = Key {
        app: NavApp::Waze,
        wide: true,
    };

    /// A drive with a map that reaches `fps(scale)`. Android always takes the scale that
    /// is wanted.
    struct Drive {
        sharp: Sharpness,
        now: Instant,
        look: Look,
    }

    impl Drive {
        fn new(memory: Memory) -> Self {
            Self {
                sharp: Sharpness::new(memory, 80, 70),
                now: Instant::now(),
                look: Look {
                    key: Some(WAZE),
                    calm: true,
                    driving: true,
                    temperature_c: Some(60.0),
                    cpu_khz: Some(2_400_000),
                    ..Look::default()
                },
            }
        }

        fn at(scale: u16) -> Self {
            let mut memory = Memory::default();
            let found = Found {
                scale,
                ..Found::default()
            };
            memory.found.insert(WAZE.name(), found);
            Self::new(memory)
        }

        fn run(&mut self, seconds: u32, fps: impl Fn(u16) -> u32) -> Vec<(u16, Why)> {
            let mut said = Vec::new();
            for _ in 0..seconds {
                self.now += Duration::from_secs(1);
                let scale = self.sharp.wanted(self.look.key.unwrap_or(WAZE));
                self.look.scale = Some(scale);
                self.look.pictures = Pictures {
                    moving: Duration::from_secs(1),
                    drawn: fps(scale),
                    ..Pictures::default()
                };
                if let Some(d) = self.sharp.tick(self.now, &self.look) {
                    said.push((d.to, d.why));
                }
            }
            said
        }

        /// The Pi is switched off and on.
        fn next(mut self) -> Self {
            let memory = self.sharp.take_changes();
            let memory = memory.unwrap_or_else(|| self.sharp.memory.clone());
            let text = serde_json::to_vec(&memory).unwrap();
            Self::new(serde_json::from_slice(&text).unwrap())
        }

        fn wanted(&self) -> u16 {
            self.sharp.wanted(WAZE)
        }
    }

    #[test]
    fn it_begins_with_the_finest_and_stays_there_from_20_pictures_on() {
        for fps in [20, 24, 30] {
            let mut drive = Drive::new(Memory::default());
            assert_eq!(drive.wanted(), 75);
            let usual = Key {
                wide: false,
                ..WAZE
            };
            assert_eq!(drive.sharp.wanted(usual), 90);
            let said = drive.run(140, |_| fps);
            assert_eq!(said, [(75, Why::Smooth)]);
        }
        let mut drive = Drive::new(Memory::default());
        assert_eq!(drive.run(140, |_| 19), [(70, Why::TooSlow)]);
    }

    #[test]
    fn it_goes_down_until_the_map_is_smooth() {
        let mut drive = Drive::at(75);
        // A little too slow: one step. Far too slow: two.
        let said = drive.run(600, |scale| match scale {
            75 => 15,
            65 => 18,
            _ => 30,
        });
        assert_eq!(said[0], (65, Why::TooSlow));
        assert_eq!(said[1], (60, Why::TooSlow));
        assert!(said[2..].iter().all(|s| *s == (60, Why::Smooth)));
        assert!(said.len() > 2);
        // The next drive begins there.
        assert_eq!(drive.next().wanted(), 60);
    }

    #[test]
    fn it_never_goes_below_the_lowest_scale() {
        let mut drive = Drive::at(70);
        // Each step helps a little, and it is never enough.
        let said = drive.run(3_000, |scale| 10 + (100 - u32::from(scale)) / 5);
        assert_eq!(drive.wanted(), FLOOR);
        assert_eq!(said.last(), Some(&(FLOOR, Why::Lowest)));
    }

    #[test]
    fn a_map_that_gains_nothing_gets_its_sharpness_back_for_good() {
        let mut drive = Drive::at(70);
        let said = drive.run(1_200, |_| 14);
        assert_eq!(said[..2], [(60, Why::TooSlow), (70, Why::NoGain)]);
        assert!(said[2..].iter().all(|s| *s == (70, Why::LowerDoesNotHelp)));
        // Not in the next drives either.
        for _ in 0..5 {
            drive = drive.next();
            let said = drive.run(600, |_| 14);
            assert!(said.iter().all(|s| *s == (70, Why::LowerDoesNotHelp)));
        }
        // The last step that helped is the one it goes back to.
        let mut drive = Drive::at(75);
        drive.run(1_500, |scale| if scale == 75 { 10 } else { 15 });
        assert_eq!(drive.wanted(), 65);
    }

    #[test]
    fn it_watches_longer_before_it_gives_up() {
        let mut drive = Drive::at(70);
        drive.run(130, |_| 14);
        assert_eq!(drive.wanted(), 60);
        // The first two minutes were bad ones.
        assert!(drive.run(135, |_| 14).is_empty());
        let said = drive.run(150, |_| 30);
        // The middle of both is a gain, so it stays, and there is nothing lower.
        assert_eq!(said, [(60, Why::Lowest)]);
    }

    #[test]
    fn a_test_goes_on_in_the_next_drive() {
        let mut drive = Drive::at(70);
        drive.run(135, |_| 14);
        assert_eq!(drive.wanted(), 60);
        let mut drive = drive.next();
        assert_eq!(drive.wanted(), 60);
        assert_eq!(drive.run(260, |_| 14), [(70, Why::NoGain)]);
    }

    #[test]
    fn it_tries_a_finer_map_only_at_a_start_and_once() {
        let smooth_below_80 = |scale| if scale < 80 { 30 } else { 16 };
        let mut drive = Drive::at(70);
        // However long it is smooth, nothing changes during a drive.
        drive.run(3_000, smooth_below_80);
        assert_eq!(drive.wanted(), 70);
        // 75 is the finest for the wide part.
        drive = drive.next();
        assert_eq!(drive.wanted(), 75);
        drive.run(3_000, smooth_below_80);
        drive = drive.next();
        assert_eq!(drive.wanted(), 75);

        // The other part goes to 80, which is too slow.
        let usual = Key {
            wide: false,
            ..WAZE
        };
        let mut memory = Memory::default();
        let found = Found {
            scale: 75,
            smooth_s: SMOOTH_S,
            ..Found::default()
        };
        memory.found.insert(usual.name(), found);
        let mut drive = Drive::new(memory);
        drive.look.key = Some(usual);
        assert_eq!(drive.sharp.wanted(usual), 80);
        let said = drive.run(400, smooth_below_80);
        assert_eq!(said[0], (75, Why::TrialFailed));
        for _ in 0..4 {
            drive.run(1_000, smooth_below_80);
            drive = drive.next();
            drive.look.key = Some(usual);
            assert_eq!(drive.sharp.wanted(usual), 75, "not soon again");
        }
    }

    #[test]
    fn a_scale_that_was_too_slow_is_not_tried_again_at_a_start() {
        let map = |scale| if scale < 75 { 30 } else { 15 };
        let mut drive = Drive::at(75);
        drive.run(2_000, map);
        assert_eq!(drive.wanted(), 65);
        // The one that was skipped is tried, the one that failed is not.
        for _ in 0..4 {
            drive = drive.next();
            assert_eq!(drive.wanted(), 70);
            let said = drive.run(2_000, map);
            assert!(said.iter().all(|s| *s == (70, Why::Smooth)));
        }
    }

    #[test]
    fn a_bad_moment_does_not_make_a_map_less_sharp_for_good() {
        let mut drive = Drive::at(75);
        // Something else kept the Pi busy for two minutes.
        drive.run(130, |_| 18);
        assert_eq!(drive.wanted(), 70);
        let mut starts = 0;
        while drive.wanted() == 70 {
            drive.run(1_000, |_| 30);
            drive = drive.next();
            starts += 1;
            assert!(starts <= 10, "it is never tried again");
        }
        assert_eq!((drive.wanted(), starts), (75, u32::from(AGAIN)));
        // It is too slow after all: the next try comes later.
        let map = |scale| if scale < 75 { 30 } else { 18 };
        drive.run(1_000, map);
        assert_eq!(drive.wanted(), 70);
        for _ in 1..2 * AGAIN {
            drive.run(1_000, map);
            drive = drive.next();
            assert_eq!(drive.wanted(), 70);
        }
        drive.run(1_000, map);
        assert_eq!(drive.next().wanted(), 75);
    }

    #[test]
    fn a_step_that_brings_next_to_nothing_is_taken_back_also_above_20() {
        let mut drive = Drive::at(75);
        let said = drive.run(600, |scale| if scale == 75 { 19 } else { 20 });
        assert!(said.iter().any(|s| *s == (70, Why::Smooth)), "{said:?}");
        // The same drive with parts of pictures: 19.9 and 20.1.
        let mut drive = Drive::at(75);
        let mut said = Vec::new();
        for n in 0..600 {
            let fps = |scale| match scale {
                75 if n % 10 == 0 => 19,
                70 if n % 10 == 0 => 21,
                _ => 20,
            };
            said.extend(drive.run(1, fps));
        }
        assert_eq!(said[..2], [(70, Why::TooSlow), (75, Why::NoGain)]);
    }

    #[test]
    fn a_smooth_drive_does_not_keep_the_card_busy() {
        let mut drive = Drive::at(75);
        let mut stored = 0;
        for _ in 0..3_600 {
            drive.run(1, |_| 30);
            stored += u32::from(drive.sharp.take_changes().is_some());
        }
        assert!(stored <= 6, "{stored}");
    }

    /// Pictures with these gaps in turn, looked at once a second.
    fn with_gaps(gaps_ms: &[u64]) -> Vec<(u16, Why)> {
        let mut drive = Drive::at(75);
        let meter = carlink_core::pictures::PictureMeter::default();
        let (start, mut at) = (drive.now, drive.now);
        let mut gaps = gaps_ms.iter().cycle();
        let mut said = Vec::new();
        for second in 1..=600 {
            let until = start + Duration::from_secs(second);
            while at < until {
                meter.drawn(at);
                at += Duration::from_millis(*gaps.next().unwrap());
            }
            drive.look.scale = Some(drive.wanted());
            drive.look.pictures = meter.take();
            let done = drive.sharp.tick(until, &drive.look);
            said.extend(done.map(|d| (d.to, d.why)));
        }
        said
    }

    #[test]
    fn a_map_that_hangs_is_too_slow_and_one_that_stands_still_is_not() {
        let mut hangs = [33; 10].to_vec();
        hangs.push(300);
        for gaps in [&hangs[..], &[200, 230], &[60, 60, 60, 60, 500]] {
            let said = with_gaps(gaps);
            assert_eq!(said.first().map(|s| s.1), Some(Why::TooSlow), "{gaps:?}");
        }
        // Its position moves every 250 ms, and now and then something else does.
        for gaps in [&[250][..], &[300], &[250, 250, 250, 210], &[33, 33, 934]] {
            assert!(with_gaps(gaps).is_empty(), "{gaps:?}");
        }
        assert!(with_gaps(&[40]).iter().all(|s| s.1 == Why::Smooth));
    }

    #[test]
    fn short_smooth_drives_add_up() {
        let mut drive = Drive::at(70);
        for _ in 0..4 {
            drive.run(140, |_| 30);
            drive = drive.next();
            assert_eq!(drive.wanted(), 70);
        }
        drive.run(140, |_| 30);
        assert_eq!(drive.next().wanted(), 75);
    }

    #[test]
    fn only_a_moving_map_in_a_moving_car_is_judged() {
        let slow = |_| 5;
        let mut drive = Drive::at(70);
        drive.look.driving = false;
        assert!(drive.run(1_000, slow).is_empty());
        drive.look.driving = true;
        drive.look.calm = false;
        assert!(drive.run(1_000, slow).is_empty());
        drive.look.calm = true;
        drive.look.key = None;
        assert!(drive.run(1_000, slow).is_empty());
        // A map that stands still has no movement at all.
        drive.look = Look {
            key: Some(WAZE),
            scale: Some(70),
            calm: true,
            driving: true,
            ..Look::default()
        };
        for _ in 0..1_000 {
            drive.now += Duration::from_secs(1);
            assert_eq!(drive.sharp.tick(drive.now, &drive.look), None);
        }
        assert_eq!(drive.wanted(), 70);
        // Android still has another scale.
        drive.look.scale = Some(80);
        drive.look.pictures = Pictures {
            moving: Duration::from_secs(1),
            drawn: 5,
            ..Pictures::default()
        };
        for _ in 0..1_000 {
            drive.now += Duration::from_secs(1);
            assert_eq!(drive.sharp.tick(drive.now, &drive.look), None);
        }
    }

    #[test]
    fn old_and_disturbed_windows_do_not_count() {
        let mut drive = Drive::at(70);
        assert!(drive.run(100, |_| 10).is_empty());
        // A quarter of an hour at a car park.
        drive.look.driving = false;
        drive.run(900, |_| 10);
        drive.look.driving = true;
        assert_eq!(drive.run(125, |_| 30), [(70, Why::Smooth)]);
        // One bad window among good ones.
        let mut drive = Drive::at(70);
        drive.run(40, |_| 12);
        assert_eq!(drive.run(90, |_| 30), [(70, Why::Smooth)]);
    }

    #[test]
    fn pictures_that_the_car_did_not_get_count_as_missing() {
        let mut drive = Drive::at(70);
        drive.look.scale = Some(70);
        drive.look.pictures = Pictures {
            moving: Duration::from_secs(1),
            drawn: 30,
            replaced: 15,
            ..Pictures::default()
        };
        let mut said = None;
        while said.is_none() {
            drive.now += Duration::from_secs(1);
            said = drive.sharp.tick(drive.now, &drive.look);
        }
        let said = said.unwrap();
        assert_eq!((said.from, said.to, said.why), (70, 60, Why::TooSlow));
        assert_eq!((said.seconds, said.replaced), (120, 1_800));
        assert!((said.fps.unwrap() - 15.0).abs() < 0.01);
    }

    #[test]
    fn heat_takes_two_steps_once_and_only_for_this_drive() {
        let mut drive = Drive::at(75);
        drive.look.temperature_c = Some(81.0);
        assert!(drive.run(50, |_| 20).is_empty());
        // It was only short.
        drive.look.temperature_c = Some(75.0);
        drive.run(1, |_| 30);
        drive.look.temperature_c = Some(81.0);
        let said = drive.run(2_000, |_| 20);
        assert_eq!(said, [(65, Why::Hot)]);
        drive.look.temperature_c = Some(60.0);
        assert!(drive.run(1_000, |_| 20).is_empty());
        assert_eq!(drive.wanted(), 65);
        assert_eq!(drive.next().wanted(), 75);
        // Nothing is left to take.
        let mut drive = Drive::at(60);
        drive.look.temperature_c = Some(85.0);
        assert!(drive.run(1_000, |_| 20).is_empty());
    }

    #[test]
    fn a_faster_pi_or_the_owner_may_begin_anew() {
        let mut drive = Drive::at(70);
        drive.run(1_000, |_| 14);
        assert!(drive.sharp.found(WAZE).stuck);
        let mut slower = drive.next();
        slower.look.cpu_khz = None;
        slower.run(1, |_| 14);
        assert!(slower.sharp.found(WAZE).stuck, "nobody knows the clock");
        slower.look.cpu_khz = Some(1_500_000);
        slower.run(1, |_| 14);
        assert!(!slower.sharp.found(WAZE).stuck);

        let mut drive = Drive::at(60);
        drive.sharp.note_lost_route(NavApp::GoogleMaps);
        drive.sharp.forget();
        assert_eq!(drive.wanted(), 75);
        assert!(
            drive.sharp.loses_route(NavApp::GoogleMaps),
            "that is a fact"
        );
        assert!(!drive.sharp.loses_route(NavApp::Waze));
        assert!(drive.sharp.take_changes().is_some());
        assert!(drive.sharp.take_changes().is_none());
    }

    #[test]
    fn each_app_and_each_part_has_its_own_scale() {
        let mut drive = Drive::at(70);
        drive.run(135, |_| 14);
        assert_eq!(drive.wanted(), 60);
        let maps = Key {
            app: NavApp::GoogleMaps,
            wide: true,
        };
        assert_eq!(drive.sharp.wanted(maps), 75);
        // What was seen of the one is not taken for the other.
        drive.run(100, |_| 10);
        drive.look.key = Some(maps);
        assert_eq!(drive.run(135, |_| 30), [(75, Why::Smooth)]);
        assert_eq!(drive.wanted(), 60);
    }

    #[test]
    fn a_damaged_or_foreign_file_does_no_harm() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sharp.json");
        assert_eq!(Memory::load(&file), Memory::default());
        std::fs::write(&file, "{\"found\":").unwrap();
        assert_eq!(Memory::load(&file), Memory::default());
        for (scale, wanted) in [(0, 75), (7, 60), (1_000, 75)] {
            let text = format!("{{\"found\":{{\"waze wide\":{{\"scale\":{scale}}}}}}}");
            std::fs::write(&file, text).unwrap();
            let sharp = Sharpness::new(Memory::load(&file), 80, 70);
            assert_eq!(sharp.wanted(WAZE), wanted);
        }
        let mut drive = Drive::at(65);
        drive.sharp.note_lost_route(NavApp::Waze);
        let memory = drive.sharp.take_changes().unwrap();
        memory.store(&file).unwrap();
        assert_eq!(Memory::load(&file), memory);
    }
}
