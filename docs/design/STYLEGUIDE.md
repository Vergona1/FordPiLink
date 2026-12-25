# FordPiLink style guide

The design contract for `carlink-shell`. Exact values are in [tokens.json](tokens.json) and in
`crates/carlink-shell/src/sizes.rs` and `theme.rs`. The prototype [index.html](index.html) shows
another look; this guide wins.

The layout follows CarPlay (a side bar, large app icons, one task per screen) with our own artwork.
Apple's icons, fonts and wallpapers are not used.

## 1. Principles

1. **Two sizes, one design.** The car's picture is 1334 or 1920 px wide and 882 px high. The side
   bar, text and controls have the same pixels in both; only the grid and the content differ. From
   1700 px on the wide form is used. Another height scales everything by height / 882.
2. **Read it in a glance.** One main thing per screen. Labels are one or two words.
3. **Every touch answers at once**, in the next frame, even when the app is slow.
4. **Only the finger moves things.** Screens change with a cut. Nothing is drawn again while nothing
   changes.
5. **Nothing jumps.** The side bar, Home and the clock stay in the same place on every screen.
6. **The app stays.** Home, another app or the assistant never close an app or change its size.

## 2. Text and controls

| Name | Size | Use |
|---|---|---|
| Title | 52 bold | Song, screen title, caller |
| Heading | 40 bold | Section |
| Control | 38 | Buttons, names in lists |
| Body | 34 | Tabs, tiles, values, the clock in bold |
| Small | 31 | App names, times, second lines |

- No text is smaller than 28 px. If it does not fit, use fewer words, then an ellipsis.
- No control is smaller than 87 px (its hit area; the drawing may be smaller). Main controls have 100.
- On another height: at least 20 px for text and 48 px for controls.
- One finger, one tap. The font is Inter, from the package `fonts-inter`.

## 3. Colour

| Token | Day | Night | Use |
|---|---|---|---|
| `background` | `#F2F2F7` | `#0B0B14` | Screens, and the strip beside an app (always the night one there) |
| `surface` / `surface_hi` | `#FFFFFF` / `#DADAE2` | `#1C1C24` / `#414148` | Cards, chosen things |
| `text` / `text_dim` | `#000000` / `#59595C` | `#FFFFFF` / `#B0B0B3` | Main / second line |
| `accent` | `#2A5BE0` | `#5E8BFF` | What can be done, what is chosen |
| `amber` | `#F7B731` | `#F7B731` | The assistant is at work |
| `warning` / `danger` / `ok` | `#8A5A00` / `#C81E14` / `#1B7A36` | `#F7B731` / `#FF3B30` / `#34C759` | Status, always with a sign or word |
| `badge` | `#E0261C` | `#E0261C` | News, with white numbers |

- `text` on every plain ground: at least 7:1. `text_dim` and status colours: at least 4.5:1. Unit tests
  enforce this.
- Glass is a flat, see-through fill with a thin light edge. There is no live blur.
- Status is never colour alone. Day and night cross over once, in 400 ms.
- `shell.theme = auto` follows the car's night signal.

## 4. App icons

| App | Tile | Glyph |
|---|---|---|
| Destination | orange `#B33F0C` | white flag |
| Waze | `#33CCFF` | dark |
| Google Maps | white | its four colours |
| Spotify | `#1ED760` | near-black |
| YouTube | `#FF0033` | white |
| Phone | `#1F9D46` | white |
| Assistant | `#4B3B8F` | white |
| Settings | `#5B6B73` | white |

- App colours are the same day and night.
- Icon source, in order: a PNG the owner put in the icon folder; the icon of the app installed in
  Waydroid; our own drawn glyph on the app's colour. Never download icons.
- 170 px with corners of 40 on the home screen, 87 px with corners of 20 in the side bar.
- An app that is not there says so when it is tapped ("Waze isn't available yet").

## 5. Side bar

