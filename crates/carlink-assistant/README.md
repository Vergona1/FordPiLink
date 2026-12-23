# carlink-assistant

The in-car voice assistant. A steering-wheel long press (CarPlay `requestSiri`, mapped to
`VoiceTrigger` by the CarPlay layer) opens a session: car microphone audio is transcribed, a
Responses model with function tools answers, and the reply is spoken through the car speakers.

## Pipeline

```
VoiceTrigger::Activate
  -> SpeechAudio::open(Assistant)            car mic/speaker (MainAudio speechRecognition)
  -> transcription WebSocket (gpt-live-transcribe), mic resampled to assistant.sample_rate
  -> EnergyVad end of speech / release >= 600 ms -> input_audio_buffer.commit
  -> Responses API (gpt-6-luna, SSE, function tools + hosted web_search)
       function_call -> ToolBridge (rmcp client, in-process) -> CarTools (rmcp server)
       -> core service traits -> JSON result -> function_call_output -> next round
  -> sentences -> Realtime TTS WebSocket (or /v1/audio/speech) -> PCM -> car speakers
  -> barge-in on Activate (flush playout), idle close, MediaInterrupted(false)
```

## Modules

| Module | Contents |
|---|---|
| `lib` | `Assistant::new/with_host_policy/run`, `AssistantDeps`, `AssistantError` (with `spoken()`), `key_status` |
| `session` | `Runtime` (per-session state machine), `SessionEnd`, `SentenceSplitter`, history trimming |
| `openai` | `HostPolicy`, `OpenAi` client, `SseParser`, `TranscriptionSession`, `TtsSession`, `Liveness` (WebSocket keep-alive) |
| `tools` | `definitions()` / `definitions_for(cfg)` (36 tools + hosted web search), `CarTools`, `McpServer` (rmcp `ServerHandler`) |
| `bridge` | `ToolBridge`: in-process rmcp client, OpenAI function list, timeouts, truncation |
| `schema` | JSON Schema subset validator for tool arguments |
| `vad` | `EnergyVad` (adaptive noise floor, min speech, end silence, steady-noise end) |
| `audio` | streaming linear resampler, earcon tones, base64 PCM helpers, RMS |
| `prompt` | instruction template fill-in and compact vehicle JSON (fix age, stale fail-closed) |

Key public types: `Assistant`, `AssistantDeps`, `session::Runtime::{new, with_client}`,
`openai::{OpenAi, HostPolicy, ResponsesRequest, ResponsesOutput, FunctionCall}`,
`tools::{CarTools, ToolDeps, McpServer, definitions}`, `bridge::ToolBridge`.

## Usage (daemon)

```rust
let assistant = carlink_assistant::Assistant::new(cfg.clone(), AssistantDeps { speech, navigator, music, video, telephony, launcher, vehicle, events });
tokio::spawn(assistant.run(voice_triggers_rx, shutdown));
```

The daemon must install the rustls crypto provider once at start-up
(`rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider())`), because
`reqwest` and the WebSocket client are built with `rustls-no-provider`.

## Configuration (`[assistant]` in carlink.toml)

- `api_key_file`: file holding the OpenAI key (systemd credential name or `secrets_dir`). Never
  logged; `key_status` shows only `configured (...last four)`.
- `allowed_hosts`: the key is only sent to these hosts, over TLS (`HostPolicy`). Default
  `api.openai.com`.
- `sample_rate` (24000 or 16000): internal PCM rate to OpenAI.
- `transcription.{model,url,languages,keywords,prompt,chunk_ms,final_timeout_ms}`
- `responses.{model,url,reasoning_effort,max_output_tokens,web_search,web_search_tool_type,
  parallel_tool_calls,max_tool_rounds,stream,store,history_turns,timeout_ms,instructions}`
- `tts.{mode,voice,instructions,realtime_model,realtime_url,speech_model,speech_url,incremental}`
- `vad.*`, `max_followups`, `idle_close_s`, `no_speech_timeout_ms`, `max_listen_ms`,
  `think_timeout_ms`, `max_session_s`, `earcons`.
- `tools.{disabled,timeouts_ms,confirm_calls,max_result_bytes,default_timeout_ms}`.
- `safety.allow_video_in_motion` / `allow_keyboard_in_motion` (default true) gate video tools.

## Facts confirmed on the live OpenAI docs (2026-12-23)

- `gpt-live-transcribe`: model page exists; Realtime route is supported.
  https://developers.openai.com/api/docs/models/gpt-live-transcribe
