//! A fake car: the phone, the player here and Spotify do what they are told, and the
//! time is counted, not waited for.
#![allow(clippy::unwrap_used)]

use carlink_apps::spotify_local::Loaded;
use carlink_core::MediaSource;

use super::*;

const SONGS: [&str; 5] = ["One", "Two", "Three", "Four", "Five"];
const LENGTH: u64 = 200_000;
const STEP: u64 = 200;

fn uri(song: usize) -> String {
    format!("spotify:track:{song}")
}

/// What the player of the phone does.
struct Phone {
    song: usize,
    at_ms: u64,
    plays: bool,
    /// Its play button works without the internet of the car.
    starts: bool,
    /// So long after the button it sounds, ms.
    delay_ms: u64,
    starts_at: Option<u64>,
    /// An app that is not Spotify on our account.
    foreign: bool,
}

struct Here {
    /// Loaded, and to be heard when it plays.
    song: Option<usize>,
    at_ms: u64,
    plays: bool,
    /// The songs after it that are there without internet.
    ahead: usize,
    prepared: Option<usize>,
    dry: bool,
}

struct World {
    handover: Handover,
    start: Instant,
    ms: u64,
    look: Look,
    phone: Phone,
    here: Here,
    /// The phone is the player of the car.
    phone_plays: bool,
    /// Spotify answers; the other song it plays when it was asked to move this one.
    answers: bool,
    moves: bool,
    plays_other: bool,
    answer: Option<Answer>,
    done: Vec<(u64, Act)>,
    /// Both were heard at once, and nobody was, ms.
    double: u64,
    silent: u64,
}

impl World {
    /// The phone plays song `0` and the car has internet.
    fn new() -> Self {
        Self {
            handover: Handover::default(),
            start: Instant::now(),
            ms: 0,
            look: Look {
                on: true,
                internet: Some(true),
                online: true,
                car: true,
                ..Look::default()
            },
            phone: Phone {
                song: 0,
                at_ms: 60_000,
                plays: true,
                starts: true,
                delay_ms: 0,
                starts_at: None,
                foreign: false,
            },
            here: Here {
                song: None,
                at_ms: 0,
                plays: false,
                ahead: 0,
                prepared: None,
                dry: false,
            },
            phone_plays: true,
            answers: true,
            moves: true,
            plays_other: false,
            answer: None,
            done: Vec::new(),
            double: 0,
            silent: 0,
        }
    }

    /// The music of the phone plays here already.
    fn moved() -> Self {
        let mut world = Self::new();
        world.run(12);
        assert!(world.here.plays, "{:?}", world.done);
        world.done.clear();
        (world.double, world.silent) = (0, 0);
        world
    }

    fn lose_internet(&mut self, ahead: usize) {
        (self.look.internet, self.look.online) = (Some(false), false);
        self.here.ahead = ahead;
    }

    fn find_internet(&mut self) {
        (self.look.internet, self.look.online) = (Some(true), true);
    }

    fn look(&self) -> Look {
        let mut look = self.look.clone();
        let (phone, here) = (&self.phone, &self.here);
        look.unix_ms = 1_000_000 + self.ms;
        look.phone = PhoneMusicState {
            connected: self.look.phone.connected || phone.starts || phone.plays,
            streaming: phone.plays,
            playing: phone.plays,
            track: Some(PhoneTrack {
                title: SONGS[phone.song].into(),
                artist: Some("Somebody".into()),
                album: None,
                duration_ms: Some(LENGTH),
                position_ms: Some(phone.at_ms),
                updated_unix_ms: look.unix_ms,
            }),
        };
        look.phone_plays = self.phone_plays;
        look.heard = phone.plays;
        look.here = here.song.map(|song| now(song, here.at_ms, here.plays));
        if phone.plays || look.elsewhere.is_none() {
            look.elsewhere = (phone.plays && !phone.foreign && look.online).then(|| Elsewhere {
                uri: uri(phone.song),
                context_uri: Some("spotify:album:a".into()),
                playing: true,
            });
        }
        let loaded = |song: usize| Loaded {
            uri: uri(song),
            title: SONGS[song].into(),
            whole: true,
        };
        look.stock = Stock {
            playing: here.song.map(loaded),
            ahead: here
                .song
                .into_iter()
                .flat_map(|at| at + 1..=at + here.ahead)
                .filter(|song| *song < SONGS.len())
                .chain(here.prepared)
                .map(loaded)
                .collect(),
            dry: here.dry,
        };
        look
    }

