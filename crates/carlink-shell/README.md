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
| `--size WxH` | Window size, 320 to 4096 per side, until the daemon reports the car's display. After that the window follows the display. |
| `--demo` | Use the built-in fake daemon. No network, no Pi. |
| `--screen NAME` | First screen of the demo (`home`, `search`, `fuel`, `now-playing`, `video`, `phone`, `settings`, `pairing`), to look at one screen on the bench. Needs `--demo`. |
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
  - `dev_width`, `dev_height`: window size when there is no car display and no `--size` (default 1280x720; each side is kept within 320 to 4096).
  - `theme`: `auto`, `light` or `dark`. `auto` follows the car's night signal.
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

- **Background** (`background.rs`): drawn ridges that drift all the time, parked or driving.
  It rests only when the Pi is hot or gets too little voltage (`power.rs`), or when it is
  switched off under Settings, Display.
- **Open:** tap an app. **Arrange:** hold an app, then drag it; the minus badge hides it, the
  dock takes up to three pinned apps, and Undo and Done are at the top.
- **Dock:** Home at the bottom, the pinned apps above it. With YouTube in front it has Home,
  Back, Keyboard and Microphone instead.
- **Settings, Display:** day, night or automatic colours, moving or still background, full or
  reduced motion, and a reset of the app layout. `carlinkd` keeps these choices
  (`shell.theme`, `shell.moving_background`, `shell.reduce_motion`, `shell.home`).
- The dock is always on the left; a right-hand-drive layout is not made.

To look at a screen without a window (a software-drawn PPM picture):

```
cargo run -p carlink-shell --example snapshot -- 1920x720 home night home.ppm
```

Screens: `home`, `arrange`, `opening`, `setup`, `setup-expired`, `display` and the names of `--screen`.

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
- Touch targets are `min_touch_target_mm` times pixels per millimetre times the
  scale, clamped to 48 to 160 px.
- The dock is 1.45 touch targets wide (72 to 220 px).
- At 600 px height or less the layout is compact.
- Search screen: the keyboard and the field always get their room. When no result
  row would fit, the chip row is dropped first; if still none fits, no rows are
  shown. A row is never drawn over the keyboard.
- YouTube and Spotify search: the same keyboard. When no full-size result row fits,
  one lower row (at least 48 px) is used. With YouTube results to show on a short
  screen, the title goes first, then the player controls get lower, then they go;
  "Show video" stays. Longer lists have previous and next buttons beside the first
  row.
- The clock, the dock readouts and button labels get smaller (down to 55 percent)
  when they would not fit their place.
- The dock is placed from its own rectangle, so a safe area that starts below the
  top of the window moves the clock, the status icons and the readouts with it.
  Readouts that would run into the top dock button are left out.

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

Two reference sizes are the design targets: 800x480 (8-inch class) and 1920x720
(12-inch class).

## Behaviour worth knowing

Who owns the centre of the screen:

- The shell's own screens paint the centre opaque. While an external app (Waze,
  Maps, the YouTube window, an Android app) is in front, the centre is
  transparent and the shell draws only its dock.
- Overlays sit above the external app, not instead of it. With Waze or Maps in
  front, an incoming call shows only its card, an arrival shows only its banner,
  and the assistant shows a compact bar along the bottom (status line, last
  transcript line, Stop or Speak, Close; 1.6 touch targets high). The map stays
  visible around them. In `strip` mode the window grows to full size while an
  overlay is up and shrinks back to the dock afterwards. The type-into-app sheet
  is opaque.
- The window holds its size: while it is not the one asked for (a compositor may
  shrink a new window to its usable area), the shell asks again once a second.
- Warnings and errors grow the window too, so they are seen beside a map. Other
  toasts do not: in `strip` mode they wait behind the external app.
- A fullscreen video hides the dock after 5 s. The strip stays, see-through: a tap
  on the left edge brings the dock back for another 5 s.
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
  without a search ("Open YouTube"), or brings its window back to the front while it
  plays ("Show video"). Both send `Launch { app: YouTube }`; playback is not touched.
  There is no button while the video gate is closed.
- Music (`ui/music.rs`): the player and the pages behind it, each asked for with
  `Music(Browse)` and answered by `MusicPage`. The last pages are kept, so Back shows
  them at once. Covers are asked for with `Music(Picture)` when they are first drawn,
  a few at a time, and unpacked on a thread of their own (`covers.rs`).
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
- The call card on the phone screen has Hold or Resume, and after a second call was
  answered Swap and End all. All but End all send `Swap`. The daemon does not report
  a held call behind the current one, so the shell infers it: the waiting call became
  the current one while the first was still connected. A waiting call that rings on
  after the first one ended is a single call. If the other side of a held call hangs up, Swap stays until the
  phone is idle and then acts as Hold.
- A call that starts from elsewhere (handset, assistant) opens the phone screen
  once, unless an external app is in front: then the map stays, the dock shows
  the caller's name and the Phone button turns green.
- Pressing the microphone or a turn starting from the steering wheel opens the
  assistant. It closes about 4 s after a turn the user did not open.
