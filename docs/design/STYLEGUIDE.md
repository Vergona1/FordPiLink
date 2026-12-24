# FordPiLink style guide

The design contract for `carlink-shell`. Exact values are in [tokens.json](tokens.json); the
tappable prototype is [index.html](index.html). Where this guide and the prototype differ, this
guide wins.

The look follows CarPlay's habits (a dock, large app icons, one task per screen) with our own
artwork. Apple's icons, fonts and wallpapers are not used.

## 1. Principles

1. **Read it in a glance.** One main thing per screen. Labels are one or two words.
2. **Colour belongs to the apps.** App icons are the only strong colours on the home screen.
   Our own accent, trail-marker orange, means "you can act on this" or "this is selected".
3. **The land stays behind.** The ridge background never sits under small text without a card,
   and moves slowly enough to ignore.
4. **Every touch answers at once.** A press shows within 90 ms, even when the app is slow.
5. **Nothing jumps.** The dock, Home and the clock stay in the same place on every screen.

## 2. Colour

Day is a pale high-desert morning; night is the same place after dark, not an inverted copy.
`shell.theme = auto` follows the car's night signal. Before the car has sent one, use night.

| Token | Day | Night | Use |
|---|---|---|---|
| `sky_top` / `sky_bottom` | `#B7D5DC` / `#EDF4F2` | `#091A24` / `#1B3C4A` | Background gradient |
| `ridge_far` / `mid` / `near` | `#C3DADD` / `#ADCBCF` / `#96BABF` | `#1D3D4A` / `#16313D` / `#0F2530` | Ridge layers |
| `dock` | `#E4EFF0` | `#0B1B24` | Dock, opaque |
| `surface` | `#FFFFFF` | `#1D3A47` | Cards, keys, rows |
| `surface_hi` | `#D5E5E8` | `#2D5565` | Pressed, selected row |
| `text` / `text_dim` | `#10242C` / `#45606A` | `#F2F7F8` / `#A9C0C8` | Main / supporting text |
| `accent` / `on_accent` | `#B33F0C` / `#FFFFFF` | `#FF8A4C` / `#24100A` | Primary action, selection |
| `warning` / `danger` / `ok` | `#7A5200` / `#A8124A` / `#1B6E43` | `#FFD25E` / `#FF6F91` / `#6FDDA0` | Status, always with an icon or word |

Rules:

- `text` on `surface`, `dock` and every background colour: at least 7:1. `text_dim` on `surface`
  and `dock`: at least 4.5:1. `on_accent` on `accent`: at least 4.5:1. Unit tests enforce this.
- `text_dim` is not used on the ridge background or on `surface_hi` (4.26:1 at night). When a row is
  pressed or selected, its supporting text switches to `text`.
- Status is never colour alone.
- Theme changes cross-fade over 400 ms, once. They do not restart the screen.

## 3. App icons

| App | Tile | Glyph |
|---|---|---|
| Destination | accent orange `#B33F0C` | white flag |
| Waze | `#33CCFF` | dark |
| Google Maps | white | its four colours |
| Spotify | `#1ED760` | near-black |
| YouTube | `#FF0033` | white |
| Phone | `#12803F` | white |
| Assistant | `#4B3B8F` | white |
| Settings | `#5B6B73` | white |

- App colours are the same day and night.
- Icon source, in order: a PNG the owner put in the icon folder; the icon of the app installed in
  Waydroid; our own drawn glyph on the app's colour. Decode off the UI thread, limit files to 1 MB
  and 1024 px, and show the drawn glyph until the image is ready. Never download icons.
- Shape: a square of 1.35 touch with a 0.32 touch corner radius, cropped by us so all icons match.
- No gloss, glow or border. The white Google Maps tile gets a 1 px `surface_hi` edge by day.
- Running apps have a short accent bar under the label. A missing app is shown at 45 % opacity
  and a tap says what to do ("Waze isn't installed yet").

## 4. Type

**Barlow** (SIL Open Font License), whose shapes come from highway signs and number plates.
Bundle Medium (500) and SemiBold (600) in the binary; fall back to egui's font for missing glyphs.

| Role | Size | Weight |
|---|---|---|
| Clock | 0.46 touch | 600 |
| Title | 0.54 touch | 600 |
| Body, buttons | 0.36 touch | 500 |
| App label | 0.30 touch | 500 |

Nothing is smaller than 15 px. Use sentence case. Numbers that change use fixed-width digits.
Long text ends in an ellipsis; it does not scroll sideways.

## 5. Size and layout

`touch` is `shell.min_touch_target_mm` (default 12 mm) in pixels, already computed by `Layout`.
Every control is at least 1 touch in both directions, including its invisible margin.

