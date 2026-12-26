# carlink-apps

Navigation, Spotify, YouTube, the Android app launcher (Waydroid), and the
phone-facing destination API with its web page.

## What is in the crate

| Module | Role |
| --- | --- |
| `lib.rs` | `start()`, `Apps`, `AppsDeps`, `AppsError`; media guard (pauses music, video and the Spotify app in Android during `MediaInterrupted`, a call and `CarSound`, and while the link to the car is gone; what our own players played goes on when it is back within 2 minutes); phone API supervisor (binds again when the server stops) |
| `uri.rs` | Strict intent-URI builders and input parsing; charset gate and per-app host allow-lists |
| `navigation.rs` | `Navigator`: destinations, places, fuel along route, cancel, recents |
| `router.rs` | `DestinationRouter`: one entry point for phone and keyboard destinations; arrival policy |
| `geocode.rs` | Google Places (New), Mapbox Search Box, Photon; suggest cache; 1 request/s gate for Photon |
| `links.rs` | Short-link expansion: https only, allow-listed hosts, public IPs only, hop/time/body caps |
| `waydroid.rs` | Container session, app launch, intent firing and typing through the root helper |
| `youtube.rs` | The normal YouTube site in Chromium over DevTools: dark (`dark`), touch, enlarged (`page_scale_pct`), Back in the site's history; `VideoPlayer`; codec guard; quality cap |
| `video_sound.rs`, `video_sound.js` | Pauses the music as soon as a video on the page is heard, however it was started; the page tells it through a DevTools binding |
| `cdp.rs` | Minimal DevTools client (loopback only) |
| `youtube/autoplay.rs` | Whether the next Short comes by itself: the choice, and when nothing may move |
| `youtube/window.rs` | The browser window over the whole screen, and back |
| `youtube/full_screen.*` | The picture alone on the whole screen, for videos and Shorts |
| `spotify.rs` | `MusicPlayer` over the Spotify Web API; PKCE helpers; token refresh; the loopback sign-in listener |
| `spotify_device.rs` | Plain logic of the Connect device (state paths, bitrate, reconnect schedule, `pw-cat` arguments, PCM bytes); in every build |
| `accounts.rs` | `SpotifyAccounts`: both sign-ins for Settings; publishes `CoreEvent::Spotify` |
| `signin.rs` | The browser window of a sign-in page: own Chromium process and profile, kept on the sign-in sites |
| `starlink/dish.rs` | Reads the state of the Starlink dish over gRPC; read only, field numbers unproven |
| `starlink/account.rs` | The Starlink account website in its own Chromium: fence, Back, fields, offline page, closed when unused |
| `spotify_local.rs` | `LocalPlayer`: what the player in this process can do without the Web API, and its play state |
| `discovery.rs` | The car in the device list of the Spotify app (mDNS through avahi). Only with `librespot` |
| `connect.rs` | The in-process Spotify Connect device on librespot. **Only with the cargo feature `librespot`** |
| `launcher.rs` | `AppLauncher`; follows `CoreEvent::Foreground` from every service and raises the window that belongs in front |
| `windows.rs` | Raises Chromium, Waydroid and the shell through `wlr-foreign-toplevel-management` |
| `location.rs` | Mock GPS for Android: picks the route (helper app or shell) and sends even positions |
| `location/smooth.rs` | The smoother: positions between the car's reports, from course and wheel speed |
| `location_feed.rs` | gpsd-compatible position server for `android/location-helper` on the `waydroid0` address |
| `app_link.rs` | The link to that app for reading and pressing the navigation apps; `app_screen.rs` is its contract |
| `waze.rs` | The driver for Waze's screens; `waze/labels.rs` has the names of the buttons |
| `turns.rs` | The next turn out of the notifications of Waze and Google Maps and out of Waze's turn panel (off by default): `turns/read.rs` reads a notification, `turns/panel.rs` the panel, `turns/grid.rs` compares arrows, `turns/answer.rs` puts a turn into words, `turns/shapes.rs` is the diagnostic |
| `nav_control.rs` | Joins link and driver for `navigation.rs`; reads a guidance notification |
| `pairing.rs` | Pairing by QR code or six digits, lockout, bearer tokens (only SHA-256 stored), the key and counter of each browser |
| `seal.rs` | The sealed messages of the setup page (HKDF-SHA256, ChaCha20-Poly1305) |
| `setup.rs` | What the setup page sees and changes: keys, Spotify, paired browsers; `SetupHost` is what `carlinkd` adds |
| `http.rs` | Axum API and static web page; Host and Origin check; rate limits; body cap; security headers |
| `store.rs` | Recent destinations (atomic, private file) |
| `process.rs` | Argv-only subprocess runner with timeouts and a bounded output capture; no shell. `ChildEnv` carries `WAYLAND_DISPLAY` / `XDG_RUNTIME_DIR` from `[media]`, and the D-Bus session address when the daemon has none, to Chromium and `waydroid` (never to the root helper) |
| `encode.rs` | Base64url, SHA-256, random tokens and codes |
| `android_size.rs` | How large Android draws |
| `android_health.rs`, `android_watch.rs`, `waydroid/heal.rs` | Whether Android works, and starting it again |
| `bin/carlink-intent.rs` | Root helper for the Android container, and for saving and removing a Wi-Fi network |

## Configuration

Read from the `carlink-core` TOML config. Sections used here:

