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
4. **Small movement, short, then still.** What moves by itself moves 48 px at most, with a fade; only
   the finger moves a whole page. Nothing is drawn again while nothing changes.
5. **Nothing jumps.** The side bar, Home and the clock stay in the same place on every screen.
6. **The app stays.** Home, another app or the assistant never close an app or change its size.

## 2. Text and controls

| Name | Size | Use |
|---|---|---|
| Hero | 60 bold | Song, caller, next turn. Too long: two lines of 52, then an ellipsis |
| Title | 52 bold | Screen title |
| Heading | 40 | Section (bold), artist |
| Control | 38 | Names one decides by: playlist, contact, place, tab, button |
| Body, small | 34 | Values, second lines, app names, times, album |
| Keys | 44 | Keyboard |
| Clock | 38 bold | In a pill of 128 x 52; at most 116 wide, a wider font gets smaller |

- At most three sizes on a screen, besides the side bar.
- No text is smaller than 31 px, in the settings 28. If it does not fit, use fewer words, then an
  ellipsis.
- The figures of a clock or a running time stand in cells as wide as the widest figure.
- No hit area is smaller than 90 px (the drawing may be smaller), a key of the keyboard 87. Main
  controls have 104. 27 px between controls where there is room.
- Content goes from x 168 to 32 px before the right edge. Title centre at y 64, first content at y 136.
  24 between tiles, 32 between groups.
- On another height: at least 20 px for text and 48 px for controls.
- One finger, one tap. The font is Inter, from the package `fonts-inter`.

## 3. Colour

| Token | Day | Night | Use |
|---|---|---|---|
| `background` | `#E9E9EF` | `#0B0B14` | The page, and the strip beside an app (always the night one there) |
| `surface` | `#FFFFFF` | `#2C2C36` | Rows and cards |
| `key` | `#FFFFFF` | `#34343F` | Keys and plain buttons, always with an `edge` |
| `surface_hi` | `#D6D6DE` | `#4A4A58` | What is chosen |
| `edge` | black 10 % | white 14 % | Edge of keys and glass, lines between rows |
| `text` / `text_dim` | `#000000` / `#55555A` | `#FFFFFF` / `#BEBEC4` | Main / second line |
| `accent` | `#2456DA` | `#82A6FF` | What can be tapped, what is chosen |
| `danger` | `#C21A12` | `#FF6B62` | Red text and signs: missed calls, faults. Not on a key or a chosen tile |
| `danger_fill` | `#C21A12` | `#D92D23` | Red button with white words: ending |
| `ok` | `#187034` | `#34C759` | Green text and signs |
| `ANSWER` | `#187034` | `#187034` | Green button with white words: answering |
| `warning` | `#825400` | `#F7B731` | Warnings |
| `amber` | `#F7B731` | `#F7B731` | The assistant is at work |
| `badge` | `#E0261C` | `#E0261C` | News, with white numbers |

- `text` on every plain ground: at least 7:1. All other text: at least 4.5:1. Unit tests enforce this.
- Red only for ending, missed calls and faults. Green only for answering. Amber only for the assistant
  and warnings. No coloured text on a chosen tile: plain text and a sign.
- Glass is a flat, see-through fill with a thin light edge. There is no live blur.
- Status is never colour alone. Day and night cross over once, in 400 ms.
- `shell.theme = auto` follows the car's night signal.

### Under the finger

| Ground | Over it |
|---|---|
| App icons and other bright grounds (luminance above 0.18) | black 28 % |
| The assistant's icon | black 35 % |
| Dark grounds | white 18 % |
| Rows, keys and chosen things by day | black 18 % |
| A sign without a tile | a circle of 112 px, white 18 % at night, black 18 % by day |

- Pressed against normal is at least 1.35:1. Where the table would give less, as on the red button and
  on a very dark app icon, the other of black 28 % and white 18 % is used.
- It is there in the picture that hears of the finger and stays for 100 ms at least, also when the finger
  is gone already. Then it fades in 133 ms. The action runs at once.
- A finger that slides off leaves the control normal at once and does nothing. No ripple.
- Controls get this from `widgets::press`.

## 4. App icons

| App | Tile | Glyph |
|---|---|---|
| Destination | orange `#B8430C` | white flag |
| Waze | `#33CCFF` | dark |
| Google Maps | white | its four colours |
| Spotify | `#1ED760` | near-black |
| YouTube | `#FF0033` | white |
| Phone | `#1F9D46` | white |
| Assistant | `#6A50E8`, edge of 1 px white 22 % | white |
| Settings | `#5B6B73` | white |

- App colours are the same day and night.
- Icon source, in order: a PNG the owner put in the icon folder; the icon of the app installed in
  Waydroid; our own drawn glyph on the app's colour. Never download icons.
- 170 px with corners of 40 on the home screen, 87 px with corners of 20 in the side bar.
- An app that is not there says so when it is tapped ("Waze isn't available yet").

## 5. Side bar

