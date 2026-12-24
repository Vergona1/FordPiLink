//! [`Catalog`] on the librespot session. Only compiled with the cargo feature
//! `librespot`.
//!
//! **Never run against Spotify.** Written from the librespot 0.8.0 sources: the
//! same requests as librespot's own, but songs, albums and artists are asked
//! for many at a time. The records are read field by field: what is missing
//! stays empty and never costs the rest.

use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::apps::MusicPage;
use carlink_core::{ServiceError, ServiceResult};
use futures_util::StreamExt;
use futures_util::stream;
use librespot_core::error::ErrorKind;
use librespot_core::{Error, Session, SpotifyId, SpotifyUri};
use librespot_protocol::context::Context;
use librespot_protocol::extended_metadata::{BatchedEntityRequest, EntityRequest, ExtensionQuery};
use librespot_protocol::extension_kind::ExtensionKind;
use librespot_protocol::metadata as wire;
use librespot_protocol::playlist4_external::{ListAttributes, SelectedListContent};
use protobuf::Message;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::spotify_pages::{
    AlbumRecord, ArtistRecord, ArtistRef, Catalog, ContextRecord, ITEM_COVER, ListRecord,
    TrackRecord, best_picture, picture_url, plain_uri,
};
use crate::spotify_pictures::picture_address;

/// Records in one request.
const BATCH: usize = 50;
/// Requests at the same time.
const SIDE_BY_SIDE: usize = 6;
/// Playlists read from the library.
const MAX_LISTS: usize = 200;
/// Longest time for what the playing song lacks.
const LOOKUP_TIME: Duration = Duration::from_secs(8);

/// The session, asked on the runtime of the device thread.
pub(crate) struct SessionCatalog {
    session: Session,
    runtime: Handle,
}

/// A request that ends when nobody waits for it any more.
struct Job<T>(JoinHandle<T>);

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn in_words(e: &Error) -> ServiceError {
    match e.kind {
        ErrorKind::NotFound => ServiceError::not_found("Spotify does not have that"),
        ErrorKind::ResourceExhausted => ServiceError::unavailable("Spotify asks to wait a moment"),
        _ => ServiceError::unavailable("Spotify did not answer"),
    }
}

impl SessionCatalog {
    /// To be called on the device thread.
    pub(crate) fn new(session: Session) -> Self {
        Self {
            session,
            runtime: Handle::current(),
        }
    }

    /// The URI librespot knows a context by.
    pub(crate) fn context_uri(&self, uri: &str) -> String {
        if uri == MusicPage::LIKED {
            format!("spotify:user:{}:collection", self.session.username())
        } else {
            uri.to_string()
        }
    }

    /// The song with its album, which the player's own events do not name.
    pub(crate) async fn playing_track(&self, uri: String) -> Option<TrackRecord> {
        let asked = [uri];
        let found = tokio::time::timeout(LOOKUP_TIME, self.tracks(&asked)).await;
        found.ok()?.ok()?.into_iter().next()
    }

    async fn ask<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> ServiceResult<T> {
        let mut job = Job(self.runtime.spawn(work));
        match (&mut job.0).await {
            Ok(Ok(got)) => Ok(got),
            Ok(Err(e)) => {
                // Only the kind: the text can name the account.
                tracing::debug!(kind = ?e.kind, "Spotify request failed");
                Err(in_words(&e))
            }
            Err(_) => Err(ServiceError::unavailable("Spotify is not connected")),
        }
    }

    /// Records of one kind, each with the URI it was asked by.
    async fn records<M: Message>(
        &self,
        kind: ExtensionKind,
        uris: &[String],
    ) -> ServiceResult<Vec<(String, M)>> {
        let session = self.session.clone();
        let batches: Vec<Vec<String>> = uris.chunks(BATCH).map(<[String]>::to_vec).collect();
        let raw = self
            .ask(async move {
                let answers: Vec<_> = stream::iter(batches)
                    .map(|uris| batch(session.clone(), kind, uris))
                    .buffered(SIDE_BY_SIDE)
                    .collect()
                    .await;
                let mut found = Vec::new();
                let mut failed = None;
                for answer in answers {
                    match answer {
                        Ok(some) => found.extend(some),
                        Err(e) => failed = Some(e),
                    }
                }
                match failed {
                    Some(e) if found.is_empty() => Err(e),
                    _ => Ok(found),
                }
            })
            .await?;
        Ok(raw
            .into_iter()
            .filter_map(|(uri, bytes)| Some((uri, M::parse_from_bytes(&bytes).ok()?)))
            .collect())
    }
}