- Transcription WebSocket: `wss://api.openai.com/v1/realtime?intent=transcription` (no `model`
  query parameter), `session.update` with `session.type = "transcription"`,
  `audio.input.format` `audio/pcm` at 24000, `transcription.model = gpt-live-transcribe`,
  `turn_detection = null`. Audio: `input_audio_buffer.append` (base64 PCM16 mono little-endian),
  `input_audio_buffer.commit`. Events: `conversation.item.input_audio_transcription.delta` /
  `.completed` (field `transcript`) / `.failed`.
  https://developers.openai.com/api/docs/guides/realtime-transcription
- `gpt-6-luna`: Responses (`v1/responses`) supported, function calling supported, built-in web
  search supported, reasoning efforts none/low/medium/high/xhigh/max, context 1,050,000 tokens.
  Realtime is not supported for this model (we do not use it). Chat Completions only does function
  calling with reasoning `none`, so the Responses API is used.
  https://developers.openai.com/api/docs/models/gpt-6-luna
- Realtime output audio: `response.output_audio.delta` (base64), `response.done` ends a response;
  `response.create` with `response.output_modalities = ["audio"]` and `instructions`; PCM output at
  `audio/pcm` 24000 Hz.
  https://developers.openai.com/api/docs/guides/realtime-conversations
- Not re-fetched in this session (taken from the specification, fact-checked earlier):
  `gpt-realtime-2.1-mini` model id, the `session.update` shape of the Realtime session (`type:
  realtime`), and the speech endpoint `POST /v1/audio/speech` with `response_format: pcm`
  (announced to shut down 2027-01-06).

