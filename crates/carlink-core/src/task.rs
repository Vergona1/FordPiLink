//! Long-running tasks that survive a panic.
//!
//! Tokio drops a task that panics without a word, and whatever it did is gone
//! until the next start. Nobody in the truck can log in to the Pi to notice.

use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::task::Poll;
use std::time::Duration;

use tokio::time::Instant;

use crate::shutdown::Shutdown;

/// First and longest pause before a task that panicked starts again.
const RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));

/// A task that ran this long starts with the short pause again.
const STABLE: Duration = Duration::from_secs(120);

/// The future panicked. The panic hook has logged the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panicked;

/// Runs `run` and turns a panic into an error.
pub async fn catch<F: Future>(run: F) -> Result<F::Output, Panicked> {
    let mut run = Box::pin(run);
    // Not polled again after a panic, only dropped.
    poll_fn(
        move |cx| match catch_unwind(AssertUnwindSafe(|| run.as_mut().poll(cx))) {
            Ok(Poll::Ready(out)) => Poll::Ready(Ok(out)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(_) => Poll::Ready(Err(Panicked)),
        },
    )
    .await
}

/// Runs what `make` returns, and again after a pause each time it panics.
/// Returns when it ends by itself, or at shutdown.
///
/// Only for work that can start from nothing: `make` must be able to build
/// the future again with everything it needs.
pub async fn keep_running<F>(name: &'static str, mut stop: Shutdown, mut make: impl FnMut() -> F)
where
    F: Future<Output = ()>,
{
    let mut pause = RETRY.0;
    loop {
        let started = Instant::now();
        if catch(make()).await.is_ok() {
            return;
        }
        if started.elapsed() >= STABLE {
            pause = RETRY.0;
        }
        tracing::error!(
            task = name,
            pause_s = pause.as_secs(),
            "panicked; starting it again"
        );
        tokio::select! {
            () = stop.wait() => return,
            () = tokio::time::sleep(pause) => pause = (pause * 2).min(RETRY.1),
        }
    }
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;
    use crate::shutdown::ShutdownHandle;
    use std::cell::Cell;

    #[tokio::test]
    async fn a_panic_is_an_error_and_a_value_passes() {
        assert_eq!(catch(async { 7 }).await, Ok(7));
        let late: Result<(), Panicked> = catch(async {
            tokio::task::yield_now().await;
            panic!("test");
        })
        .await;
        assert_eq!(late, Err(Panicked));
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_that_panics_runs_again_with_growing_pauses() {
        let (_stop, shutdown) = ShutdownHandle::new();
        let runs = Cell::new(0);
        let started = Instant::now();
        keep_running("test", shutdown, || {
            runs.set(runs.get() + 1);
            let run = runs.get();
            async move { assert!(run > 3, "test") }
        })
        .await;
        assert_eq!(runs.get(), 4);
        assert_eq!(started.elapsed().as_secs(), 1 + 2 + 4);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_pause() {
        let (stop, shutdown) = ShutdownHandle::new();
        stop.trigger();
        let started = Instant::now();
        keep_running("test", shutdown, || async { panic!("test") }).await;
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
