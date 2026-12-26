# carlink architecture

carlink turns a Raspberry Pi 5 into the "iPhone" of a wired CarPlay connection. The Pi plugs into
the CarPlay USB port of a 2022 Ford Bronco (SYNC 4), presents the USB identity of an iPhone, takes
the USB host role when the car asks, runs iAP2 and a CarPlay (AirPlay) session in the phone role,
and streams its own UI to the factory screen. Touch, steering-wheel buttons, the car microphone
and the car speakers all work through that session.

This document is the contract between the crates. The specifications it implements are in
`docs/spec/01..09`. Everything those specs mark UNCONFIRMED for SYNC 4 is a configuration knob
(section 8) with first-contact logging, because nothing here has run in the truck yet.

Contents: 1 processes, 2 crates, 3 data flows, 4 `carlink-core`, 5 per-crate public API,
6 `carlinkd` wiring, 7 threading / latency / RAM, 8 configuration, 9 build rules,
10 first-drive test plan, 11 known gaps.

---

## 1. Processes

```
                         Raspberry Pi 5 (Raspberry Pi OS Trixie, arm64)
 ┌──────────────────────────────────────────────────────────────────────────────────────┐
 │ system services (not ours): BlueZ, PipeWire + WirePlumber, NetworkManager, labwc      │
 │ (headless, WLR_BACKENDS=headless), waydroid-container, optional gpsd                  │
 │                                                                                      │
 │  carlinkd (Rust, one process, tokio)                 carlink-shell (Rust, egui)       │
 │  ┌────────────────────────────────────────────┐      ┌─────────────────────────────┐ │
 │  │ usb ─ iap2 ─ airplay ─ media               │ JSON │ launcher, search + keyboard, │ │
 │  │ apps ─ phone ─ vehicle ─ assistant         │◄────►│ now playing, call, assistant │ │
 │  └────────────────────────────────────────────┘ lines│ overlay, pairing, settings   │ │
 │      │ spawns / drives                        127.0.0.1 └───────────┬───────────────┘ │
 │      ▼                                                             │ Wayland client   │
 │  pw-cat, pw-link, pw-cli   Chromium (kiosk, CDP)   waydroid shell  ▼                  │
 │                            └──────────────┬────────────────┘   labwc headless output  │
 │                                           └── Wayland clients ──►  (captured by       │
 │                                                                     carlinkd/media)   │
 └───────┬──────────────────────────────────────────────────────────────────┬───────────┘
   USB-C │ one cable: 5 V in, USB 2.0 data (device, then host)       Wi-Fi  │  Bluetooth
         ▼                                                                   ▼
   Ford SYNC 4 (screen, touch, speakers, microphone, GPS)        Starlink AP │ iPhone (HFP, PBAP)
```

Two of our own processes:

* **`carlinkd`**: the daemon. Owns the USB link, iAP2, the CarPlay session, capture and encode,
  audio, the apps, the phone, vehicle data, the assistant and the phone-facing HTTP API.
* **`carlink-shell`**: the UI. A normal Wayland client of labwc (and a normal desktop window on
  Windows for development). It holds no state the daemon cannot replay and no secrets.

A crash of the shell does not drop the CarPlay session; a crash of the daemon does (systemd
restarts both). Third-party programs (Chromium, Waydroid, `pw-*`) are separate processes that the
daemon supervises. Non-Rust configuration (device-tree overlay, systemd units, setup script,
labwc and NetworkManager snippets) lives in `deploy/`.

---

## 2. Crates

```
                              carlink-core
        ┌──────────┬──────────┬────┴─────┬──────────┬──────────┬───────────┬──────────┐
   carlink-iap2 carlink-usb carlink-airplay carlink-media carlink-apps carlink-phone carlink-vehicle
                                                                              carlink-assistant
        └──────────┴──────────┴──────────┴─────┬────┴──────────┴───────────┴──────────┘
                                            carlinkd                      carlink-shell (core only)
```

**Dependency rule: every library crate depends on `carlink-core` and on no sibling.** They meet
only through core types, core traits and channels, and `carlinkd` is the only crate that sees
them all. This is what lets the crates be built in parallel and checked one at a time.

| Crate | Kind | Implements | Spec |
|---|---|---|---|
| `carlink-core` | lib | shared contract (section 4) | all |
| `carlink-iap2` | lib, sans-IO | link layer, control-session codec, phone-role bring-up, location and vehicle status | 02 |
| `carlink-usb` | lib + `carlink-probe` bin | iPhone gadget (configfs + FunctionFS), ep0 requests, role switch, nusb host transport, userspace CDC-NCM to TAP | 01, 05 §1-2 |
| `carlink-airplay` | lib | mDNS, RTSP, bplist, pairing, modes arbiter, screen and audio streams, HID, timing, `SpeechAudio` | 03, 07 §3-7 |
| `carlink-media` | lib | Wayland capture, RGB to I420, encoder trait, uinput touch, `pw-cat` audio, resampling, `LocalAudio` | 05 §3-4, 06 §7 |
| `carlink-apps` | lib | Waydroid, YouTube over CDP, Spotify, destination router, geocoders, HTTP API + web page | 06 §1-3, 09 |
| `carlink-phone` | lib | BlueZ agent, HFP call control, PBAP, call-audio bridge | 06 §4 |
| `carlink-vehicle` | lib | NMEA parsing, iAP2 status conversion, ELM327, gpsd, range estimates | 02 §6.2-6.3, 06 §1.2 |
| `carlink-assistant` | lib | OpenAI transcription / Responses / TTS, voice session, MCP server + bridge, tools | 07 §7, 08 |
| `carlink-shell` | bin | the on-screen UI | 06 §6, 09 §4 |
| `carlinkd` | bin | wiring, supervision, shell IPC server | - |

---

## 3. End-to-end data flows

### 3.1 Boot to picture

```
power on ─► systemd ─► carlinkd
  usb     CLEANUP ► BUILD (configfs, 4x FunctionFS) ► PRESENTED ► CONFIGURED
          car: SET_IDLE, HID report descriptor, C0/53 ─► 01 00 00 00, 40/40 ─► ACK
          car: 40/51 wValue=1 ─► ACK, write role-switch marker, wait ack_to_host_delay_ms
          SWITCHING: unbind UDC, role := host ► car enumerates as FF/F0/00 + CDC-NCM
          HOST: claim iAP2 bulk pair (nusb) + NCM interfaces; TAP "carlink0" up
                 └─► UsbEvent::HostUp { iap2: BytePipe, net: NetLink }
  iap2    detect FF 55 02 00 EE 10 ► SYN/ACK ► identification (reject 0x4301 by default)
          ► authentication (the car proves itself; we need no MFi chip) ► Ready
          ► StartLocationInformation, StartVehicleStatusUpdates
                 └─► Iap2Event::Ready, then Nmea / VehicleStatus / CarPlayStart events
  airplay netif sysctls (no DAD), fe80 address ► advertise _carplay-ctrl._tcp, browse _airplay._tcp
          ► trigger (0x4301 hint | /ctrl-int/1/connect | self-start) ► timing socket ► TCP
          ► SETUP (profile A; on refusal pair-setup PIN 3939 / pair-verify, profile B)
          ► GET /info ► event channel ► keepalive ► RECORD ► modesChanged
          ► SETUP screen (110) ─► VideoRequest::Start { display }
  media   labwc output resized to the car's display ► capture ► I420 ► H.264
          ► EncodedVideo::Config, IDR, frames ─► airplay packetizer ─► car screen
  shell   ShellEvent::Display ► lays out for the car's pixels and millimetres
```

Without a car all of them have the standby size, the one of the last car (`last_screen`). The compositor
and the shell outlive the daemon, so at its start the daemon sets the output (`run_video`) and tells the
shell; Android gets the same size. A car of that size then changes nothing.

`usb.power.defer_heavy_work` keeps capture, encoder, Chromium and Waydroid stopped until `HOST`,
so the Pi draws as little as possible while the car may dip VBUS (section 10, test 1).

### 3.2 Touch and buttons

```
car ─ event channel POST /command hidSendReport ─► airplay::hid (descriptor-driven decode)
    ─► InputEvent::Touch ─► mpsc ─► media::InputInjector ─► uinput MT device ─► labwc ─► focused client
    ─► InputEvent::Button / Knob ─► injected as keys, and CoreEvent::Button on the event bus
    ─► requestSiri {siriAction} ─► airplay::VoiceButton (gesture decoder) ─► InputEvent::Voice
       ─► carlinkd ─► assistant trigger channel
```

Touch never crosses the shell IPC: latency matters and every client (shell, Chromium, Waydroid)
must receive it the same way.

### 3.3 Media audio

```
Spotify (librespot) / Chromium / Waydroid ─► PipeWire sink "carlink_media" (null sink, 48 kHz stereo)
   ─► pw-cat --record on its monitor ─► PcmChunk ─► airplay MainAudio (type 100, media) ─► car speakers
navigation prompts ─► sink "carlink_nav" ─► AltAudio (type 101), mixed by the car over media
ringtone / chimes  ─► sink "carlink_alert" ─► MainAudio alert
```

One MainAudio stream exists at a time. `airplay::AudioStreamManager` owns it; priority is
telephony > speech > alert > media (`AudioStreamKind::main_audio_priority`). When a higher kind
opens, the manager tears media down, publishes `CoreEvent::MediaInterrupted(true)` (the apps
pause their players), and restores it afterwards with `MediaInterrupted(false)`. When the car takes
MainAudio for its own sound for more than 1 s, `CoreEvent::CarSound(true)` pauses them in the same way.
A shorter borrow, a chime say, leaves them running. A voice turn or a call under the radio changes
nothing in that. What the driver asks a player for meanwhile (`focus::Wishes`: play, resume, pause, the
phone) wins: nothing that was paused goes on over it. An alert opens
on sound only: silence in its sink never takes the music away.

**Prompts without a media stream.** Waze plays into `carlink_media`, like the music. While the car
or a call has MainAudio and guidance is active, a sound there that begins after 500 ms of silence is
taken for a prompt and goes out as AltAudio, for 12 s at most: what lasts longer is music. During a
turn of the assistant nothing is sent. A prompt in the first moments of the radio is lost: until the
music has stopped the two cannot be told apart. That needs a sink of Android's own. Whether the car lowers its radio for AltAudio is UNCONFIRMED.

**A video and the music.** Whatever starts last plays. `carlink-apps/src/video_sound.rs` has a small
script in the YouTube page that reports when a video starts to be heard: a tap, a Short, the next video,
or sound that is turned on. That pauses Spotify and makes the phone give way; the phone is muted at once
and paused as below. Muted previews count as silence. After the video nothing goes on by itself. A page
that does not report is followed by the status that `carlinkd` asks for. The Spotify app in Android is
not stopped by a video. One start does not count: music of the phone that was asked to move here before
the video began, and arrives after it, is paused and stays so (`Wishes::moves_since`).

**After a hole.** Music and calls play with a small lead. Where the sound runs out it fades, and it
goes on when the lead is there again. What stays more than 80 ms above the lead for 3 s is cut out
with a cross-fade, so that one stall does not leave all that follows late. Replies of the assistant
are never cut.

**Phone.** What the phone plays over Bluetooth (A2DP) arrives as a PipeWire node that is linked to
nothing. `carlinkd/src/phone_sound.rs` captures it and writes it to `carlink_media` while the phone
is the player. The phone becomes the player when sound can be heard, never by its state alone: while
it steers Spotify on this device it names the same song and may stream silence. It then stops
Spotify and YouTube. An app that starts here takes over at once: the phone is muted, and paused
(AVRCP) only if it still sounds after 2 s, because a pause could stop the song it steers. While the
phone is the player, now playing and the play and skip keys are those of the phone. The assistant
pauses it; for a call it pauses itself.

### 3.4 Voice button to assistant

Two routes serve the button. **Live** (`assistant.backend = "live"`, the default) is one
speech-to-speech session that delegates thinking and tools to `gpt-6-luna`. **Pipeline** is the
automatic fallback: transcription, Responses, text to speech. Preparing, Opening and Closing are the
same for both.

```
long press on the wheel ─► SYNC 4 ─► requestSiri 1/2/3 ─► VoiceTrigger::{Prewarm, Activate, Release}
assistant::VoiceSession (spec 07 §7.3):
  Preparing  guards (session up, no call, key present, daily budget left); pause media
  Opening    SpeechAudio::open(Assistant) ─► airplay: TEARDOWN media, modesChanged (speech, MainAudio),
             SETUP type 100 audioType "speechRecognition" input:true ─► SpeechStream { mic, speaker }
             live: meanwhile connect assistant.live.url and send session.start (spec 08 §3.3)

  -- live -------------------------------------------------------------------------------------
  Conversing earcon; mic PcmChunk ─► resample to assistant.sample_rate ─► the Live WebSocket
             delegation {type: "responses"} runs assistant.responses.model with its reasoning effort,
             instructions, web_search and our function tools; function_call ─► ToolBridge (policy,
             timeout) ─► CarTools ─► function_call_output on the same socket. The model may talk
             while a tool runs.
             reply PCM is held until the user has been quiet for assistant.vad.end_silence_ms
             (local energy VAD), then ─► resample ─► SpeechStream.speaker

  -- pipeline ---------------------------------------------------------------------------------
  Listening  earcon; mic PcmChunk ─► resample to assistant.sample_rate ─► WebSocket
             wss://api.openai.com/v1/realtime?intent=transcription  (model gpt-live-transcribe)
             input_audio_buffer.append ... ; end of turn = button release (push to talk)
             or assistant.vad.end_silence_ms of quiet by the local energy VAD (the model has no
             server VAD) ─► input_audio_buffer.commit
             ─► ...input_audio_transcription.delta / .completed ─► user text
  Thinking   POST https://api.openai.com/v1/responses  (model gpt-6-luna, stream)
             tools = function tools generated from the MCP tool list + hosted web_search
             function_call items ─► ToolBridge (policy, timeout) ─► rmcp client ─► in-process
             rmcp server CarTools ─► core service traits ─► function_call_output ─► next round
  Speaking   reply text, sentence by sentence ─► TTS ─► PCM 24 kHz ─► resample ─► SpeechStream.speaker
             ─► airplay RTP ─► car speakers; SpeechControl::set_direction(Speaking)

  Closing    SpeechControl::close ─► TEARDOWN, modesChanged back, media SETUP, resume media
```

**Fallback rules** (`assistant.live.fallback_to_pipeline`, default on). The same button press is
served by the pipeline, on the speech stream that is already open and with the microphone audio
buffered since the earcon, when before the first reply audio:

* the session is not started within `assistant.live.start_timeout_ms` (4 s), or the connection fails;
* the server answers the start with an error (unknown model, `responses_validation_failed`,
  no access, quota);
* the session ends with an error.

A rejected model or configuration (not a network failure) keeps the pipeline for 10 minutes, or
until the key file changes or the daemon restarts, so the owner does not wait for a known failure on
every press. An error after the first reply audio ends the session with a spoken or shown message:
replaying the turn could run a tool twice. For the same reason nothing falls back once a tool with an effect has run.
With the switch off a failed start is reported and nothing else is tried.

**Holding the reply** (`assistant.live.hold_reply_until_quiet`, default on). The owner wants 2 s of
quiet before he counts as finished; GPT-Live has no such setting (`speech_eagerness` only biases it).
So its audio is buffered, not played, until the local VAD has heard `end_silence_ms` of quiet. If the
user goes on speaking while a reply is held, that reply is dropped. Cost: the first reply is never
heard sooner than 2 s after the last word, and usually no later, because the model works meanwhile.

**Speaking while it works.** Words are never lost, actions are thought over. When the user speaks
again before a request is answered, replies still play and lookups go on, but an action that has not
started is refused once (`kind: "user_spoke_again"`, with the new words), so that the model repeats
it after an addition and leaves it after a correction.

**Budget.** The assistant estimates its cost from `[assistant.pricing]`, keeps the totals in
`assistant.usage_path` and refuses new sessions, with a short notice, once
`assistant.daily_budget_usd` (2.00) is reached; a running session is finished. 0 means no limit.

