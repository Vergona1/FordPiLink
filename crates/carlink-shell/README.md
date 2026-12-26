# carlink-shell

The on-screen UI of FordPiLink: the launcher, destination search with its own
keyboard, now playing, YouTube controls, phone, the assistant overlay, the
pairing code, and settings with the Spotify sign-ins. It runs on the Pi's car display and talks to
`carlinkd` over JSON lines on loopback TCP (`carlink_core::ipc`, version 1).
`carlinkd` starts this process, not the other way round.

The shell holds no secrets. It never shows or edits an API key; the daemon
reports only a status hint.

## Running

```
carlink-shell                       # talks to the daemon at shell.ipc_addr (default 127.0.0.1:8790)
carlink-shell --demo                # no daemon: built-in fake data, runs on Windows
carlink-shell --demo --size 1920x720
carlink-shell --demo --screen settings --size 800x480
carlink-shell --size 800x480 --fullscreen
carlink-shell --config /etc/carlink/carlink.toml
carlink-shell --external-mode transparent
carlink-shell --tap-slop-px 36 --tap-max-s 3
```

| Flag | Meaning |
| --- | --- |
| `--ipc ADDR` | Daemon address. Overrides `shell.ipc_addr`. Must be loopback, from the flag or the config; anything else is refused at start-up. |
| `--config PATH` | Config file. Defaults to `CARLINK_CONFIG`, then the standard path. A missing file means built-in defaults. |
| `--size WxH` | Window size, 320 to 4096 per side, until a daemon is connected. Without a car the daemon reports its standby size (the one of the last car, else its `dev_width` and `dev_height`); the window follows that, and then the car's display. |
| `--demo` | Use the built-in fake daemon. No network, no Pi. |
| `--screen NAME` | First screen of the demo (`home`, `search`, `fuel`, `now-playing`, `video`, `phone`, `settings`, `wifi`, `pairing`), to look at one screen on the bench. Needs `--demo`. |
| `--fullscreen` | Start fullscreen. Not for the Pi: there the shell sets its own size, because it shrinks to the dock in `strip` mode. |
| `--external-mode strip\|transparent` | What the window does while an external app (Waze, Maps, YouTube in Chromium) is in front. `strip` (default) shrinks the window to the dock so the app gets the touches; `transparent` keeps the full window with a see-through centre. Both are logged on every switch. |
| `--tap-slop-px PX` | How far a finger may move between touch-down and lift and still count as a tap, 2 to 400 px. Default: 0.35 of the touch target (about 28 px on the 12-inch screen, 19 px at 800x480). |
| `--tap-max-s SECONDS` | How long a finger may stay down and still count as a tap, 0.2 to 60 s. Default 5. |

Logging goes through `tracing`; set `RUST_LOG=carlink_shell=debug` for detail.
Command names are logged when a command is dropped; payloads (typed text,
keys) never are.

## Configuration

Keys read from the shared TOML file (see `carlink_core::config`):

- `[shell]`
  - `title`: the window title and the name on the "connecting" cover (default `FordPiLink`). The app id stays `carlink-shell`, because the labwc rules match it.
  - `ipc_addr`: daemon address (default `127.0.0.1:8790`), read here and by `carlinkd`. Must be loopback.
  - `spawn`, `command`: read by `carlinkd`, which starts this shell. The shell does not read them.
  - `dev_width`, `dev_height`: window size without `--size` until a daemon is connected. The daemon has its standby size from the same keys until a car was there (default 1280x720; each side is kept within 320 to 4096).
  - `theme`: `dark` (default), `light` or `auto`; a choice in Settings > Display comes before it. `auto` follows the car's night signal.
  - `scale`: optional UI scale factor.
  - `min_touch_target_mm`: smallest touch target in millimetres (default 12).
  - `arrival_banner_s`: read by `carlinkd`, not by the shell. The daemon sends it as `timeout_s` in `ShellEvent::Arrival`, and the shell uses the value of the event.
- `[general] units`: `imperial` or `metric`. Until the daemon sends its settings the config value is used; after that the daemon's setting wins.
- `[safety]`: `allow_video_in_motion` and `allow_keyboard_in_motion`, both default `true`.
  The motion gates start from these values until the daemon reports its own. When false, the video screen and the keyboard are replaced by a notice while the car is moving.
- `[nav] home`, `[nav] work`: when set, the search screen shows Home and Work chips that send the configured text.