    fn act(&mut self, act: &Act) {
        match act {
            Act::Ask(uri) => {
                let song: usize = uri.rsplit(':').next().unwrap().parse().unwrap();
                self.answer = Some(Answer {
                    uri: uri.clone(),
                    song: self.answers.then(|| Song {
                        title: SONGS[song].into(),
                        artists: vec!["Somebody".into()],
                        duration_ms: Some(LENGTH),
                    }),
                });
            }
            Act::Prepare(uri) => {
                self.here.prepared = uri.rsplit(':').next().and_then(|n| n.parse().ok());
            }
            Act::TakeOver if self.moves => {
                let song = if self.plays_other { 4 } else { self.phone.song };
                self.begin(song, self.phone.at_ms);
            }
            Act::Play {
                uri, position_ms, ..
            } => {
                let song = uri.rsplit(':').next().unwrap().parse().unwrap();
                self.begin(song, *position_ms);
            }
            Act::TakeOver | Act::Say(_) => {}
            Act::Hush => self.here.plays = false,
            Act::GoOn if !self.here.dry => self.here.plays = true,
            Act::GoOn => {
                self.here.dry = false;
                self.begin(self.here.song.unwrap() + 1, 0);
            }
            Act::Press(PhoneKey::Play) if self.phone.delay_ms > 0 => {
                self.phone.starts_at = Some(self.ms + self.phone.delay_ms);
            }
            Act::Press(PhoneKey::Play) => self.phone.plays = self.phone.starts,
            Act::Press(PhoneKey::Pause) => self.phone.plays = false,
            Act::Press(PhoneKey::Next) => {
                (self.phone.song, self.phone.at_ms) = (self.phone.song + 1, 0)
            }
            Act::Press(PhoneKey::Previous) => panic!("nobody goes back"),
        }
    }

    /// The player here starts; Spotify stops the phone.
    fn begin(&mut self, song: usize, at_ms: u64) {
        self.here.prepared = None;
        (self.here.song, self.here.at_ms, self.here.plays) = (Some(song), at_ms, true);
        self.phone.plays = false;
        self.phone_plays = false;
    }

    /// The driver plays on the phone, which takes the car.
    fn phone_takes(&mut self) {
        self.phone_plays = true;
        self.phone.plays = true;
        self.here.plays = false;
    }

    fn run(&mut self, seconds: u64) {
        for _ in 0..seconds * 1_000 / STEP {
            self.ms += STEP;
            if self.phone.starts_at.take_if(|at| *at <= self.ms).is_some() {
                self.phone.plays = true;
            }
            if self.phone.plays {
                self.phone.at_ms += STEP;
                if self.phone.at_ms >= LENGTH {
                    (self.phone.song, self.phone.at_ms) = ((self.phone.song + 1) % 5, 0);
                }
            }
            if self.here.plays {
                self.here.at_ms += STEP;
                if self.here.at_ms >= LENGTH {
                    if self.here.ahead > 0 {
                        self.here.ahead -= 1;
                        self.here.song = self.here.song.map(|song| song + 1);
                        self.here.at_ms = 0;
                    } else {
                        (self.here.plays, self.here.dry) = (false, true);
                    }
                }
            }
            let look = self.look();
            let now = self.start + Duration::from_millis(self.ms);
            let answer = self.answer.take();
            for act in self.handover.step(now, &look, answer) {
                self.act(&act);
                self.done.push((self.ms, act));
            }
            // As `phone_sound.rs` does: sound that is not hidden makes the phone the player.
            let muted = self.handover.hides_phone() || self.handover.moves() && self.here.plays;
            if self.phone.plays && !muted && !self.here.plays {
                self.phone_plays = true;
                // The player here is stopped and the wish is noted.
                self.look.wishes += u64::from(self.here.dry);
                self.here.dry = false;
            }
            let phone_heard = self.phone.plays && self.phone_plays && !muted;
            self.double += STEP * u64::from(phone_heard && self.here.plays);
            self.silent += STEP * u64::from(!phone_heard && !self.here.plays);
        }
    }