`AssistantUiState` is published on the event bus at every step and shown by the shell overlay.
The on-screen microphone button (`ShellCommand::Assistant`) produces the same triggers.

### 3.5 Phone call

```
iPhone ─ Bluetooth HFP ─► BlueZ + WirePlumber (Pi is the hands-free unit)
phone::CallControl (org.pipewire.Telephony or oFono over zbus) ─► CallState ─► CoreEvent::Call
on Dialing / Alerting / Active:
   SpeechAudio::open(Telephony) ─► airplay telephony stream (duplex, preempts media and speech)
   LocalAudio::capture(HFP source of the phone) ─► resample ─► SpeechStream.speaker   (far end ─► car)
   SpeechStream.mic ─► resample ─► LocalAudio::playback(HFP sink of the phone)        (car mic ─► far end)
on Idle: close the stream; media resumes. Incoming ring: alert sink + call screen in the shell.
```

### 3.6 Destination entry

```
on screen:  shell search box + own keyboard ─ ShellCommand::Suggest ─► Navigator::suggest (geocoder,
            biased to the car position) ─► ShellEvent::Suggestions ─ tap ─► ShellCommand::Navigate
from phone: iOS Share Sheet shortcut or the Pi-served web page
            ─► POST http://fordpilink.local:8787/api/v1/destination  (bearer token from pairing)
            ─► apps::http ─► parse text / share URL (expand allow-listed short links)
both:       ─► apps::DestinationRouter ─► Navigator::navigate ─► arrival policy
            ─► root helper: start the app if it does not run, wait until it is in front, then send the
               link once with `am start` (no `-W`) via `waydroid shell` ─► `opened` or `opening`
            ─► `CoreEvent::Foreground` once the app is in front; recents persisted atomically
pairing:    Settings ─ ShellCommand::Pairing(StartHttpPairing) ─► QR link and 6-digit code for 300 s
            ─► POST /api/v1/pair (proof of the QR secret, or the code) ─► token (only its SHA-256 is stored)
setup page: QR link ─► key derived on both sides ─► sealed POST /api/v1/setup/<action>
            ─► keys, Spotify, paired browsers, Bluetooth pairing (crates/carlink-apps/README.md)
```

### 3.7 Vehicle data

```
iAP2 0xFFFB NMEA ($GPGGA, $GPRMC, $PASCD speed+gear, $GPHDT) ─► Iap2Event::Nmea ──────┐
iAP2 0xA101 range / temperatures ─► Iap2Event::VehicleStatus(Iap2VehicleStatus) ──────┤
CarPlay /info (name, model, firmware, night mode, ...) ─► CarInfo, NightMode ────────┤
ELM327 on USB-A (fuel level 2F, speed 0D, RPM 0C, coolant 05, voltage 42, ...) ─────────┼─► vehicle::VehicleHub
gpsd TPV (optional USB GNSS) ───────────────────────────────────────────────────────┘      │ parse, convert, rank
                                                                                             ▼
                                      VehicleBus (tokio watch<VehicleState>, per-field source + timestamp)
          ┌──────────────────────────┬──────────────────────────┬─────────────────────────┬───────────┐
   Navigator (bias, fuel radius)  assistant get_vehicle_state  shell status + motion gates  NMEA FIFO ─► gpsd
                                                                                           ─► Waydroid mock location
```

**The direction of the car.** A map turns with the car only when a position has a bearing. The sentences of
the car have none while it stands, so `location/heading.rs` gives every position the direction of the last
move and keeps it in `<data_dir>/heading` over a restart. It is where the car points: in reverse the course
is turned round, by the fresh gear, or, when that is not known, by the last direction while the car is slow. Our app in Android (`TestProvider`) sends it on `gps`
and `fused` with its error, also for a position that it repeats. Only the backup way without our app
(`cmd location`) has no field for it.

### 3.8 Operating Waze and Google Maps by voice

```
assistant tool (report_road, add_stop, remove_stops, route_options, choose_route, route_preferences,
turn_map_with_car, trip_progress, cancel_navigation)
  ─► Navigator (apps::NavigationService): one operation at a time, 35 s at most
       Waze:        waze.rs (the driver) ─► AppScreen ─► app_link.rs, TCP 2948 on the Waydroid bridge
                      ◄─ our app in Android connects out, hello with token
                    ScreenService (accessibility) ─► looks at Waze and presses its buttons
                    TurnListener (notifications) ─► turns.rs, the next turn; off unless nav.control.turns
                    PanelWatch (Waze's turn panel, only while Waze is in front) ─► turns.rs
       Google Maps: stops and roads to avoid: the route is fired again with Google's documented URL;
                    the state of the drive: its notification, else its screen
```

Waze has no interface for reports, stops and routes, so the driver looks at its screen, presses one
button, and looks again. It knows the buttons by a table of labels; `nav.control.waze_labels` corrects
the table without a new build. It presses nothing when two elements fit equally well.

* **Reports are seen by other people.** The assistant reads back what it would report and sends it only
  after a clear yes in the same voice session. The driver presses "Report" once, on the sheet of that
  kind only, and at most one report a minute. When it is not known whether a report went out, that is
  what the assistant says. A report has to be open within 12 s of the yes: later the car is somewhere
  else, and nothing is sent.
* **A new destination or a cancel ends an operation at once.** The driver is cut off from the screen, so
  it cannot press anything on the new route. Only a report whose second screen is open is waited for
  (11 s at most), because that screen sends itself. If Waze has a route already, the driver then answers
  its question about the new drive. The old route on the map does not count as an answer: without a
  question and without another drive the screen of the car says that Waze may ask.
* **An operation that the user interrupts, or that takes too long, takes no further step** but still
  closes in Waze what it has opened. The next one waits for that.
* **A stop** is made a name, an address and a position by the geocoder first. Waze is searched by name,
  and the address picks the result. If that leads to no place or to several, the position is opened by a
  link.
* **Waze comes to the front only when it has to**: not for the state of the drive when its notification
  has it. Google Maps comes to the front for that when the notification does not have it.
* **`NavStatus`**: a route started by hand becomes known at once from the live guidance
  (`nav.control.turns`), else when an operation sees it (without its
  destination). It ends when an operation finds no route, when a look before the next destination finds
  none, or 10 minutes after it was last seen. If no app is known to guide, a cancel says so.
* **Cancel** brings Waze to the front and presses its own Stop. When that does not work, the driver is told
  to stop the route on the screen of Waze: Waze is never ended for it. Google Maps has no other way and is
  stopped as an app.
* **A destination is sent once.** `opening` is no failure: the answer is `Started` with the reason "Waze is
  still opening", after 28 s at most, and the screen changes to the app only when it is there. A newer
  destination or a cancel ends a link that is still waiting to be sent. The same destination again while
  the first is on its way is not sent (`carlinkd/src/ipc.rs`).
* **Without the link** (older app, `mock_location` off, `mock_location_method = "shell"`,
  `nav.control.enabled = false`) navigation works as before, Google Maps still takes stops and roads to
  avoid, and everything else answers that it cannot be done.

Limits: only Waze takes reports and lists routes; Google Maps answers `NotSupported`. Waze takes one stop
per route. Google Maps gets the stops this service was told; one that the car has come within 250 m of is
taken as reached. Roads to avoid are a setting of Waze that stays, and for Google Maps they are kept
until the daemon restarts. Left or right is often only a picture in Waze and is then not said.

**Threat model**

* *What the accessibility service could do.* Android's accessibility permission lets an app read and press
  any window. The XML config with `packageNames` limits only the events Android sends, **not** what the
  service may read. The limit to `com.waze` and `com.google.android.apps.maps` for reading and pressing is
  a check in our own code before every look and act. Messages, accounts and Google Play in the same
  container are therefore protected by that check, not by Android. Password fields are never read.
* *Who can use it.* Every app in Android can reach the bridge. The app connects out, so it offers no port.
  It proves itself with a token of 32 random bytes that is new at each start of the daemon, compared in
  constant time and never logged. The port listens on the bridge address only and accepts only its
  subnet. A foreign app without the token gets nothing; it could hold connections and delay the link.
  The token is handed over as an extra of `am start-foreground-service`, so for a moment it is in an
  argument list that other users of the Pi can see. Apps in the container may see it too, unless its
  `/proc` is mounted with `hidepid`; nobody has checked that yet (test list in the README of
  `carlink-apps`). An app with the token could take the place of the link, get the typed names of stops
  and invent screens.
* *Only the app proves itself.* The daemon does not. While `carlinkd` is not running, another local
  program on the Pi could take port 2948 on the bridge address, get the token, and read and press Waze
  and Google Maps through the app. That needs code that already runs on the Pi. Apps in Android cannot
  take that address.
* *What the root helper adds.* One verb turns on one service, whose name is a constant in the helper, and
  leaves other services as they are. Another verb takes exactly that one out again and has the app forget
  its token. The daemon calls it once per start of Android when it runs without the link
  (`nav.control.enabled = false`).
* *What a screen can do to us.* The app's answers are bounded and cleaned; texts on a screen are data. They
  can make a button not match, but they cannot name one to press.
* *What leaves the Pi.* The assistant's service gets the results of a tool: route names and times, arrival,
  next street, the name of a stop and the places to choose from, each cut to 80 characters because other
  people can write them. It never gets a screen, a picture or a
  list of elements. Screens, typed text and places are not logged; logs have kinds, counts and times.
  `nav.control.diagnostic` (off) writes names, classes and flags of an unknown screen to one private file,
  and of the texts only those that equal a known label.
* The driver works by touching another company's app and can break with any update of it. Whether its terms
  allow that is for the owner to decide.

### 3.9 Going on with the last drive

`carlinkd::resume`, switch `general.pick_up` ("Pick up where I left off"). The power goes without
warning, so `<data_dir>/last_drive.json` (0600, replaced as a whole) follows the drive: app in
front, music, the last song of the built-in player, active route. The apps of the side bar are not in it: their places are a setting
(`shell.home`). A change is written at most every 3 s, the
position in the song every 30 s, the time of the route every 60 s. A damaged file is a normal
start. Its content is never logged.

After the car shows its first picture:

| From | What | Only when |
|---|---|---|
| 2 s | our own screen that was in front | nothing was touched, home is in front |
| 5 s | the last song of our own player, at its position (`MusicPlayer::pick_up`) | `general.play_at_start`; see below |
| 10 s | the Android app or YouTube that was in front; behind one of our own screens Waze | Android is on; no touch; no destination on its way; up to 2 min |
| 12 s | the card "Continue to ...?" (`ShellEvent::ContinueRoute`), for 60 s | the route is less than 2 h old, no route runs |

The music has a switch of its own, `general.play_at_start` ("Play music at startup", on), and does not need
`pick_up`. With only this one on, the file holds no app and no route.

- The last song goes on also when it was paused, or when the phone or a video played after it. Without a stored
  song the account's last one plays.
- It waits for the internet without a limit (a try every 3 s, after 90 s every 10 s; the player itself connects
  again at least every 10 s), and for the end of a call, the assistant and the car's radio. A touch does not
  stop it. The song counts only once it plays: `pick_up` answers `Denied` when Spotify itself answered and played
  nothing, and anything else is tried again. After three such answers it waits for the next connection to Spotify.
  For 3 minutes after the song began, a connection that is lost starts it again when it is back.
  Another wish for music does stop it (`carlink_apps::focus::Wishes`: play, pause, the phone, a video), and so
  does music that plays already.
- "Each start" is also a car that showed no picture for 2 minutes while the Pi stayed on. After a shorter gap the
  guard in `carlink-apps` goes on with what played.
- When only the daemon starts again, only music that was playing goes on, and not when the daemon ended right
  after a song began.
- The Spotify app in Android is never started from here. Was it in front, the built-in page opens.

- The Pi has no battery for its clock. The age of a route counts only with the time of the car's
  GPS or a clock that the network has set; it is waited for up to 3 minutes. Without it there is
  no card.
- All of Android has one window, so nothing is started behind an Android app that is in front.
- The tap that answers the card does not count as the driver taking over. Any other touch does, for the apps.
- A tap on Continue brings Waze to the front first and watches it for up to 15 s. When Waze guides by
  itself again, no second route is sent. The question that Waze itself may ask after a start is not
  known to the label table yet (UNCONFIRMED). The route stays in the file until it runs, 3 min at most.
- Every app is written down before it is brought back and struck out after a healthy minute. After
  two starts in a row that broke off in that time the apps are left out once. Their route is kept for
  the start after that, and the app in front until the driver touches the screen.
- When only the daemon starts again (same boot id), there is no card and nothing is started behind
  the screen.

### 3.9.1 Usual places

`carlink_apps::routine` (the thinking, without file, clock or network) and `carlinkd::places` (the car, the file and
the card). Switch `nav.suggest_places` ("Suggest places" in Settings, Places), on. Off ends learning and
suggesting within a second; what was learned stays until it is deleted.

*Drives.* Once a second: position, gear, the right time. A drive begins 150 m from where the car stood and ends after
ten minutes in P (20 without a known gear). A shorter stop belongs to the drive, also with the power off. The drive is
saved at its start, in P and every 3 min, so after a power cut the next start knows the end: where the car is then, or
the last saved point when it was moved. Points that no car can have reached are left out. Ends within 200 m are one
place; drives of less than 300 m are none.

*Time.* The Pi has no battery for its clock. Only `resume::Clock` counts (GPS time of the car, or a clock that the
network has set). A drive that began before that gets its time later; one without any counts for the place only, and
without the time there is no suggestion.

*The guess.* Each earlier drive speaks for its end by how much it was like this one: hour (75 min), weekday (0.4 for
another day of the working week, 0.1 for the weekend against it) and start. Newer drives of the same kind take the
weight of older ones; time alone halves it in 45 days. The first place is named only with 60 % of the weight, at least
three such drives on three days, and two of the last three going there; or when the drives of the last three such
weekdays all went to a place that belongs to that day. It is left out when the car is there, drives away from it or is
much further away than ever before. In the tests a new job is suggested within its first nine working days, and the
old one is silent after two.

*The usual way.* For each pair of places the squares of about a kilometre that the drives crossed. It serves the guess
and the words "On your usual way", which are said only while the car is on it. No route is chosen by it: Waze takes a
destination and finds its own way, and its link has no way to name one.

*The card* (`ShellEvent::PlaceCard`) comes when Waze or Google Maps came to the front, once the app has its picture
and nothing else goes on (1.5 s), after `may_have_route_in` has said no: the app in front shows its plain map, and the
other one, which nobody can see behind it, has no known route and no notification of one. The time and the position are waited for up to 3
min; 20 s after they are there it does not come any more, nor after a route that ran over the same map. Opening the
app never waits for it. While it is there Android takes no new map sharpness, which would hide it. It stays 20 s, comes twice in a drive at most, and not again after an answer. Go is
`Navigator::navigate` in the app that is open. Whether the car moves makes no difference.

*Names.* Home (where the car stands most) and Work (long stays on five working days in four weeks) are guesses until
the owner confirms them, by Go on the card or in the settings. With two homes there is none. Others: the owner's name,
or an earlier destination there; else the card says "your usual place". What is learned stays on the Pi. With
`nav.look_up_streets` ("Look up street names" in Settings, Places; **off** at first) a place can get the name of its
street: its rounded position is sent once to `nav.geocoder.nominatim_base`, only for places with three visits and no stay of four hours or more, more than 500 m from Home and Work, and only once Home is
known, so that neither of them is asked about.

*What is kept.* `<data_dir>/usual_places.json` (0600, replaced as a whole): the places with coordinates, names and
counts (80 at most), the drives between them with their local times (600 at most, a year at most), the squares of 40
ways, and the open drive with its last point. The file is not encrypted: who has the card can read it. "Delete learned
places" removes it. Its good copy (section 3.10) is the newest state only, without an older one beside it, and goes
with the file, some seconds after "Delete", as does a place that was deleted alone.
A route that runs is in `last_drive.json` until the next one.

*Who gets what.* Logs: that a card came, and how many others were on it. The car screen: names and distances in
steps of 100 m, no coordinates (`places::without_place`). The connection of the screen has no password, so a program
that runs on the Pi could ask for the same. Phones and the web page: nothing; such a destination
(`DestinationSource::Learned`) is not in the recents. The service of the assistant: names only, and only when the
driver asks (`usual_destinations`, or "take me to work"); a client of the MCP server gets none. Waze or Google Maps:
the destination, when Go is tapped.