Requested from `carlink-core` (not yet read by the shell): `[shell] external_mode`,
`[shell] tap_slop_mm` and `[shell] tap_max_s`, so the window mode and the tap
limits can be set in the config as well as on the command line.

## Home screen and look

The design is in [docs/design/STYLEGUIDE.md](../../docs/design/STYLEGUIDE.md).

- **Background** (`background.rs`): a still picture of our own, drawn once for each size.
- **Icons:** 5 x 2 on a picture 1700 px wide or wider, else 4 x 2. The order is one list for both.
- **Open:** tap an app. When it comes to the front, what is shown stays for 250 ms, so
  that no other window flashes. **Arrange:** hold an app, then drag it; the minus badge hides
  it, the side bar takes up to four apps, and Undo and Done are at the top.
- **Side bar:** see [below](#side-bar). It is always on the left; a right-hand-drive layout is
  not made.
- **Settings, Display:** day, night or automatic colours, the size of the Android apps (100, 125 or
  150 percent), the quality of the maps, reduced motion, and a reset of the app layout. `carlinkd` keeps these choices
  (`shell.theme`, `shell.app_size_pct`, `shell.map_quality`, `shell.reduce_motion`, `shell.home`).
- **Settings, Apps:** ends an app and opens it again. An app with a running route, and all apps at once
  (Spotify and YouTube too), take a second tap. The switch below YouTube lets the next Short come by itself
  (`apps.youtube.shorts_autoplay`). **Settings, Driving:** "Fix" takes the map of Waze back to the
  car, and with a second tap off its north lock (Waze opens its settings for a moment for it).

To look at a screen without a window (a software-drawn PPM picture):

```
cargo run -p carlink-shell --example snapshot -- 1920x720 home night home.ppm
```

Screens: `home`, `arrange`, `arrange-bar`, `arrange-order`, `arrange-off`, `side-bar`, `opening`, `assistant`, `arrival`, `badge`, `setup`, `setup-expired`, the settings
pages `apps`, `apps-asks`, `driving`, `spotify`, `vehicle` and `about`, `wifi` and its pages (`wifi-password`, `wifi-wrong` and more, see `PAGES` in the example), `phone-keypad`, `phone-filter`, `music-results`, the calls
(`call-active`, `call-map` and more, see the example) and the names of `--screen`.

## Layout

The window size comes from the real window. The car's display (`Display` event)
supplies the physical width and the safe area; without a display the bench size
is used. A display smaller than 320 or larger than 4096 pixels on a side is refused
(logged once at `warn` with the reported numbers) and the bench size stays: the
numbers come from the car.

- The shell sets `pixels_per_point` to 1 every frame, so one point is one pixel.
- The car's `viewAreas` safe area (UNCONFIRMED for SYNC 4) becomes the origin and
  size of the whole layout. An empty area, one starting outside the window, or
  one under 200 px on a side leaves the full frame; one running past the edge is
  clamped.
- Millimetre sizes are used when the display reports a physical width of at
  least 20 mm. Otherwise pixels per millimetre are estimated from the height
  (clamped to 3 to 8).
- The sizes in `sizes.rs` hold for a picture 882 px high, 1334 or 1920 wide: no text under
  28 px, no control under 87 px, a side bar of 148 px. Another height scales them by
  height / 882, but not below 20 px for text and 48 px for controls.
- At 600 px height or less the layout is compact.
- Search screen: the keyboard and the field always get their room. When no result
  row would fit, the chip row is dropped first; if still none fits, no rows are
  shown. A row is never drawn over the keyboard.
- YouTube and Spotify search: the same keyboard. When no full-size result row fits,
  one lower row (at least 48 px) is used. With YouTube results to show on a short
  screen, the title goes first, then the player controls get lower, then they go;
  "Show video" stays. Longer lists have previous and next buttons beside the first
  row.
- Text that does not fit ends in an ellipsis; it does not get smaller.
- The side bar is placed from its own rectangle, so a safe area that starts below the
  top of the window moves everything in it.

## Touch

egui's click limits (6 px of movement, 0.8 s) suit a mouse. The shell sets them
every time the layout changes: movement up to `--tap-slop-px` (default 0.35 of
the touch target) and a press up to `--tap-max-s` (default 5 s) still count as a
tap on every button, tile and row. The value in use is logged once at start
(`touch: tap limits set`).

Keyboard keys go further: a key types when the finger lifts over the key it went
down on, however far it moved inside the key and however long it stayed. A finger
that slides off the key before lifting types nothing. Backspace repeats while
held. Text built with the keyboard is capped at 256 characters.

The design targets are the two sizes of the car's picture, 1334x882 and 1920x882.
800x480, 1280x720 and 1920x720 are tested too.

## Behaviour worth knowing

Who owns the centre of the screen:

- The shell's own screens paint the centre opaque. While an external app (Waze,
  Maps, the YouTube window, an Android app) is in front, the centre is
  transparent and the shell draws only its dock.
