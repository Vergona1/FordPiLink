//! What was just tapped on the player and is not true yet. The player shows it at
//! once: the answer of a service in the internet may take seconds, and a second tap
//! must take the first one back, not repeat it.

use carlink_core::apps::{NowPlaying, RepeatMode, SeekTo};
use carlink_core::ipc::MusicCommand;

/// How long a wish is shown when nothing is heard of it, ms. Then the truth is back.
const HOLD_MS: u64 = 4_000;
/// The same for a place in the song, ms.
const PLACE_MS: u64 = 1_500;
/// A report within this of the wanted place is the answer to it, ms.
const NEAR_MS: u64 = 3_000;

/// A place in the song and when it was right, ms.
#[derive(Debug, Clone, Copy, PartialEq)]
struct At {
    ms: u64,
    unix_ms: u64,
}

/// The wishes, each with the time when it was made, ms.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Wishes {
    playing: Option<(bool, u64)>,
    liked: Option<(bool, u64)>,
    shuffle: Option<(bool, u64)>,
    repeat: Option<(RepeatMode, u64)>,
    place: Option<(At, u64)>,
}

/// Where the song is at a time.
pub(crate) fn position(now: &NowPlaying, unix_ms: u64) -> Option<u64> {
    let base = now.position_ms?;
    if !now.playing || now.updated_unix_ms == 0 {
        return Some(base);
    }
    let all = base.saturating_add(unix_ms.saturating_sub(now.updated_unix_ms));
    Some(now.duration_ms.map_or(all, |end| all.min(end)))
}

fn same_song(a: &NowPlaying, b: &NowPlaying) -> bool {
    a.source == b.source && a.uri == b.uri && a.title == b.title
}

impl Wishes {
    fn is_empty(&self) -> bool {
        self.playing.is_none()
            && self.liked.is_none()
            && self.shuffle.is_none()
            && self.repeat.is_none()
            && self.place.is_none()
    }

    /// Takes in a command. `true` when it is a wish that shows on the player.
    pub(crate) fn note(
        &mut self,
        command: &MusicCommand,
        shown: &NowPlaying,
        now_ms: u64,
        unix_ms: u64,
    ) -> bool {
        match command {
            MusicCommand::Pause | MusicCommand::Resume => {
                let plays = matches!(command, MusicCommand::Resume);
                self.playing = Some((plays, now_ms));
            }
            MusicCommand::SetLiked { liked } => self.liked = Some((*liked, now_ms)),
            MusicCommand::SetShuffle { on } => self.shuffle = Some((*on, now_ms)),
            MusicCommand::SetRepeat { mode } => self.repeat = Some((*mode, now_ms)),
            MusicCommand::Seek {
                to: SeekTo::Absolute { seconds },
            } => {
                let end = shown.duration_ms.unwrap_or(u64::MAX);
                let ms = ((seconds.max(0.0) * 1_000.0) as u64).min(end);
                self.place = Some((At { ms, unix_ms }, now_ms));
            }
            _ => return false,
        }
        true
    }

    /// What the player shows of `told`, the last word of the daemon. `new` when that
    /// has just come: then the wishes that it fulfils are over.
    pub(crate) fn show(
        &mut self,
        told: &NowPlaying,
        shown: Option<&NowPlaying>,
        new: bool,
        now_ms: u64,
        unix_ms: u64,
    ) -> NowPlaying {
        fn keep<T: PartialEq + Copy>(
            wish: &mut Option<(T, u64)>,
            told: Option<T>,
            now_ms: u64,
        ) -> Option<T> {
            let (want, since) = (*wish)?;
            if told == Some(want) || now_ms.saturating_sub(since) >= HOLD_MS {
                *wish = None;
            }
            wish.map(|(want, _)| want)
        }
        if shown.is_some_and(|shown| !same_song(shown, told)) {
            *self = Self::default();
        }
        let mut now = told.clone();
        if let Some(plays) = keep(&mut self.playing, Some(told.playing), now_ms) {
            // It stands still, or goes on, from where it is.
            now.position_ms = position(told, unix_ms);
            (now.playing, now.updated_unix_ms) = (plays, unix_ms);
        }
        if let Some(liked) = keep(&mut self.liked, told.liked, now_ms) {
            now.liked = Some(liked);
        }
        if let Some(on) = keep(&mut self.shuffle, told.shuffle, now_ms) {
            now.shuffle = Some(on);
        }
        if let Some(mode) = keep(&mut self.repeat, told.repeat, now_ms) {
            now.repeat = Some(mode);
        }
        if let Some((at, since)) = self.place {
            let wanted = NowPlaying {
                position_ms: Some(at.ms),
                updated_unix_ms: at.unix_ms,
                ..now.clone()
            };
            let there = |now: &NowPlaying| position(now, unix_ms).unwrap_or(0);
            let near = new && there(told).abs_diff(there(&wanted)) < NEAR_MS;
            if near || now_ms.saturating_sub(since) >= PLACE_MS {
                self.place = None;
            } else {
                now = wanted;
            }
        }
        now
    }