```
1920x720                                              800x480
+------+-------------------------------+-----------+  +-----+----------------------+
| 9:41 |  [ ]   [ ]   [ ]   [ ]        | Next turn |  |9:41 | [ ]  [ ]  [ ]  [ ]   |
| pin  |  Dest  Waze  Maps  Spotify    +-----------+  |pin  | Dest Waze Maps Spot. |
| pin  |  [ ]   [ ]   [ ]   [ ]        | Playing   |  |pin  | [ ]  [ ]  [ ]  [ ]   |
| pin  |  YT    Phone Asst  Settings   +-----------+  |     | YT   Phone Asst Set. |
| Home |           page dots           | Range     |  |Home |        dots          |
+------+-------------------------------+-----------+  +-----+----------------------+
```

- **Dock**: 1.45 touch wide, on the driver's side (left; right when the car reports right-hand
  drive). Clock and status at the top, up to three pinned apps, Home at the bottom. On a short
  screen drop the third pin first, then the second. Home is never dropped.
- **Grid**: four columns by two rows. More apps make more pages; swipe sideways or tap a dot.
- **Side column**: only when the content area is wider than 2.2 times its height. It shows
  guidance, what is playing, and range. A card with no data is left out, not shown empty.
- Stay inside the car's safe area. Side gaps are 0.12 touch between items, 0.3 around the edge.

## 6. Tapping and arranging apps

| Gesture | Result |
|---|---|
| Tap an icon | Icon dims at once; the app opens from the icon |
| Tap Home | Closes back to the grid. In arrange mode, same as Done |
| Hold an icon 550 ms | Arrange mode; the held icon is already picked up |
| Drag in the grid | Other icons move aside; drop to place |
| Hold at a side edge 600 ms while dragging | Goes to the next page |
| Drop on the dock | Pins the app there, replacing that pin. It also stays in the grid |
| Tap the minus badge | Hides the app from the grid, or unpins it from the dock |
| Tap a hidden app | Puts it back at the end |
| Swipe sideways | Changes page |

- In arrange mode, icons get an outline and a minus badge. They do not shake,
  because shaking makes labels hard to read.
- A top bar shows "Drag apps to arrange", Undo and Done. Leaving for 20 s ends the mode and saves.
- Settings and Phone can be moved but not hidden.
- Movement past the tap allowance before 550 ms is a swipe, not a hold.
- An incoming call ends arrange mode and saves first.
- Save the order, pins and hidden list by app id, atomically, through the daemon (the shell keeps no
  state). Ignore unknown ids, add new apps at the end, and fall back to the default order if the
  file is damaged. Settings has "Reset app layout".

## 7. Motion

| Moment | Time |
|---|---|
| Press | 90 ms, icon to 94 % and dimmed |
| Open app | 240 ms, grows from its icon |
| Close app | 200 ms |
| Icons moving aside | 180 ms |
| Overlay in or out | 180 ms |
| Day/night fade | 400 ms |

Easing is `cubic-bezier(0.2, 0.8, 0.2, 1)`. Input is accepted during every animation. A slow app
shows its icon and "Opening Waze" after 400 ms, and "Waze is taking a while" with Close after 10 s.
**Reduce motion** in Settings turns all of these into plain fades and stops the background.

## 8. Moving background: Ridgeline

Three ridge layers drift sideways at different speeds under a sun or moon. The sun or moon sits in
the gap between the middle columns, half behind the far ridge, so it never touches an icon or label.

- Modes: **On** (default) and **Off**. It moves on the home screen whether parked or driving, and keeps
  moving in arrange mode and behind the assistant panel. There is no link to vehicle speed and no idle timeout.
- It pauses only while an app or one of our full screens covers it, and when the Pi reports low voltage or
  heat. While paused the shell must request no repaints.
- It runs at 8 frames a second, because every frame costs capture, encoding, power and heat.
- When it pauses it stays where it is; it does not snap back.
- Draw ridges as cached meshes that are only moved, not rebuilt each frame.

## 9. Parts

- **Primary button**: accent fill, 1 touch high, 0.5 touch radius. At most one per screen.
- **Button**: `surface`; pressed `surface_hi`. Destructive buttons use `danger` text and a clear verb.
- **Row**: 1 touch high; icon, title, supporting text, one action. The whole row is the target.
- **Choice bar**: two to four options; the selected one is filled with the accent.
- **Card**: `surface`, 0.28 touch radius, no shadow.
- **Slider**: 1 touch high target, 0.16 touch track. Sends the value on release and at most 5 times a second.
- **Toast**: top of the content area, 4 s, one at a time; errors stay 8 s and offer the fix.
- **Keyboard**: existing layout; keys use `surface`, Go uses the accent.
- **App screens of ours** (music, video, phone) keep our surfaces and use the app's colour only on
  their main control.