- Overlays sit above the external app, not instead of it. With Waze or Maps in
  front, an incoming call shows only its card and an arrival only its banner. The map
  stays visible around them. In `strip` mode the window grows to full size while one
  is up and shrinks back to the side bar afterwards. The type-into-app sheet is opaque.
- The assistant never covers an app: over one, only the clock turns into the amber
  microphone. The app keeps its size and its touches.
- A navigation app that is still opening is not uncovered yet: the message says that it
  opens, and the screen changes when the daemon reports it in front.
- The window holds its size: while it is not the one asked for (a compositor may
  shrink a new window to its usable area), the shell asks again once a second.
- Warnings and errors grow the window too, so they are seen beside a map. Other
  messages are not shown over an app.
- A fullscreen video hides the dock at once. The strip stays, see-through: a tap
  on the left edge brings the dock back for 5 s. It is also there during a call, under a
  card or a warning, and while the assistant works. A next turn does not bring it.
- Video gate, second line of defence: with the YouTube window in front and video
  not allowed, the shell takes the centre (opaque, full-size window) and shows
  "Video is hidden while the car is moving", whether or not the daemon hides the
  window.
- Home and Back leave an external app: the shell sends `GoHome` first. Opening a
  shell screen over an external app does the same. Home shows the launcher; Back
  shows the shell screen the app was opened from (the YouTube controls, or Settings
  after a sign-in page).
- YouTube: the launcher tile opens the real site (`Launch { app: YouTube }`). While it is in
  front the dock has Back, which sends `Video(Back)`: one page back on the site, or home from
  its first page (the daemon decides). Behind a closed motion gate Back leaves YouTube.
  The keyboard opens by itself when a text field on the page is tapped, and the microphone
  types what is said into that field. Nothing is submitted until Go is tapped.
- Sign-in pages: the keyboard opens by itself for a tapped field there too. A password is shown
  as dots and is never dictated. Go sends the form only when none of its fields is empty.
- YouTube: the button beside the search field on the YouTube screen opens the player
  without a search ("YouTube"), or brings its window back to the front while it
  plays ("Show video"). Both send `Launch { app: YouTube }`; playback is not touched.
  There is no button while the video gate is closed.
- Music (`ui/music.rs`): the player and the pages behind it, each asked for with
  `Music(Browse)` and answered by `MusicPage`. The last pages are kept, so Back shows
  them at once. Covers are asked for with `Music(Picture)` when they are first drawn,
  a few at a time, and unpacked on a thread of their own (`covers.rs`).
- The picture behind the player is the blurred cover, made once for each song. It goes on
  behind the side bar and stays until the next cover is there.
- Spotify sign-in: Settings has a button for each of the two accounts, "Spotify
  library" (Web API) and "Spotify player" (the Connect device on this Pi), with its
  state. A tap sends `Spotify(SignIn)`. The daemon opens the page as
  `AppId::Browser`, an external window like Waze, and Settings shows again when it is
  done. A failed sign-in shows its reason in the Spotify line. The shell never sees
  the sign-in address.
- A daemon-driven foreground change to a shell app (Phone, Spotify, Settings,
  Search) opens that screen; `YouTube` is an external window and never does.

What the daemon is told:

- `ScreenChanged` is sent when the visible shell screen changes and the shell
  owns the centre. Nothing is sent while an external app is in front, for a
  screen the daemon itself brought forward, or when guidance starts (the shell
  returns to the launcher underneath without reporting it). Once the shell owns
  the centre again, its screen is reported.
- After a reconnect the shell repeats the entry commands of the visible screen.
  It reports its screen after the daemon's `Foreground` replay, or 500 ms after
  `Hello` if none comes, so a reconnect with Waze in front reports nothing.
  Hellos are counted, so a disconnect, connect and hello that all arrive between
  two frames still count as a new daemon.
- The "connecting" cover stays until the daemon has said `Hello`. Its second line
  shows the daemon's car-link detail, else why the link last went down (for
  example a protocol version mismatch). That reason is also logged once per
  distinct reason: a protocol mismatch at `warn`, anything else at `info`.
