//! Play, pause and skip from the car's buttons, whoever is playing.

use std::sync::Arc;

use carlink_core::{AppId, MusicPlayer, SeekTo, ServiceResult, VideoPlayer};

use crate::hub::{Hub, Snapshot};

/// The player the car's buttons act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Music,
    Video,
}

/// The player in front; with neither in front, the one that plays.
pub fn owner(state: &Snapshot) -> Owner {
    match state.front() {
        AppId::YouTube if state.video.open => Owner::Video,
        AppId::Spotify => Owner::Music,
        _ if state.video.open && (state.video.playing || state.now.is_none()) => Owner::Video,
        _ => Owner::Music,
    }
}

fn is_playing(state: &Snapshot) -> bool {
    match owner(state) {
        Owner::Video => state.video.playing,
        Owner::Music => state.now.as_ref().is_some_and(|n| n.playing),
    }
}

/// Both players.
#[derive(Clone)]
pub struct Media {
    pub hub: Arc<Hub>,
    pub music: Arc<dyn MusicPlayer>,
    pub video: Arc<dyn VideoPlayer>,
}

impl Media {
    fn owner(&self) -> Owner {
        self.hub.read(owner)
    }

    pub async fn toggle(&self) -> ServiceResult<()> {
        if self.hub.read(is_playing) {
            self.pause().await
        } else {
            self.resume().await
        }
    }

    pub async fn pause(&self) -> ServiceResult<()> {
        match self.owner() {
            Owner::Music => self.music.pause().await,
            Owner::Video => self.video.pause().await,
        }
    }

    pub async fn resume(&self) -> ServiceResult<()> {
        match self.owner() {
            Owner::Music => self.music.resume().await,
            Owner::Video => self.video.resume().await,
        }
    }

    pub async fn next(&self) -> ServiceResult<()> {
        match self.owner() {
            Owner::Music => self.music.next().await,
            Owner::Video => self.video.next().await,
        }
    }

    pub async fn previous(&self) -> ServiceResult<()> {
        match self.owner() {
            Owner::Music => self.music.previous().await,
            Owner::Video => self.video.previous().await,
        }
    }

    pub async fn seek(&self, to: SeekTo) -> ServiceResult<()> {
        match self.owner() {
            Owner::Music => self.music.seek(to).await,
            Owner::Video => self.video.seek(to).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::VideoStatus;

    fn state(front: AppId, open: bool, playing: bool) -> Snapshot {
        Snapshot {
            foreground: Some(front),
            video: VideoStatus {
                open,
                playing,
                ..VideoStatus::default()
            },
            ..Snapshot::default()
        }
    }

    #[test]
    fn the_player_in_front_wins_then_the_one_that_plays() {
        assert_eq!(owner(&state(AppId::YouTube, true, false)), Owner::Video);
        assert_eq!(owner(&state(AppId::Spotify, true, true)), Owner::Music);
        assert_eq!(owner(&state(AppId::Waze, true, true)), Owner::Video);
        assert_eq!(owner(&state(AppId::Waze, false, false)), Owner::Music);
    }
}
