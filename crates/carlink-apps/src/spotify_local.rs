//! The player on the Pi itself, as [`crate::spotify::SpotifyPlayer`] uses it.
//!
//! The Web API needs its own client ID and sign-in. An owner who only tapped
//! the car in the Spotify app has neither, and still wants the buttons on the
//! car screen to work. This module holds the interface of the local player and
//! the state that its events build up; it knows nothing of librespot, so it is
//! tested in every build. `connect.rs` implements it.

use std::time::{Duration, Instant};

use carlink_core::apps::NowPlaying;
use carlink_core::{ServiceError, ServiceResult};
use tokio::sync::watch;

/// How long a player may take to start what it was asked for.
const START_WAIT: Duration = Duration::from_secs(8);

/// How often it is asked whether it started.
const START_POLL: Duration = Duration::from_millis(100);

/// What the local player can be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCommand {
    /// Go on with the paused item.
    Resume,
    /// Pause.
    Pause,
    /// Next item.
    Next,
    /// Previous item, or back to the start of this one.
    Previous,
    /// Go to this position, ms.
    Seek(u32),
    /// Volume, percent.
    Volume(u8),
    /// Play a `spotify:` URI (an item, a list or a search).
    Play(String),
    /// Take over what the account plays on another device.
    TakeOver,
}

/// The Connect device in this process.
pub trait LocalPlayer: Send + Sync {
    /// `true` while it is signed in and connected to Spotify.
    fn online(&self) -> bool;
    /// What it has loaded; `None` while another device, or nothing, plays.
    fn now(&self) -> Option<NowPlaying>;
    /// Hands a command to the player and returns at once.
    fn send(&self, command: LocalCommand) -> ServiceResult<()>;
    /// Whether it plays, for those who have to make room for it.
    fn playing(&self) -> watch::Receiver<bool>;
}