- `[nav]` `default_app`, `auto_start`, `stale_after_hours`, `recents_path`,
  `recents_limit`, `home`, `work`, `fuel_search_radius_km`, `fuel_range_fraction`,
  `suggest_places`, `look_up_streets` (usual places, `routine`)
- `[nav.geocoder]` `order`, `min_chars`, `timeout_ms`, `max_results`,
  `google_key_file`, `mapbox_key_file`, and the base URLs (`nominatim_base` is the last resort)
- `[nav.link_expansion]` `enabled`, `allowed_hosts`, `max_hops`, `timeout_ms`, `max_body_bytes`
- `[nav.control]` `enabled`, `waze_labels`, `diagnostic`, `turns`
- `[apps.waydroid]` `enabled`, `command`, `ready_timeout_s`, `use_am_start`,
  `extra_apps`, `dock_px`, `mock_location`, `mock_location_method`, `companion_package`,
  `smooth_location`, `location_hz`, `car_position_delay_ms`, `render_scale_pct`,
  `render_scale_wide_pct`, `quiet_apps`, `redraw_after_resize`
- `[shell]` `app_size_pct` (how large Android draws), `map_quality` (how fine)
- `[apps.youtube]` `enabled`, `chromium_command`, `chromium_args`, `profile_dir`,
  `devtools_port`, `home_url`, `allowed_hosts`, `max_height`, `shorts_autoplay`,
  `command_timeout_ms`
- `[apps.starlink]` `enabled`, `account_url`, `profile_dir`, `dish_addr`,
  `page_scale_pct`, `dark`, `close_after_min`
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

It also binds to the address of `http.tailscale_interface` (`tailscale0`), when
there is one, for peers in 100.64.0.0/10. There only the address and the full
Tailscale name of the Pi are accepted: a short name is redirected to the full one,
because others on the Wi-Fi of a laptop can answer for a short name. An empty value
turns this listener off.

## Setup page

Settings on the car screen shows a QR code (`PairingState.setup_link`:
`http://<address>:<port>/#<secret>`). Scanning it opens the page and pairs the
phone; nothing is typed. The page can store, remove and test keys, sign in to
Spotify, show the state of the car, start Bluetooth pairing and remove paired
browsers. A new key works at once, without a restart.

| Request | Does |
| --- | --- |
| `POST /api/v1/pair` | `{proof, device}` from the QR code, or `{code, device}` with the six digits; answers `{token, device_id}` |
| `GET /api/v1/setup` | Everything the page shows; of a key only "configured (ends in abcd)" |
| `POST /api/v1/setup/key` | `{name: "openai" \| "google" \| "mapbox", value}`; `null` removes it |
| `POST /api/v1/setup/key-test` | One free request to OpenAI with the stored key: `ok`, `rejected`, `limited`, `offline`, `missing` or `unknown` |
| `POST /api/v1/setup/client-id` | `{value}`: the Spotify client ID; kept in `<data_dir>/spotify/web_client_id`, which wins over the config file |
| `POST /api/v1/setup/spotify-start` | `{account: "connect_device" \| "web_api"}`; answers `{url}`, the Spotify page to open on the phone or computer |
| `POST /api/v1/setup/spotify-finish` | `{account, address}`: the address where the browser stopped |
| `POST /api/v1/setup/forget` | `{device_id}` |
| `POST /api/v1/setup/pair-phone` | Bluetooth pairing, as in Settings |
| `POST /api/v1/setup/answer-phone` | `{code, accept}`: approves or refuses the phone that shows this code (`car.phone_asks`) |

All of them except `pair` need the bearer token. The `POST /setup/...` bodies
are sealed: `{counter, nonce, box}`, and the text above is inside the box.

The browser keeps its pairing for the address in the QR code. When the Pi gets
another address, scan the code again.