## 10. Assistant

A panel across the bottom third; the screen behind stays visible and is not dimmed to black.

| State | Picture | Words |
|---|---|---|
| Listening | Bars follow the microphone level | What it has heard so far |
| Waiting for you to finish | A line fills over the 2 seconds of quiet | "Go ahead, I'm still listening" |
| Working | Slow three-dot step | What it is doing: "Finding fuel nearby" |
| Speaking | Steady bars | The reply, two lines at most |
| Problem | Warning icon | What happened and what to do |

Tapping outside, Home or the voice button cancels. A call takes over at once.

## Music

- Dark by day too. The cover, blurred and dimmed, drifts behind everything; its brightest spot is
  limited so that white text stays readable on a white cover.
- **Player**, as in CarPlay: the cover on the left; title, artist and album, progress, and the buttons
  beside it. The artist and the album are links. Below: Browse, Artist radio, Search.
- **Pages** (start page, artist, album, playlist): songs are rows, everything else stands on shelves of
  covers. Pages follow the finger and roll on. A page's picture, name, Play and Shuffle stay on the left.
- Spotify's green marks Play, what is on, and the song that plays. What is on also has a dot, so it is
  not told by colour alone.
- Back goes through the pages one by one, then to where the music was opened from.
- No volume buttons: the car's own knob does that.

## 11. YouTube

Tapping YouTube opens the real website in its own window, not a control screen of ours.

- Always dark, day and night: the browser reports a dark colour preference. The dock uses the night
  colours beside it.
- The full site (`www.youtube.com`), touch enabled, scaled so controls are finger-sized: about 1200 CSS px
  wide on the 12-inch screen and 720 on the 8-inch one. Swiping scrolls with momentum. No mouse pointer.
- The window fills everything beside the dock. Over a fullscreen video the dock goes away after five
  seconds; a tap on the left edge brings it back for five more.
- While YouTube is in front the dock shows **Back**, **Microphone**, **Keyboard** and **Home**. They take
  the place of the pins, also at 800x480.
- **Back** goes one page back and the list keeps its scroll position. In fullscreen it first leaves
  fullscreen. On the first page it goes to our home screen. Playback continues when leaving with Home.
- Tapping a text box on the page opens the keyboard panel by itself. The page scrolls so the box stays visible.
- The site's own voice button is hidden, because it does not work in this browser. Ours replaces it.
- No connection: our own card, "YouTube can't load. No internet." with Try again. Never the browser's error page.
- Sign-in is optional and is done by the owner on the page.

## 12. Microphone for typing

- One microphone button, next to the keyboard wherever text can be typed: YouTube, Destination, contacts,
  Waze and Google Maps.
- Press once: tone, the button turns accent, "Listening". Words appear in the text box as they are spoken.
- It stops after 2 seconds of quiet, on a second press, or on Stop. The text stays for editing and is **not**
  submitted by itself.
- With no text box selected on YouTube, it uses the search box and replaces what was there. In a selected
  box it adds at the cursor.
- This is typing, not the assistant: nothing said is answered or acted on. The assistant button and this
  button are never both active; starting one stops the other. A call stops it.
- Never into a password box. The words are not logged.
- Problems say what to do: "Can't hear you. Check the microphone.", "No internet. Use the keyboard."

## 13. Words

Plain, short, sentence case. Say what happened and what to do: "No internet. Starlink may still be
starting." Never show codes; put them in Settings, under Details. Buttons keep one name throughout:
Go, Done, Undo, Close, End call.

## 14. Build notes for `carlink-shell`

- `theme.rs`: replace both palettes with these tokens and add the sky, ridge and app colours. Keep
  the contrast tests and extend them to the ridge colours.
- `tiles.rs` and `ui/home.rs`: tiles take an ordered layout from the daemon instead of a fixed order.
- New core pieces: a persisted `HomeLayout { order, dock, hidden }`, an IPC command to save it, an
  event to replay it, and config keys for background on/off and reduced motion.
- Default order: Destination, Waze, Google Maps, Spotify, YouTube, Phone, Assistant, Settings, then
  Android apps. Default pins: Destination, Phone, Assistant.
- Test: order round-trip, unknown and duplicate ids, drag across pages, hold against swipe, pin
  replace, 800x480 and 1920x720, right-hand drive, and no repaint requests while the background is stopped.

## 15. Check in the truck

Colours in direct sun and at night, icon size at arm's length, the 550 ms hold on a rough road,
whether the dock clears Ford's own controls, and the extra power the moving background uses.
