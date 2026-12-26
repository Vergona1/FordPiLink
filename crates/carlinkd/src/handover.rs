//! Moves the music of the phone to the Spotify player here, and back when the internet is
//! gone (`phone.to_spotify`).
//!
//! **To the car.** The phone plays Spotify over Bluetooth, and Spotify tells the player
//! here that another device of the same account plays a song. When that is the song the
//! phone names, and Spotify has just answered a question about it, the song is loaded
//! here, and only then is Spotify asked to move the music: with the list, the queue and the
//! position. The phone is a remote control after that. Anything else on the phone (another
//! app or account, a podcast) stays on Bluetooth: a search by name could find another
//! recording.
//!
//! **To the phone.** Without internet the player goes on with what is loaded. Shortly
//! before the last loaded song is over, the phone is started unheard, brought to the next
//! song where that is certain, and heard when the song here ends. What its player does with
//! the play button is its own matter; when no sound comes, one line asks for a tap.
//!
//! **Never against the driver.** Who moves the music back to the phone keeps it there until
//! Spotify plays here again or the car starts anew.
//!
//! [`Handover`] only decides. It is told what there is to see ([`Look`]) and the time, and
//! answers with what to do; `phone_sound.rs` does that.

use std::time::Duration;

use carlink_apps::spotify_local::{Elsewhere, Stock};
use carlink_core::NowPlaying;
use carlink_phone::{PhoneKey, PhoneMusicState, PhoneTrack};
use tokio::time::Instant;

/// How long there has to be internet before the first move.
const SETTLED: Duration = Duration::from_secs(3);
/// The same after the phone had to take over, doubled each time that happens soon after a
/// move, up to the second value.
const RETURNS: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(480));
/// A loss this soon after a move counts as patchy cover.
const SOON: Duration = Duration::from_secs(600);
/// A shorter loss is no loss.
const LOST: Duration = Duration::from_secs(10);
/// For the answer of Spotify, to load the song, and to play it.
const ANSWER: Duration = Duration::from_secs(10);
const LOAD: Duration = Duration::from_secs(30);
const START: Duration = Duration::from_secs(8);
/// Before the next try when Spotify did not answer, named another song, and did not play.
const NO_ANSWER: Duration = Duration::from_secs(30);
const OTHER_SONG: Duration = Duration::from_secs(20);
const NO_START: Duration = Duration::from_secs(120);
/// Less of a song than this is not worth a move, ms.
const REST_MS: u64 = 15_000;
/// Up to here a song has just begun: to look at it, and still to move it, ms.
const BEGINS_MS: u64 = 10_000;
const BEGUN_MS: u64 = 25_000;
/// The phone is started this long before the last loaded song ends, ms.
const CUE_MS: u64 = 40_000;
/// It is heard this long before the end, ms: its sound takes a moment.
const RELEASE_MS: u64 = 700;
/// A phone this far behind the end of its song says that the clock was wrong, ms.
const CLOCK_MS: u64 = 10_000;
/// How long the phone may take to sound, and to go to the next song.
const PHONE_START: Duration = Duration::from_secs(6);
const PHONE_SKIP: Duration = Duration::from_secs(4);
/// Songs that are skipped on the phone at most, and remembered here.
const SKIPS: usize = 8;
const REMEMBERED: usize = 12;
/// A phone that goes on after its song has moved is stopped after this long.
const YIELDS: Duration = Duration::from_secs(3);
/// The music left the player here, and the phone has it, within this long: the driver did
/// that.
const BY_HAND: Duration = Duration::from_secs(5);
/// How long the internet may be away for the music to go on by itself.
const GOES_ON: Duration = Duration::from_secs(600);

/// Without the car for this long, its next start is a new drive.
const CAR_AWAY: Duration = Duration::from_secs(120);

/// The one line when the phone does not start.
pub const TAP: &str = "No internet for music. Tap play on your phone";