Transcription delta/completed events are matched to the turn by `item_id` (the first id seen
after the microphone opens is the turn's item), and `transcription.delay` is sent in
`session.update` when it is set.

## Behaviour worth knowing

- Key file: the runtime is built on the first `Activate` or `Prewarm` and rebuilt when the key
  file's modification time or length changes. The file is looked up where the key is loaded from
  (`$CREDENTIALS_DIRECTORY`, then `general.secrets_dir`). After a 401 new sessions are refused
  until the file changes; after a 429 for 60 s.
- Deferred media (`spotify_play`, `youtube_play`, ...) starts only after a session that ran to its
  end, and only if no call is in progress then. Cancel, barge-in, a call, an error and the session
  time limit drop it. Each deferred action has its tool timeout.
- An interruption during a tool call is seen at once. The rest of that round is not run; every call
  of the round gets a `{"ok":false,"kind":"cancelled"}` output so the history stays valid. The one
  call that was already running in the service is not recalled (the MCP request is dropped on our
  side; a dial that had been sent stays sent).
- The car is told Speaking (`speechMode` 1) just before the first sentence's audio, also while the
  model is still streaming, and Listening again when the reply ends or is interrupted.
- A transcription `error` event before the commit no longer disappears: if the turn then hears
  nothing, it ends with the error tone and a toast. A transcription socket that closes on the first
  turn (or a second time) is reported as a lost connection.
- Keep-alive: a WebSocket ping every 5 s on the transcription socket (while listening) and on the
  speech socket (while a sentence is awaited). Two unanswered pings end the turn with "connection
  lost", but only on a socket that has answered a ping before (see "To test in the truck"). A send
  that cannot progress for 5 s is also a lost connection.
- VAD: a level that stays within a factor of 1.5 for twice `vad.end_silence_ms` while "in speech"
  is cabin noise. The noise floor is seeded with it. If nothing else was heard and `vad.adaptive`
  is on, listening continues once with the new floor and a fresh no-speech window; otherwise the
  turn is committed. The noise floor and thresholds are logged at info at the end of each listen.
- `open_app` offers the built-in screens plus the titles in `apps.waydroid.extra_apps`; those are
  launched as `AppId::Android(package)`.
- Each spoken sentence is an out-of-band Realtime response (`response.conversation = "none"`,
  hard-coded: there is no config field for it), so earlier sentences are not billed as context.

## Not built here / gaps

- `assistant.backend = "live"` and `"realtime"` (GPT-Live and speech-to-speech) are not
  implemented; the pipeline is always used.
- `Prewarm` sends one HEAD request to the Responses host (DNS and TLS warm-up); its result is ignored.
- `assistant.half_duplex = false` is logged as ignored: the microphone stays closed while the
  assistant speaks. `vad.preroll_ms` is not read: audio is streamed to the transcriber continuously,
  so the audio before speech already reaches it.
- `spotify_queue` is always deferred until the reply has been spoken; the spec's "only when
  nothing is playing" check is not implemented.
- The MCP HTTP endpoint (`serve_http`, loopback only, `/mcp`) exists but nothing starts it yet:
  `carlinkd` must call it when `mcp.http_enabled` is set.
- The `siriAction` -> `VoiceTrigger` gesture decoder (spec 07 section 7.2) is not in this crate;
  the CarPlay layer must produce `Activate`/`Release`/`Cancel`.
- Resampling is linear interpolation, not `rubato`.
- Token usage is parsed from every Responses call (`ResponsesOutput::usage`) and only logged.
  The budget of spec 08 section 10 (refuse new sessions over a daily limit) is not enforced:
  `carlink-core`'s `AssistantConfig` has no `daily_budget_usd` field. There is no on-screen cost
  display. Transcripts are logged at info only when `log_transcripts` is set.
- Not covered by a test: the 30 s expiry of a phone read-back (there is no injectable clock),
  Cancel while the model is thinking, the lost-connection path of the keep-alive against a real
  dead socket (the counting logic is unit tested), and the one-assistant-message-per-turn history
  check.
- `phone_call` read-back is enforced in code (`confirm_calls`), but emergency numbers are not
  special-cased.

## Tests

- `cargo test -p carlink-assistant`: 63 unit tests (audio, VAD incl. steady cabin noise, schema,
  prompt incl. the full vehicle state and RFC 3339 time, tools incl. Spotify URI rules and the
  configured `open_app` list, bridge truncation, SSE parsing, host policy, keep-alive counting,
  the out-of-band speech request, the key-file stamp, sentence splitting, history trimming).
- `tests/voice_turn.rs` (16 tests) runs voice sessions against loopback mocks: an HTTP SSE server
  for Responses, a transcription WebSocket, and a Realtime TTS WebSocket; the car audio and music
  services are fakes. It checks the function call round trip, the 16 kHz car resampling, speaker
  PCM, media interrupted/restored events, that the key appears only in the Authorization header, a
  refused host, the missing-key toast, a call that preempts listening, a silent TTS socket ending
  in a timeout, an early button release that must not commit an empty turn, deferred music after
  a completed reply and none after Cancel or a call while speaking, Speaking before the first
  reply audio, a new press during a tool call (rest of the round skipped, history valid in the
  follow-up request), a transcription error before the commit, a transcription socket closing on
  the first turn, a rejected key followed by a replaced key file (relative `api_key_file` in a
  temporary `secrets_dir`), and a prewarm before the first press.
- `tests/tools_policy.rs` (15 tests): the video motion gate, the phone read-back across turns,
  unsafe media targets, the bridge's refusals (unknown, malformed, extra fields, disabled tools),
  the tool timeout object, deferred media ordering, dropped deferred media, a hung media service
  against `run_deferred`, `open_app` with a configured app, the loopback-only HTTP endpoint, and
  the in-process tool list.

## To test in the truck

1. Whether SYNC 4 forwards the long press as `requestSiri` and in which order (1/2/3 or 2/3).
2. The car microphone sample rate and whether echo cancellation is applied (decides `half_duplex`).
3. Latency: button to first audio, under 1.5 s typical on Starlink.
4. VAD thresholds with road noise (`vad.start_threshold`, `end_threshold`, `adaptive`).
5. Whether the transcription delta/completed events come back in order under real network jitter.
6. Behaviour when Wi-Fi drops mid-turn (spoken error, no replayed tool calls).
7. The Realtime TTS sentence read-back (`response.create` with instructions) does not paraphrase.
8. Tool results through the MCP bridge for every tool group with the real service adapters.
9. Whether OpenAI's Realtime endpoints answer WebSocket pings. If they never do, the log says
   "has not answered any WebSocket ping" once per socket and a dead link is only noticed through
   the send timeout, the final-transcript timeout or `tts.timeout_ms`.
10. `response.conversation = "none"` on the speech `response.create`: confirm sentences are still
    read verbatim and that `gpt-realtime-2.1-mini` accepts it (an `error` event would end the reply
    with the spoken error).
11. VAD with the soft top off at highway speed: read the "voice detection at the end of listening"
    log lines (noise floor, thresholds) and tune `vad.start_threshold`, `vad.noise_margin` and
    `vad.end_silence_ms`. Check that steady wind noise is not held for the whole 30 s and that a
    long steady vowel or hum is not cut (the 1.5 ratio is a constant, `vad::STEADY_RATIO`).
12. Whether the car accepts the direction change to Speaking while it is still delivering
    microphone audio, and whether it needs the change before the first audio packet.
