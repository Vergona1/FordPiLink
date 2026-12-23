# carlink-apps

Navigation, Spotify, YouTube, the Android app launcher (Waydroid), and the
phone-facing destination API with its web page.

## What is in the crate

| Module | Role |
| --- | --- |
| `lib.rs` | `start()`, `Apps` (with `spotify_login_url`, `spotify_signed_in`, `spotify_device_login_url`, `spotify_device_signed_in`), `AppsDeps`, `AppsError`; media guard (pauses music and video during `MediaInterrupted`); phone API supervisor (binds again when the server stops) |
| `uri.rs` | Strict intent-URI builders and input parsing; charset gate and per-app host allow-lists |
| `navigation.rs` | `Navigator`: destinations, places, fuel along route, cancel, recents |
| `router.rs` | `DestinationRouter`: one entry point for phone and keyboard destinations; arrival policy |
| `geocode.rs` | Google Places (New), Mapbox Search Box, Photon; suggest cache; 1 request/s gate for Photon |
| `links.rs` | Short-link expansion: https only, allow-listed hosts, public IPs only, hop/time/body caps |
| `waydroid.rs` | Container session, app launch, intent firing and typing through the root helper |
| `youtube.rs` | `VideoPlayer` over Chromium DevTools; codec guard; quality cap |
| `cdp.rs` | Minimal DevTools client (loopback only) |
| `spotify.rs` | `MusicPlayer` over the Spotify Web API; PKCE helpers; token refresh; the loopback sign-in listener |
| `spotify_device.rs` | Plain logic of the Connect device (state paths, bitrate, reconnect schedule, `pw-cat` arguments, PCM bytes); in every build |
| `connect.rs` | The in-process Spotify Connect device on librespot. **Only with the cargo feature `librespot`** |
| `launcher.rs` | `AppLauncher`; foreground tracking |
| `pairing.rs` | Six-digit pairing, lockout, bearer tokens (only SHA-256 stored) |
| `http.rs` | Axum API and static web page; Host check; rate limits; body cap |
| `store.rs` | Recent destinations (atomic, private file) |
| `process.rs` | Argv-only subprocess runner with timeouts and a bounded output capture; no shell. `ChildEnv` carries `WAYLAND_DISPLAY` / `XDG_RUNTIME_DIR` from `[media]` to Chromium and `waydroid` (never to the root helper) |
| `encode.rs` | Base64url, SHA-256, random tokens and codes |
| `bin/carlink-intent.rs` | Root helper for the Android container |

## Configuration

Read from the `carlink-core` TOML config. Sections used here:

- `[nav]` `default_app`, `auto_start`, `stale_after_hours`, `recents_path`,
  `recents_limit`, `home`, `work`, `fuel_search_radius_km`, `fuel_range_fraction`
- `[nav.geocoder]` `order`, `min_chars`, `timeout_ms`, `max_results`,
  `google_key_file`, `mapbox_key_file`, and the base URLs
- `[nav.link_expansion]` `enabled`, `allowed_hosts`, `max_hops`, `timeout_ms`, `max_body_bytes`
- `[apps.waydroid]` `enabled`, `command`, `ready_timeout_s`, `use_am_start`,
  `extra_apps`, `mock_location`
- `[apps.youtube]` `enabled`, `chromium_command`, `chromium_args`, `profile_dir`,
  `devtools_port`, `home_url`, `allowed_hosts`, `max_height`, `command_timeout_ms`
- `[apps.spotify]` `enabled`, `client_id`, `redirect_uri`, `refresh_token_file`,
  `api_base`, `accounts_base`, `device_name`, `market`, `connect_device`,
  `bitrate_kbps`
- `[media]` `wayland_display`, `xdg_runtime_dir` (environment of Chromium and
  `waydroid`), `pw_cat_path`, `media_sink` (audio of the Connect device)
- `[general]` `data_dir` (the Connect device keeps its state in `<data_dir>/spotify`)
- `[http]` `enabled`, `interface`, `bind_addr`, `port`, `hostname`,
  `pairing_code_ttl_s`, `pairing_max_attempts`, `pairing_lockout_s`,
  `tokens_path`, `rate_per_token`, `rate_per_ip`, `max_body_bytes`, `max_input_chars`

Secrets are files, never config values: `google_places_key`, `mapbox_token`,
`spotify_refresh_token` (mode 0600). They are loaded with `Config::load_secret`
and read only at the point of use. No secret is logged.

`apps.spotify.refresh_token_file` is **written** by this crate (at sign-in and
whenever Spotify rotates the token), so it must be on a writable path owned by
the daemon user. It cannot live in a read-only secrets directory or in a systemd
`LoadCredential` directory. When the write fails the owner sees the toast
"Spotify sign-in could not be saved" and the sign-in lasts only until restart.

The API binds to the IPv4 address of `http.interface` (Wi-Fi), or to
`http.bind_addr` when set. It never binds `0.0.0.0`. Accepted `Host` headers
are `<hostname>.local`, `<hostname>`, and the bind IP.

## Security model