/// What there is to see at one moment.
#[derive(Debug, Clone, Default)]
pub struct Look {
    /// The setting.
    pub on: bool,
    /// A call, the assistant, a video or the car's own sound; or a player is just being
    /// started by somebody else.
    pub busy: bool,
    /// A video is heard: one of the reasons to be busy.
    pub video: bool,
    /// What the Wi-Fi knows about the internet.
    pub internet: Option<bool>,
    /// The Spotify player here has its connection.
    pub online: bool,
    pub phone: PhoneMusicState,
    /// The phone is what is heard in the car.
    pub phone_plays: bool,
    /// Its sound is more than silence.
    pub heard: bool,
    pub unix_ms: u64,
    /// What the Spotify player here has loaded.
    pub here: Option<NowPlaying>,
    pub elsewhere: Option<Elsewhere>,
    pub stock: Stock,
    /// Counts what the driver wants from the players.
    pub wishes: u64,
    /// The car shows our picture.
    pub car: bool,
}

impl Look {
    fn plays_here(&self) -> bool {
        self.here.as_ref().is_some_and(|now| now.playing)
    }

    /// What is left of the song here, ms.
    fn left_ms(&self) -> Option<u64> {
        let now = self.here.as_ref()?;
        Some(now.duration_ms?.saturating_sub(now.position_ms?))
    }

    /// Where the phone is in its song, ms.
    fn phone_ms(&self) -> Option<u64> {
        let track = self.phone.track.as_ref()?;
        let at = track.position_ms? + self.unix_ms.saturating_sub(track.updated_unix_ms);
        // The clock of the Pi jumps when the first internet of a drive sets it.
        let known = track
            .duration_ms
            .is_none_or(|length| at <= length + CLOCK_MS);
        known.then_some(at)
    }

    fn phone_title(&self) -> Option<&str> {
        self.phone.track.as_ref().map(|t| t.title.as_str())
    }

    /// The song of the phone, when Spotify plays it there on our account.
    fn song_there(&self) -> Option<&Elsewhere> {
        let there = self.elsewhere.as_ref().filter(|e| e.playing)?;
        let sounds = self.phone_plays && self.phone.playing && self.heard;
        (sounds && there.uri.starts_with("spotify:track:")).then_some(there)
    }
}

/// A song as Spotify names it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Song {
    pub title: String,
    pub artists: Vec<String>,
    pub duration_ms: Option<u64>,
}

/// What Spotify answered to [`Act::Ask`]; without a song when it did not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub uri: String,
    pub song: Option<Song>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Ask Spotify about this song.
    Ask(String),
    /// Load it here.
    Prepare(String),
    /// Spotify moves the music here.
    TakeOver,
    /// Play this here: something else came.
    Play {
        context: Option<String>,
        uri: String,
        position_ms: u64,
    },
    /// The music here goes on.
    GoOn,
    /// The music here pauses.
    Hush,
    Press(PhoneKey),
    /// Show this line.
    Say(&'static str),
}

#[derive(Debug, Clone, Default)]
enum Stage {
    #[default]
    Rest,
    /// Spotify was asked about the song of the phone.
    Asked { uri: String, since: Instant },
    /// It is being loaded here.
    Loading { song: Elsewhere, since: Instant },
    /// Spotify was asked to move the music.
    Moving {
        song: Elsewhere,
        since: Instant,
        from_ms: u64,
        corrected: bool,
    },
    /// The phone was started, unheard.
    Starting { since: Instant },
    /// It goes to the next song.
    Skipping {
        since: Instant,
        from: String,
        /// The place of `from` in the order of the songs.
        at: usize,
        skips: usize,
    },
    /// It waits at a song.
    Ready,
    /// It is to be heard now.
    Released { since: Instant },
    /// The driver was asked for a tap.
    Asks,
}