/// Many records in one request, or one by one when Spotify refuses that.
async fn batch(
    session: Session,
    kind: ExtensionKind,
    uris: Vec<String>,
) -> Result<Vec<(String, Vec<u8>)>, Error> {
    let together = request(&session, kind, &uris).await;
    let alone = match &together {
        Ok(found) => found.is_empty(),
        Err(e) => !matches!(
            e.kind,
            ErrorKind::Unavailable | ErrorKind::DeadlineExceeded | ErrorKind::ResourceExhausted
        ),
    };
    if !alone || uris.len() < 2 {
        return together;
    }
    let single = uris.into_iter().map(|uri| {
        let session = session.clone();
        async move { request(&session, kind, &[uri]).await.unwrap_or_default() }
    });
    let found: Vec<_> = stream::iter(single).buffered(SIDE_BY_SIDE).collect().await;
    Ok(found.into_iter().flatten().collect())
}

async fn request(
    session: &Session,
    kind: ExtensionKind,
    uris: &[String],
) -> Result<Vec<(String, Vec<u8>)>, Error> {
    let entity = |uri: &String| EntityRequest {
        entity_uri: uri.clone(),
        query: vec![ExtensionQuery {
            extension_kind: kind.into(),
            ..ExtensionQuery::default()
        }],
        ..EntityRequest::default()
    };
    let asked = BatchedEntityRequest {
        entity_request: uris.iter().map(entity).collect(),
        ..BatchedEntityRequest::default()
    };
    let answer = session.spclient().get_extended_metadata(asked).await?;
    let data = answer
        .extended_metadata
        .into_iter()
        .flat_map(|of_kind| of_kind.extension_data);
    Ok(data
        .filter_map(|mut one| {
            let value = one.extension_data.take()?.value;
            let uri = match uris {
                [only] if one.entity_uri.is_empty() => only.clone(),
                _ => one.entity_uri,
            };
            (!value.is_empty()).then_some((uri, value))
        })
        .collect())
}

fn uri_of(kind: &str, gid: &[u8]) -> Option<String> {
    let id = SpotifyId::from_raw(gid).ok()?.to_base62().ok()?;
    Some(format!("spotify:{kind}:{id}"))
}

fn artist_refs(artists: &[wire::Artist]) -> Vec<ArtistRef> {
    let named = artists.iter().filter(|a| !a.name().is_empty());
    named
        .map(|a| ArtistRef {
            name: a.name().into(),
            uri: uri_of("artist", a.gid()).unwrap_or_default(),
        })
        .collect()
}

fn image(group: &wire::ImageGroup, single: &[wire::Image]) -> Option<String> {
    let images = if group.image.is_empty() {
        single
    } else {
        &group.image
    };
    let images = images.iter().filter_map(|i| {
        let width = match (i.width(), i.size()) {
            (known @ 1.., _) => known.unsigned_abs(),
            (_, wire::image::Size::SMALL) => 64,
            (_, wire::image::Size::DEFAULT) => 300,
            (_, wire::image::Size::LARGE) => 640,
            (_, wire::image::Size::XLARGE) => 1000,
        };
        Some((width, picture_url(i.file_id())?))
    });
    best_picture(images.collect(), ITEM_COVER)
}

fn album(uri: String, a: &wire::Album) -> AlbumRecord {
    AlbumRecord {
        uri,
        title: a.name().into(),
        artists: artist_refs(&a.artist),
        released: (a.date.year(), a.date.month(), a.date.day()),
        image: image(&a.cover_group, &a.cover),
        tracks: a
            .disc
            .iter()
            .flat_map(|d| &d.track)
            .filter_map(|t| uri_of("track", t.gid()))
            .collect(),
    }
}

fn track(uri: String, t: &wire::Track) -> TrackRecord {
    let of = t.album.as_ref();
    TrackRecord {
        uri,
        title: t.name().into(),
        artists: artist_refs(&t.artist),
        album: of.map(|a| album(uri_of("album", a.gid()).unwrap_or_default(), a)),
        duration_ms: u64::try_from(t.duration()).ok().filter(|d| *d > 0),
    }
}

