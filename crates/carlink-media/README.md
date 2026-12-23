# carlink-media

Screen capture, I420 conversion, H.264 encoding, uinput touch and buttons, PipeWire audio
streams and PCM resampling for carlink. Contract: `docs/ARCHITECTURE.md` section 5.4.

## Modules

| Module | Contents | Platform |
|---|---|---|
| `video` | `run_video`: a `Supervisor` owns one pipeline worker thread (capture, convert, encode) and restarts it with backoff (1, 2, 5, 10 s; backoff resets after a run of 30 s), replaying the session's bitrate and pause state to the new worker. Sends with `try_send`; a drop discards predicted frames until the next IDR | all |
| `pacing` | `FramePacer` (fixed grid, no bursts after a stall), `KeyframeSchedule` (`request`, `wants_key`, `advance`; periodic count follows encoded frames only), `VideoControl`, `WorkerCommand` | all |
| `convert` | `I420Buffer` (reused), `to_i420(frame, flip, out)`, `xrgb_to_i420`, `remix` (mono/stereo). BT.709 limited range. Y-inverted packed RGB is read bottom-up; planar input with a flip is refused | all |
| `avc` | Annex-B NAL splitting, SPS/PPS extraction, length-prefixed conversion (AUD dropped), `avc_decoder_config` (avcC) | all |
| `encoder` | `H264Encoder` trait (with `keyframe_available`), `EncoderSettings::for_display` (odd sizes rounded down to even), `ParameterSetTracker`. Back ends: `external` (ffmpeg child, always compiled), `openh264_backend` (feature) | all |
| `capture` | `FrameSource` trait (`next_frame` hands over a borrowed frame and a y-invert flag), `OutputMode`, `make_source`, `TestPattern` (bench) | all |
| `capture::wayland` | ext-image-copy-capture or wlr-screencopy into one memfd `wl_shm` buffer. A capture request stays in flight across `next_frame` calls until the compositor answers. Sets the output mode through wlr-output-management. Output chosen by name `HEADLESS-1` (first output otherwise, also when outputs have no name) | Linux |
| `input` | `run_input` / `input_loop` (retries the device every 5 s, drops it after a failed write), `TouchMapper` (type B slots, coordinates scaled to 0..32767), `button_key`, `knob_events`. Button, Knob and Voice events are forwarded to the daemon; Touch is injected only. Media and call keys are forwarded only | mapping: all; device: Linux |
| `uinput_abi` | uinput ioctl numbers and structs, platform neutral and unit tested for the kernel ABI sizes | all |
| `uinput` | the uinput device: multi-touch, `BTN_TOUCH`, cursor keys and Home/Back/Enter | Linux |
| `audio` | `AudioGraph::start` (validates names, creates nodes once, then keeps them alive in a background task), `plan_links` (monitor preference, mono fan-out, channel pairing), `pw_cat_args` (`--raw`), `LocalAudio` through `pw-cat`/`pw-link`, `SilenceGate` | all (needs PipeWire tools at run time) |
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
(feature only, else `NoEncoder`), `external` (ffmpeg child, `ffmpeg` on `PATH`).

## Configuration used (`[media]` and `[carplay.video]`)

- `capture`: `auto` (ext-image-copy-capture, else wlr-screencopy), `ext_image_copy_capture`,
  `wlr_screencopy`, `test_pattern`.
- `wayland_display`, `xdg_runtime_dir`: where the headless compositor listens.
- `encoder`, `encoder_core` (pinned CPU), `encoder_threads` (ffmpeg only; the OpenH264
  back end always runs one slice, so this value is ignored there).
- `touch_device_name`, `touch_max_contacts`.
- `pw_cat_path`, `pw_link_path`, `pw_cli_path`, sink and source names, `audio_block_ms`
  (clamped to 5..=100), `silence_gate_ms`.
- `[carplay.video]`: `force_width/height`, `max_fps` (capped by the display), `bitrate_kbps`,
  `keyframe_interval` (0 = only on request).

## Behaviour notes

- **Output size.** At connect the output `HEADLESS-1` (or the first output) is switched to the
  requested mode with wlr-output-management when its current mode differs. The configuration
  is retried once if the compositor cancels it. A failure is logged with both sizes.