/// Decides who plays the music of the phone.
#[derive(Debug, Default)]
pub struct Handover {
    stage: Stage,
    /// The driver wants the phone.
    stays: bool,
    away_since: Option<Instant>,
    /// The phone has the music because the internet was gone.
    lost: bool,
    good_since: Option<Instant>,
    bad_since: Option<Instant>,
    /// Moves that did not last.
    flips: u32,
    not_before: Option<Instant>,
    /// Something was loaded here at the last look.
    was_here: bool,
    left: Option<Instant>,
    moved: Option<Instant>,
    /// The phone may still have to be stopped after a move.
    yields: bool,
    /// The song of the phone, and since when.
    song: Option<(String, Instant)>,
    /// The songs here, in their order.
    order: Vec<String>,
    /// The phone was started once for this loss.
    cued: bool,
    /// The wishes when it was, or when its music was asked to move here.
    cue_wishes: u64,
    /// Since when nothing is left to play here, and the wishes then.
    dry: Option<(Instant, u64)>,
    /// That silence was dealt with.
    dry_done: bool,
    /// Something came in between while Spotify was moving the music.
    cut: Option<Cut>,
    /// The phone was asked to play and is not wanted any more.
    late: Option<Late>,
}

/// A phone that is stopped as soon as it sounds, and not heard before that.
#[derive(Debug, Clone, Copy)]
struct Late {
    until: Instant,
    /// It sounded and was stopped; the end of its sound may still come.
    stopped: bool,
}

/// A move that Spotify may still carry out during a call.
#[derive(Debug, Clone, Copy)]
struct Cut {
    since: Instant,
    /// It did, and was paused.
    hushed: bool,
    /// The wishes when a video came instead: starting it was one of them.
    video: Option<u64>,
}

impl Handover {
    /// The phone plays and must not be heard yet.
    pub fn hides_phone(&self) -> bool {
        hides(&self.stage) || self.late.is_some()
    }

    /// From the first sound here on the phone is not heard any more.
    pub fn moves(&self) -> bool {
        matches!(self.stage, Stage::Moving { .. })
    }

    /// The wishes when Spotify was asked to move the music, as long as it may still do so.
    pub fn awaited(&self) -> Option<u64> {
        let cut = self.cut.is_some_and(|cut| !cut.hushed);
        (self.moves() || cut).then_some(self.cue_wishes)
    }

    /// Looks at everything and says what to do now.
    pub fn step(&mut self, now: Instant, look: &Look, answer: Option<Answer>) -> Vec<Act> {
        self.follow(now, look);
        let mut acts = Vec::from_iter(self.stop_late(now, look));
        acts.extend(self.decide(now, look, answer));
        acts
    }

    fn decide(&mut self, now: Instant, look: &Look, answer: Option<Answer>) -> Vec<Act> {
        if !look.on || look.busy {
            let mut acts = Vec::new();
            let released = matches!(self.stage, Stage::Released { .. }) && !look.phone_plays;
            if hides(&self.stage) || released {
                // The phone did not get its turn. It is started again after this, and must
                // not take the car before.
                self.cued = false;
                if look.busy || look.plays_here() {
                    let stage = std::mem::take(&mut self.stage);
                    acts.extend(self.call_off(now, look, &stage));
                }
            }
            if self.moves() {
                self.cut = Some(Cut {
                    since: now,
                    hushed: false,
                    video: None,
                });
            }
            self.cut = self.cut.filter(|cut| cut.hushed || now < cut.since + START);
            if let Some(cut) = self.cut.as_mut().filter(|_| look.video) {
                cut.video.get_or_insert(look.wishes);
            }
            self.stage = Stage::Rest;
            self.yields = false;
            if let Some(cut) = &mut self.cut
                && look.busy
                && !cut.hushed
                && look.plays_here()
                && (look.wishes == self.cue_wishes || cut.video == Some(look.wishes))
            {
                // Who silences the players for a call saw nothing to pause.
                cut.hushed = true;
                acts.push(Act::Hush);
            }
            return acts;
        }
        if let Some(cut) = self.cut.take()
            && cut.hushed
            && look.here.is_some()
            && !look.plays_here()
            && !look.phone_plays
            && look.wishes == self.cue_wishes
            && now < cut.since + GOES_ON
        {
            return vec![Act::GoOn];
        }
        if self.yields
            && let Some(moved) = self.moved
            && now >= moved + YIELDS
        {
            self.yields = false;
            // Only a phone that sounds: a silent one is the remote control, and its pause
            // would stop the music here.
            if look.heard && look.phone.playing && look.plays_here() {
                return vec![Act::Press(PhoneKey::Pause)];
            }
        }
        match std::mem::take(&mut self.stage) {
            Stage::Rest => self.rest(now, look),
            stage @ (Stage::Asked { .. } | Stage::Loading { .. } | Stage::Moving { .. }) => {
                self.toward_car(now, look, stage, answer)
            }
            stage => self.toward_phone(now, look, stage),
        }
    }