fn artist(uri: String, a: &wire::Artist, country: &str) -> ArtistRecord {
    let top = [country, ""]
        .iter()
        .find_map(|c| a.top_track.iter().find(|t| t.country() == *c))
        .or_else(|| a.top_track.first());
    // The first of a group is the release on sale now.
    let releases = |groups: &[wire::AlbumGroup]| {
        let now = groups.iter().filter_map(|g| g.album.first());
        now.filter_map(|a| uri_of("album", a.gid())).collect()
    };
    ArtistRecord {
        uri,
        name: a.name().into(),
        image: image(&a.portrait_group, &a.portrait),
        top_tracks: top
            .iter()
            .flat_map(|t| &t.track)
            .filter_map(|t| uri_of("track", t.gid()))
            .collect(),
        albums: releases(&a.album_group),
        singles: releases(&a.single_group),
        related: a
            .related
            .iter()
            .filter_map(|r| uri_of("artist", r.gid()))
            .collect(),
    }
}

fn list(uri: String, about: &ListAttributes, owner: &str, length: i32) -> ListRecord {
    let sizes = about.picture_size.iter().filter_map(|p| {
        let width = match p.target_name() {
            "small" => 60,
            "default" => 300,
            "large" => 640,
            "xlarge" => 1000,
            _ => 0,
        };
        Some((width, picture_address(p.url())?.to_string()))
    });
    ListRecord {
        uri,
        name: about.name().into(),
        by_spotify: owner == "spotify",
        format: about.format().into(),
        length: u32::try_from(length).ok().filter(|n| *n > 0),
        image: best_picture(sizes.collect(), ITEM_COVER).or_else(|| picture_url(about.picture())),
        tracks: Vec::new(),
    }
}

/// The playlists of a library. Folders are passed over, what is in them is
/// not.
fn lists(library: &SelectedListContent) -> Vec<ListRecord> {
    let about = &library.contents.meta_items;
    library
        .contents
        .items
        .iter()
        .zip(about)
        .filter_map(|(item, meta)| {
            let (_, uri) = plain_uri(item.uri())?;
            uri.starts_with("spotify:playlist:")
                .then(|| list(uri, &meta.attributes, meta.owner_username(), meta.length()))
        })
        .collect()
}

fn context(found: &Context) -> ContextRecord {
    let tracks = found.pages.iter().flat_map(|p| &p.tracks);
    ContextRecord {
        tracks: tracks
            .filter_map(|t| match t.uri() {
                "" => uri_of("track", t.gid()),
                uri => Some(uri.to_string()),
            })
            .collect(),
        more: found
            .pages
            .iter()
            .any(|p| p.tracks.is_empty() || !p.next_page_url().is_empty()),
    }
}

#[async_trait]
impl Catalog for SessionCatalog {
    fn account(&self) -> String {
        self.session.username()
    }

    async fn lists(&self) -> ServiceResult<Vec<ListRecord>> {
        let session = self.session.clone();
        self.ask(async move {
            let answer = session.spclient().get_rootlist(0, Some(MAX_LISTS)).await?;
            Ok(lists(&SelectedListContent::parse_from_bytes(&answer)?))
        })
        .await
    }

    async fn list(&self, uri: &str) -> ServiceResult<ListRecord> {
        let session = self.session.clone();
        let uri = uri.to_string();
        self.ask(async move {
            let id = SpotifyId::try_from(&SpotifyUri::from_uri(&uri)?)?;
            let answer = session.spclient().get_playlist(&id).await?;
            let found = SelectedListContent::parse_from_bytes(&answer)?;
            let owner = found.owner_username();
            let mut record = list(uri, &found.attributes, owner, found.length());
            let items = found.contents.items.iter();
            record.tracks = items.map(|i| i.uri().to_string()).collect();
            Ok(record)
        })
        .await
    }

    async fn context(&self, uri: &str) -> ServiceResult<ContextRecord> {
        let session = self.session.clone();
        let uri = self.context_uri(uri);
        self.ask(async move { Ok(context(&session.spclient().get_context(&uri).await?)) })
            .await
    }

    async fn radio(&self, seed: &str) -> ServiceResult<Value> {
        let session = self.session.clone();
        let seed = seed.to_string();
        self.ask(async move {
            let seed = SpotifyUri::from_uri(&seed)?;
            let answer = session.spclient().get_radio_for_track(&seed).await?;
            Ok(serde_json::from_slice(&answer).unwrap_or_default())
        })
        .await
    }

    async fn tracks(&self, uris: &[String]) -> ServiceResult<Vec<TrackRecord>> {
        let found = self.records(ExtensionKind::TRACK_V4, uris).await?;
        Ok(found.into_iter().map(|(uri, t)| track(uri, &t)).collect())
    }