The page also works over Tailscale, at `http://<hostname>:<port>/`. There one of
the owner's own devices pairs with a button instead of the QR code: `GET
/api/v1/pair` answers `{owner}`, and `POST /api/v1/pair` with `{owner: true,
device}` answers `{token, device_id, secret}`. `tailscale whois` decides whose
device it is: the user must be in `http.tailscale_users`, or, when that is empty,
be the one who owns the Pi. A tagged Pi has no owner, so it needs the list.

## Security model

- Every intent URI passes `uri::check_fire` before it reaches a process. The
  charset is `[A-Za-z0-9:/?&=%.,()+_~-!@*]`, length is at most 2048, and the
  scheme and host must be on the per-app allow-list.
- The root helper re-validates the app tag, the URI, the package name, and the
  typed text; it bounds the number and length of its arguments and gives
  `waydroid` a fixed environment. It sends `waydroid shell` only fixed scripts.
  A call that takes too long is killed with its whole process group, so no root
  `lxc-attach` stays behind.
- `companion <ipv4>` grants the mock-location right to `org.fordpilink.location`
  only. The package is a constant in the helper, not an argument. With the token of
  the app link on stdin it also turns on that app's accessibility service, and no other.
  `companion-off` takes exactly that service out again and has the app forget its token.
- `turns <on|off>` gives that app's notification listener the right to read notifications,
  or takes it away, and touches no other listener.
- The app link binds the `waydroid0` address only and accepts only that subnet and only
  a client with the token. The threat model is in `docs/ARCHITECTURE.md`, section 3.8.
- `open <package>` starts an app inside the one window of Android
  (`waydroid.active_apps Waydroid`). `waydroid app launch` is not used: it gives
  each app a window of its own. Creating one can hang Waydroid's composer until
  the next touch, and the window of the app before can take the focus back.
- `fire` starts an app that is not running first, waits until it is in front, and sends
  the link exactly once. It answers `opened` or `opening` within 24 s. A helper whose
  daemon has given up does not send its link any more.
- `navigation/confirm.rs` looks whether guidance began: a map app that has only just started can
  take the link and forget it. When it then shows its plain map for 10 s the link is sent once
  more, never while a route runs or after the driver did something in the app. Without the link
  to the location helper nobody can look, and nothing is sent again.
- `quiet-bar` empties Android's status bar (`cmd statusbar send-disable-flag`). The bar itself
  stays, for the apps and dialogs that count on it. Android forgets it with each start.
- `quiet-apps <on|off>` switches off the banners of notifications (`heads_up_notifications_enabled`)
  and picture in picture of Google Maps and Waze, and of no other app: the names are constants in
  the helper. The notifications still arrive, which `turns.rs` needs. Android keeps both over its
  starts, so this is told once for each start, and again when Google Maps or Waze is new in the list
  of installed apps; no app waits for it (`waydroid/quiet.rs`). A note in Android's settings,
  `fordpilink_quiet_apps`, tells that they are ours and keeps what was set before the first time
  (`1:<banners>:<Google Maps>:<Waze>`): `quiet_apps = false` brings that back, and without the note
  nothing is touched.
- `android-state [wait]` and `android-stop` are for `android_health.rs`: Android counts as ready when it
  can open apps, not when its container runs: its start is over, its user is unlocked (before that
  most apps cannot be found), and what draws is there. While Android starts, `wait` looks inside
  Android five times a second and answers when it is so far, or after about 4 s. It is started again when the compositor was started
  anew, or when it does not work for 30 s; `android-stop` ends a container whose session is over.
  `waydroid status` says STOPPED too when only its service was started anew: an Android that works
  is never ended for that (`waydroid/adopt.rs`).
- When Android ends or starts anew, the route in it is over. `navigation/lost.rs` says so and offers
  it again (`ContinueRoute`) when Android is back.
- `area <width> <height> <percent> <scale>` sets what Android draws on and its density, and
  fails when Android did not take it. Android draws only `scale` per cent of the width and
  height, with a density to match, and enlarges the picture itself (`android_size.rs`): 948x706 at
  216 dpi for a place of 1186x882. Touches come through the window and need no conversion, and the
  location helper presses elements, not places. While an app is open the scale stays as it is,
  because another density can end a route; the two parts of the car's screen have a scale each,
  taken when Android starts, or after a switch when the map app in front surely has no route
  (`android_watch.rs`). With the map quality "Automatic" it may change during a route as well
  (`sharpness.rs`, `sharpness_watch.rs`, and "Map quality" in docs/ARCHITECTURE.md). For an Android that ran before the daemon, `density` tells the scale it has.
  Do not use Android's own scale for one app (`am compat enable
  DOWNSCALED`): on this Android it is sometimes applied twice. Android is not ended for another size once an app
  is open. `keep` lets Waze and Spotify run on behind other apps.
- `night <yes|no>` sends one of two fixed texts, `cmd uimode night yes` or `no`. The
  daemon does that when day or night has lasted 5 s, once after each start of Android,
  and never while a route may run, because the apps may build their screen anew for it.
  Before the car has said day or night it sends nothing. An app has no route when it has
  not run since Android started, or when it is in front with its plain map in four looks
  in a row, a second apart. Everything else counts as a route: an app behind another one,
  a page over the map, a link that does not answer. So a change can wait until Waze is
  opened again. With the link switched off the daemon knows its own routes only.
  UNCONFIRMED on the Pi: whether Waze keeps its route through the change.
- `drawn <package>` looks for some seconds whether an app that was started from nothing has drawn its
  first picture. The daemon asks again for up to 25 s: on 25 December the first picture of Waze came
  9 s after its start, right after the boot. An app that has ended or shows a question of another app
  (`other`) is not waited for.
- `has-companion` asks `pm path`: the location helper has no icon, so `waydroid
  app list` does not name it.
- Only `sudo -n /usr/libexec/carlink-intent` is ever run with root rights.
- `wifi-add` and `wifi-forget` save and remove a Wi-Fi network for `carlinkd`. The network comes on
  stdin and is checked again; the helper writes the profile (for root only, mode 0600) and has `nmcli`
  load it. It removes nothing but Wi-Fi networks and never prints a name or a password.
- Pairing: open for 5 minutes and for one phone. The QR code holds a 256-bit secret in
  the fragment of the link, which a browser never sends. The page takes it out of
  the address bar first and proves that it has it. The six digits are the
  fallback: 5 wrong tries, then a 300 s lockout. Both give a 43-character
  base64url bearer token; SHA-256 stored, constant-time compare. Link, secret,
  code and token are never logged.
- The page is plain http, because no phone would trust a certificate of the Pi.
  So what the setup page changes is sealed with a key that both sides derive from
  the QR secret and that never crosses the air. The action, the device id and a
  counter that only goes up are authenticated, so a message cannot be repeated or
  used for something else. The key of a browser is in `tokens_path` (mode 0600).
  A browser paired with six digits has no such key and can only look.
- **What this does and does not stop.** Somebody who listens on the Wi-Fi cannot
  read or repeat a key. Somebody who can alter the traffic can serve a changed
  page and take whatever is typed there. A listener can also copy the bearer
  token, and with it see the status and send destinations, but not change
  anything on the setup page. Use a Wi-Fi with a password of its own.
- Setup requests have their own limits per device: 60 looks and 12 changes a
  minute. A request with an `Origin` other than this page is refused.
- The sign-in window opens only https pages on Spotify's accounts host (or the
  host of `accounts_base`). The address goes to the browser through DevTools, so
  it is in no process list and no log. The window cannot open other windows and
  its page may only move between spotify.com, google.com, facebook.com, apple.com
  and the two loopback return ports.
- The position feed binds the `waydroid0` address only and accepts only that
  subnet, at most 4 clients and 1 KiB per command. A client that has not asked
  for reports after 30 s is dropped.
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
- Spotify login: the loopback callback listener stays up for 5 minutes or until
  the sign-in ends. It reads up to 8 connections side by side, each with a 5 s
  read timeout, so a browser preconnect cannot take the place of the redirect;
  other paths get a 404. `state` is compared in constant time and the code is
  exchanged with the PKCE verifier. Codes, verifiers and tokens are never
  logged; the callback page is static.
- The helper keeps its "test provider exists" marker in `/run/carlink-intent`,
  which it creates itself (mode 0700) and uses only when it is a real directory
  owned by root. The marker is created with `O_EXCL`.

## Deployment on the Pi (requests for the install layer)

1. Install the helper as `/usr/libexec/carlink-intent`, owner root, mode 0755.
2. Add a sudoers drop-in: `carlink ALL=(root) NOPASSWD: /usr/libexec/carlink-intent`.
3. Waydroid must be at `/usr/bin/waydroid` (the helper uses that absolute path).
4. Advertise `car.local` with avahi (mDNS) so the phone can reach the API. The
   Spotify app finds the car through the same avahi.
5. Firewall, if there is one: allow the API port on the Wi-Fi interface only, and
   there also the random TCP port of the Spotify discovery.
6. Create `/var/lib/carlink/` for recents, tokens and the three Chromium profiles
   (`profile_dir` and `<profile_dir>-signin`).
7. Build and install `android/location-helper` in Waydroid. Allow TCP 2947 and 2948 in from
   `waydroid0`, and leave gpsd, if used, on 127.0.0.1: the daemon serves the app.
8. labwc: keep `carlink-shell` above other windows if its dock is to stay visible
   over a fullscreen app.

## Full screen on YouTube

`youtube/full_screen.js` runs in every page of the site. It lets the browser window fill the
screen, not a player, and makes everything invisible but the `<video>` that shows, which
fills the window with `object-fit: contain`. So it needs no names of the site, and the next
video, the next Short and a page change inside the site keep it. Nothing is copied: it is the
same element with the same H.264 stream.

The Fullscreen API is not used, because Chromium then shows "to exit full screen, press Esc".
The page asks `youtube/window.rs`, which calls `Browser.setWindowBounds`, and it sees the result
in `display-mode: fullscreen`. In Chrome 159 without a window that command shows the same words,
but not with `--kiosk`, which is why the browser has that flag. A kiosk starts over the whole
screen; the first page puts it back beside the side bar. Only if the window does not answer
within 1.5 s the page uses the API, words and all.

- **In**: the round button over the picture (beside a Short), which looks once a second where it
  covers no words and nothing to tap, the site's own button, the
  assistant, `SetFullscreen`. Then it is checked that the picture is as large as the window. If
  not, the video is shown in the browser's layer above the page (`popover`), and if that does
  not help either, the page is back and the caller hears of it.
- **There**: a tap shows play and the position for 4 s, on a Short also the switch "Autoplay", and
  it pauses the Short. No finger reaches the site. The "Skip" button of an advertisement is the
  one thing of the site that stays.
- **The next or the previous Short**: the picture follows the finger, beside it the still picture
  the page has for the neighbour. It turns after a fast swipe (55 px, 0.35 px/ms) or beyond 30 %
  of the height, else it springs back. Then the list is scrolled, else the site's button is
  pressed, else its key, until the address or the video changes. The button and the key get 3 s
  each, so that a slow site does not turn twice. A second swipe waits for the first one, a third
  is dropped. A finger can take hold of a picture that springs back.
- **Out**: the round button at the upper left, which is always there, Back, `SetFullscreen`, Home, another app, a page without a video. A page that
  is loaded anew is a normal one; only a video that was asked for by voice or search while
  one filled the screen fills it again.
- Whether the car stands or moves makes no difference to it.

Found by names of the site, and so the first to break: the "Skip" button (a class with "skip") and
the second way to the next Short (`#navigation-button-down`). Subtitles are not shown.