### 3.10 Power cuts

The truck feeds the Pi through the USB-C cable and cuts it without a word, at the end of every drive. Nothing
can be saved after that, so files have to survive it, and what does not is mended at the next start.
**This lowers the risk and cannot take it away**, see "What remains" at the end of this section.

**What is written on the Pi, and what a cut in the middle does to it.** From our code and from how these
programs are known to write; nothing of it was tried by cutting the power of the Pi on purpose. "Copy" means the good copies
described below.

| What | How it is written | A cut in the middle | What we do |
|---|---|---|---|
| Our settings, phones, pairing with the car, known cars, destinations, Spotify's sign-in | new file, `fsync`, rename, `fsync` of the folder | the old or the new one is there | copy, for a fault of the card |
| Keys in `/etc/carlink/secrets`, `carlink.toml` | the same; `carlink.toml` as your editor does it | the same | copy |
| Last drive, heading, phone book, turn shapes, cost of the assistant, sharpness of the maps | the same | the same | no copy: they come again by themselves |
| Wi-Fi chosen on the screen (`wifi.json`) | the same | the same | no copy on purpose: it also lists networks that are only being tried, and an old list would remove one that works by now |
| Spotify's songs | nothing: the built-in player keeps no songs on the card, so there is no index either | - | - |
| Cookies of each Chromium profile (YouTube, sign-in window, Starlink, later ones) | SQLite, changed in place | SQLite takes the change back; pages that were lost can ruin it, and Chromium then begins an empty one: signed out | copy |
| Chromium's local storage, history, caches | LevelDB and others | the last entries are lost, rarely the whole store | no copy: a site that keeps its sign-in only there can ask again |
| Waze: sign-in, places, settings | SQLite, how carefully is not known | seen ruined once (its tiles) | copy, check before it opens, look while it runs (tiles) |
| Google Maps and every other app that you install, also later: `databases`, `shared_prefs`, `files/datastore`, cookies of its web pages | SQLite; settings with a `.bak` that Android takes back by itself | as above. Android's own class for databases deletes a ruined one and begins anew | copy of the small ones (4 MB, 256 kB for settings) |
| Their large files: offline maps, songs of Android's Spotify | the app's own way | the app loads them again, or you do | no copy |
| Android's accounts and keys (`accounts_ce.db`, `accounts_de.db`, `locksettings.db`, `persistent.sqlite`) | SQLite | every app would be signed out | copy |
| Android's other system files (`packages.xml` and so on) | new file and a spare one of its own | Android takes its spare one | no copy |
| Bluetooth pairings | new file and rename, by BlueZ | the old or the new one; a pairing from this very moment can be empty | copy |
| Wi-Fi networks (`system-connections`, `/etc/netplan`) | new file and rename, by NetworkManager | the same | copy |
| Journal of systemd | appended | the last seconds are lost; a damaged file is set aside and a new one begun | - |
| `/boot/firmware` (FAT) | only by the installer and by kernel updates | the worst place: the Pi may not start | nothing of ours writes there on a drive; the installer syncs before and after the rename and leaves a copy beside it |
| Our programs | by the installer | old or new, each file for itself: a mix of two versions is possible, run it again | its content is synced before it takes its name. Do not install in the truck |
| `apt` | by itself never (its timers are off) | can leave half-installed packages | do it at home |

**What was seen (proven).** On 25 December Waze drew its buttons and the car, and no roads and no route. Its
tile file `tiles_nt.db`, an SQLite database, was "malformed", and was written last in the second of a power
cut. With the file deleted Waze made a new one within seconds and kept its sign-in and its route. Android's
apps choose themselves how carefully they write; that Waze writes its tiles without waiting for the card is
a guess that fits.

**Mending at the start.** `carlink-intent heal-files waze` runs once for each start of Android, beside that
start (which takes about 30 s) and before the first app is opened, and again when Waze was stopped, so also
with "Restart" in the settings. It knows a fixed list of files (`carlink-intent/files.rs`):

| File | Kind | When it is damaged |
|---|---|---|
| `waze/maps/tiles_nt.db` | cache | removed; Waze loads it again |
| `user.db`, `waze_config.db` | sign-in, places, settings | the last good copy is put back; without one it stays |

* The files of an app are never opened with SQLite. They are copied with `-wal` and `-journal` into memory
  (`/run/carlink-db`), and `PRAGMA quick_check` looks at the copy: there SQLite finishes what the cut left
  open, as the app would. So a file that only needs that is not taken for a damaged one, and it is not changed.
* SQLite comes from the Python that Waydroid needs anyway. The check runs as the user of the app, not as root.
* Only SQLITE_CORRUPT, SQLITE_NOTADB, a page that `quick_check` complains about, or a file without a single
  table count as damage, and only when a second reading says the same. No Python, no time (12 s for all files)
  or any other error: `unknown`, and nothing changes. A file over 256 MB (32 MB for one with a sign-in) is `large`: it is
  not copied, never checked, and not asked about again.
* Nothing happens while a program of the app's user runs (`busy`).
* An answer that says nothing about the tiles (`busy`, `unknown`, an error) does not count as a check. It is made
  again, three times in all: while Android still starts, and right before Waze opens. Other apps do not wait for that.
* The `-wal`, `-shm` and `-journal` of a file that goes are removed first and written to the card, because a new
  file would take them for its own.
* The good copies are in `/var/lib/carlink-keep` (root, 0700) with the owner and the rights of the original. SQLite's
  backup makes them from the checked copy, at a start and in P (see below), and only when something changed. There are two of each: the last
  one (`user.db`), and an older one (`user.old.db`). The last one becomes the older one at the next change, but not when it is damaged or poorer: a
  table is gone or has lost all its rows, or less than half of the rows or pages is left. So a new file without a
  sign-in, which an app may make when it has lost the old one, never drives out the older copy. When the live file is damaged
  the last one is put back, and the older one when the card has damaged that too.
* A file that is missing is not put back, because Waze may have removed it itself, and its copies stay. They hold the owner's
  sign-in, never leave the Pi, and go when the folder of Waze is empty (its data was cleared) or belongs to another user (it was installed anew). When Waze itself is removed they stay, until `uninstall.sh --purge` or by hand. The damaged file is kept beside, once.
* **`ok` does not say that all of the map is right.** `quick_check` looks at how the pages hang together, not at what the values say. It does
  not find a flipped bit inside a picture or a text, a page that still has its old content where only values changed, or a whole
  lost page that holds the end of a large value. In a trial on a PC, with 500 values of 6000 bytes and one lost page of 4 KB, it said
  `ok` in 142 of 200 cases; a test shows which pages are found. How Waze lays out its tiles is not known. Such a map is not
  mended by itself, and such a sign-in file is kept as a good copy (the older copy goes at the change after that).
* When the map is gray and the log says `tiles=ok`, the tile file has to go by hand: stop Waze, remove `tiles_nt.db` and what is beside it, open Waze.
  *Proposal, not built:* a button "Load Waze's map again" in Settings under Apps, which does that. To remove the file by itself because it was
  written shortly before a cut would be wrong: Waze writes it on most drives, and without internet there would be no map at all.
* The good copy is from the last stay in P: what Waze changed after that is lost when the copy is needed.
* Google Maps has no file in this list, but its small files get the copies that every app gets (below). Which of its large files is only a cache is not known, so none is ever removed.
* UNCONFIRMED: where `user.db` and `waze_config.db` are (two places are tried, one that is not there says
  `missing`), that the user of an app has the same number outside the container, and the time all this takes on the Pi. The log
  line "the files of Waze" tells all three.

**Mending while it runs.** `map_care` lets the helper look at the tile file (`look-files`) 90 s after the start and every
10 min, with low priority. A file that has not changed since it was found whole is not copied again, so a card that
spoils a file nobody writes is found at the next start of Android only. Only the file counts: neither a line in a log nor the look of the map. A copy
made while Waze wrote says `changing` and counts for nothing. After two damaged looks 30 s apart Waze starts anew
when surely no route runs, and the file is mended on the way. With another screen in front Waze is only stopped, and the file is mended
at once, without opening it. With a route, or when nobody can tell, the car
screen says once "Waze's map is damaged. Restart Waze in Settings", and the rest waits for the end of the route.
After two such cures it stops: then the card is the likely fault. Only an answer `tiles=cured` is one; a stop that mended nothing
is tried again after 10 min, four stops in all. Whether the internet is there is not
asked: a damaged file stays damaged without it.

**Fewer damages.** `carlinkd::flush` writes the whole file system out (`syncfs`, on a thread of its own) when
the truck comes to a stand (every 30 s at most), when its gear goes to P, when the CarPlay session ends (both
again 4 s later, for what the apps write then), and before `carlinkd` gives the USB port back. There is no ignition
signal in the project; these are the nearest ones. An engine that is switched off right after P may be faster.
In P, and after a session has ended, nothing announces the cut. There it writes again every 6 s, but only while `Dirty` in `/proc/meminfo` is
256 kB or more, so that a truck that stands with nothing to do does not wear the card. Not while Android starts: the truck stands in P then
too, so this, and the good copies below, begin with the first drive, or 60 s after the first session. Less than that waits for the kernel, some 13 s at most.

**Bracing.** The owner chose gear P as the moment to be ready for the cut. P is only a hint: he may drive on at once. So we *brace*
in P, after the end of the CarPlay session, and when a truck that has told its motion tells nothing any more. Bracing
is the writing above and good copies, and it closes, pauses and slows no app and shows nothing.

* **In and out of P** costs nothing and piles nothing up. There is one piece of work at a time. The copies of another stay come 10 s after the last ones at
  the earliest, and whoever shifts into P again within 30 s gets the calm pace of the writing (6 s). With another gear the next piece does not begin; one that is at work ends by itself,
  mostly within 2 s and after 8 s at most (Waze: 12 s), with low priority (`nice` 10). A test shifts every one, two and three seconds for ten minutes.
* **On the road** the copies are made as well, every 5 min, because the power can also go there.
* Waze is asked for first and by itself (`keep-files waze`, every 5 s while we brace), then everything else (`keep-files others`, every 15 s).

**Good copies of everything else.** `carlink-intent/others.rs` finds the files, there is no list of apps: every package below Android's `data/app` (so also one that is
installed tomorrow), Google's services, every folder `chromium*` in `/var/lib/carlink`, every phone, every network, every key.

* Files that are not worth it are left out: names with `cache`, databases over 4 MB, settings over 256 kB, more than 150 files or 16 MB of one app (small ones first).
* One call begins nothing new after 2 s and the next one goes on, so the first copies of all apps take some stays in P. The same file is copied once in 60 s at most, and
  on average 32 kB are written in a second at most: a call that has written 5 MB begins no other file. A file without an answer (no time, an unknown error) is asked again after 5 min,
  so that some of them do not take the time of the others. Our own files come first. Where a call has stopped is noted on the card (`carlink-keep/next`), and the next one
  goes on there, also after a start: so short drives come to the last app too. A file that still has the sums below needs no check in a new drive either.
* Waze has a lock of its own, so that opening it never waits for the copies or checks of the others.
* A database that an app encrypts, or that a newer SQLite made, cannot be checked: `foreign`. It gets no copy and is never replaced, also not by a copy from before the update that
  changed it.
* A file up to 512 kB also gets the older copy.
* What the owner removes goes with its copies: a forgotten phone or network, a sign-out from Spotify, an app that was uninstalled. After "Forget" and
  "Delete" on the screen that is some 3 s later, else with the next call. What was there at the start is known from `heal-files start`. In an app
  a sign-out makes a file poorer, and then the copy with the sign-in stays until the next start or two. It only comes back when the file is ruined.
* Databases are checked as above. JSON has to parse, a pairing or a network needs a section, settings of Android a beginning and an end, and no text may have zeros in it. This finds what a cut leaves (nothing, zeros, half
  a file) and not a changed letter.
* The log and the answers only have numbers, because a file can be named after an account, a phone or a network.

**The checks at a start.** `carlink-mend.service` runs `heal-files start` before Bluetooth, NetworkManager and `carlinkd`: our files, keys, pairings, networks. It needs no Python and
has 2 s; systemd ends it after 4 s. `carlink-mend-later.service` runs `heal-files later` beside the start of the car's picture: the browser and Android, 20 s at most. Android starts some 12 s after `carlinkd`. Both are only
an order and no condition: when they fail, everything starts as it did before. A file that somebody has open by then stays as it is until the next start. Each file is judged alone, so the
damage of one app holds up neither the others nor the start.

Beside each copy are the sums (SHA-256) of the file and of the copy. A file that still has them is whole, and needs no SQLite: most files at most starts.

A network that comes back from `/etc/netplan` is used from the start after that one, because systemd has read that folder by then.

**How the copies are made.** The first two points are about Waze:

* It only reads the files of Waze, which goes on running, and it runs with low priority. A copy counts only when the file, its `-wal` and its
  `-journal` were left alone for 20 ms before it (the kernel tells times in steps) and until it was made, and when `quick_check` finds it whole; what Waze has not finished is not in it.
* Tests let the power go before each single change on the card, while a copy is made, while a file is mended, and again while that is mended: a whole copy is always left,
  and a good file never meets the `-wal` of the damaged one. They run on a PC and say nothing of a card that loses what it has confirmed.
* A file that has not changed since the last look costs one look at its size and time (kept in `/run/carlink-db`), without Python.
* A larger file waits longer after each copy: 128 kB are written in a second on average, so that the card is not worn.
* A file that has lost much (the rule of the older copy above) does not replace the good one while the truck is parked: `poorer`. The next start
  takes it and keeps the richer one as the older copy. The older copy changes once at most for each start of the Pi here, so it is not from some seconds ago.
* A truck that is switched off tells no gear any more. That counts as still parked, for the copies and for the writing above, until another
  gear or a drive is told.
* The tiles are not copied: they are large, only a cache, and Waze loads them again.
* Not covered: a cut in the middle of Waze's own write. For that there are the check at the start and these copies.
* UNCONFIRMED on the Pi: the time it takes, and that nobody sees it in the picture. The log line "good copies of the files of Waze" has `took_ms`.

`deploy/sysctl/90-carlink.conf` has the kernel write changed data after 10 s in place of 30 s.

*Not changed: ext4 `commit` (5 s).* It says how often the file system's own journal is closed. In the mode of the
Pi (`data=ordered`) only data of new blocks waits for that. A database is changed in place, and that data
follows `vm.dirty_expire_centisecs`. A shorter `commit` would cost writes and help nothing here; a longer one
would lose more new files.

**Our own files.** All of them go through `fsutil::write_atomic*`: a new file, `fsync`, rename, `fsync` of the
folder. Each reader takes an empty, cut or zeroed file for none (settings, last drive, heading, sign-in of Spotify, phones,
pairing with the car, phone book, tiles, cost of the assistant, turn shapes, USB serial). The size of the last screen was the one that
was written in place; it is not any more. Logs are appended with `fsync`, and a line that was cut off is ended first.

**A long life for the card.** It is an SD card (`SM128`), ext4 with `noatime` and a journal. What is written in an hour was *not measured*;
`power-check.sh` shows it per hour and per program. What can be said from the code:

| Who | At most | Why it is like this |
|---|---|---|
| Copies of the other files | 115 MB in an hour in P, if files change all the time; nothing when nothing changes | 32 kB a second; 60 s for one file; no caches |
| Copies of Waze's files | 128 kB a second in P, if they change all the time | they are the ones that were ruined |
| Last drive | 120 small files in an hour with music, estimated 5 MB with the file system's own part | position every 30 s |
| Writing everything out | hardly more than the kernel would write some seconds later | in P only from 256 kB on; a page that changes all the time is written more often |
| Journal of systemd | 200 MB on the card | now synced every 20 s and not every 5 s: each sync makes the file system write its own journal as well |
| Chromium, Android | not known | measure first |

For scale: 1 GB in an hour and two hours a day are 0.7 TB in a year. How much this card stands is not known.

*Proposals, not built:*

