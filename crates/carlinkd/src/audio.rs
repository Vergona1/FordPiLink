//! Sound from the local audio graph to the car: apps, prompts and ringtone.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carlink_core::patience::{Patience, Say};
use carlink_core::{AudioFormat, LocalAudio, PcmChunk, ServiceError, ServiceResult, Shutdown};
use carlink_media::audio::{DropCounter, Gate, SilenceGate};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

/// Nice value of the sound: before the picture and everything else.
const SOUND_NICE: i32 = -11;

/// A thread of its own for the sound on its way to the car. A packet that is 50 ms
/// late can be heard, and the two threads of the daemon do everything else. The
/// `pw-cat` programs that record are started here and get the same priority.
pub struct SoundThread {
    runtime: Handle,
    /// The thread ends with this.
    _stop: oneshot::Sender<()>,
}

impl SoundThread {
    pub fn start() -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();
        let (stop, stopped) = oneshot::channel::<()>();
        std::thread::Builder::new()
            .name("carlink-sound".into())
            .spawn(move || {
                carlink_media::priority::set_nice(SOUND_NICE, "sound");
                let _ = runtime.block_on(stopped);
            })?;
        Ok(Self {
            runtime: handle,
            _stop: stop,
        })
    }

    pub fn runtime(&self) -> &Handle {
        &self.runtime
    }
}

/// First and longest pause before a capture that ended is opened again.
const RETRY: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(5));

/// The silence gate of the alert sink. The pause of the ringtone must not close
/// it: the car's audio stream would be set up anew for every ring.
pub fn alert_gate_ms(silence_gate_ms: u32) -> u32 {
    const RING_PAUSE_MS: u32 = carlink_phone::audio::RING_OFF_MS as u32 + 500;
    match silence_gate_ms {
        0 => 0,
        ms => ms.max(RING_PAUSE_MS),
    }
}

/// PipeWire comes some seconds after the daemon: no trouble until it lasts this long.
const PATIENCE: Duration = Duration::from_secs(30);

/// A sink that was silent for this long is quiet, ms.
const QUIET_MS: u32 = 2_000;

/// Captures `sink` into `out` until shutdown. PipeWire may come later than the
/// daemon and may restart, so an ended capture is opened again. `sounds` tells
/// whether anything is heard.
pub async fn pump(
    graph: Arc<dyn LocalAudio>,
    sink: String,
    silence_gate_ms: u32,
    out: mpsc::Sender<PcmChunk>,
    sounds: Arc<AtomicBool>,
    mut shutdown: Shutdown,
) {
    let mut pause = RETRY.0;
    let mut patience = Patience::new(PATIENCE);
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            got = capture(graph.as_ref(), &sink, silence_gate_ms, &out, &sounds) => match got {
                Ok(true) => {
                    tracing::info!(sink, "audio capture ended; opening it again");
                    pause = RETRY.0;
                    patience.over();
                }
                Ok(false) => {}
                Err(e) => match patience.failed(false) {
                    Say::Info => tracing::info!(sink, error = %e, "no audio capture yet; trying again"),
                    Say::Warn => tracing::warn!(sink, error = %e, "no audio capture; trying again"),
                    Say::Quiet => tracing::debug!(sink, error = %e, "still no audio capture"),
                },
            }
        }
        sounds.store(false, Ordering::Relaxed);
        if out.is_closed() {
            return;
        }
        tokio::select! {
            () = shutdown.wait() => return,
            () = tokio::time::sleep(pause) => pause = (pause * 2).min(RETRY.1),
        }
    }
}

