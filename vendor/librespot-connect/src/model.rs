use crate::{
    core::dealer::protocol::SkipTo,
    protocol::{
        context_page::ContextPage, context_player_options::ContextPlayerOptionOverrides,
        player::ProvidedTrack,
    },
};

use std::ops::Deref;

/// Request for loading playback
#[derive(Debug, Clone)]
pub struct LoadRequest {
    pub(super) context: PlayContext,
    pub(super) options: LoadRequestOptions,
}

impl Deref for LoadRequest {
    type Target = LoadRequestOptions;

    fn deref(&self) -> &Self::Target {
        &self.options
    }
}

#[derive(Debug, Clone)]
pub(super) enum PlayContext {
    Uri(String),
    Tracks(Vec<String>),
}

/// The parameters for creating a load request
#[derive(Debug, Default, Clone)]
pub struct LoadRequestOptions {
    /// Whether the given tracks should immediately start playing, or just be initially loaded.
    pub start_playing: bool,
    /// Start the playback at a specific point of the track.
    ///
    /// The provided value is used as milliseconds. Providing a value greater
    /// than the track duration will start the track at the beginning.
    pub seek_to: u32,
    /// Options that decide how the context starts playing
    pub context_options: Option<LoadContextOptions>,
    /// Decides the starting position in the given context.
    ///
    /// If the provided item doesn't exist or is out of range,
    /// the playback starts at the beginning of the context.
    ///
    /// If `None` is provided and `shuffle` is `true`, a random track is played, otherwise the first
    pub playing_track: Option<PlayingTrack>,
}

/// The options which decide how the playback is started
///
/// Separated into an `enum` to exclude the other variants from being used
/// simultaneously, as they are not compatible.
#[derive(Debug, Clone)]
pub enum LoadContextOptions {
    /// Starts the context with options
    Options(Options),
    /// Starts the playback as the autoplay variant of the context
    ///
    /// This is the same as finishing a context and
    /// automatically continuing playback of similar tracks
    Autoplay,
}

/// The available options that indicate how to start the context
#[derive(Debug, Default, Clone)]
pub struct Options {
    /// Start the context in shuffle mode
    pub shuffle: bool,
    /// Start the context in repeat mode
    pub repeat: bool,
    /// Start the context, repeating the first track until skipped or manually disabled
    pub repeat_track: bool,
}

impl From<ContextPlayerOptionOverrides> for Options {
    fn from(value: ContextPlayerOptionOverrides) -> Self {
        Self {
            shuffle: value.shuffling_context.unwrap_or_default(),
            repeat: value.repeating_context.unwrap_or_default(),
            repeat_track: value.repeating_track.unwrap_or_default(),
        }
    }
}

impl LoadRequest {
    /// Create a load request from a `context_uri`
    ///
    /// For supported `context_uri` see [`SpClient::get_context`](librespot_core::spclient::SpClient::get_context)
    ///
    /// Equivalent to using [`/me/player/play`](https://developer.spotify.com/documentation/web-api/reference/start-a-users-playback)
    /// and providing `context_uri`
    pub fn from_context_uri(context_uri: String, options: LoadRequestOptions) -> Self {
        Self {
            context: PlayContext::Uri(context_uri),
            options,
        }
    }

    /// Create a load request from a set of `tracks`
    ///
    /// Equivalent to using [`/me/player/play`](https://developer.spotify.com/documentation/web-api/reference/start-a-users-playback)
    /// and providing `uris`
    pub fn from_tracks(tracks: Vec<String>, options: LoadRequestOptions) -> Self {
        Self {
            context: PlayContext::Tracks(tracks),
            options,
        }
    }
}

/// An item that represent a track to play
#[derive(Debug, Clone)]
pub enum PlayingTrack {
    /// Represent the track at a given index.
    Index(u32),
    /// Represent the uri of a track.
    Uri(String),
    #[doc(hidden)]
    /// Represent an internal identifier from spotify.
    ///
    /// The internal identifier is not the id contained in the uri. And rather
    /// an unrelated id probably unique in spotify's internal database. But that's
    /// just speculation.
    ///
    /// This identifier is not available by any public api. It's used for varies in
    /// any spotify client, like sorting, displaying which track is currently played
    /// and skipping to a track. Mobile uses it pretty intensively but also web and
    /// desktop seem to make use of it.
    Uid(String),
}

/// Everything a command says about the track it wants to play.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct WantedTrack {
    pub uri: Option<String>,
    pub uid: Option<String>,
    pub index: Option<usize>,
}

impl From<PlayingTrack> for WantedTrack {
    fn from(value: PlayingTrack) -> Self {
        let mut wanted = Self::default();
        match value {
            PlayingTrack::Index(index) => wanted.index = Some(index as usize),
            PlayingTrack::Uri(uri) => wanted.uri = Some(uri),
            PlayingTrack::Uid(uid) => wanted.uid = Some(uid),
        }
        wanted
    }
}

impl WantedTrack {
    /// `pages` are the ones the command carried. They name the track when the command
    /// itself only has its uid or its place in the page.
    pub fn from_command(skip_to: SkipTo, pages: &[ContextPage]) -> Option<Self> {
        let mut wanted = Self {
            uri: skip_to.track_uri.filter(|uri| !uri.is_empty()),
            uid: skip_to.track_uid.filter(|uid| !uid.is_empty()),
            index: skip_to.track_index.map(|i| i as usize),
        };

        if wanted.uri.is_none() {
            let sent = match (&wanted.uid, wanted.index, pages) {
                (Some(_), _, _) => pages
                    .iter()
                    .flat_map(|p| &p.tracks)
                    .find(|t| t.uid == wanted.uid),
                (None, Some(index), [page]) => page.tracks.get(index),
                _ => None,
            };
            if let Some(track) = sent {
                wanted.uri = track.uri.clone().filter(|uri| !uri.is_empty());
                wanted.uid = track.uid.clone().filter(|uid| !uid.is_empty());
            }
        }

        (wanted != Self::default()).then_some(wanted)
    }

