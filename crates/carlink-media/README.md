# carlink-media

Screen capture, I420 conversion, H.264 encoding, uinput touch and buttons, PipeWire audio
streams and PCM resampling for carlink. Contract: `docs/ARCHITECTURE.md` section 5.4.

## Modules

| Module | Contents | Platform |
|---|---|---|
| `video` | `run_video`: a `Supervisor` owns one pipeline worker of two threads (capture; convert and encode, which takes the newest picture) and restarts it with backoff (1, 2, 5, 10 s; backoff resets after a run of 30 s), replaying the session's bitrate and pause state to the new worker. Sends with `try_send`; a drop discards predicted frames until the next IDR | all |
| `pacing` | `FramePacer` (fixed grid, no bursts after a stall), `KeyframeSchedule` (`request`, `wants_key`, `advance`; periodic count follows encoded frames only), `VideoControl`, `WorkerCommand` | all |
| `convert` | `I420Buffer` (reused), `to_i420(frame, flip, out)`, `to_i420_padded` (smaller frame, black border), `xrgb_to_i420`, `remix` (mono/stereo). BT.709 limited range. Y-inverted packed RGB is read bottom-up; planar input with a flip is refused | all |
| `avc` | Annex-B NAL splitting, SPS/PPS extraction, length-prefixed conversion (AUD dropped), `avc_decoder_config` (avcC) | all |
| `encoder` | `H264Encoder` trait (with `keyframe_available`), `EncoderSettings::for_display` (odd sizes rounded down to even), `ParameterSetTracker`. Back ends: `external` (ffmpeg child, always compiled), `openh264_backend` (feature) | all |
| `capture` | `FrameSource` trait (`next_frame` hands over a borrowed frame and a y-invert flag), `OutputMode`, `make_source`, `TestPattern` (bench) | all |
| `capture::wayland` | ext-image-copy-capture or wlr-screencopy into one memfd `wl_shm` buffer. A capture request stays in flight across `next_frame` calls until the compositor answers. Sets the output mode through wlr-output-management. Captures `media.output_name` (the first output otherwise, also when outputs have no name) | Linux |
| `input` | `run_input` / `input_loop` (retries the device every 5 s, drops it after a failed write), `TouchMapper` (type B slots, coordinates scaled to 0..32767), `button_key`, `knob_events`. Button, Knob and Voice events are forwarded to the daemon; Touch is injected only. Media and call keys are forwarded only | mapping: all; device: Linux |
| `uinput_abi` | uinput ioctl numbers and structs, platform neutral and unit tested for the kernel ABI sizes | all |
| `uinput` | the uinput device: multi-touch, `BTN_TOUCH`, cursor keys and Home/Back/Enter | Linux |
| `audio` | `AudioGraph::start` (validates names, creates nodes once, then keeps them alive in a background task), `plan_links` (monitor preference, mono fan-out, channel pairing), `pw_cat_args` (`--raw`), `LocalAudio` through `pw-cat`/`pw-cli` (`find_nodes_by_property` reads `pw-cli info all`), `link` through `pw-link`, `SilenceGate` | all (needs PipeWire tools at run time) |
| `resample` | `Resampler`: 32-tap Blackman-windowed sinc, 256 phases, streaming (chunking does not change output), anti-alias when decimating | all |
| `error` | `MediaError`, including `Timeout` (mapped to `ServiceError::timeout`) | all |

Unsafe code is limited to `capture::wayland` (memfd, mmap, poll), `uinput` (ioctl) and the
CPU pin in `video`. Each block has a SAFETY comment.

## Usage