    /// The phone that was started is not wanted any more. Only one that sounds is stopped:
    /// a silent one is the remote control. One that is still to sound is stopped then.
    fn call_off(&mut self, now: Instant, look: &Look, stage: &Stage) -> Option<Act> {
        let stopped = look.heard && look.phone.playing;
        if stopped || !matches!(stage, Stage::Ready | Stage::Asks) {
            self.late = Some(Late {
                until: now + if stopped { YIELDS } else { PHONE_START },
                stopped,
            });
        }
        stopped.then_some(Act::Press(PhoneKey::Pause))
    }

    /// Stops a phone that was called off and sounds only now, once.
    fn stop_late(&mut self, now: Instant, look: &Look) -> Option<Act> {
        let late = self.late.take().filter(|late| now < late.until)?;
        if look.phone_plays || (late.stopped && !look.heard) {
            return None;
        }
        if late.stopped || !(look.heard && look.phone.playing) {
            self.late = Some(late);
            return None;
        }
        self.late = Some(Late {
            until: now + YIELDS,
            stopped: true,
        });
        Some(Act::Press(PhoneKey::Pause))
    }

    /// Keeps what later decisions need.
    fn follow(&mut self, now: Instant, look: &Look) {
        if look.online && look.internet != Some(false) {
            self.bad_since = None;
            self.good_since.get_or_insert(now);
        } else {
            self.good_since = None;
            self.bad_since.get_or_insert(now);
        }

        if look.car {
            self.away_since = None;
        } else if now >= *self.away_since.get_or_insert(now) + CAR_AWAY {
            self.stays = false;
        }

        let here = look.here.is_some();
        if self.was_here && !here && look.online {
            self.left = Some(now);
        }
        self.was_here = here;
        self.left = self.left.filter(|at| now < *at + BY_HAND);
        if look.plays_here() || !look.on {
            // Spotify was chosen again.
            (self.stays, self.left) = (false, None);
            if self.good_for(now) >= SETTLED {
                // The phone does not stand in for the internet any more.
                self.lost = false;
            }
        } else if self.lost {
            // The phone has the music because it was started here.
            self.left = None;
        } else if self.left.is_some() && look.elsewhere.is_some() {
            if !self.stays {
                tracing::info!("the driver moved the music to the phone; it stays there");
            }
            self.stays = true;
        }

        let title = look.phone_title();
        if self.song.as_ref().map(|(song, _)| song.as_str()) != title {
            self.song = title.map(|title| (title.to_owned(), now));
        }
        if let Some(song) = look.here.as_ref().filter(|now| now.playing)
            && self.order.last() != Some(&song.title)
        {
            self.order.push(song.title.clone());
            if self.order.len() > REMEMBERED {
                self.order.remove(0);
            }
        }
        if look.plays_here() {
            (self.dry, self.dry_done) = (None, false);
        } else if look.stock.dry {
            self.dry.get_or_insert((now, look.wishes));
        }
    }

