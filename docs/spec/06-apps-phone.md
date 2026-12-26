# 06 — Apps and phone integration on the Pi

Scope: everything that runs *on top of* the CarPlay sender on the Raspberry Pi 5 (8 GB, Raspberry Pi OS Trixie 64-bit): navigation (Waze and alternatives), Spotify, YouTube, iPhone hands-free calls over Bluetooth, Starlink Wi-Fi, and the UI shell that hosts them. Researched from the web in December 2026 plus a read-only look at the reference projects.

Conventions
- **UNCONFIRMED** = inferred, from memory, or not verified against a primary source or on hardware. Each must be checked on the bench before code depends on it.
- "Sender" = the Rust CarPlay sender process specified in the other spec documents. This document only defines the interfaces it must expose to apps.
- Reference paths are relative to `refs/` (read-only clones).

---

## 0. Summary of decisions

| Area | Decision | Confidence |
|---|---|---|
| Navigation baseline | Own navigation: MapLibre map in a web view + local Valhalla routing + gpsd. Always available, no Google dependency. | High |
| Waze | Android Waze app inside **Waydroid**, shown as one tile of the shell. Experimental: nobody has publicly reported turn-by-turn Waze on Pi 5 + Waydroid. | Low–medium |
| Waze, highest probability | A full Android OS on the Pi (KonstaKANG LineageOS) runs Waze most reliably, but it is incompatible with the rest of this project. Rejected. | — |
| GPS | First choice: the car's own GPS delivered through the CarPlay iAP2 link. Fallback: USB u-blox receiver + gpsd. Both end up in gpsd. | Medium / High |
| Spotify | `librespot` (Rust crates, in-process) as a Spotify Connect device, Premium account, own UI through the Spotify Web API. Fallback: Spotify Web Player in Chromium. | Medium |
| YouTube | Chromium as a separate Wayland client pointed at YouTube, capped at 720p, video surface hidden unless parked. | High |
| Calls | BlueZ + PipeWire/WirePlumber **native** HFP backend, Pi in hands-free (HF) role, call control through the `org.pipewire.Telephony` D-Bus service, audio bridged to the CarPlay telephony stream with explicit PipeWire links. oFono kept as a drop-in fallback. | Medium |
| Wi-Fi | NetworkManager, nothing Starlink-specific. Handle "no internet yet" and clock sync. | High |
| UI shell | A small **Smithay** Wayland compositor that renders off-screen, tiles/fullscreens client windows (Chromium, Waydroid, launcher) and takes touch from CarPlay. Launcher written in Slint as a normal client. | Medium |

Biggest cross-cutting constraint: the Pi 5 has **no hardware H.264 encoder and hardware decode for HEVC only**. The sender's software H.264 encode, Chromium's software VP9/H.264 decode and Waydroid all compete for four Cortex-A76 cores. Section 9 gives a CPU budget.

---

## 1. Navigation

### 1.1 Routes evaluated for Waze

There is no Linux Waze client. Waze exists as an Android app, an iOS app and a web "Live Map".

| Route | Turn-by-turn? | Verdict |
|---|---|---|
| A. Waze web Live Map (`https://www.waze.com/live-map`) in a web view | **No.** It shows the map, incidents, and can compute a route with an ETA and a step list, but it does not follow the vehicle or speak instructions. | Useful only as a traffic/incident viewer tile. |
| B. Waze Android app in Waydroid on Pi OS | Yes if it runs, has a location fix, and Google sign-in/Play Services cooperate. | Chosen as the Waze path. Experimental. |
| C. Full Android on the Pi (KonstaKANG LineageOS / AOSP) instead of Linux | Yes; Android on a Pi with a USB GPS is the best-trodden way to run Waze on a Pi. | Rejected for this project (1.4). |
| D. Waze stays on the iPhone | Yes, on the phone only. | Not a Pi feature; see 1.8. |