```rust
let cfg = std::sync::Arc::new(carlink_core::Config::load_or_default(path)?);
let (req_tx, req_rx) = tokio::sync::mpsc::channel(16);     // VideoRequest from the session
let (frame_tx, frame_rx) = tokio::sync::mpsc::channel(4);  // EncodedVideo to the session
tokio::spawn(carlink_media::run_video(cfg.clone(), req_rx, frame_tx, shutdown.listener()));

let (display_tx, display_rx) = tokio::sync::watch::channel(None);   // DisplayInfo once known
let (input_tx, input_rx) = tokio::sync::mpsc::channel(64);          // InputEvent from the car
let (pass_tx, pass_rx) = tokio::sync::mpsc::channel(16);            // Button/Knob/Voice out (never Touch)
tokio::spawn(carlink_media::run_input(cfg.clone(), display_rx, input_rx, pass_tx, shutdown.listener()));

let audio = carlink_media::AudioGraph::start(cfg.clone(), shutdown.listener()).await?;
let pcm = audio.capture("carlink_media", AudioFormat::MEDIA).await?; // or playback(...)
```

Encoder choice (`media.encoder`): `auto` (OpenH264 if compiled in, else ffmpeg), `openh264`
(feature only, else `NoEncoder`), `external` (ffmpeg child, `media.ffmpeg_path`).

## Configuration used (`[media]` and `[carplay.video]`)

- `capture`: `auto` (ext-image-copy-capture, else wlr-screencopy), `ext_image_copy_capture`,
  `wlr_screencopy`, `test_pattern`.
- `wayland_display`, `xdg_runtime_dir`: where the headless compositor listens.
- `output_name`: the compositor output that is resized and captured.
- `encoder`, `encoder_core` (pinned CPU, none by default; the ffmpeg child inherits the pin), `ffmpeg_path`,
  `x264_preset`.
- `encoder_threads` (ffmpeg only; OpenH264 always runs one thread). Every picture is one slice
  whatever the value, as ARCHITECTURE section 5.4 requires, so more threads are x264 frame
  threads and each one holds back one more picture. Keep 1.
- `encoder_max_qp` (OpenH264 only): the coarsest quantiser, 26 to 51. As no picture is skipped, this and
  not the bitrate bounds the size of a picture that moves a lot. 42 is chosen, not measured: try it on the Pi with
  the ignored test `encoder_tools`.
- `touch_device_name`, `touch_max_contacts`.
- `pw_cat_path`, `pw_link_path`, `pw_cli_path`, sink and source names, `audio_block_ms`
  (clamped to 5..=100), `silence_gate_ms`.
- `[carplay.video]`: `force_width/height`, `max_fps` (capped by the display), `bitrate_kbps`
  (for 1280x720; a larger picture gets more by its size, up to 5.5 Mbit/s, as for 1920x886),
  `keyframe_interval` (0 = only on request).

## Behaviour notes

- **Output size.** At connect the output `media.output_name` (or the first output) is switched to the
  requested mode with wlr-output-management when its current mode differs. The configuration
  is retried once if the compositor cancels it. A failure is logged with both sizes. Other
  outputs are named in the request unchanged, because the protocol forbids leaving one out.
- **Size mismatch.** A capture larger than the encoder size is cropped to the top-left region
  of the picture (for a y-inverted frame that is the last rows in memory). A smaller one is
  shown in the top-left corner with a black border; a warning naming both sizes is repeated
  every 10 s.
- **Odd stream sizes** are rounded down to even for the encoder (a warning). A size forced by
  `[carplay.video]` is logged as such.
- **Time stamps.** Captured and repeated pictures are stamped from one clock, so `pts_us` never
  goes backwards within a worker.
- **Keyframe discipline.** A keyframe request survives until a frame is actually encoded. On an
  idle screen a pending request is served by re-encoding the last captured picture as an IDR.
  If the session queue is full, capture is held until it drains; that alone costs no IDR.
  After a `Resume` nothing is sent before the IDR, even when the encoder cannot make one yet.
- **Idle screen.** The last picture is repeated only until the encoder has put out the newest
  captured picture (or the requested IDR). Pictures an encoder swallows leave no lasting debt,
  so a static screen costs nothing.