* **Chromium's cache in memory** (`--disk-cache-dir=/run/...` with a limit of 64 MB, possible today with `chromium_args`). Saves writes; but YouTube then loads its page and its scripts anew after
  each start, which the driver would see. Measure with `power-check.sh 300` and a running video first.
* **`data=journal` for ext4.** Then data in place goes through the journal too, and a cut leaves fewer torn files. It writes everything twice, and a wrong option at the root
  file system can keep the Pi from starting.
* **A card made for constant writing** ("high endurance" or industrial, some with protection against power loss), or an SSD.
* A read-only root or a partition of its own for the data: the strongest protection for the system itself, but a new layout of the card and a risk for the start.

**What remains.** Software alone cannot rule a damage out:

* A card can lose what it has confirmed, or damage neighbouring data when the power goes while it writes. No `fsync` helps there, and our copies are on the same card. For that only an image of the card at home helps.
* A cut may come at once after the stop button, before anything was written, and the last seconds before any cut are lost.
* A copy is from some seconds to some minutes before the cut. An app may not take an old sign-in any more and ask again.
* A damage that looks whole is not found (above).
* Everything here is tested on a PC only. The times on the Pi, the paths of Android's files, and that nobody sees it in the picture are UNCONFIRMED. `power-check.sh` tells the times and the files.

**What a small battery would add.** A battery board for the Pi 5 that tells when the power has gone, and holds for some 20 to 30 s: then the apps are ended in order, everything is written and the Pi shuts down
like any computer. That takes away the cut itself, in P and on the road, and with it nearly all of the above; only faults of the card remain. It would also carry the Pi over a short gap in the power, for example at the role
switch below. It needs a few lines that listen to its signal, and room and safe temperatures in the truck. It is the one real cure, and the software stays useful beside it.

**Why a restart of `carlinkd` ends in a power cut.** Seen each time in the truck; the step that does it is not
proven. From the code, a stop does this: `HostEnd::Shutdown`, then `role::revert_to_device`, which writes `device` to
the role knob and forces the controller out of host mode. For the truck the phone that was host is gone from the
bus. Then the gadget is taken down, the role is written once more, and the new process presents a new gadget
after some seconds. A `SIGKILL` only moves this: the start-up of the next process begins with the same revert. The
likely reading is that the truck ends the port when its host disappears, and takes the 5 V with it. (Spec 01,
section 9, has another car that cuts the power for a moment at the role flip.) A failed session that starts the next attempt goes
the same way.

What follows:

* Never restart `carlinkd` in the truck as a cure, and do not install with `--start` there. New programs wait for the
  next start of the truck. The compositor, the shell and Android can be restarted: they do not touch the port.
* Before a stop everything is written to the card, 2 s at most.
* *Proposal, not built.* A restart that keeps the port: a stop with a hand-over leaves the controller in host mode, without
  a write to the role knob, and the next `carlinkd` that finds itself host with the known car on the bus claims
  the interfaces again (`host::wait_for_car`, `host::open`), as `reclaim.rs` does after a short loss, and begins
  iAP2 with a new SYN. Open questions: whether SYNC 4 takes a new iAP2 link and CarPlay session without a new role
  switch, and whether closing the interfaces alone already makes it cut the power. First test, parked: stop the process with the role left as it is, and
  watch `EXT5V_V`. It touches the path every drive depends on, so it is not changed without that test.

---

## 4. `carlink-core`: the shared contract

Fully implemented and tested (`cargo test -p carlink-core`). Read the rustdoc of each
module; the summary below is what other crates may rely on.

| Module | Contents |
|---|---|
| (root) | `PRODUCT_NAME` = "FordPiLink": default of the CarPlay and iAP2 device names, the Bluetooth alias and the UI title |
| `config` | `Config` and every section struct (section 8); `Config::load / load_or_default / from_toml_str / to_toml_string / to_reference_file / validate / unknown_keys / load_secret / load_openai_key / motion`; `SafetyConfig::video_allowed / keyboard_allowed` |
| `secret` | `Secret` (no `Clone`, `Serialize` or `PartialEq`; `Debug`/`Display` print `[REDACTED]`; `expose()`, `hint()`, `from_file(path, enforce_mode)`), `SecretError`, `redact(&str) -> Cow<str>` |
| `error` | `CoreError`; `ServiceError { Unavailable, NotFound, InvalidArgument, Timeout, Denied, NotSupported, Backend }` (`Clone + Serialize`), `ServiceResult<T>` |
| `time` | `Stamp { mono_ms, unix_ms }`, `Stamp::now()`, `age_ms`, `is_stale`; `mono_ms()`, `unix_ms()` |
| `vehicle` | `VehicleState`, `Sourced<T> { value, source, at }`, `DataSource` (+ `rank()`), `VehicleSample`, `VehicleReading`, `GeoFix`, `FixQuality`, `Gear`, `MotionState`, `CarInfo`, `Iap2VehicleStatus`, `VehicleBus` |
| `media` | `PixelFormat`, `VideoFrame<'a>` (borrows pixels), `EncodedVideo { Config { sps, pps }, Frame { data, keyframe, pts_us } }`, `DisplayInfo`, `Rect`, `VideoRequest`, `AudioFormat`, `PcmChunk`, `AudioStreamKind` |
| `input` | `TouchEvent { contacts: Vec<TouchContact>, time_ms }`, `TouchPhase`, `Button`, `ButtonEvent`, `KnobEvent`, `SiriAction`, `CarCallCommand` and `CarHidMessage` (requests that arrive over iAP2), `VoiceTrigger { Prewarm, PrewarmExpired, Activate, Release { held_ms }, Cancel }`, `InputEvent` |
| `nav` | `NavApp`, `GeoPoint` (+ `distance_m`, `bearing_deg`), `Destination`, `DestinationSource`, `NavAction`, `NavRequest`, `NavOutcome`, `NavDelivery`, `NavStatus`, `ReportKind`, `RoutePreferences`, `RouteOption`, `RouteProgress`, `Place`, `PlaceSuggestion`, `PlaceQuery`, `FuelQuery` |
| `android` | `AndroidPhase { Off, Starting, Restarting, Up, Stuck }`, `AndroidStatus { phase, opening, drawing }`: how far Android is, and which of its apps is on its way |
| `patience` | `Patience`, `Say`: a failure that is tried again is info at first and a warning only when it lasts |
| `apps` | `AppId`, `AppInfo`, `MusicKind`, `MusicItem`, `MusicTarget`, `NowPlaying`, `MediaSource`, `VideoItem`, `VideoTarget`, `VideoStatus`, `SeekTo`, `CallState` (+ `waiting: Option<WaitingCall>`), `CallStatus`, `ContactsRead`, `Contact`, `PhoneNumber`, `PhoneLists`, `CallRecord`, `CallKind`, `SpotifyAccount`, `SignInState`, `SpotifyStatus`, `AssistantPhase`, `AssistantUiState`, `AssistantSpend` |
| `services` | traits `Navigator`, `MusicPlayer`, `VideoPlayer`, `Telephony`, `AppLauncher`, `VehicleDataSource`, `SpeechAudio`, `SpeechControl`, `LocalAudio`; `SpeechStream`, `SpeechRequest`, `SpeechKind`, `SpeechDirection`, `SpeechCloseReason`, `AudioNode`. Methods with a `NotSupported` default body: `Telephony::{reject_waiting, swap_calls, hang_up_all, read_lists}`, `AppLauncher::open_sign_in_page`, `LocalAudio::find_nodes_by_property`, `Navigator::{add_stop, remove_stops, route_options, choose_route, set_route_preferences, turn_map_with_car, report, progress}`, `AppLauncher::restart_all`, `MusicPlayer::restart` |
| `ipc` | `ShellCommand`, `ShellEvent`, `MusicCommand`, `VideoCommand`, `CallCommand`, `SpotifyCommand`, `PairingCommand`, `DestinationInput`, `PairingState`, `PairedDevice`, `SettingsSnapshot`; `encode_line`, `decode_line`, `LineBuffer`, `IPC_VERSION`, `MAX_LINE_BYTES` |
| `event` | `CoreEvent`, `EventBus` (broadcast), `LinkPhase`, `LinkStatus`, `ToastLevel` |
| `transport` | `BytePipe { rx, tx }` (+ `pair`), `NetLink { ifname, ifindex, mac }`, `HostReattach { generation, iap2, net }`, `CarPlayStartHint` |
| `shutdown` | `ShutdownHandle::new() -> (ShutdownHandle, Shutdown)`, `Shutdown::wait()`, `is_triggered()`, `never()` |
| `fsutil` | `write_atomic`, `write_atomic_private` (0600), `read_optional`, `append_line_synced`, `write_out` (the whole file system, `syncfs`) |

Conventions that hold everywhere:

* **Units** are metric inside (m, m/s, km, °C, L, kPa, V); conversion happens at the UI and in the
  spoken text (`general.units`).
* **Time**: ages are computed from `Stamp::mono_ms`; `unix_ms` is for display and persistence. The
  shell never compares `mono_ms` (different process).
* **Traits** are `#[async_trait]`, object safe, `Send + Sync`, `&self` methods; hold them as
  `Arc<dyn Trait>`. Implementations are actors behind a command channel and bound every call with
  their own timeout.
* **Errors**: `thiserror` enums in libraries, each crate has one `Error` type; anything crossing a
  service trait is a `ServiceError`; `anyhow` only in the two binaries.
* **Vehicle merge rule** (`VehicleState::apply`): a reading replaces a stored value unless the
  stored one comes from a higher-ranked source and is fresher than `vehicle.stale_after_ms`.
  Ranks: iAP2 50, CarPlay info 45, OBD 40, gpsd 30, derived 10, mock 1.
* **Motion gates**: `safety.allow_video_in_motion` and `safety.allow_keyboard_in_motion` default to
  `true` (owner requirement: a passenger types and watches). With a flag set to `false` the feature
  is allowed only in `MotionState::Parked | Stopped` and refused when the state is `Unknown`.
  Callers evaluate the gate (`Config::motion` + `SafetyConfig::*_allowed`); service
  implementations do not.
* **Files** that persist are written with `fsutil::write_atomic*`; the car cuts power without
  warning.
* **Secrets**: only `Secret`, only loaded from files, only `expose()`d at the point of use; log
  text built from external errors goes through `redact`.

---

## 5. Public API each crate must expose

Signatures are normative. Names inside a crate that are not listed here are free. `Arc<Config>` is
`Arc<carlink_core::Config>`; all `mpsc` are `tokio::sync::mpsc`, bounded.

### 5.1 `carlink-iap2`

Platform neutral, no I/O, no tokio requirement in the state machines (an injected `Instant`).

```rust
pub struct Iap2Session { /* link layer + control session + features */ }

impl Iap2Session {
    pub fn new(cfg: &carlink_core::config::Iap2Config) -> Self;
    /// The transport is open: starts waiting for the car's detect sequence and SYN
    /// (nothing is sent first) and arms the link-open deadline.
    pub fn start(&mut self, now: Instant);
    /// Bytes from the car's bulk IN endpoint, any fragmentation.
    pub fn handle_bytes(&mut self, data: &[u8], now: Instant);
    /// Call when `next_deadline()` has passed.
    pub fn handle_timeout(&mut self, now: Instant);
    /// Next block for the car's bulk OUT endpoint.
    pub fn poll_transmit(&mut self) -> Option<Bytes>;
    pub fn poll_event(&mut self) -> Option<Iap2Event>;
    pub fn next_deadline(&self) -> Option<Instant>;
    pub fn send(&mut self, command: Iap2Command) -> Result<(), Iap2Error>;
    pub fn state(&self) -> Iap2State;
}

pub enum Iap2State { Idle, Detecting, Negotiating, Identifying, Authenticating, Ready, Down }

pub enum Iap2Event {
    LinkUp { max_payload: usize },
    /// The car's identification, decoded and raw (first-contact log).
    Identified(Box<CarIdentification>),
    /// Bring-up finished; `used_strategy` is what worked (persist it).
    Ready { used_strategy: Iap2StartStrategy },
    /// 0x4301 from the car.
    CarPlayStart(CarPlayStartHint),
    /// One checksum-verified NMEA sentence, without line ending.
    Nmea(String),
    VehicleStatus(Iap2VehicleStatus),
    /// 0xAE03: informational.
    PowerOffered { max_current_ma: u16 },
    /// 0x415A..=0x4161: call control from the car. Emitted every time, never deduplicated.
    CallControl(CarCallCommand),
    /// 0x5003: the car seeks in the current track (elapsed time; a queue index is not
    /// supported, we announce no queue).
    Seek(SeekTo),
    /// 0x6800 / 0x6802 / 0x6803: HID from the car over iAP2.
    Hid(CarHidMessage),
    /// A message we do not handle: id and the whole encoded message (once per id).
    Unhandled { id: u16, payload: Bytes },
    LinkRestarted,
    /// Exactly one, last. Reasons include `OversizedPacket`, `RejectionNotHonoured` and
    /// `TransportClosed` (the pipe was closed: the car left the bus).
    Down(LinkDownReason),
}

pub enum Iap2Command {
    NowPlaying(NowPlayingUpdate),        // title, artist, album, duration, position, playing
    CallState(CallStateUpdate),          // mirrors carlink_core::CallState
    CarPlayAvailability { wired: bool },
    RequestStop,
}

pub struct CarIdentification {
    pub name: Option<String>, pub model: Option<String>, pub manufacturer: Option<String>,
    pub serial: Option<String>, pub firmware: Option<String>, pub hardware: Option<String>,
    pub messages_sent_by_accessory: Vec<u16>, pub messages_received_by_accessory: Vec<u16>,
    pub has_location_component: bool, pub location_sentences: Vec<String>,
    pub has_vehicle_status_component: bool, pub raw: Bytes,
}
impl CarIdentification { pub fn to_car_info(&self) -> carlink_core::CarInfo; }

/// Thin tokio driver: pumps a session over a BytePipe until the link goes down.
pub async fn run(
    cfg: Iap2Config,
    pipe: BytePipe,
    events: mpsc::Sender<Iap2Event>,
    commands: mpsc::Receiver<Iap2Command>,
    shutdown: Shutdown,
) -> Result<LinkDownReason, Iap2Error>;

/// Same, with explicit values for the switches the spec marks UNCONFIRMED. `run` takes them all
/// from the config (`SessionTunables::from_config`).
pub async fn run_with_tunables(cfg: Iap2Config, tunables: SessionTunables, pipe: BytePipe,
    events: mpsc::Sender<Iap2Event>, commands: mpsc::Receiver<Iap2Command>, shutdown: Shutdown)
    -> Result<LinkDownReason, Iap2Error>;

pub mod packet;    // Header, Frame, FrameReader (resynchronising), checksum
pub mod link;      // LinkLayer (sans-IO), Lsp, LinkEvent
pub mod csm;       // Message, Param, typed readers, reassembly, message ids
pub mod testing;   // FakeCar: an in-memory accessory for tests of this crate and of carlinkd
```

The driver (`run`) owns the files of `[iap2]`: with `persist_strategy` it reads the start strategy
from `strategy_path`, writes `used_strategy` there on `Ready`, and writes `modern` on
`Down(RejectionNotHonoured)`; when `device_uuid` is unset it generates one once and keeps it in
`device_uuid_path`. The daemon does nothing for either.

### 5.2 `carlink-usb`

Pure parts (all platforms, unit tested): `descriptors` (FunctionFS blobs, HID report descriptor),
`ep0::classify(setup) -> Answer` (table of spec 01 §2.1), `ncm` (NTB16 encode/decode),
`identity` (serial generation and persistence). Linux parts behind `#[cfg(target_os = "linux")]`:
`gadget`, `role`, `host`, `tap`. On other targets `UsbLink::run` returns `UsbError::Unsupported`.

