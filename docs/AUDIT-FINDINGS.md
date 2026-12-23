# Open audit findings

Snapshot of the last completed audit of each crate (2026-12-23). The airplay and apps sections are from the audit BEFORE their last fix round, so verify each item against the code first. All other sections are from the third and last audit.

## carlink-airplay (failed, 19 findings)

- **blocker** `crates/carlink-airplay/src/lib.rs`

  A session only starts when the iAP2 `hint` watch holds a `CarPlayStartHint` (`wait_for_hint`). With the default `iap2.start_strategy = reject_start_session` the car never sends 0x4301, so no session ever starts. Nothing in the crate implements spec 03 §2.2, §3.2, §3.3 or §3.4: no netif sysctls (`carplay.configure_netif`), no wait for a non-tentative fe80 address, no `_carplay-ctrl._tcp` responder, no `_airplay._tcp` browse, no `GET /ctrl-int/1/connect` listener, no self-start or legacy fallback. `carplay.start_trigger` and `carplay.self_start_after_ms` are never read.
  
  Fix: Add a `discovery` module and drive it from `CarPlayService::run` for each `LinkUp`.
  1. Sans-IO mDNS codec, unit-tested: build the §3.2 announcement (header ID 0 flags 0x8400; SRV, AAAA, optional A, reverse PTR, TXT `id=<device id>` + `srcvers=<identity.source_version>`, service PTR, `_services._dns-sd._udp` PTR, `_device-info` TXT `model=<identity.device_info_model>`, NSEC additionals; TTL 4500; cache-flush on unique records). Parse `_airplay._tcp` responses (SRV port, AAAA, TXT `features` as `0x<low>,0x<high>` giving `high<<32|low`, tolerate missing or malformed).
  2. Sans-IO start-trigger state machine exactly as §3.4, honouring `StartTrigger::{Auto,Iap2,Invite,SelfStart}` and `self_start_after_ms`. Never two dials at once; drop invites while connecting or streaming.
  3. ctrl-int HTTP parser: `GET /ctrl-int/1/connect` with `AirPlay-Receiver-Device-ID` gives `HTTP/1.1 200 OK\r\n\r\n`; missing header or any other path gives 404. Add the decimal-to-MAC known-answer test `963347909223` <-> `00:E0:4C:02:8A:67`.
  4. Behind `#[cfg(target_os = "linux")]`: write the §2.2 sysctls when `configure_netif` is set, poll up to 10 s at 100 ms for the fe80 address, bind UDP 5353 v4+v6 with SO_REUSEADDR/SO_REUSEPORT/SO_BINDTODEVICE (use a pure-Rust crate such as `socket2`), join ff02::fb and 224.0.0.251, hop limit 255. Announce 3 times 250 ms apart, re-announce every 1-2 s until the session is up, answer queries. Bind the ctrl TCP listener to the netif.
  5. On non-Linux keep the hint-only path so the Windows tests still run.
  Address order is hint, then mDNS, then neighbour fallback `[fe80]:fallback_port`. Log the TXT record and SRV port on first contact.

- **blocker** `crates/carlink-airplay/src/session.rs`

  Security profile A is not implemented. `bootstrap_and_stream` always calls `pair()` first, always sends SETUP without `et`, and always uses ChaCha for control, events and screen. Spec 03 §5.1/§5.2 require `et = 1` plaintext as the first attempt on every car, and the config default is `security_order = [none, homekit]`. A class 1 or class 2 receiver that has no `/pair-setup` cannot be reached. `carplay.security_order` is never read.
  
  Fix: Implement §5.2 steps 2-6 driven by `cfg.security_order`.
  - If a stored pairing exists for the car, go straight to pair-verify.
  - Otherwise, for `SecurityProfile::None`: send SETUP with `et: 1`. On 2xx continue with plaintext control and event channels (do not call `secure`), `ScreenCipher::AesCtr { session_key: [0;16], stream_id: sid }`, `AudioCipher::Plain`, and audio `streamConnectionID` 0.
  - On non-2xx: log status and body, drop the TCP connection, open a NEW one, and run the `HomeKit` path (pair-verify, else pair-setup then pair-verify, then SETUP without `et`).
  - Keep the chosen profile in `Session` (for example `enum Profile { Plain, Paired { shared: [u8;32] } }`) and derive every channel and stream cipher from it.
  - Extend `testing::FakeCar` with a mode that accepts `et = 1` and a mode that answers 403 to an unpaired SETUP, and add an end-to-end test for each.

- **blocker** `crates/carlink-airplay/src/lib.rs`

  Audio is entirely absent from the running session.
  - `SessionIo::media_audio`, `nav_audio` and `alert_audio` are parked in a `#[allow(dead_code)]` tuple ("Not yet wired into the RTP path").
  - `impl SpeechAudio for CarPlayHandle` is a placeholder: `is_available` returns false and `open` returns `unavailable("not wired in this build")`.
  - `audio::AudioStreamManager`, `RtpPacketizer`, `RtpDepacketizer`, `ReorderBuffer`, `PlayoutBuffer`, `choose_format` and `setup_body` are never called from `session.rs`; `/info.audioFormats` is never parsed there.
  Result: no music, no navigation voice, no assistant, no call bridge. This breaks ARCHITECTURE §3.3-3.5 and §5.3 and the hard rule against placeholder functions.
  
  Fix: Add an audio task per session, separate from the video path so an audio SETUP can never stall video (§5.2 step 13).
  1. Parse `/info.audioFormats` with `audio::parse_audio_formats`, log every entry field by field, keep it in the session.
  2. Let `AudioStreamManager::plan(arbiter.audio_held_by_car())` drive every type-100 action. For `Setup(kind)`: bind a UDP RTCP socket (plus a UDP mic socket when duplex), send `SETUP /` with `audio::setup_body` (`latency_ms` from `cfg.audio.latency_ms`; stream id 0 in profile A, random 1..2^63-1 in profile B). Wait 1.5 s on the control channel, then keep waiting up to 10 s by CSeq for a late reply (use `rtsp::ReplyStash`). Parse with `parse_setup_reply`. For `Teardown(kind)`: send `TEARDOWN /` with `teardown_body(100)` and wait for the reply before the next SETUP.
  3. RTP sender: `RtpPacketizer` (`cfg.audio.frames_per_packet`), paced on an absolute schedule (`tokio::time::interval_at`, period = frames/rate). Send `silence()` when the source has nothing; never leave a gap while the stream is set up. Media source is `media_audio`; alert is `alert_audio`. `nav_audio` goes to a type-101 `default` stream when `cfg.audio.alt_audio_enabled` and the car lists type 101; otherwise mix it into media.
  4. `SpeechAudio::open`: send a command to the session carrying a oneshot. The session checks `is_streaming`, the priority rule (return `Denied` if a higher kind is active), and the format (`NotSupported` if `choose_format` with `duplex: true` finds none, using `speech_rate_preference` / `telephony_rate_preference` mapped through `mono_bit_for_rate`). Then follow spec 07 §4.4 order: TEARDOWN media, `modesChanged` (speech entity 1 mode 2, or phoneCall entity 1), SETUP with `input: true` and `dataPort`. Return `SpeechStream { format, mic, speaker, control }`. Mic path: UDP recv, `RtpDepacketizer`, `ReorderBuffer(3)`, bounded mpsc that drops oldest. Speaker path: bounded mpsc, `PlayoutBuffer(jitter_target_ms, jitter_max_ms)`, packetizer.
  5. `SpeechControl::set_direction` calls `ModesArbiter::set_speaking`. `close` or drop: TEARDOWN, `end_voice_turn`/`end_phone_call` `modesChanged`, SETUP media, publish `MediaInterrupted(false)`. Publish `MediaInterrupted(true)` when media is preempted.
  6. `is_available(kind)` = streaming and a usable duplex format exists.
  7. A refused or timed-out audio SETUP must never end the session.
  8. Send `0xD4` sync packets only when `cfg.audio_sync_packets`.
  9. Add audio to `FakeCar` and a test that opens a speech stream, sends mic RTP from the fake and receives speaker RTP in both profiles.

- **blocker** `crates/carlink-airplay/src/session.rs`

  The voice button drives modes wrongly. `voice_trigger` sends `modesChanged` (speech entity 1, MainAudio claimed) on `Activate` with no speech stream, and sends the idle `modesChanged` on `Release`. Release is the push-to-talk end of the user's utterance, i.e. exactly when the assistant starts thinking and speaking. Both calls use `?`, so a slow or refused `modesChanged` ends the whole CarPlay session; spec 07 §5.3 says a failed voice turn must never tear down the session or the screen. The modes change belongs to `SpeechAudio::open` / `SpeechControl::close` (ARCHITECTURE §3.4), not to the button.
  
  Fix: In `voice_trigger`, only publish `CoreEvent::Voice(trigger)` and send `InputEvent::Voice { trigger }` (use `try_send` so a full input queue cannot block the event reader). Delete the `begin_voice_turn` / `end_voice_turn` calls there. Call `begin_voice_turn`, `set_speaking` and `end_voice_turn` only from the SpeechAudio open / set_direction / close path of the audio finding, and treat their errors as a failed voice turn, not a failed session.

- **major** `crates/carlink-airplay/src/rtsp.rs`

  No request carries a `User-Agent` header. Spec 03 §4.1 and §13 require `User-Agent: AirPlay/566.25.21` on every RTSP request, matching `sourceVersion`. `Request::encode` never writes it and `session.rs` never adds it. `carplay.identity.user_agent` is unused.
  
  Fix: Give `Channel` a `user_agent: String` copied from `cfg.identity.user_agent`. In `Channel::request`, insert `("User-Agent", user_agent)` right after CSeq (make `Request::encode` emit it as the second header line). Add a unit test on the exact bytes of a bodyless RECORD: `RECORD / RTSP/1.0\r\nCSeq: 4\r\nUser-Agent: AirPlay/566.25.21\r\n\r\n`. Make the FakeCar report the User-Agent it saw and assert it in the end-to-end test. Also add a config-reachable switch for `always_length` (`Content-Length: 0` on bodyless requests, §4.1); today it is hard-coded `false`. If `CarPlayConfig` needs a new field, list it under REQUESTS.

- **major** `crates/carlink-airplay/src/session.rs`

  One timeout (`cfg.request_timeout_ms`, default 1500 ms) is used for every request. Spec 03 §4.3 sets 10 s by default, 1.5 s only for audio SETUP / `modesChanged` / audio TEARDOWN, 10 s for pair-verify, 30 s for pair-setup and 2 s for TCP connect. Screen SETUP waits for the car's time sync and `/info` can be about 97 KB; SRP on both sides takes hundreds of ms. Pair-setup, `/info` and screen SETUP will time out on a real car. The TCP connects to `eventPort` and the screen `dataPort` have no timeout at all.
  
  Fix: Give `Channel::request` a per-call `wait: Duration`. Use 10 s for SETUP /setup, GET /info, RECORD, screen SETUP, screen TEARDOWN, /feedback and pair-verify; 30 s for each pair-setup POST; `request_timeout_ms` (1.5 s) for `modesChanged`, audio SETUP and audio TEARDOWN, with a late-reply window of 10 s matched by CSeq. Wrap all three `TcpStream::connect` calls in `timeout(Duration::from_secs(2), ..)`.

- **major** `crates/carlink-airplay/src/session.rs`

  The control channel is driven inline from the single select loop. This breaks the concurrency rules of spec 03 §4.3, §4.4 and §12.
  - `steady_state` awaits `/feedback`, `modesChanged` and (later) audio SETUP inside the loop, so the event channel is not read for up to the full timeout: HID reports and `requestSiri` stall behind RTSP round trips.
  - Replies are matched only by waiting for one CSeq at a time; other replies are dropped ("dropping a late reply") and `rtsp::ReplyStash` is unused, so a late audio SETUP reply can never be picked up.
  - `timeout()` wraps `write_raw`; a cancellation in the middle of `write_all` leaves a half-written (and, when sealed, counter-advanced) frame and corrupts the connection.
  - Any `/feedback` error, including EOF or an I/O error, is only counted as a miss instead of ending the session at once.
  
  Fix: Split each TCP channel into a reader task and a writer task (one writer per socket).
  - Control: a writer fed by an mpsc of encoded requests; a reader that parses messages and completes a `HashMap<u32, oneshot::Sender<Response>>` by CSeq, stashing up to 8 unmatched replies in `ReplyStash`. Callers await the oneshot with their own timeout; a timeout only abandons the waiter and never cancels a write.
  - Event channel: the reader task answers every car request itself, in arrival order, and forwards the decoded command over a bounded mpsc (1024, as §4.4) to the session logic.
  - Reader EOF or error ends the session immediately (§11.6). Only a missing reply counts toward the 3 `/feedback` misses.

