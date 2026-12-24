//! Tells systemd that the daemon still moves (`WatchdogSec` of the unit).
//!
//! A daemon that hangs looks alive to systemd and dead to the car. So a beat is
//! sent only while the runtime works: every worker thread comes back from the
//! task it runs, a fresh task gets its turn, the state behind the car screen
//! can be read, and no main task sits in one step for long. When the beats stop
//! systemd kills the daemon and starts it again; the USB port is cleaned up at
//! that start, as after a crash.
//!
//! Slow work is no reason to stop: waiting (for the car, the network, a player)
//! is not a step, and the start has its own, long limit.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carlink_core::time::mono_ms;
use tokio::runtime::RuntimeMetrics;
use tokio::time::Instant;

/// One step of a task or a worker thread that takes this long counts as hung.
/// The slowest regular ones, small file writes, take well under a second.
const STUCK: Duration = Duration::from_secs(15);

/// Longest wait for a fresh task to run.
const ROUND_TRIP: Duration = Duration::from_secs(5);

/// Everything is wired after a second or two. A start that takes this long
/// waits for something that never comes.
const START_LIMIT: Duration = Duration::from_secs(300);

/// Sends notifications to systemd.
#[derive(Debug)]
pub struct Notifier {
    #[cfg(target_os = "linux")]
    socket: std::os::unix::net::UnixDatagram,
    /// The time after which systemd gives up on us.
    pub limit: Duration,
}

impl Notifier {
    /// `None` when systemd did not ask this process for beats.
    #[cfg(target_os = "linux")]
    pub fn from_env() -> Option<Self> {
        use std::os::unix::ffi::OsStrExt;
        let limit = limit(
            std::env::var("WATCHDOG_USEC").ok().as_deref(),
            std::env::var("WATCHDOG_PID").ok().as_deref(),
            std::process::id(),
        )?;
        let address = std::env::var_os("NOTIFY_SOCKET")?;
        let made = Self::connect(address.as_bytes(), limit);
        if let Err(e) = &made {
            eprintln!("carlinkd: no connection to the watchdog of systemd: {e}");
        }
        made.ok()
    }

    /// systemd is only on Linux.
    #[cfg(not(target_os = "linux"))]
    pub fn from_env() -> Option<Self> {
        let _ = limit(None, None, 0);
        None
    }

    /// `address` is a path, or an abstract name behind an `@`.
    #[cfg(target_os = "linux")]
    fn connect(address: &[u8], limit: Duration) -> std::io::Result<Self> {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        let to = match address {
            [b'@', name @ ..] => SocketAddr::from_abstract_name(name)?,
            path => SocketAddr::from_pathname(std::ffi::OsStr::from_bytes(path))?,
        };
        let socket = UnixDatagram::unbound()?;
        socket.connect_addr(&to)?;
        // A systemd that is busy must not hold up a worker thread.
        socket.set_nonblocking(true)?;
        Ok(Self { socket, limit })
    }

    /// One sign of life.
    pub fn beat(&self) {
        #[cfg(target_os = "linux")]
        if let Err(e) = self.socket.send(b"WATCHDOG=1") {
            tracing::warn!(error = %e, "a watchdog beat was not sent");
        }
    }
}

/// The time systemd gives, when the beats are asked of process `me`.
fn limit(usec: Option<&str>, pid: Option<&str>, me: u32) -> Option<Duration> {
    if pid.is_some_and(|pid| pid.parse() != Ok(me)) {
        return None;
    }
    let usec: u64 = usec?.parse().ok()?;
    (usec > 0).then(|| Duration::from_micros(usec))
}

/// What the main tasks and the start tell about themselves.
#[derive(Debug, Default)]
pub struct Vitals {
    up: AtomicBool,
    tasks: Mutex<Vec<Arc<Step>>>,
}

/// Whether a task is in the middle of a step.
#[derive(Debug)]
pub struct Step {
    name: &'static str,
    /// [`mono_ms`] plus one at the start of the step, 0 between two steps.
    since: AtomicU64,
}

impl Step {
    /// Runs one step of the task.
    pub fn run<T>(&self, step: impl FnOnce() -> T) -> T {
        self.since.store(mono_ms() + 1, Ordering::Relaxed);
        let out = step();
        self.since.store(0, Ordering::Relaxed);
        out
    }
}

impl Vitals {
    /// Watches one more task.
    pub fn task(&self, name: &'static str) -> Arc<Step> {
        let step = Arc::new(Step {
            name,
            since: AtomicU64::new(0),
        });
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(step.clone());
        step
    }

    /// The start is over.
    pub fn up(&self) {
        self.up.store(true, Ordering::Relaxed);
    }

    /// What hangs at `now_ms`, `running` after the start.
    fn stuck(&self, now_ms: u64, running: Duration) -> Option<String> {
        if !self.up.load(Ordering::Relaxed) && running > START_LIMIT {
            return Some("the start does not end".to_owned());
        }
        let tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        tasks.iter().find_map(|task| {
            let since = task.since.load(Ordering::Relaxed).checked_sub(1)?;
            let took = Duration::from_millis(now_ms.saturating_sub(since));
            (took > STUCK).then(|| format!("the task {:?} hangs", task.name))
        })
    }
}

/// Watches the worker threads of the runtime.
#[derive(Debug, Default)]
struct Workers {
    /// Park count, busy time and since when both are the same.
    seen: Vec<(u64, Duration, Instant)>,
}

