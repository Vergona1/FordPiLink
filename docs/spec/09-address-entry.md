# 09 - Destination entry (on-screen typing and iPhone hand-off)

Status: specification, December 2026. Items tagged **UNCONFIRMED (Un)** were not verified against a primary source or on hardware; the full list is in section 12. Items tagged *(from knowledge)* are recalled API shapes that must be checked against the vendor docs before coding.

## 1. Scope and summary

Goal: a destination reaches Waze or Google Maps (Android apps in Waydroid on the Pi) with the fewest possible touches, from three sources:

1. typing on the car screen,
2. the owner's iPhone (same Starlink Wi-Fi, or not yet on it),
3. programmatic callers (the voice assistant's `navigate_to` tool, favourites, contacts).

All three feed **one** internal component, `DestinationRouter`, which normalises the input into a `Destination` and fires an Android intent into Waydroid.

Recommended mechanisms:

| Need | Primary | Fallback |
|---|---|---|
| Start navigation in an app | `am start -a android.intent.action.VIEW -d <uri> -p <package>` through `waydroid shell` | `waydroid app intent android.intent.action.VIEW <uri>` (no package targeting) |
| Typing on the car screen | Native search screen in our UI: our own keyboard + autocomplete + intent | Android IME inside Waydroid (works only if the seat exposes no keyboard, U5) |
| iPhone to car, on car Wi-Fi | iOS Share Sheet Shortcut "Send to Car" -> `POST http://car.local:8787/api/v1/destination` | Web app served by the Pi (Add to Home Screen) |
| iPhone to car, not on car Wi-Fi yet | Phone-side queue in the same Shortcut, flushed by a "joins car Wi-Fi" automation | Google account sync (recents appear in Google Maps on the Pi); optional ntfy-style cloud relay |
| Not worth building | BLE GATT characteristic (requires a native iOS app) | - |

## 2. Data model

```rust
pub enum NavApp { Waze, GoogleMaps }

pub enum Action { Navigate, Preview }

pub struct Destination {
    pub id: Uuid,
    pub label: String,              // human text shown in banners and recents
    pub coords: Option<(f64, f64)>, // (lat, lon) WGS84, 6 decimals when serialised
    pub query: Option<String>,      // free text / address when coords are unknown
    pub passthrough: Option<(NavApp, Url)>, // original share URL, valid only for its own app
    pub source: Source,             // Screen | Shortcut | WebApp | Assistant | Relay | Favourite
    pub received_at: OffsetDateTime,
}
```

Invariant: at least one of `coords`, `query`, `passthrough` is set. Persist the last 50 in `/var/lib/carlink/destinations.json` (recents list shared by the car UI, the web app and the assistant).

## 3. Starting navigation with Android intents

### 3.1 URI formats

Waze (package `com.waze`). Official base is `https://waze.com/ul`; the docs also note Waze can be opened with the `waze://` scheme when the app is known to be installed. Source: https://developers.google.com/waze/deeplinks

| Purpose | URI |
|---|---|
| Navigate to coordinates (preferred) | `https://waze.com/ul?ll=40.758895%2C-73.985131&navigate=yes` |
| Navigate, with a label | `https://waze.com/ul?q=66%20Acacia%20Avenue&ll=45.6906304%2C-120.810983&navigate=yes` |
| Text search (user picks a result in Waze) | `https://waze.com/ul?q=66%20Acacia%20Avenue` |
| Home / work favourite | `https://waze.com/ul?favorite=home&navigate=yes` (`home` or `work` only) |
| Centre map only | `https://waze.com/ul?ll=45.6906304,-120.810983&z=10` |
| Scheme variant | `waze://?ll=40.758895,-73.985131&navigate=yes` (parameters assumed identical, U1) |

Documented routing parameters: `avoid_tolls`, `avoid_ferries`, `avoid_freeways` (`true|t|false|f`), `avoid_dangerous_turns`, `avoid_trails` (`avoid_all|allow|avoid_long`), `vehicle_type` (`private|taxi|motorcycle`). Values must be percent-encoded (space = `%20`). There is no documented place-id parameter.

Rule: for Waze always send `ll=` with `navigate=yes`. `q=` alone opens a results list and needs a tap; `q=` + `navigate=yes` without `ll` is not documented (U2).

Google Maps (package `com.google.android.apps.maps`). Source: https://developer.android.com/guide/components/google-maps-intents and https://developers.google.com/maps/documentation/urls/get-started

| Purpose | URI |
|---|---|
| Turn-by-turn now, coordinates (preferred) | `google.navigation:q=40.758895,-73.985131&mode=d` |
| Turn-by-turn now, text (first result is chosen) | `google.navigation:q=Taronga+Zoo,+Sydney+Australia` |
| Options | `&mode=d|b|l|w` (drive, bicycle, two-wheeler, walk), `&avoid=` any of `t` tolls, `h` highways, `f` ferries, e.g. `&avoid=tf` |
| Preview a pin | `geo:0,0?q=40.758895,-73.985131(Times+Square)` (label only works with a lat,lon `q`) |
| Search near a point | `geo:37.7749,-122.4194?q=101+main+street` |
| Cross-platform directions | `https://www.google.com/maps/dir/?api=1&destination=40.758895%2C-73.985131&travelmode=driving&dir_action=navigate` |
| Cross-platform search | `https://www.google.com/maps/search/?api=1&query=starbucks&query_place_id=<id>` |

Notes: `api=1` is mandatory on universal URLs; `dir_action=navigate` starts guidance only if origin is empty or near the current position; URL limit 2,048 characters; encode `|` as `%7C`, `,` as `%2C`. Google recommends universal URLs in general but says the Android-specific intents are the ones for turn-by-turn; use `google.navigation:`.

`geo:` is handled by both apps, so it must never be sent without a package (it raises the Android chooser).

### 3.2 Building URIs (Rust)

```rust
fn uri_for(app: NavApp, d: &Destination, action: Action) -> String
```

- If `d.passthrough` is for `app`, return that URL verbatim (the app resolves its own share links better than we can).
- Else if `coords` is set: Waze -> `https://waze.com/ul?ll={lat}%2C{lon}&navigate=yes` (drop `navigate=yes` for `Preview`); Maps -> `google.navigation:q={lat},{lon}&mode=d` or `geo:0,0?q={lat},{lon}({label})` for `Preview`.
- Else (`query` only): Maps -> `google.navigation:q={enc(query)}`; Waze -> `https://waze.com/ul?q={enc(query)}` and report status `needs_tap` to the caller.
- Format coordinates with `{:.6}`. Percent-encode with the `percent-encoding` crate using `NON_ALPHANUMERIC` minus `-_.~`. The output must match `^[A-Za-z0-9:/?&=%.,()+_~-]+$`; reject otherwise. This guarantees the URI contains no quote, space, `$`, backtick, `;` or `|`.

### 3.3 Firing into Waydroid from the host

Three transports, in order of preference.

A. `waydroid shell` + `am start` (primary). `waydroid shell [-u UID] ... COMMAND...` exists in the CLI (https://raw.githubusercontent.com/waydroid/waydroid/main/tools/helpers/arguments.py) and needs root on the host (`sudo waydroid shell`, https://wiki.nixos.org/wiki/Waydroid).

```
am start -W -a android.intent.action.VIEW -d '<uri>' -p <package> -f 0x14000000
```

- `-p` forces the handler, so no chooser and no dependence on App Links verification.
- `-f 0x14000000` = `FLAG_ACTIVITY_NEW_TASK | FLAG_ACTIVITY_CLEAR_TOP`.
- `-W` waits for launch; success output contains `Status: ok`; failure contains `Error:` or `Activity not started`.
- The `&` in the URI must be protected from the Android shell. Do not rely on how `waydroid shell` joins argv (U3). Spawn `waydroid shell` with no COMMAND and write the single command line plus `\nexit\n` to its stdin; the URI is single-quoted and, per 3.2, cannot contain a quote.
- Privilege: the daemon runs unprivileged. Install a root helper `/usr/libexec/carlink-intent` (owned by root, 0755) that takes exactly two arguments `<waze|gmaps> <uri>`, re-validates the URI regex and scheme allow-list (`https`, `waze`, `google.navigation`, `geo`), and runs the command. Grant it with one sudoers line: `carlink ALL=(root) NOPASSWD: /usr/libexec/carlink-intent`. Never grant `waydroid shell` itself.

B. `waydroid app intent ACTION URI` (fallback, no root). It calls the container's `IPlatform.launchIntent(ACTION, URI)` and starts the session if needed (https://raw.githubusercontent.com/waydroid/waydroid/main/tools/actions/app_manager.py). It has no package argument, so use only URIs with a single possible handler: `google.navigation:...` (Maps) and `waze://...` (Waze). `https://waze.com/ul` may open a browser or chooser here (U4). The Python wrapper adds roughly 0.3-1 s of start-up per call on a Pi (U4).

C. ADB over TCP to the container (`adb connect <container-ip>:5555`, then `adb shell am start ...`). Not required; only consider it if A proves awkward. Container IP and default ADB state are U3.

### 3.4 Delivery state machine

```
Idle -> EnsureSession -> EnsureApp -> Fire -> Verify -> Foreground -> Done
                 \-> Failed(reason)        \-> retry once after 2 s
```

1. `EnsureSession`: `waydroid status` shows `Session: RUNNING` and `Container: RUNNING`; otherwise ask the session supervisor (other spec) to start it and wait up to 30 s. If the container is frozen, `waydroid app intent`/`launch` unfreeze it; transport A must be preceded by a no-op `waydroid app launch <package>` when the status says `FROZEN`.
2. `EnsureApp`: package present in `waydroid app list` (cache for the session).
3. `Fire`: transport A, 10 s timeout.
4. `Verify`: `dumpsys activity activities | grep -E 'topResumedActivity|mResumedActivity'` contains the package (field name differs by Android version).
5. `Foreground`: tell our shell UI to show the Waydroid surface full screen.
6. Report `started`, `needs_tap` (Waze text search) or `failed{reason}`.

### 3.5 Reliability notes

- Intents are the documented, stable interface of both apps; the fragile parts are all on the Waydroid side: session not running, container frozen, app at a first-run/EULA/login screen, or no location fix. A first-run app swallows the deep link; after setup it is reliable.
- Both apps need a position. `google.navigation:` sits on "Searching for GPS" and Waze cannot compute a route without one. Feeding GNSS into Waydroid is owned by the positioning spec; this spec depends on it (U6).
- Waze arriving at a new destination while already navigating may show a confirm/"Go now" card rather than switching silently (U2). Treat `Verify` success as "delivered", not "routing".
- Google apps in Waydroid require a GAPPS image and Play Protect self-certification (https://docs.waydro.id/faq/google-play-certification). Without Play Services, Google Maps does not run; Waze from an APK is expected to work but is U6.
- Pi 5 ships a 16k-page kernel and Waydroid images are built for 4k pages (https://pimylifeup.com/raspberry-pi-waydroid/, tested on Bookworm). Boot the 4k kernel (`kernel=kernel8.img` in `/boot/firmware/config.txt`, *from knowledge*); behaviour on Trixie is U6.
- Waze's help says an account should have Waze open on only one device at a time (https://support.google.com/waze/answer/6306513). If the owner keeps Waze open on the iPhone while the Pi's Waze uses the same account, expect sign-out or odd behaviour; see 7.4.

## 4. On-screen typing

### 4.1 What the car can and cannot do

Our program is the CarPlay sender, so every pixel and every touch is ours. The head unit only reports touches and (possibly) driving-state hints; it has no way to suppress a keyboard we draw. Any keyboard lock-out would be our own policy (section 4.5).

### 4.2 Android keyboard inside Waydroid

- Waydroid shows the Android virtual keyboard by default when a text field is focused; it is controlled by Settings > System > Languages & input > Physical keyboard > "Use on-screen keyboard" (https://docs.waydro.id/faq/disable-on-screen-keyboard).
- Android hides the IME when it believes a hardware keyboard is attached. Waydroid derives its input devices from the Wayland seat. There is a report of the IME staying hidden under Weston even after `settings put secure show_ime_with_hard_keyboard 1` (https://discuss.kde.org/t/android-keyboard-not-showing-up-in-waydroid/50660).
- Requirement for our compositor: the `wl_seat` offered to Waydroid advertises `touch` only (no `keyboard`, no `pointer`) in the default mode, and provisioning runs `settings put secure show_ime_with_hard_keyboard 1`. Whether the IME then appears reliably under a custom headless compositor is U5 and must be tested in milestone 1 of this feature.
- Even when it works, Gboard/AOSP keyboard keys are sized for phones, in-app search differs between Waze and Maps, and results need extra taps. It is the fallback, not the main path.

### 4.3 Primary: native search screen

A screen in our own (CarPlay-styled) UI, reachable from a persistent "Search" button on the nav screen and from the home grid.

Layout at the head unit resolution: text field + clear button on top; up to 5 suggestion rows (primary line 28 px, secondary line 20 px, row height >= 76 px); QWERTY keyboard filling the bottom ~45 %, keys >= 76 x 76 px, with `123` layer, space, backspace (auto-repeat after 400 ms), and `Go`. A row of chips above the field: Home, Work, the 5 most recent destinations, and the mic (hands dictation to the assistant spec).

Behaviour:

1. Each keystroke updates the field immediately (no network on the UI thread).
2. After 300 ms without a keystroke and with >= 3 characters, call `Geocoder::suggest(text, bias = current position, session)`. Cancel the in-flight request on a new keystroke. Show cached results for the same prefix instantly (LRU, 200 entries).
3. Tapping a suggestion calls `Geocoder::resolve(suggestion)` -> `Destination{coords, label}` -> `DestinationRouter::go(default_app, Navigate)`.
4. `Go` with no suggestion selected uses **text passthrough**: `Destination{query}`; Google Maps picks the first match, Waze shows its results list. This path needs no geocoder and no API key and must always work.
5. Input that parses as `lat, lon`, a plus code, or a maps URL skips geocoding (section 6).
6. No connectivity: show recents and favourites only, with a "No internet" line.

Reference precedent: orangecar draws its own HTML keyboard because the kiosk browser has none, and feeds the text to `https://www.waze.com/ul?q=<dest>&navigate=yes` (`refs/orangecar/app/frontend/js/app.js`, `buildKeyboard` and the nav frame code); it also has a local SQLite FTS5 geocoder (`refs/orangecar/app/src/services/navigation.rs`). Read for ideas only.

### 4.4 Geocoder providers

```rust
#[async_trait]
pub trait Geocoder {
    async fn suggest(&self, text: &str, bias: Option<(f64, f64)>, session: &SessionId) -> Result<Vec<Suggestion>>;
    async fn resolve(&self, s: &Suggestion, session: &SessionId) -> Result<Destination>;
}
```

| Provider | Autocomplete allowed | Key | Assessment |
|---|---|---|---|
| Google Places API (New) | yes | API key + billing | Best US POI/address quality and matches what the apps will find. `POST https://places.googleapis.com/v1/places:autocomplete` with `{input, sessionToken, locationBias}` and header `X-Goog-Api-Key`; then `GET https://places.googleapis.com/v1/places/{placeId}?sessionToken=...` with `X-Goog-FieldMask: location,displayName,formattedAddress` *(from knowledge)*. Price and the display/attribution terms for showing results without a Google map are U7. |
| Mapbox Search Box API | yes | access token | Good addresses, weaker POIs. `GET https://api.mapbox.com/search/searchbox/v1/suggest?q=&proximity=lon,lat&session_token=&access_token=` then `GET .../retrieve/{mapbox_id}?session_token=&access_token=` *(from knowledge)*. Free-tier size U7. |
| Photon (photon.komoot.io) | tolerated, "be fair" | none | `GET https://photon.komoot.io/api/?q=&lat=&lon=&limit=5&lang=en` -> GeoJSON, `geometry.coordinates = [lon, lat]` *(from knowledge)*. The public server is for demo/testing with no availability guarantee, heavy use is throttled (https://lists.openstreetmap.org/pipermail/photon/2023-June/000209.html); it had an outage in Feb 2025. OSM data: weak on US businesses and house numbers. |
| Nominatim (nominatim.openstreetmap.org) | **no** | none | Policy: max 1 request/s, auto-complete search is listed as unacceptable use, a real identifying User-Agent is required, show attribution (https://operations.osmfoundation.org/policies/nominatim/). Use only for a single final geocode of a complete address, never per keystroke. |

Decision: ship three implementations behind the trait. Default order: Google Places if `geocoder.google_key` is configured, else Mapbox if `geocoder.mapbox_token` is configured, else Photon with a hard client limit of 1 request/s and a 300 ms debounce. Text passthrough (4.3 step 4) is the universal last resort. Keys live in `/etc/carlink/secrets.toml` (0600), never in the web app.

Why this is more robust than the Android IME: no dependence on seat capabilities or IME state (U5), large automotive keys, one search UI for both apps, suggestions biased to the car's position, and the same code path serves the phone web app and the assistant.

### 4.5 Fallback B: our keyboard typing into Android

For text fields inside Android apps (logins, YouTube search), provide a "Keyboard" button in our chrome that shows the native keyboard as an overlay and injects text into Waydroid. Injection options, in order: (1) compositor-side `wl_keyboard` events to the Waydroid surface with a US xkb keymap, enabling the seat's keyboard capability only while the overlay is visible (capability changes at runtime are legal in Wayland; Android's reaction is U5); (2) `input text '<escaped>'` and `input keyevent 66|67` through the root helper, about 100+ ms per call, acceptable for short strings.

Driving policy (our choice, not the car's): default is no lock-out. Offer a setting `keyboard_lock_when_moving` (off by default) that hides the keyboard above 8 km/h and leaves chips, recents and voice.

## 5. HTTP service on the Pi

One `axum` server inside the daemon. Listen address: the IPv4 address of `wlan0`, port 8787. Crates: `axum`, `tokio`, `serde`, `reqwest` (rustls), `url`, `percent-encoding`, `rand`, `sha2`, `subtle`, `tower-governor` (or a hand-rolled limiter).

Name: set the hostname to `car` and run `avahi-daemon` so the Pi answers `car.local`; also publish `_http._tcp` port 8787 with TXT `path=/`. iOS resolves `.local` names natively. Whether the Starlink router forwards multicast between Wi-Fi clients is U9; the mitigation is a DHCP reservation for the Pi and a second URL in the Shortcut using the fixed IP.

### 5.1 Endpoints

| Method and path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | none | `{"ok":true}`; reachability probe for the Shortcut |
| `POST /api/v1/pair` | pairing code | body `{"code":"123456","device":"Dan's iPhone"}` -> `{"token":"<43 chars>","device_id":"..."}` |
| `POST /api/v1/destination` | bearer | submit a destination (below) |
| `GET /api/v1/suggest?q=&session=` | bearer | proxy to `Geocoder::suggest`, biased to the car position |
| `GET /api/v1/destinations?limit=20` | bearer | recents and favourites |
| `GET /api/v1/status` | bearer | `{waydroid, nav_app, navigating, position}` |
| `GET /` and static assets | none | the web app shell (no data without a token) |

`POST /api/v1/destination` request, `Content-Type: application/json`, max 4 KB:

```json
{
  "input": "https://maps.apple.com/?address=...&ll=30.2672,-97.7431&q=Franklin%20Barbecue",
  "lat": null, "lon": null, "label": null,
  "app": "default",
  "action": "navigate",
  "sent_at": "2026-12-23T17:02:11Z"
}
```

`input` is any text or URL; `lat`/`lon`/`label` override parsing when supplied; `app` is `default|waze|gmaps`; `action` is `navigate|preview|save`. Response `200`:

```json
{ "id": "...", "status": "started", "label": "Franklin Barbecue", "lat": 30.2672, "lon": -97.7431, "app": "waze" }
```

`status` values: `started`, `pending_confirm` (banner on the car screen), `needs_tap` (Waze results list is showing), `saved`, `needs_choice` (with `candidates: [...]`, when geocoding is ambiguous), `failed` (with `reason`). Errors: `400` unparseable, `401` bad token, `413`, `429`, `503` Waydroid not ready (the destination is still stored and offered on screen when ready).

### 5.2 Arrival policy

- No active navigation and `auto_start = true` (default): start immediately and show a 5 s toast "Navigating to X (from Dan's iPhone)".
- Navigation active, or `auto_start = false`: show a banner for 20 s with `Go` and `Dismiss`; the item also lands at the top of recents. Never replace an active route without a tap.
- `sent_at` older than 12 h: store as `saved`, do not start.

## 6. Parsing shared text and URLs

`fn parse_input(s: &str) -> ParsedInput` runs these rules in order; the first match wins. All network expansion follows section 9.4.

1. Extract the first `http(s)://` or `geo:` token from the text (iOS shares often prepend the place name on its own line; keep that line as the candidate `label`).
2. `geo:LAT,LON` or `geo:0,0?q=LAT,LON(Label)` -> coords.
3. Bare coordinates `^\s*(-?\d{1,2}\.\d+)\s*,\s*(-?\d{1,3}\.\d+)\s*$` -> coords.
4. Apple Maps, host `maps.apple.com`: take, in order, `coordinate=`, `ll=`, `daddr=` (if it is `lat,lon`), `sll=`; label from `name=` or `q=`; text from `address=`, else `daddr=`, else `q=`. `maps.apple.com/?ll=..&q=..&address=..` is the long-standing documented form (https://developer.apple.com/library/archive/featuredarticles/iPhoneURLScheme_Reference/MapLinks/MapLinks.html); the newer unified `/place?coordinate=&name=&address=&place-id=` form (https://developer.apple.com/documentation/mapkit/unified-map-urls) and the short host `maps.apple` (`https://maps.apple/p/...`) are U8: expand short links by following redirects, then re-run this rule.
5. Google Maps short links, hosts `maps.app.goo.gl` and `goo.gl` with path `/maps/...`: strip the query (`?g_st=...`), follow redirects, then apply rule 6 to the final URL.
6. Google Maps long URLs, hosts `www.google.com`, `google.com`, `maps.google.com`, path starting `/maps`: in order,
   - `!3d(-?\d+\.\d+)!4d(-?\d+\.\d+)` in the `data=` segment: the place pin (reported, not documented: https://asilichenko.blogspot.com/2023/09);
   - `query=`, `destination=`, `daddr=` or `q=` whose value is `lat,lon`;
   - `/maps/search/LAT,+LON` or `/maps/place/LAT,LON`;
   - `q=`/`query=`/`destination=` text, or the percent-decoded `/maps/place/<name>/` segment -> `query`;
   - `@LAT,LON,` -> coords only as a last resort (it is the viewport centre, not the pin).
   Always also set `passthrough = (GoogleMaps, original_url)`.
7. Waze, hosts `waze.com`, `www.waze.com`, `ul.waze.com`, or scheme `waze:`: `ll=` -> coords; `q=` -> label/query; `to=ll.LAT%2CLON` on `/live-map/directions` (U8) -> coords; anything else (for example `/ul/h<hash>` location links or `venue_id=`/`place=` parameters, U8) -> no coords. Always set `passthrough = (Waze, original_url)`.
8. Plus codes (`^[23456789CFGHJMPQRVWX]{4,8}\+[23456789CFGHJMPQRVWX]{2,3}`), full or with a locality -> `query` (Google Maps resolves them; for Waze geocode first).
9. Anything else -> `query` = trimmed text, newlines replaced with `, `, max 300 characters.

Cross-app resolution in `DestinationRouter`: if the target app differs from the passthrough app and there are no coords, geocode `query` (provider order from 4.4, then one Nominatim call as a last resort); if that fails, send to the passthrough app instead and report `app` accordingly. Validate coords: `|lat| <= 90`, `|lon| <= 180`, not `(0,0)`.

Unit tests: one fixture file per provider with real share strings captured from the owner's phone (Apple Maps place, Apple Maps dropped pin, Google Maps place, Google Maps dropped pin, Waze "send location", Waze "share drive", Contacts address, Messages address text). Capturing these fixtures is the first task because U8 depends on them.

## 7. iPhone to car

### 7.1 Primary: Share Sheet Shortcut "Send to Car"

Build once in the Shortcuts app; export as an iCloud link for reinstall.

Shortcut details: "Show in Share Sheet" on; accepted types: URLs, Text, Maps Links, Locations, Contacts (types Safari web pages/Images off).

Actions:

1. `If Shortcut Input has no value` -> `Ask for Input` (Text, prompt "Where to?"). This makes the same shortcut work from the Home Screen, Siri ("Send to Car"), the Action Button and a Lock Screen control.
2. `Get Text from Input` -> variable `Raw`. (Optional refinement: `Get Details of Locations` -> Latitude / Longitude into `Lat`/`Lon` when the input is a Location; whether a shared Apple Maps item coerces to a Location with coordinates is U10. The Pi parses `Raw` regardless.)
3. `Get Contents of URL`: `http://car.local:8787/api/v1/destination`, Method POST, Headers `Authorization: Bearer <token>`, Request Body JSON `{input: Raw, lat: Lat, lon: Lon, sent_at: Current Date (ISO 8601)}`.
4. `If` result has key `status`: `Show Notification` "Sent to car: <label>". `Otherwise`: retry once against `http://<reserved-ip>:8787/...`; if that also fails go to the queue step in 7.5.

Facts and risks:

- Shortcuts' `Get Contents of URL` to plain `http://` LAN hosts is widely used (Home Assistant, Pi projects) but I found no Apple statement on how App Transport Security applies to Shortcuts; an old Apple forum report says IP literals were exempt while `.local` names were not (https://developer.apple.com/forums/thread/6205). Treat plain HTTP to `car.local` as U9 and keep the IP URL as the built-in second attempt. The first run triggers the iOS Local Network permission prompt for Shortcuts (U9).
- Home-app-triggered automations are known to fail on `Get Contents of URL` (https://developer.apple.com/forums/thread/651963); create automations in the Shortcuts app.
- Friction: from Maps/Waze/Google Maps/Safari/Contacts: Share -> "Send to Car" = 2 taps (pin it to the top of the share sheet favourites). With auto-start the car needs zero taps.
- Token provisioning: section 9.2; the Shortcut's first run asks for the 6-digit code and stores the returned token (store in a Shortcuts text action via an "import question", or a file in iCloud Drive/Shortcuts).

### 7.2 Fallback: web app served by the Pi

`http://car.local:8787/` - a single static page (no framework needed; < 50 KB) with: search box calling `/api/v1/suggest` (so the phone needs no API key and results are biased to the car, not the phone), recents/favourites from `/api/v1/destinations`, an app toggle (Waze / Google Maps), a paste box that accepts any share URL, and a status line from `/api/v1/status`. Include a `manifest.webmanifest` (`display: standalone`, icons) and `apple-touch-icon` so "Add to Home Screen" gives an app-like icon.

Constraints: plain HTTP is not a secure context, so no service worker (no offline shell) and no browser geolocation; neither is needed. A Home Screen web app does not reliably share storage with Safari on iOS (U10), so pairing is done inside the page itself (code entry form -> token in `localStorage`), never through a URL parameter. Friction: open icon, type, tap = more taps than the Share Sheet but needs no Shortcuts setup, works for passengers (after pairing) and on Android phones.

### 7.3 BLE GATT characteristic: rejected

Shortcuts has no action to write a GATT characteristic, so this needs a native iOS app (CoreBluetooth), a developer account or 7-day re-signing, and a share extension to be as convenient as the Shortcut. It adds a BlueZ GATT server on the Pi that must coexist with HFP/A2DP. Its only advantage is working without Wi-Fi, which the phone-side queue (7.5) already covers. Do not build. (Side note, not part of this feature: PBAP over the existing Bluetooth pairing could import contact street addresses for a "navigate to contact" list; whether iOS includes ADR fields is U10.)

### 7.4 Account sync (zero transfer)

| App | What follows the account | What does not |
|---|---|---|
| Waze | Saved places (home, work, favourites) and preferences, when the account is registered (https://support.google.com/waze/answer/6306513, https://support.google.com/waze/answer/6262577). Planned drives saved from the web Live Map reached the app in a 2020 announcement (https://medium.com/waze/new-feature-alert-you-can-now-save-your-drives-from-the-web-to-your-app-587f2406b652); current state U11. | Recent destinations are stored per device (https://support.google.com/waze/answer/6262570). Waze says to have it open on only one device at a time. |
| Google Maps | Saved lists, labels (home/work), and, with Web & App Activity on, recent searches, directions and viewed places shown in the You tab and search suggestions (https://support.google.com/maps/answer/9948049, https://support.google.com/maps/answer/3137804). | Sync latency is not specified (U11). "Send to your phone" from desktop Maps to the Waydroid device depends on push delivery inside Waydroid (U11). |

Use: sign the Pi's Google Maps into the owner's Google account with Web & App Activity on. Then a place searched in Google Maps on the iPhone (same account) should appear under recents on the Pi within some delay - a free, code-less fallback that also works from the house. For Waze, sync gives home/work/favourites only; because of the one-device rule, prefer a dedicated second Waze account on the Pi if the owner runs Waze on the phone at the same time, and seed its favourites once. Account sync is a complement, not the primary path: it is app-specific, latency is uncontrolled, and it does not start navigation.

### 7.5 Phone not on the car Wi-Fi yet

Primary: phone-side queue, no cloud.

- In the Shortcut's failure branch: `Append to Text File` `Shortcuts/car-queue.txt` one JSON line `{input, sent_at}`, then notify "Saved - will send when you reach the car".
- A second shortcut "Flush Car Queue": read the file, POST each line, clear the file on success, notify "Sent N destinations to car".
- Personal Automation (Shortcuts app > Automation): trigger "Wi-Fi: when iPhone joins <car SSID>", action "Flush Car Queue", set to run without asking. A second trigger "Bluetooth: when connected to <Pi name>" covers the case where Wi-Fi joins late. Whether both triggers can run without a confirmation tap on current iOS is U12. The flush retries `/healthz` for up to 60 s because the Pi boots with the car.
- Because the Pi starts navigation only for items younger than 12 h (5.2), stale queue entries become recents instead.

Optional: cloud relay (build only if U12 fails or the owner wants zero phone-side state).

- A store-and-forward topic the phone publishes to over HTTPS and the Pi reads on boot. Simplest: an ntfy server (public ntfy.sh or self-hosted): phone `POST https://<server>/<topic>`; Pi on network-up `GET https://<server>/<topic>/json?since=<last_id>&poll=1`, then holds a streaming subscription. Message retention on the public server (believed 12 h) and exact query parameters are U12 *(from knowledge)*.
- The topic name is a 128-bit random string and acts only as an address. The body is `{input, sent_at, nonce, mac}` where `mac = HMAC-SHA256(relay_key, input || sent_at || nonce)`; the Pi drops anything with a bad MAC, a repeated nonce, or `sent_at` older than 24 h. Shortcuts has no native HMAC action (U12); if so, use a self-hosted relay with a bearer token (Cloudflare Worker + KV, or ntfy with access tokens) instead of the MAC. Destinations are personal data: use a server the owner controls when possible.
- A mesh VPN (for example Tailscale on the phone and the Pi) gives HTTPS and a stable name but does not help when the car is off, so it is not a relay; it is an alternative to plain HTTP on the LAN.

## 8. Other callers

- Voice assistant: register a tool `navigate_to { query?: string, lat?: number, lon?: number, app?: "waze"|"gmaps", action?: "navigate"|"preview" }` that builds a `Destination{source: Assistant}` and calls `DestinationRouter::go`. It returns the same status object as the HTTP endpoint so the model can say "Waze is showing results, pick one".
- Favourites/Home/Work chips: stored locally with coords; Waze additionally supports `favorite=home|work`.

## 9. Security of the HTTP endpoint

### 9.1 Exposure

- Bind to the `wlan0` address only; never `0.0.0.0`, never the Waydroid bridge or a Bluetooth PAN interface. Re-bind on address change.
- `nftables`: accept TCP 8787 only on `wlan0` from the interface's own subnet; drop elsewhere. In the handler, also reject peers whose address is not in that subnet (defence in depth). No UPnP, no port forwarding, IPv6 listener off.
- `Host` header must be `car.local[:8787]`, the current IP, or the configured alias; otherwise `421`. This blocks DNS-rebinding.
- No CORS headers at all; state-changing routes require `Content-Type: application/json` and the `Authorization` header, so a hostile web page cannot make a simple cross-origin request that succeeds.

### 9.2 Pairing and tokens

- Car UI: Settings > Phones > "Pair a phone" shows a 6-digit code for 120 s. `POST /api/v1/pair` accepts it once; 5 wrong attempts cancel the code and lock pairing for 5 minutes. Pairing is only possible while that screen is open.
- Token: 32 random bytes, base64url. Store only `SHA-256(token)` with device name, created and last-used time in `/var/lib/carlink/phones.json` (0600). Compare in constant time (`subtle`). Tokens are listed and revocable from the car UI. No expiry by default.
- Do not print tokens in logs; log device name and status only.

### 9.3 Abuse limits

- 30 requests/min per token, 10/min per IP unauthenticated; body <= 4 KB; `input` <= 2,048 chars; JSON depth 2.
- Arrival policy (5.2) ensures a stolen token can at worst raise a banner while driving, not silently reroute an active trip.

### 9.4 Outbound fetches (short-link expansion)

- Only `https`, only hosts in `{maps.app.goo.gl, goo.gl, maps.apple.com, maps.apple, www.google.com, google.com, maps.google.com, waze.com, www.waze.com, ul.waze.com}`.
- Disable automatic redirects; follow manually up to 5 hops, re-checking each hop against the allow-list; `HEAD` first, `GET` if needed with a 64 KB body cap; 3 s total timeout; refuse resolved addresses in private, loopback or link-local ranges.
- Send a generic User-Agent and no cookies or identifying headers.

### 9.5 Residual risk

Plain HTTP means anyone who knows the car Wi-Fi password and captures traffic can read the token and destinations. Accepted for v1 because the network is the owner's own car Wi-Fi. Upgrade path if wanted: HTTPS on 8443 with a certificate the phone trusts (mesh-VPN-issued certificate, or a private CA profile installed on the iPhone); iOS Shortcuts rejects untrusted certificates, so self-signed without a profile is not an option.

## 10. Configuration

`/etc/carlink/destination.toml`

```toml
default_app = "waze"          # waze | gmaps
auto_start = true
stale_after_hours = 12
listen_port = 8787
hostname_alias = "car.local"
keyboard_lock_when_moving = false

[geocoder]
order = ["google", "mapbox", "photon"]
debounce_ms = 300
min_chars = 3

[relay]                        # optional
enabled = false
url = ""
```

## 11. Build order and acceptance tests

1. Capture real share strings from the iPhone (fixtures for section 6). Resolves U8.
2. `uri_for` + root helper + state machine. Tests: coordinates to Waze and to Maps start guidance with no tap; a URI containing `&` survives intact; a rejected URI (quote, space) never reaches the shell; app not installed -> `failed`.
3. HTTP service, pairing, `POST /destination`, arrival banner.
4. Shortcut + queue + automation. Tests: share from Apple Maps, Google Maps, Waze, Contacts; send with Wi-Fi off then join; `car.local` vs IP (U9, U12).
5. Native search screen with text passthrough, then providers.
6. Web app.
7. IME experiment under our compositor (U5); keyboard overlay injection.

Target: from tapping Share on the phone to guidance on the car screen <= 5 s with the session warm; native search first suggestions <= 700 ms after the last keystroke.

## 12. UNCONFIRMED items

- U1: `waze://?ll=..&navigate=yes` accepts the same parameters as `https://waze.com/ul` (the scheme is acknowledged by the docs, its parameters are not documented).
- U2: Waze behaviour for `q=` with `navigate=yes` but no `ll`, and whether a new deep link during active navigation asks for confirmation.
- U3: how `waydroid shell` passes multi-word COMMAND argv to the container shell (hence the stdin method); Waydroid container IP and default ADB-over-TCP availability.
- U4: `waydroid app intent` with an `https://waze.com/ul` URI opening Waze directly rather than a browser/chooser; its per-call latency on a Pi 5.
- U5: the Android IME appearing reliably in Waydroid under our touch-only headless compositor; Android's reaction to the seat gaining/losing keyboard capability at runtime; detecting Android text focus from the host.
- U6: Waze and Google Maps actually running and getting a location fix in Waydroid on a Pi 5 under Raspberry Pi OS Trixie (4k-page kernel requirement was documented for Bookworm; GNSS feed into Waydroid is another spec's deliverable; Waze without Play Services untested).
- U7: current pricing/free tiers of Google Places (New) and Mapbox Search Box, their exact request shapes, and whether Google's terms allow showing Places suggestions in a non-Google UI that then opens Waze.
- U8: exact current share-URL shapes: Apple Maps `/place?coordinate=...` and `maps.apple/p/...` short links; Google Maps iOS share redirect targets (`!3d/!4d` vs `?q=...&ftid=...`); Waze `/ul/h...`, `venue_id`/`place`, and `live-map/directions?to=ll.` forms.
- U9: iOS Shortcuts allowing plain `http://car.local` (ATS and Local Network permission behaviour on current iOS); mDNS forwarding between clients on the car's Starlink Wi-Fi.
- U10: a shared Apple Maps item coercing to a Shortcuts Location with latitude/longitude; storage isolation between Safari and a Home Screen web app; iOS PBAP exposing contact street addresses.
- U11: Google Maps recents sync latency between iPhone and the Waydroid device; "Send to your phone" reaching Waydroid; Waze planned-drive sync today.
- U12: Wi-Fi-join and Bluetooth-connect Shortcuts automations running with no confirmation tap on current iOS; ntfy public-server retention and `since=`/`poll=` parameters; absence of an HMAC action in Shortcuts.

## 13. Sources

- Waze deep links: https://developers.google.com/waze/deeplinks
- Google Maps intents for Android: https://developer.android.com/guide/components/google-maps-intents
- Google Maps URLs: https://developers.google.com/maps/documentation/urls/get-started
- Waydroid CLI: https://raw.githubusercontent.com/waydroid/waydroid/main/tools/helpers/arguments.py and https://raw.githubusercontent.com/waydroid/waydroid/main/tools/actions/app_manager.py
- Waydroid shell needs root: https://wiki.nixos.org/wiki/Waydroid
- Waydroid keyboard: https://docs.waydro.id/faq/disable-on-screen-keyboard ; https://discuss.kde.org/t/android-keyboard-not-showing-up-in-waydroid/50660
- Waydroid Play certification: https://docs.waydro.id/faq/google-play-certification
- Waydroid on Raspberry Pi 5 page size: https://pimylifeup.com/raspberry-pi-waydroid/
- Nominatim policy: https://operations.osmfoundation.org/policies/nominatim/
- Photon public API status: https://lists.openstreetmap.org/pipermail/photon/2023-June/000209.html ; https://lists.openstreetmap.org/pipermail/photon/2025-February/000217.html
- Shortcuts and HTTP: https://developer.apple.com/forums/thread/731834 ; https://developer.apple.com/forums/thread/651963 ; https://developer.apple.com/forums/thread/6205
- Apple map links: https://developer.apple.com/library/archive/featuredarticles/iPhoneURLScheme_Reference/MapLinks/MapLinks.html ; https://developer.apple.com/documentation/mapkit/unified-map-urls
- Google Maps share redirect observation: https://asilichenko.blogspot.com/2023/09
- Waze multi-device, saved places, recents: https://support.google.com/waze/answer/6306513 ; https://support.google.com/waze/answer/6262577 ; https://support.google.com/waze/answer/6262570
- Google Maps You tab and history: https://support.google.com/maps/answer/9948049 ; https://support.google.com/maps/answer/3137804
- Local reference (read-only): `refs/orangecar/app/frontend/js/app.js`, `refs/orangecar/app/src/services/navigation.rs`
