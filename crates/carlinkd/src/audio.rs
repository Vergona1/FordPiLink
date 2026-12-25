//! Sound from the local audio graph to the car: apps, prompts and ringtone.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carlink_core::{AudioFormat, LocalAudio, PcmChunk, ServiceError, ServiceResult, Shutdown};
use carlink_media::audio::{DropCounter, Gate, SilenceGate};
use tokio::sync::mpsc;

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

/// Captures `sink` into `out` until shutdown. PipeWire may come later than the
/// daemon and may restart, so an ended capture is opened again.
pub async fn pump(
    graph: Arc<dyn LocalAudio>,
    sink: String,
    silence_gate_ms: u32,
    out: mpsc::Sender<PcmChunk>,
    mut shutdown: Shutdown,
) {
    let mut pause = RETRY.0;
    let mut told = false;
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            got = capture(graph.as_ref(), &sink, silence_gate_ms, &out) => match got {
                Ok(true) => {
                    tracing::info!(sink, "audio capture ended; opening it again");
                    pause = RETRY.0;
                    told = false;
                }
                Ok(false) => {}
                Err(e) if !told => {
                    tracing::warn!(sink, error = %e, "no audio capture yet; trying again");
                    told = true;
                }
                Err(e) => tracing::debug!(sink, error = %e, "still no audio capture"),
            }
        }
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
) -> ServiceResult<bool> {
    let mut chunks = graph.capture(sink, AudioFormat::MEDIA).await?;
    let mut gate = SilenceGate::new(silence_gate_ms);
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
    async fn a_capture_that_ends_is_opened_again_and_long_silence_is_not_sent() {
        let first = vec![chunk(1), chunk(0), chunk(0), chunk(0)];
        let graph = Arc::new(Scripted(Mutex::new(vec![vec![chunk(2)], first])));
        let (tx, mut rx) = mpsc::channel(16);
        let (stop, shutdown) = carlink_core::ShutdownHandle::new();
        let task = tokio::spawn(pump(graph, "s".into(), 30, tx, shutdown));
        let mut got = Vec::new();
        for _ in 0..4 {
            got.push(rx.recv().await.unwrap().samples[0]);
        }
        // The third silent block closes the 30 ms gate.
        assert_eq!(got, [1, 0, 0, 2]);
        stop.trigger();
        task.await.unwrap();
    }
}