- **major** `crates/carlink-airplay/src/session.rs`

  Car commands are answered in the wrong order and too late.
  - `changeModes`: the fresh `modesChanged` is posted on the control channel BEFORE the reply is written to the event channel. Spec 03 §9.3 requires the reply first, then `modesChanged`.
  - `requestSiri`: the 200 is written only after `voice_trigger` finishes. Spec 07 §3.2 requires the 200 before any work, within 50 ms. The top-level `siriAction` fallback of spec 07 §3.1 (when `params` is absent) is missing.
  - An unknown `siriAction` value and each `requestSiri` are not logged (spec 07 §7.7).
  - `outcome.audio_taken_by_car` / `screen_taken_by_car` are ignored: no `CoreEvent::ScreenOwned`, the audio manager is not told (`car_took_audio`), touch reports are still forwarded while the car holds the screen, and no keyframe is forced when the screen comes back (§9.4).
  
  Fix: In `car_command`, build and write the reply first for every command, then do the follow-up work.
  - `changeModes`: write the 200 + plist reply, then send `arbiter.modes_changed()` whenever a resource or app state was mentioned. Then act on the outcome: publish `CoreEvent::ScreenOwned(!screen_held_by_car)`; on screen return call `force_keyframe`; on audio taken call `AudioStreamManager::car_took_audio` and re-run `plan`; on audio return re-run `plan`.
  - `requestSiri`: read `params.siriAction`, else top-level `siriAction`; log the action and ms since the previous one; always reply 200 even for unknown values.
  - While `arbiter.screen_held_by_car()`, drop `InputEvent::Touch`.
  - Send input with `try_send` and log drops so a full input queue cannot block the reader.

- **major** `crates/carlink-airplay/src/session.rs`

  First-contact logging (spec 03 §15, hard rule for everything UNCONFIRMED on SYNC 4) does not exist. `carplay.first_contact_dump` is never read. Not logged: status and body of the first SETUP reply, the `/info` plist, HID descriptors in hex, the first 8 reports per device, each distinct command type with its plist, bootstrap step timings, `enabledFeatures`. Unknown commands are logged by name only. ARCHITECTURE §5.3 requires the file `general.log_dir/first-contact-<car id>.log`.
  
  Fix: Add a `first_contact` module with a writer that appends to `<general.log_dir>/first-contact-<car id>.log` when `cfg.first_contact_dump`. Do the file I/O off the reactor (`tokio::fs` or `spawn_blocking`). Write: (1) TXT record and SRV port; (3) status and plist text of the first SETUP reply, including `enabledFeatures`; (4) the whole `/info` plist with `oemIcon`, `oemIcons[].imageData` and other image data replaced by their length; (5) each `hidDescriptor` in hex with its `HidSummary`, and the first 8 raw reports per device uuid; (6) each distinct command `type` once with its full plist; (7) elapsed ms of each bootstrap step. Add a `Value` pretty-printer in `bplist.rs` for this. Never write key material, the PIN or the shared secret.

- **major** `crates/carlink-airplay/src/session.rs`

  Bootstrap deviates from spec 03 §5.2 and ignores its config switches.
  - RECORD is always sent after the screen SETUP, although `record_before_streams` defaults to true (RECORD, `modesChanged`, screen SETUP). The flag is never read.
  - `initial_screen_sync` (default true) is never read; `/info.modes` is never parsed.
  - GET /info is sent with no body; §5.6 says to send an empty-dict bplist.
  - The stream SETUP hard-codes `latencyMs` 25 instead of `cfg.video.latency_ms`; `video.force_width/force_height/max_fps` are ignored.
  - `display_from_info` takes the first non-111 display and does not prefer the one with `viewAreas`, else the largest; an odd width or height rejects the session instead of rounding down.
  - `keepAliveSendStatsAsBody` is ignored: the screen keepalive is always opcode 2 (`keepalive_packet(false)`), and the interval is hard-coded 1000 ms instead of `video.idle_frame_interval_ms`.
  - `/info` `nightMode`, `limitedUI`, `rightHandDrive`, `firmwareRevision`, `hardwareRevision`, `deviceID`, `features`, `statusFlags`, `OSInfo`, `bluetoothIDs`, `extendedFeatures` are dropped, although the owner asked for every piece of car data.
  
  Fix: 1. Order: if `cfg.record_before_streams`: RECORD, `modesChanged`, screen SETUP; else `modesChanged`, screen SETUP, connect dataPort, RECORD.
  2. If `cfg.initial_screen_sync` and `/info.modes.resources` contains resourceID 1 with transferType 1 and takeConstraint 100: first send `modesChanged` with MainScreen 2/2, then the normal 1/1. A non-2xx to the first `modesChanged` is fatal.
  3. GET /info with body `Value::dict([])` and the plist content type.
  4. Use `cfg.video.latency_ms` for `latencyMs`; apply `force_width`/`force_height` when set and `min(maxFPS, cfg.video.max_fps)`.
  5. Display choice per §5.7 (first non-111; if several, the one with `viewAreas`, else the largest area). Round odd sizes down to even and log.
  6. Read `keepAliveSendStatsAsBody` with `dict_bool`, pass it to `keepalive_packet`, and tick at `idle_frame_interval_ms`.
  7. Fill `CarInfo.firmware`, `hardware`, `serial` (deviceID), `right_hand_drive`, and put `features`, `statusFlags`, `OSInfo`, `bluetoothIDs`, `extendedFeatures`, `limitedUI` into `CarInfo.extra` as text. Publish `CoreEvent::NightMode` from `/info.nightMode`.

- **major** `crates/carlink-airplay/src/session.rs`

  `Session::teardown` sends nothing to the car. Spec 03 §7.5 and §12 (Closing) require: stop the encoder, close data sockets, TEARDOWN each open stream (screen with `uuid`), a body-less `TEARDOWN /`, best effort within 500 ms, then close everything. The UDP keepalive tasks are aborted but the control socket is simply dropped. `carplay.liveness_timeout_ms` is never read.
  
  Fix: In `teardown`, when the control channel is still usable: drop the screen socket first; send `TEARDOWN /` with `{streams:[{type:110, uuid:<display uuid>}]}`; send a TEARDOWN for each open audio stream; send a final `modesChanged` and a body-less `TEARDOWN /`. Wrap the whole sequence in `timeout(Duration::from_millis(500), ..)` and ignore errors. Then reset `AudioStreamManager`, close the event and UDP sockets, clear `shared.car`, and publish `CoreEvent::ScreenOwned(false)` if that event exists. Use `liveness_timeout_ms` as the limit on control-channel silence, or report it under REQUESTS if it should be removed from core.

- **major** `crates/carlink-airplay/src/lib.rs`

  Service loop and handle behave wrongly outside a streaming session.
  - After `End::Failed` the loop backs off and then waits on `links.recv()` for a NEW `LinkUp`. The link it had is discarded, so a single failed dial (for example the first refused SETUP) means no CarPlay until the USB cable is replugged. Spec 03 §3.4 and §12 say Backoff then Advertising on the same link.
  - `Command`s are only received in `steady_state`. With no session, `set_phone_call_active` / `set_turn_by_turn_active` / `request_ui` queue up to 32 commands and then block their callers forever, and stale commands replay into the next session. `request_ui` awaits its oneshot with no session to answer it.
  - `LinkStatus.attempt` is always 0.
  
  Fix: 1. Wrap the per-link work in an inner loop: after `Failed`, publish Backoff with an incrementing `attempt`, sleep `backoff_ms`, and go back to advertising/dialling on the same `LinkUp` until `ended` is true or shutdown fires. Only then return to `links.recv()`.
  2. In the handle methods, return `ServiceError::unavailable` immediately when `!self.is_streaming()`, and use `try_send`. Drain `ports.commands` at session start so stale commands are discarded; on drain answer `RequestUi` with false.
  3. Keep the desired phone-call and turn-by-turn flags in `Shared` so a new session starts its `ModesArbiter` from them.

- **major** `crates/carlink-airplay/src/session.rs`

  Blocking work runs on the async reactor. `Identity::load_or_create` and `PairingStore::load/put/forget` do synchronous file I/O (including an atomic write), and `PairSetup::new`, `on_m2` and `on_m4` run 3072-bit modular exponentiation inline. Spec 03 §6.2 says SRP takes hundreds of ms on small CPUs and must run off the reactor. On the Pi this stalls the timing responder and keepalives that share the runtime.
  
  Fix: Move each of these into `tokio::task::spawn_blocking` and await the handle: the identity load, the store load/put/forget, `PairSetup::new(pin)` (computes A), `setup.on_m2(&m2)` and `setup.on_m4(&m4, &identity)`. Move the `PairSetup` value into the closure and return it together with the result. Map a `JoinError` to `AirPlayError::Protocol`.

- **major** `crates/carlink-airplay/src/hid.rs`

  Constant arrays are ignored. `add_main_input` sets `Role::Ignore` for any array with the Constant bit, and `decode_keys` filters `!f.constant`. Spec 03 §10.3 says some cars declare key arrays as `Input(Constant, Array)` and the Constant bit must be ignored when usages are present; such a car's media or telephony keys would be dead.
  Also the HID voice usage is not wired: `map_usage` turns Consumer 0xCF into `Button::Voice`, but `session.rs` only looks for `InputEvent::Voice` (which `HidDecoder::decode` never produces), so `VoiceButton::on_hid_edge` and `voice.accept_hid_voice_usage` are dead code (spec 07 §3.4).
  
  Fix: 1. In `add_main_input` for arrays: `let role = if constant && usages.is_empty() { Role::Ignore } else { Role::KeyArray };` and store `constant: constant && usages.is_empty()` in the `Field`. Add a test with a descriptor declaring `Input(Const, Array)` (0x81 0x01) with a usage list and assert press and release edges.
  2. In `session.rs` `hidSendReport` handling: when an event is `InputEvent::Button(ButtonEvent { button: Button::Voice, pressed, .. })`, do not forward it; call `self.voice.on_hid_edge(pressed, mono_ms())` and pass the resulting triggers to `voice_trigger`. Add a test.
  3. On a `HidKind::Knob` device, treat Generic Desktop 0x30 / 0x31 / 0x38 as relative axes even when the descriptor marks them absolute.
  4. In `decode_keys`, release only keys whose field belongs to the current report id.

- **major** `crates/carlink-airplay/src/testing.rs`

  `FakeCar` is too small to prove the session; spec 03 §15 and ARCHITECTURE §5.3 / §10 step 0 require a stub covering §4-§8 from the car side. It has only the paired path, does not decrypt or check any video frame (it reports the first 128-byte header only), never sends `changeModes`, `hidSendReport`, `requestSiri`, `forceKeyFrame` or timing pings, has no audio, and does not check `User-Agent`, CSeq order or `et`. The only end-to-end test would still pass with wrong frame encryption, wrong event-channel keys in the car-to-phone direction, or a broken `changeModes` reply.
  
  Fix: Extend `FakeCar` and add tests.
  1. Options: `accept_unpaired` (profile A, `et = 1`) or `require_pairing` (403 to an unpaired SETUP).
  2. Record the `User-Agent`, the first SETUP body keys and the request order.
  3. Decrypt the screen stream with §8.3 (AES-CTR with the advertised `streamConnectionID` and a zero key; ChaCha with the header as AAD) and report the decoded NAL types. Assert VideoConfig then IDR with the right bytes.
  4. Handle method to send `changeModes`, `hidSendReport`, `requestSiri` 1/2/3, `forceKeyFrame` and `setNightMode` on the event channel and return the phone's reply. Tests assert: the `changeModes` reply arrives before the following `modesChanged`; touch events reach `SessionIo::input`; `InputEvent::Voice` is emitted; a forced keyframe re-sends VideoConfig.
  5. Send 0xD2 pings to the `timingPort` from SETUP and check the 0xD3 reply.
  6. Audio stream SETUP / TEARDOWN with a UDP sink and a mic source; verify big-endian PCM and the ChaCha RTP layout.
  7. A test where the car closes the control socket: the phone must return to dialling on the same link.