- **Capture wait.** Chosen per iteration: zero while an IDR is pending and a picture is stored
  (the IDR is made at once, from a new frame if one is ready); one frame interval while the
  encoder still holds the newest frame (ffmpeg back end), after which a duplicate pushes it
  out; 20 ms otherwise, which is also how often commands from the car are polled. The frame
  pacer still spaces encoder calls one interval apart, so with ffmpeg an isolated screen
  update leaves up to two frame intervals after it was captured.
- **Capture requests.** A request the compositor has not answered within the wait stays in
  flight and is resumed by the next call; it is destroyed only after `ready`, `failed`, a
  buffer constraint change or at shutdown. A timeout on a static screen is not a failure;
  only `failed` events are counted (a warning every 100 in a row). The first capture into a
  new buffer asks for the whole picture (`copy` for wlr, full `damage_buffer` for ext).
- **Protocol tolerance.** `copy_with_damage` is used only when `zwlr_screencopy_manager_v1` is
  version 2 or later (version 1 uses `copy`, and a warning says every capture then copies the
  whole screen). Outputs are recorded when bound, so a compositor whose `wl_output` has no
  `name` event still works (first output). The ext session uses the first advertised shm format
  among XRGB8888, ARGB8888, XBGR8888 and ABGR8888; if there is none, capture fails at connect
  with the advertised list in the error.
- **Drops.** A full session queue drops the frame and discards every predicted frame until an
  IDR arrives. A dropped SPS/PPS `Config` is replayed in front of the next IDR.
- **Supervision.** A panicking or failing worker is restarted by the supervisor with the backoff
  above; the session sees a gap, not a dead pipeline. The new worker gets the last `SetBitrate`
  and a `Pause` again if the car holds the screen; a `Start` or `Stop` clears both.
- **ffmpeg back end.** Input is opened with `-fflags nobuffer -probesize 32 -analyzeduration 0`
  and output is flushed per packet. Its stderr is logged (first 50 lines, target `ffmpeg`).
  ffmpeg cannot be asked for an IDR, so a forced IDR moves the stream to a standby process that
  was started ahead of time; the next standby starts once the IDR is out. Two changes are at
  least one second apart. The price is a second, idle ffmpeg process in memory. The picture the
  old process still holds is discarded (the IDR is as new or newer). A bitrate change starts a
  new process and waits for it. Output lags the input by one frame; access unit delimiters mark
  the boundary, and the lag is flushed on an idle screen. Pictures are written by a thread per
  process: an ffmpeg that takes no whole picture for 5 s, or holds more than 120 pictures, is an
  error, and the supervisor starts a new one.
- **OpenH264 back end.** Frame skipping is off, so every picture comes out. OpenH264 prints a
  warning at start that the bitrate is then only a target: a busy screen can exceed it.
- **Input.** Touch reports are dropped until a display is known. A display size change or
  stream end lifts every held contact. Knob rotation is one cursor key press per detent;
  a tilt beyond 64 counts is one cursor key. Media and call keys are not injected.
- **Input passthrough.** Only Button, Knob and Voice events are forwarded to the daemon, with
  `try_send`; Touch is never forwarded, so a drag cannot fill the channel. The channel is
  expected to be 16 deep (ARCHITECTURE section 6). A full channel loses the event with a
  `warn!` that names its kind; a closed channel is warned about once and injection goes on.
- **Audio.** The media sink is created with `priority.session=2000` (and `priority.driver`), so
  that WirePlumber prefers it as the default sink. No `default.audio.sink` metadata is
  written. Each `pw-cat` runs under a 3 s timeout; a child that exits is reported, and a
  format mismatch is warned about once. Links are idempotent ("File exists" counts as success).
  A playback `pw-cat` that takes no data for 2 s is killed and the sender closes, so a producer
  never blocks for good. Capture uses a bounded channel, so a slow consumer drops blocks and counts them.
- A block in the wrong format becomes silence of the same length in the resampler, which has
  16 input frames of look-ahead (about 0.33 ms at 48 kHz).

## Tests

