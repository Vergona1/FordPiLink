# carlink-airplay

Phone-role CarPlay (AirPlay) session for the carlink daemon, over the USB NCM
link to the car: discovery, RTSP control, pairing, the event channel, the modes
table, the H.264 screen stream, audio in both directions, HID input and the
steering-wheel voice button.

Protocol: `docs/spec/03-carplay-session.md` and `docs/spec/07-voice-button.md`.
Public contract: `docs/ARCHITECTURE.md` section 5.3. The building blocks
(`bplist`, `rtsp`, `pairing`, `modes`, `screen`, `audio`, `hid`, `voice`,
`timing`) are sans-IO and platform neutral. mDNS, the ctrl listener and the
interface settings need Linux; elsewhere only the iAP2 start hint is a trigger.

## Usage

```rust,ignore
use carlink_airplay::{CarPlayService, LinkUp, SessionIo};

let (service, handle) = CarPlayService::new(config, SessionIo { /* channels */ });
tokio::spawn(service.run(links_rx, shutdown));
links_tx.send(LinkUp { net, hint, ready, ended, stuck }).await?;
```

One `LinkUp` per USB host session. The service discovers, dials, runs the
session and, after a failure, backs off and dials again until `ended` is true.
Before `ready` (iAP2 is up) only a start hint or an invite of the car starts a
dial. Without a picture two minutes after `ready` it gives the link up and says
so on `stuck`: only a new USB host phase can help then.
`handle` is cheap to clone. It implements `SpeechAudio` (the car's microphone
and speakers for the assistant and for calls) and has `is_streaming`,
`display`, `car_info`, `request_ui`, `set_phone_call_active` and
`set_turn_by_turn_active`. The last two are remembered: a session announces
them even when they changed while it was still being set up.

What the daemon can rely on:

- `VideoRequest::Start` begins a session's video. Frames queued before it are
  discarded.
- When the car takes the screen, or the session ends, fingers that are down
  get `TouchPhase::Cancel`. A finger that landed on the car's own screen is
  not reported until it has lifted.
- When the session ends, held buttons and a held voice button are released.
- MainAudio priority is telephony, assistant, alert, media. The loser's stream
  closes with `SpeechCloseReason::Preempted`. `set_phone_call_active(true)`
  closes the assistant's stream and refuses a new one until the call ends.
- Navigation prompts are dropped during a voice turn, and so is the rest of a
  prompt that the turn interrupted.

### HID over iAP2

Some cars send HID reports over iAP2 (0x6800 to 0x6803) and not on the CarPlay
event channel. `hid::CarHidDecoder` turns those messages into `InputEvent`s:

```rust,ignore
let mut decoder = CarHidDecoder::new(config.carplay.voice, display);
for event in decoder.on_message(&message, mono_ms()) { /* input channel */ }
// At decoder.next_deadline(): decoder.tick(mono_ms())
// When the iAP2 session ends: decoder.release_all(mono_ms())
```

Voice usages come out as `InputEvent::Voice`, and only when
`carplay.voice.accept_hid_voice_usage` is set.

### Logs

`general.log_dir` receives a first-contact file per car (`carplay
.first_contact_dump`): the mDNS record, the SETUP replies, `/info`, the HID
descriptors and the time of every bootstrap step. During a voice turn every
`modesChanged` is logged, and every 2 s the microphone packet count, dropped
packets, RMS and peak. An unmapped HID usage is logged once with its page and
id.

## Simulated car

`testing::FakeCar` is a car on loopback, on every platform. It speaks both
security profiles, decrypts the screen and audio, sends touch, voice button,
`changeModes` and microphone audio, and records what it saw in `Observed`.

```rust,ignore
let car = FakeCar::start_with(FakeCarOptions::default()).await?;
// LinkUp.net: NetLink { ifname: "sim0", ifindex: 0, mac: 02:00:00:00:00:01 }
// Start hint: addresses ["127.0.0.1"], port Some(car.control_port)
```

`ifindex: 0` marks a link without a network interface: discovery is skipped, so
nothing waits for a link-local address. The lists in `Observed` that grow with
time are bounded and `reports` need not be read, so the fake can run for hours. `violations` lists
what a real car would object to; it is empty in a good session.
`tests/simulate.rs` drives a full session this way from outside the crate.

The fake follows our reading of the specification. It cannot show that a real
head unit agrees.

## Configuration

Everything is under `[carplay]`. Switches worth knowing on first contact with a
car: `security_order`, `setup_path`, `record_before_streams`,
`initial_screen_sync`, `view_areas`, `always_content_length`,
`audio_sync_packets`,
`video.extended_video_config`, `audio.alt_audio_enabled` and
`voice.accept_hid_voice_usage`.

## Gaps

Need the truck:

- A Ford SYNC 4 (2022) accepts an unpaired session (profile A) and shows
  1334x882 at 30 fps; its screen reports one finger. Whether it offers a wider
  view area with `view_areas` on is unconfirmed. After two failed sessions in a
  row the feature is left out. The log names the features that were agreed on, the
  areas, the start of the first video header and every `forceKeyFrame`.
- Whether SYNC 4 answers `requestViewArea` is unconfirmed. We send it when the user
  asks for the other size: one at a time, with a limit of 2 s. The layout changes only
  with the car's `updateViewArea`, also when that comes late. The stream keeps its
  size; the car gets a new video header and a key frame. A car that refuses or says
  nothing changes nothing.

Not implemented:

- Only PCM audio. A car that lists no usable PCM format gets no audio.
- `setLimitedUI`, `showUI`, `stopUI`, `iAPSendMessage`,
  `updateVehicleInformation` and unknown commands are answered with 200 and
  logged. `carlink-core` has no event for them. The `url` of `requestUI` is
  logged only.
- `duckAudio` and `unduckAudio` are not sent.
- Only the main display is used; an instrument cluster display is ignored.

## REQUESTS

- `carlinkd`: feed `Iap2Event::Hid` to `hid::CarHidDecoder` as shown above,
  send the result to the input channel, and publish `CoreEvent::Voice` for
  each `InputEvent::Voice` it produces. The session does the same for its own
  voice button.
- `carlinkd`: call `set_display` on that decoder at `CoreEvent::Display`, and
  `set_touch_enabled` at `CoreEvent::ScreenOwned`.
- `carlinkd`: call `set_phone_call_active` at every start and end of a call.
- `carlink-core`: an event for `setLimitedUI`, if the UI is to follow it.