- **minor** `crates/carlink-airplay/src/screen.rs`

  `carplay.video.extended_video_config` (default true in core) is not implemented: only the minimal VideoConfig header exists. Spec 03 §8.1 asks for the paired-sender variant behind a switch (byte 6 = 0x16, byte 7 = 0x01, NTP at 8..16, width/height f32 repeated at 40/44, display size at 56/60; VideoFrame byte 5 = 0x10 on keyframes).
  Also each frame is copied three times (`annexb_to_avcc` Vec, then into `packet`, then `aead_seal` allocates again), against the low-RAM rule.
  
  Fix: Add `extended: bool` to `ScreenPacketizer::new`, taken from `cfg.video.extended_video_config` and applied only in profile B. Write the extra fields in `config_packet` and byte 5 in `write_frame_header` for keyframes, with a field-by-field test. State in the report that the core default of `true` contradicts the spec's "start with the minimal form" (REQUESTS: default false).
  Write the AVCC NALs straight into the packet buffer after the 128-byte header, and encrypt in place (`AeadInPlace::encrypt_in_place_detached` with the header as AAD, then append the tag).

- **minor** `crates/carlink-airplay/src/bplist.rs`

  The decoder bounds visits (262,144) but not decoded size. A 1 MiB document can hold an array of about 100,000 one-byte references to a single large data or string object; each visit clones it, so a hostile or corrupt `/info` can demand tens of GB and abort the daemon.
  
  Fix: Add `decoded_bytes: usize` to `State`. Add the length of every Data and String produced (and 16 bytes per container element) and return a new `BplistError::TooLarge` once it exceeds `4 * MAX_DOCUMENT`. Add a test with an array of 5,000 references to one 100 KB data object and expect the error.

- **minor** `crates/carlink-airplay/src/audio.rs`

  `ReorderBuffer::push` conceals one packet per loop step until it reaches the new sequence number. One microphone packet whose sequence jumps far ahead (car restarts its counter) emits up to 32,767 x `frame_len` zero samples in one call (about 23 MB at 352 frames).
  `RtpPacketizer::new` hard-codes 352 frames and ignores `carplay.audio.frames_per_packet`; `pending` has no cap.
  
  Fix: In `ReorderBuffer::push`, if `seq.wrapping_sub(expected)` is greater than `4 * window` (and the packet is not late), clear `packets`, set `expected = seq` and count one resync instead of concealing. Add a test.
  Add a `frames_per_packet` parameter to `RtpPacketizer::new` (clamped to 64..=1024) and cap `pending` at 8 packets, dropping the oldest samples.

- **minor** `crates/carlink-airplay/src/session.rs`

  Smaller deviations.
  - `mac_text` prints upper case; spec 03 §5.3 shows `aa:bb:cc:dd:ee:ff`, and the id must equal the mDNS `id`.
  - `car_address` takes the first parseable address; §2.3 says to prefer IPv6 link-local over IPv4.
  - `Channel::read_message` allocates a new 8 KiB `Vec` on every read.
  - `pairing_post` ignores the HTTP status, so a 403/404 to `/pair-verify` shows up as "pairing reply lacks ...".
  - A stored pairing is forgotten on ANY `PairingError`, including `Store` I/O errors.
  - `voice::VoiceButton::down` moves to `Down` even when the Activate was debounced, so a `Release` is emitted with no `Activate`.
  - `pairing.rs` has no SRP known-answer test with fixed inputs (spec 03 §6.2 asks for one); the only SRP test checks the client against this crate's own server.
  
  Fix: - Format the MAC in lower case and use one helper for SETUP `deviceID`, `macAddress` and the mDNS `id`.
  - In `car_address`, prefer the first fe80::/10 IPv6 address, then any IPv6, then IPv4.
  - Keep one reusable read buffer in `Channel`.
  - In `pairing_post`, return `AirPlayError::Refused("pairing", status)` on non-2xx, and treat a refused `/pair-verify` as "run pair-setup".
  - Forget the stored key only for `PairingError::Refused`, `Verify`, `Missing` and `Tlv`.
  - In `VoiceButton::down`, stay in the previous state when the Activate is debounced (and the same in `up`).
  - Add an SRP test with fixed `a`, salt and `b` that asserts hard-coded hex for A, K, M1 and M2, and say in the report how the expected values were produced. If no second implementation is available on this machine, say so explicitly.

## carlink-vehicle (failed, 8 findings)

- **major** `crates/carlink-vehicle/src/lib.rs`

  First-contact logging rule is not met for the mapped iAP2 VehicleStatusUpdate values. ingest_iap2_status logs only `readings = samples.len()` on first contact; log_status_params dumps only `status.other`. The raw integers of parameters 3 (range), 4/5 (temperatures) and 6 (range warning) are never logged at info, and carlink-iap2 does not log them either (session.rs just forwards the event). When iap2.rs drops a value as a sentinel or implausible (e.g. a Fahrenheit 95 or a tenths-of-a-degree 250 with divisor 1) it logs at debug only, so at the default log level the value silently vanishes. These are exactly the values whose units are UNCONFIRMED (spec 02 section 6.3) and that `iap2_range_unit` / `iap2_temperature_divisor` exist to tune.
  
  Fix: In VehicleHub::ingest_iap2_status: (1) replace the first-contact line with an info! that prints the raw fields: `range = ?status.range, outside_temperature = ?status.outside_temperature, inside_temperature = ?status.inside_temperature, range_warning = ?status.range_warning, other = status.other.len(), readings = samples.len()` plus the configured `iap2_range_unit` and `iap2_temperature_divisor`. (2) Add to Inner a `Mutex<Option<(Option<u16>, Option<i16>, Option<i16>, Option<bool>)>>` holding the last raw mapped tuple; when the tuple differs from the stored one, log it at info for the first STATUS_CHANGE_INFO_LOGS (8) changes and at debug afterwards (same pattern as SeenParam.changes), then store it. (3) In crates/carlink-vehicle/src/iap2.rs make the drop visible once at the default level: have status_samples report dropped fields (e.g. return a small struct or a second Vec of `(&'static str, i32 raw)`), and in the hub log each dropped field name at warn! the first time it happens (one AtomicBool per field: range, outside, inside), debug afterwards. Add a unit test that a changed raw tuple increments the change counter and that it saturates at 8.

- **minor** `crates/carlink-vehicle/src/obd.rs`

  check_fatal treats any line containing "BUS INIT" as fatal. On ISO 9141 / KWP2000 protocols the ELM327 prints "BUS INIT: OK" before the first successful reply, so every session on such a car would be torn down. The Bronco is CAN, so this does not affect the target, but the code claims to handle protocols 0..=12.
  
  Fix: In check_fatal change the test to `upper.contains("BUS INIT") && upper.contains("ERROR")` (covers "BUS INIT: ERROR" and "BUS INIT: ...ERROR"). Also make parse_lines / frames ignore a line that starts with "BUS INIT" so it is not taken as data. Add a test: reply "BUS INIT: OK\r41 0C 1A F8" to 010C decodes to 1726.0, and "BUS INIT: ERROR" is an Err.

- **minor** `crates/carlink-vehicle/src/obd.rs`

  With pause_when_engine_off (default true), after 60 s of zero RPM every non-RPM PID is skipped. With ignition on and engine off (waiting in the truck, the Pi is powered) fuel level, battery voltage and ambient temperature age past vehicle.max_age_ms and summary() reports them as null, so the assistant cannot answer "how much fuel do I have" and the derived range disappears.
  
  Fix: In run_session, while `!engine.running()` keep polling the Slow group at a reduced rate instead of skipping it: replace the `continue` branch so that only Group::Fast non-RPM PIDs are skipped, and Slow PIDs are read with `next = Instant::now() + slow.max(Duration::from_secs(30))`. In lib.rs derive(), nothing changes. Document in README item 7 that slow PIDs are polled every max(slow_interval, 30 s) while the engine is off, and note that values older than max_age_ms (10 s) will still read null between polls; under REQUESTS ask carlink-core for a `vehicle.obd.engine_off_interval_ms` knob. Add a test with the fake ELM that a slow PID is still requested after the EngineWatch reports off.

- **minor** `crates/carlink-vehicle/src/lib.rs`

  forward_nmea writes the text exactly as received (after trim()) to the gpsd FIFO. nmea::verify tolerates leading junk before '$' and NUL bytes, and str::trim() does not strip NUL, so a sentence such as "\0$GPGGA...*54" or "xx$GPGGA...*54" passes the checksum and is forwarded to gpsd with the junk attached.
  
  Fix: Forward the canonical form. Add `pub fn canonical(sentence: &str) -> Option<&str>` to nmea.rs that returns the slice from the first '$' through the two checksum digits after the last '*' (reuse the index arithmetic of verify), and in ingest_one_nmea call `self.forward_nmea(canonical)` with that slice instead of `sentence`. Add a test in nmea.rs: canonical("\u{0}junk$GPHDT,1.0,T*XX\u{0}") returns exactly "$GPHDT,1.0,T*XX" (with the right checksum).

- **minor** `crates/carlink-vehicle/src/lib.rs`

  source_lost clears only the named source from the bus, although both iAP2 sources ride the same link and the kept status (last_status) is cleared for either. README usage tells the daemon to call only source_lost(Iap2Location) on link down, which leaves the Iap2VehicleStatus fields (range, temperatures, range warning) on the bus with rank 50 until they age out, and for stale_after_ms they still block the OBD / derived values.
  
  Fix: In source_lost, when `source` is Iap2Location or Iap2VehicleStatus, call `self.inner.bus.clear_source` for BOTH DataSource::Iap2Location and DataSource::Iap2VehicleStatus, and reset last_gga_ms / last_hdt_ms / last_pascd_speed_ms to NEVER. Extend the existing source_lost test to assert that range_km from Iap2VehicleStatus is gone after source_lost(Iap2Location). Update the rustdoc and README usage line.

- **minor** `crates/carlink-vehicle/src/nmea.rs`

  Plausibility limits are applied to PASCD speed only. rmc() accepts any non-negative finite knots value (a garbage 99999 knots becomes 51 km/s on the bus and feeds the motion gate and range learning), and hdt() accepts any finite number without range check, unlike the RMC course which is normalised.
  
  Fix: In rmc(): after converting to m/s, push SpeedMps only if the value is <= MAX_SPEED_MPS (same constant as PASCD). In hdt(): accept only values in 0.0..=360.0 and map 360.0 to 0.0 (return an empty Vec otherwise). Add one test for each: RMC with 99999 knots yields no SpeedMps; `GPHDT,720.0,T` yields nothing.

- **minor** `crates/carlink-vehicle/src/iap2.rs`

  Temperatures are assumed Celsius; the only knob is the divisor. A SYNC 4 that reports Fahrenheit cannot be configured, and the -60..85 window drops its values above 85. The junior documented this as a known gap; it needs a core change and cannot be fixed inside this crate.
  
  Fix: No code change in this crate now beyond the major finding (which makes the raw values visible). Keep the item in the report under REQUESTS exactly as: "carlink-core: add `vehicle.iap2_temperature_unit = \"celsius\" | \"fahrenheit\"` (default celsius) to VehicleConfig". Once it exists, convert in iap2::temperature() after the divisor ((f - 32) * 5 / 9) and apply the plausibility window to the Celsius result.

- **minor** `crates/carlink-vehicle/README.md`

  The Testing section says `cargo test -p carlink-vehicle` runs 101 unit tests; the real count is 123. Item 2 of 'Assumptions' still describes the PASCD speed as fixed field 7 although the code now takes the newest (offset, speed) pair at index 5 + 2N with field 7 as fallback.
  
  Fix: Update the test count to the number printed by the final cargo test run, and rewrite assumption 2 to describe the sample-count layout (field 5 = N, speed at 5 + 2N, fallback PASCD_SPEED_FIELD = 7, count clamped to 50).

## carlink-iap2 (passed, minor items only, 8 findings)

- **minor** `crates/carlink-iap2/src/link.rs`

  A reset-looking packet before any SYN takes the link down. In on_packet the Detecting guard only ignores packets without the SYN bit; control byte 0xA0 has that bit, so it reaches the `header.control == 0xA0 || header.has(control::RST)` check and yields Down(PeerReset) (confirmed by probe). Spec 02 section 2.6 rule 1 says to ignore every FF 5A packet that is not SYN or SYN+ACK while no SYN has been seen. The existing test reset_and_sleep_before_syn_are_ignored only covers 0x10 and 0x08.
  
  Fix: In on_packet, change the first guard to: if self.state == LinkState::Detecting and header.control is neither 0x80 nor 0xC0, log at debug and return. This must sit before the RST/SLP checks. Extend reset_and_sleep_before_syn_are_ignored with control bytes 0xA0, 0x90 and 0xE0 and assert the state stays Detecting with no events and no output.

