//! Voice sessions on the live backend, against a loopback GPT-Live server.
//!
//! The server only records what the client sends; each test plays the service itself, step by
//! step. The pipeline mocks of the parent module run beside it for the fallback.

use std::time::Instant;

use carlink_core::AssistantPhase;
use carlink_core::shutdown::Shutdown;

use super::*;

/// What the server does with `session.start`.
#[derive(Clone)]
enum Start {
    Accept,
    /// Answers with this `error` after a delay in ms.
    Refuse(u64, Value),
    /// Never answers.
    Hang,
}

#[derive(Default)]
struct Service {
    /// Everything the client sent on all connections, with the time of arrival.
    seen: Mutex<Vec<(Instant, Value)>>,
    connections: AtomicU32,
    /// Ends of the open connections.
    to_client: Mutex<Vec<mpsc::UnboundedSender<Value>>>,
}

async fn spawn_live(start: Start) -> (Arc<Service>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("ws://{}/v1/live/sessions", listener.local_addr().unwrap());
    let service = Arc::new(Service::default());
    let shared = Arc::clone(&service);
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (service, start) = (Arc::clone(&shared), start.clone());
            service.connections.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else {
                    return;
                };
                let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
                service.to_client.lock().unwrap().push(tx.clone());
                loop {
                    let msg = tokio::select! {
                        msg = ws.next() => msg,
                        Some(v) = rx.recv() => {
                            if ws.send(Message::Text(v.to_string().into())).await.is_err() {
                                return;
                            }
                            continue;
                        }
                    };
                    let Some(Ok(msg)) = msg else { return };
                    let Message::Text(text) = msg else { continue };
                    let v: Value = serde_json::from_str(text.as_str()).expect("client JSON");
                    let kind = v["type"].as_str().unwrap().to_string();
                    service.seen.lock().unwrap().push((Instant::now(), v));
                    match (kind.as_str(), &start) {
                        ("session.start", Start::Accept) => {
                            tx.send(json!({"type": "session.started", "session": {"id": "s"}}))
                                .unwrap();
                        }
                        ("session.start", Start::Refuse(ms, error)) => {
                            tokio::time::sleep(Duration::from_millis(*ms)).await;
                            tx.send(json!({"type": "error", "error": error})).unwrap();
                        }
                        ("session.close", _) => {
                            tx.send(
                                json!({"type": "session.closed", "reason": "close_requested",
                                "usage": {"seconds": 60}}),
                            )
                            .unwrap();
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    (service, url)
}

impl Service {
    fn send(&self, event: Value) {
        let to_client = self.to_client.lock().unwrap();
        to_client.last().expect("a connection").send(event).unwrap();
    }

    /// An event of the Responses model.
    fn backend(&self, delegation: &str, event: Value) {
        self.send(json!({"type": "response.event", "delegation_id": delegation, "event": event}));
    }

    /// The Responses model answers with these calls: `(id, name, arguments)`.
    fn delegate(&self, delegation: &str, calls: &[(&str, &str, &str)]) {
        self.send(json!({"type": "session.delegation.created",
            "delegation": {"id": delegation, "target": "responses"}}));
        self.answer_with(delegation, calls);
    }

    fn answer_with(&self, delegation: &str, calls: &[(&str, &str, &str)]) {
        self.backend(delegation, json!({"type": "response.created"}));
        for (id, name, arguments) in calls {
            self.backend(
                delegation,
                json!({"type": "response.output_item.done", "item": {"type": "function_call",
                    "call_id": id, "name": name, "arguments": arguments}}),
            );
        }
        self.backend(
            delegation,
            json!({"type": "response.completed", "response": {"output": [],
                "usage": {"input_tokens": 1000, "output_tokens": 100}}}),
        );
    }

    /// The transcript of what the user says.
    fn hears(&self, text: &str) {
        self.send(json!({"type": "session.input_transcript.delta", "delta": text}));
    }

    /// Speaks for `ms`, all at once.
    fn say(&self, text: &str, ms: u32) {
        self.send(json!({"type": "session.output_transcript.delta", "delta": text}));
        for _ in 0..ms / 100 {
            let audio = encode_pcm_b64(&tone(24_000, 440.0, 100, 0.2));
            self.send(json!({"type": "session.output_audio.delta", "delta": audio}));
        }
    }

    /// The events of one type so far.
    fn all(&self, kind: &str) -> Vec<(Instant, Value)> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|(_, v)| v["type"] == kind)
            .cloned()
            .collect()
    }

    /// The voice model hands a task over; the Responses model has not answered yet.
    fn hand_over(&self, delegation: &str) {
        self.send(json!({"type": "session.delegation.created",
            "delegation": {"id": delegation, "target": "responses"}}));
    }

    async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done(self) {
            assert!(Instant::now() < deadline, "never happened: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Voice received so far, ms, and when the last of it arrived.
    fn voice(&self) -> (usize, Option<Instant>) {
        let mut samples = 0;
        let mut last = None;
        for (at, v) in self.all("session.input_audio.append") {
            let pcm =
                carlink_assistant::audio::decode_pcm_b64(v["audio"].as_str().unwrap()).unwrap();
            if carlink_assistant::audio::rms(&pcm) > 0.05 {
                samples += pcm.len();
                last = Some(at);
            }
        }
        (samples / 24, last)
    }

    async fn until_voice(&self, ms: usize) {
        self.until("the user's voice", |s| s.voice().0 >= ms).await;
    }

    /// The outputs returned for a call.
    fn outputs(&self, call_id: &str) -> Vec<Value> {
        self.all("response.item.create")
            .iter()
            .filter(|(_, v)| v["item"]["call_id"] == call_id)
            .map(|(_, v)| serde_json::from_str(v["item"]["output"].as_str().unwrap()).unwrap())
            .collect()
    }

    async fn until_output(&self, call_id: &str) -> Value {
        self.until(call_id, |s| !s.outputs(call_id).is_empty())
            .await;
        self.outputs(call_id).remove(0)
    }

    async fn until_count(&self, kind: &str, n: usize) {
        self.until(kind, |s| s.all(kind).len() >= n).await;
    }
}

struct Car {
    h: Harness,
    service: Arc<Service>,
    rt: Runtime,
    triggers: mpsc::Sender<VoiceTrigger>,
    trigger_rx: Option<mpsc::Receiver<VoiceTrigger>>,
    /// Kept until the end: dropping it could count as a shutdown.
    shutdown_handle: Option<ShutdownHandle>,
    shutdown: Shutdown,
}

/// A car whose microphone hears `mic`, without earcons, with a turn end after 600 ms.
async fn car(start: Start, mic: &[(u32, bool)], tweak: impl FnOnce(&mut Config)) -> Car {
    car_with(
        start,
        Mock {
            mic: Some(mic.to_vec()),
            ..Mock::default()
        },
        tweak,
    )
    .await
}

async fn car_with(start: Start, mock: Mock, tweak: impl FnOnce(&mut Config)) -> Car {
    install_crypto();
    let (service, url) = spawn_live(start).await;
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.backend = AssistantBackend::Live;
        cfg.assistant.live.url = url;
        cfg.assistant.earcons = false;
        cfg.assistant.vad.end_silence_ms = 600;
        tweak(cfg);
    })
    .await;
    let rt = runtime(&h, loopback_policy());
    let (triggers, trigger_rx) = mpsc::channel(8);
    let (shutdown_handle, shutdown) = ShutdownHandle::new();
    Car {
        h,
        service,
        rt,
        triggers,
        trigger_rx: Some(trigger_rx),
        shutdown_handle: Some(shutdown_handle),
        shutdown,
    }
}

impl Car {
    /// Runs one session while `script` plays the service. Returns the published events.
    async fn drive<F: Future<Output = ()>>(
        &mut self,
        script: impl FnOnce(Arc<Service>, mpsc::Sender<VoiceTrigger>) -> F,
    ) -> Vec<CoreEvent> {
        let mut events = self.h.events.subscribe();
        let script = script(Arc::clone(&self.service), self.triggers.clone());
        let rx = self.trigger_rx.as_mut().unwrap();
        let session = tokio::time::timeout(
            Duration::from_secs(30),
            self.rt.run_session(rx, &mut self.shutdown),
        );
        let (ended, ()) = tokio::join!(session, script);
        ended.expect("the session ended in time");
        drain(&mut events)
    }

    fn pauses(&self) -> u32 {
        self.h.music.pauses.load(Ordering::SeqCst)
    }

    fn pipeline_requests(&self) -> usize {
        self.h.seen.http_bodies.lock().unwrap().len()
    }

    fn log(&self) -> Vec<&'static str> {
        self.h.log.lock().unwrap().clone()
    }

    /// Reply audio the car has received, ms.
    fn heard_ms(&mut self) -> usize {
        let mut samples = 0;
        while let Ok(chunk) = self.h.speaker.try_recv() {
            samples += chunk.samples.len();
        }
        samples / 16
    }
}