- A daemon that hangs counts as gone. The shell sends `Ping` every 5 s; when nothing
  at all has arrived for 15 s, or a command cannot be written within 2 s, it closes
  the connection, shows the cover and reconnects. `Pong` is not passed to the UI.
- A disconnect drops the arrival banner and unread answers: they are not replayed,
  and a new daemon does not know their ids.
- A daemon message that does not parse is skipped; only its length is logged.

Calls and the assistant:

- An incoming call shows a card over any screen.
- A second call that rings during a call shows the same card. Answer puts the current
  call on hold; Decline rejects only the waiting one (`RejectWaiting`).
- The call on the phone screen has End, Mute, Keypad and Add Call; with two calls Swap and
  End all. Add Call (`CallState::can_add`) shows the pages of the phone while the call goes on, and
  `Dial` then places a second call. Nothing is sent to hold the first one: the phone does that for the `ATD` of
  a second call. Hold and Resume are there only where `CallState::can_hold` is set; they send `Swap` too.
- A call that starts from elsewhere (handset, assistant) opens the phone screen
  once, unless an external app is in front: then the map stays, the dock shows
  the caller's name and the Phone button turns green.
- The Recents tab of the phone lists the calls since the shell started, the missed ones in
  red; a tap calls back. It is there once there was a call. Calls from before are not known.
  A missed call puts a red number on the Phone icon until the phone was looked at.
- Pressing the clock or a turn starting from the steering wheel opens the assistant's card. It
  closes about 4 s after a turn the user did not open.
- Home, and Back while the assistant is open, cancel a running turn
  (`Assistant { start: false }`) before hiding it: a turn never runs without its
  indicator and Stop on screen.

### Side bar

From top to bottom:

- Arrows that ask the car for the other size of the picture, only while it offers one
  (`DisplayInfo::other_area`). They ignore more taps for 2 s or until the new size is there.
- The clock. A tap starts the assistant; while it works the clock is an amber microphone, and a tap ends it.
- Signal and Wi-Fi, crossed out when missing, and a green dot while the picture goes to the car.
- Four fixed apps (Waze, Spotify, Phone and Assistant at first), chosen by dragging or in Settings, Display,
  Side bar. A mark shows the one in front; one without a place shows inside Home. A red dot marks news.
- The next turn (see below).
- End during a call, with 12 px above Home where a tap does nothing. Otherwise Back, only over an external app: our own deeper pages have a Back of their own.
- Home. Held for 0.9 s over an app it opens the type-into-app sheet. That types into the focused field with
  `TypeText`. Go sends the text; it is never logged. The sheet closes, and its text is dropped, as soon as
  another app or a shell screen comes to the front.

### Next turn

`ShellEvent::Turns` comes only when `nav.control.turns` is on (off by default, see the README of the
repository). `ui/turn.rs` shows it in the side bar and in a line above the icons of the home screen. In the
bar it is also there beside an external app, above Back, but never beside the map it comes from. A tap opens the app that said the turn (`Guidance::app`), which may be another
than the one of the last route in `NavStatus`.

- The daemon counts the distance down and drops what is too old. The shell reckons nothing: when the daemon
  has no turn, the numbers are gone in the next picture and only their ground stays for 3 s.
- A turn of unknown direction has no arrow, and neither has a roundabout.
- The window is woken only when another number or word is to be shown (`Inbox::is_news`): beside an app only for
  what the bar shows, beside the map of the turn or a video that fills the screen for nothing. The daemon says the turn once a second at most, so
  that is one picture a second at most, near a turn, and far fewer on a long road. In strip mode the window is only
  as wide as the bar, so one costs 148 x 882 px: 11 % of the small picture, 8 % of the wide one. The app beside it
  is not drawn again. There is no fade, which would be several pictures.
- To look at it: `turn-home-`, `turn-spotify-`, `turn-call-`, `turn-gap-`, `turn-app-`, `turn-appgap-` or `turn-appcall-` with a word of `demo::turn`, such as
  `turn-spotify-long`, as the screen of the example `snapshot`. In the demo, start a route to a destination.

Settings:

- Wi-Fi (`ui::wifi`): while its list is open the shell sends `WifiCommand::Look` every 5 s, otherwise the daemon does
  not look around while a network is joined. A password is typed only while `keyboard_allowed`; it stays in the shell
  until the network is joined or the page is left, `Debug` does not show it, and its memory is wiped. In the demo
  every password works except `00000000`.