`cargo test -p carlink-media` runs 127 tests, 2 ignored; with `--features openh264` 130. The
ignored ones are run with `cargo test --release -p carlink-media -- --ignored --nocapture`:
`convert_timing_1920x720` (a timing probe) and
`real_ffmpeg_makes_single_slice_pictures_and_quick_idrs`, which drives the real ffmpeg on `PATH`
at 1920x720@30 and checks one slice per picture, picture order, IDRs only on request, and prints
how long a forced IDR takes. On the development PC (ffmpeg 7.1.1) that was 97 to 144 ms including
the one-frame lag. One video test measures wall-clock latency (IDR within 50 ms) and can fail on a heavily
loaded machine.
They cover conversion (including y-inverted input), AVC framing, pacing and the
request state machine, resampling, the ffmpeg access-unit splitter and its rate limit, touch
mapping, the input loop's failure handling, the knob tables, the pw-cat/pw-cli argument builders
and link planning, the uinput ABI sizes and ioctl numbers, the video supervisor's backoff, the
drop/IDR rules, the idle-screen rules, the standby process (on in-memory processes), the
PipeWire property parser, the playback and ffmpeg stall limits and the mismatch log. The video pipeline test runs without ffmpeg.

Cross check: `cargo check -p carlink-media --target aarch64-unknown-linux-gnu` and clippy for
that target (all targets, including tests) pass with no warnings. The Linux-only code has never
been linked or run: that needs a Linux machine.

## Needs testing in the truck or on the Pi

1. **Wayland capture**: never run against a real labwc. Confirm that `HEADLESS-1`
   (the default of `media.output_name`) is the output name, that wlr-output-management accepts the custom mode, the global names, the
   `buffer`/`buffer_done` order, `copy_with_damage` timing on a static screen, that a request
   left in flight over many polls is answered on the next screen change, the shm formats the
   ext session advertises (logged at connect), and whether V3D can read the shm buffer at
   1920x720@30 (cost unknown).
2. **uinput**: needs `/dev/uinput` access. Confirm the touch range maps to the output in
   labwc (`<touch deviceName=... mapToOutput=HEADLESS-1/>`), and check the key codes and
   `BTN_TOUCH` against the car's taps within 3 mm. Confirm knob direction (clockwise = Down).
3. **ffmpeg path**: install `ffmpeg` on the Pi and run the ignored ffmpeg test there. Check that
   `superfast` keeps up at 1920x720@30 on the pinned core next to the conversion, how long a
   forced IDR takes (the start of the next standby shares that core), and what the standby
   process costs in memory.
4. **OpenH264** (feature): built and tested on the development machine. Measure encode time at
   1920x720 on one A76 core, and run the timing probe in release mode.
5. **PipeWire**: check that `pw-cli info all` prints the format `parse_nodes_by_property` expects
   (written from the known `pw-cli` output, not captured on the Pi) and that the HFP nodes carry
   `api.bluez5.address`; check `pw-cat --raw --properties '{ stream.capture.sink = true }'` against the
   sink monitors, `--latency` given as a frame count, and the `pw-cli create-node` property set.
   Port names used by `plan_links` (`monitor_FL`, `playback_FL`, `capture_MONO`, `input_FL`) must
   match what `pw-link -o` / `-i` report on the Pi. Confirm that `priority.session=2000` really
   makes WirePlumber pick the media sink as the default (`wpctl status`).
6. **Resampler CPU** at 48 kHz to 24 kHz and 16 kHz on the Pi, and the BT.709 output against
   the car's expectations (limited range and colour matrix are unconfirmed in spec 03 section 8.4).
7. **Frame pacing** at the car's real frame rate and the drop/IDR behaviour under a slow session.

## Known gaps

- Bitrate changes with the ffmpeg back end wait for a cold process start.
- A compositor that stays connected but stops answering during `connect` or a mode change blocks
  the video thread. A new `Start` from the car gets a new worker; the blocked thread stays behind,
  but does not hold up the daemon's shutdown.
- By design: the daemon plays ringtone and navigation prompts into the alert and nav sinks, and
  acts on media and call keys. This crate only creates the sinks and forwards the keys.