- Every intent URI passes `uri::check_fire` before it reaches a process. The
  charset is `[A-Za-z0-9:/?&=%.,()+_~-!@*]`, length is at most 2048, and the
  scheme and host must be on the per-app allow-list.
- The root helper re-validates the app tag, the URI, the package name, and the
  typed text. It sends `waydroid shell` only fixed `am` and `input` scripts.
- Only `sudo -n /usr/libexec/carlink-intent` is ever run with root rights.
- Pairing: six-digit code, 5 wrong tries then a 300 s lockout, 43-character
  base64url bearer token, SHA-256 stored, constant-time compare.
- DevTools is bound to 127.0.0.1 only. The client refuses any non-loopback endpoint.
- Short links are fetched only over https, only to allow-listed hosts, only
  to public IPs, with hop, time and body limits.
- Phone API peers: a network bind accepts only clients on the bound interface's
  IPv4 subnet (403 otherwise); a loopback bind (bench) accepts any peer; a
  non-loopback IPv6 bind refuses every peer.
- Rate limits: a request counts against its device's bucket only when its token
  is valid. Everything else (including made-up tokens) shares a per-IP bucket,
  and the page and its assets have their own per-IP bucket. The bucket table is
  bounded at 4096 keys; old windows are evicted.
- Request bodies are capped at 4 KiB (413). An unreadable `sent_at` is a 400, so a
  stale or garbled send is never treated as fresh.
- DevTools replies are capped at 1 MiB; chunked bodies with an oversized
  declared length are refused.
- Spotify login: the loopback callback listener stays up for 10 minutes or until
  the sign-in ends. It reads up to 8 connections side by side, each with a 5 s
  read timeout, so a browser preconnect cannot take the place of the redirect;
  other paths get a 404. `state` is compared in constant time and the code is
  exchanged with the PKCE verifier. Codes, verifiers and tokens are never
  logged; the callback page is static.
- The helper keeps its "test provider exists" marker in `/run/carlink-intent`,
  which it creates itself (mode 0700) and uses only when it is a real directory
  owned by root. The marker is created with `O_EXCL`.
- Mock GPS: the car's position is fed to Android as a test location provider
  once a second, and the last fix repeats for 30 s when the car reports nothing.

## Deployment on the Pi (requests for the install layer)

1. Install the helper as `/usr/libexec/carlink-intent`, owner root, mode 0755.
2. Add a sudoers drop-in: `carlink ALL=(root) NOPASSWD: /usr/libexec/carlink-intent`.
3. Waydroid must be at `/usr/bin/waydroid` (the helper uses that absolute path).
4. Advertise `car.local` with avahi (mDNS) so the phone can reach the API.
5. Firewall: allow the API port on the Wi-Fi interface only.
6. Create `/var/lib/carlink/` for recents, tokens and the Chromium profile.

## Testing

```
cargo test -p carlink-apps
cargo clippy -p carlink-apps --all-targets
cargo check -p carlink-apps --target aarch64-unknown-linux-gnu
```

With the Connect device (needs a C compiler for the target, so on the Pi or
with a cross toolchain):

```
cargo build -p carlink-apps --features librespot
```

Platform-neutral logic is covered by unit tests: URI building and validation,
input parsing, pairing, rate limits, parsers for every provider and Spotify
reply, PKCE vectors, chunked-body decoding, the DevTools framing, the codec
guard text, and the helper's argument checks.

## Truck test list (on the vehicle, before relying on it)

1. Pair a phone: open pairing on the car screen, enter the code on the phone.
   Confirm a wrong code is refused and the 6th wrong attempt locks pairing.
2. Send a Waze link and a Google Maps link from the phone. Confirm the right
   app opens with the destination set (route starts, not just a results list).
3. Send a plain address with `auto_start` on and off. Confirm the
   pending-confirm screen appears when auto-start is off.
4. Cancel navigation from the car. Confirm the app stops.
5. Ask for fuel along the route with the tank low. Confirm stops appear on
   the route, not only near the car.
6. Play a YouTube video by search. Pause, resume, seek, volume, mute,
   fullscreen, next, previous, close. Confirm the page stays on H.264.
7. Start a phone call or the assistant while music plays. Confirm playback
   pauses and resumes afterward.
8. Play Spotify on the device named in `device_name`. Confirm play, pause,
   skip, volume, and seek.
9. Confirm the API is unreachable from a non-Wi-Fi network and on `0.0.0.0`.

## Spotify login and device

There are two sign-ins, because Spotify has two services with different
client ids.

**Web API (library, search, transport commands).** `Apps::spotify_login_url()`
returns the authorize URL and starts the listener on the loopback
`redirect_uri` (it must be `http://127.0.0.1:<port>/<path>`). The URL must be
opened **in the browser on the Pi** (the kiosk browser): the redirect goes to
127.0.0.1, so a phone or laptop browser cannot complete it. This crate does
not open a browser. Calling it again cancels a sign-in that is still waiting.
`Apps::spotify_signed_in()` tells the Settings screen whether a refresh token
is stored. At start, when Spotify is configured and nobody signed in, the
owner gets the toast "Spotify is not signed in: open Settings".