### Autoplay of Shorts

`apps.youtube.shorts_autoplay`, off at first. It works on the normal page of Shorts and in full
screen. The page takes the `loop` from the video and turns when it has ended. If the site
repeats it by itself, the jump from the end to the start counts as the end; if the site goes on
by itself, nothing is done.

- The switch in the page and the one in Settings are one: every look at the page (twice a second)
  tells it what is kept and brings back what a finger chose there. `carlinkd` keeps it in
  `settings.json`.
- It repeats instead while a call, the assistant or the car's own sound goes on, and while
  somebody types on the page. It waits while the driver has paused, or has a finger on the screen.
- A Short stays for 2 s at least. One that shows nothing for 10 s is passed over, the next such
  one after 20 s, then 40 and 60, so nothing races without internet. An advertisement that is a
  picture without a video is passed over like that; meanwhile the last picture stays.
- Between two Shorts nothing plays for a moment. The status says "playing" all the same, so a
  call that comes just then pauses the player, and the new Short does not start over it.

## Testing

```
cargo test -p carlink-apps
cargo clippy -p carlink-apps --all-targets
cargo check -p carlink-apps --target aarch64-unknown-linux-gnu
node --test crates/carlink-apps/tests/web/seal.test.mjs
node --test crates/carlink-apps/tests/web/video_sound.test.mjs
```