```rust
pub struct UsbLink { /* state machine of spec 01 §6 */ }

impl UsbLink {
    pub fn new(cfg: Arc<Config>, events: EventBus) -> Self;
    /// Runs attempts forever: present, wait for the role switch, become host, hand the session
    /// out, wait for it to end, revert, wait `attempt_spacing_ms`, repeat.
    /// Publishes CoreEvent::Link for the USB phases.
    pub async fn run(self, sessions: mpsc::Sender<HostSession>, shutdown: Shutdown)
        -> Result<(), UsbError>;
}

/// One host phase. Dropping it releases the interfaces and reverts the role.
pub struct HostSession {
    pub iap2: BytePipe,
    pub net: NetLink,                 // TAP (userspace NCM) or the kernel netdev
    pub car: CarUsbInfo,              // vid, pid, interface table, speed (first-contact log)
    pub ended: watch::Receiver<Option<HostEnd>>,   // Some(..) when the car's device is gone
    pub reattached: mpsc::Receiver<HostReattach>,  // the car fell off the bus and is back
}
pub enum HostEnd { Disconnected, TransferError, Shutdown }

pub mod ncm {
    pub struct NcmDecoder;  // fn decode(&mut self, ntb: &[u8], out: &mut impl FnMut(&[u8])) -> Result<usize, NcmError>
    pub struct NcmEncoder;  // fn push(&mut self, frame: &[u8]) -> bool; fn finish(&mut self) -> Option<Bytes>
}
```

**Re-attach** (spec 01 §5.2: some cars detach and re-present 0.3 to 0.5 s after authentication). The
type lives in `carlink_core::transport`, because two crates meet on it:

```rust
pub struct HostReattach {
    pub generation: u32,   // 1, 2, ... within this HostSession
    pub iap2: BytePipe,    // a new pipe for the new attachment
    pub net: NetLink,      // same TAP with userspace NCM; possibly a new netdev with kernel NCM
}
```

`HostSession::iap2` and `HostSession::net` describe the first attachment only. What `carlink-usb`
guarantees:

1. When the car leaves the bus it drops both ends it holds of the current `BytePipe` **at once**, before
   it starts looking for the car again. `iap2::run` on that pipe therefore returns
   `LinkDownReason::TransportClosed`. The role is not touched and `ended` stays `None`.
2. When the car is claimed again within `usb.reattach_wait_ms`, it sends one `HostReattach` with a
   **fresh** `BytePipe::pair`. No byte of the old attachment ever appears in the new pipe.
3. The channel has capacity `max(usb.reattach_max, 1)`, so the send never blocks; `try_send` is used.
4. When the car does not come back in time, or after `usb.reattach_max` re-claims, `ended` becomes
   `Some(HostEnd::..)` and the sender is dropped. `ended` is set before the sender is dropped.
5. A failed transfer that is cured by clearing the halt is not a re-attach and is not reported.

What `carlinkd` does, per `HostSession`:

```rust
let (mut pipe, mut net) = (session.iap2, session.net);
loop {
    // Everything here is new for each attachment: event, command, hint and ended channels.
    // links.send(LinkUp { net, hint, ended }); spawn iap2::run(cfg, pipe, ...); pump its events.
    tokio::select! {
        biased;
        _ = session.ended.wait_for(Option::is_some) => break,
        next = session.reattached.recv() => match next {
            Some(r) => { /* set this attachment's `ended` watch to true, join iap2::run */
                         pipe = r.iap2; net = r.net; }
            None => break,
        },
    }
}
```

`iap2::run` returning does not end the host phase by itself: after `TransportClosed` the daemon waits
for one of the two arms above. After any other reason it drops the `HostSession`, which reverts the
role and starts the next attempt. The CarPlay session is always restarted on a re-attach, because the
car resets its NCM function with the rest of the device. `HostSession` must stay alive (not
destructured away) for the whole loop: dropping it ends the host phase.

`carlink-probe` (binary in this crate, `anyhow` + `clap`): presents the gadget, logs every ep0
request with a monotonic millisecond stamp, ACKs `40 51`, then samples `vcgencmd get_throttled`
and the PMIC `EXT5V_V` reading every `usb.power.probe_sample_ms` for `probe_window_ms`, fsyncing
each line to `usb.power.probe_log_path` (`fsutil::append_line_synced`). Flags: `--config`,
`--no-switch` (stay a device after the ACK), `--switch` (also flip to host and list the car's
interfaces). At start it reports whether the previous run ended inside the window (the power-dip
verdict).

Boot-loop guard: `UsbLink` writes `usb.power.switch_marker_path` before the role flip and removes
it once the host phase is up. Finding the marker at boot `brownout_loop_limit` times in a row
means the car cut power at the flip: publish a `Toast` and a `LinkStatus.detail` that says hold-up
hardware or a separate 5 V feed is needed (`usb.power.supply`), then try only every two minutes.

### 5.3 `carlink-airplay`

```rust
/// Everything the session exchanges with the rest of the daemon.
pub struct SessionIo {
    pub video: mpsc::Receiver<EncodedVideo>,       // from media; bounded carplay.video.queue_frames
    pub video_requests: mpsc::Sender<VideoRequest>,// to media
    pub media_audio: mpsc::Receiver<PcmChunk>,     // 48 kHz stereo from the media sink
    pub nav_audio: mpsc::Receiver<PcmChunk>,       // prompts -> AltAudio
    pub alert_audio: mpsc::Receiver<PcmChunk>,     // ringtone -> MainAudio alert
    pub input: mpsc::Sender<InputEvent>,           // touch, buttons, knob, voice
    pub events: EventBus,                          // Link, Display, NightMode, ScreenOwned, MediaInterrupted, CarSound
    pub vehicle: VehicleBus,                       // set_car_info, NightMode sample
}

pub struct CarPlayService { /* owns SessionIo */ }
#[derive(Clone)] pub struct CarPlayHandle { /* command channel */ }

impl CarPlayService {
    pub fn new(cfg: Arc<Config>, io: SessionIo) -> (CarPlayService, CarPlayHandle);
    /// Runs one session after another. Each `LinkUp` starts a session on that link; when the
    /// link's `ended` fires or the session fails it closes, backs off and waits for the next.
    pub async fn run(self, links: mpsc::Receiver<LinkUp>, shutdown: Shutdown)
        -> Result<(), AirPlayError>;
}

pub struct LinkUp {
    pub net: NetLink,
    pub hint: watch::Receiver<Option<CarPlayStartHint>>,   // filled when iAP2 delivers 0x4301
    pub ready: watch::Receiver<Option<u64>>,               // when iAP2 became ready; the car leads until then
    pub ended: watch::Receiver<bool>,                      // true when the USB host phase is over
    pub stuck: oneshot::Sender<LinkStuck>,                 // told once when CarPlay does not start on this link
}

impl CarPlayHandle {
    pub fn is_streaming(&self) -> bool;
    pub fn display(&self) -> Option<DisplayInfo>;
    pub fn car_info(&self) -> Option<Arc<CarInfo>>;
    /// Ask the car to show our UI (requestUI) / tell it which app state we hold.
    pub async fn request_ui(&self) -> ServiceResult<()>;
    pub async fn set_phone_call_active(&self, active: bool) -> ServiceResult<()>;
    pub async fn set_turn_by_turn_active(&self, active: bool) -> ServiceResult<()>;
}
#[async_trait] impl SpeechAudio for CarPlayHandle { /* spec 07 §5, telephony and speechRecognition */ }

// Sans-IO building blocks, each unit tested against vectors from spec 03:
pub mod bplist;   // encode / decode with tolerant typed accessors
pub mod rtsp;     // request/response framing, CSeq matching, encrypted framing
pub mod pairing;  // TLV8, SRP-6a (3072-bit, SHA-512), pair-setup M1..M6, pair-verify, HKDF keys
pub mod modes;    // ModesArbiter: the only sender of modesChanged
pub mod screen;   // 128-byte frame header, AVCC conversion, AES-CTR / ChaCha20-Poly1305
pub mod audio;    // RTP PCM packetizer / depacketizer, jitter buffer, AudioStreamManager
pub mod hid;      // report-descriptor parser, touch / button / knob decoding
pub mod voice;    // VoiceButton gesture decoder (spec 07 §7.2)
pub mod timing;   // NTP-style timing responder
pub mod testing;  // FakeCar receiver stub implementing spec 03 §4-8 from the car side
```

First-contact logging (spec 03 §15) is written to `general.log_dir/first-contact-<car id>.log`
when `carplay.first_contact_dump` is set.

### 5.4 `carlink-media`

```rust
pub trait H264Encoder: Send {
    /// Encodes one frame, appending zero or more outputs (Config before the first Frame and
    /// whenever SPS/PPS change).
    fn encode(&mut self, frame: &VideoFrame<'_>, force_keyframe: bool,
              out: &mut Vec<EncodedVideo>) -> Result<(), MediaError>;
    fn set_bitrate(&mut self, kbps: u32) -> Result<(), MediaError>;
    fn name(&self) -> &'static str;
}
/// Constrained baseline, one slice, no B-frames, Annex-B output. Errors with
/// `MediaError::NoEncoder` when no implementation is compiled in.
pub fn make_encoder(cfg: &Config, display: DisplayInfo) -> Result<Box<dyn H264Encoder>, MediaError>;

/// Capture + convert + encode. Idle until VideoRequest::Start; obeys every VideoRequest.
/// Sends with try_send; on a full queue it drops frames and forces the next one to IDR.
pub async fn run_video(cfg: Arc<Config>, requests: mpsc::Receiver<VideoRequest>,
                       out: mpsc::Sender<EncodedVideo>, shutdown: Shutdown) -> Result<(), MediaError>;

/// uinput multi-touch + key device; forwards Button / Knob / Voice to `passthrough`.
pub async fn run_input(cfg: Arc<Config>, display: watch::Receiver<Option<DisplayInfo>>,
                       input: mpsc::Receiver<InputEvent>, passthrough: mpsc::Sender<InputEvent>,
                       shutdown: Shutdown) -> Result<(), MediaError>;

pub struct AudioGraph { /* pw-cli / pw-cat / pw-link subprocesses */ }
impl AudioGraph {
    /// Creates the null sinks and the car-mic source of spec 06 §7.2 (idempotent).
    pub async fn start(cfg: Arc<Config>, shutdown: Shutdown) -> Result<Arc<AudioGraph>, MediaError>;
    pub async fn link(&self, output_node: &str, input_node: &str) -> Result<(), MediaError>;
}
#[async_trait] impl LocalAudio for AudioGraph { /* capture, playback, find_nodes, find_nodes_by_property */ }

pub struct Resampler;   // new(from: AudioFormat, to: AudioFormat); process(&PcmChunk) -> PcmChunk
pub mod convert;        // xrgb_to_i420, channel up/down-mix (pure, unit tested)
pub mod capture;        // trait FrameSource; wlr-screencopy, ext-image-copy-capture, TestPattern
```

Cargo features: `openh264` (off by default; needs a C++ compiler, so it cannot be built on the
Windows development machine and is built natively on the Pi). With no encoder feature the crate
still compiles and `make_encoder` falls back to `media.encoder = "external"` or `NoEncoder`.

### 5.5 `carlink-apps`

```rust
pub struct AppsDeps { pub vehicle: VehicleBus, pub events: EventBus }

pub struct Apps {
    pub navigator: Arc<dyn Navigator>,
    pub music: Arc<dyn MusicPlayer>,
    pub video: Arc<dyn VideoPlayer>,
    pub launcher: Arc<dyn AppLauncher>,
    pub pairing: PairingManager,
    pub router: DestinationRouter,
    pub spotify: SpotifyAccounts,
    pub setup: Setup,              // carlinkd attaches a SetupHost: car state, Bluetooth pairing
}
/// Starts the actors (lazy: Waydroid and Chromium start on first use unless configured
/// otherwise) and, when http.enabled, the phone-facing HTTP server.
pub async fn start(cfg: Arc<Config>, deps: AppsDeps, shutdown: Shutdown) -> Result<Apps, AppsError>;

#[derive(Clone)] pub struct SpotifyAccounts;
impl SpotifyAccounts {
    /// Opens the sign-in page of one account in the kiosk browser (AppLauncher::open_sign_in_page)
    /// and returns; progress arrives as CoreEvent::Spotify. Replaces a sign-in still waiting.
    pub async fn sign_in(&self, account: SpotifyAccount) -> ServiceResult<()>;
    pub fn status(&self) -> SpotifyStatus;
}

#[derive(Clone)] pub struct PairingManager;
impl PairingManager {
    pub async fn start_pairing(&self) -> ServiceResult<(String /* code */, u32 /* ttl s */)>;
    pub async fn cancel_pairing(&self);
    pub async fn devices(&self) -> Vec<PairedDevice>;
    pub async fn revoke(&self, device_id: &str) -> ServiceResult<()>;
    pub fn watch(&self) -> watch::Receiver<PairingState>;      // http_* fields and setup_link
}

#[derive(Clone)] pub struct DestinationRouter;
impl DestinationRouter {
    /// Answer of the Go / Dismiss banner for a destination sent from the phone.
    pub async fn resolve_arrival(&self, id: Uuid, accept: bool) -> ServiceResult<NavOutcome>;
    /// Keyboard fallback: type into the focused Android text field.
    pub async fn type_text(&self, text: &str) -> ServiceResult<()>;
}

pub mod uri;     // nav intent URIs, shared-text / share-URL parsing (pure, unit tested)
pub mod cdp;     // minimal Chrome DevTools Protocol client (JSON over WebSocket)
```

**Spotify sign-in.** There are two: the Web API (search, library, transport) and the Connect device on
this Pi (librespot). The Connect device needs no page: the owner picks the car in the Spotify app on
the same Wi-Fi, and that is enough for music and its controls. The setup page can do the Web API
sign-in on the phone. Otherwise both redirect to 127.0.0.1 in the browser on the Pi. The Settings screen sends `ShellCommand::Spotify(SignIn { account })`; the apps open
the page as `AppId::Browser`, publish `InProgress`, and on the redirect publish `SignedIn` and go
home. A sign-in that is not finished within 5 minutes goes back to `SignedOut` with a `detail`. The
login URL is never logged or sent to the shell. The page opens in its own browser window; the YouTube
host allow-list is not widened for it.

**Start of Android.** With `start_at_boot` Android starts when the link says `Streaming`, else 12 s after
`carlinkd`; the size of the car's screen also starts it. A session waits up to 30 s for the socket of the
compositor. While Android boots and the car shows no picture of ours, `carlink-intent pace low` gives its
control group a share of 25 in place of 100 of the processor and the card, for 60 s at most
(`android_start.rs`). When Android is up while the car is still being connected, the share stays small
within these 60 s until `Streaming`: the handshake comes before the first app. The share of the card only counts with the scheduler `bfq`.

Android is up when `android-state` says so: `sys.boot_completed`, the opening film over, the user unlocked,
and the parts that draw and open apps there. While it starts, one call of the helper waits inside Android for
that. The opening film is switched off by `waydroid-setup.sh configure`: Android plays it to its end before
it sets `sys.boot_completed`. A film or a user that never gets ready is waited for 10 s, not longer. Then the
size and the quiet status bar are set side by side. A session of our own whose window has the right size is
not asked what size is stored, which took four processes more; a window that is too small still starts Android
again before an app opens.

**An app that opens.** Whoever launches an app of Android, `Waydroid` announces it as `CoreEvent::Android`
until the helper says that it is in front. Not with `AndroidHost::launch_behind`, for an app that stays behind
our screens. After a lag of the event bus `watch::resync` shows the last status again. An app that had no process before is then marked as `drawing` until
`carlink-intent drawn` finds `reportedDrawn=true` in what Android says of its activities. One look lasts about
5 s and is repeated for up to 25 s, because Waze needs 9 s right after a boot; the mark goes at once when the
app has drawn, has ended or shows a question of another app. An older helper does not know `pace` and `drawn`: Android then keeps its usual share, and the picture of
the shell does not wait for the app.

**An app that starts anew.** `AppLauncher::restart` stops an app of Android and opens it again. A route that
is known is taken out of `NavigationService` first (`TakenRoute`) and goes on afterwards, with the stops of
Google Maps; when a tap on another app comes in between, the card "Continue the route?" offers it. Of a route
that was started inside the app only Waze itself may know the way. YouTube gets a new browser. Spotify is a
part of the daemon: `ConnectDevice` ends its session and makes a new one. Nobody waits for that: `EitherMusic`
looks on in the background and lets go on what played as soon as Spotify has its connection, up to 10 min
later, unless the driver wanted something else meanwhile. `restart_all` tells `Health` that the owner wants
Android anew (the rest is the way of a broken Android), ends YouTube, and restarts Spotify too.
A restart that stops a route, and that of all apps, needs a second tap; by voice the assistant asks first
when a route would be lost for good, and always for all apps.