    fn good_for(&self, now: Instant) -> Duration {
        self.good_since.map_or(Duration::ZERO, |at| now - at)
    }

    fn bad_for(&self, now: Instant) -> Duration {
        self.bad_since.map_or(Duration::ZERO, |at| now - at)
    }

    /// The song of the phone has just begun, ms.
    fn begins(&self, now: Instant, look: &Look, within_ms: u64) -> bool {
        let seen = self.song.as_ref().map(|(_, at)| now - *at);
        let at = look.phone_ms().or(seen.map(|seen| seen.as_millis() as u64));
        at.is_some_and(|at| at <= within_ms)
    }

    /// Waits before the next try.
    fn later(&mut self, now: Instant, wait: Duration) -> Vec<Act> {
        self.not_before = Some(now + wait);
        Vec::new()
    }

    fn rest(&mut self, now: Instant, look: &Look) -> Vec<Act> {
        if self.good_for(now) >= LOST {
            self.cued = false;
        }
        if self.runs_out(now, look) {
            self.cued = true;
            self.cue_wishes = look.wishes;
            self.lost = true;
            let soon = self.moved.is_some_and(|at| now < at + SOON);
            self.flips = if soon { self.flips + 1 } else { 0 };
            tracing::info!("no internet and the last loaded song: the phone takes over");
            self.late = None;
            self.stage = Stage::Starting { since: now };
            return vec![Act::Press(PhoneKey::Play)];
        }
        if self.dry.is_some() && !look.phone_plays && self.good_for(now) >= SETTLED {
            let wanted = self.is_missed(now, look);
            self.dry_done = true;
            if wanted {
                return vec![Act::GoOn];
            }
        }

        let Some(there) = look.song_there() else {
            return Vec::new();
        };
        let settled = if self.lost {
            (RETURNS.0 * 2_u32.pow(self.flips.min(6))).min(RETURNS.1)
        } else {
            SETTLED
        };
        let moment = if self.lost {
            self.begins(now, look, BEGINS_MS)
        } else {
            let length = look.phone.track.as_ref().and_then(|t| t.duration_ms);
            let left = length.zip(look.phone_ms());
            left.is_none_or(|(length, at)| length.saturating_sub(at) >= REST_MS)
        };
        if self.stays
            || !moment
            || self.good_for(now) < settled
            || self.not_before.is_some_and(|at| now < at)
        {
            return Vec::new();
        }
        let uri = there.uri.clone();
        self.stage = Stage::Asked {
            uri: uri.clone(),
            since: now,
        };
        vec![Act::Ask(uri)]
    }

    /// The music ended for want of the internet, not long ago, and nobody chose otherwise.
    fn is_missed(&self, now: Instant, look: &Look) -> bool {
        let wanted = |(since, wishes)| wishes == look.wishes && now < since + GOES_ON;
        !self.dry_done && self.dry.is_some_and(wanted)
    }

    /// Without internet, the last song that is loaded is about to end.
    fn runs_out(&self, now: Instant, look: &Look) -> bool {
        let last = !look.stock.goes_on();
        let torn = look.stock.playing.as_ref().is_some_and(|s| !s.whole);
        let ends = look.left_ms().is_none_or(|left| left <= CUE_MS);
        let plays = look.plays_here() && last && (torn || ends);
        !self.cued
            && !self.late.is_some_and(|late| late.stopped)
            && look.phone.connected
            && !look.phone_plays
            && self.bad_for(now) >= LOST
            && (plays || self.is_missed(now, look))
    }