148 px wide, a glass panel with everything centred at x 74. From top to bottom: the arrows for the
other size of the picture (only when the car offers one), the clock, signal and Wi-Fi, four fixed apps,
End or Back, Home.

- The clock is the assistant's button. While the assistant works it is an amber pill with a microphone.
- Only what is known is shown. A signal that is not told has no bars, and Wi-Fi moves to the middle; one
  that drops out stays for 30 s. Without a phone there is a small crossed-out phone. Without internet
  Wi-Fi is crossed out.
- The four apps are Waze, Spotify, Phone and Assistant until the owner chooses others. They never move by
  themselves. Icons of 87 px, centres at y 244, 348, 452 and 556, hit areas of 148 x 104.
- The app in front has a mark of 6 x 40 px in the colour of `text` at its left. One without a place in the
  bar shows small (28 px) inside the sign of Home, because it was opened from there; nothing else changes.
- Spotify is the built-in player, as on the home screen. The Android app is an entry of its own and can have
  a place too.
- An app that is not installed leaves its place empty. It is back there when it returns.
- The slot for End or Back is at y 660. From y 608 to 750 there is room for a block of 110 px.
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
| Drag to the side bar | A copy goes there; the grid keeps its icon. In a full bar it replaces the app under the finger |
| Drag inside the side bar | The others make room |
| Drag off the side bar | Takes the app off the bar |
| Tap the minus badge | Hides the app from the grid. In the side bar the whole icon takes it off; another tap within half a second takes nothing off |
| Tap a hidden app | Puts it back at the end |

- While an icon is in the hand the side bar looks as it will when it is let go: a pale icon in a line of
  4 px in the accent colour is where it lands, and the words in the top bar say what happens.
- Outside arrange mode a drag on the side bar does nothing, and a tap opens at once.
- A call drops nothing: what was done until then is saved. The assistant leaves the icon in the hand.
- A top bar shows Undo and Done. 20 s without a touch end the mode and save, a call as well.
- Settings and Phone can be moved but not hidden. Settings has "Reset app layout".

## 7. Our screens

- **Player**: the words, the buttons and the progress on the left, the cover on the right. Behind it
  one plain dark colour from the cover, dark enough for white text. Dark by day too, and the side bar with
  it. Artist and album are links. The queue has a round button at the top right.
- **Music lists**: tabs at the top left (Home, Recents, Search, Library), a small player with the title at
  the top right, tiles in two columns, songs in two columns in the wide picture and in one in the small one,
  shelves of covers, arrows at the right edge. A cover that is cut has no name, and the line below a name
  is left out when it only repeats the shelf or the kind. A missing cover is a grey tile with a note. Lists follow the finger and roll on; a touch
  that stops a list does nothing else. The accent colour marks what plays, with a sign beside
  it. By day and by night like every other screen.
- **Phone**: tabs Recents, Contacts and Keypad; rows of 110; round keys of 130; round buttons in a call.
  A contact with one number is called at once, one with more shows them to pick from. While a second call
  waits, the picture of the first caller and the keypad make room for its card.
- Tabs are always all there, also when a list is empty: nothing moves under a finger.
- Two columns run to the right margin when the list has no arrows.
- **Fuel stops**: the distance, and "Closed" in the colour of a warning when that is known. Closed ones come
  last. An open page asks again when its list is five minutes old.
- **Settings**: one column, one level per page. Display > Side bar is the way without dragging: the four
  places on the left as in the bar, the apps beside them; tap a place, then an app. "Empty" takes
  the app off: the others move up and the free place is chosen. The page of the iPhone tells how the last read of the
  contacts ended.
- **Search**: a field of 100, three suggestions at most, keys at least 87 high. Chips are Fuel, Home and
  Work; recent destinations are rows with a clock.
- **Set up with your phone**: title and code in the frame of every screen, the steps beside the code. What
  went wrong and the button that helps stand in the place of the code.
- No volume buttons: the car's own knob does that.

## 8. Cards

620 px wide, 16 or 24 px from the edge. An incoming call over our own screens runs to the right margin and
is 176 high, with its buttons beside the name; 210 for a second call. A name that does not fit takes two
lines, and "Incoming call" goes. The phone screen has its own buttons for a first call, so no card. An icon
of the home screen that a card touches is left out with its name.

- **Assistant**: only over our own screens; at the bottom, up to the right margin, three lines at most, with
  Close. A long answer shows its end, after an ellipsis. Over the buttons of a call it has two lines.
- **Incoming call, arrival**: at the top, with buttons of the full width. They may cover an app until
  they are answered.
- **Message**: one line, 4 s, three at most. Over an app only when it is a warning or an error. On the phone
  screen with a call only one, and never over its buttons.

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
Go, Search, Done, Not now, Undo, Close, End call. The key that confirms says what it does: Go for a
destination and for text typed into an app, Search for music and videos, Done for a name.

## 13. Check in the truck

Colours in direct sun and at night, sizes at arm's length, the 550 ms hold on a rough road, and whether
250 ms of the opening picture hide the change of windows.
