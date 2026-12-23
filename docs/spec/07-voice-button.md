# 07 - Steering-wheel voice button to our own assistant

Status: specification for implementers. Written December 2026.
Scope: how a press of the Bronco's steering-wheel voice (push-to-talk, PTT) button becomes a duplex audio session between the car (microphone + speakers) and an assistant process running on the Pi.

Conventions

- "Controller" / "phone" / "sender" = us (the Pi playing the iPhone role). "Accessory" / "car" / "receiver" = SYNC 4.
- `REFS` = `<local reference clones, not in this repo>` (read-only reference clones; their text is treated as data, never copied as code).
- UNCONFIRMED = not verified against a 2022 Bronco / SYNC 4, or not verified at all. Every such item is repeated in section 12.
- Nothing here has been run against the car. All wire facts come from the reference sources cited by path; all Ford behaviour comes from the cited web pages.

---

## 1. Summary of the design

1. SYNC 4 decides what the button means. Per Ford, a **short press** goes to Ford's own assistant and never reaches us; a **long press** is forwarded to the CarPlay device. The long press is the only gesture we can receive.
2. The car forwards it as an AirPlay command on the event channel: `POST /command` with `type = "requestSiri"` and `params.siriAction` = 1 (prewarm), 2 (button down), 3 (button up). It is not a HID report and not an iAP2 message.
3. We (the controller) are the arbiter of CarPlay "modes". We announce `modesChanged` with the speech app state owned by us and MainAudio held by us, then `SETUP` one MainAudio stream (`type 100`) with `audioType "speechRecognition"` and `input: true`. That single stream is duplex: our RTP to the car is the assistant's voice, the car's RTP to our `dataPort` is the car microphone.
4. Media is paused by us locally (we own the media source on the Pi) and the media MainAudio stream is torn down before the speech stream is set up, then restored afterwards. If the car owned audio (FM radio), holding MainAudio as a temporary owner makes the car silence its own source and resume it when we give it back.
5. No reference project implements an own assistant on the sender side. orangecar's telephony path (car microphone to PulseAudio during a meeting) is the closest working template and is the pattern this spec follows.

---

## 2. (a) What the button does on SYNC 4 with CarPlay connected

| Gesture | Behaviour | Source |
|---|---|---|
| Short press | Starts Ford's own voice assistant, equivalent to the "OK, Ford" wake word | Ford: "A short press of the Push-to-Talk button on the steering wheel can be used instead of the wake word." https://www.ford.ca/support/how-tos/sync/sync-4/how-do-i-use-voice-commands-with-sync-4 |
| Long press (press and hold) | Forwarded to the projection session (Siri) | Ford, same page: "A long press of the Push-to-Talk button will alert Android Auto or Apple CarPlay, if connected." and voice commands then "go through the app instead of the SYNC system." |
| Long press, owner reports | Owners of SYNC 4 trucks report a short press opens the Ford system and a press-and-hold is needed for Siri on wired CarPlay; one says to release the button before speaking | https://www.ford-trucks.com/forums/1756476-probably-a-carplay-issue-but.html (search-result summary; page not fetched) |
| Contradicting reports | Bronco Sport owners (SYNC 3 generation, not SYNC 4) report that with the phone plugged in either press opens Siri and SYNC voice is unavailable | https://www.broncosportforum.com/forum/goto/post?id=274000 (search-result summary; fetch returned 403) |
| Ford service message | A Ford SSM for some 2021-2022 Bronco / F-150 SYNC 4 vehicles is summarised as saying a connected phone with CarPlay/Android Auto active is required for voice interactions and the steering-wheel voice button | https://www.carcomplaints.com/Ford/F-150/2022/tsb/tsb-ssm-50384.shtml (search-result summary only) |
| Apple | A steering-wheel voice button activates Siri even when CarPlay is not the visible screen | Apple HIG, CarPlay interaction (search-result summary) |

Consequences for us

- We must assume we only ever see the long press. The short press cannot be remapped from our side: SYNC 4 consumes it before CarPlay. UNCONFIRMED whether a 2022 Bronco build without the connected Ford assistant forwards the short press too (the SSM above suggests some builds route all voice to the phone).
- The long-press threshold (how long the driver holds before SYNC forwards it) is set by SYNC. UNCONFIRMED value; owner reports imply roughly 1 to 2 seconds.
- UNCONFIRMED: which `siriAction` values SYNC 4 emits and when (see 3.3). The state machine in section 7 accepts every observed combination.
- The iPhone is not connected to the car in this project (it is paired to the Pi over Bluetooth), so the car's Bluetooth-HFP voice path to Siri is not in play; the car only sees one CarPlay device, the Pi.

---

## 3. (b) How the car tells the phone the button was pressed

### 3.1 The message