    async fn albums(&self, uris: &[String]) -> ServiceResult<Vec<AlbumRecord>> {
        let found = self.records(ExtensionKind::ALBUM_V4, uris).await?;
        Ok(found.into_iter().map(|(uri, a)| album(uri, &a)).collect())
    }

    async fn artists(&self, uris: &[String]) -> ServiceResult<Vec<ArtistRecord>> {
        let country = self.session.country();
        let found = self.records(ExtensionKind::ARTIST_V4, uris).await?;
        let read = |(uri, a)| artist(uri, &a, &country);
        Ok(found.into_iter().map(read).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librespot_protocol::context_page::ContextPage;
    use librespot_protocol::context_track::ContextTrack;
    use librespot_protocol::playlist4_external::{Item, ListItems, MetaItem};

    fn cover(width: i32, id: u8) -> wire::Image {
        let mut image = wire::Image::new();
        image.set_width(width);
        image.set_file_id(vec![id; 20]);
        image
    }

    #[test]
    fn songs_albums_and_artists_are_read() {
        let mut by = wire::Artist::new();
        by.set_name("Tom".into());
        by.set_gid(vec![1; 16]);
        let mut on = wire::Album::new();
        on.set_name("Wildflowers".into());
        on.set_gid(vec![2; 16]);
        on.artist.push(by.clone());
        let mut covers = wire::ImageGroup::new();
        covers.image = vec![cover(64, 1), cover(300, 2), cover(640, 3)];
        on.cover_group = Some(covers).into();
        let mut song = wire::Track::new();
        song.set_name("Song".into());
        song.set_gid(vec![3; 16]);
        song.set_duration(1000);
        song.artist.push(by.clone());
        song.album = Some(on.clone()).into();

        let read = track("u".into(), &song);
        assert_eq!((read.uri.as_str(), read.duration_ms), ("u", Some(1000)));
        assert_eq!(read.artists[0].name, "Tom");
        let its_album = read.album.unwrap();
        assert_eq!(its_album.image, picture_url(&[2; 20]));
        assert_eq!(Some(its_album.uri), uri_of("album", &[2; 16]));

        let mut disc = wire::Disc::new();
        disc.track.push(song.clone());
        on.disc.push(disc);
        assert_eq!(album("a".into(), &on).tracks.len(), 1);

        let mut group = wire::AlbumGroup::new();
        group.album = vec![on.clone(), on];
        by.album_group.push(group);
        for country in ["US", "DE"] {
            let mut top = wire::TopTracks::new();
            top.set_country(country.into());
            top.track = vec![song.clone(); if country == "DE" { 2 } else { 1 }];
            by.top_track.push(top);
        }
        let read = artist("t".into(), &by, "DE");
        assert_eq!((read.albums.len(), read.top_tracks.len()), (1, 2));
        assert_eq!(artist("t".into(), &by, "FR").top_tracks.len(), 1);

        // An empty record is no trouble.
        let empty = track("e".into(), &wire::Track::new());
        assert_eq!((empty.title.as_str(), empty.album), ("", None));
    }

    #[test]
    fn a_library_is_read_without_its_folders() {
        let id = "0".repeat(22);
        let mut library = SelectedListContent::new();
        let mut contents = ListItems::new();
        for uri in [
            "spotify:start-group:1:Folder".to_string(),
            format!("spotify:user:me:playlist:{id}"),
            "spotify:end-group:1".to_string(),
        ] {
            let mut item = Item::new();
            item.set_uri(uri);
            contents.items.push(item);
            let mut about = ListAttributes::new();
            about.set_name("Mix".into());
            about.set_picture(vec![7; 20]);
            let mut meta = MetaItem::new();
            meta.set_owner_username("spotify".into());
            meta.attributes = Some(about).into();
            contents.meta_items.push(meta);
        }
        library.contents = Some(contents).into();
        let found = lists(&library);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uri, format!("spotify:playlist:{id}"));
        assert!(found[0].by_spotify && found[0].image.is_some());
        assert!(lists(&SelectedListContent::new()).is_empty());
    }

    #[test]
    fn a_context_is_read() {
        let mut named = ContextTrack::new();
        named.set_uri("spotify:track:x".into());
        let mut by_id = ContextTrack::new();
        by_id.set_gid(vec![3; 16]);
        let mut page = ContextPage::new();
        page.tracks = vec![named, by_id];
        let mut found = Context::new();
        found.pages.push(page);
        assert_eq!(context(&found).tracks.len(), 2);
        assert!(!context(&found).more);
        found.pages.push(ContextPage::new());
        assert!(context(&found).more);
    }
}
