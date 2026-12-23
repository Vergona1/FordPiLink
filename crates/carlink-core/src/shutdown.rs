//! Cooperative shutdown signal shared by every long-running task.

use tokio::sync::watch;

/// Owner side: dropping it or calling [`ShutdownHandle::trigger`] stops all tasks.
#[derive(Debug)]
pub struct ShutdownHandle {
    tx: watch::Sender<bool>,
}

/// Task side: cheap to clone, awaited in `select!` loops.
#[derive(Debug, Clone)]
pub struct Shutdown {
    rx: watch::Receiver<bool>,
}

impl ShutdownHandle {
    /// Creates a handle and its first listener.
    pub fn new() -> (Self, Shutdown) {
        let (tx, rx) = watch::channel(false);
        (Self { tx }, Shutdown { rx })
    }

    /// Asks every listener to stop. Idempotent.
    pub fn trigger(&self) {
        self.tx.send_replace(true);
    }

    /// A new listener.
    pub fn listener(&self) -> Shutdown {
        Shutdown {
            rx: self.tx.subscribe(),
        }
    }
}

impl Shutdown {
    /// A listener that never fires (tests, tools).
    pub fn never() -> Self {
        let (tx, rx) = watch::channel(false);
        // Keep the sender alive forever so `wait` stays pending.
        std::mem::forget(tx);
        Self { rx }
    }

    /// `true` once shutdown was requested or the handle was dropped.
    pub fn is_triggered(&self) -> bool {
        *self.rx.borrow() || self.rx.has_changed().is_err()
    }

    /// Resolves when shutdown is requested or the handle is dropped.
    pub async fn wait(&mut self) {
        loop {
            if *self.rx.borrow_and_update() {
                return;
            }
            if self.rx.changed().await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn trigger_wakes_all_listeners() {
        let (handle, mut a) = ShutdownHandle::new();
        let mut b = handle.listener();
        assert!(!a.is_triggered());
        handle.trigger();
        a.wait().await;
        b.wait().await;
        assert!(b.is_triggered());
    }

    #[tokio::test]
    async fn dropping_the_handle_counts_as_shutdown() {
        let (handle, mut a) = ShutdownHandle::new();
        drop(handle);
        a.wait().await;
        assert!(a.is_triggered());
    }

    #[tokio::test]
    async fn never_stays_pending() {
        let mut s = Shutdown::never();
        let waited = tokio::time::timeout(std::time::Duration::from_millis(20), s.wait()).await;
        assert!(waited.is_err());
    }
}
