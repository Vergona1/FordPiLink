# carlink-assistant

The in-car voice assistant. A steering-wheel long press (CarPlay `requestSiri`, mapped to
`VoiceTrigger` by the CarPlay layer) opens a session on one of two backends:

- **Live** (`assistant.backend = "live"`, the default): one GPT-Live speech-to-speech session that
  delegates thinking and tools to the Responses model.
- **Pipeline** (`"pipeline"`, and the automatic fallback of live): the audio is transcribed, a
  Responses model with function tools answers, and the reply is turned into speech.

`"realtime"` is not implemented: it says so in a toast and the log at start and uses the pipeline.

## Live

```
VoiceTrigger::Activate
  -> at the same time: SpeechAudio::open(Assistant), and WebSocket + session.start
     (gpt-live-1.2, delegation "responses" to gpt-6-luna with the same tools and web_search)
  -> earcon as soon as the car is open; what is said before session.started is recorded and sent then
  -> mic -> session.input_audio.append, and -> EnergyVad (who has the floor)
  -> session.output_audio.delta -> held until the user is done -> resampled -> car speakers
     response.event: function_call -> ToolBridge -> CarTools -> response.item.create (one per call),
     then one response.create
  -> reply over, follow-up window, close: car stream first, then session.close
```

- **Floor.** The user has it until the VAD has heard `vad.end_silence_ms` (2 s) of quiet, or a button
  held for 600 ms or more comes up after he spoke. Until then reply audio is held (switch:
  `live.hold_reply_until_quiet`) and every call that is not read-only waits, whatever that switch
  says. Read-only calls run at once. A voice too quiet for the VAD is noticed through the service's
  transcript, with the same 2 s.
- **Resumed speech.** If the user goes on for `vad.min_speech_ms` or more after a reply or call
  arrived, the reply is dropped, the call gets a `cancelled` output and is not run, and the model is
  told that it was not heard. Calls that come later from the same delegation are not run either.
- **Noise.** A sound without a transcript while the assistant works is ignored: it cancels no call, no
  reply and no media.
- **Half duplex** (default): while a reply plays, the service's input is muted
  (`session.input_audio.mute`) and no audio is sent. The microphone is back 120 ms after the speaker
  is empty, so a quick answer is heard; more reply audio mutes it again. A press flushes the reply and listens again.
  With `half_duplex = false` the microphone stays open and speaking up stops the reply too; that needs
  a car with working echo cancellation.
- **Calls.** Each gets exactly one output, repeated items are ignored. Lookups run together, a call
  with an effect alone and in order. After `max_tool_rounds` further calls are refused in their output;
  a model that still goes on ends the session.
- **Fallback** (`live.fallback_to_pipeline`): when the session does not start within
  `live.start_timeout_ms`, is refused, or fails before any reply audio was played and before any tool
  with an effect was started, the pipeline serves the same press on the open car stream, with the
  recorded audio. After that point a failure ends the session with the error tone, and no call is
  replayed. A refusal (model, settings, access) keeps the pipeline until the key file changes or the
  daemon restarts, with a toast; a timeout, lost connection or limit is tried again next time.
- **End of a reply.** The service does not mark it. It is over when the speaker is empty and nothing
  audible came for 0.6 s.

### Where the OpenAI documentation differs from spec 08 (read 2026-12-23)

- `responses_validation_failed` is not fatal for the service and comes after `session.started`, which
  does not wait for the check. We treat it as a refusal, because without a backend nothing works.
- The function tool shape is confirmed: `type`, `name`, `description`, `parameters`, optional `strict`.
  `include` and `store` do not exist inside `delegation.responses`; `max_output_tokens` is at least 16.
- `response.create` takes no body. It may be sent before the current answer is complete, but we send it
  once, after the answer is complete and all its calls have outputs.
- Interrupting the voice does not stop backend work and there is no command that does. There is also no
  event that tells the client to drop queued audio. Both are handled here, as above.
- While muted the service feeds silence to the model.
- Not used: `session.input` (the vehicle state is in the backend instructions, refreshed with
  `session.update` after each turn), standby, `include_input_audio`, and reconnecting after `expired`
  (`max_session_s` is far shorter; it counts as a lost connection, or as the end when idle).