    /// How long until a wish is over by itself, ms.
    pub(crate) fn wait(&self, now_ms: u64) -> Option<u64> {
        if self.is_empty() {
            return None;
        }
        let times = [
            self.playing.map(|w| w.1),
            self.liked.map(|w| w.1),
            self.shuffle.map(|w| w.1),
            self.repeat.map(|w| w.1),
        ];
        let ends = times.into_iter().flatten().map(|since| since + HOLD_MS);
        let place = self.place.map(|w| w.1 + PLACE_MS);
        let next = ends.chain(place).min()?;
        Some(next.saturating_sub(now_ms).max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::apps::MediaSource;

    fn song() -> NowPlaying {
        serde_json::from_value(serde_json::json!({
            "source": MediaSource::Spotify, "title": "A", "uri": "spotify:track:a",
            "duration_ms": 200_000, "position_ms": 50_000, "playing": true,
            "updated_unix_ms": 1_000_000, "liked": false, "shuffle": false, "repeat": "off",
        }))
        .expect("a song")
    }

    const UNIX: u64 = 1_010_000;

    #[test]
    fn a_wish_shows_until_the_player_has_it_or_time_is_up() {
        let told = song();
        let mut wishes = Wishes::default();
        assert!(wishes.note(&MusicCommand::SetLiked { liked: true }, &told, 0, UNIX));
        let show = |wishes: &mut Wishes, told: &NowPlaying, now| {
            wishes.show(told, Some(told), true, now, UNIX).liked
        };
        // Other news says nothing of it.
        assert_eq!(show(&mut wishes, &told, 500), Some(true));
        assert_eq!(wishes.wait(500), Some(3_500));
        // A second tap takes it back, and is a wish itself.
        wishes.note(&MusicCommand::SetLiked { liked: false }, &told, 600, UNIX);
        assert_eq!(show(&mut wishes, &told, 700), Some(false));
        wishes.note(&MusicCommand::SetLiked { liked: true }, &told, 800, UNIX);
        assert_eq!(show(&mut wishes, &told, 4_700), Some(true));
        assert_eq!(show(&mut wishes, &told, 4_800), Some(false), "it failed");
        assert_eq!(wishes.wait(4_800), None);
        // Fulfilled: what comes after it counts.
        wishes.note(&MusicCommand::SetLiked { liked: true }, &told, 5_000, UNIX);
        let liked = NowPlaying {
            liked: Some(true),
            ..song()
        };
        assert_eq!(show(&mut wishes, &liked, 5_100), Some(true));
        assert_eq!(show(&mut wishes, &told, 5_200), Some(false));
    }

    #[test]
    fn a_new_song_has_no_wishes_of_the_last_one() {
        let told = song();
        let mut wishes = Wishes::default();
        wishes.note(&MusicCommand::SetLiked { liked: true }, &told, 0, UNIX);
        let next = NowPlaying {
            title: "B".into(),
            uri: Some("spotify:track:b".into()),
            ..song()
        };
        let shown = wishes.show(&next, Some(&told), true, 100, UNIX);
        assert_eq!(shown, next);
    }

    #[test]
    fn a_paused_song_stands_where_it_was() {
        let told = song();
        let mut wishes = Wishes::default();
        wishes.note(&MusicCommand::Pause, &told, 0, UNIX);
        let shown = wishes.show(&told, Some(&told), false, 0, UNIX);
        assert!(!shown.playing);
        assert_eq!(position(&shown, UNIX + 9_000), Some(60_000));
    }

    #[test]
    fn the_chosen_place_stays_until_the_player_is_there() {
        let told = song();
        let mut wishes = Wishes::default();
        let to = SeekTo::Absolute { seconds: 150.0 };
        wishes.note(&MusicCommand::Seek { to }, &told, 0, UNIX);
        // An old report does not pull the knob back.
        let shown = wishes.show(&told, Some(&told), true, 400, UNIX + 400);
        assert_eq!(position(&shown, UNIX + 400), Some(150_400));
        let there = NowPlaying {
            position_ms: Some(149_800),
            updated_unix_ms: UNIX + 500,
            ..song()
        };
        let shown = wishes.show(&there, Some(&shown), true, 700, UNIX + 700);
        assert_eq!(shown, there);
        // And not for ever.
        wishes.note(&MusicCommand::Seek { to }, &told, 1_000, UNIX);
        assert_eq!(wishes.wait(1_000), Some(PLACE_MS));
        assert_eq!(wishes.show(&told, None, false, 2_500, UNIX), told);
    }
}