**How fine the maps are.** `shell.map_quality` moves both render scales: `sharp` draws 10 points
above `render_scale_pct` and 5 above `render_scale_wide_pct`, `balanced` exactly those, `smooth` 10 below, and
`automatic` (the default) draws like `sharp` until a map stays below 20 pictures a second, see below.
A finer map moves less smoothly: on the Pi 26.6 pictures a second were measured at 80 per cent and 22.7 at 90,
in the usual part of the screen; the wide part at 75 was not measured. The stream has its own share in how a
moving map looks: `media.encoder_max_qp` (42) limits how coarse a picture may get, and the bitrate that
grows with the size ends at 5.5 Mbit/s. Both are chosen, not measured. A new
scale may end a route, so it waits, like the scale of the other part of the screen, until some looks in a row
at the map app say that no route runs (`android_watch::fit_scale`). With no map app in front, and no route
known, it comes at once. After a choice in the settings a message says what it waits for.

**Map quality "Automatic".** `sharpness.rs` decides, `sharpness_watch.rs` tells it what is on the screen and does
it. It begins like `sharp`, its finest, never goes below 60 per cent, and has a scale for each map app
and each part of the screen, kept in `map_sharpness.json` in the data directory (no places, no times).

- *What is measured.* The capture counts pictures that change at least half of the screen (`PictureMeter`), and
  the time between them. Gaps above 220 ms can be a map that stands still (it was seen to change every 250 ms).
  They count as slow, up to 1 s each, only in a second with at least 300 ms of quicker movement: that map hangs. One
  with nothing but steady gaps above 220 ms cannot be told from a still one and is not judged. Those that the encoder was too late for count as missing. Only seconds with
  a map in front, a car faster than 3 m/s, no call, no assistant and nothing that opens or changes its size count.
- *A judgement* needs 4 windows of 30 such seconds; their middle counts, because single minutes at the same scale
  differed by 3 pictures. 20 and more are good: the
  owner drove with about 25 and prefers the sharp map. Below 20 it takes one step of 5 points, below 17 two at once.
  If a step brings less than one picture a second, also when that is enough for 20 and also after 8 windows, it goes back to the scale before it and
  does not go lower again: Waze is often limited by its one thread, not by the size of the picture.
- *Finer again* only when the daemon starts, after 10 minutes of smooth driving with a scale, one step.
  A scale that was too slow may have met a bad moment: it is tried again after 5 starts that each had such a
  smooth 10 minutes before them, and after a failure of that after 10, 20 and 40. Both kinds of memory are dropped when the limit of the
  processor clock changes (`performance`), and everything when the driver chooses another quality and then
  "Automatic" again.
- *Heat.* 60 s at 79 degrees or more take 10 points once, until the next start, and nothing is learned then.
- *During a route.* A switch between the two parts of the screen keeps the density, so it proves nothing for this:
  another scale is another density, and the app builds its screen anew. Whether the route survives was
  never seen on the Pi. Waze is known to go on with its route even after it was ended; of Google Maps nothing is
  known. So the scale changes only for the map in front, with the link to its screen up, not within 500 m of a
  turn, and in Google Maps only with a known destination. The screen of the app has to show the route just before:
  one that the driver ended in the app must not be taken for a lost one, and what he does there is not cut off.
  Afterwards its screen is read for up to 24 s. A route
  that is gone is started again, and that app never gets another scale during a route from then on.
- *What one sees.* The picture that covers an opening app is over it for about two seconds
  (`AndroidStatus.fitting`). How long an app really needs is a guess.
- *What it says.* One line `map sharpness` for each judgement, with the scale before and after, the reason, the
  pictures a second now and before, the seconds, the replaced pictures, temperature and clock limit; one line
  `the scale of a map changed while a route ran` tells what became of the route.

20 pictures a second cannot be promised: at 70 per cent of the wide part Waze was measured between 19 and
27.6, with its main thread busy, and a lower scale does not help there.

**A map that stays empty.** The cause was a file and not the picture: a power cut had damaged the tiles of
Waze (section 3.10). `redraw_after_resize` was built on a wrong guess for this fault, that the map loses its
surface when the size changes, and does nothing for it. It is off by default and stays only as a switch for
tests: with it Android's home screen is shown for a moment after each change of size. A black or gray map at
night, or without internet, is no sign of a damage, so no picture is looked at.

**Day and night in Android.** Android gets the colours of the car screen: the owner's choice in
`shell.theme` (dark by default), which `carlinkd` passes on with `AndroidHost::set_theme` when it changes, or on `auto` the
car's `CoreEvent::NightMode`. `carlink-intent night yes|no` tells it after 5 s without change and once after
each start of Android, never before the car has said it, and never while a route may run
(`NavigationService::may_have_route`): an app that has run counts as one until it is in front with its plain map.

**Starlink** is a screen of the shell (`AppId::Starlink`) and a browser window (`AppId::StarlinkAccount`) with
its own profile. The daemon asks the dish only while that screen is in front and tells `ShellEvent::Starlink`.
Back over the window is `ShellCommand::AccountBack`; without a page to go back to the daemon brings
`AppId::Starlink` to the front. Text fields and typing go the way of the sign-in page
(`AppId::is_web_page`). See `docs/STARLINK.md`.

**YouTube open / bring back** is `ShellCommand::Launch { app: AppId::YouTube }`: the launcher starts
Chromium when it is missing and otherwise only raises its window. There is no second command.

HTTP endpoints are those of spec 09 §5.1. The server binds `http.bind_addr`, else the IPv4
address of `http.interface`; never `0.0.0.0`. The apps react to `CoreEvent::MediaInterrupted`
and `CarSound` (pause / resume the active player; the Spotify app in Android through
`carlink-intent music-pause` and `music-play`). A link that drops (`CoreEvent::Link` leaves
`Streaming`) counts the same way: our Spotify player and YouTube pause, and go on when the car shows
our picture again within 2 minutes, never over a call, the assistant or the car's own sound, and never
when the driver had paused them or chose something else. Later they stay paused, and the Spotify app in
Android always does. The apps publish `NowPlaying`, `Video`, `Nav`, `Foreground` and
`DestinationArrived`. Cargo feature `librespot` (off by default: its audio back ends need C) adds
the in-process Connect device and its announcement through avahi; without it Spotify is controlled
through the Web API on whatever Connect device carries `apps.spotify.device_name`.

### 5.6 `carlink-phone`

```rust
pub struct PhoneDeps {
    pub events: EventBus,
    pub speech: Arc<dyn SpeechAudio>,    // telephony stream to the car
    pub audio: Arc<dyn LocalAudio>,      // HFP nodes in PipeWire
    pub settings: CurrentConfig,         // Bluetooth switches, as they are now
}
pub struct Phone { pub telephony: Arc<dyn Telephony>, pub bluetooth: BluetoothPairing, pub music: PhoneMusic }
pub async fn start(cfg: Arc<Config>, deps: PhoneDeps, shutdown: Shutdown) -> Result<Phone, PhoneError>;

#[derive(Clone)] pub struct BluetoothPairing;
impl BluetoothPairing {
    pub async fn start_pairing(&self) -> ServiceResult<()>;        // discoverable + pairable
    pub async fn cancel_pairing(&self) -> ServiceResult<()>;
    pub async fn confirm_passkey(&self, accept: bool) -> ServiceResult<()>;
    pub async fn forget(&self, address: &str) -> ServiceResult<()>;
    pub fn watch(&self) -> watch::Receiver<PairingState>;         // bluetooth_* fields only
}
pub mod vcard;   // PBAP vCard parsing, name matching (pure, unit tested)
```

The HFP audio nodes are found in this order: `phone.hfp_input_node_pattern` /
`hfp_output_node_pattern` when set, then `LocalAudio::find_nodes_by_property("api.bluez5.address",
<phone address>)` split by `media_class`, then the built-in name patterns. The phone book is
downloaded on connect and again every `phone.contacts_refresh_min` while the phone stays connected.

The same PBAP session reads the favourites (`fav`) and the newest 50 calls (`cch`), without photos. Each list
has its own result and pauses, because the iPhone has a switch for each. The calls are read again 5 s after a
call; nothing is read during one. `CoreEvent::PhoneLists` carries both. They are in memory only and go when
another phone connects. A call without a name gets it from the contacts, else from the favourites.
`Telephony::all_contacts` is the whole book for the screen, while `find_contacts("")` finds nobody, so that
nobody is called by mistake. The time of a call has no zone: the shell reads it as its own local time, and
finds its own record of the same call in the history. The phone may be in another zone: half hours between the
two clocks count only when at least two calls agree on them. `CallState::phone` changes when another phone
connects; the shell then drops the calls it has seen itself.

Nothing of ours ends a call. While one runs, Bluetooth stays on whatever the car link does (and at a start of the
daemon while a phone is connected), and no list, profile or other phone is asked for. A call that is missing in one
answer of the telephony service is looked up again before it counts as over. When the phone is out of reach the call stays with
`CallState::link_lost` for up to 60 s, and goes on under its old time when the phone is back. Only the phone that had
it (by its Bluetooth address) can bring it back or say that it is over, and no other phone is asked meanwhile. Within
8 s after it is back it must list the call; how long it takes is in the log ("the phone is back and lists its call").
A telephony service that started again may not know of a call from before. Such a call is lost, not over, and while the
phone's audio link is up it is not given up (10 min at most). Its sound cannot be brought to the car, so after 3 s
the phone is told once to take it back (`refuse_audio`), until the call is listed again or over. The link that ends then
says nothing of the call, which stays on the screen for up to 60 s more. The phone counts as here all that time and is
not connected again. Whether a link that is up falls when it is refused has not been tried in the truck.

An audio link that ends in a call was ended by somebody, on the phone or by another car kit, and is not asked for
again: two car kits must not pull at one call. It is asked for after a sign of a fault only: Bluetooth was lost, the
link has the state "error", or the car closed its stream first. While the car plays no call audio the phone gets it.

The phone must have opened call audio once on this hands-free link before it is asked for it (`HfpEvent::AudioUnopened`,
from the codec of PipeWire). Until then PipeWire 1.4.2 may have no transport, and `Activate` reads it unchecked: that can
end WirePlumber, which carries all sound and every hands-free link. The button for the sound then answers "Choose the
car on your iPhone". A request that nobody answers is the last one of the call.

When the car takes the main sound during a call while no call stream of ours is open, its own Bluetooth probably has
the call (`SpeechAudio::car_has_sound`, `CallState::car_has_call`). So it has when it took the sound up to 3 s before the
call was known here: both get a ring at about the same time. The call is then not asked for, unless the owner presses the
button. When the car gives the sound back after 3 s or more of a connected call, somebody moved the call, perhaps to talk
in private: it stays on the phone. When the car only rang, the call is asked for as any other. A radio that was on long
before the call says nothing. All of this is a guess from one call; the times are not measured.

`CallState::muted` speaks of the car's microphone and is false while another one is heard. A wish to mute outlives a
short loss, and ends when the sound stays on the phone.

A phone that refuses the hands-free link is asked less and less often. `PairingCommand::ConnectBluetooth` asks at once;
the shell sends it from the page of the iPhone. The addresses whose owner was told of the refusals are kept beside the
contacts (`phones-told`, 0600) until the link has worked, so that the note is not repeated at every start.

Each call ends with one line "call over" in the log: why (the words of `carlink-phone/src/call_log.rs`), how
long it was, and how often the links were lost. Lines with "call state", "call audio link", "audio link of the phone" (with
the codec), "car link during a call" and "a phone disconnected" (with the reason of BlueZ) tell the rest. None has a
name or a number. "asked of the phone from here" and `asked_ms_ago` tell our doing from the phone's. "call audio levels"
has the peak and the longest silence of both directions. During a call `linux/hci.rs` listens to the kernel's Bluetooth
monitor: the lines "radio: ..." say who opened and ended an audio link and why, and how many sound packets came. A filter
in the kernel lets only the head of each sound packet through. It needs `cap_net_raw`, which `carlinkd` has.

Linux only behind `cfg`; elsewhere `start` returns a `Phone` whose telephony answers
`ServiceError::Unavailable`, so the shell and assistant run on the bench.

### 5.7 `carlink-vehicle`

```rust
#[derive(Clone)] pub struct VehicleHub;
impl VehicleHub {
    pub fn new(cfg: Arc<Config>, bus: VehicleBus, events: EventBus) -> Self;
    /// One NMEA sentence (iAP2 or any other feed). Bad checksums are counted and dropped.
    pub fn ingest_nmea(&self, sentence: &str, source: DataSource);
    pub fn ingest_iap2_status(&self, status: &Iap2VehicleStatus);
    pub fn ingest(&self, reading: VehicleReading);
    /// The link went away: forget what that source reported.
    pub fn source_lost(&self, source: DataSource);
    /// Runs the configured own-I/O sources (OBD, gpsd), the derived values (range estimate,
    /// low-range toast), the optional NMEA FIFO and the optional clock step.
    pub async fn run(self, shutdown: Shutdown) -> Result<(), VehicleError>;
}
/// Compact, unit-converted JSON for the assistant and the HTTP status endpoint. Values older
/// than vehicle.max_age_ms are reported as null with their age.
pub fn summary(state: &VehicleState, cfg: &Config, now: Stamp) -> serde_json::Value;

pub mod nmea;    // checksum, GGA / RMC / HDT / PASCD -> Vec<VehicleSample>
pub mod obd;     // ELM327 init script, PID encode / decode, impl VehicleDataSource
pub mod gpsd;    // TPV / SKY JSON -> samples, impl VehicleDataSource
pub mod range;   // range from fuel level and learned consumption
```

### 5.8 `carlink-assistant`

```rust
pub struct AssistantDeps {
    pub speech: Arc<dyn SpeechAudio>,
    pub navigator: Arc<dyn Navigator>,
    pub music: Arc<dyn MusicPlayer>,
    pub video: Arc<dyn VideoPlayer>,
    pub telephony: Arc<dyn Telephony>,
    pub launcher: Arc<dyn AppLauncher>,
    pub vehicle: VehicleBus,
    pub events: EventBus,
}

pub struct Assistant;
impl Assistant {
    /// Never fails for a missing key: the assistant then answers every trigger with a toast.
    pub fn new(cfg: Arc<Config>, deps: AssistantDeps) -> Self;
    /// Voice-session state machine; publishes CoreEvent::Assistant.
    pub async fn run(self, triggers: mpsc::Receiver<VoiceTrigger>, shutdown: Shutdown)
        -> Result<(), AssistantError>;
}
/// "configured (ends in abcd)" or None. For SettingsSnapshot.openai_key.
pub fn key_status(cfg: &Config) -> Option<String>;
/// Estimated cost so far, from assistant.usage_path. For SettingsSnapshot.assistant_spend.
pub fn spend(cfg: &Config) -> Option<AssistantSpend>;

pub mod tools;      // CarTools: the rmcp ServerHandler; serve_in_process(), serve_http(), serve_stdio()
pub mod bridge;     // ToolBridge: rmcp client -> OpenAI function tools, policy gate, timeouts
pub mod openai;     // live (WebSocket), transcription (WebSocket), responses (HTTP + SSE), tts
pub mod session;    // VoiceSession state machine (pure core + async shell), earcons, energy VAD
```

Tool names (the MCP tool list; `assistant.tools.disabled` and `timeouts_ms` refer to these):