    fn toward_car(
        &mut self,
        now: Instant,
        look: &Look,
        stage: Stage,
        answer: Option<Answer>,
    ) -> Vec<Act> {
        let there = look.song_there().filter(|_| !self.stays);
        match stage {
            Stage::Asked { uri, since } => {
                let Some(song) = there.filter(|there| there.uri == uri).cloned() else {
                    return Vec::new();
                };
                match answer.filter(|answer| answer.uri == uri) {
                    Some(Answer {
                        song: Some(named), ..
                    }) => {
                        let track = look.phone.track.as_ref();
                        if !track.is_some_and(|track| is_same(track, &named)) {
                            // Another device plays it, or the phone has not told its new
                            // song yet.
                            return self.later(now, OTHER_SONG);
                        }
                        self.stage = Stage::Loading { song, since: now };
                        vec![Act::Prepare(uri)]
                    }
                    Some(_) => self.later(now, NO_ANSWER),
                    None if now >= since + ANSWER => self.later(now, NO_ANSWER),
                    None => {
                        self.stage = Stage::Asked { uri, since };
                        Vec::new()
                    }
                }
            }
            Stage::Loading { song, since } => {
                if there.is_none_or(|there| there.uri != song.uri) || self.bad_since.is_some() {
                    return Vec::new();
                }
                if self.lost && !self.begins(now, look, BEGUN_MS) {
                    // The next song is another chance.
                    return Vec::new();
                }
                if look.stock.has(&song.uri) {
                    self.cue_wishes = look.wishes;
                    self.stage = Stage::Moving {
                        song,
                        since: now,
                        from_ms: look.phone_ms().unwrap_or(0),
                        corrected: false,
                    };
                    return vec![Act::TakeOver];
                }
                if now >= since + LOAD {
                    return self.later(now, NO_ANSWER);
                }
                self.stage = Stage::Loading { song, since };
                Vec::new()
            }
            Stage::Moving {
                song,
                since,
                from_ms,
                corrected,
            } => {
                let here = look.here.as_ref().filter(|now| now.playing);
                if let Some(playing) = here {
                    let right = playing.uri.as_ref() == Some(&song.uri)
                        // The driver was faster.
                        || look.phone_title() == Some(playing.title.as_str());
                    if right || corrected {
                        tracing::info!(right, "the music of the phone plays in the car");
                        (self.lost, self.yields) = (false, true);
                        self.moved = Some(now);
                        return Vec::new();
                    }
                    let gone = (now - since).as_millis() as u64;
                    let act = Act::Play {
                        context: song.context_uri.clone(),
                        uri: song.uri.clone(),
                        position_ms: from_ms + gone,
                    };
                    self.stage = Stage::Moving {
                        song,
                        since,
                        from_ms,
                        corrected: true,
                    };
                    return vec![act];
                }
                if now < since + START {
                    self.stage = Stage::Moving {
                        song,
                        since,
                        from_ms,
                        corrected,
                    };
                    return Vec::new();
                }
                tracing::info!("the music did not move to the car");
                self.not_before = Some(now + NO_START);
                if look.heard || look.wishes != self.cue_wishes {
                    // It never stopped, or the driver stopped it.
                    Vec::new()
                } else {
                    vec![Act::Press(PhoneKey::Play)]
                }
            }
            _ => Vec::new(),
        }
    }