`seal.test.mjs` checks the page's own cryptography against the RFC vectors and
`tests/web/vector.json`, which the Rust tests use as well.

`youtube/page_tests.rs` drives the pages in `tests/web/video` in a real browser without a
window, and is skipped where there is none. `CARLINK_TEST_BROWSER` names another one, and
`CARLINK_TEST_PICTURES` a folder for pictures (base64 of PNG). Nothing leaves the computer.

With the Connect device (needs a C compiler for the target, so on the Pi or
with a cross toolchain):

```
cargo build -p carlink-apps --features librespot
```

Platform-neutral logic is covered by unit tests: URI building and validation,
input parsing, pairing, rate limits, parsers for every provider and Spotify
reply, PKCE vectors, chunked-body decoding, the codec guard text, and the
helper's argument checks. A fake DevTools server on loopback covers the YouTube
session (raise, reopen after close, guard reload, lost connection) and the fence
of the sign-in window. The position feed was also run once against the Java
client of `android/location-helper` on a PC.

Two tests of the helper's process handling and one of the compositor client are
Linux-only. They compile for aarch64 but have **not been run yet**: run
`cargo test -p carlink-apps` on the Pi or in a Linux container.

## Truck test list (on the vehicle, before relying on it)

1. Scan the QR code in Settings: the setup page opens and can change things.
   Also pair a phone with the digits: open pairing on the car screen, enter the code.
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
   Fill the screen with a video and with a Short, in both sizes of the car's picture;
   swipe, tap, let somebody call. YouTube itself was never seen with this script: look
   for `lifted`. No "press Esc" may appear, and after each way out the page must be
   beside the side bar again, also right after a cold start. Turn Autoplay on and watch five Shorts in a row, in full screen and on the
   page, with an advertisement between them if one comes. Restart, and look whether it is on.
7. Start a phone call or the assistant while music plays. Confirm playback
   pauses and resumes afterward. Do the same with the Spotify app in Android, and
   with the radio of the car.
8. Play Spotify on the device named in `device_name`. Confirm play, pause,
   skip, volume, and seek.
9. Confirm the API is unreachable from a non-Wi-Fi network and on `0.0.0.0`.
10. Open YouTube, then Waze, then YouTube, then Home. Each must come to the front
    and the video must go on. If not, compare the `app_id`s in the log line
    "no window to raise" with `windows.rs`.
11. Play Spotify, then tap a video on the page, a Short, and let the next video
    start by itself: the music must stop each time within a second, and stay
    silent after the video. The muted previews of the start page must not stop it.
    Do the same with music from the phone over Bluetooth.
12. Sign in to Spotify from Settings, both accounts; also close the page half-way.
13. With the location helper installed, check the log for `route=Companion`, and
    that Google Maps shows the position with a heading.

## First test of the voice control

Do this **parked**, with Waze open and signed in, and with a second person if you try it on the
road. Nothing of it has been tried on the real Waze.

Before:

1. Build version 4 of `android/location-helper` and install it over the old one. It must be signed
   with the same key, or Android refuses it.
2. In `/etc/carlink/carlink.toml`:

   ```toml
   [nav.control]
   diagnostic = true
   ```

   Restart `carlinkd`. If the file has its own `assistant.responses.instructions`, compare them with
   `deploy/carlink.example.toml`: the sentences about stops and reports are new.
3. `journalctl -u carlinkd | grep "the app in Android is linked"` has to show a line within a few
   minutes after Android has started. If not: `sudo waydroid shell -- logcat -s FordPiLinkLocation`,
   and look in Android's settings under Accessibility for "FordPiLink voice control".

Then, one after the other, from harmless to visible. After each, look at Waze: the map has to be back.

| | Say | Good when |
|---|---|---|
| 1 | "Take me to ..." and, on the way, "When do we arrive?" | the time is the one on the screen |
| 2 | "What other routes are there?" | they are the ones Waze lists |
| 3 | "Take the second one" | Waze drives that one |
| 4 | "Avoid tolls", then "Tolls are fine" | the switch in Waze's settings has moved, and back |
| 5 | "Add a stop at ..." | the stop is on the route and the destination is the same |
| 6 | "Remove the stop" | it is gone |
| 7 | "Take me to ... instead" | Waze drives there without a tap |
| 8 | "Stop navigation" | the route ends and Waze stays open |
| 9 | "Report police", then "no" | nothing was reported |

A report cannot be tested without sending it, and other drivers rely on it. So say "yes" only when
there is something to report. The first real one shows whether it works.

**When a step fails** the log has a line `Waze shows something else step=... place=...`, and
`waze-screen.txt` in `general.data_dir` (`/var/lib/carlink`) shows the last such screen: one line per
element with its class, resource name and flags. A text that is not in the label table is only
`(other)`, so read the real text off the screen.

**To correct a label** write it into `/etc/carlink/waze-labels.toml`. The file is read again for every
task, so no restart is needed:

