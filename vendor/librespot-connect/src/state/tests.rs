use super::*;
use crate::{
    context_resolver::{ContextAction, ContextResolver, ResolveContext},
    core::{SessionConfig, SpotifyId, SpotifyUri},
    model::PlayingTrack,
    protocol::{context::Context, context_page::ContextPage, context_track::ContextTrack},
};

const LIST: &str = "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M";

fn uri(n: usize) -> String {
    let id = SpotifyId::from_raw(&(n as u128 + 1).to_be_bytes()).unwrap();
    SpotifyUri::Track { id }.to_uri().unwrap()
}

fn page(tracks: std::ops::Range<usize>) -> ContextPage {
    let track = |n| ContextTrack {
        uri: Some(uri(n)),
        uid: Some(format!("uid{n}")),
        ..Default::default()
    };
    ContextPage {
        tracks: tracks.map(track).collect(),
        ..Default::default()
    }
}

fn list(tracks: std::ops::Range<usize>) -> Context {
    Context {
        uri: Some(LIST.into()),
        pages: vec![page(tracks)],
        ..Default::default()
    }
}

fn playing(tracks: std::ops::Range<usize>, index: usize) -> ConnectState {
    let mut state = ConnectState::default();
    state.request.device = MessageField::some(Device::new());
    state.reset();
    state
        .update_context(list(tracks), ContextType::Default)
        .unwrap();
    state.set_current_track(index).unwrap();
    state.reset_playback_to_position(Some(index)).unwrap();
    state
}

fn current(state: &ConnectState) -> &str {
    state.current_track(|t| &t.uri)
}

#[test]
fn a_song_of_a_later_page_is_found() {
    let mut state = playing(0..50, 0);
    let wanted = crate::model::WantedTrack::from(PlayingTrack::Uri(uri(120)));
    let find = |state: &ConnectState| {
        wanted.position_in(&state.get_context(ContextType::Default).unwrap().tracks)
    };
    assert_eq!(find(&state), None);
    state.fill_context_from_page(page(50..100)).unwrap();
    assert_eq!(find(&state), None);
    state.fill_context_from_page(page(100..150)).unwrap();
    assert_eq!(find(&state), Some(120));
}

#[test]
fn an_added_song_plays_and_the_list_goes_on() {
    let mut state = playing(0..5, 0);
    let at = state.insert_track(&uri(99), None, Some(2)).unwrap();
    assert_eq!(at, 2);
    state.set_current_track(at).unwrap();
    state.reset_playback_to_position(Some(at)).unwrap();
    assert_eq!(current(&state), uri(99));
    assert_eq!(state.next_tracks()[0].uri, uri(2));
    assert_eq!(state.prev_tracks().last().unwrap().uri, uri(1));

    state.next_track().unwrap();
    assert_eq!(state.player().index.track, 3);

    // an index outside of the list, or none, puts it in front
    assert_eq!(state.insert_track(&uri(98), None, Some(50)).unwrap(), 0);
    assert_eq!(state.insert_track(&uri(97), None, None).unwrap(), 0);
}

#[test]
fn a_skip_to_a_song_behind_the_next_ones_jumps_there() {
    let mut state = playing(0..200, 5);
    assert!(state.is_next_track(&uri(6)));
    for n in [150, 2] {
        assert!(!state.is_next_track(&uri(n)));
        state.jump_to_track(&uri(n)).unwrap();
        assert_eq!(current(&state), uri(n));
        assert_eq!(state.next_tracks()[0].uri, uri(n + 1));
    }

    state.jump_to_track(&uri(999)).unwrap();
    assert_eq!(current(&state), uri(999));
    assert_eq!(state.next_tracks()[0].uri, uri(3));
}

#[tokio::test]
async fn a_reloaded_list_without_the_current_song_keeps_it() {
    let mut state = playing(0..5, 0);
    let mut resolver = ContextResolver::new(Session::new(SessionConfig::default(), None));
    resolver.add(ResolveContext::from_uri(
        LIST,
        LIST,
        ContextType::Default,
        ContextAction::Replace,
    ));
    assert!(resolver.next_is_default());

    resolver
        .apply_next_context(&mut state, list(10..15))
        .unwrap();
    assert!(resolver.try_finish(&mut state, &mut None));
    assert_eq!(current(&state), uri(0));
    assert_eq!(state.next_tracks()[0].uri, uri(10));
}
