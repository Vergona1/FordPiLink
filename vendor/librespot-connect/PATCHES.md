# Changes to librespot-connect 0.8.0

The crate as published on crates.io (MIT, `LICENSE` added from the librespot
repository), used through `[patch.crates-io]` in the root `Cargo.toml`. Drop it
when a librespot release plays the picked song.

Why: a song picked in a playlist on the phone started the first song of the
playlist. A list is loaded page by page, but the song was looked up only in what
was loaded at that moment, and "not found" became index 0.

- `model.rs`: `WantedTrack` holds all a play command says about the song (uri, uid,
  index) and takes the uri from the page in the command when only the uid or the
  index is given. `position_in` finds it; an index never beats a known song. Tests.
- `spirc.rs`, `locate_track`: loads further pages until the song is there (at most
  30 pages and 6 s), then reloads a list that was kept from before, and at last
  adds the song to the list (`state/context.rs`, `insert_track`). With neither a
  uri nor a usable index the command fails instead of playing the first song.
- `spirc.rs`, `handle_next`: a skip to a song that is not among the next ones
  jumps to it (`state/tracks.rs`, `jump_to_track`). It looped forever or stopped.
- `spirc.rs`, `handle_load`: forgets an unfinished transfer. Shuffle waits only for
  pages of the list, not for autoplay.
- `spirc.rs`, `handle_next_context`: when the last page fails, the queue is still
  built from the others.
- `context_resolver.rs`, `state/transfer.rs`: when the playing song is not in the
  loaded list it stays the current one; it was replaced by the first song.
- `context_resolver.rs`: a list whose request failed once can be loaded again. It
  stayed blocked, because the time since the failure was always 0.
- `spirc.rs`, `Spirc::view`: what another device of the account plays, and the next
  songs here.
- `spirc.rs`, end of `run`: when the connection is lost the player goes on with what is
  loaded. It was stopped as if somebody had asked for it.
- `spirc.rs`, `notify`: waits 3 s for an answer and not for ever. Without a network the
  loop hung there, and the next song did not start.
- `spirc.rs`, `handle_connection_id_update`: a device that plays tells so when only the
  dealer was away. It loaded its own older state and jumped back.
- `spirc.rs`, `handle_player_event`: only follows tracks that were loaded from here. The
  player outlives a session, and the end of a track it was told by others stopped it or
  skipped the next one.
- `ConnectConfig::wait_for_command`: does not take over the last state by itself.