    fn acts(&self) -> Vec<Act> {
        self.done.iter().map(|(_, act)| act.clone()).collect()
    }

    fn count(&self, wanted: &Act) -> usize {
        self.done.iter().filter(|(_, act)| act == wanted).count()
    }
}

fn now(song: usize, at_ms: u64, playing: bool) -> NowPlaying {
    NowPlaying {
        source: MediaSource::Spotify,
        title: SONGS[song].into(),
        artist: Some("Somebody".into()),
        album: None,
        uri: Some(uri(song)),
        artist_uri: None,
        album_uri: None,
        shuffle: Some(false),
        repeat: None,
        context_title: None,
        context_uri: None,
        image_url: None,
        duration_ms: Some(LENGTH),
        position_ms: Some(at_ms),
        playing,
        device: None,
        volume_pct: None,
        liked: None,
        updated_unix_ms: 0,
    }
}

#[test]
fn the_song_of_the_phone_goes_on_here_without_a_gap() {
    let mut world = World::new();
    world.run(30);
    assert_eq!(
        world.acts(),
        [Act::Ask(uri(0)), Act::Prepare(uri(0)), Act::TakeOver],
        "the phone fell silent by itself: a pause would stop the music here"
    );
    assert_eq!((world.here.song, world.here.plays), (Some(0), true));
    assert!(world.here.at_ms >= 60_000 + 30_000 - 1_000);
    assert_eq!((world.double, world.silent), (0, 0));
    // The phone is the remote control now; its silent stream changes nothing.
    world.done.clear();
    world.run(60);
    assert!(world.done.is_empty());
}

#[test]
fn nothing_moves_when_off_or_busy_or_when_it_is_not_our_spotify() {
    for case in ["off", "busy", "foreign", "offline", "paused", "no answer"] {
        let mut world = World::new();
        match case {
            "off" => world.look.on = false,
            "busy" => world.look.busy = true,
            "foreign" => world.phone.foreign = true,
            "offline" => world.lose_internet(0),
            "paused" => world.phone.plays = false,
            _ => world.answers = false,
        }
        world.run(90);
        assert_eq!(world.count(&Act::TakeOver), 0, "{case}");
        assert!(world.phone_plays && !world.here.plays, "{case}");
    }
}

#[test]
fn a_call_during_the_move_ends_it() {
    let mut world = World::new();
    world.moves = false;
    while world.count(&Act::TakeOver) == 0 {
        world.run(1);
    }
    world.look.busy = true;
    world.run(1);
    assert!(!world.handover.moves());
}

#[test]
fn music_that_arrives_during_a_call_waits_for_its_end() {
    for wish in [0, 1] {
        let mut world = World::new();
        world.moves = false;
        while world.count(&Act::TakeOver) == 0 {
            world.run(1);
        }
        world.look.busy = true;
        world.run(1);
        // Spotify answers late.
        world.begin(0, 62_000);
        world.run(30);
        assert!(!world.here.plays);
        assert_eq!(world.count(&Act::Hush), 1);
        world.look.wishes += wish;
        world.look.busy = false;
        world.run(5);
        assert_eq!(world.count(&Act::GoOn), usize::from(wish == 0));
        assert_eq!(world.here.plays, wish == 0);
    }
}