    fn is(&self, track: &ProvidedTrack) -> bool {
        match (&self.uri, &self.uid) {
            (Some(uri), _) => &track.uri == uri,
            (None, Some(uid)) => &track.uid == uid,
            (None, None) => false,
        }
    }

    /// Where the track is. The index counts by itself only when nothing else is known,
    /// otherwise it just tells the copies of a track apart.
    pub fn position_in(&self, tracks: &[ProvidedTrack]) -> Option<usize> {
        let by_index = self.index.filter(|i| *i < tracks.len());
        if self.uri.is_none() && self.uid.is_none() {
            return by_index;
        }

        tracks
            .iter()
            .position(|t| self.is(t) && Some(&t.uid) == self.uid.as_ref())
            .or(by_index.filter(|i| self.is(&tracks[*i])))
            .or_else(|| tracks.iter().position(|t| self.is(t)))
    }
}

#[derive(Debug)]
pub(super) enum SpircPlayStatus {
    Stopped,
    LoadingPlay {
        position_ms: u32,
    },
    LoadingPause {
        position_ms: u32,
    },
    Playing {
        nominal_start_time: i64,
        preloading_of_next_track_triggered: bool,
    },
    Paused {
        position_ms: u32,
        preloading_of_next_track_triggered: bool,
    },
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::protocol::context_track::ContextTrack;

    fn loaded(tracks: &[(&str, &str)]) -> Vec<ProvidedTrack> {
        tracks
            .iter()
            .map(|(uri, uid)| ProvidedTrack {
                uri: uri.to_string(),
                uid: uid.to_string(),
                ..Default::default()
            })
            .collect()
    }

    fn page(tracks: &[(&str, &str)]) -> ContextPage {
        ContextPage {
            tracks: tracks
                .iter()
                .map(|(uri, uid)| ContextTrack {
                    uri: Some(uri.to_string()),
                    uid: Some(uid.to_string()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn skip_to(uri: Option<&str>, uid: Option<&str>, index: Option<u32>) -> SkipTo {
        SkipTo {
            track_uri: uri.map(Into::into),
            track_uid: uid.map(Into::into),
            track_index: index,
        }
    }

    fn wanted(uri: Option<&str>, uid: Option<&str>, index: Option<u32>) -> WantedTrack {
        WantedTrack::from_command(skip_to(uri, uid, index), &[]).unwrap()
    }

    #[test]
    fn a_track_that_is_not_loaded_is_not_the_first_one() {
        let tracks = loaded(&[("a", "1"), ("b", "2")]);
        assert_eq!(wanted(Some("z"), None, None).position_in(&tracks), None);
        assert_eq!(wanted(Some("z"), None, Some(0)).position_in(&tracks), None);
        assert_eq!(wanted(None, Some("9"), Some(1)).position_in(&tracks), None);
        assert_eq!(wanted(None, None, Some(2)).position_in(&tracks), None);
    }

    #[test]
    fn the_track_counts_more_than_its_index() {
        let tracks = loaded(&[("a", "1"), ("b", "2"), ("c", "3")]);
        let by_uri = wanted(Some("c"), None, Some(0));
        assert_eq!(by_uri.position_in(&tracks), Some(2));
        let by_uid = wanted(None, Some("2"), Some(0));
        assert_eq!(by_uid.position_in(&tracks), Some(1));
        let by_index = wanted(None, None, Some(1));
        assert_eq!(by_index.position_in(&tracks), Some(1));
        let foreign_uid = wanted(Some("b"), Some("x"), None);
        assert_eq!(foreign_uid.position_in(&tracks), Some(1));
    }

    #[test]
    fn copies_of_a_track_are_told_apart() {
        let tracks = loaded(&[("a", "1"), ("b", "2"), ("a", "3"), ("a", "4")]);
        let any = wanted(Some("a"), None, None);
        assert_eq!(any.position_in(&tracks), Some(0));
        let by_index = wanted(Some("a"), None, Some(2));
        assert_eq!(by_index.position_in(&tracks), Some(2));
        let by_uid = wanted(Some("a"), Some("4"), Some(2));
        assert_eq!(by_uid.position_in(&tracks), Some(3));
    }

    #[test]
    fn the_page_of_the_command_names_the_track() {
        let pages = [page(&[("c", "7"), ("a", "8")])];
        let by_uid = WantedTrack::from_command(skip_to(None, Some("8"), None), &pages).unwrap();
        assert_eq!(by_uid.uri.as_deref(), Some("a"));

        // the page is sorted differently than the list
        let by_index = WantedTrack::from_command(skip_to(None, None, Some(0)), &pages).unwrap();
        let tracks = loaded(&[("a", "1"), ("b", "2"), ("c", "3")]);
        assert_eq!(by_index.position_in(&tracks), Some(2));

        let two = [page(&[("a", "1")]), page(&[("b", "2")])];
        let by_uid = WantedTrack::from_command(skip_to(None, Some("2"), Some(0)), &two).unwrap();
        assert_eq!(by_uid.uri.as_deref(), Some("b"));
    }

    #[test]
    fn empty_fields_say_nothing() {
        let some = WantedTrack::from_command(skip_to(Some(""), Some("2"), None), &[]).unwrap();
        assert_eq!((some.uri, some.uid.as_deref()), (None, Some("2")));
        let none = WantedTrack::from_command(skip_to(Some(""), Some(""), None), &[]);
        assert_eq!(none, None);
    }
}
