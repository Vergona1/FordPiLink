//! The sending side of a conversation socket.
//!
//! A mobile link that drops out leaves the socket buffer full, and a plain send then blocks until
//! the link is back or declared dead. A conversation must notice a call, a press and a shutdown
//! meanwhile, so it only queues its messages; a task writes them.

use futures_util::{Sink, SinkExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use super::send_frame;
use crate::AssistantError;

type WsError = tokio_tungstenite::tungstenite::Error;

/// Messages waiting for the socket. Microphone frames are 20 ms, so this outlasts the time after
/// which a blocked send counts as a lost connection.
const QUEUE: usize = 512;

/// Places kept free for everything that is not microphone audio.
const RESERVED: usize = 64;

/// Queue and writer task of one socket.
pub(super) struct Outbox {
    /// Taken only by [`close`](Self::close).
    tx: Option<mpsc::Sender<Message>>,
    /// Taken once it has ended.
    writer: Option<JoinHandle<Result<(), AssistantError>>>,
}

impl Outbox {
    pub(super) fn spawn<S>(mut sink: S) -> Self
    where
        S: Sink<Message, Error = WsError> + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::channel::<Message>(QUEUE);
        let writer = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                send_frame(&mut sink, message).await?;
            }
            let _ = sink.close().await;
            Ok(())
        });
        Self {
            tx: Some(tx),
            writer: Some(writer),
        }
    }

    /// Queues a message. A socket that has failed is reported by [`failed`](Self::failed), after
    /// what the service still had to say has been read.
    pub(super) fn send(&self, message: Message) -> Result<(), AssistantError> {
        match self.tx.as_ref().map(|tx| tx.try_send(message)) {
            Some(Err(mpsc::error::TrySendError::Full(_))) => Err(lost()),
            _ => Ok(()),
        }
    }

    pub(super) fn room(&self) -> Room {
        Room(self.tx.clone())
    }

    /// Resolves when the socket cannot be written any more. Cancelling it loses nothing.
    pub(super) async fn failed(&mut self) -> AssistantError {
        let Some(writer) = &mut self.writer else {
            return lost();
        };
        let ended = writer.await;
        self.writer = None;
        match ended {
            Ok(Err(error)) => error,
            _ => lost(),
        }
    }

    /// Writes what is queued and closes the socket. The caller bounds the time.
    pub(super) async fn close(mut self) {
        self.tx = None;
        if let Some(writer) = &mut self.writer {
            let _ = writer.await;
            self.writer = None;
        }
    }
}

impl Drop for Outbox {
    fn drop(&mut self) {
        if let Some(writer) = &self.writer {
            writer.abort();
        }
    }
}

/// Tells when microphone audio may be queued. Drop it before closing the socket.
pub(crate) struct Room(Option<mpsc::Sender<Message>>);

impl Room {
    /// Waits for room. Also resolves when the socket has failed: the audio is then dropped.
    pub(crate) async fn ready(&self) {
        if let Some(tx) = &self.0 {
            let _ = tx.reserve_many(RESERVED).await;
        }
    }
}

fn lost() -> AssistantError {
    AssistantError::Network("connection lost".into())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn frame() -> Message {
        Message::Text("x".into())
    }

    /// A link that is down: nothing is ever written.
    fn stuck() -> impl Sink<Message, Error = WsError> + Unpin + Send + 'static {
        Box::pin(futures_util::sink::unfold((), |(), _: Message| {
            std::future::pending::<Result<(), WsError>>()
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn a_dead_link_never_blocks_the_sender_and_is_reported() {
        let mut out = Outbox::spawn(stuck());
        let started = tokio::time::Instant::now();
        // Five seconds of microphone frames, until the blocked send counts as lost.
        for _ in 0..250 {
            out.send(frame()).expect("queued");
        }
        assert_eq!(started.elapsed(), Duration::ZERO);
        let error = out.failed().await;
        assert!(matches!(&error, AssistantError::Network(m) if m == "connection lost"));
        assert!(started.elapsed() >= Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(6));
        // Asking again is harmless, and so is sending.
        assert!(matches!(out.failed().await, AssistantError::Network(_)));
        out.send(frame()).expect("dropped");
    }

    #[tokio::test(start_paused = true)]
    async fn audio_waits_for_room_and_leaves_some_for_commands() {
        let out = Outbox::spawn(stuck());
        let room = out.room();
        let mut queued = 0;
        while tokio::time::timeout(Duration::from_millis(1), room.ready())
            .await
            .is_ok()
        {
            out.send(frame()).expect("queued");
            queued += 1;
            assert!(queued <= QUEUE, "audio was never held back");
        }
        assert!(queued >= QUEUE - RESERVED, "{queued}");
        for _ in 0..RESERVED - 1 {
            out.send(frame()).expect("room for commands");
        }
    }

    #[tokio::test]
    async fn closing_writes_what_is_queued_first() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = futures_util::sink::unfold(tx, |tx, m: Message| async move {
            let _ = tx.send(m);
            Ok::<_, WsError>(tx)
        });
        let out = Outbox::spawn(Box::pin(sink));
        for _ in 0..10 {
            out.send(frame()).expect("queued");
        }
        out.close().await;
        let mut written = 0;
        while rx.try_recv().is_ok() {
            written += 1;
        }
        assert_eq!(written, 10);
    }
}