```toml
# The step "trip_bar" failed, and waze-screen.txt has: View res=etaBar clickable
[trip_bar]
res = ["etaBar"]

# The button is called something else.
[add_stop]
text = ["Add stop on the way"]
```

- The element names in `[ ]` are those in quotes in `src/waze/labels.rs`; most are close to the step.
- `text` is the whole visible text, `desc` the whole text for screen readers, `res` the resource name,
  `words` some words out of a longer text. Prefer `res` where there is one: it is the same in every
  language.
- A list replaces the built-in one, so repeat what should stay. Each list stands on one line.
- With any mistake in the file all of it is ignored, and the log names the line.

At the end set `diagnostic` back to `false` and delete `waze-screen.txt`.

**Who can see the token.** With the daemon running: `sudo waydroid shell -- grep ' /proc ' /proc/mounts`.
With `hidepid=2` or `hidepid=invisible` in that line an app in Android cannot read the arguments of other
programs, where the token is for a moment. Without it, it may.

**To turn it all off** set `enabled = false` and restart `carlinkd`. When Android next runs, the daemon
switches the accessibility service of the helper app off and has the app forget its token; services of
other apps stay on. Check it in Android's settings under Accessibility: "FordPiLink voice control" has to
be off. With an older `carlink-intent`, or while `carlinkd` does not run, switch it off there by hand.

## The next turn

**Off by default** (`nav.control.turns = false`). When it is on, the helper app reads the
notifications of Waze and Google Maps, and Waze's turn panel while Waze is in front. This probably conflicts with Waze's terms, which forbid
automated access to its content; the choice is the owner's. Android gives a listener the
notifications of all apps: ours drops every other app by its package name before it reads
anything else.

With the switch on, the daemon gives the listener its right once for each start of Android, and with
the switch off it takes the right away. It needs `nav.control.enabled` and version 5 of
`android/location-helper` (version 4 gives no shapes of arrows and no panel). After installing that
app, restart `carlinkd`.

The turn goes to three places: to the car's own displays (`iap2.guidance`, not together with
`guidance_demo`), to the shell as the event `turns`, and into the answer of the voice assistant about
the drive, where it replaces what an older screen said.

**Google Maps** has been seen with a route: the distance as title, the road as text, "15 min · 2.4 mi ·
9:14 AM GMT+0 ETA" as third text, and the direction only as an arrow. The minutes, the distance left and
the time of arrival come from the third text. The arrival is left out when it does not fit the minutes
left, for example because the clock of the Pi is wrong.

**Waze** has no turn in its notification. While it is in front, its panel gives the distance, the road and
the road after that. The direction is a picture there, so it is mostly `unknown`. The panel is found by
the names in `waze-labels.toml` (`turn_distance`, `turn_street`, `turn_toward`, `turn_direction`; restart
`carlinkd` after a change), else by its look. One found by its look counts only after its distance has fallen once,
and again after each new find, or when the road changes before its turn was near.
With another app in front the last reading counts on by the wheel speed, for 2 minutes and 1.5 km at
most. It ends earlier: 80 m before the turn (15 m when the reading was nearer than 160 m), when the
speed is not known, or when the car has turned by more than 50 degrees. Nothing brings Waze to the front.

**The panel of Waze has been seen as a picture only.** Of every other form of a notification only what
is surely a turn becomes one:

- It has to be ongoing, of a fitting category, and without a word of a report, traffic alert or ad.
- The direction comes from English words ("Turn right onto ..."), else from the table of icons, else
  it is `unknown`. It is never guessed.
- "12 mi left", "Arrive in 18 min" and the like speak of the whole drive. A distance in another field
  after the instruction may do so too, so it is not taken as that of the turn.
- Only the app with the route that the daemon started or saw counts. When it knows of none and both
  apps begin to show one at once, there is no turn.
- A route that the driver starts by hand is taken over from here into `NavStatus`, without its
  destination. It lasts for as long as its app shows a notification or Waze its panel, and ends 20 s
  after that is gone, or when the last news of it is 10 minutes old. An old notification alone begins
  nothing. When the driver goes on in the other app, the one with fresh news counts. A route that was
  started here keeps its app and destination.
- The assistant answers from the last turn when that has what was asked, and only looks at the app
  otherwise. For the next turn alone (`only_turn`) the turn is enough; the time of arrival of a route
  in Waze still needs the screen of Waze.
- Without words and without a known icon, a distance and a road count only if the app itself calls
  the notification `navigation`.
- A reading is shown for 3 s, then counted down by the car's speed for 5 s more, then dropped.
  It goes earlier when the car has driven 15 m further than the distance to it.
  When the notification goes, the turn goes at once. An app that does not renew its notification
  while the car stands at a light therefore loses its turn until the next change.

**First drive.** In `/etc/carlink/carlink.toml`:

```toml
[nav.control]
turns = true
diagnostic = true
```

Restart `carlinkd` and drive a route with Waze, then one with Google Maps, with Spotify in front.
`sudo cat /var/lib/carlink/turn-shapes.txt` then shows, without any text, name or place:

- how often each notification was renewed, and the pauses between (3 s and 8 s matter),
- the field names, with `x` for every letter and `9` for every digit, and what was read out of them,
- the hash of each icon, the directions read beside it, and when it changed,
- how Waze's panel was found, the names and classes of its elements, and whether it has any text,
- a drawing of each arrow in 16 x 16 signs, with a guess of its direction by its form. The guess is for
  comparing only and is never used.

The file of the start before is `turn-shapes.old.txt`. Set `diagnostic` back to `false` afterwards.