#[test]
fn music_that_arrives_after_a_video_was_started_stays_silent() {
    for other_music in [false, true] {
        let mut world = World::new();
        world.moves = false;
        while world.count(&Act::TakeOver) == 0 {
            world.run(1);
        }
        assert_eq!(world.handover.awaited(), Some(0));
        (world.look.busy, world.look.video) = (true, true);
        // The video itself is a wish.
        world.look.wishes += 1;
        world.run(1);
        assert_eq!(world.handover.awaited(), Some(0));
        // Music that is chosen after the video is a wish as well, and not ours to stop.
        world.look.wishes += u64::from(other_music);
        world.begin(0, 62_000);
        world.run(1);
        assert_eq!(world.count(&Act::Hush), usize::from(!other_music));
        assert_eq!(world.here.plays, other_music);
        world.run(10);
        assert_eq!(world.handover.awaited(), None);
        (world.look.busy, world.look.video) = (false, false);
        world.run(10);
        assert_eq!(world.count(&Act::GoOn), 0);
    }
}

#[test]
fn an_unheard_phone_is_stopped_when_something_comes_in_between() {
    for off in [false, true] {
        let mut world = World::moved();
        world.here.at_ms = LENGTH - 45_000;
        world.lose_internet(0);
        while world.count(&Act::Press(PhoneKey::Play)) == 0 {
            world.run(1);
        }
        // It sounds already, and was not brought to its song yet.
        world.phone.plays = true;
        world.handover.stage = Stage::Starting {
            since: world.start + Duration::from_millis(world.ms),
        };
        (world.look.busy, world.look.on) = (!off, !off);
        world.done.clear();
        world.run(1);
        assert_eq!(world.acts(), [Act::Press(PhoneKey::Pause)]);
        assert!(!world.phone_plays && world.here.plays);
    }
}

/// The phone was started, and sounds only after somebody wants something else.
#[test]
fn a_phone_that_sounds_too_late_is_stopped_and_not_heard() {
    for case in ["pause", "internet", "call", "video", "pause after the end"] {
        let mut world = World::moved();
        world.here.at_ms = LENGTH - 45_000;
        world.phone.delay_ms = 4_000;
        world.lose_internet(0);
        if case == "pause after the end" {
            // It is started twice: before the end, and when it is to be heard.
            while world.count(&Act::Press(PhoneKey::Play)) < 2 {
                world.run(1);
            }
        } else {
            while world.count(&Act::Press(PhoneKey::Play)) == 0 {
                world.run(1);
            }
        }
        assert!(!world.phone.plays, "{case}");
        world.done.clear();
        match case {
            "internet" => {
                world.find_internet();
                world.here.ahead = 3;
            }
            "call" => world.look.busy = true,
            "video" => {
                (world.look.busy, world.look.video) = (true, true);
                world.look.wishes += 1;
                world.here.plays = false;
            }
            _ => {
                world.look.wishes += 1;
                world.here.plays = false;
            }
        }
        world.run(20);
        assert_eq!(world.acts(), [Act::Press(PhoneKey::Pause)], "{case}");
        assert!(!world.phone.plays && !world.phone_plays, "{case}");
        assert!(!world.handover.hides_phone(), "{case}");
        if case == "internet" {
            // The music of the phone would move here.
            continue;
        }
        // Who starts it now is heard.
        world.phone.plays = true;
        world.here.plays = false;
        world.look.busy = false;
        world.run(2);
        assert!(world.phone_plays && world.phone.plays, "{case}");
    }
}

#[test]
fn a_clock_that_is_set_during_the_song_does_not_hold_the_music_up() {
    let mut look = World::new().look();
    assert_eq!(look.phone_ms(), Some(60_000));
    // The first internet of the drive sets the clock of the Pi.
    look.unix_ms += 86_400_000;
    assert_eq!(look.phone_ms(), None);
    let (mut handover, start) = (Handover::default(), Instant::now());
    assert!(handover.step(start, &look, None).is_empty());
    let acts = handover.step(start + SETTLED, &look, None);
    assert_eq!(acts, [Act::Ask(uri(0))]);
}

