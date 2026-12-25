//! What the phone plays over Bluetooth (A2DP), and its play and skip buttons
//! (AVRCP), platform neutral. The sound itself is a PipeWire node; `carlinkd`
//! decides when it goes to the car.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::{LocalAudio, ServiceError, ServiceResult};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::service::{COMMAND_TIMEOUT, MUSIC_PROFILE, PROFILE_PROPERTY};

/// A position that is off by less than this is the same playback going on.
const DRIFT_MS: u64 = 2_000;
/// When the music profile is asked for, counted from the start of the
/// hands-free link. Most phones bring it by themselves.
const ASK_AFTER: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(12),
    Duration::from_secs(40),
];
/// The least time between two requests to drop it.
const DROP_EVERY: Duration = Duration::from_secs(2);

/// The song or video the phone names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhoneTrack {
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    /// Position at `updated_unix_ms`.
    pub position_ms: Option<u64>,
    pub updated_unix_ms: u64,
}

/// What the phone does with its sound.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhoneMusicState {
    /// The phone may play here.
    pub connected: bool,
    /// It sends sound now, which may be silence.
    pub streaming: bool,
    /// It says that it plays. Not every app on it says so.
    pub playing: bool,
    pub track: Option<PhoneTrack>,
}

impl PhoneMusicState {
    /// Keeps the older position while playback simply went on, so that a new
    /// look at the phone is no change.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn settle(&mut self, before: &Self) {
        let playing = self.playing && before.playing;
        let same = self.playing == before.playing;
        let (Some(now), Some(then)) = (&mut self.track, &before.track) else {
            return;
        };
        let words = |t: &PhoneTrack| (t.title.clone(), t.artist.clone(), t.album.clone());
        if !same || words(now) != words(then) || now.duration_ms != then.duration_ms {
            return;
        }
        let gone = if playing {
            now.updated_unix_ms.saturating_sub(then.updated_unix_ms)
        } else {
            0
        };
        let near = match (now.position_ms, then.position_ms) {
            (Some(now), Some(then)) => now.abs_diff(then.saturating_add(gone)) < DRIFT_MS,
            (now, then) => now == then,
        };
        if near {
            now.clone_from(then);
        }
    }
}

/// A button of the phone's player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneKey {
    Play,
    Pause,
    Next,
    Previous,
}

/// A pressed button and where its answer goes.
pub type KeyPress = (PhoneKey, oneshot::Sender<ServiceResult<()>>);

/// The player of the phone. Cheap to clone.
#[derive(Debug, Clone)]
pub struct PhoneMusic {
    keys: mpsc::Sender<KeyPress>,
    state: watch::Receiver<PhoneMusicState>,
}

impl PhoneMusic {
    /// The handle, and the ends of whoever stands for the phone.
    pub fn channel() -> (
        Self,
        watch::Sender<PhoneMusicState>,
        mpsc::Receiver<KeyPress>,
    ) {
        let (state_tx, state) = watch::channel(PhoneMusicState::default());
        let (keys, keys_rx) = mpsc::channel(4);
        (Self { keys, state }, state_tx, keys_rx)
    }

    /// A phone that never plays.
    pub fn none() -> Self {
        Self::channel().0
    }

    /// The state; holds the latest value.
    pub fn watch(&self) -> watch::Receiver<PhoneMusicState> {
        self.state.clone()
    }

    /// Presses a button on the phone.
    pub async fn press(&self, key: PhoneKey) -> ServiceResult<()> {
        let gone = || ServiceError::unavailable("no phone plays over Bluetooth");
        let (reply, answer) = oneshot::channel();
        let ask = async {
            self.keys.send((key, reply)).await.map_err(|_| gone())?;
            answer.await.map_err(|_| gone())?
        };
        tokio::time::timeout(COMMAND_TIMEOUT, ask)
            .await
            .unwrap_or_else(|_| Err(ServiceError::timeout("the phone did not answer")))
    }
}

/// The PipeWire node with the sound of the phone. It exists only while the
/// phone streams.
pub async fn find_node(audio: &Arc<dyn LocalAudio>) -> ServiceResult<Option<String>> {
    let nodes = audio
        .find_nodes_by_property(PROFILE_PROPERTY, MUSIC_PROFILE)
        .await?;
    // The device behind the node may carry the property too.
    let sound =
        |class: &str| class.starts_with("Stream/Output/Audio") || class.starts_with("Audio/Source");
    Ok(nodes
        .into_iter()
        .find(|n| sound(&n.media_class))
        .map(|n| n.name))
}