**Icons.** `turn-icons.json` in `general.data_dir` gives known icons a direction. It is read when
`carlinkd` starts, and without it no icon is known:

```json
{"0123456789abcdef": "left", "00000000000000aa": {"roundabout": {"exit": 2}}, "small": "logo",
 "shapes": [{"kind": "right", "cells": "<256 digits>"}]}
```

Entries for `shapes` can be copied from the diagnostic, with the direction in place of the question mark.
A shape also fits the same arrow in another size or colour. It counts only when it is near enough and no
arrow of another direction is nearly as near; else the direction stays `unknown`.

Directions: `straight`, `left`, `right`, `slight_left`, `slight_right`, `sharp_left`, `sharp_right`,
`u_turn`, `exit_left`, `exit_right`, `arrive`. An icon that is not known hides the direction of all
others, because it may be the arrow of the next turn. So the app's own sign needs the word `logo`, by its
hash or by its place (`small`, `large`, `view.<name>`). For Google Maps in the form above only the large
icon counts, so its small sign needs no entry. The same arrow in another colour has another hash.
Keep the table on the Pi: icons of an app do not belong into this repository.

## Spotify login and device

There are two sign-ins, because Spotify has two services with different
client ids. **The Connect device is enough to listen to music**, and it needs no
typing: on the same Wi-Fi, open the Spotify app on the phone, play something and
pick the car in the device list. Play, pause, next, previous, seek,
volume, the title and the cover then work on the car screen through the local
player. Likes, playlists and search need the Web API as well.

`Apps::spotify` (`SpotifyAccounts`) offers both sign-ins:

- `sign_in(account)` opens the page in its own browser window on the Pi and returns.
- `sign_in_on_phone(account)` is the sign-in on the setup page, for both accounts.
  Nobody needs the Spotify app for it. Spotify sends the
  phone to 127.0.0.1, which is the phone itself, so that page does not open. The
  owner pastes its address into the setup page and `finish_on_phone` does the
  rest. It must be done within 10 minutes.
- `CoreEvent::Spotify` reports `InProgress`, then `SignedIn`, or the reason in
  `detail` when it was refused, closed, or not finished within 5 minutes. An
  older sign-in that is still stored then stays `SignedIn`.
- A second `sign_in`, of either account, replaces the one that waits. When it
  cannot start, the page of the first one is closed as well.
- `sign_in` runs on its own task: a caller that stops waiting does not strand it.
- When the sign-in ends the window closes, and Home follows if it was in front.
- `status()` gives the present state. An account that cannot be used is
  `Unavailable`, with the reason in `detail`.

**Web API (library, search, transport commands).** Needs a client ID (from the
setup page or `client_id`) and a
`redirect_uri` of the form `http://127.0.0.1:<port>/<path>`. When Spotify refuses
the stored token the account becomes `SignedOut`, and the token is not tried
again before the next sign-in or start. At start, when nobody is signed
in, the owner gets the toast "Spotify is not signed in: open Settings".

Scopes: the spec list plus `user-library-modify`, which the like action needs
(the owner grants it once, when signing in again).