- Usual places (`ui::places`): the card over a map answers with `RoutineCommand::Go` or `Close`; a card that has just
  come takes no tap for 0.4 s. The settings ask for the list when their page opens and after each change. Pictures:
  `place`, `place-named`, `place-alone`, `places` and its pages.
- One level per page, each with Back: Driving, Spotify, Display, Bluetooth, Vehicle (outside temperature,
  range and fuel, "Not known" when the car says nothing) and About.
- The Assistant line shows the estimated cost of today and of the month and the daily
  budget, in the warning colour once the budget is used up.

Search, lists and text:

- No internet (`settings.online == false`): the search screen shows "No internet:
  recents only, Go uses the text as typed" above the recents, and offers no
  suggestion rows for typed text.
- Arrival banner: Go sends `ResolveArrival { accept: true }`, Dismiss sends
  `accept: false`. The countdown drops the banner without an answer.
- Toasts appear at the top of the content area (under the arrival banner),
  newest first, at most three. A tap dismisses one. They never cover the
  keyboard.
- The contact filter and the Spotify search use the whole content area while
  their keyboard is open, so the keys are as large as on the search screen. The
  contact list narrows as the name is typed.
- The dial pad has a `+` key, offered as the first character only.
- The launcher shows the 8 fixed tiles, then one tile per Android app the daemon
  lists by package (`AppId::Android`), at most 8.
- The daemon link has a bounded queue: a snapshot replaces the queued snapshot of
  the same kind; answers and toasts are capped at 256; connect and disconnect
  stay in order. A covered window cannot grow it without limit.
- The home screen and the side bar beside an app are drawn again only for a touch, an event or a
  new minute. The vehicle data that comes every second does not wake the window.
- Answers for fuel stops, Spotify and YouTube search, and contacts are kept only
  when they match the newest request of their list.
- Autocomplete requests that get no answer within 5 s are sent again.

## Modules

- `sizes`: every size and position, without logic. `screen::grid` draws with them.
- `app`: `ShellApp` (the eframe application), `Transport` (daemon thread or demo daemon), `UiAction`, the window mode and the state watches.
- `inbox`: the bounded, coalescing queue between the IPC thread and the UI.
- `ui::{dock, turn, home, search, media, phone, overlay, settings, widgets}`: drawing and hit-testing. `widgets::gated_keyboard` is the only keyboard entry point.
- `state`: everything the screens show, built from daemon events. Toasts, the arrival banner, motion gates, per-list request ids.
- `search`: destination search model. Debounce 300 ms, minimum 3 characters, 200-entry cache (least recently used goes first), stale answers dropped, pending requests re-sent after 5 s.
- `keyboard`: on-screen keyboard model with letters and two layers of symbols (all of printable ASCII), one-shot shift, backspace auto-repeat (400 ms delay, 80 ms interval), 256-character cap.
- `layout`: geometry for every screen from the window size and the safe area.
- `screen`: screen stack (max depth 8). `Screen::app_id` is `None` for the YouTube controls.
- `tiles`: launcher tiles; 8 fixed tiles in a fixed order, then up to 8 Android apps from the daemon's list.
- `icons`: 39 icons drawn with egui shapes (no image files, no font glyphs).
- `theme`: dark and light palettes, contrast checks, night mode.
- `demo`: fake daemon used by `--demo`. Scripted incoming and waiting call, Spotify sign-in, arrival, assistant reply, and parked/moving vehicle.
- `ipc_client`: tokio thread with a reconnect loop (1 s delay), sends `Hello`, checks the protocol version, pings, logs each distinct down reason once. `command_name` gives the log name of a command.
- `format`: clock, distance, speed, temperature, durations, phone digits, pairing code grouping.

"Set up with your phone" in Settings asks the daemon for a one-time code and shows
the setup page as a QR code, with the address and code to type beside it. Closing
the sheet ends the pairing. The link is never logged.

## Tests

```
cargo test -p carlink-shell
cargo clippy -p carlink-shell --all-targets
cargo check -p carlink-shell --target aarch64-unknown-linux-gnu
```

Unit tests cover the pure modules, the inbox, the IPC client (including a
loopback session test, and a hung daemon under a paused clock) and the app logic run
against the demo daemon. The YouTube, Settings and call-card buttons are tapped with
synthetic pointer events (`ui::testing`). The keyboard is also driven through a headless `egui::Context` with synthetic
pointer events (press, move, lift). Nothing in the tests needs a window or a
display; the rest of the drawing code is checked by compiling and by the truck
list below.

## Needs testing in the truck (not verifiable on Windows)