- **minor** `crates/carlink-iap2/src/link.rs`

  on_syn ignores a SYN in Open state whenever its PSN equals the original SYN's PSN (confirmed by probe). A head unit that restarts its iAP2 stack and always starts at the same PSN (the Jaguar capture shows 0x18) would be ignored until it drops USB. Spec 02 section 2.10 marks mid-session SYN on wired as UNCONFIRMED, so this needs a tolerant path.
  
  Fix: In on_syn, in the `self.state == LinkState::Open` branch, treat a same-PSN SYN as a duplicate only while nothing has happened on the link: `header.psn == self.peer_psn0 && !self.first_data_seen && self.tx_next == self.our_psn0.wrapping_add(1)`. Otherwise call self.restart() as for a new PSN. Add a test: open the link, exchange one data packet each way, send the same SYN again, and expect LinkEvent::Restarted plus a fresh SYN+ACK. Keep the existing duplicate-SYN-right-after-open behaviour under test.

- **minor** `crates/carlink-iap2/src/link.rs`

  Two negotiation edge cases. (1) In AwaitFinalAck any SYN-bit packet with the original PSN gets the stored SYN+ACK back, including a SYN+ACK counter-offer (0xC0) with a changed LSP; spec 02 section 2.6 rule 5 says a counter-offer is a new offer to answer again, and these re-sends do not count toward max_negotiation_rounds. (2) `self.rounds += 1` is a u8 that overflows (panic in debug builds) when iap2.max_negotiation_rounds is 255.
  
  Fix: (1) In on_syn, take the 're-send the stored SYN+ACK' shortcut only when header.psn == self.peer_psn0 and the LSP payload equals the previous SYN's payload; keep the last SYN payload as Bytes for the comparison. Otherwise fall through to the new-offer path, which counts a round. (2) Use `self.rounds = self.rounds.saturating_add(1)`. Add a test for a 0xC0 counter-offer with the same PSN and different timers: the new SYN+ACK must echo the new LSP bytes 4..=9.

- **minor** `crates/carlink-iap2/src/features.rs`

  now_playing_message treats an empty requested-field set as 'no filter'. The sets are always filled from the car's 0x5000, so an empty set means the car asked for nothing in that group. Probe: a 0x5000 that requests only playback field 0 still gets media group {1, 12}. Spec 02 section 6.5 says to send only requested fields.
  
  Fix: Change the closure to `set.contains(&field)` with no is_empty escape, and update the doc comment ('An empty set means no filter' becomes 'An empty set means the car asked for nothing in that group'). If the resulting message has no group at all, return it with no params and have Iap2Session::try_send_now_playing skip sending when msg.params.is_empty(). Fix the unit tests that pass empty sets to pass explicit sets, and add a session test for a 0x5000 with only group 1.

- **minor** `crates/carlink-iap2/src/session.rs`

  The device UUID for 0x4E0C is random on every session unless the daemon passes SessionTunables::device_uuid. run() (the contract entry point) always uses default tunables, so the car sees a new phone identity on every plug-in. Spec 02 section 4.6 says to generate once and persist.
  
  Fix: Until carlink-core carries device_uuid (keep the README REQUEST), make the fallback stable. In Iap2Session::with_tunables, when tun.device_uuid is None or empty, derive the UUID from SHA-256 over b"carlink-iap2 device uuid" followed by cfg.device_name: take the first 16 bytes, set the version and variant bits as random_uuid does, and format upper-case 8-4-4-4-12. sha2 is already a dependency. Keep random_uuid for call UUIDs. Add a test that two sessions built from the same config announce the same UUID, and update the README lines that say 'generated per session'.

- **minor** `crates/carlink-iap2/src/driver.rs`

  iap2.persist_strategy and iap2.strategy_path are never read or written, here or anywhere else in the workspace. Spec 02 section 5.3 requires the working start strategy to be persisted and used on the next attempt. Today a car that ignores IdentificationRejected ends every attempt with Down(RejectionNotHonoured) after 5 s, and the next attempt rejects again, unless the daemon implements the README request. The architecture puts the persist duty on the consumer of Ready, so this is not a contract breach, but the config keys belong to [iap2] and the driver is the only I/O layer of this crate.
  
  Fix: Implement load and store in run_with_tunables when cfg.persist_strategy is true. Before building the session, read cfg.strategy_path inside tokio::task::spawn_blocking with carlink_core::fsutil::read_optional. Accept the content `{"strategy":"modern"}` or `{"strategy":"reject_start_session"}` by plain string matching (no new dependency); on a match override cfg.start_strategy and log at info; on a missing or unparsable file keep the config value and log at debug. When flush sees Iap2Event::Ready { used_strategy }, or the run ends with LinkDownReason::RejectionNotHonoured (store Modern), write the file with fsutil::write_atomic inside spawn_blocking if the value differs from what was loaded. An I/O error is a warn, never fatal. Add tests with a temp-dir path: RejectionNotHonoured writes modern, and the next run with that file accepts on the first 0x1D01. Document in the README that deleting the file or setting persist_strategy = false returns to the configured strategy.

- **minor** `crates/carlink-iap2/src/features.rs`

  parse_carplay_start forwards whatever text the car put in 0x4301 group 0 as CarPlayStartHint.addresses after only stripping a %zone. These strings come from the car and go to the AirPlay connector.
  
  Fix: Keep an address only if `bare.parse::<std::net::Ipv6Addr>()` succeeds (also accept Ipv4Addr); log dropped entries at warn with the text truncated to 64 characters. Add a unit test with one valid fe80:: address, one with a %zone suffix (kept without the zone) and one garbage string (dropped).

- **minor** `crates/carlink-iap2/src/session.rs`

  Two small items. (1) CommunicationsUpdate (0x4158) is static: field 10 (current call count) is always 0, also during a call reported through Iap2Command::CallState, and nothing is re-sent when the call state changes. (2) With trace_messages on (the core default) dispatch logs every incoming message at info, including the once-per-second 0xFFFB location message and 0xA101, for the whole drive.
  
  Fix: (1) Give features::communications_message a call-count argument (1 when self.call is Some, else 0) for field 10. In update_call, when comms_fields is Some and contains 10 and the count changed, queue a 0x4158 carrying only field 10. Add a test. (2) In dispatch, log id::LOCATION_INFORMATION and id::VEHICLE_STATUS_UPDATE at info only the first time per session (reuse a BTreeSet like unhandled_seen) and at trace afterwards; all other ids stay as they are.

## carlink-assistant (failed, 8 findings)

- **major** `crates/carlink-assistant/src/session.rs`

  The session time limit (assistant.max_session_s, default 120 s, easily reached with 5 follow-ups) skips the whole Closing sequence. run_session wraps converse() in tokio::time::timeout and on expiry just drops the future. Consequences: (1) stream.control.close() and transcript.close() are never called; (2) the speak_loop task spawned in answer() is NOT aborted, because dropping a JoinHandle detaches it. It keeps a clone of stream.speaker and of Arc<dyn SpeechControl>, so it keeps fetching TTS and playing the rest of the reply through the car after the UI showed 'Session time limit reached' and went Idle; (3) carlink-airplay only closes the speech stream when the last Arc<SpeechCtl> is dropped (audio_task.rs, impl Drop for SpeechCtl), so the car stays in speech mode until that detached task ends, while MediaInterrupted(false) has already been published and a new Activate can start a second session on top of the open stream. Spec 07 section 7.3 requires Closing to be reachable from every state, always in order (stop backend, flush playout, TEARDOWN, restore modes). No test covers the time limit.
  
  Fix: 1. Move the deadline inside converse(): after the stream and transcript are open, run `tokio::time::timeout_at(deadline, self.conversation(...))` (compute the deadline in run_session and pass it in), map expiry to a new `AssistantError::Timeout("session")`-style result (or a SessionEnd::TimedOut variant), and let the existing cleanup at the end of converse() run in every case: flush_playout, transcript.close(), stream.control.close(). Remove the outer timeout in run_session (or keep it only as a last resort with a generous margin). 2. Make the speech task abort when its owner goes away: wrap the JoinHandle in a small guard struct whose Drop calls handle.abort() (or use tokio_util-free equivalent: `struct AbortOnDrop(JoinHandle<..>)`), and use it in answer() so any early exit or dropped future stops speech. 3. On the time-limit path call stream.control.flush_playout() before close, and clear pending/deferred as today. 4. Add a test in tests/voice_turn.rs: set max_session_s = 1, make the mock TTS stream audio slowly for several seconds, and assert that run_session returns within ~2 s, the fake car's close counter is 1, no speaker PCM arrives after run_session returned, and MediaInterrupted is [true, false].