Scopes: the spec list plus `user-library-modify`, which the like action needs
(the owner grants it once, when signing in again).

**Connect device (the player on the Pi).** With `apps.spotify.enabled` and
`connect_device` on, and the crate built with `--features librespot`, a
Spotify Connect device named `device_name` (type automobile) runs inside the
daemon. It plays at `bitrate_kbps` (96, 160 or 320; other values pick the
next one below) and writes 44.1 kHz s16 stereo into
`<media.pw_cat_path> --playback --raw --target <media.media_sink>`.
It signs in with librespot's reusable credentials in
`<general.data_dir>/spotify/credentials.json`. The first time, the Settings
screen calls `Apps::spotify_device_login_url()` and opens that URL in the
browser on the Pi (redirect `http://127.0.0.1:5588/login`, librespot's own
client id). When the session ends the device reconnects after 1, 2, 5, 10,
30, then 60 s. Credentials and tokens are never logged.

The `librespot` feature is **off by default**. Its TLS stack (`ring`) needs a
C compiler for the target, which the development machine does not have for
aarch64. State of verification:

- `cargo check` and `cargo clippy` with `--features librespot` pass for the
  Windows host (type check only).
- `cargo check --target aarch64-unknown-linux-gnu --features librespot` fails
  in the `ring` build script (`aarch64-linux-gnu-gcc` not found).
- The device has **never been linked or run**. Everything in `connect.rs` is
  untested against Spotify.
- `Cargo.lock` pins `vergen` to 9.0.6; with 9.1.0 the build script of
  `librespot-core` 0.8.0 does not compile.

Without the feature, `connect_device = true` logs a warning at start that
names the missing feature, and the Spotify commands only work when another
Connect device with the name `device_name` is online.

Hazard: librespot 0.8.0 calls `std::process::exit(1)` in a few places (an
account that is not Premium, internal player state errors). Inside the daemon
that ends the whole process, and systemd restarts it. If that is not
acceptable, run the device as its own process.

## Mock GPS

When `apps.waydroid.mock_location` is on, the feed sends the car's fresh position
to `sudo -n /usr/libexec/carlink-intent location <lat> <lon> <acc>` once a second
while the container is ready. The helper adds a test provider for `gps` once
(`cmd location` with `LOCATION_ADD`/`LOCATION_ENABLE`; the marker
`/run/carlink-intent/location-provider` records it) and then calls
`cmd location set-test-provider-location`. **UNCONFIRMED on a real Waydroid:** the
exact `cmd location` subcommands and arguments differ between Android releases;
check the helper's output on the truck before relying on it. When Android
answers with an error or a usage text the helper removes the marker, exits
non-zero and prints the first 200 characters of the reply; the feed logs the
first such failure at `warn`.

One helper call has a 15 s budget in total (the second try is skipped when
less than 5 s remain); the daemon waits 20 s for it.

## Known gaps

- The in-process librespot Connect device is behind the off-by-default feature
  `librespot` and was never linked or run (see above).
- `find_fuel` with a destination samples the straight line between the car and
  the destination (up to 4 search centres within the driving range), not the
  real route geometry.
- The start-up toast about the missing Spotify sign-in is sent a moment after
  `start()`; a shell that subscribes to events later does not see it and should
  ask `Apps::spotify_signed_in()`.
- `set_liked` uses the `/me/library` endpoint. UNCONFIRMED for the current Web
  API; check it against the live service.
- The nominatim last-resort geocoder uses the public base
  `https://nominatim.openstreetmap.org` as a constant. It is not a
  configuration key yet (see the requests below).
- The DevTools session has no fake-server tests yet; the reconnect and
  backoff logic is covered by unit tests only.
- Google Places and Mapbox need their key files. Without them the chain falls
  back to Photon (keyless).

## Requests for other crates

- `carlink-shell`: show the pending-arrival confirm screen from
  `CoreEvent::DestinationArrived`, and call `DestinationRouter::resolve_arrival`.
- `carlink-core` / install layer: provide the Share Sheet and Shortcut server
  path only through `http`; no other ingress.
- Install layer: ship the helper, the sudoers drop-in, and the avahi service.
- `carlink-core` + `carlink-shell`: an IPC command for the Spotify sign-in.
  The Settings screen needs "sign in to Spotify" and "sign in the Spotify
  player": the daemon calls `Apps::spotify_login_url()` or
  `Apps::spotify_device_login_url()` and the shell opens the returned URL in
  the kiosk browser on the Pi. `Apps::spotify_signed_in()` and
  `Apps::spotify_device_signed_in()` give the state to show. There is no IPC
  message for any of this yet.
- `carlink-core`: a `nominatim_base` key in `[nav.geocoder]`, replacing the constant.
- `carlink-core`: the `cmd location` argument form as a config list, if the owner wants
  it changed without a rebuild.
- `carlink-core`: a home and work route for the phone API is read from `[nav]`
  (`home`, `work`); the spec does not yet fix the response shape.

## iOS Shortcut

See [`assets/shortcut/IOS_SHORTCUT.md`](assets/shortcut/IOS_SHORTCUT.md).
The served web page is in `assets/web/`.