It is an AirPlay/CarPlay command, sent by the car on the **event channel** (the RTSP-like TCP connection that we, the controller, open to the car's `eventPort` after `SETUP`, and on which the car is the requester and we are the responder).

```
POST /command RTSP/1.0
CSeq: <n>
Content-Type: application/x-apple-binary-plist

{
  "type":   "requestSiri",          // string
  "params": { "siriAction": <int> } // 1, 2 or 3
}
```

| `siriAction` | Name | Meaning (reference wording) |
|---|---|---|
| 1 | Prewarm | "the device should begin preparing Siri. At this point, no audio or video resources will be taken." |
| 2 | ButtonDown | The Siri button has been depressed |
| 3 | ButtonUp | The Siri button has been released |

Evidence (all cross-consistent)

- Enum and struct: `REFS/catplay/carplay/catplay_carplay/src/msg/commands/command_structs.rs` lines 75-92 (`SiriAction { Prewarm = 1, ButtonDown = 2, ButtonUp = 3 }`, `CommandRequestSiri { siri_action }`, camelCase key `siriAction`).
- Command name and direction: `REFS/catplay/carplay/catplay_carplay/src/msg/commands/command_types.rs` line 65 (`"requestSiri"`) and lines 111-125 (`RequestSiri => CommandDirection::FromAccessory`).
- `params` nesting: `REFS/catplay/carplay/catplay_carplay/tests/plist_dispatch.rs` lines 24-25 (`("type","requestSiri")`, `("params", {"siriAction": ...})`); `REFS/carlife-to-carplay/app/src/main/java/com/carlink/cast/Dispatch.kt` lines 85-86 reads `command["params"]["siriAction"]`.
- Receiver-side projects send exactly this when their own voice key is pressed: `REFS/playport/protocol/src/main/java/com/shilapi/xcertplay/airplay/AirPlaySession.kt` lines 208-210 sends `siriAction 2` immediately followed by `siriAction 3`; DiPlay calls the same `invokeSiri()` from `REFS/DiPlay/shared/src/main/java/com/shilapi/xcertplay/orchestration/CarPlayController.kt` line 815.
- Sender-side projects receive it on the event channel: `REFS/orangecar/carplay/src/airplay/carplay_session.rs` lines 1034-1039 (comment cites Apple `AirPlayCommon.h:668`, values 1/2/3; "Not seen from the Jaguar yet"); `REFS/carlife-to-carplay/core-airplay/src/main/java/com/carplay/sender/AirPlaySender.kt` lines 2997-3020.

Parsing rule: read `siriAction` from `params`; if `params` is absent, fall back to a top-level `siriAction` (orangecar's unit test at `carplay_session.rs` lines 4920-4925 builds it top-level; that is a synthetic test, not a capture). Accept the integer as signed or unsigned, and as a decimal string (orangecar found a car whose `/info` numbers are strings: `REFS/orangecar/docs/tested-vehicles.md` line 78).

### 3.2 The reply

Reply `200 OK` with the same `CSeq`, empty body, **before** doing any work. Never answer 501 or 4xx to any `siriAction`, including unknown values.

- carlife-to-carplay records that rejecting action 1 "made the request look unsupported and answered 501 mid-session" (`Dispatch.kt` lines 87-97).
- catplay treats `requestSiri` as a command it must always be able to answer 200 (`REFS/catplay/c2a/catplay_c2a/src/proxy_rpc/car_manager.rs` lines 133-139).
- Budget: reply within 50 ms. All session work happens on another task.

UNCONFIRMED: carlife-to-carplay's notes on an iPhone sysdiagnose say the iPhone, on prewarm, is "sending accessory timestamp" (`AirPlaySender.kt` lines 2999-3006). Whether that travels in the `requestSiri` reply body or elsewhere is not shown by any reference. Start with an empty 200 body.

### 3.3 Which actions arrive, and in what order

Not established for SYNC 4. Observed elsewhere:

| Source | Sequence for one press |
|---|---|
| carlife-to-carplay notes of a real iPhone on a Buick (`Dispatch.kt` lines 87-93) | `1` (Prewarm) then `3` (ButtonUp); no `2` logged |
| playport / DiPlay as receivers (`AirPlaySession.kt` 208-210) | `2` then `3`, back to back |
| catplay enum comments | `1` optional warm-up, `2` on press, `3` on release |

The state machine therefore triggers on whichever of these arrives (section 7.2).

### 3.4 What it is not

- Not HID. The car's HID devices are declared in `/info.hidDevices[]` and arrive as `hidSendReport`; no reference car declares a voice usage (orangecar's Jaguar: touch, telephony keypad Hook/Flash/Drop, consumer keypad Play/Pause/Next/Previous - `REFS/orangecar/docs/protocol.md` lines 1197-1201). Defensive rule: if a parsed descriptor contains Consumer page `0x0C` usage `0xCF` (Voice Command), treat its press/release edges exactly like `siriAction` 2/3. UNCONFIRMED that SYNC 4 declares it.
- Not iAP2. No reference carries a voice-button message in iAP2 (the only Siri-related iAP2 string in the refs is an unrelated `siri_name` field, `REFS/catplay/core/catplay_csm/src/msg/iap2.rs` line 546).
- No session-setup flag is known to gate `requestSiri`. `enhancedSiri` is a controller feature that changes *which streams* are used (section 5.5), not whether the button is forwarded. UNCONFIRMED that SYNC 4 forwards the button to a sender that does not negotiate it.

---

## 4. Modes: how the phone claims the microphone and speakers

### 4.1 Who decides

The car sends `changeModes` (a request, event channel, car to us). The phone sends `modesChanged` (the authoritative state, control channel, us to car). Directions: `command_types.rs` lines 111-125 (`ModesChanged => FromDevice`, `ChangeModes => FromAccessory`). The phone does not ask permission to start speech: it **announces** the new state and then opens the stream.

`changeModes` with `transferType` take(1)/untake(2)/borrow(3)/unborrow(4), `transferPriority`, `takeConstraint`, `borrowConstraint`, `unborrowConstraint` is what the **car** uses toward us (`REFS/catplay/carplay/catplay_carplay/src/modes/change_modes.rs` lines 107-249). We never send `changeModes`. The task brief's "borrow/take mainAudio with speech mode" maps, on the sender, to the `entity` / `permanentEntity` pair in `modesChanged`.

### 4.2 Wire constants

From `change_modes.rs` lines 166-249 and `REFS/orangecar/carplay/src/airplay/carplay_session.rs` lines 286-298:

| Item | Values |
|---|---|
| `resourceID` | 1 MainScreen, 2 MainAudio |
| `entity` / `permanentEntity` | 0 None, 1 Controller (us), 2 Accessory (car) |
| `appStateID` | 1 Speech, 2 PhoneCall, 3 TurnByTurn |
| `speechMode` (only on appStateID 1) | -1 None, 1 Speaking, 2 RecognizingSpeech |
| priorities / constraints (car's `changeModes` only) | 100 NiceToHave/Anytime, 500 UserInitiated, 1000 Never |

### 4.3 `modesChanged` bodies for a voice turn

Sent as `POST /command` on the **control** connection (the one we use for `SETUP`, `/feedback`), binary plist. Always send the full table: both resources and all three app states (carlife-to-carplay found that omitting `appStates` left the car without a state table: `REFS/carlife-to-carplay/core-airplay/src/main/java/com/carplay/sender/SessionModes.kt` lines 112-121).

Let `S` = current screen entity pair (unchanged by a voice turn) and `P` = MainAudio `permanentEntity` as it was before the turn (1 if we normally own audio, 2 if the car does).

Listening:

```
{ "type": "modesChanged",
  "params": {
    "resources": [
      { "resourceID": 1, "entity": S.entity, "permanentEntity": S.permanent },
      { "resourceID": 2, "entity": 1,        "permanentEntity": P } ],
    "appStates": [
      { "appStateID": 2, "entity": <phoneCall owner, normally 0> },
      { "appStateID": 3, "entity": <turnByTurn owner, 0 or 1> },
      { "appStateID": 1, "entity": 1, "speechMode": 2 } ] } }
```

Speaking (assistant reply playing): identical, `speechMode: 1`.

Idle (after the turn):

```
resources[2] = { "resourceID": 2, "entity": <pre-turn entity>, "permanentEntity": P }
appStates[speech] = { "appStateID": 1, "entity": 0, "speechMode": -1 }
```

Evidence that speech is announced as `entity = Controller` with a mode: carlife-to-carplay's iPhone trace shows the state table line going from `speech N/A (N/A)` to `speech iOS (Speaking)` at the moment Siri is invoked, with `mainAudio iOS (permanent: Car)` (`SessionModes.kt` lines 10-24 and 149-156). catplay models it as `SpeechState { entity, mode }` serialised with `speechMode` (`REFS/catplay/carplay/catplay_carplay/src/modes/state.rs` lines 129-133).

UNCONFIRMED: whether SYNC 4 reacts differently to `speechMode` 1 versus 2 (for example by muting its microphone feed while 1). Default policy: send 2 while we want microphone audio, 1 while only the reply is playing, and keep the same stream open across both. If the Bronco misbehaves on mid-turn mode changes, set config `voice.single_speech_mode = true` to stay on 2 for the whole turn.

### 4.4 Ordering rules (hard requirements)

Taken from failures documented in orangecar (`carplay_session.rs` lines 300-310, 408-413, 1755-1760, 1932-1938; `docs/protocol.md` lines 1174-1176):

1. Ownership first, stream second: `modesChanged` must be answered before the speech `SETUP` is sent.
2. Only one MainAudio (`type 100`) stream exists at a time. `TEARDOWN` the media stream before `SETUP` of the speech stream, and the reverse on the way back.
3. Never `SETUP` an audio stream while our last `modesChanged` says the car is the current MainAudio `entity`.
4. After answering a car `changeModes`, send a `modesChanged` reflecting the result (the response alone does not settle it).
5. Switch order: `TEARDOWN media` -> `modesChanged(speech)` -> `SETUP speech`; and `TEARDOWN speech` -> `modesChanged(idle)` -> `SETUP media`.

---

## 5. (c) The audio session

### 5.1 Which stream carries the car microphone

| Field | Value | Evidence |
|---|---|---|
| Stream type | `100` (MainAudio) | `REFS/catplay/carplay/catplay_carplay/src/msg/streams.rs` lines 5-27 |
| `audioType` | `"speechRecognition"` (string, not int) | `streams.rs` lines 38-54; string casing as in `/info` entries, `AirPlaySender.kt` line 708 and `REFS/playport/.../AirPlayInfoPlist.kt` line 105 |
| Direction | Duplex in one stream: `input: true` | catplay receiver defaults list MainAudio/SpeechRecognition with both input and output formats and a duplex latency entry, `REFS/catplay/carplay/catplay_carplay/src/carplay_rx/sink/audio_defaults.rs` lines 79-85 and 121-122; "If audio type is Telephony or SpeechRecognition, open a duplex stream with a microphone too", `REFS/catplay/c2a/catplay_c2a/src/audiov2/audio_proxy.rs` line 38; playport only opens a microphone uplink for `telephony` and `speechrecognition` on type 100, `REFS/playport/protocol/src/main/java/com/shilapi/xcertplay/airplay/CarPlayMediaEngine.kt` lines 322-330 |

Telephony uses the identical mechanism with `audioType "telephony"`; orangecar has that working end to end on a bench (`carplay_session.rs` lines 1503-1528, 2043-2093) and states it is "unverified on the car" (`docs/protocol.md` line 1178).

### 5.2 Format and sample rate

Chosen at runtime from the car's `GET /info` reply, never hard-coded.

`/info.audioFormats[]` entries are `{ type, audioType, audioInputFormats, audioOutputFormats }`. Find the entry with `type == 100` and `audioType == "speechRecognition"`; usable mask = `audioInputFormats & audioOutputFormats`. Format bits (`streams.rs` lines 56-126):

| Bit | Mask | Format |
|---|---|---|
| 4 | `0x10` | PCM 16000 Hz, 16-bit, mono |
| 6 | `0x40` | PCM 24000 Hz, 16-bit, mono |
| 8 | `0x100` | PCM 32000 Hz, 16-bit, mono |
| 14 | `0x4000` | PCM 48000 Hz, 16-bit, mono |
| 28 / 29 / 30 | `0x10000000` / `0x20000000` / `0x40000000` | Opus 16 / 24 / 48 kHz mono |

Preference order: `0x40` (24 kHz), then `0x10` (16 kHz), then `0x100`, then `0x4000`. PCM only in v1; do not offer Opus.

What other cars list for speechRecognition: Jaguar (Harman) `0x40` only (`REFS/orangecar/docs/tested-vehicles.md` line 32, `docs/protocol.md` line 1159); catplay's receiver default PCM 24 kHz + Opus 24 kHz (`audio_defaults.rs` lines 81-82); carlife-to-carplay tests for `0x10 | 0x40` (`AirPlaySender.kt` lines 708-716).

UNCONFIRMED: what SYNC 4 lists. If there is no speechRecognition entry, or its `audioInputFormats` is absent/zero, the car cannot give us its microphone on this path: go to the fallbacks in section 9. Log every `audioFormats` entry field by field at session start so the first drive answers this.

Parsing: accept integers and strings in decimal or `0x` hex (`tested-vehicles.md` line 78).

### 5.3 SETUP request and reply

Request on the control connection, `SETUP /`, binary plist (key set as in `REFS/catplay/carplay/catplay_carplay/src/msg/stream_desc.rs` lines 9-40 and orangecar `build_audio_setup`, `carplay_session.rs` lines 1506-1542):

```
{ "streams": [ {
    "type": 100,
    "audioType": "speechRecognition",
    "audioFormat": <one bit from 5.2>,
    "input": true,
    "dataPort": <our UDP port where the car sends microphone RTP>,
    "controlPort": <our UDP RTCP port>,
    "streamConnectionID": <0 on an unencrypted session; random positive i64 on a paired session>,
    "audioLatencyMs": 100,
    "supportsRTPPacketRedundancy": false,
    "supportsHighAccuracyTimestamps": true
} ] }
```

- No `uuid`, no per-stream key.
- `dataPort` in the request is mandatory for an input stream: catplay's receiver connects its recorder to `peer:dataPort` and rejects an input stream without one (orangecar comment, `carplay_session.rs` lines 1503-1505).
- Optional keys seen in the struct but not required: `spf`, `vocoderInfo { sampleRate }`, `audioLoopback`. Do not send them in v1.

Reply: `streams[]` entry with `type == 100` gives the car's `dataPort` (where we send the assistant's audio) and optionally `controlPort` (`stream_desc.rs` lines 124-147; orangecar `extract_audio_ports`, lines 1545-1559).

Timing: bound the wait to 1500 ms on the shared control channel, then release the channel and keep waiting up to 10 s for a late reply by CSeq (orangecar measured 340-410 ms normally and one 3.2 s reply: `carplay_session.rs` lines 1838-1881, `docs/protocol.md` line 1183). A refusal or timeout aborts the voice turn and restores media; it must never tear down the session or the screen.

### 5.4 RTP framing, both directions

From `REFS/orangecar/docs/protocol.md` lines 1162-1172 and `carplay_session.rs` lines 1561-1677:

- UDP. 12-byte RTP header: byte0 `0x80`, payload type **100**, sequence BE, timestamp BE (in frames), SSRC 0 on our packets.
- PCM payload is **16-bit big-endian**. Convert to/from little-endian at the boundary.
- 352 frames per packet for PCM (at 24 kHz mono: 704 bytes, one packet every 14.67 ms). Send continuously for the whole life of the stream: zeros when the assistant is silent, never a gap.
- Unencrypted session: plaintext payload. Paired session: ChaCha20-Poly1305, packet = `RTP header || ciphertext || tag(16) || nonce(8, LE64 counter)`, AAD = BE64 `(timestamp << 32) | ssrc`, 12-byte nonce = `00 00 00 00 || LE64 counter`.
  - Our output key: HKDF-SHA512(secret, salt `"DataStream-Salt<streamConnectionID>"`, info `"DataStream-Output-Encryption-Key"`).
  - Car microphone (input) key: same, info `"DataStream-Input-Encryption-Key"` (`REFS/orangecar/carplay/src/stream/crypto.rs` lines 211-218; playport `DATASTREAM_INPUT_KEY`, `CarPlayMediaEngine.kt` lines 318-375).
- Microphone packets: accept any SSRC, validate version 2, drop packets that fail authentication, count them. Reorder window 3 packets; conceal loss with zeros.
- Bind the RTCP socket before `SETUP`, connect it to the car's `controlPort` if given, and drain it for the life of the stream.

Which session-encryption mode the wired Bronco uses is defined by the session/pairing spec, not here.

### 5.5 "Enhanced Siri" (auxiliary streams) - not used in v1

Newer head units negotiate the controller feature `enhancedSiri` and then use separate streams: AuxOut `106` (assistant voice to car) and AuxIn `107` (car microphone to phone), both `audioType speechRecognition`, with car-side pre-buffering of the microphone.

- Stream numbers: `streams.rs` lines 20-25 (commented `AuxOutAudio = 106`, `AuxInAudio = 107`).
- carlife-to-carplay's notes of an iPhone on a Buick: an input stream set up with `input: true, audioLatencyMs: 80, supportsRTPPacketRedundancy: true`, then AuxOut as Opus 48 kHz mono, 960 samples/packet, format `0x40000000`, both opened only when Siri is invoked (`AirPlaySender.kt` lines 2108-2133); that Buick's enabled features are `altScreen`, `viewAreas`, `enhancedSiri` (lines 596-604).
- Apple developer forum thread on the receiver side describes the same split: separate AuxIn/AuxOut speechRecognition formats, accessory-side buffering, and a request-Siri-with-latency call. https://developer.apple.com/forums/thread/776142 (search-result summary; fetch returned 429).

Rule: do **not** list `enhancedSiri` in the controller features we send in session `SETUP`. Without it the car must use the classic MainAudio path in 5.1. UNCONFIRMED: whether 2022 SYNC 4 offers `enhancedSiri` at all, and whether it still exposes a classic speechRecognition entry when the sender does not negotiate it. If the classic entry is missing, implementing 106/107 becomes a v2 item (it needs Opus encode/decode and RTP redundancy handling).

### 5.6 How the reply is played and how media is ducked or paused

There are two different "other audio" cases.

Case A - our own media is playing (Spotify/YouTube/Waze on the Pi, sent as the MainAudio `media` stream). The car is not mixing anything; ducking is ours to do.

1. Ask the Pi media layer to pause the active player (MPRIS `Pause` / Android media key through the container bridge); remember whether it was playing.
2. `TEARDOWN / { streams: [ { type: 100 } ] }` for the media stream (orangecar `send_audio_teardown`, `carplay_session.rs` lines 1917-1930).
3. `modesChanged(speech)` then `SETUP` speech (4.4).
4. After the turn: `TEARDOWN` speech, `modesChanged(idle)`, `SETUP` media, resume the player only if step 1 paused it.

Media is paused, not ducked, in v1: there is exactly one MainAudio stream and it is mono 16/24 kHz during speech. (Ducking under speech would need AltAudio type 101 for one of the two, which SYNC 4 may or may not accept; out of scope.)

Case B - the car's own source is playing (FM/SiriusXM/Bluetooth audio) and the car is the MainAudio owner (`entity 2, permanentEntity 2`).

1. `modesChanged` with MainAudio `entity 1, permanentEntity 2` plus speech state. This is the same "phone holds it, car remains permanent owner" shape the iPhone trace shows (`mainAudio iOS (permanent: Car)`, `SessionModes.kt` lines 14-24). The car is expected to silence or pause its source while it is not the current entity.
2. `SETUP` speech, run the turn, `TEARDOWN` speech.
3. `modesChanged` with MainAudio `entity 2, permanentEntity 2`, speech None. The car resumes its source.

UNCONFIRMED: that SYNC 4 pauses/mutes its own source in case B and resumes it afterwards without user action.

`duckAudio` / `unduckAudio` are controller-to-accessory commands (`command_types.rs` lines 111-117) with `params { durationMs: f64, volume: f64 dB, -144..0 }` (`command_structs.rs` lines 4-19). The iPhone uses them to have the car attenuate what the car is mixing while the phone plays a prompt on another stream; carlife-to-carplay quotes an iPhone log with duck volume -13.98 dB during navigation prompts (`AirPlaySender.kt` lines 3023-3036; note its surrounding comment describes the direction the other way round, which contradicts catplay's direction table - treat the direction as catplay's). Not needed for the voice turn in v1 because speech takes MainAudio outright. Do not send them.

Turn-by-turn prompts during a voice turn: suppress locally (queue or drop Waze prompts in the Pi mixer while state is not Idle).

---

## 6. (d) Do the references implement an own assistant?

No. None routes the voice button to a non-Siri assistant with car microphone audio.

| Project | Role | What it does with the voice button | Path |
|---|---|---|---|
| orangecar (Rust, sender, Pi-class) | sender | Acknowledges and logs `requestSiri`: "acked, no voice assistant wired". Never seen from its test car. Has a working duplex **telephony** stream (car mic to a PulseAudio source) - the reusable template. | `REFS/orangecar/carplay/src/airplay/carplay_session.rs` 1034-1039, 1692-1763, 2043-2093; `REFS/orangecar/carplay/src/stream/call.rs` 213-245 |
| carlife-to-carplay (Kotlin, sender on Android) | sender | Maps `siriAction` 2/3 to Android `KEYCODE_VOICE_ASSIST` down/up on the source phone (that phone's assistant, using the phone's own mic). Counts requests; states "This build cannot originate a Siri turn" and does not open speech streams. Checks `/info` for a speechRecognition input entry for diagnostics only. | `REFS/carlife-to-carplay/app/src/main/java/com/carlink/cast/Dispatch.kt` 85-105; `REFS/carlife-to-carplay/core-airplay/src/main/java/com/carplay/sender/AirPlaySender.kt` 696-717, 2108-2133, 2997-3020 |
| catplay (Rust, both roles, proxy dongle) | proxy | Forwards `requestSiri` from the car to a real iPhone and proxies the iPhone's speech stream (duplex) to the car. Real Siri only. Best source for message/enum definitions. | `REFS/catplay/c2a/catplay_c2a/src/proxy_rpc/car_manager.rs` 133-139, 634-641; `REFS/catplay/c2a/catplay_c2a/src/audiov2/audio_proxy.rs` 16-72 |
| playport (Kotlin/web, receiver) | receiver | Sends `requestSiri` 2 then 3 to a real iPhone; sends browser microphone audio on the iPhone's speech/telephony input stream. | `REFS/playport/protocol/.../AirPlaySession.kt` 208-210; `REFS/playport/server/src/main/kotlin/com/playport/server/MicUplink.kt` |
| DiPlay (Android, receiver in BYD/Geely head units) | receiver | Maps wheel voice keys (short/long/double press options) to the same `requestSiri`. | `REFS/DiPlay/common/src/main/java/com/shilapi/xcertplay/WheelKeyService.kt` 229-236; `REFS/DiPlay/shared/.../CarPlayController.kt` 815-823 |
| tesla-carplay | n/a | Only lists "Siri" as a feature of the underlying dongle. | `REFS/tesla-carplay/README.md` line 20 |

---

## 7. State machine (normative)

### 7.1 Components

```
event channel reader ──requestSiri──▶ VoiceButton (gesture decoder)
                                           │ VoiceTrigger
                                           ▼
 ModesArbiter ◀──────────────────── VoiceSession (this state machine)
 AudioStreamManager ◀─────────────────────┤
 MediaControl (pause/resume) ◀────────────┤
 AssistantBackend (PCM in / PCM out) ◀────┘
```

- `ModesArbiter`: single owner of the modes table; the only component that sends `modesChanged`. Exposes `set_speech(Option<SpeechMode>)` and `hold_main_audio(bool)`; serialises with screen and phone-call changes.
- `AudioStreamManager`: single owner of the `type 100` stream; modes `Media`, `Speech{format,rate}`, `Telephony{..}`, `Alert{..}`, `None`. Only it sends audio `SETUP`/`TEARDOWN`. Priority: Telephony > Speech > Alert > Media.
- `AssistantBackend` (trait; the cloud/LLM side is specified elsewhere):
  - `prewarm()`: open network connections, no audio.
  - `start(rate_hz) -> (mic_tx: Sender<Vec<i16>>, events: Receiver<AssistantEvent>)`.
  - `AssistantEvent`: `SpeechStarted`, `Audio(Vec<i16>)` (assistant voice, same rate as the stream, mono), `ReplyDone`, `EndOfTurn { expects_followup: bool }`, `Error(String)`.
  - `commit_user_turn()` (push-to-talk release), `cancel()`.
  - All sample-rate conversion between the stream rate and the backend's native rate happens inside the backend adapter.

### 7.2 Gesture decoder (`VoiceButton`)

Input: `siriAction` values with monotonic receive timestamps. Output: `Prewarm`, `Activate`, `Release { held: Duration }`.

```
state G_IDLE
  on 1 (Prewarm)    -> emit Prewarm; G_ARMED; start T_arm (3000 ms)
  on 2 (ButtonDown) -> emit Activate; t_down = now; G_DOWN
  on 3 (ButtonUp)   -> emit Activate; emit Release{held: 0}; G_IDLE      // car sends only "up"
state G_ARMED
  on 2              -> emit Activate; t_down = now; G_DOWN
  on 3              -> emit Activate; emit Release{held: 0}; G_IDLE      // Buick-style 1 then 3
  on 1              -> restart T_arm
  on T_arm expiry   -> emit PrewarmExpired; G_IDLE                        // short press went to Ford
state G_DOWN
  on 3              -> emit Release{held: now - t_down}; G_IDLE
  on 2              -> ignore (auto-repeat)
  on T_down (15 s)  -> emit Release{held: 15 s}; G_IDLE                   // lost ButtonUp
```

Debounce: ignore an `Activate` that follows the previous `Activate` by less than 300 ms.

### 7.3 Session states

`Idle -> Preparing -> Opening -> Listening -> Thinking -> Speaking -> (Listening | Closing) -> Idle`, with `Closing` reachable from every state.

| State | Entry actions | Leaves on |
|---|---|---|
| **Idle** | none. Speech app state None, media stream as normal. | `Prewarm` -> stay Idle, call `backend.prewarm()`, pre-bind the three UDP sockets (RTP out, mic in, RTCP) and keep them for 3 s. `Activate` -> Preparing. |
| **Preparing** | Check guards (7.4). `media.pause_if_playing()` -> remember `resume_media`. Record `pre_audio = (entity, permanent)` of MainAudio. `backend.start(rate)` begins connecting in parallel. | guards fail -> Idle (play nothing). otherwise -> Opening immediately. |
| **Opening** | 1. `TEARDOWN` media stream if one is open (wait for reply, max 1500 ms). 2. `modesChanged`: MainAudio `entity 1, permanentEntity pre_audio.permanent`; speech `entity 1, speechMode 2`. 3. `SETUP` speech stream (5.3). 4. Start RTP sender (zeros) and mic receiver. | `SETUP` ok -> Listening. `SETUP` refused / no reply after 1500 ms + 10 s late window / `modesChanged` not 2xx -> Closing(reason = OpenFailed). Car `changeModes` taking MainAudio -> Closing(Preempted). |
| **Listening** | Play the "listening" earcon into the outgoing RTP (150-250 ms, generated locally at the stream rate). Forward decoded mic PCM to `mic_tx` (start forwarding after the earcon ends to keep it out of the request). Start `T_first_mic` 2000 ms (no mic packet at all -> Closing(NoMic)), `T_no_speech` 8000 ms, `T_max_listen` 30 s. Mode: push-to-talk if the button is still down, else auto-endpoint. | `Release{held >= 600 ms}` -> `backend.commit_user_turn()` -> Thinking. `Release{held < 600 ms}` -> stay (auto-endpoint; backend VAD decides). backend `SpeechStarted` -> cancel `T_no_speech`. backend signals end of user speech / first `Audio` -> Thinking or Speaking. `Activate` (new press while listening, not the opening gesture) -> Closing(UserCancel). timers -> Closing. |
| **Thinking** | Keep the stream alive with zeros. Optional soft "working" earcon after 1500 ms. Stop forwarding mic audio (unless `voice.barge_in = true`). `T_think` 20 s. | first `Audio` -> Speaking. `EndOfTurn{expects_followup:false}` with no audio -> Closing(Done). `Error` / `T_think` -> play error earcon -> Closing. `Activate` -> Closing(UserCancel). |
| **Speaking** | `modesChanged` with `speechMode 1` (skip if `voice.single_speech_mode`). Feed `Audio` chunks through a jitter buffer (target 60 ms, max 500 ms) into the RTP sender. Mic forwarding off by default (half duplex); on if `voice.barge_in = true`. | `ReplyDone` and playout buffer drained, then: `expects_followup` -> `modesChanged` `speechMode 2` -> Listening (max 5 follow-ups per session); else -> Closing(Done). `Activate` -> flush playout, `backend.cancel()` of the reply, `speechMode 2` -> Listening (barge-in by button). `T_max_session` 120 s -> Closing. |
| **Closing** | Idempotent, always in this order: 1. stop mic forwarding, `backend.cancel()` or finish. 2. flush or fade out (20 ms) the playout. 3. `TEARDOWN` speech stream if it was set up. 4. `modesChanged`: speech `entity 0, speechMode -1`; MainAudio back to `pre_audio` (unless the car has since taken it: then report the car's state). 5. If `pre_audio.entity == 1`: `SETUP` media stream. 6. `media.resume()` if `resume_media`. 7. close sockets. | always -> Idle. |

Asynchronous events handled in every non-Idle state

| Event | Action |
|---|---|
| Car `changeModes` that takes or borrows MainAudio (reverse camera chime, Ford assistant, an incoming call on the car side) | Accept per the arbiter's normal rules, reply, then Closing(Preempted) but **skip steps 5-6** until the car gives audio back (existing "wait while car borrows audio" logic). |
| Car `changeModes` that takes or borrows MainScreen only | No effect on the voice turn. |
| Phone-call state becomes active on the Pi (HFP ring or call) | Closing(Preempted); the telephony/alert stream wins. |
| Speech stream RTP send error, or event/control channel closed | Go straight to local cleanup (no wire messages possible), Idle. |
| `requestSiri` while Closing | Queue at most one `Activate`; replay it when Idle is reached. |
| Session teardown (USB unplug, ignition off) | `backend.cancel()`, drop everything. |

### 7.4 Guards in Preparing

Reject the activation (stay Idle) when any is true:

- CarPlay session not fully established (no `RECORD` yet / event channel not up).
- Phone call ringing or active (telephony or alert stream wanted).
- The car currently holds MainAudio as a borrower with `unborrowConstraint` 1000 (Never), or took it at priority 500 within the last 2 s.
- No usable speechRecognition format (section 5.2) and no fallback configured.
- Assistant disabled in settings or no credentials.

When rejecting because of a missing format or missing credentials, show a toast on the Pi UI (screen stream); play no audio.

### 7.5 Timers (defaults, all configurable)

| Timer | Default | Purpose |
|---|---|---|
| reply to `requestSiri` | 50 ms budget | protocol hygiene |
| `T_arm` | 3000 ms | prewarm not followed by a press |
| `T_down` | 15 s | lost ButtonUp |
| push-to-talk threshold | 600 ms hold | hold-to-talk vs tap |
| teardown/modes/SETUP request | 1500 ms each | shared control channel |
| late SETUP window | 10 s | slow head unit |
| `T_first_mic` | 2000 ms | car never sends microphone |
| `T_no_speech` | 8000 ms | driver says nothing |
| `T_max_listen` | 30 s | runaway capture |
| `T_think` | 20 s | backend stall |
| `T_max_session` | 120 s | absolute cap |

Expected press-to-earcon latency: `TEARDOWN` + `modesChanged` + `SETUP`, about 0.5-1.2 s on the one car measured by orangecar; the iPhone trace in carlife-to-carplay shows about 0.5 s from `requestSiri` to the speech state. UNCONFIRMED for SYNC 4.

### 7.6 Audio plumbing on the Pi

- Mic path: UDP recv -> decrypt -> BE-to-LE i16 -> optional high-pass 80 Hz -> `mic_tx`. Keep it inside the process; do not route through PipeWire (orangecar routes its telephony mic into a PulseAudio null sink because a third-party app consumes it, `stream/call.rs` lines 213-245; our consumer is in-process).
- Playout path: `Audio(Vec<i16>)` -> jitter buffer -> 352-frame packetiser -> LE-to-BE -> encrypt -> UDP send, paced by a monotonic timer at `352 / rate` seconds; underrun inserts zeros.
- Echo: the CarPlay accessory is expected to apply its own echo cancellation and noise reduction on speech/telephony input. UNCONFIRMED for SYNC 4. v1 is half duplex (no mic forwarding while Speaking) so it does not depend on it. Enable `voice.barge_in` only after measuring that the assistant's own voice does not come back on the microphone.
- Earcons: three short generated tones (listening, error, cancelled), synthesised at the stream rate; no asset files needed.

### 7.7 Logging required for the first drive

One line each, at info level: every `requestSiri` with action and ms since previous; every `/info.audioFormats` entry; `enabledFeatures` from session `SETUP`; every `modesChanged` we send and every `changeModes` we receive during a voice turn; speech `SETUP` request/response and latency; time to first mic packet; mic packet count, auth failures, RMS/peak every 2 s; state transitions with reason. Any `hidSendReport` from an unmapped usage, with the usage page/ID.

---

## 8. Rust module layout (suggested)

```
voice/
  button.rs      // gesture decoder (7.2); pure, unit-tested with scripted action sequences
  session.rs     // state machine (7.3); async task, owns timers
  backend.rs     // AssistantBackend trait + AssistantEvent
  earcon.rs      // tone synthesis
  rtp_pcm.rs     // packetise/depacketise, BE<->LE, ChaCha framing (shared with telephony)
carplay/
  commands.rs    // parse requestSiri { params.siriAction }, build modesChanged
  modes.rs       // ModesArbiter (adds speech state to the existing table)
  audio.rs       // AudioStreamManager: adds AudioMode::Speech { format, rate }
```

Key types

```rust
#[repr(i64)] pub enum SiriAction { Prewarm = 1, ButtonDown = 2, ButtonUp = 3 }
#[repr(i64)] pub enum SpeechMode { None = -1, Speaking = 1, RecognizingSpeech = 2 }
pub enum VoiceTrigger { Prewarm, PrewarmExpired, Activate, Release { held: Duration } }
pub enum CloseReason { Done, UserCancel, OpenFailed, NoMic, NoSpeech, Preempted, BackendError, Timeout }
pub struct SpeechFormat { pub bit: u64, pub rate_hz: u32 }   // from /info, section 5.2
```

Unit tests to write before any car test

1. Gesture decoder: sequences `[1,2,3]`, `[1,3]`, `[2,3]`, `[2]`+timeout, `[1]`+timeout, `[3]`, `[2,2,2,3]`, double `Activate` inside 300 ms.
2. `requestSiri` parser: `params.siriAction` as int, as string, top-level fallback, unknown value (still 200).
3. `modesChanged` builder: byte-compare the three bodies in 4.3 for `P` = 1 and `P` = 2.
4. Format selection: masks `0x40`, `0x10`, `0x50`, `0x154`, Opus-only, missing entry, string-typed numbers.
5. Speech SETUP body has `input: true`, `dataPort`, `audioType == "speechRecognition"` and no `uuid`.
6. Loopback: mic packet sealed with the Input key opens; a packet sealed with the Output key does not (same check as orangecar's test, `carplay_session.rs` lines 4469-4481).
7. State machine with a fake arbiter/stream manager: assert the wire order of 4.4 on open and close, and that Closing runs exactly once for every `CloseReason`.

Bench test before the car: run the session against a software receiver that advertises a speechRecognition entry (playport is a receiver that does: `AirPlayInfoPlist.kt` lines 125-141) - but per project rules the references are read-only and are not built or run; write our own minimal receiver stub instead.

---

## 9. Fallbacks

| Problem found on the car | Fallback |
|---|---|
| SYNC 4 never sends `requestSiri` to us | (1) On-screen microphone button in the Pi UI that emits `Activate`. (2) If an unmapped HID usage appears on long press, map it (3.4). (3) A spare USB/GPIO button. |
| `requestSiri` arrives but `/info` has no speechRecognition input format | Try `audioType "telephony"` duplex with the PhoneCall app state set to us for the duration of the turn (works on the same mechanism; side effect: the car may show call UI or change steering-wheel key behaviour). Config `voice.mic_path = "telephony"`. UNCONFIRMED on any car for this purpose. |
| Car offers only `enhancedSiri` (106/107) | v2: implement AuxIn/AuxOut with Opus (5.5). Interim: USB microphone on the Pi, reply over the normal media stream as a ducked mix. |
| Speech SETUP refused or no microphone packets | Same interim: USB microphone + reply mixed into the media stream. |
| Car mutes microphone when `speechMode` = 1, or glitches on mode changes | `voice.single_speech_mode = true`. |
| Car does not restore its own radio after case B | After Closing, send `modesChanged` twice 300 ms apart; if still silent, document as a limitation (driver presses the audio source key). |

Hands-free wake word ("hey ...") cannot use the car microphone: holding the speech stream open permanently would keep the car in speech mode and block its audio. A wake word needs a microphone on the Pi. Out of scope here.

---

## 10. Interaction with other features

- Phone calls (iPhone paired to the Pi over Bluetooth HFP, bridged to the car as a telephony stream): calls always preempt the assistant; the voice button is ignored during a call.
- Navigation prompts from Waze/Google Maps on the Pi: held back while the session is not Idle.
- Screen: a voice turn does not change MainScreen ownership. If the car's own UI is in front, the turn still runs audio-only (same as Siri). The Pi UI may draw a listening overlay; it will be visible only when we own the screen.
- Assistant tool use (Spotify/YouTube/Waze/Maps control, address lookup) happens behind `AssistantBackend` and is specified elsewhere. One requirement from this spec: tool actions that start media must be deferred until Closing step 6, so the media stream is back before playback starts.
- Short press remains Ford's assistant. Tell the driver: hold the voice button until the tone.

---

## 11. Recommendation

Implement in this order:

1. Parse and 200-acknowledge `requestSiri`; add the first-drive logging (7.7). One drive with only this answers most UNCONFIRMED items (which actions arrive, timing, what `/info` lists, whether `enhancedSiri` is offered).
2. Add `AudioMode::Speech` and the speech app state to the arbiter; implement Opening/Closing with a loopback backend that plays the driver's own voice back after a 1 s delay. This proves microphone, speaker, pause/resume and mode restore without any cloud dependency.
3. Plug in the real assistant backend, half duplex, auto-endpointing plus hold-to-talk.
4. Only then consider barge-in, follow-up turns, and Aux streams.

Use the classic MainAudio `speechRecognition` duplex stream at 24 kHz PCM mono when offered (it needs no codec and matches common speech-API sample rates), do not negotiate `enhancedSiri`, pause rather than duck media, and treat the long press as the only trigger.

---

## 12. UNCONFIRMED items (complete list)

1. That a 2022 Bronco SYNC 4 forwards the **long press** to a wired CarPlay device as `requestSiri` (Ford's page says it "will alert" CarPlay; the wire form is inferred from the protocol, not captured on a Ford).
2. Whether the short press is ever forwarded (builds without the Ford assistant), and the long-press threshold duration.
3. Which `siriAction` values SYNC 4 sends and in what order/timing (1/2/3, 1/3, or 2/3).
4. Whether the `requestSiri` reply must carry anything (the "accessory timestamp" mentioned in carlife-to-carplay's notes); spec assumes empty 200.
5. Whether SYNC 4 sends `requestSiri` to a sender that has not negotiated `enhancedSiri`, and whether any other setup-time capability gates it.
6. Whether SYNC 4's `/info` lists a `type 100 / speechRecognition` entry with non-zero `audioInputFormats`, and which formats (24 kHz PCM assumed preferred).
7. Whether SYNC 4 offers `enhancedSiri` and, if so, whether the classic path still works. The 106/107 details come only from another project's notes on a Buick and a forum summary.
8. Whether SYNC 4 accepts a speech `SETUP` following our `modesChanged`, its reply latency, and whether it requires `dataPort` in the request exactly as catplay's receiver does.
9. Effect of `speechMode` 1 versus 2 on SYNC 4 (microphone gating, on-screen indication).
10. Case B: that SYNC 4 pauses/mutes its own source while we hold MainAudio and resumes it afterwards.
11. That SYNC 4 applies echo cancellation / noise reduction to the microphone it sends on a speech stream.
12. Whether SYNC 4 declares any voice-related HID usage (Consumer `0xCF`).
13. The telephony-stream fallback as an assistant microphone path (never tried by any reference).
14. orangecar's telephony/microphone path itself is bench-tested only ("unverified on the car"), and it is the template for this design.
15. The carlife-to-carplay "iPhone sysdiagnose" facts (prewarm then button-up, `speech iOS (Speaking)`, stream timings) are that project's own notes about a different car; not independently verified.
16. Web sources: the Ford US page, both forum threads, the Ford SSM and the Apple forum thread could not be fetched (403/429); they are cited from search-result summaries. Only the ford.ca SYNC 4 page was fetched and quoted directly.
17. Session encryption mode on the wired Bronco link (plaintext vs ChaCha) - determines the framing in 5.4; defined by the pairing/session spec.

---

## 13. Sources

Web

- Ford Canada, "How do I use SYNC voice commands?" (SYNC 4): https://www.ford.ca/support/how-tos/sync/sync-4/how-do-i-use-voice-commands-with-sync-4
- Ford US, same topic (403 on fetch): https://www.ford.com/support/how-tos/sync/getting-started-with-sync/how-do-i-use-voice-commands
- Ford-Trucks forum, "probably a CarPlay issue but": https://www.ford-trucks.com/forums/1756476-probably-a-carplay-issue-but.html
- Bronco Sport Forum, "Can't give sync voice commands when connected to CarPlay": https://www.broncosportforum.com/forum/goto/post?id=274000
- Ford SSM 50384 listing: https://www.carcomplaints.com/Ford/F-150/2022/tsb/tsb-ssm-50384.shtml
- Apple Developer Forums, "CarPlay music sound output from iPhone after enabled Enhanced Siri": https://developer.apple.com/forums/thread/776142
- Apple Developer Forums, "WWDC23 EnhancedSiri for CarPlay": https://developer.apple.com/forums/thread/746169

Reference clones (under `REFS`)

- `catplay/carplay/catplay_carplay/src/msg/commands/command_structs.rs`, `command_types.rs`, `src/msg/streams.rs`, `src/msg/stream_desc.rs`, `src/modes/change_modes.rs`, `src/modes/state.rs`, `src/carplay_rx/sink/audio_defaults.rs`, `tests/plist_dispatch.rs`
- `catplay/c2a/catplay_c2a/src/proxy_rpc/car_manager.rs`, `modes_arbiter.rs`, `src/audiov2/audio_proxy.rs`
- `orangecar/carplay/src/airplay/carplay_session.rs`, `src/airplay/hid.rs`, `src/stream/call.rs`, `src/stream/crypto.rs`, `docs/protocol.md`, `docs/tested-vehicles.md`
- `carlife-to-carplay/core-airplay/src/main/java/com/carplay/sender/AirPlaySender.kt`, `SessionModes.kt`, `app/src/main/java/com/carlink/cast/Dispatch.kt`
- `playport/protocol/src/main/java/com/shilapi/xcertplay/airplay/AirPlaySession.kt`, `CarPlayMediaEngine.kt`, `AirPlayInfoPlist.kt`, `playport/server/src/main/kotlin/com/playport/server/MicUplink.kt`
- `DiPlay/common/src/main/java/com/shilapi/xcertplay/WheelKeyService.kt`, `DiPlay/shared/src/main/java/com/shilapi/xcertplay/orchestration/CarPlayController.kt`
- `tesla-carplay/README.md`