#[test]
fn another_recording_is_not_the_same_song() {
    let phone = |title: &str, artist: Option<&str>, length| PhoneTrack {
        title: title.into(),
        artist: artist.map(Into::into),
        duration_ms: length,
        ..PhoneTrack::default()
    };
    let song = |title: &str, artist: &str, length| Song {
        title: title.into(),
        artists: vec![artist.into()],
        duration_ms: Some(length),
    };
    let one = song("Song - Remastered", "Band", 200_000);
    let same = |p: &PhoneTrack| is_same(p, &one);
    assert!(same(&phone(
        "Song (Remastered)",
        Some("Band, Guest"),
        Some(201_000)
    )));
    assert!(same(&phone("Song - Remastered", None, Some(200_000))));
    assert!(same(&phone("Song - Remastered", Some("Band"), None)));
    assert!(!same(&phone("Song - Live", Some("Band"), Some(200_000))));
    assert!(!same(&phone(
        "Song - Remastered",
        Some("Band"),
        Some(260_000)
    )));
    assert!(!same(&phone(
        "Song - Remastered",
        Some("Other"),
        Some(200_000)
    )));
    assert!(!same(&phone("Song - Remastered", None, None)));
    assert!(!same(&phone("", None, Some(200_000))));
}

#[test]
fn another_song_is_corrected_once() {
    let mut world = World::new();
    world.plays_other = true;
    world.run(20);
    let plays: Vec<_> = world
        .acts()
        .into_iter()
        .filter(|act| matches!(act, Act::Play { .. }))
        .collect();
    let [
        Act::Play {
            context,
            uri: song,
            position_ms,
        },
    ] = &plays[..]
    else {
        panic!("{plays:?}");
    };
    assert_eq!(
        (context.as_deref(), song),
        (Some("spotify:album:a"), &uri(0))
    );
    assert!((60_000..70_000).contains(position_ms));
    assert_eq!(world.here.song, Some(0));
}

#[test]
fn a_move_that_fails_leaves_the_phone_playing() {
    let mut world = World::new();
    world.moves = false;
    world.run(60);
    assert_eq!(
        world.count(&Act::TakeOver),
        1,
        "and is not tried again soon"
    );
    assert!(world.phone.plays && world.phone_plays);
    assert_eq!(world.silent, 0);
}

#[test]
fn a_phone_that_goes_on_after_the_move_is_stopped() {
    let mut world = World::moved();
    world.phone.plays = true;
    world.phone.foreign = true;
    world.handover.yields = true;
    world.run(6);
    assert_eq!(world.acts(), [Act::Press(PhoneKey::Pause)]);
}

#[test]
fn who_moves_the_music_back_keeps_it_on_the_phone() {
    let mut world = World::moved();
    // The phone is chosen in the Spotify app.
    world.here.song = None;
    world.phone_takes();
    world.run(300);
    assert!(world.done.is_empty(), "{:?}", world.done);
    // Spotify is chosen here again, and the phone later.
    world.begin(2, 0);
    world.run(5);
    world.phone_takes();
    world.run(20);
    assert_eq!(world.count(&Act::TakeOver), 1);
}

#[test]
fn a_phone_that_is_chosen_while_paused_keeps_the_music_too() {
    let mut world = World::moved();
    world.here.song = None;
    world.here.plays = false;
    world.phone_plays = true;
    world.look.elsewhere = Some(Elsewhere::default());
    world.run(20);
    world.phone.plays = true;
    world.run(120);
    assert!(world.done.is_empty(), "{:?}", world.done);
}

#[test]
fn a_new_connection_after_a_loss_is_not_the_driver() {
    let mut world = World::moved();
    world.here.at_ms = LENGTH - 30_000;
    world.lose_internet(0);
    world.run(60);
    assert!(world.phone_plays && world.here.song.is_some());
    world.find_internet();
    world.run(5);
    // Spotify says that the phone is the player, and the last song here goes away.
    world.here.song = None;
    world.done.clear();
    world.run(300);
    assert_eq!(world.count(&Act::TakeOver), 1);
}

