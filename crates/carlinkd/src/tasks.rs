//! Tasks the daemon cannot do without.
//!
//! Such a task owns channels that exist once, so it cannot simply start again.
//! When one panics or ends before the daemon stops, the daemon ends in the
//! regular way (the car gets its USB port back) and systemd starts it anew.
//! Tasks that can start from nothing use [`carlink_core::task::keep_running`].

use std::fmt::Display;
use std::future::{Future, poll_fn};
use std::sync::Arc;

use carlink_core::Shutdown;
use carlink_core::task::catch;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::watchdog::Vitals;

/// Starts and watches tasks.
pub struct Tasks {
    stop: Shutdown,
    vitals: Arc<Vitals>,
    lost: mpsc::UnboundedSender<String>,
}

impl Tasks {
    /// The receiver gets one line for each task that was lost.
    pub fn new(stop: Shutdown, vitals: Arc<Vitals>) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (lost, lines) = mpsc::unbounded_channel();
        (Self { stop, vitals, lost }, lines)
    }

    /// Runs `run`, which must not end before the daemon stops.
    pub fn needed(
        &self,
        name: &'static str,
        run: impl Future<Output = ()> + Send + 'static,
    ) -> JoinHandle<()> {
        self.service(name, async move {
            run.await;
            Ok::<_, std::convert::Infallible>(())
        })
    }

    /// The same for a service that can fail.
    pub fn service<E: Display + Send + 'static>(
        &self,
        name: &'static str,
        run: impl Future<Output = Result<(), E>> + Send + 'static,
    ) -> JoinHandle<()> {
        let (stop, lost) = (self.stop.clone(), self.lost.clone());
        let step = self.vitals.task(name);
        let mut run = Box::pin(run);
        let run = poll_fn(move |cx| step.run(|| run.as_mut().poll(cx)));
        tokio::spawn(async move {
            let why = match catch(run).await {
                Ok(Ok(())) if stop.is_triggered() => {
                    tracing::info!(service = name, "stopped");
                    return;
                }
                Ok(Ok(())) => "ended by itself".to_owned(),
                Ok(Err(e)) => format!("failed: {e}"),
                Err(_) => "panicked".to_owned(),
            };
            tracing::error!(service = name, "{why}");
            if !stop.is_triggered() {
                let _ = lost.send(format!("{name} {why}"));
            }
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use carlink_core::ShutdownHandle;

    #[tokio::test]
    async fn a_lost_task_is_reported_and_a_regular_stop_is_not() {
        let (stop, shutdown) = ShutdownHandle::new();
        let (tasks, mut lost) = Tasks::new(shutdown.clone(), Arc::default());
        tasks.needed("one", async { panic!("test") });
        assert_eq!(lost.recv().await.unwrap(), "one panicked");
        tasks.service("two", async { Err("no car") });
        assert_eq!(lost.recv().await.unwrap(), "two failed: no car");
        tasks.needed("three", async {});
        assert_eq!(lost.recv().await.unwrap(), "three ended by itself");

        let mut wait = shutdown.clone();
        let regular = tasks.needed("four", async move { wait.wait().await });
        stop.trigger();
        regular.await.unwrap();
        drop(tasks);
        assert_eq!(lost.recv().await, None);
    }
}