No public report was found of working turn-by-turn Waze on Pi 5 + Waydroid, and one forum report describes a Pi 5 with a u-blox USB GPS puck where the location could not be passed into Android (https://www.waze.com/discuss/t/waze-and-raspberry-pi/226199 and search results around it). Treat route B as a spike with explicit exit criteria (1.3.9), and build the baseline navigator (1.6) first.

### 1.2 Location source (shared by every navigation option)

All consumers read location from **gpsd** on the host (`127.0.0.1:2947`, also reachable from the Waydroid container, see 1.3.6).

Sources, in priority order:

1. **Car GPS over the CarPlay link.** The orangecar reference feeds its dashboard from "car GPS over iAP2, else gpsd, else a mock track", with the sender writing the car's NMEA sentences to a file and a vehicle-speed sentence `$PASCD` used for speed/gear (`orangecar/app/README.md` lines 32, 45, 110). DiPlay has the same concept (`DiPlay/shared/src/main/java/com/shilapi/xcertplay/transport/Iap2LocationClient.kt`, `VehicleSpeedNmea.kt`; not read in detail here, they belong to the iAP2 spec). Interface required from the sender: a FIFO or pseudo-terminal, default path `/run/carlink/car-gps.nmea`, to which it appends raw NMEA 0183 sentences (`$GPGGA`, `$GPRMC`, optionally `$PASCD`) as received. gpsd is started with that path as a device. **UNCONFIRMED** that Ford SYNC 4 sends location over iAP2 to the phone side at all, and at what rate (1 Hz is typical).
2. **USB GNSS receiver.** u-blox 7 / 8 / M8 USB dongle (USB ID `1546:01a7` for u-blox 7, `1546:01a8` for u-blox 8/M8; appears as CDC-ACM `/dev/ttyACM0`). gpsd detects it via its udev rules with no configuration. Current draw is well under 100 mA. It plugs into one of the Pi's USB-A host ports; the USB-C port is the device-mode link to the car. Place the antenna with sky view (dash top), not behind metal.
3. **Mock track** for bench work only: `gpsfake` with a recorded NMEA log.

gpsd client protocol (stable, documented at https://gpsd.gitlab.io/gpsd/gpsd_json.html):
- Connect TCP, send `?WATCH={"enable":true,"json":true}\n`.
- Read newline-delimited JSON objects. Use `class":"TPV"`: `mode` (0/1 = no fix, 2 = 2D, 3 = 3D), `time` (ISO 8601 UTC), `lat`, `lon` (degrees), `altMSL` (m), `speed` (m/s), `track` (degrees true), `eph` (horizontal error, m), `climb`. Use `class":"SKY"` for `hdop`, `uSat`, `nSat`.
- A fix is valid when `mode >= 2` and `time` is within 3 s of now.
- Parse with `serde_json`; no gpsd crate is needed.

Also feed gpsd time into chrony (`refclock SHM 0`) so the Pi has a correct clock before Wi-Fi is up (see 5.4).

### 1.3 Waze in Waydroid

Sources: https://docs.waydro.id/ , https://docs.waydro.id/faq/google-play-certification , https://pimylifeup.com/raspberry-pi-waydroid/ (tested on Pi 5, Bookworm).

#### 1.3.1 Host prerequisites

- **4 KiB page kernel.** Pi 5 boots a 16 KiB-page kernel by default; Waydroid's Android images are built for 4 KiB and do not run on it. Add `kernel=kernel8.img` to `/boot/firmware/config.txt`; verify `getconf PAGESIZE` prints `4096`. Cost: a few percent of performance.
- Kernel command line: append `psi=1` to `/boot/firmware/cmdline.txt`; verify `/proc/pressure/{cpu,io,memory}` exist.
- Binder: the Raspberry Pi kernel ships binder/binderfs (the pimylifeup guide needs no custom kernel). Verify with `grep -i -e android -e memfd /boot/config-$(uname -r)`.
- A Wayland compositor. Waydroid is a Wayland client only. Documented hosts include cage, weston, mutter, wayfire.
- Install from the Waydroid apt repository (`https://repo.waydro.id/`, suite = distro codename) then `sudo waydroid init -s GAPPS` (or `-s VANILLA`).
- Trixie on Pi 5 specifically: **UNCONFIRMED**. The only Pi 5 write-up found is for Bookworm.

#### 1.3.2 Images

- System image types: `VANILLA`, `FOSS`, `GAPPS`. Default ROM is LineageOS 20 (Android 13) per the Waydroid docs. arm64 images exist (the Pi guide uses them). Whether a newer Android base is offered for arm64 in late 2026 is **UNCONFIRMED**.

#### 1.3.3 GPU

- Waydroid's vendor image carries its own Mesa and renders through the host DRM render node. Pi 5 is V3D 7.1 (`v3d` driver; Trixie host Mesa 25.0.7 exposes GLES 3.1 / Vulkan 1.3, https://fosdem.org/schedule/event/BMFQSE-raspberry-pi-gpu-drivers-from-bookworm-to-trixie ). Whether the Mesa inside the Waydroid image is new enough for V3D 7.1 is **UNCONFIRMED**; the Pi guide reports a working UI on Pi 5 but does not state that it is accelerated.
- Fallback when GPU init fails (black window): software rendering. In `/var/lib/waydroid/waydroid.cfg` under `[properties]` set `ro.hardware.gralloc=default` and `ro.hardware.egl=swiftshader`, then `sudo waydroid upgrade -o`. Waze on SwiftShader will be slow; expect under 15 fps map redraw (**UNCONFIRMED**).
- Bench test: `waydroid shell dumpsys SurfaceFlinger | grep GLES` must name V3D, not SwiftShader.

#### 1.3.4 Google Play, sign-in, certification

- With the GAPPS image the device is "not Play Protect certified" at first boot. Procedure: read the GSF Android ID with
  `sudo waydroid shell -- sh -c "sqlite3 /data/data/*/*/gservices.db 'select value from main where name = \"android_id\";'"`, register the number at `https://www.google.com/android/uncertified` with the owner's Google account, wait some minutes, `waydroid session stop`, start again. This is a manual, one-time, owner-performed step; the product must not automate account registration.
- Waze installs from Play after that. Without GAPPS: sideload the arm64 APK (`waydroid app install waze.apk`; split APKs need `pm install-multiple` in `waydroid shell`). Whether current Waze runs without Google Play Services (it uses fused location and Google sign-in) is **UNCONFIRMED**; assume GAPPS is required.
- Waze works without logging in (guest), which avoids Google sign-in inside the container. **UNCONFIRMED** for the 2026 app version.
- Play Integrity: Waydroid fails strong integrity. Waze is not known to enforce it. **UNCONFIRMED**.

#### 1.3.5 Display, input, window

- Single-window mode: `waydroid prop set persist.waydroid.multi_windows false`, then `waydroid show-full-ui` gives one fullscreen xdg_toplevel containing the whole Android UI. Multi-window mode (`true`) gives one toplevel per Android app. Use single-window mode and launch Waze into it with `waydroid app launch com.waze`.
- Size: `waydroid prop set persist.waydroid.width <W>` and `persist.waydroid.height <H>` = the tile size in pixels the shell gives it; restart the session after changing. Density: property `ro.sf.lcd_density` in `waydroid.cfg` (start at 200 for a 1920x720-class car screen; **UNCONFIRMED** key works on current images).
- Wayland `app_id` of the window: believed to be `Waydroid` in single-window mode and `waydroid.<package>` in multi-window mode. **UNCONFIRMED**; the shell must match on a configurable regex and log the app_id of every new toplevel.
- Wayland protocols Waydroid is expected to need from the compositor: `wl_compositor`, `wl_subcompositor` (it has `persist.waydroid.use_subsurface` / `no_background_subsurface` / `cursor_on_subsurface` debug switches), `xdg_wm_base`, `wl_shm`, `zwp_linux_dmabuf_v1`, `wl_seat` with `wl_pointer`, `wl_keyboard`, `wl_touch`, `wp_presentation` (there is a `persist.waydroid.no_presentation` switch to stop using it), `wp_viewporter`. Exact required set **UNCONFIRMED**; start from Smithay's anvil protocol set and remove nothing.
- Touch: multi-touch arrives as `wl_touch` from the compositor and becomes Android touch events. No extra work. `persist.waydroid.fake_touch` is only for apps that reject mouse input and is not needed.
- On-screen keyboard: Android's own IME draws inside the Waydroid surface. Because Waydroid presents a hardware keyboard to Android, the soft keyboard may stay hidden; enable Android's "Show on-screen keyboard while physical keyboard is active" setting once. **UNCONFIRMED**.

#### 1.3.6 Network

- Waydroid creates bridge `waydroid0`, NAT, subnet `192.168.240.0/24`, host address `192.168.240.1` (**UNCONFIRMED** exact subnet; read it from `ip addr show waydroid0`). Internet flows through whatever the host uses (the Starlink Wi-Fi).
- If a host firewall is active: allow UDP 53/67 on `waydroid0` and forwarding.
- For gpsd access from the container: make gpsd listen on all addresses (`gpsd -G`, and a `gpsd.socket` drop-in with `ListenStream=0.0.0.0:2947`), firewall it to `lo` and `waydroid0`.

#### 1.3.7 Location inside the container (the hard part)

On a desktop-Linux host Waydroid has **no GNSS bridge**; location pass-through exists only on Halium phone hosts that share an Android GPS HAL (UBports forum threads). Forum answers for desktop hosts all end at "use a mock-location app" (https://trisquel.info/gl/forum/how-share-device-location-waydroid ). So the design is a mock provider fed from gpsd:

Option L1 (preferred): a tiny companion Android service, "carlink-gps", written for this project.
- Permissions: `ACCESS_FINE_LOCATION`, `INTERNET`, foreground service. Granted mock rights from the host once: `waydroid shell appops set <package> android:mock_location allow`.
- Behavior: connect TCP to `192.168.240.1:2947`, send the gpsd WATCH command, and for every TPV with `mode >= 2` call `LocationManager.addTestProvider("gps", …)` once, `setTestProviderEnabled("gps", true)`, then `setTestProviderLocation("gps", loc)` with `latitude`, `longitude`, `altitude`, `speed` (m/s), `bearing` (= gpsd `track`), `accuracy` (= `eph`, default 5 m), `time` = now (ms), `elapsedRealtimeNanos` = `SystemClock.elapsedRealtimeNanos()`. Also push the same location to the `"fused"` test provider if adding it succeeds, because Google Play Services' fused provider is what many apps read. Rate: every TPV (1 Hz), and repeat the last fix at 1 Hz while stationary so the provider does not go stale. Reconnect with 2 s backoff. Start on `BOOT_COMPLETED`.
- This is an Android (Kotlin/Java) component, about 150 lines; it is the one non-Rust piece of the project. It is original code.

Option L2 (no APK, for the spike): drive Android's shell location commands from the host, e.g. `waydroid shell cmd location providers add-test-provider gps`, `… set-test-provider-enabled gps true`, `… set-test-provider-location gps --location <lat>,<lon> --accuracy <m>` once per second. These `cmd location` subcommands exist on Android 12+; exact syntax and whether speed/bearing can be set on Android 13 are **UNCONFIRMED** (believed not; Waze then derives heading from successive fixes, which is jerky).

Risks: Waze may detect and refuse mock locations (not known to; other Android head-unit users feed it via mock-location USB GPS apps — **UNCONFIRMED** for current versions). With GAPPS, Google's fused provider may ignore the mock `gps` provider unless location mode/settings allow it.

#### 1.3.8 Audio

- Waydroid's audio HAL connects to the host's PulseAudio socket (served by `pipewire-pulse` on Trixie) as an ordinary client, so Waze voice prompts appear as a PipeWire playback stream. The stream's `application.name` is believed to be `Waydroid` (**UNCONFIRMED**; match on `application.process.binary` / container PID as a fallback).
- The shell routes that stream to the navigation-prompt sink (`carlink_nav`, see 7.2) so the sender can send it on the CarPlay stream used for guidance prompts and duck media.
- Android cannot label "this is a nav prompt" across the HAL; everything from Waydroid is treated as nav audio while Waze is the foreground app.

#### 1.3.9 Exit criteria for the Waze spike

All must pass on the bench, then in the car: (1) Waydroid session starts under the project compositor within 30 s of boot; (2) GLES renderer is V3D, or SwiftShader gives at least 15 fps in Waze; (3) Waze shows a blue-arrow fix that follows a `gpsfake` track, with correct heading; (4) a navigation session speaks prompts and reroutes; (5) total CPU with the sender encoding stays under the budget in section 9. If any fails, Waze is dropped from the launcher and the baseline navigator is the product.

### 1.4 Full Android on the Pi instead of Linux (rejected)

Source: https://konstakang.com/devices/rpi5/ and https://konstakang.com/devices/rpi5/AOSP16/ .

- Available for Pi 5: AOSP 14–17 and LineageOS 20, 21, 22.2, 23.2, 24.0 (Android 17), plus Android TV variants. No Android Automotive build is listed.
- Works: Wi-Fi, Bluetooth, audio, H.265 hardware decode, USB-C in device mode for ADB/MTP/tethering, **GPS through external USB modules such as u-blox 7** (with settings for serial device and baud rate). GApps are flashed separately through TWRP, followed by the same `google.com/android/uncertified` registration.
- License: parts are CC BY-NC-SA 4.0; commercial use is not allowed; builds must not be mirrored.
- Why rejected: the CarPlay sender needs raw control of the USB device controller (custom gadget functions through configfs/FunctionFS) and of the Bluetooth/audio stack. On Android the USB-C port is owned by Android's USB HAL/gadget daemon, PipeWire/BlueZ do not exist (Android uses its own Bluetooth stack with the device as a phone, not a hands-free unit), and every piece of this spec would have to be rebuilt as rooted native Android services. It would give the best Waze and the worst everything else.
- It remains the honest answer to "which route is most likely to give working Waze turn-by-turn on a Pi": full Android + USB u-blox GPS.

### 1.5 Open alternatives if Waze fails

| Option | Where it runs | Notes |
|---|---|---|
| **OsmAnd** | Android app in Waydroid | Offline maps and voice guidance, no Google services needed (VANILLA image is enough), F-Droid APK. Needs the same mock-location feed. No live traffic. |
| **Organic Maps** / CoMaps | Android app in Waydroid | Simple, fast, offline, no Google. Same location feed. No live traffic. |
| **Navit** | Native Linux, reads gpsd directly | Works today on a Pi with no container. Dated UI, awkward touch configuration. Useful as a zero-risk fallback. |
| **Own web navigator (baseline, 1.6)** | Web view + local Valhalla | Full control of the look; what orangecar does. |
| OSRM | Local or public routing server | Alternative to Valhalla; faster queries, larger preprocessed data, no built-in narrative/voice text. |

None of the open options has Waze's crowd-sourced police/hazard reports. Live traffic can be added to the own navigator from a commercial API (TomTom, HERE) with the owner's key.

### 1.6 Baseline navigator (always built)

Modeled on the orangecar feature set: "Offline MapLibre map (local PMTiles), offline search (local geocoder), Valhalla routing with … voice guidance (Piper TTS), speed limits, favourites" (`orangecar/app/README.md` line 25; local Valhalla at `127.0.0.1:8002`, line 185). Original implementation required; this is the list of parts:

- Map: MapLibre GL JS in the web view, vector tiles from a local PMTiles file (OpenStreetMap extract for the owner's region; a US state is 0.5–3 GB) served by the app's HTTP server with HTTP Range support. Online tile fallback optional.
- Routing: Valhalla service on `127.0.0.1:8002`. Request `POST /route` with JSON `{"locations":[{"lat":..,"lon":..},{"lat":..,"lon":..}],"costing":"auto","units":"miles","directions_options":{"language":"en-US"}}`. Response `trip.legs[].shape` is an encoded polyline with **precision 6** (not 5); `trip.legs[].maneuvers[]` carry `instruction`, `verbal_pre_transition_instruction`, `verbal_post_transition_instruction`, `begin_shape_index`, `end_shape_index`, `length`, `time`, `type`. Valhalla tiles for a US state build in minutes on a PC and are copied to the Pi.
- Guidance loop (Rust, 1 Hz on each TPV): snap position to the route polyline; off-route when more than 40 m from the line for 3 consecutive fixes, then re-request the route; announce `verbal_pre_transition_instruction` at 400 m and at 60 m before the maneuver (scale with speed: distance = max(60 m, speed × 12 s) for the early call); advance maneuver when the snapped shape index passes `end_shape_index`.
- Voice: Piper TTS (local neural TTS, runs faster than real time on a Pi 5) producing 22.05 kHz mono PCM, resampled to 48 kHz and played to the `carlink_nav` sink.
- Search: online geocoder (Photon or Nominatim with a generic user agent and their usage policy) when internet is up; offline, a local Photon/Pelias extract is heavy, so start with favourites + recent destinations + online search.
- Destination entry: on-screen keyboard in the shell (section 6.6).

### 1.7 GPS hardware summary

- Needed only if the car does not provide location over iAP2 (unknown until tested), or for bench work.
- Buy: any USB u-blox 7/8/M8 "puck" (VK-172, VK-162, GlobalSat BU-353-N style). Works with gpsd out of the box, also the model KonstaKANG names for Android.
- 1 Hz update is the default and is enough; M8 can be set to 5 Hz with `ubxtool -p RATE,200` if the map looks jerky.

### 1.8 Waze on the iPhone (context only)

The Bluetooth link to the iPhone carries only HFP (and optionally PBAP). There is no channel in HFP to push a destination into Waze on the phone. A destination typed on the car screen can only reach the phone out of band, e.g. the shell showing a QR code of `https://waze.com/ul?ll=<lat>,<lon>&navigate=yes` for a passenger to scan. Not a driving-time feature.

---

## 2. Spotify

### 2.1 Options

| Option | How | Status December 2026 | Verdict |
|---|---|---|---|
| **librespot** (Rust, https://github.com/librespot-org/librespot) | Open Spotify Connect receiver/player library and binary | Active. v0.8.0 is the newest release listed (adds `Spirc::transfer`, FLAC via Symphonia, `SpotifyUri` type). v0.7.0 moved Connect from Mercury to the Dealer websocket and added `OAuthClient`; v0.6.0 moved HTTP tokens to login5; v0.5.0 moved file download to the HTTPS CDN. **Premium required.** Username/password login has not worked since Spotify disabled it in 2024 (**UNCONFIRMED** date; the repo's old `docs/authentication.md` still describes it). | **Chosen.** |
| **spotifyd** | Daemon wrapping librespot + MPRIS | Lags librespot releases; adds nothing we need since we embed the crates. | Not used. |
| Spotify Web Player (`https://open.spotify.com`) in Chromium | Needs Widevine EME | Widevine on arm64 Linux: Raspberry Pi's `chromium` + `libwidevinecdm0` package historically provides it; Debian trixie-backports has `widevine-installer`; Google shipped an official arm64 Linux Chrome in July 2026 (https://www.omgubuntu.co.uk/2026/07/chrome-arm64-linux-available/amp ). Which of these works on Pi OS Trixie today is **UNCONFIRMED**. Audio is AAC up to 256 kbps for Premium. | Fallback; also usable as the "UI" while librespot is not ready. |
| Spotify Android app in Waydroid | Native arm64 app | Works wherever Waydroid + Play works; heavy just for music. | Only if Waydroid is already in the product. |
| Spotify Web API (`https://api.spotify.com/v1`) | Metadata, library, search, and remote control of a Connect device | Requires a developer app (client ID) registered by the owner. Spotify tightened development-mode apps in 2025–2026 (owner must have Premium, small user allow-list, some endpoints removed). Exact current limits **UNCONFIRMED**; a single-owner app stays within them. | Used for the UI. |

Known risk: Spotify changes its private protocol without notice. Example found: August 2026 reports of login5 returning `INVALID_CREDENTIALS` after a successful access-point login (Mopidy forum). Mitigation: keep the Web Player tile as fallback; pin librespot by git revision and make updating it a routine maintenance action.

### 2.2 Architecture

One Rust component, `media-spotify`, inside the app process:

- Crates: `librespot-core`, `librespot-connect`, `librespot-playback`, `librespot-oauth`, `librespot-discovery`, `librespot-metadata`. `rspotify` (or plain `reqwest`) for the Web API.
- Device identity: name "Bronco", device type `automobile` (librespot has this device type; **UNCONFIRMED** spelling of the enum variant in 0.8).
- Bitrate 320 kbps Ogg Vorbis (`Bitrate::Bitrate320`), volume normalisation on.
- Audio sink: implement librespot's `Sink` trait writing 44.1 kHz s16 stereo into a PipeWire playback stream named `Spotify` with `media.role = Music`, target `carlink_media` (7.2). PipeWire resamples to 48 kHz. Alternative for a first version: the stock `pulseaudio` backend.

### 2.3 Authentication (state machine)

States: `NoCredentials → Authorizing → Connected → (Reconnecting) → Connected`, and `Failed(reason)`.

1. On start, load cached reusable credentials from `~/.local/state/carlink/spotify/credentials.json` (librespot's cache format). If present: `Session::connect` with them.
2. If absent, offer two ways on screen:
   - **Zeroconf**: start `librespot-discovery` (advertises `_spotify-connect._tcp` via mDNS). The owner opens Spotify on the iPhone, taps the device picker and selects "Bronco"; the phone posts an encrypted credentials blob to the Pi (`addUser`), which becomes reusable credentials. Requires phone and Pi on the same Wi-Fi with client-to-client traffic allowed (the Starlink router does not isolate clients by default; **UNCONFIRMED**).
   - **OAuth**: `librespot-oauth` authorization-code flow with PKCE. The Pi shows a QR code of the authorization URL; the redirect URI must be reachable from the browser completing the flow. Since v0.7.0 the redirect no longer has to be loopback. Simplest: complete the flow in the on-device Chromium (redirect `http://127.0.0.1:<port>/login`). The owner types their own Spotify password themselves; the software never handles it.
3. Store the reusable credentials returned by the session; never store passwords.
4. For the Web API, run a separate OAuth authorization-code + PKCE flow with the owner's own client ID and scopes `user-read-playback-state user-modify-playback-state user-read-currently-playing user-library-read playlist-read-private user-read-recently-played user-top-read`. Persist the refresh token (file mode 0600). Do **not** try to reuse librespot's internal token for the public Web API: tokens issued for Spotify's own client IDs are increasingly rejected there (**UNCONFIRMED**, treat as unsupported).

### 2.4 Control and metadata

- Local transport control through `Spirc`: `play()`, `pause()`, `next()`, `prev()`, `shuffle(bool)`, `repeat(bool)`, `volume_up/down`, and (0.8) `transfer(...)` to pull playback from the phone to the Pi. `load(...)` starts a context URI.
- Player events (`PlayerEvent`): `Playing`/`Paused` (with `position_ms`), `TrackChanged` (audio item with name, artists, album, covers, `duration_ms`), `EndOfTrack`, `VolumeChanged`, `Unavailable`. Drive the now-playing UI from these; do not poll.
- Browse/search/library through the Web API: `GET /v1/me/playlists`, `/v1/me/tracks`, `/v1/search?q=…&type=track,album,artist,playlist`, `/v1/me/player/recently-played`; start playback on our device with `PUT /v1/me/player/play?device_id=<our id>` and body `{"context_uri": "…"}` or `{"uris":[…]}`. Our device id is the hex device id given to the librespot session.
- Rate limits: back off on HTTP 429 using the `Retry-After` header.
- Steering-wheel media keys arrive through the CarPlay link (HID consumer usages; orangecar handles them in `app/src/main.rs` around line 2603). Map: play/pause, next, previous → the focused media source (Spotify or the browser).

### 2.5 Interruption rules

- Call ringing/active (section 4): `Spirc::pause()`, remember "was playing"; resume 1 s after the call ends if it was.
- Navigation prompt: no pause; the sender ducks media by 12 dB while the nav stream is active (or the car does it, depending on which CarPlay audio stream types are used — sender spec).
- Loss of internet: librespot stalls at buffer end; show "Offline", auto-resume on reconnect. v0.8.0 includes fixes for reconnecting after suspend.

---

## 3. YouTube

### 3.1 How it is shown

- Chromium (Raspberry Pi OS `chromium` package, Wayland/Ozone) runs as its own process and Wayland client, composited by the shell. Flags: `--ozone-platform=wayland --app=<url> --user-data-dir=/var/lib/carlink/chromium --no-first-run --noerrdialogs --disable-session-crashed-bubble --autoplay-policy=no-user-gesture-required --remote-debugging-address=127.0.0.1 --remote-debugging-port=9222 --enable-features=OverlayScrollbar`. orangecar uses the same pattern: a kiosk Chromium with DevTools on `127.0.0.1:9222` driven by the backend (`orangecar/app/README.md` lines 54, 186).
- The DevTools port is loopback-only and is an open door to the browser session (cookies, accounts). Never bind it elsewhere; the shell is the only client.
- Two page variants:
  - Touch (default): `https://m.youtube.com` with a mobile user agent, or `https://www.youtube.com` at 1.25–1.5 device scale factor. Works with touch.
  - 10-foot UI: `https://www.youtube.com/tv`. It serves the TV ("leanback") app only when the user agent looks like a TV/console device; with a desktop UA it redirects to the normal site. Set a smart-TV style UA with `--user-agent=`. The TV UI is built for D-pad keys (arrows, Enter, Escape/Back); touch support is partial. Which UA strings are accepted changes over time and Google may block unknown ones: **UNCONFIRMED**, keep the string in a config file.
- Signing in to a Google account is done by the owner in the browser. Google sometimes refuses sign-in in automation-flagged browsers; do not pass `--enable-automation`.
- Ads: untouched. The project does not ship ad blocking.

### 3.2 Decode cost on Pi 5

- Pi 5 hardware video decode is **HEVC only** (stateless V4L2 decoder); the H.264 hardware decoder of earlier Pis was dropped, and there is no hardware VP9/AV1. YouTube serves browsers VP9, AV1 or H.264, never HEVC, so all YouTube decode is on the CPU. (https://www.jeffgeerling.com/blog/2024/can-raspberry-pi-5-handle-4k/ , https://www.tomshardware.com/raspberry-pi/tested-os-update-solves-raspberry-pis-age-old-youtube-frame-rate-problem )
- Reported: 1080p60 YouTube is smooth on a Pi 5 with nothing else running; 4K is not usable. In this product the sender's software H.264 encoder runs at the same time, so:
  - Cap playback at **720p30**. The car screen is around 720 lines high anyway.
  - Prefer H.264 over VP9/AV1 (cheaper to decode in software): inject a small page script through DevTools (`Page.addScriptToEvaluateOnNewDocument`) that wraps `MediaSource.isTypeSupported` and `HTMLMediaElement.prototype.canPlayType` to return false/"" for types containing `vp9`, `vp09`, `av01`. Set quality by the player's own menu or leave it to adaptive streaming, which follows the window size.
- Do not pass video through the compositor at more than the car's frame rate (30 fps unless the car negotiated 60).

Starlink (its state and the account website) uses the same browser and is described in `docs/STARLINK.md`.

### 3.3 Embedding alternatives (and why a separate Chromium process)

| Option | Finding |
|---|---|
| Chromium as a separate Wayland client | Best codec/MSE/EME support, sandboxed, Widevine possible. Requires the shell to be a compositor (it is, section 6). **Chosen.** |
| WebKitGTK 6 (`webkit6` crate) inside a GTK4 app, or `wry`/Tauri (which wraps WebKitGTK on Linux) | In-process and simple. MSE through GStreamer works for YouTube but is slower and less reliable than Chromium on ARM; no practical Widevine; one process for everything. Acceptable for the project's own HTML UI, not for YouTube/Spotify web. |
| CEF (`cef` Rust bindings from the Tauri project) | Chromium in-process with off-screen rendering. Bindings are young; arm64 CEF builds are large; build complexity is high. Not worth it when a compositor already hosts real Chromium. |
| Android WebView / YouTube app in Waydroid | Works if Waydroid works; decode is still software. Not needed. |

### 3.4 Parked-only video (mandatory)

Video must never be visible while the vehicle is moving. Rules:

- Inputs: (a) vehicle speed from the car over the CarPlay link (`$PASCD` vehicle-speed sentence, `orangecar/app/README.md` line 45), (b) gpsd `speed`, (c) gear/park state if the car provides it (orangecar derives "gear from `$PASCD`"; **UNCONFIRMED** what Ford sends).
- `parked = (gear == Park, if known) AND speed_vehicle < 0.5 m/s (if known) AND speed_gps < 1.5 m/s (if fix)`, held true for 3 s continuously. If **no** speed source is fresh (older than 3 s), `parked = false`. Fail closed.
- When `parked` is false: the compositor does not composite any surface belonging to a "video-class" client (the YouTube Chromium window, and any Waydroid app flagged video); it draws an opaque placeholder ("Video is available when parked") instead, and stops sending touch to that surface. Audio continues. The gate lives in the compositor's render path, not in the web page, so page scripts cannot bypass it.
- Transition to moving takes effect within one frame; transition to parked after the 3 s hold.
- There is no setting, hidden or otherwise, that disables the gate.
- The same gate applies to text entry beyond a short search field if the owner's jurisdiction requires it; default: on-screen keyboard allowed while moving only for navigation destination entry. This is a product-policy choice for the owner; flagged, not decided here.

---

## 4. iPhone hands-free calls over Bluetooth

Role assignment: the **iPhone is the HFP Audio Gateway (AG)**; the **Pi is the Hands-Free unit (HF)**, i.e. the Pi behaves like a car kit. The car's speakers and microphone are reachable only through the CarPlay session, so call audio is bridged: HFP downlink → CarPlay telephony output, CarPlay microphone input → HFP uplink.

### 4.1 Stack choice

Raspberry Pi OS Trixie ships BlueZ 5.8x, PipeWire 1.4.x and WirePlumber 0.5.x (**UNCONFIRMED** exact versions; check `pipewire --version` ≥ 1.4 because the telephony D-Bus service needs it).

| | PipeWire native backend (chosen) | oFono backend |
|---|---|---|
| Who speaks AT commands on the RFCOMM link | PipeWire's bluez5 plugin (`bluez5.hfphsp-backend = "native"`, the default) | `ofonod` HFP plugin; PipeWire only handles the SCO audio (`bluez5.hfphsp-backend = "ofono"`) |
| Call control API | `org.pipewire.Telephony` on the **session** bus (https://github.com/PipeWire/pipewire/blob/master/spa/plugins/bluez5/README-Telephony.md ) | `org.ofono` on the **system** bus |
| Extra daemons | none | ofono (packaging status in Trixie **UNCONFIRMED**) |
| mSBC | yes (`bluez5.enable-msbc`, default true) | yes |
| Extras | calls only | signal strength, operator name, phone battery, voice recognition (Siri) toggle, speaker/mic gain |
| Proven with phones on a Pi | Fewer public reports for HF role; one Gentoo forum report of WirePlumber crashing when a phone connected in `hfp_hf` role | Long-standing; e.g. Sipfront runs Pi + bluetoothd + PipeWire + WirePlumber + oFono against real phones including iPhones (https://sipfront.com/blog/2025/03/automating-calls-on-real-mobile-devices-with-bluetooth-hfp-on-a-raspberry-pi/ ) |

Key design consequence: PipeWire's telephony objects **also implement the oFono interfaces** (`org.ofono.Manager`, `org.ofono.VoiceCallManager`, `org.ofono.VoiceCall`), and an option registers them under the `org.ofono` name on the system bus. Write the call-control client against a `Telephony` trait with two thin backends; both speak nearly the same shapes. Start with native; switch to oFono if the native HF role misbehaves with the iPhone. The config key names for moving the service to the system bus / enabling oFono-compat mode are not in the published property reference: **UNCONFIRMED**, read `README-Telephony.md` and `backend-native.c` of the installed version.

### 4.2 Configuration

`/etc/bluetooth/main.conf`:
- `[General] Name = Bronco`, `Class = 0x200408` (major service class Audio, major device class Audio/Video, minor Hands-free; `0x200420` = Car Audio is the alternative; BlueZ may override service bits), `DiscoverableTimeout = 120`, `PairableTimeout = 120`, `JustWorksRepairing = never`, `FastConnectable = true`.
- `[Policy] AutoEnable = true`, `ReconnectAttempts = 7`, `ReconnectIntervals = 1,2,4,8,16,32,64`.

`~/.config/wireplumber/wireplumber.conf.d/50-carlink-bluez.conf` (WirePlumber 0.5 syntax; https://pipewire.pages.freedesktop.org/wireplumber/daemon/configuration/bluetooth.html ):

```
monitor.bluez.properties = {
  bluez5.roles = [ hfp_hf ]
  bluez5.hfphsp-backend = "native"
  bluez5.enable-msbc = true
  bluez5.enable-hw-volume = true
}
```

- Role names are from the local device's point of view: `hfp_hf` = this machine is the hands-free unit. `hfp_ag` (this machine is a phone for a headset) and `hsp_*` are removed so the iPhone sees exactly one profile.
- `a2dp_sink` is deliberately left out so the iPhone does not route its music to the Pi; add it only if "play phone audio through the Pi" becomes a feature.
- `bluez5.disable-dummy-call` stays default. It concerns the opposite role.
- Autoconnect of nodes must be disabled for the HFP nodes so WirePlumber does not link call audio to the default sink/source (4.6). Rule (**UNCONFIRMED** exact matching keys; verify with `wpctl inspect`):

```
monitor.bluez.rules = [
  { matches = [ { node.name = "~bluez_(input|output).*" } ]
    actions = { update-props = { node.autoconnect = false, node.dont-reconnect = true } } }
]
```

Services: PipeWire, WirePlumber and the telephony service live in the **user** session. The kiosk user needs `loginctl enable-linger <user>` and the app must run in that user's session with `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` set. orangecar notes the same trap for audio clients started without the user runtime dir (`orangecar/app/src/services/phone/audio.rs` lines 86–95).

### 4.3 Radio hardware notes

- Pi 5 on-board Bluetooth (CYW43455, shared antenna with Wi-Fi). SCO audio over the HCI UART works on Pi OS, but wideband (mSBC, transparent eSCO) on Broadcom UART controllers has a history of problems; the bluez-alsa project documents a vendor HCI command to route SCO to HCI (`hcitool cmd 0x3f 0x1c 0x01 0x02 0x00 0x01 0x01`) for chips whose firmware defaults SCO to PCM pins. Whether Pi 5 firmware in Trixie needs it, and whether mSBC is clean, is **UNCONFIRMED**: test first with CVSD (`bluez5.enable-msbc = false`) to prove the path, then mSBC.
- Put the Pi's Wi-Fi on **5 GHz** (section 5): 2.4 GHz Wi-Fi traffic on the shared radio causes SCO dropouts.
- Fallback if on-board SCO is bad: a USB Bluetooth 5 dongle with good Linux SCO support (Intel AX2xx-based or Realtek RTL8761BU), and disable the on-board controller (`dtoverlay=disable-bt`).
- The Pi sits inside a metal-rich dash/console; range to a phone in a pocket is normally fine at 1–2 m.

### 4.4 Pairing and connection management (Rust: `bluer`)

Crate: `bluer` (official BlueZ Rust bindings, tokio). Use it for adapter properties, the pairing agent, device discovery/trust, and `Device::connect_profile`.

- Agent: register a default agent with capability `DisplayYesNo`. On `RequestConfirmation(passkey)`: show the 6-digit code on the car screen with Accept/Reject; the iPhone shows the same code. Timeout 30 s → reject. Pairing mode is entered only from the Settings screen: set `Discoverable = true`, `Pairable = true` for 120 s, then both false.
- After pairing: set `Trusted = true`. Store the device address as "the phone" (support a small ordered list; first reachable wins).
- iOS shows per-device toggles after pairing ("Sync Contacts", "Show Notifications"); the owner must enable "Sync Contacts" for PBAP to return anything.
- Reconnect policy: car kits page the phone, phones rarely page the kit. On boot and whenever the phone is disconnected: call `ConnectProfile("0000111f-0000-1000-8000-00805f9b34fb")` (HFP Audio Gateway UUID on the remote) at t = 0, 2, 5, 10, 20 s, then every 30 s while the car session is alive. Stop while pairing mode is active. Treat `org.bluez.Error.InProgress`/`AlreadyConnected` as success.
- Connection is "up" when a telephony AudioGateway object appears (4.5), not merely when `Device1.Connected` is true.

### 4.5 Call control (Rust: `zbus`)

D-Bus service `org.pipewire.Telephony`, session bus (facts from PipeWire `README-Telephony.md`):

- Manager object `/org/pipewire/Telephony` — `org.freedesktop.DBus.ObjectManager` (use `GetManagedObjects` + `InterfacesAdded/Removed` to track everything), plus oFono-compat `org.ofono.Manager.GetModems()`.
- One object per connected phone: `/org/pipewire/Telephony/ag0`, `ag1`, … — interface `org.pipewire.Telephony.AudioGateway1`:
  - `Dial(s number)` — number is 1–80 characters from `0-9 + * # , A-D`; validate before calling.
  - `SwapCalls()`, `ReleaseAndAnswer()`, `ReleaseAndSwap()`, `HoldAndAnswer()`, `HangupAll()`, `CreateMultiparty()`, `SendTones(s tones)` (DTMF).
- One object per call: `/org/pipewire/Telephony/agN/callM` — interface `org.pipewire.Telephony.Call1`:
  - Methods `Answer()` (incoming only), `Hangup()`.
  - Read-only properties: `State` (s), `LineIdentification` (s, the remote number), `IncomingLine` (s, optional), `Name` (s), `Multiparty` (b). Changes arrive as standard `org.freedesktop.DBus.Properties.PropertiesChanged`.
  - `State` values: `active`, `held`, `dialing`, `alerting`, `incoming`, `waiting`, `disconnected`.
- Errors: `org.pipewire.Telephony.Error.InvalidState`, `org.freedesktop.DBus.Error.InvalidArgs`, `org.freedesktop.DBus.Error.Failed`.

oFono equivalents (system bus, service `org.ofono`): `org.ofono.Manager.GetModems()` → modem path like `/hfp/org/bluez/hci0/dev_XX_XX_XX_XX_XX_XX`; `org.ofono.VoiceCallManager.Dial(s number, s hide_callerid)` → call path, `.GetCalls()`, `.HangupAll()`, `.SwapCalls()`, `.SendTones(s)`, signals `CallAdded(o, a{sv})`, `CallRemoved(o)`; `org.ofono.VoiceCall.Answer()`, `.Hangup()`, signal `PropertyChanged(s, v)` with `State` in the same vocabulary; `org.ofono.Handsfree` properties `VoiceRecognition` (b, toggles Siri), `BatteryChargeLevel` (y, 0–5), `InbandRinging` (b); `org.ofono.NetworkRegistration` `Strength` (y, 0–100), `Name`; `org.ofono.CallVolume` `SpeakerVolume`/`MicrophoneVolume` (y, 0–100). The modem must be powered: set `org.ofono.Modem` property `Powered = true`.

`Telephony` trait for implementers:

```
events:  PhoneConnected{addr}, PhoneDisconnected,
         CallAdded{id, state, number, name}, CallChanged{id, state}, CallRemoved{id}
actions: dial(number), answer(id), hangup(id), hangup_all(), swap(), send_dtmf(digits)
```

Call UI state machine (one "primary" call plus optional waiting/held call):

```
Idle ──incoming──▶ Ringing ──Answer()──▶ Active ──disconnected──▶ Idle
Idle ──dial()────▶ Dialing ─alerting─▶ Alerting ─active─▶ Active
Ringing ──Hangup()/remote cancel──▶ Idle            (missed/declined)
Active ──waiting call appears──▶ Active+Waiting  ──HoldAndAnswer/ReleaseAndAnswer──▶ Active+Held / Active
Active ⇄ Held (SwapCalls)
```

- Derive `call_audio_wanted = any call in {dialing, alerting, active, held}`; `ring_wanted = any call in {incoming} and none active`.
- Steering-wheel phone keys from the car arrive through CarPlay HID telephony usages (orangecar: "`hook` (HID 0x20, toggle) and `drop` (0x26) are the telephony keys", `orangecar/app/src/main.rs` lines 2603–2604; which usage page/IDs Ford sends is for the sender spec). Mapping: hook while Ringing → `answer`; hook while Active → `hangup`; drop → `hangup`/decline.
- A call UI overlay (caller name/number, Answer/Decline, End, Mute, Keypad, Swap) is drawn by the shell above every app, including above the parked-gate placeholder.

### 4.6 Audio bridging (PipeWire)

What PipeWire creates: when the SCO link opens, the phone's device object gets its HFP profile activated (profile name believed to be `audio-gateway`) and two nodes appear, named `bluez_input.<ADDR_WITH_UNDERSCORES>.<n>` (far-end voice coming from the phone, a producer of audio) and `bluez_output.<ADDR>.<n>` (audio going to the phone, a consumer). For remote-source devices PipeWire uses stream-class nodes (`media.class = Stream/Output/Audio` and `Stream/Input/Audio`) that WirePlumber would normally auto-link to the default sink/source. Node names, media classes and port names are **UNCONFIRMED**; identify nodes by properties instead of names: `device.api = bluez5`, `api.bluez5.address = <phone address>`, and `api.bluez5.profile` naming the HFP profile. Format: mono, 16 000 Hz for mSBC, 8 000 Hz for CVSD.

SCO timing with a phone as AG: the **phone** decides when the SCO link exists. The iPhone opens it when a call becomes active, and earlier for in-band ringing (it advertises in-band ring with `+BSIR: 1`) and for Siri. Therefore the bridge is driven by node appearance, not by call state alone.

The sender exposes two PipeWire nodes for the telephony path (interface this document requires from the sender):

| Node name | Class | Format | Meaning |
|---|---|---|---|
| `carlink_tel_out` | `Audio/Sink` | mono s16, the telephony rate negotiated with the car | Whatever is played here is sent to the car on the CarPlay telephony stream (the car plays it through its hands-free path). |
| `carlink_car_mic` | `Audio/Source` | mono s16, same rate | The car microphone PCM received on that stream's input. Exists only while the telephony stream is open. |

Facts about the CarPlay side, from orangecar (to be re-specified by the sender spec):
- "CarPlay has one way to get the car's microphone: a MainAudio stream with `audioType: "telephony"` and `input: true` …, announced by `modesChanged { phoneCall: … }`. The car then plays what we send on it through its hands-free path and records its microphone back" (`orangecar/carplay/src/stream/call.rs` lines 3–7).
- Telephony PCM is mono 16-bit; the rate is chosen from the car's `/info` `audioFormats` entry with `type` = main audio and `audioType = "telephony"`, taking the intersection of `audioInputFormats` and `audioOutputFormats`; preference order 24 000, 16 000, 32 000, 48 000 Hz; fallback 16 000 Hz when the car lists nothing (`orangecar/carplay/src/airplay/carplay_session.rs` lines 1363–1429). Audio format bit positions used there: bit 4 = 16 kHz mono, bit 6 = 24 kHz mono, bit 8 = 32 kHz mono, bit 14 = 48 kHz mono.
- 352 frames per RTP packet, also for telephony (`carplay_session.rs` line 1355).
- If the car lists no telephony format there is no microphone path at all (same file, lines 1403–1407). Then calls must stay on the phone's own speaker/mic; the UI says so.
- Ringing uses the car's `audioType: "alert"` stream when the car offers one (`call.rs` lines 20–22).
- orangecar makes the car microphone available to other programs as a virtual source named `rascar_car_mic_in` built from a null sink plus a remapped monitor, and makes it the default source for the call's duration (`call.rs` lines 213–263); it signals "call"/"ring" state to the sender with heartbeat datagrams on loopback UDP 7703 every 3 s with an 8 s timeout so a crashed app cannot leave the car stuck in a call (`orangecar/app/src/services/phone/car.rs` lines 1–28, `call.rs` lines 35–41). The same watchdog idea is adopted below; the mechanism is our own.

Control interface between the phone component and the sender (local Unix datagram socket `/run/carlink/call.sock`, text lines):
- `call 1` — repeat every 3 s while `call_audio_wanted` or while the HFP nodes exist. The sender switches the car to telephony mode, opens the telephony stream, creates `carlink_car_mic`.
- `call 0` — on end. The sender also ends telephony mode by itself 8 s after the last `call 1`.
- `ring 1` / `ring 0` — same heartbeat rule while `ring_wanted` and no SCO link exists. The sender plays the project's own ringtone on the alert stream.
- Order on answer: `ring 0` before `call 1`.

Links to create (use the `pipewire` crate: a registry listener for node/port globals, then `link-factory` objects with `link.output.port`/`link.input.port`; do not shell out):

```
bluez_input.<phone>   :output  ───▶  carlink_tel_out :input      (downlink: far end → car speakers)
carlink_car_mic       :output  ───▶  bluez_output.<phone> :input (uplink: car mic → far end)
```

- Create each link when both ends exist; destroy when either disappears. PipeWire inserts resampling/format conversion on Audio/Sink and stream nodes automatically; if a direct link between two fixed-rate nodes is refused, replace the direct link by an in-process pair of streams with a resampler (`rubato` crate) between them.
- Nothing else may be linked to `bluez_output.<phone>` (no media, no nav prompts), and `bluez_input.<phone>` must not reach `carlink_media`.
- Mute: implemented by removing/adding the uplink link (or feeding silence), not by an AT command.
- Echo and noise: the car applies its own echo cancellation on its hands-free path in telephony mode (expected for CarPlay telephony audio; **UNCONFIRMED** for SYNC 4). Do not add a second canceller. HFP lets the HF tell the phone to turn off its own EC/NR (`AT+NREC=0`); whether PipeWire's native HF sends it is **UNCONFIRMED**. If the far end hears echo: first verify the telephony `audioType` is really in use, then consider `libspa-aec-webrtc` via a `module-echo-cancel` chain as a last resort.
- Latency budget (one way, added by the Pi): SCO/mSBC framing 7.5 ms frames + PipeWire graph quantum (set `clock.quantum = 256` at 48 kHz ≈ 5.3 ms, two hops) + CarPlay packetization 352 frames (22 ms at 16 kHz, 14.7 ms at 24 kHz) + jitter buffer. Target ≤ 80 ms added each way; alarm in logs above 150 ms.
- Level meters: log RMS of both directions every 5 s during a call (orangecar does this and uses "both directions non-zero" as its bench acceptance test, `phone/audio.rs` lines 14–16, 53–84). Adopt the same acceptance test.

Sequence, incoming call:

```
iPhone: RING, +CLIP ─▶ Call object appears, State=incoming
  phone component: PBAP lookup(number) → name; ring_wanted → "ring 1" (repeat 3 s); UI overlay "Incoming"
  media: pause Spotify / mute browser
[if iPhone opens SCO for in-band ring: HFP nodes appear → "ring 0", "call 1", create links; ringtone is the phone's own]
driver taps Answer (or wheel key) ─▶ Call1.Answer()
State=active ─▶ "ring 0" then "call 1"; when bluez nodes and carlink nodes exist → create both links
... conversation ...
State=disconnected / call object removed ─▶ destroy links, "call 0", UI overlay closes after 1.5 s, resume media after 1 s
```

Outgoing: `Dial(number)` → `dialing` → `call 1` immediately (ring-back tone comes from the phone over SCO once it opens) → `alerting` → `active`.

Failure handling: SCO never opens within 5 s of `active` → keep the call (audio stays on the iPhone handset), show "Audio on phone"; telephony stream refused by the car → same; phone disconnects mid-call → treat as call ended on our side.

### 4.7 Caller ID and contacts (PBAP)

- HFP gives only the number (`+CLIP`), exposed as `LineIdentification`. Names come from a contacts cache filled over PBAP (Pi = PBAP client, iPhone = server).
- API: `obexd` from BlueZ (`bluez-obexd` package, user service `obex.service`), **session** bus name `org.bluez.obex`:
  - `org.bluez.obex.Client1.CreateSession(s destination, a{sv} {"Target": "pbap"})` on `/org/bluez/obex` → session path.
  - On the session: `org.bluez.obex.PhonebookAccess1.Select("int", "pb")` then `PullAll(s targetfile, a{sv} filters)` with filters `{"Format": "vcard30", "Fields": ["N","FN","TEL"]}` → returns a transfer object path and properties. Wait for `org.bluez.obex.Transfer1` property `Status` = `complete` (or `error`), then parse the vCard file. Call history: `Select("int", "cch")` (combined), `ich`, `och`, `mch`.
  - `Client1.RemoveSession(o)` when done.
- Sync once per connection, 5 s after HFP comes up, never during a call; cache normalized numbers (digits only, compare the last 10 digits) → display name in memory and in an on-disk file with mode 0600. Contacts are personal data: never leave the device, never logged.
- iOS returns an empty phonebook until the owner enables "Sync Contacts" for the device.
- `bluer` does not wrap obexd; use `zbus` proxies.

### 4.8 iPhone-specific notes

- The iPhone initiates codec negotiation toward wideband when the HF advertises codec negotiation and mSBC (`AT+BAC=1,2`; phone answers `+BCS: 2`).
- Newest iPhones are strict about mSBC packet alignment on eSCO (one mSBC frame per eSCO packet; https://developer.apple.com/forums/thread/817800 ). If the far end hears nothing on a new iPhone but CVSD works, this is the suspect; it is fixed (or not) inside PipeWire/controller firmware, not in our code.
- Apple vendor AT commands exist for accessories (Apple "Accessory Design Guidelines", Bluetooth chapter): `AT+XAPL=<vendor>-<product>-<version>,<features>` to enable Apple extensions, `AT+IPHONEACCEV` for accessory battery, `AT+APLSIRI?` for Siri availability, `AT+APLEFM` for eyes-free mode. The native backend gives no way to send custom AT commands; none is required for calls. **UNCONFIRMED** whether PipeWire's HF role sends any of them.
- Siri: HFP voice recognition (`AT+BVRA=1`) starts Siri with audio over SCO, which the bridge would carry to the car like a call. Available through oFono's `Handsfree.VoiceRecognition`; not exposed by the native telephony API as far as the README shows. Optional feature, oFono backend only.
- iOS shows the Pi as a car/hands-free device and lets the owner pick the audio route per call; if the owner picks "iPhone" the SCO link closes and the bridge idles while the call stays `active`. Handle "active call without SCO" as a normal state.
- iOS will not route calls to a second hands-free device if another is active (e.g. the Bronco's own SYNC Bluetooth). The owner must **unpair or disable the phone's Bluetooth connection to SYNC 4**, otherwise the two car kits fight over the call.
- While the head unit believes a CarPlay phone is attached, SYNC may also try to use its own Bluetooth pairing of that "phone" for nothing; no action.

---

## 5. Starlink Wi-Fi

### 5.1 Connecting

The Pi is an ordinary Wi-Fi client of the vehicle's Starlink router (e.g. Starlink Mini's built-in router). Nothing Starlink-specific is required.

- Trixie uses NetworkManager. Provision once:
  `nmcli connection add type wifi con-name starlink ssid "<SSID>" wifi-sec.key-mgmt wpa-psk wifi-sec.psk "<passphrase>" connection.autoconnect yes connection.autoconnect-priority 10 wifi.band a`
  (`wifi.band a` pins 5 GHz to protect Bluetooth SCO, section 4.3; drop it if the router is 2.4 GHz only). Use `sae` key management if the router is WPA3-only.
- Set the regulatory country (`raspi-config nonint do_wifi_country US`), otherwise 5 GHz channels may be unavailable.
- From Rust: `zbus` against `org.freedesktop.NetworkManager` (system bus) for a Settings screen: `GetDevices`, `org.freedesktop.NetworkManager.Device.Wireless.RequestScan({})` + `GetAllAccessPoints`, `AddAndActivateConnection(settings, device, ap)`, and properties `State`, `Connectivity`, `PrimaryConnection`. The passphrase is typed by the owner on the on-screen keyboard and handed straight to NetworkManager, which stores it (root-only file); the app does not keep a copy.
- Addressing: the Starlink router hands out `192.168.1.0/24` by default, router at `192.168.1.1`, and the dish answers at `192.168.100.1` (status page; a gRPC status API on port 9200 is used by community tools — optional "dish status/obstruction" tile, **UNCONFIRMED** details). WAN side is CGNAT with IPv6 available; no inbound connections, irrelevant here.

### 5.2 Captive portal and "connected but no internet"

- A working, activated Starlink has no captive portal. The router does intercept/redirect DNS/HTTP to its own setup page when the dish is offline, not yet activated, or the account is suspended/out of data (**UNCONFIRMED** exact behavior). So "associated to Wi-Fi" never implies "internet works".
- Use NetworkManager's connectivity check: `/etc/NetworkManager/conf.d/20-connectivity.conf` with `[connectivity] uri=http://nmcheck.gnome.org/check_network_status.txt`, `interval=60`. Read `org.freedesktop.NetworkManager.Connectivity` (u): 1 = none, 2 = portal, 3 = limited, 4 = full; call `CheckConnectivity()` after association and when an app reports failure. Show a status icon; apps treat anything other than 4 as offline. On 2 (portal), offer "Open router page" in the browser tile rather than trying to click through anything automatically.
- Start-up ordering: the dish powers up with the ignition and needs roughly 1–5 minutes to get online after a cold start (**UNCONFIRMED** figure). Every app must start and be usable offline (cached credentials, offline map) and reconnect by itself; no blocking on network at boot (`systemd-networkd-wait-online`/`NetworkManager-wait-online` must not gate the shell).

### 5.3 Data use

Approximate consumption (general streaming figures, **UNCONFIRMED** against current bitrates; measure with `nmcli`/`vnstat`):

| Activity | Rate | Per hour |
|---|---|---|
| Spotify 320 kbps | 0.32 Mbit/s | ~145 MB |
| Spotify 160 kbps | 0.16 Mbit/s | ~72 MB |
| YouTube 480p | ~1.1 Mbit/s | ~0.5 GB |
| YouTube 720p | ~2.5 Mbit/s | ~1.1 GB |
| YouTube 1080p | ~5 Mbit/s | ~2–3 GB |
| Waze / map tiles / traffic | — | a few MB |
| Waydroid/Play background updates | — | can be hundreds of MB; disable auto-update in Play |

Starlink Roam plans in 2026 are metered at 50 GB or 100 GB per month on the cheapest tier (reports differ by region/date) with opt-in overage around $1/GB, or unlimited at a higher price; in-motion use is allowed on Roam (https://www.starlink.com/service-plans , https://www.notebookcheck.net/Starlink-intros-100-GB-Roam-plan-with-free-unlimited-low-speed-data.1204378.0.html ). At 720p a 50 GB plan is about 45 hours of YouTube. Provide: a monthly data counter in Settings (bytes on the Wi-Fi interface, persisted), a user-set monthly budget with a warning at 80 %, a "data saver" switch (Spotify 160 kbps, YouTube capped at 480p), and unattended-upgrades/apt and Play auto-updates disabled on this connection (`connection.metered yes`).

### 5.4 Clock

A Pi 5 without an RTC battery boots with a stale clock, and TLS (Spotify, Google, map tiles) fails until time is right. Do all three: fit the RTC battery; chrony with internet NTP; chrony `refclock SHM 0` from gpsd so GPS time corrects the clock without internet.

---

## 6. UI shell and toolkit

### 6.1 Requirements that drive the choice

1. There is **no physical display**. The UI is rendered off-screen at the resolution the car negotiated, and every frame goes to the sender's H.264 encoder.
2. Input is touch (and knob/keys) arriving from the car through the sender, in the car's video coordinate space.
3. Must show, side by side or fullscreen: project UI (launcher, now-playing, navigator), **Chromium** windows (YouTube, Spotify web), and the **Waydroid** surface. Chromium and Waydroid are separate processes that draw through Wayland; Waydroid *only* works as a Wayland client.
4. Must draw overlays above everything (incoming call, parked gate, volume, on-screen keyboard) and enforce the parked gate outside the apps' control.
5. Rust.

### 6.2 Options

| Option | Embeds Chromium? | Embeds Waydroid? | Off-screen + frame access | Verdict |
|---|---|---|---|---|
| **Slint** app alone | No web view widget in Slint (none stable; **UNCONFIRMED** state of experimental ones) | No — an application toolkit cannot host another process's Wayland surface | Possible (software/Skia renderer to a buffer) | Not sufficient alone. Good for the launcher UI. |
| **GTK4 + WebKitGTK** (`gtk4`, `webkit6` crates) | WebKit only (weaker for YouTube/DRM) | No (GTK4 has no nested-compositor widget) | Needs a compositor anyway | Not sufficient. |
| **Tauri / wry** | WebKitGTK on Linux, same limits | No | Needs a compositor anyway | Fine for an all-HTML UI, does not solve embedding. |
| Existing wlroots compositor run headless (`sway` or `labwc`/`cage` with `WLR_BACKENDS=headless`) + a Rust shell client | Yes (as windows) | Yes (as a window) | Frames via `wlr-screencopy`/`ext-image-copy-capture` (dmabuf); input via a uinput multitouch device with the libinput backend, or `wlr-virtual-pointer` (no standard virtual-touch protocol) | **Good MVP shortcut**; limited control over overlays, gating and per-window policy; configuration-driven. |
| **Own compositor on Smithay** (Rust) | Yes | Yes | Native: the compositor owns the framebuffer and the input seat | **Recommended target.** |

### 6.3 Recommendation

Write a small Wayland compositor, `carlink-shell`, with **Smithay** (the Rust compositor library behind COSMIC's compositor and niri, so it is production-proven), and write the launcher and the project's own screens as an ordinary Wayland client using **Slint** (Rust-native, GPU or software renderer, good touch widgets, easy to style like a car UI). Web content runs in real Chromium; Android runs in Waydroid; both are just client windows.

Reasons:
- It is the only arrangement in which Waydroid and Chromium can appear inside "our UI" at all; every toolkit-only option fails requirement 3.
- The compositor is exactly where frames and input already converge: it hands each composited frame to the encoder without a capture protocol round trip, and injects CarPlay touches as `wl_touch` with exact coordinates and multi-touch IDs.
- Policy that must not be bypassable (parked gate, call overlay on top, which window gets audio focus) is enforced in one trusted place.
- One language, one event loop (calloop), no window-manager configuration files.

De-risking path: for the first end-to-end demo use `labwc` or `sway` headless with screencopy and a uinput touchscreen (a day of work) so the sender, Chromium and Waydroid can be exercised before the Smithay compositor exists. The interfaces in 6.5 are the same either way.

### 6.4 Compositor specification

- Backend: no DRM/KMS output and no libinput. Open the render node `/dev/dri/renderD128` (V3D) through GBM, create an EGL context (Smithay `GlesRenderer`), render each frame into an off-screen dmabuf/GBM buffer of size `W×H` = the CarPlay video size given by the sender. Fallback: Smithay's Pixman software renderer if EGL init fails.
- One virtual `wl_output`: mode `W×H@fps` (fps = sender's negotiated rate, default 30), scale 1, plus `xdg-output`.
- Frame loop: a timer at the output rate. Each tick: if any surface committed damage or an overlay changed, render and hand the buffer to the sender; otherwise skip (the sender repeats the last frame as needed). Send `wl_surface.frame` callbacks and `wp_presentation` feedback at the tick so clients (Chromium, Waydroid) throttle to the car's frame rate.
- Globals to implement: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `zwp_linux_dmabuf_v1`, `xdg_wm_base` (toplevels and popups), `wl_seat` (touch, pointer, keyboard), `wl_data_device_manager`, `wp_viewporter`, `wp_presentation`, `wp_fractional_scale_v1`, `zxdg_decoration_manager_v1` (always server-side = none), `zwp_text_input_manager_v3` and `zwp_text_input_manager_v1` is not available in Smithay (**UNCONFIRMED**); Chromium uses text-input-v1 by default and v3 with `--wayland-text-input-version=3` (**UNCONFIRMED** flag name) — needed for showing the on-screen keyboard when a web text field gets focus. `wlr-layer-shell` is not needed; overlays are drawn by the compositor itself or by the launcher through a private protocol/IPC.
- Window policy: every toplevel is identified by `app_id` (and PID via `SO_PEERCRED` on the client socket as a cross-check). A table maps app → slot. Layouts: `Full(app)`, `Split(left app, right app, ratio)` (e.g. navigation 2/3 + now-playing 1/3), plus a permanent status/dock strip (clock, connectivity, phone, home button) of fixed height drawn by the launcher. On layout change, send `xdg_toplevel.configure` with the slot size and states `maximized`+`activated` (or `fullscreen`), and never honor client move/resize requests. Popups are constrained to their parent's slot.
- Stacking, bottom to top: app slots → dock → parked-gate placeholders → on-screen keyboard → toasts/volume → call overlay.
- Input: the sender delivers touch events `{id, phase: down|move|up|cancel, x, y, time}` in video pixel coordinates (and knob/key events). Hit-test against the stack; deliver `wl_touch.down/motion/up/frame` to the surface under the *down* point for the lifetime of that touch id (implicit grab). Edge gestures reserved by the shell: none in v1 (the dock has a Home button). Knob rotation/press are delivered as keyboard arrow/Enter keys to the focused toplevel; "back" as Escape.
- Client lifecycle: the shell starts and supervises clients (launcher, Chromium instances, `waydroid session start` + `waydroid show-full-ui`). Each gets `WAYLAND_DISPLAY=carlink-0`. Restart crashed clients with backoff (1, 2, 5, 10 s). A client that has not mapped a surface shows a splash in its slot.
- Xwayland: not provided. Everything listed here is Wayland-native.

### 6.5 Interfaces to the sender

| Direction | Interface |
|---|---|
| shell → sender | Composited frames: dmabuf fd (+ format XRGB8888/ARGB8888, stride, modifier) over a Unix socket with `SCM_RIGHTS`, or a shared-memory NV12/I420 frame if the encoder is software and wants CPU pixels (the Pi 5 has no hardware H.264 encoder, so a CPU copy happens somewhere; do the RGB→I420 conversion in a GLES shader and read back the planar result to save CPU). Simplest: run compositor and sender in one process and pass buffers by reference. |
| sender → shell | Video size and frame rate; touch/knob/key events; "session up/down"; night-mode flag if the car reports it (switch UI theme). |
| sender → apps | NMEA FIFO (1.2); vehicle speed/gear for the parked gate (3.4). |
| apps → sender | Call/ring heartbeat (4.6); PipeWire sinks/sources (7.2). |

### 6.6 On-screen keyboard

Drawn by the compositor layer (so it works above Chromium, Slint and — if Android's own IME is not used — Waydroid). Shown when a client enables text input (text-input protocol) or when the launcher requests it. Delivers text through `text-input` `commit_string` where the client supports it, else as `wl_keyboard` key events with an xkb keymap (US). Password fields are typed by the owner only; the shell never stores or logs keystrokes.

### 6.7 Look

"Looks like CarPlay" is achieved by design language (rounded-square icon grid, left dock with recent apps and status, large touch targets ≥ 76 px at 160 dpi-equivalent, dark/light by car night mode), using original artwork and layout. Apple's icons, fonts (San Francisco) and the CarPlay UI assets are Apple's property and are not copied; use an open font (Inter) and own icons. Third-party app marks (Spotify, Waze, YouTube) are used only as launcher icons for those services, per their brand guidelines.

---

## 7. Audio plumbing on the Pi (app side)

### 7.1 Principle

PipeWire is the only audio server. Apps play to named virtual sinks; the sender is the only component that talks to the car. No app ever opens an ALSA device.

### 7.2 Nodes (owned by the sender, created at session start)

| Node | Class | Format | Feeds CarPlay stream | Producers |
|---|---|---|---|---|
| `carlink_media` (default sink) | Audio/Sink | 48 kHz stereo s16 | main audio, media type. orangecar sends media as main audio PCM 48 kHz stereo (format bit 15), 352 frames per packet (`orangecar/carplay/src/airplay/carplay_session.rs` lines 1344–1355). | Spotify, Chromium, anything unclassified |
| `carlink_nav` | Audio/Sink | 48 kHz (mono or stereo per car) | guidance-prompt path (which CarPlay stream/audioType carries it is for the sender spec); triggers ducking of media | Piper TTS, Waydroid while a nav app is foreground |
| `carlink_alert` | Audio/Sink | per car `alert` format | alert stream (ringtone, chimes) | shell ringtone |
| `carlink_tel_out` | Audio/Sink | mono, telephony rate | telephony stream output | HFP downlink link only |
| `carlink_car_mic` | Audio/Source | mono, telephony rate | telephony stream input | consumed by HFP uplink link only (later: voice assistant) |

Routing rules are applied by the shell with explicit PipeWire metadata/links (`target.object` on the stream node or a WirePlumber rule keyed on `application.name`/`application.process.binary`):
- `librespot`/`Spotify` → `carlink_media`; Chromium → `carlink_media`; Waydroid → `carlink_nav` when the foreground Android app is a navigation app, else `carlink_media`; Piper → `carlink_nav`.
- When no CarPlay session exists the sinks still exist (null sinks) so apps do not stall or crash.

### 7.3 Focus

One "media owner" at a time (Spotify or a browser tab). Starting playback in one pauses the other: Spotify through `Spirc::pause()`, Chromium through DevTools (`Runtime.evaluate` calling `pause()` on media elements) or MPRIS (`org.mpris.MediaPlayer2.chromium.*` on the session bus, `Player.Pause`). Calls pause both. A video that is started on the page itself counts from the moment it is heard.

---

## 8. Processes and startup

| Unit (user services unless noted) | Purpose | Starts after |
|---|---|---|
| `bluetooth.service` (system) | BlueZ | — |
| `gpsd.socket/.service` (system) | Location | — |
| `NetworkManager.service` (system) | Wi-Fi | — |
| `waydroid-container.service` (system) | Android container (only if Waze/Waydroid is enabled) | — |
| `pipewire`, `pipewire-pulse`, `wireplumber`, `obex` | Audio, HFP, PBAP | user session (linger) |
| `carlink-sender` | CarPlay link (other specs) | pipewire |
| `carlink-shell` | Compositor; spawns launcher, Chromium, Waydroid session | sender (or same process) |
| `carlink-apps` | Phone (HFP/PBAP), Spotify, navigator backend, Valhalla client, settings, HTTP server on `127.0.0.1:8080` for the project's web UI parts | pipewire, shell |
| `valhalla` | Routing on `127.0.0.1:8002` | — |

Target: launcher visible on the car screen ≤ 25 s after power (Pi 5 cold boot ~15–20 s to user session; **UNCONFIRMED** on this image). Waydroid adds 20–40 s and is started lazily on first use or in the background after the launcher is up.

Power loss is the normal shutdown (ignition off cuts the USB port): every persistent file is written atomically (write temp + fsync + rename); consider an overlay/read-only root with a small writable data partition. Waydroid's data image and the Chromium profile are the most corruption-prone; keep them on the data partition with `commit=5` ext4 and accept occasional profile reset.

---

## 9. CPU and memory budget (Pi 5, 4× A76 @ 2.4 GHz, 8 GB)

Estimates, all **UNCONFIRMED** until measured; they exist to set expectations and test thresholds.

| Load | Cores (of 4) |
|---|---|
| Sender software H.264 encode, ~1920×720 @ 30 fps, low-latency preset | 0.8–1.5 |
| Compositor + GLES composition + readback | 0.2–0.4 |
| Chromium YouTube 720p30 H.264 software decode + page | 0.6–1.0 |
| Waydroid idle / Waze navigating (GPU-accelerated) | 0.2 / 0.6–1.0 |
| librespot decode + PipeWire | < 0.1 |
| HFP bridge, gpsd, navigator loop | < 0.1 |

Worst realistic mix while driving (encode + Waze + Spotify + call) fits. YouTube + Waze + encode at once is over budget and is prevented by policy anyway (YouTube is parked-only; when parked, Waze can be paused/hidden). Throttling: active cooling is mandatory in a hot dash (Pi 5 throttles at 80–85 °C). Memory: Waydroid 1.5–2.5 GB, Chromium 0.7–1.5 GB, everything else < 1 GB — fine on 8 GB. Power: the car's USB data port supplies far less than the 5 A a Pi 5 wants; see the power spec — relevant here only as "USB-A peripherals (GPS dongle, optional BT dongle) must total well under 600 mA".

---

## 10. Test plan (acceptance per feature)

1. **GPS**: `gpsfake` track → gpsd → navigator arrow moves; with real receiver, fix within 60 s outdoors; clock corrected from GPS with Wi-Fi off.
2. **Navigator**: route request to Valhalla returns in < 1 s for a 50 km route; prompts spoken at configured distances; off-route reroute within 5 s.
3. **Waze spike**: criteria in 1.3.9.
4. **Spotify**: first-time login via Zeroconf from the iPhone; reboot → reconnects from cache without interaction; play/pause/next from screen and steering wheel; "Bronco" visible in the phone's Spotify device list; pauses on call and resumes.
5. **YouTube**: plays 720p without dropped frames > 5 % while the encoder runs; surface replaced by the placeholder within one frame when simulated speed > threshold; no speed source → placeholder.
6. **Calls**: pairing with numeric comparison; auto-reconnect after boot ≤ 20 s with phone in range; incoming call shows name from PBAP; answer/decline/end from screen and wheel keys; both RMS meters non-zero during a call; far end reports no echo; outgoing dial; call waiting swap; phone-side route change to "iPhone" handled; call survives app restart (heartbeat) and car ends telephony mode ≤ 8 s after a crash.
7. **Wi-Fi**: joins Starlink SSID at boot; shows offline until connectivity = full; all apps recover without restart when internet appears 5 minutes after boot; data counter matches router's figure within 10 %.
8. **Shell**: Chromium and Waydroid both map inside their slots at the car's resolution; touch lands within 2 px; 30 fps steady; call overlay appears above every app.

---

## 11. Open items (all UNCONFIRMED, ordered by risk)

1. Waze in Waydroid on Pi 5/Trixie: GPU acceleration with V3D 7.1, Google Play certification flow still accepted, Waze accepting a mock location, usable frame rate.
2. PipeWire native **HF-role** behavior with a current iPhone (SLC stability, mSBC on the Pi 5 on-board controller, SCO routing over HCI), and the exact node names/classes/ports created for the phone.
3. Whether SYNC 4 offers a CarPlay `telephony` audio format with input (the only route to the car microphone), and whether it applies its own echo cancellation on it.
4. Whether SYNC 4 passes vehicle GPS and speed/gear over iAP2 to the "phone" (decides if a USB GPS is needed and how strong the parked gate is).
5. Widevine availability for Chromium on Pi OS Trixie arm64 (only matters for the Spotify Web Player fallback).
6. Current Spotify restrictions on development-mode Web API apps and on librespot logins (login5 errors reported in 2026).
7. Config keys for the PipeWire telephony D-Bus service (system-bus / oFono-compat mode) and presence of `ofono` in Trixie.
8. `youtube.com/tv` user-agent acceptance and touch behavior.
9. Chromium text-input protocol version vs. what Smithay offers, for the on-screen keyboard.
10. Starlink router behavior when offline/unactivated (redirect vs. plain failure) and its cold-start time.
11. Waydroid window `app_id`, bridge subnet, audio stream name, soft-keyboard behavior.

## 12. Sources

Web (accessed December 2026)
- Waydroid docs: https://docs.waydro.id/ , https://docs.waydro.id/faq/google-play-certification , https://docs.waydro.id/llms-full.txt
- Waydroid on Pi 5 walkthrough: https://pimylifeup.com/raspberry-pi-waydroid/
- Waydroid location threads: https://trisquel.info/gl/forum/how-share-device-location-waydroid , https://forum.zorin.com/t/waydroid-problems-with-location-services/38207
- Waze on Pi threads: https://www.waze.com/discuss/t/waze-and-raspberry-pi/226199
- KonstaKANG Pi 5 Android builds: https://konstakang.com/devices/rpi5/ , https://konstakang.com/devices/rpi5/AOSP16/
- Trixie Pi graphics stack: https://fosdem.org/schedule/event/BMFQSE-raspberry-pi-gpu-drivers-from-bookworm-to-trixie
- librespot releases: https://github.com/librespot-org/librespot/releases
- Widevine on arm64: https://www.omgubuntu.co.uk/2026/07/chrome-arm64-linux-available/amp , https://manpages.debian.org/trixie-backports/widevine-installer/widevine-installer.1.en.html , https://github.com/xesco/pivine
- Pi 5 video decode: https://www.jeffgeerling.com/blog/2024/can-raspberry-pi-5-handle-4k/ , https://www.tomshardware.com/raspberry-pi/tested-os-update-solves-raspberry-pis-age-old-youtube-frame-rate-problem
- PipeWire telephony API: https://github.com/PipeWire/pipewire/blob/master/spa/plugins/bluez5/README-Telephony.md
- WirePlumber Bluetooth configuration: https://pipewire.pages.freedesktop.org/wireplumber/daemon/configuration/bluetooth.html
- PipeWire properties: https://docs.pipewire.org/page_man_pipewire-props_7.html
- HFP on a Pi with oFono: https://sipfront.com/blog/2025/03/automating-calls-on-real-mobile-devices-with-bluetooth-hfp-on-a-raspberry-pi/
- iPhone mSBC alignment: https://developer.apple.com/forums/thread/817800
- bluez-alsa HFP notes: https://github.com/arkq/bluez-alsa/wiki/Using-BlueALSA-with-HFP-and-HSP-Devices
- gpsd JSON: https://gpsd.gitlab.io/gpsd/gpsd_json.html
- Starlink plans: https://www.starlink.com/service-plans , https://www.notebookcheck.net/Starlink-intros-100-GB-Roam-plan-with-free-unlimited-low-speed-data.1204378.0.html

Reference projects (read-only; facts only, no code reuse)
- `orangecar/app/README.md` — feature list: car GPS over iAP2 → gpsd, Valhalla + MapLibre navigator, Chromium kiosk with DevTools, phone calls over the CarPlay telephony stream.
- `orangecar/app/src/services/phone/car.rs` — call/ring heartbeat (3 s) and watchdog (8 s) between app and sender.
- `orangecar/app/src/services/phone/audio.rs` — call audio pumping, 20 ms frames, RMS meters, runtime-dir pitfall.
- `orangecar/carplay/src/stream/call.rs` — telephony stream is the only route to the car microphone; virtual microphone source; alert stream for ringing.
- `orangecar/carplay/src/airplay/carplay_session.rs` (lines 1344–1429) — media and telephony audio formats and selection from `/info` `audioFormats`.
- `orangecar/app/src/main.rs` (around line 2603) — telephony HID keys from the car.
- `DiPlay/shared/src/main/java/com/shilapi/xcertplay/transport/Iap2LocationClient.kt`, `VehicleSpeedNmea.kt` — existence of iAP2 location and vehicle-speed NMEA handling (not analyzed here).
