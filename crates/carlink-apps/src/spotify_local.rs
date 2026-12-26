//! The player on the Pi itself, as [`crate::spotify::SpotifyPlayer`] uses it.
//!
//! The Web API needs its own client ID and sign-in. An owner who only tapped
//! the car in the Spotify app has neither, and still wants the buttons on the
//! car screen to work. This module holds the interface of the local player and
//! the state that its events build up; it knows nothing of librespot, so it is
//! tested in every build. `connect.rs` implements it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::apps::{NowPlaying, RepeatMode};
use carlink_core::{ServiceError, ServiceResult};
use tokio::sync::watch;

use crate::spotify_pages::{Catalog, TrackRecord, is_list};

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
    /// Play a list from one of its songs on.
    PlayIn {
        /// The list.
        context: String,
        /// The song.
        uri: String,
    },
    /// Play an item from a position on: music of an earlier drive.
    PlayFrom {
        /// The list it was in, when it is known.
        context: Option<String>,
        /// The item.
        uri: String,
        /// Where in the item, ms.
        position_ms: u32,
    },
    /// Random order on or off.
    Shuffle(bool),
    /// Repeat the list, the song or nothing.
    Repeat(RepeatMode),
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
    /// It is silent and was told to play: a new connection takes the queue first. A pause
    /// now is heard, and nothing starts.
    fn is_starting(&self) -> bool {
        false
    }
    /// Whether it plays, for those who have to make room for it.
    fn playing(&self) -> watch::Receiver<bool>;
    /// Ends its connection and makes a new one. It is offline at once.
    fn restart(&self) {}
    /// Its connection for looking things up, while it is online.
    fn catalog(&self) -> Option<Arc<dyn Catalog>> {
        None
    }
    /// The list that is about to be started, to name it beside its songs.
    fn playing_list(&self, _list: Option<PlayedList>) {}
    /// A song was liked, or not any more.
    fn liked(&self, _uri: &str, _liked: bool) {}
    /// What another device of the same account plays, as Spotify last told.
    fn elsewhere(&self) -> Option<Elsewhere> {
        None
    }
    /// Loads this song, so that it can start at once. Nothing is heard of it.
    fn prepare(&self, _uri: &str) {}
    /// What plays without the internet.
    fn stock(&self) -> Stock {
        Stock::default()
    }
}

/// What another device of the account plays.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Elsewhere {
    /// The song or episode.
    pub uri: String,
    /// The list it is from.
    pub context_uri: Option<String>,
    /// It is not paused.
    pub playing: bool,
}

/// A song the player holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Loaded {
    /// `spotify:track:…`
    pub uri: String,
    /// Its name.
    pub title: String,
    /// It is there to its end.
    pub whole: bool,
}

/// The songs the player holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stock {
    /// The one that plays or is paused.
    pub playing: Option<Loaded>,
    /// The next ones, in their order.
    pub ahead: Vec<Loaded>,
    /// The connection is gone, and what was loaded is over.
    pub dry: bool,
}

impl Stock {
    /// Another song can follow without the internet.
    pub fn goes_on(&self) -> bool {
        self.ahead.iter().any(|song| song.whole)
    }

    /// This song is there to its end.
    pub fn has(&self, uri: &str) -> bool {
        let all = self.playing.iter().chain(&self.ahead);
        all.into_iter().any(|song| song.uri == uri && song.whole)
    }
}

/// The songs to go on with after the connection to Spotify is lost, until Spotify has
/// the queue again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coast {
    /// The list they are from.
    pub context: Option<String>,
    next: VecDeque<String>,
    /// Nothing more was there to play.
    pub dry: bool,
    /// The driver wanted silence while nothing played. It does not go on by itself.
    pub paused: bool,
}

impl Coast {
    /// Goes on with these songs of a list.
    pub fn new(context: Option<String>, next: Vec<String>) -> Self {
        Self {
            context,
            next: next.into(),
            dry: false,
            paused: false,
        }
    }

    /// The song that comes next, loaded or not.
    pub fn following(&self) -> Option<&String> {
        self.next.front()
    }

    /// The driver pauses. `ended` says that no song is there to go on with.
    pub fn pause(&mut self, ended: bool) {
        (self.dry, self.paused) = (ended, true);
    }

    /// The music ended for want of the internet, and nobody wanted that.
    pub fn is_missed(&self) -> bool {
        self.dry && !self.paused
    }