#[test]
fn a_pause_during_a_move_that_fails_stays_a_pause() {
    for paused in [false, true] {
        let mut world = World::new();
        world.moves = false;
        while world.count(&Act::TakeOver) == 0 {
            world.run(1);
        }
        world.phone.plays = false;
        world.look.wishes += u64::from(paused);
        world.run(20);
        let again = world.count(&Act::Press(PhoneKey::Play));
        assert_eq!(again, usize::from(!paused));
    }
}

#[test]
fn a_call_before_the_phone_was_heard_does_not_end_the_music() {
    let mut world = World::moved();
    world.here.at_ms = LENGTH - 45_000;
    world.lose_internet(0);
    world.run(14);
    assert!(world.handover.hides_phone());
    // Everything stops for the call, and the car goes on after it.
    world.look.busy = true;
    (world.here.plays, world.phone.plays) = (false, false);
    world.run(30);
    assert_eq!(world.count(&Act::Press(PhoneKey::Play)), 1);
    world.look.busy = false;
    world.here.plays = true;
    world.run(60);
    assert!(world.phone_plays && world.phone.plays, "{:?}", world.done);
}

#[test]
fn the_next_drive_moves_the_music_again() {
    let mut world = World::moved();
    world.here.song = None;
    world.phone_takes();
    world.run(10);
    world.look.car = false;
    world.run(60);
    world.look.car = true;
    world.run(30);
    assert_eq!(
        world.count(&Act::TakeOver),
        0,
        "a short stop is no new drive"
    );
    world.look.car = false;
    world.run(125);
    world.look.car = true;
    world.run(60);
    assert_eq!(world.count(&Act::TakeOver), 1);
}

#[test]
fn a_short_loss_or_loaded_songs_leave_the_phone_alone() {
    let mut world = World::moved();
    world.lose_internet(2);
    // The rest of this song and the next two.
    world.run((LENGTH - world.here.at_ms) / 1_000 + 2 * 200 - 45);
    assert!(world.done.is_empty(), "{:?}", world.done);
    assert_eq!(world.here.song, Some(2));

    // Out for a moment at the end of the last loaded song.
    let mut world = World::moved();
    world.here.at_ms = LENGTH - 30_000;
    world.lose_internet(0);
    world.run(8);
    world.find_internet();
    world.here.ahead = 3;
    world.run(60);
    assert!(world.done.is_empty(), "{:?}", world.done);
}

#[test]
fn the_phone_goes_on_with_the_next_song_when_the_loaded_ones_are_over() {
    let mut world = World::moved();
    world.lose_internet(1);
    // The phone still stands where it was when its music moved.
    assert_eq!(world.phone.song, 0);
    world.run((LENGTH - world.here.at_ms) / 1_000 + 200 + 20);
    let press = Act::Press;
    assert_eq!(
        world.acts(),
        [
            press(PhoneKey::Play),
            press(PhoneKey::Next),
            press(PhoneKey::Next),
            press(PhoneKey::Pause),
            press(PhoneKey::Play),
        ]
    );
    assert!(world.phone_plays && !world.here.plays);
    assert_eq!(SONGS[world.phone.song], "Three");
    assert!(world.phone.at_ms <= 21_000, "from its start");
    assert_eq!(world.double, 0);
    assert!(world.silent <= 400, "{}", world.silent);
}

#[test]
fn in_random_order_the_phone_goes_on_with_what_it_has() {
    let mut world = World::moved();
    world.here.at_ms = LENGTH - 60_000;
    world.lose_internet(0);
    let mut acts = Vec::new();
    for _ in 0..80 * 5 {
        world.ms += STEP;
        let mut look = world.look();
        world.here.at_ms = (world.here.at_ms + STEP).min(LENGTH);
        if let Some(here) = &mut look.here {
            here.shuffle = Some(true);
        }
        let now = world.start + Duration::from_millis(world.ms);
        for act in world.handover.step(now, &look, None) {
            world.act(&act);
            acts.push(act);
        }
    }
    assert!(!acts.contains(&Act::Press(PhoneKey::Next)), "{acts:?}");
    assert_eq!(acts.first(), Some(&Act::Press(PhoneKey::Play)));
}