    fn toward_phone(&mut self, now: Instant, look: &Look, stage: Stage) -> Vec<Act> {
        if look.phone_plays {
            return Vec::new();
        }
        // The driver wants silence or something else; the start of the phone was ours.
        let started = hides(&stage) || matches!(stage, Stage::Released { .. });
        let unwanted = started && look.wishes != self.cue_wishes;
        if self.good_for(now) >= SETTLED || unwanted {
            // The music here goes on.
            self.lost = false;
            return self.call_off(now, look, &stage).into_iter().collect();
        }
        let sounds = look.heard && look.phone.playing;
        match stage {
            Stage::Starting { since } => {
                if sounds {
                    return self.bring_to_next(now, look, 0);
                }
                if now >= since + PHONE_START {
                    self.stage = Stage::Asks;
                    return vec![Act::Say(TAP)];
                }
                self.stage = Stage::Starting { since };
                Vec::new()
            }
            Stage::Skipping {
                since,
                from,
                at,
                skips,
            } => {
                let title = look.phone_title();
                if title.is_some_and(|title| title != from) {
                    let expected = self.order.get(at + 1).map(String::as_str);
                    // The end of what is known, or not the way that was expected.
                    if expected.is_none() || expected != title {
                        return self.is_ready(now, look);
                    }
                    return self.bring_to_next(now, look, skips);
                }
                if now >= since + PHONE_SKIP {
                    return self.is_ready(now, look);
                }
                self.stage = Stage::Skipping {
                    since,
                    from,
                    at,
                    skips,
                };
                Vec::new()
            }
            Stage::Ready => {
                let over = look.left_ms().is_some_and(|left| left <= RELEASE_MS);
                if over || !look.plays_here() {
                    self.stage = Stage::Released { since: now };
                    return vec![Act::Press(PhoneKey::Play)];
                }
                self.stage = Stage::Ready;
                Vec::new()
            }
            Stage::Released { since } => {
                if !sounds && now >= since + PHONE_START {
                    self.stage = Stage::Asks;
                    return vec![Act::Say(TAP)];
                }
                self.stage = Stage::Released { since };
                Vec::new()
            }
            stage => {
                self.stage = stage;
                Vec::new()
            }
        }
    }

    /// The phone sounds. A song that was heard here already is skipped, but only while the
    /// songs come in the order of their list, and only as far as that shows.
    fn bring_to_next(&mut self, now: Instant, look: &Look, skips: usize) -> Vec<Act> {
        let in_order = look.here.as_ref().is_some_and(|n| n.shuffle == Some(false));
        let title = look.phone_title();
        let at = title.and_then(|title| self.order.iter().rposition(|song| song == title));
        match (title, at) {
            (Some(title), Some(at)) if in_order && skips < SKIPS => {
                self.stage = Stage::Skipping {
                    since: now,
                    from: title.to_owned(),
                    at,
                    skips: skips + 1,
                };
                vec![Act::Press(PhoneKey::Next)]
            }
            _ => self.is_ready(now, look),
        }
    }

    /// The phone has the song to go on with. It waits for the end of the one here.
    fn is_ready(&mut self, now: Instant, look: &Look) -> Vec<Act> {
        if look.plays_here() {
            self.stage = Stage::Ready;
            vec![Act::Press(PhoneKey::Pause)]
        } else {
            self.stage = Stage::Released { since: now };
            Vec::new()
        }
    }
}

/// The phone is not to be heard yet.
fn hides(stage: &Stage) -> bool {
    matches!(
        stage,
        Stage::Starting { .. } | Stage::Skipping { .. } | Stage::Ready
    )
}

/// The letters and digits only: each app has its own way with the rest.
fn plain(text: &str) -> String {
    let letters = text.chars().filter(|c| c.is_alphanumeric());
    letters.flat_map(char::to_lowercase).collect()
}

/// The phone and Spotify name the same recording. When in doubt it is another one.
fn is_same(phone: &PhoneTrack, song: &Song) -> bool {
    const LENGTH_MS: u64 = 3_000;
    let title = plain(&phone.title);
    if title.is_empty() || title != plain(&song.title) {
        return false;
    }
    let length = phone.duration_ms.zip(song.duration_ms);
    let length = length.map(|(a, b)| a.abs_diff(b) <= LENGTH_MS);
    let artist = phone.artist.as_deref().map(plain).filter(|a| !a.is_empty());
    let artist = artist.map(|artist| {
        let names = song.artists.iter().map(|name| plain(name));
        names
            .filter(|name| !name.is_empty())
            .any(|name| artist.contains(&name))
    });
    match (length, artist) {
        (Some(false), _) | (_, Some(false)) | (None, None) => false,
        (_, Some(true)) | (Some(true), None) => true,
    }
}

#[cfg(test)]
mod tests;