/// One capture; `true` when any block arrived.
async fn capture(
    graph: &dyn LocalAudio,
    sink: &str,
    silence_gate_ms: u32,
    out: &mpsc::Sender<PcmChunk>,
    sounds: &AtomicBool,
) -> ServiceResult<bool> {
    let mut chunks = graph.capture(sink, AudioFormat::MEDIA).await?;
    let mut gate = SilenceGate::new(silence_gate_ms);
    let mut ear = SilenceGate::new(QUIET_MS);
    let mut drops = DropCounter::new(Instant::now());
    let mut any = false;
    while let Some(chunk) = chunks.recv().await {
        any = true;
        if let Some(dropped) = drops.due(Instant::now()) {
            tracing::info!(
                sink,
                dropped,
                "sound for the car waits too long; blocks dropped"
            );
        }
        sounds.store(ear.observe(&chunk) == Gate::Open, Ordering::Relaxed);
        if gate.observe(&chunk) == Gate::Closed {
            continue;
        }
        match out.try_send(chunk) {
            Ok(()) => drops.passed(),
            // Late sound is worthless: when nobody reads fast enough it is dropped.
            Err(mpsc::error::TrySendError::Full(_)) => drops.dropped(),
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
    Ok(any)
}

/// Stands in when the audio settings cannot work, so that everything else runs.
pub struct NoAudio;

#[async_trait]
impl LocalAudio for NoAudio {
    async fn capture(&self, _: &str, _: AudioFormat) -> ServiceResult<mpsc::Receiver<PcmChunk>> {
        Err(ServiceError::unavailable("audio is not configured"))
    }

    async fn playback(&self, _: &str, _: AudioFormat) -> ServiceResult<mpsc::Sender<PcmChunk>> {
        Err(ServiceError::unavailable("audio is not configured"))
    }

    async fn find_nodes(&self, _: &str) -> ServiceResult<Vec<String>> {
        Err(ServiceError::unavailable("audio is not configured"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Hands out the prepared captures, last one first, then fails.
    struct Scripted(Mutex<Vec<Vec<PcmChunk>>>);

    #[async_trait]
    impl LocalAudio for Scripted {
        async fn capture(
            &self,
            _: &str,
            _: AudioFormat,
        ) -> ServiceResult<mpsc::Receiver<PcmChunk>> {
            let Some(chunks) = self.0.lock().unwrap().pop() else {
                return Err(ServiceError::unavailable("no PipeWire"));
            };
            let (tx, rx) = mpsc::channel(chunks.len().max(1));
            for chunk in chunks {
                tx.try_send(chunk).unwrap();
            }
            Ok(rx)
        }
        async fn playback(&self, _: &str, _: AudioFormat) -> ServiceResult<mpsc::Sender<PcmChunk>> {
            Err(ServiceError::unavailable("unused"))
        }
        async fn find_nodes(&self, _: &str) -> ServiceResult<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// 10 ms.
    fn chunk(sample: i16) -> PcmChunk {
        PcmChunk::new(AudioFormat::MEDIA, vec![sample; 960])
    }

    #[test]
    fn the_pause_between_two_rings_is_sent() {
        let mut ring = carlink_phone::audio::RingTone::new(48_000);
        let mut gate = SilenceGate::new(alert_gate_ms(3_000));
        // Two rings with their pauses, in blocks of 10 ms.
        for block in 0..1_200 {
            assert_eq!(gate.observe(&ring.next_chunk(480)), Gate::Open, "{block}");
        }
        assert_eq!(alert_gate_ms(0), 0, "0 means never");
        assert_eq!(alert_gate_ms(9_000), 9_000);
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_sink_sends_nothing_when_its_capture_opens() {
        let captured = vec![chunk(0), chunk(0), chunk(3)];
        let graph = Arc::new(Scripted(Mutex::new(vec![captured])));
        let (tx, mut rx) = mpsc::channel(16);
        let sounds = AtomicBool::new(false);
        let gate = alert_gate_ms(3_000);
        capture(graph.as_ref(), "s", gate, &tx, &sounds)
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap().samples[0], 3);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_sound_has_a_thread_of_its_own() {
        let sound = SoundThread::start().unwrap();
        let task = sound.runtime().spawn(async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            std::thread::current().name().map(str::to_owned)
        });
        // This thread is blocked meanwhile.
        std::thread::sleep(Duration::from_millis(200));
        assert!(task.is_finished());
        assert_eq!(task.await.unwrap().as_deref(), Some("carlink-sound"));
    }

    #[tokio::test]
    async fn silence_at_the_start_does_not_count_as_a_sound() {
        let graph = Scripted(Mutex::new(vec![vec![chunk(0); 5]]));
        let (tx, _rx) = mpsc::channel(16);
        let sounds = AtomicBool::new(false);
        capture(&graph, "s", 3_000, &tx, &sounds).await.unwrap();
        assert!(!sounds.load(Ordering::Relaxed));
    }

    #[tokio::test(start_paused = true)]
    async fn a_capture_that_ends_is_opened_again_and_long_silence_is_not_sent() {
        let first = vec![chunk(1), chunk(0), chunk(0), chunk(0)];
        let graph = Arc::new(Scripted(Mutex::new(vec![vec![chunk(2)], first])));
        let (tx, mut rx) = mpsc::channel(16);
        let (stop, shutdown) = carlink_core::ShutdownHandle::new();
        let sounds = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(pump(graph, "s".into(), 30, tx, sounds.clone(), shutdown));
        let mut got = Vec::new();
        for _ in 0..4 {
            got.push(rx.recv().await.unwrap().samples[0]);
        }
        // The third silent block closes the 30 ms gate.
        assert_eq!(got, [1, 0, 0, 2]);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!sounds.load(Ordering::Relaxed), "an ended capture is quiet");
        stop.trigger();
        task.await.unwrap();
    }
}
