//! One media owner at a time (spec 06 section 7.3): when Spotify starts, a
//! playing YouTube video is paused, and when YouTube starts, playing Spotify
//! is paused. Both use the car's one media output, so they must not overlap.
//!
//! The two wrappers delegate every call to the player and then apply the rule
//! after a successful start or resume.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use carlink_core::ServiceResult;
use carlink_core::apps::{
    MusicItem, MusicKind, MusicPage, MusicTarget, NowPlaying, PickUp, SeekTo, VideoItem,
    VideoStatus, VideoTarget,
};
use carlink_core::services::{MusicPlayer, VideoPlayer};

use carlink_core::shutdown::Shutdown;
use tokio::sync::watch;

use crate::spotify::SpotifyPlayer;
use crate::youtube::YouTubePlayer;

/// Counts what the driver wants from the players: something else, or silence.
/// Music that was paused for a moment does not go on over that.
#[derive(Debug, Clone, Default)]
pub struct Wishes {
    count: Arc<AtomicU64>,
    /// The count when music was asked to move here from the phone, until it is here.
    moves: Arc<Mutex<Option<u64>>>,
}

impl Wishes {
    /// Another count than before says that there was a wish.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::SeqCst)
    }

    /// The driver chose who plays.
    pub fn note(&self) {
        self.count.fetch_add(1, Ordering::SeqCst);
    }

    /// Music is on its way here from the phone since this count; `None`: none is.
    pub fn moves_since(&self, count: Option<u64>) {
        *self.moves.lock().unwrap_or_else(PoisonError::into_inner) = count;
    }

    /// Music that begins here now was asked for before the last wish.
    fn is_late(&self) -> bool {
        let moves = *self.moves.lock().unwrap_or_else(PoisonError::into_inner);
        moves.is_some_and(|count| count != self.count())
    }

    /// Counts from the start of `work`, which can take seconds. What failed was
    /// no choice.
    pub(crate) async fn unless_failed<T>(
        &self,
        work: impl Future<Output = ServiceResult<T>>,
    ) -> ServiceResult<T> {
        self.note();
        let done = work.await;
        if done.is_err() {
            self.count.fetch_sub(1, Ordering::SeqCst);
        }
        done
    }
}

/// Whether the music plays, or does so in a moment unless it is paused.
pub(crate) async fn music_plays(music: &dyn MusicPlayer) -> ServiceResult<bool> {
    let now = music.now_playing().await?;
    Ok(now.is_some_and(|now| now.playing) || music.is_starting())
}

/// Spotify as the app sees it. Starting or resuming music pauses the video.
#[derive(Debug)]
pub struct FocusedMusic {
    music: Arc<SpotifyPlayer>,
    video: Arc<YouTubePlayer>,
    wishes: Wishes,
}

impl FocusedMusic {
    /// Wraps the two players.
    pub fn new(music: Arc<SpotifyPlayer>, video: Arc<YouTubePlayer>, wishes: Wishes) -> Self {
        Self {
            music,
            video,
            wishes,
        }
    }

    /// Pauses the video when it is playing.
    async fn yield_video(&self) {
        if let Ok(status) = self.video.status().await
            && status.playing
        {
            let _ = VideoPlayer::pause(self.video.as_ref()).await;
        }
    }
}

#[async_trait]
impl MusicPlayer for FocusedMusic {
    async fn search(
        &self,
        query: &str,
        kinds: &[MusicKind],
        limit: usize,
    ) -> ServiceResult<Vec<MusicItem>> {
        self.music.search(query, kinds, limit).await
    }

    async fn play(&self, target: MusicTarget) -> ServiceResult<MusicItem> {
        let item = self.wishes.unless_failed(self.music.play(target)).await?;
        self.yield_video().await;
        Ok(item)
    }

    async fn pause(&self) -> ServiceResult<()> {
        // Also when nothing is there to pause: silence is wanted.
        self.wishes.note();
        self.music.pause().await
    }

    async fn resume(&self) -> ServiceResult<()> {
        self.wishes.unless_failed(self.music.resume()).await?;
        self.yield_video().await;
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.music.is_connected()
    }

    fn is_starting(&self) -> bool {
        self.music.is_starting()
    }

    async fn pick_up(&self, music: PickUp) -> ServiceResult<()> {
        self.wishes.unless_failed(self.music.pick_up(music)).await?;
        self.yield_video().await;
        Ok(())
    }

    async fn restart(&self) -> ServiceResult<Option<PickUp>> {
        self.music.restart().await
    }

    async fn is_online(&self) -> bool {
        self.music.is_online().await
    }

    async fn next(&self) -> ServiceResult<()> {
        self.music.next().await
    }

    async fn previous(&self) -> ServiceResult<()> {
        self.music.previous().await
    }