    /// This song is the next one.
    pub fn first(&mut self, uri: String) {
        self.next.push_front(uri);
    }

    /// Goes to the next song that is there to its end. Without one the player is dry, and
    /// the next song stays the next.
    pub fn advance(&mut self, stock: &Stock) -> Option<String> {
        self.paused = false;
        let whole = |uri: &String| stock.ahead.iter().any(|s| s.uri == *uri && s.whole);
        match self.next.iter().position(whole) {
            Some(at) => {
                self.dry = false;
                self.next.drain(..=at).next_back()
            }
            None => {
                self.dry = true;
                None
            }
        }
    }
}

/// A list that was started from the car.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayedList {
    /// Its page.
    pub uri: String,
    /// Its name.
    pub title: String,
    /// The songs known to be in it. Another song was started elsewhere.
    pub songs: Vec<String>,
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

/// Starts what a play command names and returns what plays then.
pub async fn play(player: &dyn LocalPlayer, command: LocalCommand) -> ServiceResult<NowPlaying> {
    let wanted = match &command {
        LocalCommand::Play(uri)
        | LocalCommand::PlayIn { uri, .. }
        | LocalCommand::PlayFrom { uri, .. } => Some(uri.clone()),
        _ => None,
    };
    let before = player.now().filter(|n| n.playing).and_then(|n| n.uri);
    player.send(command)?;
    let other = |n: &NowPlaying| n.uri != before || n.uri == wanted;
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

/// Goes on with the music after a start of the car, and waits until it plays: a player
/// whose connection has died still takes the command.
pub async fn go_on(player: &dyn LocalPlayer) -> ServiceResult<()> {
    let command = match player.now() {
        Some(_) => LocalCommand::Resume,
        None => LocalCommand::TakeOver,
    };
    pick_up(player, command).await
}

/// Starts music of an earlier drive. `Denied` when Spotify answers and plays nothing.
pub async fn pick_up(player: &dyn LocalPlayer, command: LocalCommand) -> ServiceResult<()> {
    player.send(command)?;
    if started(player, |_| true).await.is_some() {
        return Ok(());
    }
    if answers(player).await {
        Err(ServiceError::denied("Spotify does not play that"))
    } else {
        Err(ServiceError::timeout("Spotify does not answer"))
    }
}

/// Whether Spotify answers a question right now.
async fn answers(player: &dyn LocalPlayer) -> bool {
    let Some(catalog) = player.catalog() else {
        return false;
    };
    let answer = tokio::time::timeout(START_WAIT, catalog.played()).await;
    matches!(answer, Ok(Ok(_) | Err(ServiceError::NotFound(_))))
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
    shuffle: Option<bool>,
    repeat: RepeatMode,
    list: Option<PlayedList>,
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

    /// Random order was turned on or off.
    pub fn shuffled(&mut self, on: bool) -> Option<NowPlaying> {
        self.shuffle = Some(on);
        self.now()
    }

    /// The repeat mode changed: of the list, and of the song.
    pub fn repeated(&mut self, list: bool, song: bool) -> Option<NowPlaying> {
        self.repeat = match (list, song) {
            (_, true) => RepeatMode::One,
            (true, false) => RepeatMode::All,
            (false, false) => RepeatMode::Off,
        };
        self.now()
    }

    /// The list that is about to be started.
    pub fn playing_list(&mut self, list: Option<PlayedList>) {
        self.list = list;
    }

    /// A song was liked, or not any more.
    pub fn liked(&mut self, uri: &str, liked: bool) -> Option<NowPlaying> {
        let item = self.item.as_mut();
        item.filter(|i| i.uri.as_deref() == Some(uri))?.liked = Some(liked);
        self.now()
    }

    /// Whether `uri` is to start in random order: a list does when the last one
    /// did. The player forgets that with every new list and does not say so.
    pub fn shuffle_for(&mut self, uri: &str) -> bool {
        let on = self.shuffle == Some(true) && is_list(uri);
        self.shuffle = Some(on);
        on
    }

    /// Adds what the player's events do not tell, when that song is still
    /// loaded.
    pub fn learned(&mut self, track: &TrackRecord) -> Option<NowPlaying> {
        let item = self.item.as_mut();
        let item = item.filter(|i| i.uri.as_deref() == Some(&track.uri))?;
        let album = track.album.as_ref().filter(|a| !a.uri.is_empty());
        item.album_uri = album.map(|a| a.uri.clone());
        let names: Vec<&str> = track.artists.iter().map(|a| a.name.as_str()).collect();
        if item.artist.is_none() && !names.is_empty() {
            item.artist = Some(names.join(", "));
        }
        let artist = track.artists.first().filter(|a| !a.uri.is_empty());
        if item.artist_uri.is_none() {
            item.artist_uri = artist.map(|a| a.uri.clone());
        }
        if item.image_url.is_none() {
            item.image_url = album.and_then(|a| a.image.clone());
        }
        self.now()
    }

    /// Nothing is loaded any more, or another device took over.
    pub fn stopped(&mut self) {
        self.shuffle = None;
        self.repeat = RepeatMode::Off;
        self.list = None;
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
        now.shuffle = self.shuffle;
        now.repeat = Some(self.repeat);
        if let (Some(list), Some(uri)) = (&self.list, &now.uri)
            && list.songs.contains(uri)
        {
            now.context_title = Some(list.title.clone());
            now.context_uri = Some(list.uri.clone());
        }
        now.updated_unix_ms = carlink_core::time::unix_ms();
        Some(now)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    /// A player that does at once what it is told.
    pub(crate) struct FakeLocal {
        pub(crate) state: Mutex<Playback>,
        pub(crate) sent: Mutex<Vec<LocalCommand>>,
        /// `TakeOver`, `Resume` and `Play` have no effect.
        pub(crate) deaf: bool,
        pub(crate) offline: std::sync::atomic::AtomicBool,
        pub(crate) playing: watch::Sender<bool>,
        pub(crate) catalog: Option<Arc<dyn Catalog>>,
    }

    impl FakeLocal {
        pub(crate) fn new(deaf: bool) -> Self {
            Self {
                state: Mutex::default(),
                sent: Mutex::default(),
                deaf,
                offline: false.into(),
                playing: watch::channel(false).0,
                catalog: None,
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
                artist_uri: None,
                album_uri: None,
                shuffle: None,
                repeat: None,
                context_title: None,
                context_uri: None,
                image_url: Some("https://i.scdn.co/image/x".into()),
                duration_ms: Some(200_000),
                position_ms: None,
                playing: false,
                device: None,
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
            !self.offline.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn restart(&self) {
            self.offline
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.state.lock().unwrap().stopped();
        }

        fn now(&self) -> Option<NowPlaying> {
            self.state.lock().unwrap().now()
        }

        fn send(&self, command: LocalCommand) -> ServiceResult<()> {
            self.sent.lock().unwrap().push(command.clone());
            match command {
                LocalCommand::Play(uri) | LocalCommand::PlayIn { uri, .. } if !self.deaf => {
                    self.load(&uri, true);
                }
                LocalCommand::PlayFrom {
                    uri, position_ms, ..
                } if !self.deaf => {
                    self.load(&uri, true);
                    self.state.lock().unwrap().moved(position_ms, true);
                }
                LocalCommand::Shuffle(on) => {
                    self.state.lock().unwrap().shuffled(on);
                }
                LocalCommand::Repeat(mode) => {
                    let song = mode == RepeatMode::One;
                    let mut state = self.state.lock().unwrap();
                    state.repeated(mode != RepeatMode::Off, song);
                }
                LocalCommand::TakeOver if !self.deaf => self.load("spotify:track:taken", true),
                LocalCommand::Pause => {
                    self.state.lock().unwrap().moved(0, false);
                }
                LocalCommand::Resume if !self.deaf => {
                    self.state.lock().unwrap().moved(0, true);
                }
                _ => {}
            }
            Ok(())
        }

        fn playing(&self) -> watch::Receiver<bool> {
            self.playing.subscribe()
        }

        fn catalog(&self) -> Option<Arc<dyn Catalog>> {
            self.catalog.clone()
        }

        fn playing_list(&self, list: Option<PlayedList>) {
            self.state.lock().unwrap().playing_list(list);
        }

        fn liked(&self, uri: &str, liked: bool) {
            self.state.lock().unwrap().liked(uri, liked);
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
    fn what_the_events_lack_is_added_to_the_same_song_only() {
        let fake = FakeLocal::new(false);
        fake.load("spotify:track:a", true);
        let mut state = fake.state.into_inner().unwrap();
        let mut track = TrackRecord {
            uri: "spotify:track:a".into(),
            artists: vec![crate::spotify_pages::fake::artist("Tom")],
            album: Some(crate::spotify_pages::AlbumRecord {
                uri: "spotify:album:w".into(),
                ..Default::default()
            }),
            ..TrackRecord::default()
        };
        let now = state.learned(&track).unwrap();
        assert_eq!(now.album_uri.as_deref(), Some("spotify:album:w"));
        assert_eq!(now.artist.as_deref(), Some("Tom"));
        assert!(now.artist_uri.is_some());
        track.uri = "spotify:track:b".into();
        assert!(state.learned(&track).is_none());
    }

    #[test]
    fn without_a_connection_the_loaded_songs_play_in_their_order() {
        let song = |uri: &str, whole| Loaded {
            uri: uri.into(),
            whole,
            ..Loaded::default()
        };
        let stock = Stock {
            playing: Some(song("a", true)),
            ahead: vec![song("b", true), song("c", true), song("d", false)],
            dry: false,
        };
        assert!(stock.has("a") && !stock.has("d") && stock.goes_on());
        let next = ["b", "c", "d", "e"].map(String::from).to_vec();
        let mut coast = Coast::new(Some("list".into()), next);
        assert_eq!(coast.advance(&stock).as_deref(), Some("b"));
        assert_eq!(coast.advance(&stock).as_deref(), Some("c"));
        // Half a song is no song. It is the first one when the connection is back.
        assert_eq!(coast.advance(&stock), None);
        assert!(coast.dry);
        assert_eq!(coast.following().map(String::as_str), Some("d"));
        // A pause is no music that is missed, until the driver goes on.
        assert!(coast.is_missed());
        coast.pause(true);
        assert!(coast.dry && !coast.is_missed());
        assert_eq!(coast.advance(&stock), None);
        assert!(coast.is_missed());
        // A song that cannot be had at all is left out.
        let mut coast = Coast::new(None, vec!["x".into(), "c".into(), "d".into()]);
        assert_eq!(coast.advance(&stock).as_deref(), Some("c"));
        assert_eq!(coast.following().map(String::as_str), Some("d"));
    }

    #[test]
    fn random_order_stays_for_lists() {
        let list = "spotify:collection";
        let mut state = Playback::default();
        assert!(!state.shuffle_for(list));
        state.shuffled(true);
        assert!(state.shuffle_for(list));
        assert!(!state.shuffle_for("spotify:search:x"));
        assert!(!state.shuffle_for(list));
    }

    #[test]
    fn searches_are_translated() {
        assert_eq!(
            search_uri("  never gonna/give "),
            "spotify:search:never+gonna%2Fgive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn starting_waits_for_the_player_and_says_when_nothing_comes() {
        let fake = FakeLocal::new(false);
        let start = || LocalCommand::Play("spotify:track:a".into());
        let now = play(&fake, start()).await.unwrap();
        assert_eq!(now.uri.as_deref(), Some("spotify:track:a"));
        fake.send(LocalCommand::Pause).unwrap();
        resume(&fake).await.unwrap();
        assert_eq!(
            fake.sent.lock().unwrap().last(),
            Some(&LocalCommand::Resume)
        );

        let deaf = FakeLocal::new(true);
        assert!(play(&deaf, start()).await.is_err());
        assert!(resume(&deaf).await.is_err());
        assert_eq!(
            deaf.sent.lock().unwrap().last(),
            Some(&LocalCommand::TakeOver)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn music_of_the_last_drive_counts_only_once_it_plays() {
        use crate::spotify_pages::fake::FakeCatalog;
        let from = || LocalCommand::PlayFrom {
            context: None,
            uri: "spotify:track:a".into(),
            position_ms: 5_000,
        };
        // The song is still loaded, and the connection is dead.
        let mut dead = FakeLocal::new(true);
        dead.load("spotify:track:a", false);
        assert_eq!(go_on(&dead).await.unwrap_err().kind(), "timeout");
        let told = dead.sent.lock().unwrap().last().cloned();
        assert_eq!(told, Some(LocalCommand::Resume));
        assert_eq!(pick_up(&dead, from()).await.unwrap_err().kind(), "timeout");
        // Spotify answers and does not play it.
        dead.catalog = Some(Arc::new(FakeCatalog::default()));
        assert_eq!(pick_up(&dead, from()).await.unwrap_err().kind(), "denied");

        let good = FakeLocal::new(false);
        go_on(&good).await.unwrap();
        good.send(LocalCommand::Pause).unwrap();
        go_on(&good).await.unwrap();
        pick_up(&good, from()).await.unwrap();
        assert!(good.now().unwrap().playing);
    }
}