- Sources: https://developers.openai.com/api/docs/guides/voice-websockets.md ,
  https://developers.openai.com/api/docs/guides/live-delegation.md ,
  https://developers.openai.com/api/docs/guides/live-conversations.md ,
  https://developers.openai.com/api/reference/resources/live/primary-websocket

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
| `lib` | `Assistant::new/with_host_policy/run`, `AssistantDeps`, `AssistantError` (with `spoken()`), `key_status`, `spend` |
| `session` | what every backend shares: `Runtime`, guards, opening, time limit, closing, deferred media, `SessionEnd` |
| `session/live` | the live backend: floor, held replies and calls, half duplex, end of turn |
| `session/pipeline` | the pipeline backend: listening, tool rounds, speaking, `SentenceSplitter`, history trimming |
| `budget` | `Usage` (what is billed), `SpendMeter` (totals per local day, `assistant.usage_path`), `spend` |
| `openai/live` | the GPT-Live socket: `session.start`, events, usage, closing |
| `openai` | `HostPolicy`, `OpenAi` client, `SseParser`, `TranscriptionSession`, `TtsSession`, `Liveness` (WebSocket keep-alive) |
| `tools` | `definitions()` / `definitions_for(cfg)` (43 tools + hosted web search), `CarTools::{new, immediate}`, `is_read_only`, `asks_first`, `McpServer` (rmcp `ServerHandler`) |
| `bridge` | `ToolBridge`: in-process rmcp client, OpenAI function list, timeouts, truncation |
| `schema` | JSON Schema subset validator for tool arguments |
| `vad` | `EnergyVad` (adaptive noise floor, min speech, end silence, steady-noise end) |
| `audio` | streaming linear resampler, earcon tones, base64 PCM helpers, RMS |
| `prompt` | instruction template fill-in and compact vehicle JSON (fix age, stale fail-closed) |

Key public types: `Assistant`, `AssistantDeps`, `session::Runtime::{new, with_client}`,
`openai::{OpenAi, HostPolicy, ResponsesRequest, ResponsesOutput, FunctionCall}`,
`tools::{CarTools, ToolDeps, McpServer, definitions}`, `bridge::ToolBridge`,
`budget::{SpendMeter, Usage}`.

### Adding a backend

A backend has `run(&mut self, &mut Session)` and a bounded `close(self)`. `Runtime::converse` picks it
and `Runtime::talk` handles the fallback. `Session` owns the open car stream, the tools, the triggers,
the preemption watch and the microphone queue (`MicQueue`: recorded audio first, then the car).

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
- `live.{url,model,voice,speech_eagerness,start_timeout_ms,fallback_to_pipeline,
  hold_reply_until_quiet,instructions}`; the delegated model uses `responses.*`.
- `half_duplex`: used by the live backend; the pipeline is always half duplex.
- `vad.*`, `max_followups`, `idle_close_s`, `no_speech_timeout_ms`, `max_listen_ms`,
  `think_timeout_ms`, `max_session_s`, `earcons`.
- `daily_budget_usd`, `usage_path`, `pricing.*`: the spend estimate, see below.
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
after the microphone opens is the turn's item; the id of the turn before is ignored), and `transcription.delay` is sent in
`session.update` when it is set.

## Behaviour worth knowing

- Key file: the runtime is built on the first `Activate` or `Prewarm` and rebuilt when the key
  file's modification time, length or inode changes, so a new or replaced key counts from the next
  press on and a removed file means "no key". The file is looked up where the key is loaded from
  (`$CREDENTIALS_DIRECTORY`, then `general.secrets_dir`). After a 401 new sessions are refused
  for 30 seconds, or until the file changes. After every other failure (403, 429, 5xx, no network, a timeout) there is
  one message and the next press tries again. A live session the service refused is not tried again
  for 10 minutes; the pipeline serves meanwhile.
- Budget: every minute of an open live session (the service's running total, or our clock when no final
  figure came), Responses call (reported tokens), second of audio sent to the transcriber and second
  of speech received is priced with `[assistant.pricing]` and booked on the local day. The totals are
  written to `usage_path` when a session ends; a power cut during a session loses that session's
  part. Once the day reaches `daily_budget_usd` the next press is refused with a message and a toast
  (not spoken: speaking costs money too); a running session is finished. A Responses call that is
  interrupted or fails reports no usage and is estimated at four bytes per token. Cached input is
  priced as uncached. The file is read once at start, so deleting it needs a daemon restart to count.