- **major** `crates/carlink-assistant/src/tools.rs`

  CarTools always defers the seven DEFERRED_TOOLS (spotify_play/resume/queue/next/previous, youtube_play/resume): invoke() pushes them to self.deferred and returns {"ok":true,"deferred":true}. Only session.rs ever calls run_deferred(). serve_http() and serve_stdio() serve the same CarTools, so over those transports (the loopback endpoint for 'the owner's own apps' and the stdio inspector path) these tools report success and never do anything, and the deferred Vec grows without bound for as long as a client keeps calling. Likewise phone_call can never dial there with confirm_calls on, because begin_user_turn() is never called, and the client is told to 'call again with confirmed true' forever.
  
  Fix: 1. Add a mode to CarTools: a field `defer_media: bool` with `CarTools::new(cfg, deps)` keeping today's behaviour (true, used by the voice session) and a second constructor `CarTools::immediate(cfg, deps)` (false). In invoke(), only take the deferred branch when defer_media is true; otherwise fall through to the normal timeout + dispatch path. 2. Make serve_http and serve_stdio refuse a deferring instance: return AssistantError::Config("external MCP transports need CarTools::immediate") when tools.defer_media is true (or build the immediate instance inside them from cfg + ToolDeps; then change their signatures to take cfg and ToolDeps and say so in the README under REQUESTS for carlinkd). 3. Cap the deferred list (for example 8 entries; when full return fail(ServiceError::denied("too many media actions in one turn"))). 4. In immediate mode make phone_call with confirm_calls on return a clear failure such as {ok:false, kind:"denied", error:"calls need a spoken confirmation in a voice session"} instead of a read-back that can never be confirmed, and document it in the README. 5. Tests in tests/tools_policy.rs: an immediate CarTools runs spotify_play at once (fake music service sees the play, result has no `deferred`); serve_http with a deferring CarTools is refused; the deferred cap.

- **minor** `crates/carlink-assistant/src/session.rs`

  The opening step in converse() (`tokio::join!` of speech.open and open_transcription, each up to OPEN_TIMEOUT = 10 s) does not watch shutdown, Cancel or a starting phone call. A shutdown or Cancel during a slow car SETUP is not seen for up to 10 s.
  
  Fix: Wrap the join in a tokio::select! (biased) with shutdown.wait(), a call becoming active (telephony.watch_calls()) and triggers.recv() == Cancel. On any of them, close whichever half already opened (if the speech stream opened, call stream.control.close()) and return SessionEnd::Shutdown / Preempted / Cancelled. Pass `triggers` and `shutdown` into converse for this (they already are). Add a test with a fake SpeechAudio whose open() sleeps 5 s and a shutdown after 100 ms.

- **minor** `crates/carlink-assistant/src/session.rs`

  In answer(), `rounds` is a u8 incremented with `rounds += 1` before the check `rounds > a.responses.max_tool_rounds`. With max_tool_rounds = 255 the check can never be true and the increment overflows: a panic in debug builds, an endless tool loop (until the session limit) in release.
  
  Fix: Test before incrementing: `if rounds >= a.responses.max_tool_rounds { ...stop... } rounds += 1;` (or make rounds a u16/usize). Add a unit-level test or a note in Config validation is not needed.

- **minor** `crates/carlink-assistant/src/session.rs`

  listen() locks onto the first transcription item id it sees (`accepts`). A late `...transcription.delta` of the previous turn's item (possible when that turn ended through the final_timeout_ms fallback) arriving at the start of the next listen makes the new turn follow the old item: every event of the real new item is rejected and the turn ends as silence.
  
  Fix: Keep the item id of each finished turn in the conversation loop (a small `last_item: Option<String>` passed into listen) and make `accepts` return false for that id without storing it. Add a unit test for accepts with a retired id.

- **minor** `crates/carlink-assistant/src/session.rs`

  Cleanup order in converse(): `transcript.close().await` (a WebSocket close with no timeout) runs before `stream.control.close()`. On a dead link with a full socket buffer the close frame can block, which keeps the car in speech mode (media not restored) for as long as it blocks. TtsSession::close in speak_loop and the plain `self.sink.send` calls in TtsSession::speak (openai.rs) have the same missing timeout, while TranscriptionSession::send already has one.
  
  Fix: Close the car stream first (`stream.control.close()`), then close the sockets under `tokio::time::timeout(Duration::from_secs(1), ...)`. In openai.rs give TtsSession a `send` helper with the same PING_EVERY timeout as TranscriptionSession::send and use it for the response.create and the ping; wrap both close() bodies in a 1 s timeout.

- **minor** `crates/carlink-assistant/src/openai.rs`

  Server-controlled sizes are not bounded as ARCHITECTURE section 7 asks: connect_async uses tungstenite's defaults (64 MiB message, 16 MiB frame); SseParser caps one line at 1 MiB but `self.data` (lines of one event) and ResponsesOutput.text/items for one response have no total cap; the non-streaming path uses `response.json()` on an unbounded body.
  
  Fix: Use `tokio_tungstenite::connect_async_with_config(request, Some(WebSocketConfig::default().max_message_size(Some(1 << 20)).max_frame_size(Some(1 << 20))), false)`. In SseParser track the total bytes of the pending event and set `overflowed` past 1 MiB. In respond() stop with AssistantError::Protocol("response too large") once the bytes received for one response pass a fixed cap (for example 2 MiB), and read the non-streaming body through the same capped chunk loop instead of response.json(). Add unit tests for the event cap.

- **minor** `crates/carlink-assistant/README.md`

  Secret exposure through a dependency, not noted anywhere: tungstenite 0.30 logs the raw client handshake with `trace!("Request: {:?}", ...)` (handshake/client.rs line 197), which includes the `Authorization: Bearer sk-...` line. It is not emitted today because the workspace builds tracing-subscriber without the `tracing-log` bridge, but anyone who adds a `log` backend or the bridge and sets trace level would write the key to the log.
  
  Fix: Add this to the README under REQUESTS for carlinkd / carlink-core: the log setup must never enable `log`-crate records from the `tungstenite` target below DEBUG (keep the tracing-log bridge off, or add the filter directive `tungstenite=debug` unconditionally), and the daemon's log writer should pass every line through carlink_core::secret::redact. State the reason (the handshake trace line contains the Authorization header).

## carlink-usb (failed, 10 findings)

- **major** `crates/carlink-usb/src/driver.rs (with crates/carlink-usb/src/ffs.rs)`

  The boot-loop guard is armed only after the `40 51` ACK is on the wire. `ffs::run` performs the status stage in `apply()` and returns; only then does `switch_and_host` spawn a blocking task that calls `fsutil::write_atomic(switch_marker_path)`, which is a temp write, a file fsync, a rename and a directory fsync (tens of ms on an SD card). The car flips its own role, and may cut VBUS, as soon as it sees the ACK. If the Pi loses power before those fsyncs finish, the marker never reaches disk, `boot::startup_check` returns `Clean` on every boot, and the Pi brown-out-loops forever. The same write also sits inside the ACK-to-host latency, whose default budget is 10 ms.
  
  Fix: Make the marker durable before the ACK.
  1. In `ffs.rs`, add `pub before_role_switch_ack: Option<Arc<dyn Fn() + Send + Sync>>` to `Ep0Settings`. In `run()`, in the `Event::Setup` arm, when `decision.role_switch` is true, call the hook after `log_request(...)` and before `apply(...)`. It already runs on the blocking ep0 thread.
  2. In `driver.rs`, pass `startup_count` into `device_phase` and set the hook to a closure that calls `carlink_core::fsutil::write_atomic(&usb.power.switch_marker_path, boot::marker_content(startup_count).as_bytes())`. It must log the elapsed milliseconds at info, and log the existing "boot-loop guard is not armed" error on failure. It must never prevent the ACK.
  3. Remove the marker write from the `blocking("role switch", ...)` closure in `switch_and_host`; keep the teardown and the NCM warning there.
  4. Keep every existing `clear_marker`/`undo_switch` path. Also call `clear_marker` when `device_phase` returns `Err` or `DeviceEnd::Shutdown`; it is harmless if the marker is absent.
  5. In `probe.rs`, set `before_role_switch_ack: None`; its fsynced sink line already lands before the ACK.
  6. Update the module docs in `boot.rs` and `driver.rs` and the README to say "written before the ACK of 40 51".

- **major** `crates/carlink-usb/src/probe.rs`

  `previous_run_verdict` can report the wrong answer in exactly the case the probe exists to detect. It only counts a line whose kind is `ack`, and `run()` writes that line after `ffs::run` has returned, i.e. after the ACK went out. If the car cuts VBUS within the few tens of ms that fsync takes, the log ends with the pre-ACK line `t=…ms ep0 c1 bm=40 req=51 … ROLE SWITCH` (which the sink fsyncs before `apply`). The next start then prints "previous run never reached the role switch" and the owner concludes single-cable power is fine. The sampler also starts only after that second fsync, so the first tens of ms after the ACK are never sampled.
  
  Fix: 1. In `previous_run_verdict`, compute `last_ack` as the last line where `line_kind(l) == Some("ack")` OR (`line_kind(l) == Some("ep0")` AND `l.trim_end().ends_with("ROLE SWITCH")`). Keep the rest of the match.
  2. Add a unit test: a log of `"t=1ms start x\nt=5ms ep0 c1 bm=40 req=51 wValue=0001 wIndex=0000 wLength=0 -> ack (role_switch_request) ROLE SWITCH\n"` must give the "INSIDE the power window" verdict. Keep the existing test that an ordinary `ep0 … -> ack (power_offer)` line does not count.
  3. In `run()`, call `spawn_sampler` immediately after `ffs::run` returns `RoleSwitch`, before the `log_line(.., "ack", ..)` call.
  4. Update the README probe section to match.

- **minor** `crates/carlink-usb/src/host.rs`

  `open()` calls `attach()` exactly once. `scan_once` returns a candidate as soon as its sysfs directory and `descriptors` file exist, which can be before the kernel has selected the configuration and created the interface nodes. A claim that fails in that window (ENOENT/EBUSY) fails the whole attempt: the role reverts, 20 s spacing follows, and the car sees a failed attempt. `recover()` already retries the same situation. `interface_dir()` also hard-codes configuration value 1 (`<dev>:1.<n>`).
  
  Fix: 1. In `scan_once`, read `bConfigurationValue` from the device directory and only return a `CarCandidate` when it parses to a non-zero `u8`; still log the sighting either way. Store it as `config_value: u8` on `CarCandidate` and `Attachment`.
  2. Give `interface_dir` a `config_value` parameter, use `format!("{name}:{config_value}.{interface}")`, and update its test.
  3. In `open()`, wrap the first `attach(...)` in a retry loop like the one in `recover()`: on `Err`, retry every `car_enum_poll_ms` for up to 1000 ms, log each retry at debug, and return the last error after the deadline.

- **minor** `crates/carlink-usb/src/host.rs`

  The NCM transmit path allocates and copies twice per Ethernet frame: `encoder.finish()` builds a fresh `BytesMut`, then `send_out` allocates a new `nusb` `Buffer` and copies again (and again on each retry). It sends one frame per USB transfer. This is the path the H.264 video takes, at roughly a thousand frames per second, on a Pi where RAM and CPU are tight.
  
  Fix: In `ncm_tx`, after the awaited `tap.read_frame`, keep pushing frames into the encoder while a non-blocking TAP read returns one and `encoder.push` accepts it. Add `Tap::try_read_frame(&self, buf) -> io::Result<Option<usize>>` that does one `libc::read` and maps `WouldBlock` to `None`. Call `finish()` once per batch; a frame that `push` refuses because the block is full is sent in the next block, not dropped. In `send_out`, take the `Bytes` and build the `Buffer` once outside the retry loop where nusb allows resubmitting the returned buffer. Leave the public `ncm` API unchanged.

- **minor** `crates/carlink-usb/src/ncm.rs`

  `NtbParameters::parse` ignores `wNdpInDivisor` (offset 8), `wNdpInPayloadRemainder` (10), `wNdpOutDivisor` (20) and `wNdpOutPayloadRemainder` (22). The encoder always aligns datagrams to 4 with remainder 0. A car that declares another OUT divisor or remainder would be sent misaligned datagrams with no log line to diagnose it; SYNC 4's values are UNCONFIRMED.
  
  Fix: Add `out_divisor: u16` and `out_payload_remainder: u16` to `NtbParameters`, parsed little-endian from offsets 20 and 22. Add `NcmEncoder::set_datagram_alignment(divisor, remainder) -> (u16, u16)` that accepts a power-of-two divisor from 4 to 64 with remainder < divisor, else falls back to (4, 0). Place each datagram at the first block offset >= current where `offset % divisor == remainder`; replace the `align4` use in `size_with`, `push` and `finish`. Call it from `ncm_tx` in `host.rs` and warn when the fallback was used. Add round-trip tests for (4,0), (8,0) and (4,2).

- **minor** `crates/carlink-usb/src/host.rs`

  The `driver.rs` module doc says everything that touches sysfs runs on blocking threads, but `host.rs` does synchronous I/O on the async runtime. `scan_once` (read_dir, canonicalize, three file reads per device, every 25 ms) runs inside `wait_for_car`. `Tap::open` (open plus four ioctls), `role::pin_awake`, `bound_driver`, the `wait_for_netdev` reads and `sup.attachment.sysfs.exists()` are also inline. These are short, but the claim is false and they run during the car's 4 s start-up window.
  
  Fix: In `wait_for_car`, run each scan through `tokio::task::spawn_blocking`: move the `Scanner` in and out of the closure, map a `JoinError` to `UsbError::Kernel`. Do the same for `Tap::open` in `open()` and for `pin_awake` and the `bound_driver` checks. Leave the single `exists()` call in the supervisor tick and correct the `driver.rs` module doc to say what is and is not off the runtime.

- **minor** `crates/carlink-usb/src/ep0.rs`

  `GET_DESCRIPTOR(HID)` (`81 06` with wValue `0x2100`) falls through to `unknown_in` and is stalled. FunctionFS forwards this interface-recipient request to userspace, and a real HID device answers it with its 9-byte HID class descriptor. A head unit that asks for it before the report descriptor would see a stall on the HID interface; SYNC 4 behaviour is UNCONFIRMED, so this should be a tolerant path.
  
  Fix: In `classify`, add an arm `(0x81, 0x06) if s.value == 0x2100` that returns `Answer::Data(truncated(descriptors::hid_class_desc().to_vec(), s.length))` with label `"hid_descriptor"`. Add table tests for wLength 9 (9 bytes, `09 21 11 01 00 01 22 D0 00`) and wLength 4 (first 4 bytes), and add the row to the README request table.

- **minor** `crates/carlink-usb/src/role.rs`

  `ncm_module_warning` tells the owner to "add the modprobe.d entry from deploy/", and the README says the same, but `deploy/` contains only `carlink.example.toml`, `overlays/` and `wifi/`. No such file exists, and there is no modules-load entry for `tun`, which `Tap::open` needs (`/dev/net/tun`).
  
  Fix: If this crate owns files under `deploy/`, as it does `deploy/overlays/carlink-dwc2.dts`, add `deploy/modprobe.d/carlink-cdc-ncm.conf` containing `blacklist cdc_ncm` and `install cdc_ncm /bin/false`, with a comment to remove it for `usb.ncm = "kernel"`. Add `deploy/modules-load.d/carlink.conf` listing `libcomposite`, `usb_f_fs`, `usb_f_uac1` and `tun`. Point the warning text and the README at those exact paths. If the crate does not own `deploy/`, change the warning to spell out the two modprobe lines and list both files under REQUESTS.

- **minor** `crates/carlink-usb/src/host.rs`

  When the car re-presents and the supervisor re-claims it (up to `REACQUIRE_MAX` times), the consumer of `HostSession.iap2` gets no signal. The car restarts its iAP2 link from SYN, but the iAP2 layer keeps its old link state on the same `BytePipe`, so the "2 iAP2 bring-up retries" of spec 01 section 5.2 cannot be triggered. The architecture contract only has `ended`, so this cannot be fixed inside this crate.
  
  Fix: No code change in this pass. In the final report, under REQUESTS, ask for a re-attach signal in the ARCHITECTURE section 5.2 contract, for example `pub reattached: watch::Receiver<u32>` on `HostSession`, incremented by the supervisor after each successful re-claim. Until that exists, log each re-claim at warn with the text "iAP2 link must restart" so the truck log shows it.

- **minor** `crates/carlink-usb/src/probe.rs`

  `sample_once` spawns `vcgencmd` twice per sample and each sample line is fsynced, so the real interval on the Pi will be several times the configured `probe_sample_ms = 10`. The code reports `mean_interval_ms` in the `window-complete` line but never warns, and the README example shows an unrealistic `mean_interval_ms=10.1`.
  
  Fix: Read `get_throttled` only on every 10th sample and repeat the last value in between, so `pmic_read_adc EXT5V_V` is the only process spawned per sample. After the window, if `mean_interval_ms` is more than 3x `probe_sample_ms`, write a `warning` line with the actual interval and note that a dip shorter than it can be missed. Add `mean_interval_ms: Option<f64>` to `ProbeReport` and print it in the `carlink-probe` summary. Change the README example to a realistic value.

## carlink-apps (failed, 12 findings)

- **major** `crates/carlink-apps/src/process.rs, src/youtube.rs, src/waydroid.rs, src/lib.rs`

  Chromium (`--ozone-platform=wayland`), `waydroid session start`, `waydroid show-full-ui` and the other `waydroid` calls are spawned with the daemon's inherited environment only. The compositor socket is a config value (`media.wayland_display`, default "wayland-carlink", plus `media.xdg_runtime_dir`); carlink-media passes both explicitly and never relies on the environment. Unless the daemon happens to be started with WAYLAND_DISPLAY/XDG_RUNTIME_DIR set, Chromium exits with no display, Waydroid refuses to start a session, and the Pulse/D-Bus session sockets are not found. YouTube, Waze and Google Maps then cannot work on the Pi.
  
  Fix: Add an `envs: &[(&str, &std::ffi::OsStr)]` parameter (or a small `ChildEnv` struct) to `process::run`, `run_capped` and `spawn_detached`, applied with `Command::envs`. In `lib.rs::start` build it once from config: `WAYLAND_DISPLAY = cfg.media.wayland_display`, and `XDG_RUNTIME_DIR = cfg.media.xdg_runtime_dir` when it is `Some` (when `None`, leave the inherited value). Pass it into `Waydroid::new` and `YouTubePlayer::new` (extra constructor argument) and use it for every `waydroid` command and for the Chromium spawn. Do NOT pass it to the `sudo -n carlink-intent` calls. Add unit tests for the pure function that builds the env list (Some / None runtime dir).

- **major** `crates/carlink-apps/src/bin/carlink-intent.rs`

  The root helper keeps its marker at `/run/carlink/location-provider`. `/run/carlink` is the daemon's own runtime directory (the NMEA FIFO lives there), so it is writable by the unprivileged `carlink` user. `std::fs::write` follows symlinks, so that user can make root truncate and overwrite any file (for example a symlink to /etc/shadow); `create_dir_all` as root in a user-owned tree has the same problem. This breaks the privilege boundary the helper exists for. Second defect in the same function: failure is detected only by searching STDOUT for "error"/"Exception", but `cmd location` writes errors to stderr and `waydroid shell` exits 0 because the script ends with `exit`. After a Waydroid session restart the test provider is gone, the marker stays, every fix fails silently and Android has no GPS until reboot.
  
  Fix: (1) Move the marker to a root-only directory: `const MARKER_DIR: &str = "/run/carlink-intent"`; create it with `std::os::unix::fs::DirBuilderExt::mode(0o700)` (non-recursive `create`, ignore AlreadyExists), then verify with `symlink_metadata` that it is a real directory owned by uid 0 before use; create the marker with `OpenOptions::new().write(true).create_new(true)` (O_EXCL never follows a symlink) and treat AlreadyExists as success. Gate the unix-only calls with `#[cfg(unix)]` so the Windows test build still compiles. (2) Make `shell()` return both streams (for example a struct `{ stdout, stderr }`) and in `location()` treat the call as refused when EITHER stream contains "error" (case-insensitive), "Exception", "Unknown command" or "usage:"; on refusal delete the marker and return an error, so the next call re-sends LOCATION_ADD and LOCATION_ENABLE. (3) Put the first 200 characters of stderr in the error text so `location.rs` logs it on first contact (this syntax is UNCONFIRMED). Add tests for the reply classifier as a pure function `fn location_refused(stdout: &str, stderr: &str) -> bool`.

- **major** `crates/carlink-apps/src/spotify.rs, src/lib.rs`

  Spotify sign-in is unreachable. `SpotifyPlayer::begin_login` is called from nowhere in the workspace, and `Apps` exposes Spotify only as `Arc<dyn MusicPlayer>` (wrapped in `FocusedMusic`), so no other crate can call it. The only way to get a refresh token is to write the file by hand. The callback listener is also fragile: `serve_callback` accepts exactly one TCP connection and reads its first line with no timeout, so a browser preconnect or any stray local connection takes the single slot and the real redirect is never served; the port then stays bound for the 10-minute LOGIN_TTL and a second `begin_login` fails with "callback port busy". The doc comment says the URL can be opened on the owner's phone, which cannot work with a `127.0.0.1` redirect.
  
  Fix: (1) In `lib.rs` keep the `Arc<SpotifyPlayer>` in a private field of `Apps` and add `impl Apps { pub async fn spotify_login_url(&self) -> ServiceResult<String> }` delegating to `begin_login` (additive, does not change the contract fields). Also add `pub async fn spotify_signed_in(&self) -> bool` (refresh token file loads). In `start`, when `apps.spotify.enabled`, `client_id` is non-empty and no refresh token loads, publish one `ToastLevel::Warn` toast "Spotify is not signed in: open Settings". List under REQUESTS that carlink-core/shell need an IPC command to call `spotify_login_url` and open it in the kiosk browser on the Pi. (2) In `serve_callback` loop on `listener.accept()` until LOGIN_TTL: give each connection a 5 s timeout for `read_line`; on `Callback::Missing` or a timeout answer 404 / close and keep accepting; finish only on Code, Denied or StateMismatch. (3) Keep the login task's `JoinHandle` (abort handle) in the player and abort the previous one at the start of `begin_login`, so a restart never hits a busy port. (4) Fix the doc comment and README: the URL must be opened in the browser on the Pi. Add tests using a real loopback listener: an idle first connection followed by the real callback still completes; a second `begin_login` succeeds.

- **major** `crates/carlink-apps/Cargo.toml, src/spotify.rs, src/lib.rs, README.md`

  Architecture section 5.5 requires a cargo feature `librespot` (off by default) that adds the in-process Connect device; the hard rules say a C-dependent dependency must sit behind an off-by-default feature and be reported as not compiled here. The crate has no `[features]` section at all, and the README states the device is "not behind a cargo feature". As shipped nothing in the project provides the Connect device named `apps.spotify.device_name`, so every play/pause/next call ends in "device is not online": Spotify cannot play on the Pi. `apps.spotify.connect_device` and `bitrate_kbps` are read by nothing.
  
  Fix: Add `[features] default = []` and `librespot = ["dep:librespot-core", "dep:librespot-connect", "dep:librespot-playback", "dep:librespot-oauth", "dep:librespot-metadata"]` with those crates as `optional = true` (check the current version on crates.io first; `default-features = false` on librespot-playback so no ALSA/PortAudio back end is pulled). Add `#[cfg(feature = "librespot")] mod connect;` implementing the spec 06 section 2 device: load cached credentials from the state dir, device name `cfg.apps.spotify.device_name`, bitrate from `bitrate_kbps` (96/160/320), PCM 44.1 kHz s16 stereo written to a `pw-cat --playback --target <media.media_sink>` child (librespot's pipe/subprocess sink or a small `Sink` impl) so no C audio back end is needed; reconnect with backoff; never log credentials. In `start`, when the feature is on and `enabled && connect_device`, spawn it; when the feature is off keep today's log line but at `warn` and say which feature is missing. Verify that default builds are unchanged (the three commands must still pass without the feature) and state in the report that `--features librespot` could not be compiled or run on this machine. Update the README (remove "not behind a cargo feature").

- **major** `crates/carlink-apps/src/geocode.rs`

  `PhotonGeocoder::suggest` uses `try_pass()` and returns `Unavailable("geocoder busy, one request per second")` whenever the previous request was less than 1 s ago. Photon is the default provider when no key file exists. With the 300 ms debounce, a keystroke pause of 300 to 1000 ms after an earlier query makes the LAST query (the one for the text the user actually typed) fail: `GeocoderChain::suggest` returns the error, the HTTP API answers 503 and `assets/web/app.js` shows "geocoder busy" under the search box with no suggestions. The on-screen search has the same result. Nothing retries.
  
  Fix: In `PhotonGeocoder::suggest` replace `self.pass()?` with `self.pass_waiting().await?` (wait up to ONE_OFF_WAIT for the gate; callers already cancel the in-flight future on a new keystroke, and a dropped waiter records no request). Delete the now unused `pass()` and `suggest_once` override if they become identical. In `GeocoderChain::suggest`, when a provider answers `Unavailable` and a cached answer exists for a shorter prefix of the same text and bias, return that cached answer instead of the error. Add a tokio test with `start_paused`: two `suggest` calls 400 ms apart against a counting fake both succeed and the second starts no earlier than 1 s after the first.

- **major** `crates/carlink-apps/src/navigation.rs`

  `find_fuel` with `along_route = true` does one search centred on the MIDPOINT between the car and the destination with radius `direct/2 + allowance`. `GoogleGeocoder::circle` clamps the radius to 50 km and Photon returns only the 20 results nearest the centre, so on any trip longer than about 100 km the answer contains only stations around the halfway point (for a 300 km trip: 100 to 200 km ahead) and none near the car. Results are sorted by detour, and the vehicle range is used only as the detour allowance, never to drop unreachable stations. With a low tank the assistant and the fuel list present stations the truck cannot reach and miss the ones it can.
  
  Fix: Rewrite the along-route branch: (1) compute `reach_m` = vehicle range in metres when known (`range_km` from the bus, else the fuel estimate), else `direct`; search length `span = min(direct, reach_m)`. (2) Sample centres along the straight origin-to-destination segment starting at the car: step = 2 * search radius * 0.75, search radius = min(50 km, max(allowance, 10 km)), at most 4 centres within `span` (interpolate lat/lon linearly; add a pure helper `fn route_samples(origin, dest, span_m, step_m, max) -> Vec<GeoPoint>` with unit tests). (3) Run `geo.places` for each centre sequentially, merge, de-duplicate by `place_id` or by name + location rounded to 4 decimals. (4) Keep the existing detour computation and filter, additionally drop places with `distance_m > reach_m` when the range is known, and sort by `distance_m` from the car (nearest first, as the trait doc says), not by detour. Add tests with a fake `Geocoder` that returns different stations per centre: a 300 km route with 60 km range returns only stations within 60 km, nearest first.

- **major** `crates/carlink-apps/assets/shortcut/IOS_SHORTCUT.md`

  The Shortcut guide cannot be followed to a working shortcut. It says `Authorization: Bearer <token>` and "the bearer token comes from the phone's pairing" but gives no step that obtains a token: the web page keeps its token in localStorage where the owner cannot read it, and no `POST /api/v1/pair` action is described. It also omits the spec 09 section 7.1 / 7.5 parts the owner needs: the second attempt against the reserved IP when `car.local` fails, the concrete queue actions (append a JSON line to `Shortcuts/car-queue.txt`), the "Flush Car Queue" shortcut itself, the `/healthz` wait of up to 60 s, and the Bluetooth-connect trigger.
  
  Fix: Rewrite the guide with exact action lists: (A) "Pair Car" block at the start of Send to Car: `Get File Shortcuts/car-token.txt` (error if not found: off); if it has no value: Ask for Input (Number, "Code on the car screen"), Get Contents of URL POST `http://car.local:8787/api/v1/pair` with JSON `{code, device: <Device Name>}`, Get Dictionary Value `token`, Save File to `Shortcuts/car-token.txt` (overwrite). (B) the send step with the header built from that file, the request JSON `{input, lat, lon, sent_at, source: "shortcut"}`, and on a 401 reply delete the token file and tell the owner to pair again. (C) Otherwise branch: repeat the POST against `http://<reserved-ip>:8787/...`; if that fails too, Append to Text File `Shortcuts/car-queue.txt` one JSON line `{input, sent_at}` and notify "Saved - will send when you reach the car". (D) the full "Flush Car Queue" shortcut: poll `GET /healthz` every 5 s for up to 60 s, POST each line with its original `sent_at`, clear the file only after every line got a reply with `status`, notify "Sent N destinations to car". (E) both automations (Wi-Fi join and Bluetooth connected to the Pi) created in the Shortcuts app with Ask Before Running off, marked UNCONFIRMED (U9, U12). Keep the status table.

- **minor** `crates/carlink-apps/src/navigation.rs, src/uri.rs`

  When a same-app share link is fired verbatim (spec 09 3.2), `navigate` still reports `Started` and sets `navigating = true` whenever coordinates are known. A Google Maps place link (`https://www.google.com/maps/place/...`) or a Waze link without `navigate=yes` only shows a place card that needs a tap. The wrong `navigating` flag then turns every later phone destination into `PendingConfirm`.
  
  Fix: Add `pub fn starts_guidance(app: NavApp, uri: &str) -> bool` in `uri.rs`: true for `google.navigation:` URIs, for Google URLs containing `dir_action=navigate`, and for Waze URIs whose query has `navigate=yes`. In `NavigationService::navigate` compute `delivery = if action == Navigate && !starts_guidance(app, &uri_text) { NeedsTap } else { Started }` (keep Preview as Started with navigating false). Unit-test the function and the outcome for a Google place passthrough.

- **minor** `crates/carlink-apps/src/youtube.rs`

  (a) The codec guard is registered with `Page.addScriptToEvaluateOnNewDocument` only after the first page (`--app=<home_url>`) has already loaded, and YouTube is a single-page app, so a video the passenger starts by touch from that first page plays VP9/AV1. (b) `Page.enable` is sent but no Page event is ever used; events are only drained during the next `call`, so they queue up in the browser between commands. (c) `status()` goes through `script()` -> `ensure()`, so a mere status read (done by the media guard on every interruption and by `FocusedMusic` on every Spotify play) respawns a crashed browser.
  
  Fix: (a) After registering the guard on a new session, send `Page.reload` with params `{}` once (only when the current URL is not about:blank) and wait for readyState complete. (b) Remove the `Page.enable` call; send `json!({})` instead of `Value::Null` as params wherever there are none. (c) In `read_status`, when `inner.socket` is `None` return `VideoStatus::default()` with `open` false instead of calling `ensure`; only play/search/launch may start the browser.

- **minor** `crates/carlink-apps/src/waydroid.rs, src/process.rs`

  (a) `installed()` caches the package list for the whole session; after the owner installs Waze or Maps from Play, `fire_intent` keeps answering "not installed" until the session restarts. (b) The helper's `fire` can legitimately run about 42 s (two `am start` plus two `dumpsys`, each up to 10 s, plus a 2 s pause) but the caller's LAUNCH timeout is 20 s; `kill_on_drop` then kills `sudo` while the root helper keeps running. (c) `run_capped` collects the child's whole stdout/stderr with `wait_with_output` and truncates afterwards, so the capture is not actually bounded.
  
  Fix: (a) In `ensure_installed`, on a miss clear `state.apps`, call `installed()` once more, and only then return NotFound. (b) Give the helper one overall budget: pass a deadline into `shell()` so the whole `fire` finishes within 15 s (skip the retry when less than 5 s remain), and keep LAUNCH at 20 s. (c) Read stdout and stderr through `AsyncReadExt::take(cap as u64)` in two tasks joined with `child.wait()`, discarding the rest.

- **minor** `crates/carlink-apps/src/links.rs, src/uri.rs`

  (a) `is_public` does not unwrap IPv4-mapped IPv6 addresses, so `::ffff:192.168.1.1` or `::ffff:127.0.0.1` counts as public. (b) `parse_geo` ignores the `q=` text when the head has real coordinates: `geo:37.7749,-122.4194?q=101+main+street` (search near a point) becomes a destination AT the bias point instead of the address.
  
  Fix: (a) In the V6 arm first do `if let Some(v4) = v6.to_ipv4_mapped() { return is_public(IpAddr::V4(v4)); }` and add the two addresses to the refusal test. (b) In `parse_geo`, when `q=` is present and is not a `lat,lon` pair, return `query = Some(normalise_text(q))` with `coords = None` (the head is only a search bias); add a test for that URI.

- **minor** `crates/carlink-apps/src/lib.rs, src/spotify.rs, src/router.rs, README.md`

  Smaller robustness and reporting gaps: `http_supervisor` never rebinds when the serve task ends with an error while the address is unchanged; `exchange_code` / `access_token` do a blocking fsync write and a blocking secret read on the async runtime, and a failed save of a rotated refresh token (read-only secrets or CREDENTIALS_DIRECTORY) only logs a warning although the old token is then dead; the phone-supplied `label` is truncated but control characters are not removed before it reaches toasts and recents; a `Queued` destination is announced once at failure time and never re-offered when the container becomes ready (spec 09 5.1 says it is offered when ready).
  
  Fix: (1) Have the serve task clear the `current` slot (for example send on a small mpsc or flip a watch) when `http::serve` returns, so the supervisor binds again on its next pass. (2) Wrap the two file operations in `tokio::task::spawn_blocking`; when saving the rotated token fails, publish a `ToastLevel::Warn` toast "Spotify sign-in could not be saved" and say in the README that `refresh_token_file` must be on a writable path. (3) In `build_destination` filter `!c.is_control()` from the label before `take(120)`. (4) In `spawn_container_tasks`, when the heartbeat sees readiness go from false to true, re-publish `CoreEvent::DestinationArrived` for every unexpired pending entry (add `NavigationService::reannounce_pending()`), with a unit test. (5) Add to the README REQUESTS list: IPC command for Spotify login, and `nominatim_base` (already there).

## carlink-phone (passed, minor items only, 7 findings)

- **minor** `crates/carlink-phone/src/linux/bluez.rs`

  A bluetoothd restart that completes between two device refreshes (every 5 s) is never noticed. `refresh_devices` keeps succeeding against the new daemon, so `serve` never returns `Exit::Lost`, and the agent registration and the Alias/Discoverable/Pairable setup that the old daemon held are gone. Pairing a new phone then fails silently until carlinkd restarts.
  
  Fix: In `Actor`, store the unique owner of `org.bluez` at setup (call `GetNameOwner("org.bluez")` on `org.freedesktop.DBus`). In `on_tick`, in the `DEVICES_EVERY` branch, read it again and return `Err` when it differs or the call fails, so `serve` returns `Exit::Lost` and `run` calls `setup` again. Alternatively subscribe to `NameOwnerChanged` with arg0 `org.bluez` and add it as a `select!` arm in `serve` that returns `Exit::Lost`.

- **minor** `crates/carlink-phone/src/linux/bluez.rs`

  `run` logs `BlueZ not available` at warn every 5 s forever when `setup` keeps failing, for example when `phone.adapter` names an adapter that does not exist or Bluetooth is rfkilled. That floods the log on the Pi.
  
  Fix: Keep a `last_failure: Option<String>` in `run`, as `linux/mod.rs::report_connect_failure` does: warn the first time and whenever the text changes, debug otherwise, and reset it to `None` after a successful `setup`. Add `phone.adapter` to the warn message as a hint.

- **minor** `crates/carlink-phone/src/linux/bluez.rs`

  The actor's D-Bus calls have no time limit: `set_prop`, `get_prop`, `managed_devices`, `RemoveDevice`, and `RegisterAgent` in `setup`. zbus has no reply timeout, so a wedged bluetoothd blocks the actor inside `command` or `on_tick`. `BluetoothPairing::start_pairing`, `cancel_pairing` and `forget` then never return to the shell, and a waiting passkey is never timed out.
  
  Fix: Wrap the bus call inside `set_prop`, `get_prop` and `managed_devices`, and the `RemoveDevice` call in `forget`, in `tokio::time::timeout(crate::service::COMMAND_TIMEOUT, …)`; map a timeout to `ServiceError::timeout("BlueZ did not answer")` (`None` for `get_prop`). Wrap the whole body of `setup` in a 10 s timeout in the same way.

- **minor** `crates/carlink-phone/src/service.rs`

  `run_call_audio` opens the car telephony stream before the HFP capture and playback streams. If `audio.capture` or `audio.playback` keeps failing, every 2 s retry opens and closes the car stream again, which flips the car into phone mode and interrupts media each time.
  
  Fix: Reorder `run_call_audio`: after `find_hfp_nodes`, call `audio.capture(&in_node, …)` and `audio.playback(&out_node, …)` first, and only then `speech.open(…)`. If `speech.open` fails, drop the two local channels and send `BridgeFailed`. The `stream.control.close()` calls in the two local-audio error branches then go away. Add a test with a `LocalAudio` fake whose `capture` fails, asserting `FakeSpeech.opens` stays 0.

- **minor** `crates/carlink-phone/src/linux/obex.rs`

  `download` has two gaps. `CreateSession`, `Select` and `PullAll` have no time limit; only the transfer wait is bounded, by `TRANSFER_TIMEOUT`. And when the download future is dropped (phone gone, shutdown), `RemoveSession` is never called, so the obexd session is left behind.
  
  Fix: Wrap `CreateSession` in `timeout(Duration::from_secs(30), …)`, and the `Select` and `PullAll` calls in `pull` in `timeout(COMMAND_TIMEOUT, …)`, mapping a timeout to `ServiceError::timeout`. Add a small drop guard holding `conn.clone()` and the session path that, when not disarmed, spawns a task calling `Client1.RemoveSession`; disarm it after the explicit `RemoveSession` on the normal path.

- **minor** `crates/carlink-phone/src/linux/pipewire.rs`

  Three small gaps. `unknown_states` grows without bound if the service reports ever-changing `State` strings. In `snapshot`, a transient BlueZ read failure (`connected_phone` returning `Err`) is turned into `(None, None)`; that emits `PhoneConnected { address: None }`, which makes the phone name disappear from `CallState` and blocks a bridge restart until the next poll. And the oFono backend in `linux/ofono.rs` drops calls with an unknown `State` without logging them, unlike this backend.
  
  Fix: (1) In `note_unknown_state`, insert only while `seen.len() < 16`. (2) Add a field `last_phone: std::sync::Mutex<(Option<String>, Option<String>)>` to `PipewireSession`; in `snapshot`, store the result on `Ok` and reuse the stored value on `Err`, with a debug log. (3) In `ofono.rs::snapshot`, when `RemoteState::parse` returns `None` for a present `State` string, log it once per distinct value at warn, using the same capped-set pattern.

- **minor** `crates/carlink-phone/README.md`

  Spec 4.6 says that when the iPhone opens SCO for in-band ringing, the HFP nodes appear and the bridge should carry the phone's own ringtone. The actor bridges only on `audio_wanted` (dialing, alerting, active, held) and plays the project ringtone on `media.alert_sink` while a call is incoming. That is workable, but it is a deviation the README does not state. It also depends on the WirePlumber rule that disables autoconnect on the `bluez_*` nodes; without it the in-band ring would also play on the default sink, giving a double ring.
  
  Fix: Add a bullet to the README section `Not implemented or needing hardware`: in-band ring over SCO is not bridged; the Pi plays its own ringtone on `media.alert_sink` while ringing; the WirePlumber `node.autoconnect = false` rule of spec 4.2 is required to avoid a double ring; set `phone.ringtone = false` if the truck test shows the phone's ring reaching the car anyway. No code change is needed.

## carlink-shell (failed, 7 findings)

- **major** `crates/carlink-shell/src/ui/media.rs`

  There is no way to bring the YouTube (Chromium) window back to the front once the user has left it, and no way to open YouTube without running a search. ShellCommand::Launch { app: AppId::YouTube } is never sent by the shell: the YouTube tile in tiles.rs opens Screen::Video (the controls), and draw_video only offers play, seek, previous/next, mute, volume, fullscreen and close. After pressing Home while a video plays, the audio continues but the picture can only be recovered by searching and starting a video again. That breaks the owner requirement that YouTube stays usable for a passenger.
  
  Fix: In draw_video, when self.state.video.open is true, add a clearly labelled button (for example "Show video" with IconKind::Video, Look::Primary, at least touch_px high, placed on the title line under the control row) that pushes UiAction::Send(ShellCommand::Launch { app: AppId::YouTube }). When video.open is false, show an "Open YouTube" button in the same place that sends the same command, so the window can be opened without a search. Leave both out while !gates.video_allowed (the existing early return already covers this). Add an app.rs test against the demo daemon: play a result, apply UiAction::Home, open Screen::Video, trigger the new action, and assert that app.sent contains Launch { app: AppId::YouTube } and that state.external_foreground() is true after pump. Add a README line under Behaviour.

- **minor** `crates/carlink-shell/src/ui/media.rs`

  draw_video places its keyboard with a fixed height (content.bottom() - touch_px * 4.0) instead of the shared search geometry, and puts the control row, title and field above it without checking the room. On a short screen with a large touch target (for example 800x480 with touch_px 76) the field overlaps the keyboard and the result capacity is 0, so search results can never be shown. Video and Spotify result lists also show only the first `capacity` rows with no pager.
  
  Fix: Use l.search(area).keyboard for the keyboard rectangle, where area is the content rect below the control row, as draw_music_search does. When the capacity computes to 0 while video.open, drop the title line first, then the control row (the dock already has play and mute), so at least one result row fits. Add widgets::pager with self.list_offset for video_results and music_results, as the contacts list does. Add a layout test for 800x480 with a 76 px touch target that asserts the field bottom is at or above the keyboard top and the capacity is at least 1.

- **minor** `crates/carlink-shell/src/ipc_client.rs`

  A hung (not crashed) daemon is never detected. ShellCommand::Ping is never sent, there is no read-idle timeout, and send_line awaits write_all with no timeout inside the select loop, so a daemon that stops reading also stops the shell from reading events. The UI then shows stale state with no connecting cover.
  
  Fix: In session(), add a tokio::time::interval (for example PING_INTERVAL = 5 s) as a third select arm that sends ShellCommand::Ping. Record the Instant of the last received bytes and return Err(SessionError::Io("daemon silent".into())) when nothing has arrived for 3 intervals. Wrap write_all in tokio::time::timeout (2 s) and map expiry to SessionError::Io("write timed out"). Make both durations pub consts. Add a loopback test where the server sends Hello and then stays silent, asserting the session ends with Io (use tokio::time::pause so it is fast).

- **minor** `crates/carlink-shell/src/app.rs`

  The window is resized to whatever ShellEvent::Display carries. A display of 0x0 or an absurd size (values that originate from the car's /info) goes straight into ViewportCommand::InnerSize and into full_size() and layout(), while --size is range-checked to 320..=4096. Car-derived values should not be able to produce a zero-size or giant surface.
  
  Fix: In ShellApp::full_size() and in the display-change block of ui(), accept the daemon's display only when both width_px and height_px are inside crate::args::SIZE_RANGE. Otherwise log one tracing::warn! with the reported values (first-contact logging) and keep the bench size. Add a test that injects ShellEvent::Display with DisplayInfo::new(0, 0, 30) and with 100000x100000 and asserts full_size() returns the bench size.

- **minor** `crates/carlink-shell/src/state.rs`

  On ShellInput::Disconnected the arrival banner (state.arrival) is kept. A restarted daemon does not know that destination id, so Go on the stale banner after a reconnect sends a ResolveArrival for an unknown id. Arrival is an event, not a snapshot the daemon replays.
  
  Fix: In the ShellInput::Disconnected arm of ShellState::apply, set self.arrival = None, and clear self.suggestions and self.nav_answer too. Extend the connection_flags test to assert that the arrival is gone after a disconnect.

- **minor** `crates/carlink-shell/src/search.rs`

  The module doc and spec 09 section 4.3 call for an LRU cache of 200 entries, but the cache is first-in first-out: cached() does not refresh recency, so a prefix the user keeps returning to is evicted in insertion order.
  
  Fix: In set_text(), when the new text is found in the cache, move that entry to the end of self.cache (remove and push) before copying its rows. Change cached() to return the index so this needs no second scan. Add a test: fill the cache to CACHE_CAP, touch the oldest entry through set_text, insert one more answer, and assert the touched entry is still cached while the second-oldest was evicted.

- **minor** `crates/carlink-shell/README.md`

  The Configuration section lists shell.arrival_banner_s as a key the shell reads, but nothing in the crate reads it: the banner time comes from timeout_s in ShellEvent::Arrival.
  
  Fix: Change that README line to say the key is read by carlinkd, which sends it as timeout_s in ShellEvent::Arrival, and that the shell uses the value from the event.

## carlink-media (failed, 10 findings)

- **major** `crates/carlink-media/src/video.rs`

  `run_loop` decides whether to re-encode the stored picture on an idle screen with lifetime counters (`submitted`, `emitted`, `newest_real`; condition `emitted < newest_real`). The counters drift permanently whenever an encode call yields no `Frame`.
  
  (a) OpenH264 is built with frame skipping on (openh264 0.9.10 `EncoderConfig` default `enable_skip_frame: true`; `openh264_backend.rs` returns `Ok` with no output for a skipped frame). Every skip leaves `emitted` one further behind for the rest of the session.
  (b) `FfmpegEncoder::set_bitrate` flushes the last access unit into a local `discard` vec, so `emitted` falls behind by one per bitrate change.
  
  With a deficit of s, every transition to a static screen encodes and sends s duplicate frames at full frame rate before the loop goes idle. s only grows during a drive: after 300 skipped frames, each touch is followed by 10 s of needless encoding and transmission. This defeats the "static screen costs nothing" property and the power budget of spec 05 section 2.
  
  Separately, captured frames are stamped from the capture source's epoch (`WaylandCapture::epoch`, `TestPattern::started`) while duplicates are stamped from `run_loop`'s `epoch`. `pts_us` can therefore go backwards between a captured frame and the duplicate that follows it.
  
  Fix: 1. Delete `submitted`, `emitted` and `newest_real`. Add `let mut unshown: Option<u64> = None;`, the pts of the newest captured picture not yet seen in encoder output.
  2. Stamp every picture from the loop clock. In the capture callback compute `let pts = micros_since(epoch);` and pass it to `encode_one` (add a `pts_us` parameter and use it in `i420.as_frame(pts)` instead of `frame.pts_us`). After a successful encode of a captured frame set `unshown = Some(pts)`.
  3. After each encode call (captured or duplicate), scan `units`: if any `EncodedVideo::Frame { pts_us, .. }` has `pts_us >= unshown.unwrap()`, set `unshown = None`.
  4. Replace `emitted < newest_real` with `unshown.is_some()` in both places (the `capture_timeout` argument and the idle re-encode condition).
  5. Add a unit test with a fake encoder that returns no output for every 3rd call. Run 30 captured frames, then let the screen go idle, and assert that at most 2 further encode calls happen. Add a second test where the fake drops one frame once (as `set_bitrate` does) and assert the same bound.
  6. Keep the existing test `a_lagging_encoder_is_flushed_within_three_frame_intervals` passing.

- **minor** `crates/carlink-media/src/encoder/openh264_backend.rs`

  Rate-control frame skipping is left at the crate default (on). A skipped UI frame is not shown until the idle flush re-encodes it one frame interval later, and spec 03 section 8.4 says the USB link is not the constraint, so skipping buys nothing here.
  
  Fix: Add `.skip_frames(false)` to the `EncoderConfig` chain in `build()`. Keep the `annexb.is_empty()` early return as a safety net.

- **minor** `crates/carlink-media/src/video.rs`

  In `run_loop`, the `out.capacity() == 0` branch calls `keys.request()` although nothing was dropped: capture was only held, so the decoder's reference chain is intact. With the ffmpeg back end each such request costs a process restart (a stall of some hundred ms) plus a large IDR, exactly when the session is already behind.
  
  Fix: Remove `keys.request()` from the `out.capacity() == 0` branch. `Delivery::drop_unit` already requests an IDR when a unit is really dropped. Update the test `a_full_session_queue_holds_capture_until_it_drains` if it asserts an IDR after the hold.

- **minor** `crates/carlink-media/src/video.rs`

  On `WorkerCommand::Resume` the loop only calls `keys.request()`. With the ffmpeg back end `keyframe_available()` can be false for up to 1 s after a restart, so predicted frames are sent before the IDR. That contradicts the `WorkerCommand::Resume` doc ("starting with an IDR") and spec 03 section 8.5 (force a keyframe after regaining the screen).
  
  Fix: In the `Ok(WorkerCommand::Resume)` arm also set `delivery.awaiting_idr = true;` so `deliver` discards predicted frames until the keyframe goes out. Extend `resume_on_an_idle_screen_starts_with_an_idr` with a fake encoder whose `keyframe_available()` is false for the first calls, and assert that no non-key frame reaches the channel before the keyframe.

- **minor** `crates/carlink-media/src/video.rs`

  `video_thread` logs "odd display size rounded down to even for the encoder" whenever the encoder size differs from the display size. That also fires when `carplay.video.force_width`/`force_height` are set, where the message is wrong.
  
  Fix: Log the rounding warning only when `settings.width != (source_w & !1) || settings.height != (source_h & !1)` is false and the unrounded value was odd, where `source_w`/`source_h` are `force_width.unwrap_or(display.width_px)` and the height equivalent. When a forced size is in use, log an `info!` "forced stream size" with both sizes instead.

- **minor** `crates/carlink-media/src/video.rs`

  A capture smaller than the encoder size is dropped forever (`fit_frame` returns `None`), so the car shows nothing, with only a warning every 10 s. This happens if labwc refuses the custom mode on the headless output, which spec 05 section 4.2 marks as only REPORTED.
  
  Fix: Instead of dropping, convert the smaller capture into the top-left of the `I420Buffer` sized to the encoder and fill the rest with black (Y=16, U=V=128). Keep the 10 s warning. Add a unit test that a 2x2 capture into a 4x4 encoder size yields a 4x4 picture with black padding.

- **minor** `crates/carlink-media/src/audio.rs`

  In the `playback` task, `stdin.write_all(&bytes).await` sits inside a `select!` arm body. If `pw-cat` stays alive but stops reading (target node missing or unlinked), the write never completes, so the task no longer polls `rx.recv()` or `child.wait()`. The producer's `send().await` then blocks forever, and after the producer drops its sender the task and the `pw-cat` child leak.
  
  Fix: Wrap the write in `tokio::time::timeout(Duration::from_secs(2), stdin.write_all(&bytes))`. On timeout log `warn!(node, "pw-cat is not taking audio; closing the stream")` and `break`; kill_on_drop then reaps the child and the caller sees a closed sender.

- **minor** `crates/carlink-media/src/encoder/external.rs`

  `ffmpeg_args` always passes `sliced-threads=0:slices=1`. With `media.encoder_threads > 1`, x264 then uses frame threading, which delays output by threads-1 frames. That contradicts the config doc ("1 gives one slice per frame", implying more threads means slice threads) and spec 05 section 3.4.
  
  Fix: When `s.threads > 1`, emit `sliced-threads=1` and omit `slices=1` (zero-delay slice threading). When `s.threads == 1`, keep `sliced-threads=0:slices=1`. Add a test for both argument sets.

- **minor** `crates/carlink-media/src/encoder/external.rs`

  Every forced IDR (car `forceKeyFrame`, resume, any dropped frame) restarts ffmpeg synchronously: up to 500 ms flush wait plus process start, rate-limited to one per second. Spec 03 section 8.5 asks for the IDR "at once". The behaviour is documented in the README but could not be measured here (no ffmpeg on the dev machine).
  
  Fix: Optional for this pass. Keep one standby ffmpeg process spawned ahead of time with the same args. On a forced IDR, swap it in (its first frame is an IDR), then flush and reap the old process and spawn the next standby after the swap. If not done now, keep it listed in the README under "Needs testing" with the measured restart cost as the acceptance criterion.

- **minor** `crates/carlink-media/src/resample.rs`

  `Resampler::process` documents that a block in the wrong format "yields silence in the output format" but returns `PcmChunk::silence(self.to, 0)`, an empty chunk. The audio timeline shrinks instead of being filled.
  
  Fix: Return silence of the same duration: compute `frames = input.samples.len() / input.format.channels.max(1) as usize * self.to.sample_rate as usize / input.format.sample_rate.max(1) as usize` and return `PcmChunk::silence(self.to, frames * self.to.channels as usize)`. Check which unit the second argument of `PcmChunk::silence` takes in carlink-core. Update the test `wrong_format_yields_silence_in_output_format` to assert the length.