fn ui(events: &[CoreEvent], wanted: impl Fn(&carlink_core::AssistantUiState) -> bool) -> bool {
    events
        .iter()
        .any(|e| matches!(e, CoreEvent::Assistant(s) if wanted(s)))
}

fn refusal(code: &str) -> Value {
    json!({"type": "invalid_request_error", "code": code, "message": "no such model"})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_microphone_is_reported_and_not_tried_on_the_pipeline() {
    let mock = Mock {
        dead_mic: true,
        ..Mock::default()
    };
    let mut car = car_with(Start::Accept, mock, |_| {}).await;
    let events = car.drive(|_, _| async {}).await;
    assert!(events.iter().any(|e| is_error_with(e, "microphone")));
    assert!(car.h.seen.ws_transcription.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_waits_two_seconds_before_acting_and_answering() {
    let mut car = car(Start::Accept, &[(400, false), (500, true)], |cfg| {
        cfg.assistant.vad.end_silence_ms = 2_000;
    })
    .await;
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            service.send(json!({"type": "session.input_transcript.delta", "delta": "pause the music"}));
            service.delegate(
                "d1",
                &[("look", "navigation_status", "{}"), ("act", "spotify_pause", "{}")],
            );
            // A repeated item must not be answered twice.
            service.backend("d1", json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "look", "name": "navigation_status", "arguments": "{}"}}));
            service.say("Paused.", 1_000);

            let spoken_at = service.voice().1.unwrap();
            service.until_output("look").await;
            assert!(spoken_at.elapsed() < Duration::from_millis(1_000), "the lookup waited");
            service.until_output("act").await;
            let waited = spoken_at.elapsed();
            assert!(waited >= Duration::from_millis(1_900), "acted after {waited:?}");
            assert!(waited < Duration::from_millis(3_000), "acted after {waited:?}");
            service.until_count("response.create", 1).await;
            service.answer_with("d1", &[]);
        })
        .await;
    assert_eq!(car.pauses(), 1);
    assert_eq!(car.pipeline_requests(), 0);
    for call in ["look", "act"] {
        let outputs = car.service.outputs(call);
        assert_eq!(outputs.len(), 1, "{call}");
        assert_eq!(outputs[0]["ok"], json!(true));
    }
    assert_eq!(car.service.all("response.create").len(), 1);

    // The session was started as the documentation asks.
    let seen = car.service.seen.lock().unwrap().clone();
    assert_eq!(seen[0].1["type"], "session.start");
    let session = &seen[0].1["session"];
    assert_eq!(session["model"], "gpt-live-1.2");
    assert_eq!(
        session["audio"]["format"],
        json!({"type": "audio/pcm", "rate": 24000})
    );
    let responses = &session["delegation"]["responses"];
    assert_eq!(responses["model"], "gpt-6-luna");
    assert!(responses["tools"].as_array().unwrap().len() >= 30);

    // The reply was heard, not before the user had been quiet, with the car told first.
    let (_, spoken_at) = car.service.voice();
    let mute = car.service.all("session.input_audio.mute");
    assert!(mute[0].0 - spoken_at.unwrap() >= Duration::from_millis(1_900));
    assert!(car.heard_ms() >= 980);
    let log = car.log();
    let at = |what: &str| log.iter().position(|e| *e == what).expect("logged");
    assert!(at("speaking") < at("chunk"), "{log:?}");
    assert!(log[at("speaking")..].contains(&"listening"), "{log:?}");
    // No microphone audio while the reply played.
    let from = seen
        .iter()
        .position(|(_, v)| v["type"] == "session.input_audio.mute")
        .unwrap();
    let next = seen[from..]
        .iter()
        .map(|(_, v)| v["type"].as_str().unwrap())
        .find(|t| {
            t.starts_with("session.input_audio") && !t.ends_with("mute") || t.ends_with("unmute")
        });
    assert_ne!(next, Some("session.input_audio.append"));

    for phase in [
        AssistantPhase::Listening,
        AssistantPhase::Thinking,
        AssistantPhase::Speaking,
    ] {
        assert!(ui(&events, |s| s.phase == phase), "{phase:?}");
    }
    assert!(ui(&events, |s| s.user_text == "pause the music"));
    assert!(ui(&events, |s| s.assistant_text == "Paused."));
    assert_eq!(interrupts(&events), vec![true, false]);
    // A minute of session at five cents and two backend answers.
    let spent = spend(&car.h.cfg).expect("recorded").today_usd;
    assert!((spent - 0.0503).abs() < 0.0001, "{spent}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_speech_drops_the_held_reply_and_action() {
    let mic = [(400, false), (500, true), (400, false), (600, true)];
    let mut car = car(Start::Accept, &mic, |_| {}).await;
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            service.delegate("d1", &[("old", "spotify_pause", "{}")]);
            service.say("Old reply.", 5_000);
            let old = service.until_output("old").await;
            assert_eq!(old["kind"], "cancelled", "{old}");
            assert!(service.voice().0 >= 980, "decided before the user was done");
            service.until_count("session.instructions.append", 1).await;
            // A late call of the abandoned work is not run either.
            service.answer_with("d1", &[("late", "spotify_pause", "{}")]);
            assert_eq!(service.until_output("late").await["kind"], "cancelled");
            tokio::time::sleep(Duration::from_millis(700)).await;
            service.delegate("d2", &[("new", "spotify_set_volume", r#"{"percent":40}"#)]);
            assert_eq!(service.until_output("new").await["ok"], true);
            service.answer_with("d2", &[]);
            service.say("New reply.", 300);
        })
        .await;
    assert_eq!(car.pauses(), 0);
    assert_eq!(car.h.music.volumes.load(Ordering::SeqCst), 1);
    let heard = car.heard_ms();
    assert!((250..=300).contains(&heard), "heard {heard} ms");
    assert!(!ui(&events, |s| s.assistant_text.contains("Old")));
    assert!(ui(&events, |s| s.assistant_text == "New reply."));
    for call in ["old", "late", "new"] {
        assert_eq!(car.service.outputs(call).len(), 1, "{call}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn letting_go_of_the_button_ends_the_turn_at_once() {
    let mut car = car(Start::Accept, &[(400, false), (500, true)], |cfg| {
        cfg.assistant.vad.end_silence_ms = 5_000;
    })
    .await;
    car.drive(|service, triggers| async move {
        service.until_voice(440).await;
        service.delegate("d1", &[("act", "spotify_pause", "{}")]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            service.outputs("act").is_empty(),
            "the button is still held"
        );
        let release = VoiceTrigger::Release { held_ms: 1_200 };
        triggers.send(release).await.unwrap();
        let released = Instant::now();
        service.until_output("act").await;
        assert!(released.elapsed() < Duration::from_millis(500));
        service.answer_with("d1", &[]);
        service.say("Done.", 200);
    })
    .await;
    assert_eq!(car.pauses(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_start_is_served_by_the_pipeline_with_what_was_said() {
    // The user speaks while the service is still thinking about the refusal.
    let start = Start::Refuse(1_500, refusal("model_not_found"));
    let mut car = car(start, &[(200, false), (500, true)], |_| {}).await;
    let events = car.drive(|_, _| async {}).await;
    assert_eq!(car.pauses(), 1, "the request was served");
    assert_eq!(car.pipeline_requests(), 2);
    assert!(car.heard_ms() > 0);
    // It was answered the other way: the driver has nothing to read or do.
    let told = |e: &CoreEvent| matches!(e, CoreEvent::Toast { .. });
    assert!(!events.iter().any(told), "{events:?}");
    assert_eq!(car.h.closes.load(Ordering::SeqCst), 1);

    // The refusal is remembered: the next press does not try again.
    car.drive(|_, _| async {}).await;
    assert_eq!(car.pauses(), 2);
    assert_eq!(car.service.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_start_falls_back_but_is_tried_again() {
    let mut car = car(Start::Hang, &[(200, false), (500, true)], |cfg| {
        cfg.assistant.live.start_timeout_ms = 700;
    })
    .await;
    for session in 1..=2 {
        car.drive(|_, _| async {}).await;
        assert_eq!(car.pauses(), session);
        assert_eq!(car.service.connections.load(Ordering::SeqCst), session);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_refused_after_the_start_fall_back_without_losing_the_request() {
    let mut car = car(Start::Accept, &[(200, false), (500, true)], |_| {}).await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.send(json!({"type": "error", "error": refusal("responses_validation_failed")}));
        // The failed session is closed, not left running at the owner's cost.
        service.until_count("session.close", 1).await;
    })
    .await;
    assert_eq!(car.pauses(), 1);
    assert_eq!(car.pipeline_requests(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_replayed_once_a_tool_has_acted_or_when_fallback_is_off() {
    for acted in [true, false] {
        let mut car = car(Start::Accept, &[(200, false), (500, true)], |cfg| {
            cfg.assistant.live.fallback_to_pipeline = acted;
        })
        .await;
        let events = car
            .drive(|service, _| async move {
                service.until_voice(440).await;
                if acted {
                    service.delegate("d1", &[("act", "spotify_pause", "{}")]);
                    service.until_output("act").await;
                }
                service.backend(
                    "d1",
                    json!({"type": "response.failed", "response": {"error": {"message": "broken"}}}),
                );
            })
            .await;
        assert_eq!(car.pauses(), u32::from(acted));
        assert_eq!(car.pipeline_requests(), 0);
        assert!(car.h.seen.ws_transcription.lock().unwrap().is_empty());
        assert!(events.iter().any(|e| is_error_with(e, "went wrong")));
        assert_eq!(car.h.closes.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_press_during_the_reply_silences_it_and_listens_again() {
    let mic = [(200, false), (500, true), (3_500, false), (500, true)];
    let mock = Mock {
        mic: Some(mic.to_vec()),
        pause_ms: 10_000,
        ..Mock::default()
    };
    let mut car = car_with(Start::Accept, mock, |cfg| {
        cfg.assistant.max_followups = 1;
        cfg.assistant.idle_close_s = 5;
    })
    .await;
    let mut watcher = car.h.events.subscribe();
    let log = Arc::clone(&car.h.log);
    car.drive(|service, triggers| async move {
        service.until_voice(440).await;
        // The service talks while a slow tool runs and a second call waits.
        service.delegate(
            "d1",
            &[
                ("play", "spotify_play", r#"{"query":"jazz"}"#),
                ("slow", "spotify_pause", "{}"),
                ("next", "spotify_set_volume", r#"{"percent":40}"#),
            ],
        );
        // It talks at natural speed and goes on for a moment after the press.
        let talker = tokio::spawn({
            let service = Arc::clone(&service);
            async move {
                let mut left = 6;
                while left > 0 {
                    service.say("old", 100);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    if !service.all("session.instructions.append").is_empty() {
                        left -= 1;
                    }
                }
            }
        });
        assert!(
            wait_for(&mut watcher, Duration::from_secs(5), |e| {
                is_phase(e, AssistantPhase::Speaking)
            })
            .await
        );
        service.until_output("play").await;
        triggers.send(VoiceTrigger::Activate).await.unwrap();
        for call in ["slow", "next"] {
            assert_eq!(service.until_output(call).await["kind"], "cancelled");
        }
        assert!(log.lock().unwrap().contains(&"flush"));
        let before = log
            .lock()
            .unwrap()
            .iter()
            .filter(|e| **e == "chunk")
            .count();
        talker.await.unwrap();
        service.until_voice(900).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        let after = log
            .lock()
            .unwrap()
            .iter()
            .filter(|e| **e == "chunk")
            .count();
        assert_eq!(before, after, "the old reply went on");
        service.say("Yes?", 200);
    })
    .await;
    assert_eq!(car.pauses(), 0, "the slow tool was given up");
    // Told once about the press; nothing of the old turn is left to report later.
    let told = car.service.all("session.instructions.append");
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(car.h.music.volumes.load(Ordering::SeqCst), 0);
    assert_eq!(
        car.h.music.plays.load(Ordering::SeqCst),
        0,
        "media of the interrupted turn started"
    );
    for call in ["play", "slow", "next"] {
        assert_eq!(car.service.outputs(call).len(), 1, "{call}");
    }
    assert_eq!(car.service.all("response.create").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speaking_up_stops_the_reply_without_half_duplex() {
    let mic = [(200, false), (500, true), (1_300, false), (500, true)];
    let mut car = car(Start::Accept, &mic, |cfg| {
        cfg.assistant.half_duplex = false;
        cfg.assistant.max_followups = 1;
    })
    .await;
    let log = Arc::clone(&car.h.log);
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        // Speech at its natural speed, until the user speaks up.
        while service.voice().0 < 900 {
            service.say("bla", 100);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(log.lock().unwrap().contains(&"flush"));
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        service.say("Sorry.", 200);
    })
    .await;
    assert!(car.service.all("session.input_audio.mute").is_empty());
    let log = car.log();
    let flush = log.iter().position(|e| *e == "flush").unwrap();
    let speaking = log.iter().rposition(|e| *e == "speaking").unwrap();
    assert!(speaking > flush, "{log:?}");
    assert!(
        !log[flush..speaking].contains(&"chunk"),
        "the reply went on: {log:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_call_needs_a_yes_in_a_later_turn() {
    let mic = [(200, false), (500, true), (4_000, false), (500, true)];
    let mut car = car(Start::Accept, &mic, |cfg| {
        cfg.assistant.max_followups = 1;
        cfg.assistant.idle_close_s = 6;
    })
    .await;
    let dials = Arc::clone(&car.h.dials);
    car.drive(|service, _| async move {
        const YES: &str = r#"{"number":"+15551234567","confirmed":true}"#;
        service.until_voice(440).await;
        service.delegate(
            "d1",
            &[("ask", "phone_call", r#"{"number":"+15551234567"}"#)],
        );
        service.until_output("ask").await;
        // The model may not say yes itself.
        service.answer_with("d1", &[("cheat", "phone_call", YES)]);
        service.until_output("cheat").await;
        assert_eq!(dials.load(Ordering::SeqCst), 0);
        service.answer_with("d1", &[]);
        service.say("Call this number?", 300);
        service.until_voice(900).await;
        service.hears("Yes.");
        service.delegate("d2", &[("yes", "phone_call", YES)]);
        let dialed = service.until_output("yes").await;
        assert_eq!(dialed["dialed"], true, "{dialed}");
        service.answer_with("d2", &[]);
        service.say("Calling.", 200);
    })
    .await;
    assert_eq!(car.h.dials.load(Ordering::SeqCst), 1);
    // The vehicle state is refreshed for the second turn.
    assert_eq!(car.service.all("session.update").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quick_yes_is_heard_and_no_other_answer_dials() {
    // The answer comes about 300 ms after the question, while the reply may still go on.
    for (answer, dials) in [(Some("Yes."), 1), (Some("Thanks."), 0), (None, 0)] {
        let mic = [(200, false), (500, true), (1_150, false), (700, true)];
        let mut car = car(Start::Accept, &mic, |cfg| {
            cfg.assistant.max_followups = 1;
            cfg.assistant.idle_close_s = 3;
        })
        .await;
        car.drive(|service, _| async move {
            const YES: &str = r#"{"number":"+15551234567","confirmed":true}"#;
            service.until_voice(440).await;
            service.hears("Call the office.");
            let ask = r#"{"number":"+15551234567"}"#;
            service.delegate("d1", &[("ask", "phone_call", ask)]);
            service.until_output("ask").await;
            service.answer_with("d1", &[]);
            service.say("Call this number?", 200);
            service.until_voice(1_060).await;
            if let Some(answer) = answer {
                service.hears(answer);
            }
            service.delegate("d2", &[("yes", "phone_call", YES)]);
            let output = service.until_output("yes").await;
            let key = ["needs_confirmation", "dialed"][dials as usize];
            assert_eq!(output[key], true, "{answer:?}: {output}");
            service.answer_with("d2", &[]);
            service.say("All right.", 200);
        })
        .await;
        assert_eq!(car.h.dials.load(Ordering::SeqCst), dials, "{answer:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_microphone_is_back_right_after_the_last_word() {
    let mut car = car(Start::Accept, &[(200, false), (500, true)], |cfg| {
        cfg.assistant.max_followups = 5;
    })
    .await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        // After the turn has been taken, so that nothing is held back.
        tokio::time::sleep(Duration::from_millis(850)).await;
        service.say("First part", 200);
        service.until_count("session.input_audio.unmute", 1).await;
        // The reply goes on after a pause: closed again, and opened again.
        service.say("and the rest.", 200);
        service.until_count("session.input_audio.unmute", 2).await;
    })
    .await;
    let mutes = car.service.all("session.input_audio.mute");
    let unmutes = car.service.all("session.input_audio.unmute");
    assert_eq!((mutes.len(), unmutes.len()), (2, 2));
    for (mute, unmute) in mutes.iter().zip(&unmutes) {
        let took = unmute.0 - mute.0;
        assert!(took >= Duration::from_millis(100), "{took:?}");
        assert!(took < Duration::from_millis(500), "{took:?}");
    }
    // One reply for the car, not two.
    let log = car.log();
    assert_eq!(log.iter().filter(|e| **e == "speaking").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_horn_while_the_assistant_thinks_cancels_nothing() {
    let mic = [(200, false), (500, true), (1_000, false), (300, true)];
    let mut car = car(Start::Accept, &mic, |_| {}).await;
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            service.hears("Pause the music.");
            service.send(json!({"type": "session.delegation.created",
                "delegation": {"id": "d1", "target": "responses"}}));
            // The horn, after the turn has been taken. The service transcribes nothing.
            service.until_voice(740).await;
            service.answer_with("d1", &[("act", "spotify_pause", "{}")]);
            assert_eq!(service.until_output("act").await["ok"], true);
            service.answer_with("d1", &[]);
            service.say("Paused.", 300);
        })
        .await;
    assert_eq!(car.pauses(), 1);
    assert!(car.service.all("session.instructions.append").is_empty());
    assert!(ui(&events, |s| s.assistant_text == "Paused."));
    assert!(car.heard_ms() >= 280);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_answer_after_the_listen_limit_leaves_the_detector_on() {
    // The first turn runs into the limit, and the model has nothing to say about it.
    let mic = [(200, false), (1_400, true), (10_500, false), (500, true)];
    let mut car = car(Start::Accept, &mic, |cfg| {
        cfg.assistant.max_listen_ms = 800;
        cfg.assistant.no_speech_timeout_ms = 5_000;
        cfg.assistant.max_followups = 1;
        cfg.assistant.idle_close_s = 6;
    })
    .await;
    let events = car
        .drive(|service, _| async move {
            service.until_voice(1_240).await;
            service.delegate("d1", &[("act", "spotify_pause", "{}")]);
            service.until_output("act").await;
            service.answer_with("d1", &[]);
            service.until_count("session.update", 1).await;
            service.until_voice(1_700).await;
            tokio::time::sleep(Duration::from_millis(900)).await;
            service.say("Yes?", 200);
        })
        .await;
    let turns = events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Assistant(s) => Some(s.phase),
            _ => None,
        })
        .fold((0, AssistantPhase::Idle), |(n, last), phase| {
            let new = phase == AssistantPhase::Thinking && last == AssistantPhase::Listening;
            (n + usize::from(new), phase)
        })
        .0;
    assert_eq!(turns, 2, "the second request was not noticed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requested_media_starts_after_the_car_stream_is_closed() {
    let mut car = car(Start::Accept, &[(200, false), (500, true)], |cfg| {
        cfg.assistant.max_followups = 5;
    })
    .await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.delegate("d1", &[("m", "spotify_play", r#"{"query":"jazz"}"#)]);
        assert_eq!(service.until_output("m").await["deferred"], true);
        service.answer_with("d1", &[]);
        service.say("Here is some jazz.", 300);
    })
    .await;
    assert_eq!(car.h.music.plays.load(Ordering::SeqCst), 1);
    assert_eq!(car.log().last(), Some(&"close"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_time_limit_ends_an_endless_reply_and_closes_the_car_first() {
    let mut car = car(Start::Accept, &[(200, false), (500, true)], |cfg| {
        cfg.assistant.max_session_s = 3;
    })
    .await;
    let started = Instant::now();
    let closes = Arc::clone(&car.h.closes);
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            while service.all("session.close").is_empty() {
                service.say("and", 100);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert_eq!(closes.load(Ordering::SeqCst), 1, "the car waited");
        })
        .await;
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(3) && took < Duration::from_millis(4_500));
    assert!(events.iter().any(|e| is_error_with(e, "time limit")));
    assert!(car.log().ends_with(&["flush", "close"]), "{:?}", car.log());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_cancel_and_shutdown_end_the_reply() {
    for what in ["call", "cancel", "shutdown"] {
        let mut car = car(Start::Accept, &[(200, false), (500, true)], |_| {}).await;
        let mut watcher = car.h.events.subscribe();
        let calls = Arc::clone(&car.h.calls);
        let stop = car.shutdown_handle.take().unwrap();
        car.drive(|service, triggers| async move {
            service.until_voice(440).await;
            service.delegate("d1", &[("m", "spotify_play", r#"{"query":"jazz"}"#)]);
            service.say("A long story.", 1_000);
            assert!(
                wait_for(&mut watcher, Duration::from_secs(5), |e| {
                    is_phase(e, AssistantPhase::Speaking)
                })
                .await
            );
            service.until_output("m").await;
            let at = Instant::now();
            match what {
                "cancel" => triggers.send(VoiceTrigger::Cancel).await.unwrap(),
                "shutdown" => stop.trigger(),
                _ => {
                    calls.send_replace(CallState {
                        status: CallStatus::Incoming,
                        ..CallState::default()
                    });
                }
            }
            service.until_count("session.close", 1).await;
            assert!(at.elapsed() < Duration::from_millis(500), "{what}");
        })
        .await;
        assert_eq!(car.h.music.plays.load(Ordering::SeqCst), 0, "{what}");
        assert_eq!(car.h.closes.load(Ordering::SeqCst), 1, "{what}");
        assert!(car.log().ends_with(&["flush", "close"]), "{what}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silence_ends_the_session() {
    // Nobody speaks at all.
    let mut car = car(Start::Accept, &[], |cfg| {
        cfg.assistant.no_speech_timeout_ms = 1_000;
    })
    .await;
    let started = Instant::now();
    let events = car.drive(|_, _| async {}).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(!ui(&events, |s| s.phase == AssistantPhase::Error));

    // And after an answered turn with follow-ups left.
    let mut car = self::car(Start::Accept, &[(200, false), (500, true)], |cfg| {
        cfg.assistant.max_followups = 5;
    })
    .await;
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            service.say("Hello.", 200);
            service.until_count("session.input_audio.unmute", 1).await;
        })
        .await;
    assert!(!ui(&events, |s| s.phase == AssistantPhase::Error));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endless_tool_rounds_and_endless_held_audio_are_cut_off() {
    let mut car = car(Start::Accept, &[(200, false), (500, true)], |cfg| {
        cfg.assistant.responses.max_tool_rounds = 2;
        cfg.assistant.live.fallback_to_pipeline = false;
    })
    .await;
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            tokio::time::sleep(Duration::from_millis(900)).await;
            for (i, id) in ["a", "b", "c", "d"].iter().enumerate() {
                service.answer_with("d1", &[(id, "navigation_status", "{}")]);
                let output = service.until_output(id).await;
                assert_eq!(output["ok"], json!(i < 2), "{output}");
                service.until_count("response.create", i + 1).await;
            }
            service.answer_with("d1", &[("e", "navigation_status", "{}")]);
        })
        .await;
    assert!(events.iter().any(|e| is_error_with(e, "went wrong")));
    assert_eq!(*car.h.tool_log.lock().unwrap(), ["status", "status"]);

    let mut car = self::car(Start::Accept, &[(200, false), (500, true)], |cfg| {
        cfg.assistant.vad.end_silence_ms = 10_000;
        cfg.assistant.live.fallback_to_pipeline = false;
    })
    .await;
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            service.say("blah", 61_000);
        })
        .await;
    assert!(events.iter().any(|e| is_error_with(e, "went wrong")));
    assert_eq!(car.heard_ms(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_realtime_setting_uses_the_pipeline_without_a_message() {
    install_crypto();
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut h, _, _) = assistant_with_key_file(Mock::default(), dir.path()).await;
    let mut cfg = (*h.cfg).clone();
    cfg.assistant.backend = AssistantBackend::Realtime;
    h.cfg = Arc::new(cfg);
    let mut events = h.events.subscribe();
    let mut done = h.events.subscribe();
    let assistant =
        Assistant::new(Arc::clone(&h.cfg), h.deps.clone()).with_host_policy(loopback_policy());
    let (triggers, rx) = mpsc::channel(8);
    let (stop, shutdown) = ShutdownHandle::new();
    let run = tokio::spawn(assistant.run(rx, shutdown));
    triggers.send(VoiceTrigger::Activate).await.unwrap();
    assert!(
        wait_for(&mut done, Duration::from_secs(20), |e| {
            matches!(e, CoreEvent::MediaInterrupted(false))
        })
        .await
    );
    stop.trigger();
    run.await.unwrap().unwrap();
    assert_eq!(h.music.pauses.load(Ordering::SeqCst), 1);
    let told = |e: &CoreEvent| matches!(e, CoreEvent::Toast { .. });
    assert!(!drain(&mut events).iter().any(told));
}

/// Long enough for a turn end after 600 ms to be noticed.
const TAKEN: Duration = Duration::from_millis(850);

fn count(log: &[&str], what: &str) -> usize {
    log.iter().filter(|e| **e == what).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_in_parts_around_a_tool_call_is_one_reply() {
    let mut car = car(Start::Accept, &[(200, false), (500, true)], |_| {}).await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.hears("How far is it?");
        tokio::time::sleep(TAKEN).await;
        service.say("One moment.", 300);
        service.delegate("d1", &[("look", "navigation_status", "{}")]);
        service.until_output("look").await;
        // The model thinks, and its answer takes a moment to be spoken: both longer than the
        // gap that ends a reply.
        tokio::time::sleep(Duration::from_millis(900)).await;
        service.answer_with("d1", &[]);
        tokio::time::sleep(Duration::from_millis(900)).await;
        service.say("Ten miles.", 500);
    })
    .await;
    let heard = car.heard_ms();
    assert!((780..=800).contains(&heard), "heard {heard} ms");
    let log = car.log();
    assert_eq!(count(&log, "speaking"), 1, "{log:?}");
    assert_eq!(count(&log, "listening"), 1, "{log:?}");
    assert_eq!(car.service.all("session.input_audio.mute").len(), 1);
    assert_eq!(car.service.all("session.input_audio.unmute").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_wait_between_two_parts_gives_the_microphone_back() {
    let mic = [(200, false), (500, true), (7_500, false), (500, true)];
    let mut car = car(Start::Accept, &mic, |_| {}).await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.hears("Pause the music.");
        tokio::time::sleep(TAKEN).await;
        service.say("One moment.", 300);
        service.hand_over("d1");
        // The work goes on, and the user has had enough of it.
        service.until_voice(900).await;
        service.hears("Never mind.");
        service.answer_with("d1", &[("act", "spotify_pause", "{}")]);
        let output = service.until_output("act").await;
        assert_eq!(output["user_said"], "Never mind.", "{output}");
        service.answer_with("d1", &[]);
        service.say("All right.", 300);
    })
    .await;
    assert_eq!(car.pauses(), 0);
    assert!(car.heard_ms() >= 580);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn noise_neither_blocks_nor_drops_an_answer_nor_keeps_the_session_open() {
    let mock = Mock {
        mic: Some(vec![(200, false), (500, true)]),
        // After the turn has been taken.
        noise_from_ms: Some(1_500),
        ..Mock::default()
    };
    let mut car = car_with(Start::Accept, mock, |cfg| {
        cfg.assistant.max_followups = 5;
        cfg.assistant.idle_close_s = 2;
    })
    .await;
    let started = Instant::now();
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            service.hears("Pause the music.");
            service.hand_over("d1");
            // The detector is in the middle of "speech" by then.
            tokio::time::sleep(Duration::from_millis(1_600)).await;
            let at = Instant::now();
            service.answer_with("d1", &[("act", "spotify_pause", "{}")]);
            assert_eq!(service.until_output("act").await["ok"], true);
            service.answer_with("d1", &[]);
            tokio::time::sleep(Duration::from_millis(300)).await;
            service.say("Paused.", 600);
            service.until_count("session.input_audio.unmute", 1).await;
            assert!(at.elapsed() < Duration::from_secs(4), "{:?}", at.elapsed());
        })
        .await;
    assert_eq!(car.pauses(), 1);
    let heard = car.heard_ms();
    assert!((580..=600).contains(&heard), "heard {heard} ms");
    assert!(car.service.all("session.instructions.append").is_empty());
    assert!(!ui(&events, |s| s.phase == AssistantPhase::Error));
    let took = started.elapsed();
    assert!(took < Duration::from_secs(12), "open for {took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_request_is_answered_in_a_car_that_is_never_quiet() {
    let mock = Mock {
        mic: Some(vec![(200, false), (500, true), (5_500, false), (500, true)]),
        noise_from_ms: Some(700),
        ..Mock::default()
    };
    let mut car = car_with(Start::Accept, mock, |cfg| {
        cfg.assistant.max_followups = 1;
        cfg.assistant.idle_close_s = 8;
    })
    .await;
    let log = Arc::clone(&car.h.log);
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.hears("Hello.");
        service.say("Hi.", 300);
        service.until_count("session.input_audio.unmute", 1).await;
        service.until_voice(900).await;
        service.hears("How are you?");
        let at = Instant::now();
        service.say("Fine.", 400);
        service
            .until("the second reply", |_| {
                count(&log.lock().unwrap(), "speaking") == 2
            })
            .await;
        assert!(at.elapsed() < Duration::from_secs(4), "{:?}", at.elapsed());
    })
    .await;
    let heard = car.heard_ms();
    assert!((680..=700).contains(&heard), "heard {heard} ms");
    assert_eq!(count(&car.log(), "speaking"), 2);
    assert!(car.service.all("session.instructions.append").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_that_stops_working_is_noticed_in_a_noisy_car() {
    let mock = Mock {
        mic: Some(vec![(200, false), (500, true)]),
        noise_from_ms: Some(1_500),
        ..Mock::default()
    };
    let mut car = car_with(Start::Accept, mock, |cfg| {
        cfg.assistant.think_timeout_ms = 3_000;
        cfg.assistant.live.fallback_to_pipeline = false;
    })
    .await;
    let started = Instant::now();
    let events = car
        .drive(|service, _| async move {
            service.until_voice(440).await;
            service.hears("Pause the music.");
            service.hand_over("d1");
        })
        .await;
    assert!(ui(&events, |s| s.phase == AssistantPhase::Error));
    let took = started.elapsed();
    assert!(took < Duration::from_secs(8), "noticed after {took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_words_while_the_assistant_thinks_can_change_what_it_does() {
    const VOLUME: (&str, &str, &str) = ("new", "spotify_set_volume", r#"{"percent":40}"#);
    // What he says, whether the pause is still wanted, and whether he wants something new.
    for (words, still, new) in [
        ("And the volume to forty.", true, true),
        ("No, the volume to forty.", false, true),
        ("Never mind.", false, false),
    ] {
        let mic = [(200, false), (500, true), (1_000, false), (500, true)];
        let mut car = car(Start::Accept, &mic, |_| {}).await;
        car.drive(|service, _| async move {
            service.until_voice(440).await;
            service.hears("Pause the music.");
            service.hand_over("d1");
            // He speaks up after his turn was taken. The model hears it, and the call it makes
            // without knowing his words yet is not carried out.
            service.until_voice(900).await;
            service.hears(words);
            service.answer_with("d1", &[("act", "spotify_pause", "{}")]);
            let output = service.until_output("act").await;
            assert_eq!(output["kind"], "user_spoke_again", "{output}");
            assert_eq!(output["user_said"], words);
            service.until_count("response.create", 1).await;
            // Now it knows, and decides.
            if still {
                service.answer_with("d1", &[("again", "spotify_pause", "{}")]);
                assert_eq!(service.until_output("again").await["ok"], true);
            }
            service.answer_with("d1", &[]);
            if new {
                service.delegate("d2", &[VOLUME]);
                assert_eq!(service.until_output("new").await["ok"], true);
                service.answer_with("d2", &[]);
            }
            service.say("Okay.", 300);
        })
        .await;
        assert_eq!(car.pauses(), u32::from(still), "{words}");
        let volumes = car.h.music.volumes.load(Ordering::SeqCst);
        assert_eq!(volumes, u32::from(new), "{words}");
        assert!(car.heard_ms() >= 280, "{words}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn words_too_quiet_for_the_detector_change_what_it_does_too() {
    let mut car = car(Start::Accept, &[(200, false), (500, true)], |_| {}).await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.hears("Pause the music.");
        service.hand_over("d1");
        tokio::time::sleep(Duration::from_millis(2_600)).await;
        service.hears("No, leave it.");
        service.answer_with("d1", &[("act", "spotify_pause", "{}")]);
        let output = service.until_output("act").await;
        assert_eq!(output["user_said"], "No, leave it.", "{output}");
        service.answer_with("d1", &[]);
        service.say("Okay.", 300);
    })
    .await;
    assert_eq!(car.pauses(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_added_while_the_first_is_answered_gets_its_answer_too() {
    let mic = [(200, false), (500, true), (1_000, false), (500, true)];
    let mut car = car(Start::Accept, &mic, |cfg| {
        cfg.assistant.max_followups = 1;
    })
    .await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.hears("How far is it?");
        // The answer comes in the middle of the next request.
        service.until_voice(750).await;
        service.hears("And how warm is it?");
        service.say("Ten miles.", 300);
        service.until_count("session.input_audio.unmute", 1).await;
        tokio::time::sleep(Duration::from_millis(1_800)).await;
        service.say("Seventy degrees.", 400);
    })
    .await;
    let heard = car.heard_ms();
    assert!((680..=700).contains(&heard), "heard {heard} ms");
    assert!(car.service.all("session.instructions.append").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_press_listens_again_in_the_same_session_even_after_the_last_follow_up() {
    for speaking in [true, false] {
        let mic = [(200, false), (500, true), (2_500, false), (500, true)];
        let mut car = car(Start::Accept, &mic, |cfg| {
            cfg.assistant.max_followups = 0;
            cfg.assistant.idle_close_s = 5;
        })
        .await;
        let log = Arc::clone(&car.h.log);
        car.drive(|service, triggers| async move {
            service.until_voice(440).await;
            service.hears("Tell me a story.");
            tokio::time::sleep(TAKEN).await;
            if speaking {
                service.say("Once upon a time", 2_000);
            } else {
                service.hand_over("d1");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(log.lock().unwrap().contains(&"speaking"), speaking);
            let at = Instant::now();
            triggers.send(VoiceTrigger::Activate).await.unwrap();
            service
                .until("silence", |_| log.lock().unwrap().contains(&"flush"))
                .await;
            assert!(at.elapsed() < Duration::from_millis(200));
            service.until_voice(900).await;
            assert!(!log.lock().unwrap().contains(&"close"));
            service.hears("Never mind.");
            service.say("Okay.", 300);
        })
        .await;
        let log = car.log();
        assert_eq!(count(&log, "speaking"), 1 + usize::from(speaking));
        assert!(car.heard_ms() >= 280);
        assert_eq!(car.service.connections.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_packet_makes_no_gap_and_a_short_reply_is_not_kept() {
    let mock = Mock {
        mic: Some(vec![(200, false), (500, true)]),
        slow_speaker: true,
        ..Mock::default()
    };
    let mut car = car_with(Start::Accept, mock, |_| {}).await;
    let (_, nothing) = mpsc::unbounded_channel();
    let mut speaker = std::mem::replace(&mut car.h.speaker, nothing);
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.hears("Hello.");
        tokio::time::sleep(TAKEN).await;
        // By the clock and on a thread of its own: pauses one after the other each end a
        // little late, and that adds up to more than the cushion has left.
        let talker = tokio::task::spawn_blocking({
            let service = Arc::clone(&service);
            move || {
                let start = Instant::now();
                // At the speed of speech, but the second and the sixth packet are late.
                for at in [0, 250, 300, 400, 500, 750, 800, 900] {
                    let at = start + Duration::from_millis(at);
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                    service.say("la", 100);
                }
            }
        });
        let mut played = 0;
        let mut empty_at: Option<Instant> = None;
        while played < 16 * 790 {
            let chunk = speaker.recv().await.expect("reply audio");
            let now = Instant::now();
            let from = empty_at.unwrap_or(now);
            assert!(now <= from, "a gap of {:?} after {played}", now - from);
            played += chunk.samples.len();
            empty_at = Some(from + Duration::from_micros(chunk.samples.len() as u64 * 1_000 / 16));
        }
        talker.await.unwrap();
        // Shorter than the cushion.
        service.until_count("session.input_audio.unmute", 1).await;
        service.say("Bye.", 100);
        let said = Instant::now();
        speaker.recv().await.expect("the short reply");
        assert!(said.elapsed() < Duration::from_millis(600));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_road_report_needs_a_yes_to_that_report() {
    const YES: &str = r#"{"kind":"police","confirmed":true}"#;
    const OTHER: &str = r#"{"kind":"crash","confirmed":true}"#;
    for (answer, confirms, sent) in [
        ("Yes.", YES, &["police"][..]),
        ("No.", YES, &[]),
        ("Yes.", OTHER, &[]),
    ] {
        let mic = [(200, false), (500, true), (4_000, false), (500, true)];
        let mut car = car(Start::Accept, &mic, |cfg| {
            cfg.assistant.max_followups = 1;
            cfg.assistant.idle_close_s = 6;
        })
        .await;
        let log = Arc::clone(&car.h.tool_log);
        car.drive(|service, _| async move {
            service.until_voice(440).await;
            service.hears("Report police.");
            let ask = r#"{"kind":"police"}"#;
            service.delegate("d1", &[("ask", "report_road", ask)]);
            let asked = service.until_output("ask").await;
            assert_eq!(asked["needs_confirmation"], true, "{asked}");
            // The model may not say yes itself.
            service.answer_with("d1", &[("cheat", "report_road", YES)]);
            service.until_output("cheat").await;
            assert!(log.lock().unwrap().is_empty());
            service.answer_with("d1", &[]);
            service.say("Report police here?", 300);
            service.until_voice(900).await;
            service.hears(answer);
            service.delegate("d2", &[("second", "report_road", confirms)]);
            let output = service.until_output("second").await;
            let key = ["needs_confirmation", "reported"][sent.len()];
            assert!(!output[key].is_null(), "{answer}: {output}");
            // Once sent, the yes is used up.
            service.answer_with("d2", &[("third", "report_road", confirms)]);
            let output = service.until_output("third").await;
            assert_eq!(output["needs_confirmation"], true, "{output}");
            service.answer_with("d2", &[]);
            service.say("All right.", 200);
        })
        .await;
        assert_eq!(*car.h.tool_log.lock().unwrap(), sent, "{answer} {confirms}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_words_hold_back_a_stop_but_not_a_look_at_the_trip() {
    let mic = [(200, false), (500, true), (1_000, false), (500, true)];
    let mut car = car(Start::Accept, &mic, |_| {}).await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.hears("How long is it, and stop at the lake.");
        service.hand_over("d1");
        service.until_voice(900).await;
        service.hears("No, no stop.");
        let stop = r#"{"place":"the lake"}"#;
        service.answer_with(
            "d1",
            &[("look", "trip_progress", "{}"), ("act", "add_stop", stop)],
        );
        assert_eq!(service.until_output("look").await["minutes_left"], 12);
        let output = service.until_output("act").await;
        assert_eq!(output["kind"], "user_spoke_again", "{output}");
        service.answer_with("d1", &[]);
        service.say("Twelve minutes.", 300);
    })
    .await;
    assert_eq!(*car.h.tool_log.lock().unwrap(), ["progress"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_navigation_action_outlasts_the_wait_for_the_model() {
    let mock = Mock {
        mic: Some(vec![(200, false), (500, true)]),
        lookup_ms: 2_500,
        ..Mock::default()
    };
    let mut car = car_with(Start::Accept, mock, |cfg| {
        cfg.assistant.think_timeout_ms = 1_500;
        cfg.assistant.tools.default_timeout_ms = 500;
    })
    .await;
    car.drive(|service, _| async move {
        service.until_voice(440).await;
        service.hears("Stop at the lake.");
        service.delegate("d1", &[("act", "add_stop", r#"{"place":"the lake"}"#)]);
        assert_eq!(service.until_output("act").await["added"], true);
        service.answer_with("d1", &[]);
        service.say("Added.", 300);
    })
    .await;
    assert_eq!(*car.h.tool_log.lock().unwrap(), ["stop"]);
    assert_eq!(car.pipeline_requests(), 0);
}