- Tool rounds: neighbouring read-only calls (`tools::is_read_only`) run at the same time. Any other
  call runs alone, in the model's order, and later lookups wait for it. `youtube_search` counts as
  having an effect, because it drives the player's page. Outputs go back in call order.
- Text the model writes before a tool call ("Let me check.") is spoken while the tool runs.
- Opening watches for shutdown, a call, Cancel and a second press; whatever had opened is closed.
- `max_session_s` counts from the press and ends in the normal closing sequence: speech stopped,
  playout flushed, car stream closed, then the sockets (each at most 1 s).
- Sizes the service controls are bounded: 1 MiB per WebSocket message and per server-sent event,
  2 MiB per Responses answer.
- Outside a voice session (`serve_http`, `serve_stdio`) the tools must come from
  `CarTools::immediate`; a session's instance is refused. Media then starts at once, `phone_call`
  is denied while `tools.confirm_calls` is on and `report_road` always, and so is a `restart_app` that has to be
  confirmed, because nobody can confirm by voice. `navigate` ignores `replace`: the banner on the screen asks.
- One turn can ask for at most 8 deferred media actions.
- Deferred media (`spotify_play`, `youtube_play`, ...) starts only after a session that ran to its
  end, and only if no call is in progress then. Cancel, barge-in, a call, an error and the session
  time limit drop it, and so does a press while it starts; that press is served next. Each deferred
  action has its tool timeout. A video is not started when the car has begun to move and
  `allow_video_in_motion` is off.
- A phone call is dialled only when a reply was played after the read-back and the user's very next
  words, by their transcript, are a clear yes (`is_clear_yes`, English). No transcript, "no" or
  anything else drops the read-back, and the model has to ask again.
- `report_road` goes to other drivers. It needs the same yes, for the same kind of report, and
  `confirm_calls` does not turn that off. A call and a report share one open question: a newer one
  replaces the older. The yes is used up before the report is sent, so a failed one is asked again.
- `navigate` while a route is active does nothing and answers `route_active`, unless the model sets
  `replace` because the driver clearly wants the other destination. Otherwise it asks: replace, or
  `add_stop`? Whether a route is active is what `Navigator::status` believes.
- The tools that work the navigation app may take 35 s, a report 25 s. Their limits are 40 s and 30 s,
  also with a configuration file that does not list them. A running tool does not count against `think_timeout_ms`; the time
  limit of the session still applies.
- Names of places, roads and turns are cut to 80 characters before the model gets them: other people
  can write them.
- Failures of these tools come with an `instruction` for an honest answer: cannot do it, cannot reach
  the app, or not sure whether it was done. An action that timed out is never called undone, and the
  model is told not to repeat it by itself.
- `route_options` counts as having an effect, because it opens a list in the app. `trip_progress` is a
  lookup.
- `youtube_status` never tells what is typed on the page, and gives the address only for YouTube
  pages (not the sign-in).