/// Waits until the player plays something that `accept` agrees with.
async fn started(
    player: &dyn LocalPlayer,
    accept: impl Fn(&NowPlaying) -> bool,
) -> Option<NowPlaying> {
    let deadline = tokio::time::Instant::now() + START_WAIT;
    loop {
        if let Some(now) = player.now().filter(|n| n.playing && accept(n)) {
            return Some(now);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(START_POLL).await;
    }
}

/// Starts `uri` and returns what plays then.
pub async fn play(player: &dyn LocalPlayer, uri: &str) -> ServiceResult<NowPlaying> {
    let before = player.now().filter(|n| n.playing).and_then(|n| n.uri);
    player.send(LocalCommand::Play(uri.to_string()))?;
    let other = |n: &NowPlaying| n.uri != before || n.uri.as_deref() == Some(uri);
    match started(player, other).await {
        Some(now) => Ok(now),
        // The same song may be the answer again.
        None => player
            .now()
            .filter(|n| n.playing)
            .ok_or_else(|| ServiceError::timeout("Spotify did not start that")),
    }
}

/// Goes on with the music: the loaded item, or what the account last played.
pub async fn resume(player: &dyn LocalPlayer) -> ServiceResult<()> {
    if player.now().is_some() {
        return player.send(LocalCommand::Resume);
    }
    player.send(LocalCommand::TakeOver)?;
    started(player, |_| true).await.map(drop).ok_or_else(|| {
        ServiceError::unavailable("Nothing to continue: start music in the Spotify app")
    })
}

/// The context that plays the results of a search.
pub fn search_uri(query: &str) -> String {
    let words: Vec<String> = query.split_whitespace().map(crate::uri::enc).collect();
    format!("spotify:search:{}", words.join("+"))
}

/// What the player's events add up to.
#[derive(Debug, Default)]
pub struct Playback {
    item: Option<NowPlaying>,
    /// When `position_ms` of the item was true.
    at: Option<Instant>,
    volume_pct: Option<u8>,
}

impl Playback {
    /// Another item was loaded; it does not play yet.
    pub fn loaded(&mut self, item: NowPlaying) {
        self.item = Some(item);
        self.at = None;
    }

    /// The player plays or pauses at a position. Returns the new state when an
    /// item is loaded.
    pub fn moved(&mut self, position_ms: u32, playing: bool) -> Option<NowPlaying> {
        let item = self.item.as_mut()?;
        item.position_ms = Some(u64::from(position_ms));
        item.playing = playing;
        self.at = Some(Instant::now());
        self.now()
    }

    /// The position changed; whether it plays did not.
    pub fn sought(&mut self, position_ms: u32) -> Option<NowPlaying> {
        let playing = self.item.as_ref()?.playing;
        self.moved(position_ms, playing)
    }

    /// The volume changed; `u16::MAX` is full.
    pub fn volume(&mut self, volume: u16) {
        self.volume_pct = Some((f64::from(volume) * 100.0 / f64::from(u16::MAX)).round() as u8);
    }

    /// Nothing is loaded any more, or another device took over.
    pub fn stopped(&mut self) {
        self.item = None;
        self.at = None;
    }

    /// The state with the position as it is at this moment.
    pub fn now(&self) -> Option<NowPlaying> {
        let mut now = self.item.clone()?;
        if let (true, Some(at), Some(position)) = (now.playing, self.at, now.position_ms) {
            let position = position + at.elapsed().as_millis() as u64;
            now.position_ms = Some(position.min(now.duration_ms.unwrap_or(u64::MAX)));
        }
        now.volume_pct = self.volume_pct;
        now.updated_unix_ms = carlink_core::time::unix_ms();
        Some(now)
    }
}

/// `u16::MAX` is full volume for the player.
pub fn volume_steps(percent: u8) -> u16 {
    (u32::from(percent.min(100)) * u32::from(u16::MAX) / 100) as u16
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    /// A player that does at once what it is told.
    pub(crate) struct FakeLocal {
        pub(crate) state: Mutex<Playback>,
        pub(crate) sent: Mutex<Vec<LocalCommand>>,
        /// `TakeOver` and `Play` have no effect.
        pub(crate) deaf: bool,
        pub(crate) playing: watch::Sender<bool>,
    }

    impl FakeLocal {
        pub(crate) fn new(deaf: bool) -> Self {
            Self {
                state: Mutex::default(),
                sent: Mutex::default(),
                deaf,
                playing: watch::channel(false).0,
            }
        }

        pub(crate) fn load(&self, uri: &str, playing: bool) {
            let mut state = self.state.lock().unwrap();
            state.loaded(NowPlaying {
                source: carlink_core::apps::MediaSource::Spotify,
                title: format!("title of {uri}"),
                artist: None,
                album: None,
                uri: Some(uri.into()),
                image_url: Some("https://i.scdn.co/image/x".into()),
                duration_ms: Some(200_000),
                position_ms: None,
                playing: false,
                volume_pct: None,
                liked: None,
                updated_unix_ms: 0,
            });
            state.moved(0, playing);
            drop(state);
            self.playing.send_replace(playing);
        }
    }

    impl LocalPlayer for FakeLocal {
        fn online(&self) -> bool {
            true
        }

        fn now(&self) -> Option<NowPlaying> {
            self.state.lock().unwrap().now()
        }

        fn send(&self, command: LocalCommand) -> ServiceResult<()> {
            self.sent.lock().unwrap().push(command.clone());
            match command {
                LocalCommand::Play(uri) if !self.deaf => self.load(&uri, true),
                LocalCommand::TakeOver if !self.deaf => self.load("spotify:track:taken", true),
                LocalCommand::Pause => {
                    self.state.lock().unwrap().moved(0, false);
                }
                LocalCommand::Resume => {
                    self.state.lock().unwrap().moved(0, true);
                }
                _ => {}
            }
            Ok(())
        }

        fn playing(&self) -> watch::Receiver<bool> {
            self.playing.subscribe()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeLocal;
    use super::*;

    #[test]
    fn the_position_runs_on_only_while_it_plays() {
        let fake = FakeLocal::new(false);
        fake.load("spotify:track:a", false);
        let mut state = fake.state.into_inner().unwrap();
        state.moved(5_000, false);
        state.at = Instant::now().checked_sub(Duration::from_secs(3));
        assert_eq!(state.now().unwrap().position_ms, Some(5_000));
        state.moved(5_000, true);
        state.at = Instant::now().checked_sub(Duration::from_secs(3));
        assert!(state.now().unwrap().position_ms.unwrap() >= 8_000);
        // Never past the end.
        state.sought(199_999);
        state.at = Instant::now().checked_sub(Duration::from_secs(3));
        assert_eq!(state.now().unwrap().position_ms, Some(200_000));
        state.volume(u16::MAX / 2);
        assert_eq!(state.now().unwrap().volume_pct, Some(50));
        state.stopped();
        assert!(state.now().is_none());
        assert!(state.moved(1, true).is_none());
    }

    #[test]
    fn volumes_and_searches_are_translated() {
        assert_eq!(volume_steps(0), 0);
        assert_eq!(volume_steps(100), u16::MAX);
        assert_eq!(volume_steps(200), u16::MAX);
        assert_eq!(
            search_uri("  never gonna/give "),
            "spotify:search:never+gonna%2Fgive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn starting_waits_for_the_player_and_says_when_nothing_comes() {
        let fake = FakeLocal::new(false);
        let now = play(&fake, "spotify:track:a").await.unwrap();
        assert_eq!(now.uri.as_deref(), Some("spotify:track:a"));
        fake.send(LocalCommand::Pause).unwrap();
        resume(&fake).await.unwrap();
        assert_eq!(
            fake.sent.lock().unwrap().last(),
            Some(&LocalCommand::Resume)
        );

        let deaf = FakeLocal::new(true);
        assert!(play(&deaf, "spotify:track:a").await.is_err());
        assert!(resume(&deaf).await.is_err());
        assert_eq!(
            deaf.sent.lock().unwrap().last(),
            Some(&LocalCommand::TakeOver)
        );
    }
}