/// Brings the music profile up or down after the setting.
#[derive(Debug, Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct ProfileKeeper {
    link_since: Option<Instant>,
    /// Requests made on this link; none is left once the profile was up, since
    /// the phone then dropped it on purpose.
    asked: usize,
    dropped_at: Option<Instant>,
    wanted: bool,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl ProfileKeeper {
    /// `Some(true)` asks the phone for its music, `Some(false)` sends it back.
    /// Nothing is asked for during a call: a phone may answer by letting go of both.
    pub fn step(
        &mut self,
        now: Instant,
        wanted: bool,
        link: bool,
        music: bool,
        in_call: bool,
    ) -> Option<bool> {
        if in_call {
            if !link {
                (self.asked, self.link_since) = (0, None);
            }
            return None;
        }
        if !link || wanted != self.wanted {
            self.asked = 0;
        }
        if wanted && !self.wanted {
            // Switched on by hand: at once.
            self.link_since = link.then(|| now.checked_sub(ASK_AFTER[0]).unwrap_or(now));
        }
        self.wanted = wanted;
        if !link {
            self.link_since = None;
        }
        if !wanted {
            let due = self.dropped_at.is_none_or(|at| now >= at + DROP_EVERY);
            if !music || !due {
                return None;
            }
            self.dropped_at = Some(now);
            return Some(false);
        }
        if music {
            self.asked = ASK_AFTER.len();
            return None;
        }
        if !link {
            return None;
        }
        let since = *self.link_since.get_or_insert(now);
        let due = ASK_AFTER
            .get(self.asked)
            .is_some_and(|after| now >= since + *after);
        self.asked += usize::from(due);
        due.then_some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(position_ms: u64, updated_unix_ms: u64) -> PhoneMusicState {
        PhoneMusicState {
            connected: true,
            streaming: true,
            playing: true,
            track: Some(PhoneTrack {
                title: "Song".into(),
                position_ms: Some(position_ms),
                updated_unix_ms,
                ..PhoneTrack::default()
            }),
        }
    }

    #[test]
    fn playback_that_goes_on_is_no_news_and_a_jump_is() {
        let first = at(10_000, 50_000);
        let mut later = at(14_300, 54_000);
        later.settle(&first);
        assert_eq!(later, first);
        let mut jumped = at(90_000, 54_000);
        jumped.settle(&first);
        assert_ne!(jumped, first);
        let mut paused = at(14_000, 54_000);
        paused.playing = false;
        paused.settle(&first);
        assert_eq!(paused.track.as_ref().unwrap().position_ms, Some(14_000));
        // Paused stays where it is.
        let mut still = at(14_000, 99_000);
        still.playing = false;
        still.settle(&paused);
        assert_eq!(still, paused);
    }

    #[test]
    fn the_music_profile_follows_the_setting() {
        let mut kept = ProfileKeeper::default();
        let start = Instant::now();
        let s = |s: u64| start + Duration::from_secs(s);
        // During a call nothing is touched, whatever is switched; after it, at once.
        assert_eq!(kept.step(s(0), true, true, true, false), None);
        for t in 1..60 {
            assert_eq!(kept.step(s(t), false, true, true, true), None);
        }
        assert_eq!(kept.step(s(60), false, true, true, false), Some(false));

        struct Free(ProfileKeeper);
        impl Free {
            fn step(&mut self, now: Instant, on: bool, link: bool, music: bool) -> Option<bool> {
                self.0.step(now, on, link, music, false)
            }
        }
        let mut keeper = Free(ProfileKeeper::default());
        // The phone comes without music: asked three times, not for ever.
        let asked: Vec<u64> = (100..300)
            .filter(|t| keeper.step(s(*t), true, *t >= 101, false) == Some(true))
            .collect();
        assert_eq!(asked, [104, 113, 141]);
        // A new link starts over; the phone brings it by itself.
        assert_eq!(keeper.step(s(300), true, false, false), None);
        assert_eq!(keeper.step(s(301), true, true, true), None);
        // It dropped the music on its own: that is respected.
        for t in 302..400 {
            assert_eq!(keeper.step(s(t), true, true, false), None);
        }
        // Off: sent back, also when it comes again.
        assert_eq!(keeper.step(s(400), false, true, true), Some(false));
        assert_eq!(keeper.step(s(401), false, true, true), None);
        assert_eq!(keeper.step(s(403), false, true, true), Some(false));
        assert_eq!(keeper.step(s(404), false, true, false), None);
        // On again: at once.
        assert_eq!(keeper.step(s(500), true, true, false), Some(true));
    }

    #[tokio::test]
    async fn a_button_without_a_phone_says_so() {
        let error = PhoneMusic::none().press(PhoneKey::Play).await.unwrap_err();
        assert_eq!(error.kind(), "unavailable");
    }
}