148 px wide, a glass panel with everything centred at x 74. From top to bottom: the arrows for the
other size of the picture (only when the car offers one), the clock, signal and Wi-Fi, the status dot,
the three apps used last, End or Back, Home.

- The clock is the assistant's button. While the assistant works it is an amber pill with a microphone.
- Pinned apps take the places of the apps used last. An app that is shown already keeps its place.
- Back is there only over an external app. Our own deeper pages have a round Back at the top left.
- Holding Home over an app opens the sheet to type into it.
- The bar stands on the picture of the home screen or of the song, else on the plain ground.

## 6. Home

- 5 x 2 icons in the wide size, 4 x 2 in the small one. The name stands below in a dark pill.
- The order is one list for both sizes. More apps make more pages; swipe, or tap a dot.
- A badge at the top right corner counts news, "99+" at most.
- The background is a still picture of our own: large smooth curves in violet and blue.
- No cards beside the grid.

| Gesture | Result |
|---|---|
| Tap an icon | The app opens; its picture stays until its window is there |
| Hold an icon 550 ms | Arrange mode; the held icon is already picked up |
| Drag in the grid | Other icons move aside; drop to place |
| Hold at a side edge 600 ms while dragging | Goes to the next page |
| Drop on the side bar | Pins the app there. It also stays in the grid |
| Tap the minus badge | Hides the app from the grid, or unpins it |
| Tap a hidden app | Puts it back at the end |

- A top bar shows Undo and Done. 20 s without a touch end the mode and save, a call as well.
- Settings and Phone can be moved but not hidden. Settings has "Reset app layout".

## 7. Our screens

- **Player**: the words, the buttons and the progress on the left, the cover on the right. Behind it the
  cover as a large still blur, dark enough for white text. Dark by day too. Artist and album are links.
- **Music lists**: tabs at the top left (Home, Search, Library), a small player at the top right, tiles in
  two columns, shelves of covers, arrows at the right edge. Lists follow the finger and roll on; a touch
  that stops a list does nothing else. Spotify's green marks what plays, with a sign beside it.
- **Phone**: tabs Recents, Contacts and Keypad; rows of 110; round keys of 130; round buttons in a call.
- **Settings**: one column, one level per page.
- **Search**: a field of 100, three suggestions at most, keys at least 87 high.
- No volume buttons: the car's own knob does that.

## 8. Cards

620 px wide, 16 or 24 px from the edge.

- **Assistant**: only over our own screens; at the bottom, two lines at most, with Close.
- **Incoming call, arrival**: at the top, with buttons of the full width. They may cover an app until
  they are answered.
- **Message**: one line, 4 s. Over an app only when it is a warning or an error.

## 9. YouTube

Tapping YouTube opens the real website in its own window, not a control screen of ours.

- Always dark, day and night. The full site, touch enabled, scaled so controls are finger-sized.
- The window fills everything beside the side bar. Over a fullscreen video the bar goes away after five
  seconds; a tap on the left edge brings it back for five more.
- **Back** goes one page back and the list keeps its scroll position. In fullscreen it first leaves
  fullscreen. On the first page it goes to our home screen. Playback continues when leaving with Home.
- Tapping a text box on the page opens the keyboard by itself.
- Sign-in is optional and is done by the owner on the page.

## 10. Android apps

Waze, Google Maps and Spotify draw themselves. We only give them the room beside the side bar and a
density of 270 dpi at a height of 882, times the size chosen in Settings.

## 11. Microphone for typing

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

## 12. Words

Plain, short, sentence case. Say what happened and what to do: "No internet. Starlink may still be
starting." Never show codes; put them in Settings, under Details. Buttons keep one name throughout:
Go, Done, Undo, Close, End call.

## 13. Check in the truck

Colours in direct sun and at night, sizes at arm's length, the 550 ms hold on a rough road, and whether
250 ms of the opening picture hide the change of windows.