- **Size mismatch.** A capture larger than the encoder size is cropped to the top-left region
  of the picture (for a y-inverted frame that is the last rows in memory). A smaller one is
  not encoded; a warning naming both sizes is repeated every 10 s.
- **Odd display sizes** are rounded down to even for the encoder (logged once).
- **Keyframe discipline.** A keyframe request survives until a frame is actually encoded. On an
  idle screen a pending request is served by re-encoding the last captured picture as an IDR.
  If the session queue is full, capture is held until it drains.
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
  and output is flushed per packet. Preset is `superfast` (hard-coded). Its stderr is logged
  (first 50 lines, target `ffmpeg`). A forced IDR restarts the process, rate-limited to one
  restart per second after the first frame. Output lags the input by one frame; access unit
  delimiters mark the boundary, and the lag is flushed on an idle screen.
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
  Capture uses a bounded channel, so a slow consumer drops blocks and counts them.
- The resampler has 16 input frames of look-ahead (about 0.33 ms at 48 kHz).

## Tests

`cargo test -p carlink-media` runs 107 tests, 1 ignored (`convert_timing_1920x720`, a timing
probe to run on the Pi in release mode). With `--features openh264` it runs 109 plus the same
ignored probe. Two video tests measure wall-clock latency (IDR within 50 ms, lagging encoder
flushed within three frame intervals) and can fail on a heavily loaded machine. They cover conversion (including y-inverted input), AVC framing, pacing and the
request state machine, resampling, the ffmpeg access-unit splitter and its rate limit, touch
mapping, the input loop's failure handling, the knob tables, the pw-cat/pw-cli argument builders
and link planning, the uinput ABI sizes and ioctl numbers, the video supervisor's backoff, the
drop/IDR rules and the mismatch log. The video pipeline test runs without ffmpeg.

Cross check: `cargo check -p carlink-media --target aarch64-unknown-linux-gnu` and clippy for
that target (all targets, including tests) pass with no warnings.

## Needs testing in the truck or on the Pi

1. **Wayland capture**: never run against a real labwc. Confirm that `HEADLESS-1` is the output
   name, that wlr-output-management accepts the custom mode, the global names, the
   `buffer`/`buffer_done` order, `copy_with_damage` timing on a static screen, that a request
   left in flight over many polls is answered on the next screen change, the shm formats the
   ext session advertises (logged at connect), and whether V3D can read the shm buffer at
   1920x720@30 (cost unknown).
2. **uinput**: needs `/dev/uinput` access. Confirm the touch range maps to the output in
   labwc (`<touch deviceName=... mapToOutput=HEADLESS-1/>`), and check the key codes and
   `BTN_TOUCH` against the car's taps within 3 mm. Confirm knob direction (clockwise = Down).
3. **ffmpeg path**: install `ffmpeg` on the Pi (not present on the development machine, so the
   external encoder was not run end to end). Check that x264 with `aud=1` gives one access unit
   per frame, that `superfast` keeps up at 1920x720@30, and measure the cost of a forced IDR
   restart.
4. **OpenH264** (feature): built and tested on the development machine. Measure encode time at
   1920x720 on one A76 core, and run the timing probe in release mode.
5. **PipeWire**: check `pw-cat --raw --properties '{ stream.capture.sink = true }'` against the
   sink monitors, `--latency` given as a frame count, and the `pw-cli create-node` property set.
   Port names used by `plan_links` (`monitor_FL`, `playback_FL`, `capture_MONO`, `input_FL`) must
   match what `pw-link -o` / `-i` report on the Pi. Confirm that `priority.session=2000` really
   makes WirePlumber pick the media sink as the default (`wpctl status`).
6. **Resampler CPU** at 48 kHz to 24 kHz and 16 kHz on the Pi, and the BT.709 output against
   the car's expectations (limited range and colour matrix are unconfirmed in spec 03 section 8.4).
7. **Frame pacing** at the car's real frame rate and the drop/IDR behaviour under a slow session.

## Known gaps

- The x264 preset (`superfast`) and the output name (`HEADLESS-1`) are constants here. They
  need configuration keys in `carlink-core` (see REQUESTS in the task report).
- `media.ffmpeg_path` does not exist in `carlink-core`, so the ffmpeg binary is looked up as
  `ffmpeg` on `PATH`.
- The shell's ringtone and nav sinks exist, but nothing in this crate plays into them.
- Media and call keys are forwarded to the daemon only; no key is injected for them.