- Home, and Back while the assistant is open, cancel a running turn
  (`Assistant { start: false }`) before hiding it: a turn never runs without its
  indicator and Stop on screen.

Dock:

- Readouts, when known: outside temperature, range, fuel level, and speed while
  moving.
- With Waze or Maps in front, or while guidance runs, the dock has a Search
  button that opens destination search in one tap.
- Over an external app the keyboard button opens the type-into-app sheet. It
  types into the focused Android field with `TypeText`. Go sends the text; the
  text is never logged. The sheet closes, and its text is dropped, as soon as
  another app or a shell screen comes to the front.

Settings:

- On a very short screen the status lines that do not fit are left out, last first.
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
- Answers for fuel stops, Spotify and YouTube search, and contacts are kept only
  when they match the newest request of their list.
- Autocomplete requests that get no answer within 5 s are sent again.

## Modules

- `app`: `ShellApp` (the eframe application), `Transport` (daemon thread or demo daemon), `UiAction`, the window mode and the state watches.
- `inbox`: the bounded, coalescing queue between the IPC thread and the UI.
- `ui::{dock, home, search, media, phone, overlay, settings, widgets}`: drawing and hit-testing. `widgets::gated_keyboard` is the only keyboard entry point.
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
2. Layout on the real displays: 800x480 and 1920x720 (including the dock width and the touch target size). Check the `viewAreas` safe area: the dock and keyboard must sit inside what Ford shows. Check that the unknown-size fallback looks right.
3. Window mode: `strip` (default) and `transparent` with Waze, Google Maps and YouTube in front. Check that touches reach the external app in the centre, that the dock stays usable, and that the window grows back for shell screens, the call card, the assistant bar and the arrival banner. While an overlay is up over Waze or Maps the map must stay visible around it: this needs the compositor to honour the window's transparency and to stack the shell above the app. While the window is grown, touches on the map go to the shell, not to the app. The labwc rule for the `carlink-shell` app id (anchored at the left edge) must be in place for strip mode.
4. Touch: targets are comfortable with a finger; press-and-hold backspace repeats. Tune `--tap-slop-px` and `--tap-max-s` on a rough road: taps and keys must not be dropped, and a finger resting between two buttons must not press the wrong one. Check that the touch screen delivers a release at the lift position (the keys rely on it).
5. Keyboard: the motion gate closes the keyboard only when the car is moving and the setting is off, on search, Spotify, YouTube and the type-into-app sheet.
6. Assistant overlay: the panel opens on the steering-wheel button without a tap, the status and level bar follow the car's microphone, Speak/Stop toggles the daemon turn, and the panel closes after a turn the user did not open. Over Waze or Maps it is the compact bar and the map stays visible. Home during a turn stops it.
7. Arrival banner: Go starts guidance, Dismiss drops the banner, the countdown clears it, and the text shows the sender.
8. Incoming call card: shows over Waze and over the launcher; Answer and Decline work; the card goes when the call stops ringing. The same with a second call during a call, then Swap, End and End all (each depends on what the phone link supports).
9. Type-into-app sheet: the dock keyboard button types into a Waze or Maps text field, and into the fields of a Spotify sign-in page; Go clears the field; nothing is logged.
10. "Set up with your phone": an iPhone reads the QR code from the seat, by day and by night. Pairing: the six-digit code and the URL are readable at arm's length; Bluetooth passkey confirmation works with a real phone and opens the pairing screen by itself.
11. Theme: `auto` follows night mode from the car; light palette is readable in daylight.
12. Glyphs: the drawn icons (including the new Keyboard, Rewind and Forward) are recognisable at the sizes used on the dock and in tiles.
13. Wayland/labwc: `--fullscreen` works; the window is not decorated; the app id is `carlink-shell`; the window is not blocked by vsync (vsync is off on purpose).
14. Clock: correct local time (chrono uses the system zone; check the Pi's timezone).
15. Long names and labels: truncation with an ellipsis does not overlap buttons.
16. "Show video" brings the YouTube window back while it plays, and Back returns to its controls. Video in motion: the gate hides the video screen when the setting is off and the car is moving; the volume and seek buttons respond. With the YouTube window in front the shell's notice must cover it (the shell window has to stack above Chromium).
17. Spotify: both sign-ins from Settings, in the browser on the Pi. Tapping the progress bar seeks; the plus button queues a song without leaving the list. Browse, artist, album, radio and search open from the player, and Back goes through them.
18. Reconnect: restart `carlinkd` while the Phone or Search screen is open; the screen comes back with its list refreshed. Restart it with Waze in front: the daemon must not be told the launcher is in front. Check that `carlinkd` replays `Foreground` within 500 ms of `Hello`.
19. Dock with a non-zero safe-area origin (`viewAreas`, UNCONFIRMED): clock and readouts sit inside the dock. On 800x480 with five or six dock buttons, check which readouts remain.
20. Android tiles: an app the owner configured appears after the fixed tiles and launches; the shell treats it as an external app (transparent centre, dock only).
21. A voice-placed call while navigating: the map stays, the dock shows the caller and the green Phone button.