**Connect device (the player on the Pi).** With `apps.spotify.enabled` and
`connect_device` on, and the crate built with `--features librespot`, a
Spotify Connect device named `device_name` (type automobile) runs inside the
daemon. It plays at `bitrate_kbps` (96, 160 or 320, which is the default and the
best librespot 0.8 plays: it has no lossless; other values pick the next one
below), without volume normalisation and always at full volume, because the
volume knob of the car is the control. The phone shows no volume slider for it.
It writes 44.1 kHz s16 stereo into
`<media.pw_cat_path> --playback --raw --target <media.media_sink>`.
It signs in with librespot's reusable credentials in
`<general.data_dir>/spotify/credentials.json` (mode 0600). They come from a tap in
the Spotify app, or from `sign_in(ConnectDevice)` (redirect
`http://127.0.0.1:5588/login`, librespot's own client id). The car stays in the
device list after a sign-in: another account that picks it takes over. **Anybody
on the same Wi-Fi can do that.** When the session ends the device reconnects after 1, 2, 5, 10,
30, then 60 s. Credentials and tokens are never logged.

Without internet the player goes on: while a song plays, the next 6 of its list are loaded
(from 8 s into the song, one after the other, about 2.4 MB a minute at 320 kbit/s, in
temporary files that go away with the song). A song counts only when it is there to its end. How many are there
when the connection breaks depends on how long it was up; with 4 minutes a song all
of them are about 24 minutes. When they are over the player is silent, its last song stays on the screen, and
`carlinkd` starts the phone shortly before (`handover.rs`). A new connection takes
the list back at the start of the next song. Nothing of this has met Spotify's servers or a real
loss of the network yet.

The `librespot` feature is **off by default**. Its TLS stack (`ring`) needs a
C compiler for the target, which the development machine does not have for
aarch64. State of verification:

- `cargo clippy` and `cargo test` with `--features librespot` pass on the Windows
  host, so it links there. The tests do not start the device.
- `cargo check --target aarch64-unknown-linux-gnu --features librespot` fails
  in the `ring` build script (`aarch64-linux-gnu-gcc` not found).
- `connect.rs` and `discovery.rs` were **never run against Spotify** by the tests.
- `librespot-connect` comes from `vendor/librespot-connect`, with a few changes so
  that the song picked on the phone is the one that plays (see `PATCHES.md` there).
- `Cargo.lock` pins `vergen` to 9.0.6; with 9.1.0 the build script of
  `librespot-core` 0.8.0 does not compile.

Without the feature, `connect_device = true` logs a warning at start that
names the missing feature, and the Spotify commands only work when another
Connect device with the name `device_name` is online.

Hazard: librespot 0.8.0 calls `std::process::exit(1)` in a few places (an
account that is not Premium, internal player state errors). Inside the daemon
that ends the whole process, and systemd restarts it. New credentials are
therefore stored only after Spotify has said that the account is Premium: one
without Premium costs one restart, not an endless row of them, and the next start
says so on the screen.

The discovery's own HTTP server listens on a random port on every interface;
librespot offers no choice. avahi announces it only where it is allowed to.

## Mock GPS

With `apps.waydroid.mock_location` on, Android gets the position computed for the
present moment, `location_hz` times a second at an even pace. The car's reports are
`car_position_delay_ms` old when they arrive; that is made up for. Between two reports
the wheel speed and the turn rate carry the position on. Without a position it goes on
for up to 20 s on the wheels alone, with an accuracy that gets worse with the way, and
for 5 s without any report. Then the app is told that there is none.

With `smooth_location = false` each report goes out as it comes, once a second, and the
last one repeats for up to 30 s, without speed and course, when the car reports nothing.
The shell route gets one position a second either way. `mock_location_method` picks the
route:

| Method | Route |
| --- | --- |
| `companion` | The helper app only |
| `shell` | `cmd location` only |
| `auto` | The app when it is installed; the shell when it is not, or until the app has connected once since the container started, and when it has not been connected for 45 s |

Only one route feeds Android at a time.

**Helper app** (`android/location-helper`; position, altitude, speed, course).
`location_feed.rs` answers the app in gpsd's protocol on `<waydroid0 address>:2947`.
No gpsd is needed. When the container is ready, `carlink-intent companion <address>`
grants the right, turns Android's location setting on and starts the service. It
is repeated every 30 s while the app is not connected. A start that failed is
repeated after 3, 3, 5 and 10 s, because Android takes no service while it
starts. If another program already
holds the port, the app is left to read from that one, and `auto` cannot tell
whether that works. The container is asked for the app again after 10 s when it
cannot list its apps (Android is still starting), and after 5 minutes when the
app is missing.

The same start hands over the token of the app link (`app_link.rs`, port 2948), and is repeated with
growing pauses, up to 5 minutes, while the app has its position but is not linked. It is not repeated for
a version of the app that cannot link. Positions go on meanwhile. So voice control of
the navigation apps needs `mock_location` and a method other than `shell`.

**Shell** (position and accuracy). `carlink-intent location <lat> <lon> <acc>`
adds a `gps` test provider once (marker `/run/carlink-intent/location-provider`)
and then sets its location. When Android answers with an error or a usage text the
helper removes the marker and exits non-zero; the feed logs the first such
failure with Android's words. **UNCONFIRMED on a real Waydroid:** the
`cmd location` arguments differ between Android releases.

One helper call has a 15 s budget in total (the second try is skipped when
less than 5 s remain); the daemon waits 20 s for it.

## Known gaps

- An Android session that ends by itself, with the same compositor, is started again by the next
  app only: it looks the same as one that the owner has ended.
- The in-process librespot Connect device and the tap in the Spotify app were never
  tested with a real account (see above).
- Voice control of Waze has not been tried on the real Waze (see "First test of the voice control").
- A route started by hand in Waze is known only after an operation has seen it. Until then a new
  destination replaces it without a question.
- `find_fuel` with a destination samples the straight line between the car and
  the destination (up to 4 search centres within the driving range), not the
  real route geometry.
- `set_liked` uses the `/me/library` endpoint. UNCONFIRMED for the current Web
  API; check it against the live service.
- Nothing here has run on the Pi. UNCONFIRMED there: the window `app_id`s, that
  labwc raises on `activate`, the `appops` / `settings` / `am` commands for the
  location app, and switching between the two mock GPS routes.
- Signing in to Spotify "with Google" may be refused by Google in a browser that
  is controlled through DevTools. An e-mail and password sign-in is not affected.
- Typing into a sign-in page works in the page itself, not in a field inside an
  embedded frame (a captcha, for example).
- When Spotify refuses the stored credentials of the Connect device, its status
  stays `SignedIn` until the next start or sign-in.
- Google Places and Mapbox need their key files. Without them the chain falls
  back to Photon (keyless).

## Requests for other crates

- `carlinkd`: send `ShellCommand::Spotify(SignIn { account })` to
  `Apps::spotify.sign_in` on its own task (it can take 20 s), answer `GetStatus`
  and the replay after `Hello` with `Apps::spotify.status()`, and forward
  `CoreEvent::Spotify`.
- `carlinkd`: replay `AppLauncher::foreground()` after `Hello`; it now follows
  what the navigation and music services bring to the front.
- `carlink-shell`: show the pending-arrival confirm screen from
  `CoreEvent::DestinationArrived`; the answer goes to
  `DestinationRouter::resolve_arrival`.
- Install layer: the helper, the sudoers drop-in, the avahi service, and points
  7 and 8 of the deployment list.
- `android/location-helper` README: gpsd on the bridge is not needed, and the
  daemon does the grant and the start.

## iOS Shortcut

See [`assets/shortcut/IOS_SHORTCUT.md`](assets/shortcut/IOS_SHORTCUT.md).
The served web page is in `assets/web/`.