| Group | Tools |
|---|---|
| YouTube | `youtube_search`, `youtube_play`, `youtube_pause`, `youtube_resume`, `youtube_mute`, `youtube_unmute`, `youtube_set_volume`, `youtube_seek`, `youtube_next`, `youtube_previous`, `youtube_fullscreen`, `youtube_close`, `youtube_status` |
| Spotify | `spotify_search`, `spotify_play`, `spotify_pause`, `spotify_resume`, `spotify_next`, `spotify_previous`, `spotify_queue`, `spotify_set_volume`, `spotify_now_playing`, `spotify_like` |
| Navigation | `navigate`, `search_places`, `find_fuel`, `cancel_navigation`, `navigation_status`, `usual_destinations`, `add_stop`, `remove_stops`, `route_options`, `choose_route`, `route_preferences`, `turn_map_with_car`, `trip_progress`, `report_road` |
| Phone | `phone_call`, `phone_answer`, `phone_hang_up`, `phone_find_contact`, `phone_status` |
| Vehicle | `get_vehicle_state` |
| Apps | `open_app`, `restart_app`, `go_home` |
| Web | hosted `web_search` (runs at OpenAI, no local handler) |

Every tool returns a JSON object with `ok: bool` and, on failure, `error` (the `ServiceError`
kind and a short speakable message). `phone_call` requires `confirmed: true` after a spoken
read-back when `assistant.tools.confirm_calls` is set. `report_road` always does, and is refused
outside a voice session. Video tools check
`SafetyConfig::video_allowed`. The API key is read with `Config::load_openai_key`, sent only as
the `Authorization` header to hosts in `assistant.allowed_hosts`, and is never given to the MCP
server, the shell or the log.

### 5.9 `carlink-shell`

Binary. `carlink-shell [--ipc 127.0.0.1:8790] [--config PATH] [--size WxH]`. Connects to the
daemon, sends `ShellCommand::Hello`, renders from `ShellEvent`s only. Without a daemon it shows a
"connecting" screen and retries every second; `--demo` feeds canned events for UI work on
Windows. Screens: launcher with dock, destination search (own keyboard, autocomplete, recents,
fuel), now playing, phone (favourites and last calls, contacts, keypad, call), assistant card, pairing,
settings. When `ShellEvent::Foreground` names an external app the window shrinks to the side bar, 148 px
wide at a height of 882, and Waydroid or Chromium shows beside it. An open assistant does not change that:
its sign is in the side bar, and the app keeps its size and its touches.

**Motion and pictures.** What moves by itself is worked out in `motion.rs` from the time that has passed: the
screens draw at their final places, and `Motion` moves and fades the shapes afterwards. While something moves
the window asks for a picture every 33.3 ms, and for none after that. An app that opens gets a picture of its
own only when it is not in front within 150 ms (`ui/opening.rs`). It also comes for an app that somebody else
launches, and stays until an app that had to start has drawn (30 s at most, should word of that get lost). Under another app or a call it waits
until our screen is free. `icons.rs` draws icons and tiles once per size and keeps them
as textures. The values are in `docs/design/STYLEGUIDE.md`.

**Two sizes of the picture.** With `carplay.view_areas` on, a car can offer two view areas.
`DisplayInfo::other_area` is then set and the side bar shows arrows, which send
`ShellCommand::SwitchScreenSize`. The session asks the car with `requestViewArea`, one request at a time.
The layout changes only when the car answers with `updateViewArea`, through a new `Display`. The stream
keeps its size (`DisplayInfo::largest`), so neither the encoder nor Android starts anew. Android's session
has the size of `largest`; `wm size` gives its apps the part beside the side bar.

### 5.10 `carlinkd`

Binary. `carlinkd [--config PATH] [--check-config] [--print-default-config] [--simulate]
[--simulate-for SECONDS]`. Section 6.

**`--simulate`** (bench mode) runs the whole daemon without a car, on Windows too. Everything of
section 6 starts as usual except `usb::UsbLink`; in its place a simulated host session feeds the same
code path:

* iAP2: `BytePipe::pair()`; one end goes to `iap2::run` exactly like `HostSession::iap2`, a task pumps
  the other end through `iap2::testing::FakeCar` (`connect()` once, then `handle_bytes()` for every
  block), with `FakeCarOptions { offer_carplay_start: true, location: true, vehicle_status: true, .. }`.
* CarPlay: `airplay::testing::FakeCar::start_with(FakeCarOptions::default())` on loopback. The daemon
  sends `LinkUp { net: NetLink { ifname: "sim0", ifindex: 0, mac: 02:00:00:00:00:01 }, .. }` and fills
  the `hint` with `addresses: ["127.0.0.1"]`, `port: Some(handle.control_port)` when iAP2 reports
  `Ready`. (With the default start strategy the car's 0x4301 is rejected on purpose, so the fake never
  sends one; a hint it does send with `modern` is replaced by this one.)
* Config overrides, applied in memory after loading and logged: `media.capture = "test_pattern"` when
  there is no Wayland socket; `general.data_dir`, `general.log_dir` and every configured file under
  `/var/lib/carlink` move to `<temp>/carlink-sim`, so a simulation never touches the state of the real
  car.
* Subsystems that need Linux or hardware degrade as in section 6. The assistant is live only when a key
  is installed; `--simulate` never needs one.
* `--simulate-for N` stops after N seconds with exit code 0 when the session reached streaming, iAP2
  reached `Ready` and at least one `Nmea` and one `VehicleStatus` event arrived, else 1. The last log
  line says which of them is missing. This is what an integration test and CI run.

The daemon links the two `testing` modules for this in every build; they open no socket unless the flag
is given. The re-attach path has its own daemon test with a hand-made `HostSession`.

---

## 6. `carlinkd` wiring

Start-up order (each step logs one line; failure of an optional subsystem degrades, it does not
exit):

1. Load `Config` (`Config::default_path()`), log `unknown_keys` as warnings, init `tracing`, and put
   the choices saved in `<data_dir>/settings.json` on top (a fixed list of keys, see `settings.rs`).
2. Install the rustls crypto provider (section 9). Create `EventBus`, `VehicleBus`,
   `ShutdownHandle` (SIGTERM / SIGINT trigger it).
3. `usb::UsbLink::new` + spawn `run`, as early as possible: the car may give up on a phone that
   appears late. A `HostSession` waits in its channel until step 9. Then `vehicle::VehicleHub`.
4. `media::AudioGraph::start`; spawn `media::run_video` and `media::run_input` (idle until a
   display exists).
5. `airplay::CarPlayService::new(io)` and spawn `run`; keep the `CarPlayHandle`.
6. `apps::start`, `phone::start` (given `CarPlayHandle` as `SpeechAudio`, `AudioGraph` as
   `LocalAudio`), `Assistant::new` + spawn `run`.
7. Shell IPC server on `shell.ipc_addr`; spawn the shell if `shell.spawn`.
8. (USB was started in step 3.)
9. For each `HostSession`: spawn `iap2::run` on its
   `BytePipe`, send `LinkUp { net, hint, ended }` to the CarPlay service, pump `Iap2Event`s, and
   start all three again on `HostSession::reattached` (section 5.2). With `--simulate` the session
   comes from the fakes (section 5.10).

Also at start: `assistant::tools::serve_http` when `mcp.http_enabled`.

**Logging.** The filter never lets the `tungstenite` and `tokio_tungstenite` targets below DEBUG
(their TRACE handshake dump contains the `Authorization` header), whatever `general.log_level` says;
the `log` bridge of `tracing` stays off; and every line passes through `secret::redact`.

Channels created by the daemon:

| Channel | Type, depth | From | To |
|---|---|---|---|
| host sessions | `mpsc<HostSession>`, 1 | usb | daemon |
| iAP2 events | `mpsc<Iap2Event>`, 64 | iap2 driver | daemon: `Nmea` -> `VehicleHub::ingest_nmea(.., Iap2Location)`; `VehicleStatus` -> `ingest_iap2_status`; `Identified` -> `VehicleBus::set_car_info`; `CarPlayStart` -> the `hint` watch; `CallControl` -> `Telephony` (table below); `Seek` -> the foreground media owner; `Hid` -> `airplay::hid` decoder -> `input passthrough` handling; `Down` -> `source_lost` |
| iAP2 commands | `mpsc<Iap2Command>`, 16 | daemon (NowPlaying and Call events, rate limited to 2/s) | iap2 driver |
| links | `mpsc<LinkUp>`, 1 | daemon | airplay |
| video | `mpsc<EncodedVideo>`, `carplay.video.queue_frames` | media | airplay |
| video requests | `mpsc<VideoRequest>`, 8 | airplay | media |
| media / nav / alert audio | `mpsc<PcmChunk>`, 16 each | daemon tasks reading `LocalAudio::capture` of each sink monitor | airplay |
| input | `mpsc<InputEvent>`, 64 | airplay | media `run_input` |
| input passthrough | `mpsc<InputEvent>`, 16 | media | daemon: `Voice` -> assistant triggers; `Button` -> media keys / call keys |
| assistant triggers | `mpsc<VoiceTrigger>`, 8 | daemon | assistant |
| events | `EventBus`, 256 | everyone | everyone |
| vehicle | `VehicleBus` | vehicle hub | everyone |

Shell IPC handler: one task per connection. The first line must be `Hello`; anything else, such as an
HTTP request from a web page, is closed without an answer. Each kind of command has its own queue, so
a slow player never delays the next phone or navigation command; searches, answering and hanging up
run beside the queues. The state that a new or lagging shell gets is kept in one place (`hub.rs`).
Typed text goes to the app in front and is never logged. `ShellCommand`s map one-to-one onto the service
traits (`Music(..)` -> `MusicPlayer`, `Video(..)` -> `VideoPlayer`, `Call(..)` -> `Telephony`,
`Launch` / `GoHome` -> `AppLauncher`, `Suggest` / `Navigate` / `FindFuel` / `GetRecents` ->
`Navigator`, `Spotify(..)` -> `Apps::spotify`, `Pairing(..)` -> `PairingManager` / `BluetoothPairing`, `Assistant { start }` ->
trigger `Activate` / `Cancel`). `CoreEvent`s map onto `ShellEvent`s; `VehicleState` is forwarded
at most once per second plus on every `MotionState` change, together with `Gates`. Failures
without a dedicated answer become `ShellEvent::CommandFailed`. After `Hello` the daemon replays every
state event (including `Spotify` and, within 500 ms, `Foreground`). `Arrival.timeout_s` is
`shell.arrival_banner_s`.

Button policy in the daemon: `PlayPause` / `Next` / `Previous` go to the foreground media owner
(Spotify or YouTube); `PhoneAccept` / `PhoneEnd` go to `Telephony`; `Home` -> `AppLauncher::go_home`.

Car call control (`Iap2Event::CallControl`) onto `Telephony`:

| `CarCallCommand` | Action |
|---|---|
| `Dial(n)` | `dial(n)` |
| `Accept { end_current: false }` | `answer()` (a waiting call: the backend holds the current one) |
| `Accept { end_current: true }` | `hang_up()`, then `answer()` |
| `End { all: false }` / `End { all: true }` | `reject_waiting()` when a call waits, else `hang_up()` / `hang_up_all()`, on `NotSupported` `hang_up()` |
| `Swap`, `Hold(_)` | `swap_calls()` |
| `Mute(m)` / `Dtmf(c)` | `set_muted(m)` / `send_dtmf(c)` |
| `Voicemail`, `Redial`, `Merge` | no backend offers them: log and show a toast |

When the call audio does not go through the car stream (`phone.bridge_audio = false`, or the car has no
telephony format) nothing preempts media, so the daemon pauses the active player itself while
`CallState::status` is not `Idle` and resumes it afterwards.

---

## 7. Threading, latency and RAM

**Threads.** One multi-thread tokio runtime with 2 workers for all other I/O. The sound to the car
(capture pumps and RTP pacing) has a thread and a runtime of its own at nice -11, which its `pw-cat`
programs inherit. Dedicated OS threads:
capture (with the Wayland dispatch) and convert + encode, so that the next picture is captured while
one is encoded; the encode thread runs at nice -5 and is pinned only when `media.encoder_core` is set
(unset by default). The uinput writer is plain non-blocking writes on
the runtime. No `block_on` inside async code; subprocess pipes use `tokio::process`.
Chromium and Waydroid get the remaining cores (spec 06 §9).

**Back-pressure.** Every channel is bounded. Video and microphone audio drop instead of queueing
(a late frame is worthless; after a drop the next frame is an IDR). Speaker audio back-pressures
the producer (`speaker.send().await`). The event bus drops the oldest for a lagging subscriber,
which then resynchronises from state getters.

**Latency targets** (to be measured in the truck):

| Path | Budget |
|---|---|
| touch on glass -> uinput event | <= 15 ms after the HID report arrives |
| frame damage -> bytes on the wire | <= 45 ms at 30 fps (capture <= 8, convert <= 3, encode <= 25, packetize <= 2) |
| `requestSiri` reply | <= 50 ms |
| voice button -> listening earcon | 0.5 - 1.2 s (TEARDOWN + modesChanged + SETUP on the car) |
| last word -> first reply audio, live | about 2.0 s: the `end_silence_ms` the owner asked for; the model works meanwhile. Up to about 1.5 s more when a tool or a web search is needed |
| end of turn (after those 2 s) -> first reply audio, pipeline | <= 2.5 s on Starlink (transcript final <= 0.5, model first sentence <= 1.2, TTS first audio <= 0.6) |
| media audio added latency | <= 60 ms (pw-cat block 10 ms + RTP packet 7.3 ms + queue) |
| power on -> gadget presented | <= 12 s (the car may give up on a slow "phone"; measure) |

**RAM budget for our code** (8 GB board; the heavy users are Chromium and Waydroid, not us):

| Component | Budget |
|---|---|
| `carlinkd` total RSS | <= 90 MB |
| - capture shm buffers (1920x720x4, two) | 11 MB |
| - I420 scratch + encoder | 15 MB |
| - video queue (4 frames, bounded by bitrate) | <= 2 MB |
| - audio queues and jitter buffers | <= 1 MB |
| - TLS / HTTP / WebSocket clients, contacts, recents | <= 15 MB |
| `carlink-shell` RSS | <= 120 MB (egui + GL context + icon atlas) |

Rules that keep it there: `VideoFrame` borrows the compositor's buffer; `EncodedVideo` and iAP2
payloads are `Bytes` (shared, not copied) from producer to socket; PCM is copied once per hop in
10 ms blocks; no unbounded `Vec` growth on any car-controlled length (bplist documents are capped
at 1 MiB, iAP2 reassembly at the negotiated maximum, IPC lines at 256 KiB, HTTP bodies at 4 KiB).

---

## 8. Configuration

One file, `/etc/carlink/carlink.toml` (override with `$CARLINK_CONFIG` or `--config`). Every key
is optional. The generated reference with all defaults is `deploy/carlink.example.toml`
(`cargo run -p carlink-core --example default_config`; a core test fails when the file is stale). Unknown keys are warned about, not fatal.