- An interruption during a tool call is seen at once. The rest of that round is not run; every call
  that has no result yet gets a `{"ok":false,"kind":"cancelled"}` output so the history stays valid.
  Calls that were already running in the service are not recalled (the MCP request is dropped on our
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
- VAD: a level that stays within a factor of 1.5 for `vad.end_silence_ms` (at least 1.6 s) while
  "in speech" is cabin noise. The noise floor is seeded with it. If nothing else was heard and `vad.adaptive`
  is on, listening continues once with the new floor and a fresh no-speech window; otherwise the
  turn is committed. The noise floor and thresholds are logged at info at the end of each listen.
- `open_app` offers the built-in screens plus the titles in `apps.waydroid.extra_apps`; those are
  launched as `AppId::Android(package)`. `restart_app` takes the same apps without our own pages, and
  `all` for all of them. For `all`, and for a navigation app with a route whose destination is not
  known, the first call restarts nothing: it needs the same read-back and yes as `report_road`.
- Each spoken sentence is an out-of-band Realtime response (`response.conversation = "none"`,
  hard-coded: there is no config field for it), so earlier sentences are not billed as context.

## Not built here / gaps

- `assistant.backend = "realtime"` is not implemented; the pipeline is used, with a toast at start.
- Live: nothing has been run against OpenAI. The protocol comes from the documentation and is tested
  against a loopback server.
- Live: a backend answer that never reports usage (interrupted or failed) is not booked, and the time
  of a live session that was given up for the pipeline may be written with the next session.
- Live: resumed speech is only judged when the user is done, so a held call is answered then.
- Live: with steady loud noise that never ends the VAD's speech, the turn ends after `max_listen_ms`.
- `Prewarm` sends one HEAD request to the Responses host (DNS and TLS warm-up); its result is ignored.
- On the pipeline `assistant.half_duplex = false` is logged as ignored. `vad.preroll_ms` is not read: audio is streamed to the transcriber continuously,
  so the audio before speech already reaches it.
- `spotify_queue` is always deferred until the reply has been spoken; the spec's "only when
  nothing is playing" check is not implemented.
- The MCP HTTP endpoint (`serve_http`, loopback only, `/mcp`) exists but nothing starts it yet, see
  REQUESTS.
- The `siriAction` -> `VoiceTrigger` gesture decoder (spec 07 section 7.2) is not in this crate;
  the CarPlay layer must produce `Activate`/`Release`/`Cancel`.
- Resampling is linear interpolation, not `rubato`.
- The spend is an estimate. Hosted web searches are not priced (the spec knows no figure and there is
  no key for it), and `pricing.transcription_usd_per_min` is an assumption. The limit on the OpenAI
  project is the real protection. Transcripts are logged at info only when `log_transcripts` is set.
- Not covered by a test: Cancel while the model is thinking, the lost-connection path of the keep-alive against a real
  dead socket (the counting logic is unit tested), the send and close timeouts on a link whose buffer
  is full, and the one-assistant-message-per-turn history check.
- `phone_call` read-back is enforced in code (`confirm_calls`), but emergency numbers are not
  special-cased.

## REQUESTS

For `carlinkd`:

- When `mcp.http_enabled` is set, run
  `tools::serve_http(Arc::new(CarTools::immediate(cfg.clone(), tool_deps)), &cfg.mcp, shutdown)`.
- Fill `SettingsSnapshot.assistant_spend` from `carlink_assistant::spend(&cfg)` (reads a small file).
- Keep the API key out of the log. tungstenite 0.30 writes the raw WebSocket handshake, including the
  `Authorization: Bearer` line, to the `log` crate at TRACE. Nothing receives it today, because
  `tracing-subscriber` is built without its `tracing-log` bridge. Keep that bridge off, hold the
  `tungstenite` and `tokio_tungstenite` targets at DEBUG or above whatever the configured filter says,
  and pass every log line through `carlink_core::secret::redact`.

## Tests

- `cargo test -p carlink-assistant`: unit tests for audio, VAD (incl. steady cabin noise), schema,
  prompt, tools, bridge truncation, budget arithmetic and file, SSE parsing and its size limit, host
  policy, keep-alive counting, the key-file stamp, sentence splitting, transcription item matching,
  tool batching and history trimming.
- `tests/voice_turn.rs` runs voice sessions against loopback mocks: an HTTP SSE server for Responses,
  a transcription WebSocket and a Realtime TTS WebSocket; car audio, music and navigation are fakes.
  Besides the plain round trip it covers interruptions in every phase (opening, listening, a tool,
  speaking), the session time limit, key and host handling, transcription failures, deferred media,
  concurrent lookups and ordered effects, speech before a tool, the round limit, the budget and the
  answer size limits.
- `tests/voice_turn/live.rs` (same binary) runs live sessions against a loopback GPT-Live server that
  each test plays by hand: the 2-second rule for replies and effects, early lookups, one output per
  call, resumed speech, button release, every fallback path and its limits, a press and speaking up
  during the reply, the read-back of calls and road reports, slow navigation tools, deferred media, the session limit, a call, cancel, shutdown,
  silence, endless tool rounds and audio, the booked cost, and the `realtime` setting.
- `tests/tools_policy.rs`: the video motion gate, the read-back of calls and reports across turns,
  replacing a route, the navigation app tools and their failures, unsafe media
  targets, the bridge's refusals, tool timeouts, deferred media and its limit, `open_app` with a
  configured app, the loopback-only HTTP endpoint, and the tool set outside a voice session.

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
13. Live: that the owner's key may use `gpt-live-1.2` (else the log says "live session failed").
14. Live: whether the model says a needless "sorry" after a dropped reply, how it takes the burst of
    recorded audio after a slow start, and whether it streams silence between replies (handled).
15. Live: whether the car cancels echo well enough for `half_duplex = false`.