#[test]
fn a_phone_that_does_not_start_is_asked_for_once() {
    let mut world = World::moved();
    world.look.phone.connected = true;
    world.phone.starts = false;
    world.here.at_ms = LENGTH - 60_000;
    world.lose_internet(0);
    world.run(300);
    assert_eq!(world.acts(), [Act::Press(PhoneKey::Play), Act::Say(TAP)]);
    let told = world.done[1].0 - world.done[0].0;
    assert!((6_000..7_000).contains(&told));
    assert!(!world.handover.hides_phone(), "a tap is heard at once");
}

#[test]
fn without_a_phone_the_music_goes_on_when_the_internet_is_back() {
    let mut world = World::moved();
    world.phone.starts = false;
    world.here.at_ms = LENGTH - 20_000;
    world.lose_internet(0);
    world.run(120);
    assert!(world.done.is_empty() && world.here.dry);
    world.find_internet();
    world.run(10);
    assert_eq!(world.acts(), [Act::GoOn]);

    // Not when the driver wanted silence, and not after a long time.
    for (wish, minutes) in [(1, 1), (0, 15)] {
        let mut world = World::moved();
        world.phone.starts = false;
        world.here.at_ms = LENGTH - 20_000;
        world.lose_internet(0);
        world.run(60);
        world.look.wishes += wish;
        world.run(minutes * 60);
        world.find_internet();
        world.run(20);
        assert!(world.done.is_empty(), "{:?}", world.done);
    }
}

#[test]
fn internet_that_comes_back_in_time_stops_the_phone_unheard() {
    let mut world = World::moved();
    world.here.at_ms = LENGTH - 45_000;
    world.lose_internet(0);
    world.phone.song = 3;
    world.run(11);
    assert_eq!(world.count(&Act::Press(PhoneKey::Play)), 1);
    world.find_internet();
    world.here.ahead = 3;
    world.run(60);
    assert_eq!(world.count(&Act::Press(PhoneKey::Play)), 1);
    assert!(world.here.plays && !world.phone.plays && !world.phone_plays);
}

#[test]
fn a_pause_in_the_car_is_not_answered_by_the_phone() {
    let mut world = World::moved();
    world.here.at_ms = LENGTH - 45_000;
    world.lose_internet(0);
    world.run(12);
    assert!(world.handover.hides_phone());
    world.look.wishes += 1;
    world.here.plays = false;
    world.run(60);
    assert_eq!(world.count(&Act::Press(PhoneKey::Play)), 1);
    assert!(!world.phone.plays && !world.phone_plays);
}

#[test]
fn after_a_loss_the_music_returns_late_and_only_with_a_new_song() {
    let mut world = World::moved();
    world.here.at_ms = LENGTH - 30_000;
    world.lose_internet(0);
    world.run(60);
    assert!(world.phone_plays);
    world.phone.at_ms = 30_000;
    world.done.clear();
    world.find_internet();
    // The song goes on to its end on the phone, though the internet is good.
    world.run(165);
    assert_eq!(world.count(&Act::TakeOver), 0);
    world.run(25);
    assert_eq!(world.count(&Act::TakeOver), 1);
    assert!(world.here.plays && world.here.at_ms < 25_000);
}

#[test]
fn patchy_cover_does_not_send_the_music_to_and_fro() {
    let mut world = World::moved();
    let mut moves = 0;
    for _ in 0..12 {
        if world.here.plays {
            world.here.at_ms = LENGTH - 30_000;
        }
        world.lose_internet(0);
        world.run(60);
        world.find_internet();
        world.phone.at_ms = 0;
        world.run(100);
        moves += world.count(&Act::TakeOver);
        world.done.clear();
    }
    assert!(moves <= 2, "{moves} moves in half an hour of patchy cover");
}