| Section | Owner crate | What it holds |
|---|---|---|
| `[general]` | all | `data_dir`, `runtime_dir`, `secrets_dir`, `enforce_secret_permissions`, `log_level`, `log_dir`, `units`, `locale`, `pick_up = true` (go on where the last drive stopped), `play_at_start = true` (the last song after each start of the car) |
| `[safety]` | daemon, shell, assistant, apps | `allow_video_in_motion = true`, `allow_keyboard_in_motion = true`, `moving_threshold_mps` |
| `[usb]`, `[usb.identity]`, `[usb.power]` | usb | identity (VID/PID/bcdDevice/strings/serial format and rotation), configfs paths, UDC and role-switch method/path, `uac1_*`, `hide_carplay`, `usbmux_mode_reply`, `unknown_vendor_out`, `role_switch_on_any_value`, all timers of spec 01 §8.4, `ncm = "userspace" \| "kernel"`, TAP name, NCM alt-setting delay and NTB caps, `car_device_ids`, `reattach_wait_ms`, `reattach_max`, `transfer_retries`, `known_cars_path`, probe log and sampling, brown-out loop limit, `supply = "car_vbus" \| "car_vbus_holdup" \| "separate5v"` |
| `[iap2]`, `[iap2.link]` | iap2 | `start_strategy = "reject_start_session" \| "modern"`, strategy persistence, `device_name = "FordPiLink"`, device UUID and its file, optional transport identifiers, the UNCONFIRMED protocol switches (`send_gate`, `auth_first`, `advertised_*`, `ack_session_mode`, `echo_detect_when_open`, `eak_without_unacked_is_fatal`, `challenge_ladder_rsa`), time update and offsets, location sentences, vehicle status request, fake battery, deadlines, link parameters, trace switches |
| `[carplay]`, `.identity`, `.video`, `.audio`, `.voice` | airplay | identity constants of spec 03 §13, `security_order`, `pairing_pin = "3939"`, pairing store, `start_trigger`, `setup_path`, `record_before_streams`, `initial_screen_sync`, `audio_sync_packets`, `view_areas`, `always_content_length`, `identity.name = "FordPiLink"`, forced size / fps / bitrate / keyframe interval / `extended_video_config = false`, RTP packet size, rate preferences, jitter, gesture and speech timers, `single_speech_mode` |
| `[media]` | media | Wayland socket, capture and encoder back ends, encoder core/threads, `ffmpeg_path`, `x264_preset`, captured `output_name` and its rate `output_hz` (0: as the car), uinput device, `pw-*` paths, sink and source names, block size, silence gate |
| `[shell]` | shell, daemon | `title = "FordPiLink"`, `ipc_addr` (loopback only), spawn command, bench size, theme, `map_quality = "automatic"` (or `sharp`, `balanced`, `smooth`), scale, minimum touch target, banner time |
| `[apps.waydroid]`, `[apps.youtube]`, `[apps.spotify]` | apps | commands, timeouts, `dock_px = 148`, intent method, mock location method (`auto`, `companion`, `shell`) and companion package, `smooth_location = true`, `location_hz = 2` (1 to 5), `car_position_delay_ms = 800` (0 to 3000), `quiet_apps = true` (no banners, no floating maps), `redraw_after_resize = true`, Chromium profile / DevTools port / allowed hosts / quality cap, `shorts_autoplay = false` (the next Short comes by itself; the switch in the page and in Settings changes it), Spotify client id, `refresh_token_file`, device name, Connect device switch |
| `[apps.starlink]` | apps, daemon | `account_url`, `profile_dir`, `dish_addr = "192.168.100.1:9200"`, `page_scale_pct`, `dark`, `close_after_min = 10` |
| `[nav]`, `.geocoder`, `.link_expansion`, `.control` | apps | default app, arrival policy, recents, home / work, provider order, base URLs and key files, short-link allow-list and limits, fuel radius rules; `.control`: operating the apps by voice (`enabled`), corrected Waze labels (`waze_labels`), `diagnostic` |
| `[http]` | apps | interface / bind address, port 8787, hostname, pairing code TTL and lockout, token store, rate limits, body limits |
| `[phone]` | phone | backend (`auto`, `pipewire_telephony`, `ofono`), adapter, `alias = "FordPiLink"`, pairing timeout, `bluetooth`, `auto_connect`, `play_audio` and `to_spotify` (switches in Settings), PBAP and its refresh, ringtone, `bridge_audio`, `hfp_input_node_pattern` / `hfp_output_node_pattern` |
| `[vehicle]`, `.obd`, `.gpsd` | vehicle | staleness, tank size, default consumption, range estimate, low-range threshold, iAP2 unit knobs (`iap2_range_unit`, `iap2_temperature_divisor`, `iap2_temperature_unit`), NMEA FIFO, ELM327 device / baud / protocol / intervals (`engine_off_interval_ms`) / extra PIDs, gpsd address |
| `[assistant]`, `.pricing`, `.transcription`, `.vad`, `.responses`, `.tts`, `.live`, `.realtime`, `.tools` | assistant | `backend = "live"` (or `pipeline`), `daily_budget_usd`, `usage_path` and the prices behind the estimate, `.live`: URL, model, voice, `speech_eagerness`, `start_timeout_ms`, `fallback_to_pipeline`, `hold_reply_until_quiet`; `api_key_file`, `allowed_hosts`, sample rate, half duplex, timers; transcription model `gpt-live-transcribe` and its WebSocket URL, delay, languages, keywords; local VAD (`end_silence_ms = 2000`); Responses model `gpt-6-luna`, URL, reasoning effort, web search, tool rounds, instructions; TTS mode, voice, models and URLs; Realtime back end (not implemented); tool timeouts, call confirmation, disabled tools |
| `[mcp]` | assistant | optional loopback HTTP transport for the tool server |

Keys without a default value are not in the generated reference:

| Section | Keys |
|---|---|
| `[usb]` | `udc`, `role_switch_path` (the file to write to, needed with `role_switch = "path"`) |
| `[usb.identity]` | `serial` |
| `[iap2]` | `usb_transport_identifier`, `bluetooth_address`, `device_uuid` |
| `[carplay.video]` | `force_width`, `force_height` (pixels) |
| `[media]` | `xdg_runtime_dir` |
| `[shell]` | `scale` (for example `1.2`) |
| `[nav]` | `home`, `work` (addresses as text) |
| `[http]` | `bind_addr` |
| `[assistant]` | `organization`, `project` (sent to OpenAI as headers) |

Secrets: `assistant.api_key_file`, `apps.spotify.refresh_token_file`, `nav.geocoder.*_key_file`.
A relative name is looked up under `$CREDENTIALS_DIRECTORY` (systemd `LoadCredential=` /
`LoadCredentialEncrypted=`), then `general.secrets_dir`. Files must be mode 0600 or stricter.
Installing the OpenAI key on the Pi:

```
sudo install -d -m 0700 -o carlink -g carlink /etc/carlink/secrets
sudo install -m 0600 -o carlink -g carlink /dev/stdin /etc/carlink/secrets/openai_api_key   # paste, Ctrl-D
```

Validation refuses: a non-loopback `shell.ipc_addr` or `mcp.http_bind`; any assistant URL that is
not `https`/`wss` or whose host is not in `assistant.allowed_hosts`; sample rates other than
16000 / 24000; and the range errors listed in `Config::validate`.

---

## 9. Build rules

* Toolchain: stable Rust, edition 2024, resolver 3. Lints come from `[workspace.lints]`
  (`unsafe_code = "deny"`; a module that needs an ioctl uses a local
  `#![allow(unsafe_code)]` with a safety comment; `todo!` / `unimplemented!` / `dbg!` are errors;
  `unwrap` / `expect` / `panic!` warn outside tests).
* The development machine is Windows with no C compiler for any target. Therefore:
  1. Protocol and logic code is platform neutral and tested with `cargo test -p <crate>`.
  2. Linux-only code sits behind `#[cfg(target_os = "linux")]` and must pass
     `cargo check -p <crate> --target aarch64-unknown-linux-gnu`.
  3. Dependencies must be pure Rust for the target. Anything needing C (openh264, librespot
     audio back ends, ring, aws-lc) is behind an off-by-default feature.
* **TLS.** `ring` and `aws-lc-rs` need a C compiler for the target, so HTTPS and WSS use rustls
  with no built-in provider plus the pure-Rust `rustls-rustcrypto` provider. Library crates take
  `reqwest`, `rustls` and `tokio-tungstenite` from `[workspace.dependencies]` unchanged; the
  binary calls `rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider())`
  once at start (tests that open TLS connections do the same). This combination was verified to
  pass `cargo check --target aarch64-unknown-linux-gnu` here. `rustls-rustcrypto` is an alpha
  crate, so the installer builds natively on the Pi with the C-backed provider of the feature
  `carlinkd/tls-native`.
* **Windows path length.** The workspace sits under a very long path and MSVC `link.exe` fails
  (LNK1104) on build-script executables in `<workspace>/target`. `.cargo/config.toml` (git-ignored,
  development machine only) redirects `target-dir` to a short directory. Do not copy it to the Pi.
* One shared target directory: always pass `-p <crate>`; never run `cargo clean`.
* Finish every change with `cargo fmt -p <crate>`, `cargo clippy -p <crate> --all-targets`,
  `cargo test -p <crate>`, `cargo check -p <crate> --target aarch64-unknown-linux-gnu`.

---

## 10. First-drive test plan, ordered by risk

Each step retires the UNCONFIRMED items named; do not go on until a step passes or its fallback
knob is chosen. Bring a laptop, an inline USB power meter, and a 12 V to 5 V supply as plan B.

| # | Where | Test | Pass criterion | If it fails |
|---|---|---|---|---|
| 0 | bench | `carlinkd --simulate` (section 5.10): the whole daemon against `iap2::testing::FakeCar` + `airplay::testing::FakeCar`; shell on the bench | picture, touch, audio, voice turn, call bridge in the fakes | fix before the truck |
| 1 | bench | custom overlay: role switch device -> host -> device by sysfs with VBUS supplied externally (spec 05 §1.6) | the `usb_role` knob exists, a USB stick enumerates in host mode, Pi stays up | `usb.role_switch = "path"` together with `usb.role_switch_path` (the file of the dwc2 knob); otherwise the project needs a different USB controller |
| 2 | truck | car port current: meter + Pi idle and under load (spec 05 §2) | >= 1.5 A without droop below 4.8 V | `supply = "separate5v"` hardware |
| 3 | truck | `carlink-probe --no-switch`: enumeration and ep0 log | car reads 4 configs, sends `C0 53`, `40 40`, `40 51 wValue=1` | A/B identity knobs one at a time: `uac1_direction`, `bcd_device`, `serial_format`, `rotate_serial_on_failure` |
| 4 | truck | `carlink-probe --switch`: VBUS across the flip | no reset, `EXT5V_V` stays above 4.7 V for 2 s | hold-up stage (`car_vbus_holdup`) or separate 5 V; the boot-loop guard prevents endless resets meanwhile |
| 5 | truck | host phase: car's VID:PID and interface table; userspace NCM link comes up | TAP has a `fe80::` address, car answers neighbour discovery | `ncm_alt_setting_delay_ms`, NTB caps, then `ncm = "kernel"` |
| 6 | truck | iAP2 bring-up, log of identification | `Ready`; note whether 0x4301 is listed and whether rejection is honoured | `iap2.start_strategy = "modern"` |
| 7 | truck | CarPlay bootstrap; first-contact dump | SETUP accepted (profile A) or pairing with PIN 3939 succeeds; `/info` logged | `security_order`, `setup_path`, `start_trigger`, `record_before_streams` |
| 8 | truck | screen stream with the test pattern, then the shell | stable picture at the car's size for 10 min | `extended_video_config`, `initial_screen_sync`, bitrate, forced size |
| 9 | truck | touch and buttons | taps land within 3 mm at all four corners; HID descriptors logged | per-device quirks in `airplay::hid` |
| 10 | truck | media audio; then borrow / return by the car (FM, reverse camera) | audio plays, pauses and resumes correctly | `audio_sync_packets`, `frames_per_packet` |
| 11 | truck | voice: long press; `requestSiri` actions and the `speechRecognition` formats in `/info` | actions 2 and 3 arrive, mic packets arrive within 2 s, reply audible | on-screen mic button; `single_speech_mode`; telephony-type stream as mic fallback |
| 12 | truck | location and vehicle status over iAP2 | NMEA at 1 Hz, gear in `$PASCD`, range and temperature plausible | `iap2_range_unit`, `iap2_temperature_divisor`, `iap2_temperature_unit`; gpsd dongle; OBD for fuel |
| 13 | truck | HFP call through the car speakers and microphone | both directions clear, no echo complaint from the far end | `phone.backend = "ofono"`; `bridge_audio = false` (audio stays on the phone) |
| 14 | truck | engine crank, auto start-stop, ignition off and on | session recovers within 30 s each time, no file corruption | read-only root, hold-up hardware |
| 15 | truck | Starlink: assistant latency, Waze routing, YouTube 720p, send-from-iPhone over `fordpilink.local` | budgets of section 7; phone reaches the Pi | DHCP reservation + fixed IP in the shortcut |
| 16 | truck | ELM327 on USB-A (optional) | fuel level, speed, RPM, coolant decoded; no warning lights; bus sleeps after ignition off | `protocol`, `baud`, `pause_when_engine_off`, `engine_off_interval_ms` |
| 17 | truck, parked | voice control of Waze, in the order of `crates/carlink-apps/README.md` ("First test of the voice control") | drive, routes, settings and a stop work | correct the label in `nav.control.waze_labels` |

---

## 11. Known gaps and decisions for the owner

* **Power is the largest risk.** A Pi 5 fed only from the car's data port may brown out, and the
  car may cut VBUS for about 220 ms at the role flip. Tests 2 and 4 decide whether the single
  cable is enough or a hold-up stage / separate 5 V feed is required. The software tolerates all
  three (`usb.power.supply`).
* **The Pi 5 role switch is not confirmed in the truck.** It needs the custom overlay in `deploy/`
  and the forced host mode in `crates/carlink-usb/src/dwc2.rs` (`cap_sys_rawio`), because the
  kernel's role knob does nothing while the car powers the port (spec 01).
* **Assistant route**: GPT-Live has not been tried with the owner's account; if the project has no
  access to `gpt-live-1.2`, every press is served by the pipeline (section 3.4). The spend shown is an
  estimate from list prices, and the transcription price in it is an assumption; set a hard limit on the OpenAI project too.
* **Text to speech** (pipeline only): OpenAI's `/v1/audio/speech` models are announced to shut down on
  2027-01-06 and new integrations are pointed at the Realtime API, so `assistant.tts.mode`
  defaults to `realtime` with `speech_endpoint` as a knob. `gpt-live-transcribe` has no server
  VAD: end of speech is the button release or 2 s of quiet by the local energy VAD.
* **Motion gates are off by default** at the owner's request. They are one config line away
  (`[safety]`), and the driver remains responsible for not using the keyboard or video while
  driving.
* **Voice control of Waze has never met the real Waze.** Its labels come from help pages and other
  projects. Until the first test (section 10, row 17) expect some of them to be wrong; a wrong one makes
  a task fail, not press something else.
* **The names of Waze's settings for the map** ("Map display", "Keep map north up") come from help pages too.
  A wrong one makes `turn_map_with_car` fail and changes nothing; `nav.control.waze_labels` corrects it.
* **The empty map of Waze** is explained: a damaged tile file after a power cut (section 3.10). Deleting the
  file brought the roads back in the car. That the new check finds and mends it by itself was tested with made
  up databases on a computer, not on the Pi.
* **Wi-Fi** belongs to NetworkManager, which also keeps the passwords. `carlinkd/src/wifi` watches it
  over D-Bus and is the only one that chooses: it sets `Autoconnect` of the device to false, because
  NetworkManager takes the first profile in an order of its own and, with unlimited retries, stays with
  one that fails. A known network in range is joined 4 s after it shows up, the one last chosen on the
  screen first, then the strongest; one that failed lets the others go first. What NetworkManager joined
  before the daemon was there stays when it works. NetworkManager gets the choice back when it refuses to
  join for us (for 5 min) and, by `ExecStopPost`, whenever `carlinkd` ends. Without a network the daemon asks
  for a scan every 10 s for 5 min, every 30 s up to 30 min, and every 60 s for ever. A link that works
  is left alone. During a call the daemon asks for no scan, joins nothing by itself and builds no link anew.
  NetworkManager's own scans go on then while there is no link; there is no setting against them, and how
  many there are has to be counted on the Pi (`wifi-check.sh call`). A link without the internet is kept, unless
  its router does not answer for 90 s (`/proc/net/arp`); then it is built anew, every 5 min at most.
  `CoreEvent::InternetBack` wakes whoever waits before the next try (the Spotify device).
  The car screen joins networks with `WifiCommand`; a password goes from the shell to the daemon and on the
  stdin of `carlink-intent wifi-add` to NetworkManager. The user `carlink` has no right to change
  connections (`settings.modify.system`), because that is also the right to read all their passwords.
  A new network is a new profile, which is deleted when it does not work; then the one before is
  started again. Its UUID is in `<data_dir>/wifi.json` until it works or is really gone, also over a power cut.
  Pages to sign in (captive portals) and networks with a user name are not supported. **The D-Bus
  part is only type-checked, it has not met the real NetworkManager yet.**
* **Encoder**: no pure-Rust H.264 encoder exists; `openh264` is compiled on the Pi. On the
  Windows machine the video path is exercised with the test pattern and a stub encoder only.
* "Looks like CarPlay" means the design language (icon grid, dock, large targets, light/dark),
  with original artwork and an open font. Apple's icons, fonts and CarPlay assets are not used.