    async fn seek(&self, to: SeekTo) -> ServiceResult<()> {
        self.music.seek(to).await
    }

    async fn queue(&self, target: MusicTarget) -> ServiceResult<MusicItem> {
        self.music.queue(target).await
    }

    async fn set_volume(&self, percent: u8) -> ServiceResult<()> {
        self.music.set_volume(percent).await
    }

    async fn now_playing(&self) -> ServiceResult<Option<NowPlaying>> {
        self.music.now_playing().await
    }

    async fn set_liked(&self, liked: bool) -> ServiceResult<()> {
        self.music.set_liked(liked).await
    }

    async fn set_shuffle(&self, on: bool) -> ServiceResult<()> {
        self.music.set_shuffle(on).await
    }

    async fn browse(&self, uri: &str) -> ServiceResult<MusicPage> {
        self.music.browse(uri).await
    }

    async fn radio(&self, uri: &str) -> ServiceResult<()> {
        self.wishes.unless_failed(self.music.radio(uri)).await?;
        self.yield_video().await;
        Ok(())
    }

    async fn picture(&self, url: &str) -> ServiceResult<Vec<u8>> {
        self.music.picture(url).await
    }
}

/// Pauses the video whenever the player in this process starts. The phone can
/// start it without any command from the car. Music of the phone that arrives after
/// the video was started stops instead; who moved it sees to that.
pub async fn yield_to_local(
    mut playing: watch::Receiver<bool>,
    video: Arc<dyn VideoPlayer>,
    wishes: Wishes,
    mut stop: Shutdown,
) {
    loop {
        tokio::select! {
            _ = stop.wait() => return,
            started = playing.wait_for(|on| *on) => {
                if started.is_err() {
                    return;
                }
            }
        }
        if !wishes.is_late()
            && let Ok(status) = video.status().await
            && status.playing
        {
            let _ = video.pause().await;
        }
        tokio::select! {
            _ = stop.wait() => return,
            stopped = playing.wait_for(|on| !*on) => {
                if stopped.is_err() {
                    return;
                }
            }
        }
    }
}

/// YouTube as the app sees it. Starting or resuming video pauses the music.
#[derive(Debug)]
pub struct FocusedVideo {
    video: Arc<YouTubePlayer>,
    music: Arc<SpotifyPlayer>,
    wishes: Wishes,
}

impl FocusedVideo {
    /// Wraps the two players.
    pub fn new(video: Arc<YouTubePlayer>, music: Arc<SpotifyPlayer>, wishes: Wishes) -> Self {
        Self {
            video,
            music,
            wishes,
        }
    }

    /// Pauses Spotify when it is playing.
    async fn yield_music(&self) {
        if let Ok(true) = music_plays(self.music.as_ref()).await {
            let _ = MusicPlayer::pause(self.music.as_ref()).await;
        }
    }
}

#[async_trait]
impl VideoPlayer for FocusedVideo {
    async fn search(&self, query: &str, limit: usize) -> ServiceResult<Vec<VideoItem>> {
        self.video.search(query, limit).await
    }

    async fn play(&self, target: VideoTarget) -> ServiceResult<VideoItem> {
        let item = self.wishes.unless_failed(self.video.play(target)).await?;
        self.yield_music().await;
        Ok(item)
    }

    async fn pause(&self) -> ServiceResult<()> {
        self.wishes.note();
        self.video.pause().await
    }

    async fn resume(&self) -> ServiceResult<()> {
        self.wishes.unless_failed(self.video.resume()).await?;
        self.yield_music().await;
        Ok(())
    }

    async fn set_muted(&self, muted: bool) -> ServiceResult<()> {
        self.video.set_muted(muted).await
    }

    async fn set_volume(&self, percent: u8) -> ServiceResult<()> {
        self.video.set_volume(percent).await
    }

    async fn seek(&self, to: SeekTo) -> ServiceResult<()> {
        self.video.seek(to).await
    }

    async fn next(&self) -> ServiceResult<()> {
        self.video.next().await
    }

    async fn previous(&self) -> ServiceResult<()> {
        self.video.previous().await
    }

    async fn back(&self) -> ServiceResult<bool> {
        self.video.back().await
    }

    async fn type_text(&self, text: &str) -> ServiceResult<()> {
        self.video.type_text(text).await
    }

    async fn leave_field(&self) -> ServiceResult<()> {
        self.video.leave_field().await
    }

    fn set_shorts_autoplay(&self, on: bool) {
        self.video.set_shorts_autoplay(on);
    }

    async fn set_fullscreen(&self, fullscreen: bool) -> ServiceResult<()> {
        self.video.set_fullscreen(fullscreen).await
    }

    async fn close(&self) -> ServiceResult<()> {
        self.video.close().await
    }

    async fn status(&self) -> ServiceResult<VideoStatus> {
        self.video.status().await
    }
}