1. IPC: the shell reconnects after `carlinkd` restarts; the connecting cover shows while the daemon is away and nothing underneath can be tapped.
2. Layout on the real display: 1334x882, and 1920x882 after a tap on the arrows (including the dock width and the touch target size). Check the `viewAreas` safe area: the dock and keyboard must sit inside what Ford shows. Check that the unknown-size fallback looks right.
3. Window mode: `strip` (default) and `transparent` with Waze, Google Maps and YouTube in front. Check that touches reach the external app in the centre, that the dock stays usable, and that the window grows back for shell screens, the call card and the arrival banner. While an overlay is up over Waze or Maps the map must stay visible around it: this needs the compositor to honour the window's transparency and to stack the shell above the app. While the window is grown, touches on the map go to the shell, not to the app. With `shell.touch_beside_cards = true` (off, not tried in the car) only the side bar, the cards and 12 px around them take touches, through the input region of the window (`touch_area.rs`). To try it: set it in `/etc/carlink/carlink.toml`, restart `carlinkd`, put Waze in front and have the phone ring. Then move the map beside the card: it has to follow, and Answer and Decline have to work, also with a finger that is already on the map when the card comes. The same with a warning and with a destination from the phone. Afterwards the side bar, Home, a shell screen and the keyboard sheet must take every touch again. The log says "the window takes all touches, also beside a card" when the compositor does not offer it. The labwc rule for the `carlink-shell` app id (anchored at the left edge) must be in place for strip mode.
4. Touch: targets are comfortable with a finger; press-and-hold backspace repeats. Tune `--tap-slop-px` and `--tap-max-s` on a rough road: taps and keys must not be dropped, and a finger resting between two buttons must not press the wrong one. Check that the touch screen delivers a release at the lift position (the keys rely on it).
5. Keyboard: the motion gate closes the keyboard only when the car is moving and the setting is off, on search, Spotify, YouTube and the type-into-app sheet.
6. Assistant: over our own screens the card opens on the steering-wheel button without a tap and closes after the turn. Over an app only the amber microphone in the side bar shows, the picture does not change size and the map takes touches. Tapping the microphone ends the turn.
7. Arrival banner: Go starts guidance, Dismiss drops the banner, the countdown clears it, and the text shows the sender.
8. Incoming call card: shows over Waze and over the launcher; Answer and Decline work; the card goes when the call stops ringing. The same with a second call during a call, then Swap, End and End all (each depends on what the phone link supports).
9. Type-into-app sheet: holding Home over an app opens it; it types into a Waze or Maps text field, and into the fields of a Spotify sign-in page; Go clears the field; nothing is logged.
10. "Set up with your phone": an iPhone reads the QR code from the seat, by day and by night. Pairing: the six-digit code and the URL are readable at arm's length; Bluetooth passkey confirmation works with a real phone and opens the pairing screen by itself.
11. Theme: dark from the first start, Waze and Google Maps too; `auto` follows night mode from the car; light palette is readable in daylight.
12. Glyphs: the drawn icons are recognisable at the sizes used in the side bar and in tiles.
13. Wayland/labwc: `--fullscreen` works; the window is not decorated; the app id is `carlink-shell`; the window is not blocked by vsync (vsync is off on purpose).
14. Clock: correct local time (chrono uses the system zone; check the Pi's timezone).
15. Long names and labels: truncation with an ellipsis does not overlap buttons.
16. "Show video" brings the YouTube window back while it plays, and Back returns to its controls. Video in motion: the gate hides the video screen when the setting is off and the car is moving; the volume and seek buttons respond. With the YouTube window in front the shell's notice must cover it (the shell window has to stack above Chromium).
17. Spotify: both sign-ins from Settings, in the browser on the Pi. Tapping the progress bar seeks; the plus button queues a song without leaving the list. Browse, artist, album, radio and search open from the player, and Back goes through them.
18. Reconnect: restart `carlinkd` while the Phone or Search screen is open; the screen comes back with its list refreshed. Restart it with Waze in front: the daemon must not be told the launcher is in front. Check that `carlinkd` replays `Foreground` within 500 ms of `Hello`.
19. Dock with a non-zero safe-area origin (`viewAreas`, UNCONFIRMED): everything in the side bar sits inside it.
20. Android tiles: an app the owner configured appears after the fixed tiles and launches; the shell treats it as an external app (transparent centre, dock only).
21. A voice-placed call while navigating: the map stays, the dock shows the caller and the green Phone button.
