# Changes to librespot-playback 0.8.0

The crate as published on crates.io (MIT, `LICENSE` added from the librespot
repository), used through `[patch.crates-io]` in the root `Cargo.toml`.

Why: the player knows one song beside the one that plays, and loads it only in the
last 30 seconds. In a car the network can be gone by then.

- `player.rs`, `Player::preload_ahead`: loads the next songs early, one after the
  other, each once the one before is there to its end. They are opened the same way as
  the one song librespot preloads: the audio lies encrypted in temporary files that go
  away with the song, and the keys stay in the memory of the player. Nothing is written
  anywhere else.
  A request without an answer for 45 s is made again: librespot itself waits for ever, and
  no other song would be loaded after it.
- `player.rs`, `Player::loaded`: which songs are loaded, and whether to their end.