impl Workers {
    fn stuck(&mut self, runtime: &RuntimeMetrics) -> Option<String> {
        let now = Instant::now();
        let mut out = None;
        for n in 0..runtime.num_workers() {
            let parks = runtime.worker_park_unpark_count(n);
            // Counted at least once in 61 tasks, also when it never rests.
            let busy = runtime.worker_total_busy_duration(n);
            match self.seen.get_mut(n) {
                // Odd: it sleeps and has nothing to do.
                Some((p, b, since)) if parks.is_multiple_of(2) && (*p, *b) == (parks, busy) => {
                    if now.duration_since(*since) > STUCK {
                        out = Some(format!("worker thread {n} hangs"));
                    }
                }
                Some(seen) => *seen = (parks, busy, now),
                None => self.seen.push((parks, busy, now)),
            }
        }
        out
    }
}

/// Sends beats while everything moves, for as long as the runtime lives: the
/// regular stop needs them too. `look` reads the shared state.
pub async fn run(
    notifier: Notifier,
    vitals: Arc<Vitals>,
    look: impl Fn() + Clone + Send + 'static,
) {
    let started = Instant::now();
    let runtime = tokio::runtime::Handle::current().metrics();
    let mut workers = Workers::default();
    let mut told = false;
    // Six chances for a beat in the time systemd gives.
    let mut tick = tokio::time::interval(notifier.limit / 6);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let turn = tokio::time::timeout(
            ROUND_TRIP,
            tokio::spawn({
                let look = look.clone();
                async move { look() }
            }),
        )
        .await;
        let stuck = workers
            .stuck(&runtime)
            .or_else(|| vitals.stuck(mono_ms(), started.elapsed()))
            .or_else(|| (!matches!(turn, Ok(Ok(())))).then(|| "a new task got no turn".to_owned()));
        match stuck {
            None => {
                if std::mem::take(&mut told) {
                    tracing::warn!("the daemon moves again");
                }
                notifier.beat();
            }
            Some(what) if !told => {
                told = true;
                tracing::error!("{what}; no more signs of life to systemd until it moves");
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn beats_are_only_for_the_process_that_systemd_means() {
        let second = Some("1000000");
        assert_eq!(limit(second, None, 7), Some(Duration::from_secs(1)));
        assert_eq!(limit(second, Some("7"), 7), Some(Duration::from_secs(1)));
        assert_eq!(limit(second, Some("8"), 7), None);
        assert_eq!(limit(None, None, 7), None);
        assert_eq!(limit(Some("0"), None, 7), None);
        assert_eq!(limit(Some("x"), None, 7), None);
    }

    #[test]
    fn a_long_step_and_an_endless_start_are_found_and_waiting_is_not() {
        let vitals = Vitals::default();
        let task = vitals.task("usb");
        let late = mono_ms() + 3_600_000;
        assert_eq!(vitals.stuck(late, Duration::from_secs(60)), None);
        assert!(vitals.stuck(late, START_LIMIT * 2).is_some());
        vitals.up();
        assert_eq!(vitals.stuck(late, START_LIMIT * 2), None);
        let during = task.run(|| {
            assert_eq!(vitals.stuck(mono_ms(), Duration::ZERO), None);
            vitals.stuck(late, Duration::ZERO)
        });
        assert!(during.unwrap().contains("usb"));
        assert_eq!(vitals.stuck(late, Duration::ZERO), None);
    }

    /// The time is real here: the runtime counts real time.
    #[test]
    fn a_worker_thread_that_never_comes_back_is_found() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let metrics = runtime.metrics();
        // As if the last look had been long ago.
        let age = |workers: &mut Workers| {
            for seen in &mut workers.seen {
                seen.2 = Instant::now().checked_sub(STUCK * 2).unwrap();
            }
        };
        runtime.block_on(async {
            let mut workers = Workers::default();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(workers.stuck(&metrics), None);
            age(&mut workers);
            assert_eq!(workers.stuck(&metrics), None, "idle is not stuck");

            // Busy all the time, but one task after the other.
            let (stop, stopped) = tokio::sync::watch::channel(false);
            for _ in 0..4 {
                let stopped = stopped.clone();
                tokio::spawn(async move {
                    while !*stopped.borrow() {
                        tokio::task::yield_now().await;
                    }
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(workers.stuck(&metrics), None);
            age(&mut workers);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(workers.stuck(&metrics), None, "busy is not stuck");
            stop.send_replace(true);

            let (free, blocked) = std::sync::mpsc::channel::<()>();
            tokio::spawn(async move {
                let _ = blocked.recv();
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(workers.stuck(&metrics), None, "not yet");
            age(&mut workers);
            assert!(workers.stuck(&metrics).is_some());
            drop(free);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(workers.stuck(&metrics), None, "it came back");
        });
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn beats_arrive_at_the_socket_of_systemd() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let systemd = tokio::net::UnixDatagram::bind(&path).unwrap();
        let notifier =
            Notifier::connect(path.as_os_str().as_bytes(), Duration::from_millis(300)).unwrap();
        let vitals = Arc::new(Vitals::default());
        let task = tokio::spawn(run(notifier, vitals, || {}));
        for _ in 0..3 {
            let mut buf = [0; 32];
            let n = systemd.recv(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"WATCHDOG=1");
        }
        task.abort();
    }
}
