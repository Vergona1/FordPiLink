//! Phone-book download decisions (spec 06 section 4.7), platform neutral.
//!
//! The obexd client on Linux (`linux::obex`) is a [`Source`]. When to read, how
//! long to wait for the service, what a failure means, when to try again, "is
//! the transfer finished" and "which file is one of ours" are decided here, so
//! they are tested without a bus.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::{Contact, ContactsRead, ServiceError, ServiceResult};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Delay between a phone connecting, or a call ending, and the read.
const SETTLE: Duration = Duration::from_secs(5);
/// How often the service is asked whether it can read phone books yet.
const OFFER_EVERY: Duration = Duration::from_secs(2);
/// Longest one read waits for the service.
const OFFER_WAIT: Duration = Duration::from_secs(30);
/// Reads in a row that found no service and are repeated soon. After them the
/// service is probably not installed and is asked for only now and then.
const NOT_READY_SOON: u32 = 3;
const NOT_READY_LATER: Duration = Duration::from_secs(10 * 60);

/// Why a phone book was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The phone-book service does not run or does not offer its client yet.
    ServiceNotReady,
    /// The phone answered "unauthorized" (OBEX 0x41).
    Refused,
    /// The phone answered "forbidden" (OBEX 0x43).
    SwitchOff,
    /// The phone turned the phone-book link down (errno 111).
    LinkTaken,
    /// No answer in time.
    Timeout,
    /// Anything else.
    Other,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ServiceNotReady => "the phone book service is not ready",
            Self::Refused => {
                "the phone refused; look at Sync Contacts for this device, with the phone unlocked"
            }
            Self::SwitchOff => "the phone forbids it; Sync Contacts may be off for this device",
            Self::LinkTaken => {
                "the phone turned the link down; another car kit may be reading its phone book"
            }
            Self::Timeout => "no answer in time",
            Self::Other => "failed",
        })
    }
}

impl Reason {
    /// Pauses in seconds before the first, second and third repeat. After the
    /// last one only the regular refresh or a new connection asks again: a
    /// phone that refuses is left in peace.
    const fn pauses_s(self) -> [u64; 3] {
        match self {
            Self::ServiceNotReady => [5, 5, 5],
            Self::LinkTaken => [30, 2 * 60, 10 * 60],
            Self::Refused | Self::SwitchOff => [60, 5 * 60, 30 * 60],
            Self::Timeout | Self::Other => [2 * 60, 10 * 60, 30 * 60],
        }
    }
}

/// Sorts a failed read by what the bus, obexd or the phone said.
pub fn reason(error: &ServiceError) -> Reason {
    let text = error.message();
    let has = |parts: &[&str]| parts.iter().any(|part| text.contains(part));
    if matches!(error, ServiceError::Unavailable(_))
        || has(&[
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.Spawn",
            "org.freedesktop.systemd1.",
            // The interface that opens sessions is missing.
            "org.bluez.obex.Client1",
        ])
    {
        Reason::ServiceNotReady
    } else if has(&["failed with 0x41"]) {
        Reason::Refused
    } else if has(&["failed with 0x43"]) {
        Reason::SwitchOff
    } else if has(&["(111)"]) {
        Reason::LinkTaken
    } else if matches!(error, ServiceError::Timeout(_))
        || has(&[
            "(110)",
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.Timeout",
        ])
    {
        Reason::Timeout
    } else {
        Reason::Other
    }
}

/// What may be logged of an error text: the D-Bus error name and the number at
/// the end. The rest can hold the address of the phone.
pub fn loggable(error: &ServiceError) -> String {
    let text = error.message();
    let name = text
        .split_whitespace()
        .next()
        .filter(|word| word.starts_with("org."))
        .map_or(error.kind(), |word| word.trim_end_matches(':'));
    let number = text.split_whitespace().last().filter(|word| {
        word.strip_prefix("0x")
            .or_else(|| word.strip_prefix('(')?.strip_suffix(')'))
            .is_some_and(|d| (1..=4).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    number.map_or_else(|| name.to_owned(), |number| format!("{name} {number}"))
}

/// How a read ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// There were contacts.
    Read,
    /// The phone answered with an empty book.
    Empty,
    /// Nothing was read.
    Failed(Reason),
}

impl From<Outcome> for ContactsRead {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Read => Self::Read,
            Outcome::Empty => Self::Empty,
            Outcome::Failed(Reason::ServiceNotReady) => Self::NotReady,
            Outcome::Failed(Reason::Refused) => Self::Refused,
            Outcome::Failed(Reason::SwitchOff) => Self::SwitchOff,
            Outcome::Failed(Reason::LinkTaken) => Self::LinkTaken,
            Outcome::Failed(Reason::Timeout) => Self::Timeout,
            Outcome::Failed(Reason::Other) => Self::Failed,
        }
    }
}

/// The reads of one connection that brought nothing, in a row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Tries {
    /// The phone was asked in vain.
    failures: u32,
    /// The service was not there, so the phone was not asked. Not a failure.
    not_ready: u32,
}

impl Tries {
    fn after(self, outcome: Outcome) -> Self {
        match outcome {
            Outcome::Read => Self::default(),
            Outcome::Failed(Reason::ServiceNotReady) => Self {
                not_ready: self.not_ready.saturating_add(1),
                ..self
            },
            Outcome::Empty | Outcome::Failed(_) => Self {
                failures: self.failures.saturating_add(1),
                not_ready: 0,
            },
        }
    }

    /// The pause before the next read. `self` already counts `outcome`.
    /// `refresh_min` is `phone.contacts_refresh_min`, 0 for never. `None`: only
    /// a new connection reads again.
    fn pause(self, outcome: Outcome, refresh_min: u32) -> Option<Duration> {
        let nth = |why: Reason, n: u32| {
            let i = usize::try_from(n.checked_sub(1)?).ok()?;
            why.pauses_s().get(i).copied().map(Duration::from_secs)
        };
        let again = match outcome {
            Outcome::Read => None,
            Outcome::Failed(Reason::ServiceNotReady) if self.not_ready > NOT_READY_SOON => {
                Some(NOT_READY_LATER)
            }
            Outcome::Failed(why @ Reason::ServiceNotReady) => nth(why, self.not_ready),
            // Usually the switch on the phone.
            Outcome::Empty => nth(Reason::SwitchOff, self.failures),
            Outcome::Failed(why) => nth(why, self.failures),
        };
        let refresh = (refresh_min > 0).then(|| Duration::from_secs(u64::from(refresh_min) * 60));
        again.into_iter().chain(refresh).min()
    }
}

/// Where a phone book comes from.
#[async_trait]
pub trait Source: Send + Sync {
    /// `true` when the service can open a session. Starts the service.
    async fn offered(&self) -> bool;
    /// Reads the whole book.
    async fn read(&self) -> ServiceResult<Vec<Contact>>;
}

/// Starts the service and waits until it can open a session, for at most
/// `limit`. Returns whether it can.
pub async fn wait_until_offered(source: &impl Source, limit: Duration) -> bool {
    let offered = async {
        while !source.offered().await {
            tokio::time::sleep(OFFER_EVERY).await;
        }
    };
    tokio::time::timeout(limit, offered).await.is_ok()
}

/// Reads the phone book once, `delay` after the last call ended. A call that
/// starts in the middle stops the read; it begins again after that call.
/// `None`: the owner of `busy` is gone.
pub async fn read_once(
    source: &impl Source,
    mut delay: Duration,
    mut busy: watch::Receiver<bool>,
) -> Option<ServiceResult<Vec<Contact>>> {
    loop {
        busy.wait_for(|b| !*b).await.ok()?;
        let read = async {
            tokio::time::sleep(delay).await;
            // Tried even when the wait was in vain: the error then says why.
            wait_until_offered(source, OFFER_WAIT).await;
            source.read().await
        };
        let call = async { busy.wait_for(|b| *b).await.is_ok() };
        tokio::select! {
            biased;
            called = call => {
                if !called {
                    return None;
                }
                delay = SETTLE;
            }
            result = read => return Some(result),
        }
    }
}

/// One read that runs or has ended. Dropping it aborts the task, so a read
/// never outlives the connection it was started for.
struct Run {
    address: String,
    /// Before this read.
    tries: Tries,
    started: Instant,
    ended: Arc<OnceLock<(Instant, Outcome)>>,
    task: JoinHandle<()>,
}

impl Drop for Run {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Decides when the phone book is read. At most one read runs at a time.
pub struct Reader {
    refresh_min: u32,
    run: Option<Run>,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Without the address of the phone.
        f.debug_struct("Reader").finish_non_exhaustive()
    }
}

impl Reader {
    /// A reader that repeats a good read after `refresh_min` minutes (0: only
    /// after a new connection).
    pub fn new(refresh_min: u32) -> Self {
        Self {
            refresh_min,
            run: None,
        }
    }

    /// Takes the state of the hands-free link and starts a read when one is
    /// due. `phone` is the address of the connected phone, `busy` that a call
    /// exists. `read` gets the address and the delay for [`read_once`]; `None`
    /// from it means the read was given up.
    pub fn poll<F>(
        &mut self,
        phone: Option<&str>,
        busy: bool,
        read: impl FnOnce(String, Duration) -> F,
    ) where
        F: Future<Output = Option<Outcome>> + Send + 'static,
    {
        // A phone that left takes its read, and its failures, with it.
        if self.run.as_ref().map(|run| run.address.as_str()) != phone {
            self.run = None;
        }
        let Some(address) = phone else { return };
        let (tries, delay) = match &self.run {
            None => (Tries::default(), SETTLE),
            Some(run) if !run.task.is_finished() => return,
            Some(run) => {
                // Without a word the task gave up or panicked.
                let gave_up = (run.started, Outcome::Failed(Reason::Other));
                let (at, outcome) = run.ended.get().copied().unwrap_or(gave_up);
                let tries = run.tries.after(outcome);
                let due = tries
                    .pause(outcome, self.refresh_min)
                    .is_some_and(|pause| at.elapsed() >= pause);
                if !due {
                    return;
                }
                (tries, Duration::ZERO)
            }
        };
        if busy {
            return;
        }
        let ended = Arc::new(OnceLock::new());
        let report = Arc::clone(&ended);
        let work = read(address.to_owned(), delay);
        self.run = Some(Run {
            address: address.to_owned(),
            tries,
            started: Instant::now(),
            ended,
            task: tokio::spawn(async move {
                if let Some(outcome) = work.await {
                    let _ = report.set((Instant::now(), outcome));
                }
            }),
        });
    }

    /// Ends a read that runs, as when the phone leaves.
    pub fn stop(&mut self) {
        self.run = None;
    }
}

/// One folder of the phone's book, and how much of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pull {
    /// Memory of the phone: `int` or `sim`.
    pub location: &'static str,
    /// Folder in it; `pb` is the main book.
    pub folder: &'static str,
    /// The vCard fields to ask for. No photos: they make a read slow.
    pub fields: &'static [&'static str],
    /// Most entries; `None` for all.
    pub max: Option<u16>,
}

/// All contacts.
pub const CONTACTS: Pull = Pull {
    location: "int",
    folder: "pb",
    fields: &["N", "FN", "TEL", "ADR"],
    max: None,
};

/// How a phone-book transfer ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferEnd {
    /// The transfer finished (or its object is gone): read the file and let its
    /// content decide.
    Finished,
    /// obexd reported the transfer as failed.
    Failed,
}

/// Decides whether a transfer is over.
///
/// `status` is the last `Status` value of `org.bluez.obex.Transfer1` that was
/// seen, `object_gone` is `true` when obexd no longer knows the transfer
/// object. obexd removes the object in the same pass in which it sets the
/// status to `complete`, so a vanished object counts as finished; the
/// downloaded file then decides (a missing file is an error, an empty one an
/// empty book).
///
/// Returns `None` while the transfer is still running (`queued`, `active`, a
/// status this code does not know, or no status yet).
pub fn transfer_outcome(status: Option<&str>, object_gone: bool) -> Option<TransferEnd> {
    match status {
        Some("complete") => Some(TransferEnd::Finished),
        Some("error") => Some(TransferEnd::Failed),
        _ if object_gone => Some(TransferEnd::Finished),
        _ => None,
    }
}

/// `true` when a D-Bus error name says the object (or its interface) does not
/// exist any more.
pub fn is_object_gone_error(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownMethod"
    )
}

/// File name of a phone-book download: `pbap-<pid>-<n>.vcf`.
pub fn download_file_name(pid: u32, n: u32) -> String {
    format!("pbap-{pid}-{n}.vcf")
}

/// `true` for a file name [`download_file_name`] produces, from this or an
/// earlier process. Such files hold personal data and are removed when found.
pub fn is_download_file(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix("pbap-")
        .and_then(|rest| rest.strip_suffix(".vcf"))
    else {
        return false;
    };
    let mut parts = middle.split('-');
    let numeric = |part: Option<&str>| {
        part.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    numeric(parts.next()) && numeric(parts.next()) && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    const NOT_THERE: &str = "org.freedesktop.DBus.Error.UnknownMethod: Method \"CreateSession\" \
         with signature \"sa{sv}\" on interface \"org.bluez.obex.Client1\" doesn't exist";
    const REFUSED: &str = "org.bluez.obex.Error.Failed: OBEX Connect failed with 0x41";
    const TAKEN: &str =
        "org.bluez.obex.Error.Failed: connect to AA:BB:CC:DD:EE:01: Connection refused (111)";

    const fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn failed(text: &str) -> ServiceError {
        ServiceError::backend(text)
    }

    #[test]
    fn each_error_text_gives_its_reason() {
        for (text, expected) in [
            (NOT_THERE, Reason::ServiceNotReady),
            (
                "org.freedesktop.DBus.Error.ServiceUnknown: The name is not activatable",
                Reason::ServiceNotReady,
            ),
            (REFUSED, Reason::Refused),
            (
                "org.bluez.obex.Error.Failed: OBEX Connect failed with 0x43",
                Reason::SwitchOff,
            ),
            (TAKEN, Reason::LinkTaken),
            (
                "org.bluez.obex.Error.Failed: connect to AA:BB:CC:DD:EE:01: timed out (110)",
                Reason::Timeout,
            ),
            (
                "org.freedesktop.DBus.Error.NoReply: no reply",
                Reason::Timeout,
            ),
            (
                "org.bluez.obex.Error.Failed: Unable to find service record",
                Reason::Other,
            ),
            // A session that vanished is not a missing service: asking again
            // every 5 s would disturb the phone.
            (
                "org.freedesktop.DBus.Error.UnknownObject: Method \"Select\" doesn't exist",
                Reason::Other,
            ),
        ] {
            assert_eq!(reason(&failed(text)), expected, "{text}");
        }
        assert_eq!(reason(&ServiceError::timeout("obexd")), Reason::Timeout);
        assert_eq!(
            reason(&ServiceError::unavailable("no session bus")),
            Reason::ServiceNotReady
        );
    }

    #[test]
    fn the_log_gets_the_error_but_no_address() {
        for (text, expected) in [
            (TAKEN, "org.bluez.obex.Error.Failed (111)"),
            (REFUSED, "org.bluez.obex.Error.Failed 0x41"),
            ("no route to AA:BB:CC:DD:EE:01", "backend"),
        ] {
            assert_eq!(loggable(&failed(text)), expected);
        }
    }

    /// The pauses in seconds after 1 to `n` equal outcomes in a row.
    fn pauses(outcome: Outcome, n: usize, refresh_min: u32) -> Vec<Option<u64>> {
        let mut tries = Tries::default();
        (0..n)
            .map(|_| {
                tries = tries.after(outcome);
                tries.pause(outcome, refresh_min).map(|d| d.as_secs())
            })
            .collect()
    }

    #[test]
    fn each_reason_has_its_pauses_and_then_the_phone_is_left_in_peace() {
        for (outcome, [a, b, c]) in [
            (Outcome::Failed(Reason::LinkTaken), [30, 120, 600]),
            (Outcome::Failed(Reason::Refused), [60, 300, 1800]),
            (Outcome::Failed(Reason::SwitchOff), [60, 300, 1800]),
            (Outcome::Empty, [60, 300, 1800]),
            (Outcome::Failed(Reason::Timeout), [120, 600, 1800]),
            (Outcome::Failed(Reason::Other), [120, 600, 1800]),
        ] {
            let expected = |last| [Some(a), Some(b), Some(c), last];
            assert_eq!(pauses(outcome, 4, 0), expected(None), "{outcome:?}");
            let refresh = Some(720 * 60);
            assert_eq!(pauses(outcome, 4, 720), expected(refresh), "{outcome:?}");
        }
        assert_eq!(pauses(Outcome::Read, 1, 720), [Some(720 * 60)]);
        assert_eq!(pauses(Outcome::Read, 1, 0), [None]);
    }

    #[test]
    fn a_missing_service_is_not_a_failure_of_the_phone() {
        let not_ready = Outcome::Failed(Reason::ServiceNotReady);
        assert_eq!(
            pauses(not_ready, 5, 0),
            [Some(5), Some(5), Some(5), Some(600), Some(600)]
        );
        // The first real failure still gets the first pause.
        let refused = Outcome::Failed(Reason::Refused);
        let tries = Tries::default().after(not_ready).after(refused);
        assert_eq!(tries.pause(refused, 0), Some(secs(60)));
    }

    #[test]
    fn changing_reasons_do_not_start_the_pauses_over() {
        let refused = Outcome::Failed(Reason::Refused);
        let tries = Tries::default()
            .after(Outcome::Failed(Reason::LinkTaken))
            .after(refused);
        assert_eq!(tries.pause(refused, 0), Some(secs(300)));
    }

    /// A phone-book service whose client appears after a while.
    struct Fake {
        ready_at: Instant,
        answer: Result<usize, &'static str>,
        /// When each read began.
        reads: Mutex<Vec<Instant>>,
        running: AtomicU32,
        most_running: AtomicU32,
    }

    /// Counts a read until it ends or is dropped.
    struct Running<'a>(&'a AtomicU32);

    impl Drop for Running<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Fake {
        fn new(ready_after: Duration, answer: Result<usize, &'static str>) -> Arc<Self> {
            Arc::new(Self {
                ready_at: Instant::now() + ready_after,
                answer,
                reads: Mutex::default(),
                running: AtomicU32::new(0),
                most_running: AtomicU32::new(0),
            })
        }

        /// Seconds from `start` to each read.
        fn reads_since(&self, start: Instant) -> Vec<u64> {
            let reads = self.reads.lock().unwrap();
            reads.iter().map(|at| (*at - start).as_secs()).collect()
        }

        fn running(&self) -> u32 {
            self.running.load(Ordering::SeqCst)
        }
    }

    /// How long the stand-in takes for one read, in seconds.
    const TAKES: u64 = 4;

    #[async_trait]
    impl Source for Fake {
        async fn offered(&self) -> bool {
            Instant::now() >= self.ready_at
        }

        async fn read(&self) -> ServiceResult<Vec<Contact>> {
            if !self.offered().await {
                return Err(failed(NOT_THERE));
            }
            self.reads.lock().unwrap().push(Instant::now());
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            let _running = Running(&self.running);
            self.most_running.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(secs(TAKES)).await;
            match self.answer {
                Ok(n) => {
                    let ana = Contact {
                        name: "Ana".into(),
                        numbers: Vec::new(),
                        address: None,
                    };
                    Ok(vec![ana; n])
                }
                Err(text) => Err(failed(text)),
            }
        }
    }

    /// The reader, the service, the call flag and the start of the test.
    struct Bench {
        reader: Reader,
        fake: Arc<Fake>,
        busy: watch::Sender<bool>,
        start: Instant,
    }

    impl Bench {
        fn new(
            refresh_min: u32,
            ready_after: Duration,
            answer: Result<usize, &'static str>,
        ) -> Self {
            Self {
                reader: Reader::new(refresh_min),
                fake: Fake::new(ready_after, answer),
                busy: watch::Sender::new(false),
                start: Instant::now(),
            }
        }

        /// Lets `s` seconds pass, with a look at the link in each.
        async fn run(&mut self, phone: Option<&str>, s: u64) {
            for _ in 0..s {
                let is_busy = *self.busy.borrow();
                self.reader.poll(phone, is_busy, |_, delay| {
                    let (fake, busy) = (Arc::clone(&self.fake), self.busy.subscribe());
                    async move {
                        Some(match read_once(&*fake, delay, busy).await? {
                            Ok(contacts) if contacts.is_empty() => Outcome::Empty,
                            Ok(_) => Outcome::Read,
                            Err(e) => Outcome::Failed(reason(&e)),
                        })
                    }
                });
                tokio::time::sleep(secs(1)).await;
            }
        }

        fn reads(&self) -> Vec<u64> {
            self.fake.reads_since(self.start)
        }

        /// How the last read ended.
        fn outcome(&self) -> Option<Outcome> {
            let run = self.reader.run.as_ref()?;
            run.ended.get().map(|(_, outcome)| *outcome)
        }

        fn failures(&self) -> u32 {
            self.reader.run.as_ref().unwrap().tries.failures
        }
    }

    const PHONE: Option<&str> = Some("AA:BB:CC:DD:EE:01");
    const OTHER_PHONE: Option<&str> = Some("AA:BB:CC:DD:EE:02");

    #[tokio::test(start_paused = true)]
    async fn a_service_that_comes_late_is_waited_for_and_counts_no_failure() {
        let mut b = Bench::new(0, secs(12), Ok(3));
        b.run(PHONE, 3600).await;
        // Asked every 2 s from the 5th; one read for the whole hour.
        let reads = b.reads();
        assert!(
            reads.len() == 1 && (12..=14).contains(&reads[0]),
            "{reads:?}"
        );
        assert_eq!(b.outcome(), Some(Outcome::Read));
        assert_eq!(b.failures(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_for_the_service_ends_and_begins_again() {
        let mut b = Bench::new(0, secs(50), Ok(3));
        b.run(PHONE, 37).await;
        assert_eq!(b.outcome(), Some(Outcome::Failed(Reason::ServiceNotReady)));
        b.run(PHONE, 60).await;
        let reads = b.reads();
        assert!(
            reads.len() == 1 && (50..=53).contains(&reads[0]),
            "{reads:?}"
        );
        assert_eq!(b.failures(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_turned_down_is_tried_three_more_times_and_after_a_new_connection() {
        let mut b = Bench::new(0, Duration::ZERO, Err(TAKEN));
        b.run(PHONE, 7200).await;
        let reads = b.reads();
        assert_eq!(reads.len(), 4, "{reads:?}");
        for (pair, pause) in reads.windows(2).zip([30, 120, 600]) {
            let gap = pair[1] - pair[0] - TAKES;
            assert!((pause..=pause + 2).contains(&gap), "{gap} for {pause}");
        }
        b.run(None, 1).await;
        b.run(PHONE, 8).await;
        assert_eq!(b.reads().len(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_postpones_the_read_and_stops_one_that_runs() {
        let mut b = Bench::new(0, Duration::ZERO, Ok(3));
        b.busy.send_replace(true);
        b.run(PHONE, 60).await;
        assert!(b.reads().is_empty());
        b.busy.send_replace(false);
        b.run(PHONE, 7).await;
        assert_eq!((b.reads().len(), b.fake.running()), (1, 1));
        // The next call comes while the book is being read.
        b.busy.send_replace(true);
        b.run(PHONE, 60).await;
        assert_eq!((b.reads().len(), b.fake.running()), (1, 0));
        assert_eq!(b.outcome(), None);
        b.busy.send_replace(false);
        b.run(PHONE, 60).await;
        assert_eq!(b.reads().len(), 2);
        assert_eq!(b.outcome(), Some(Outcome::Read));
        assert_eq!(b.failures(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_phone_that_leaves_ends_its_read_and_two_never_run_together() {
        let mut b = Bench::new(1, Duration::ZERO, Err(REFUSED));
        for _ in 0..20 {
            b.run(PHONE, 7).await;
            assert_eq!(b.fake.running(), 1);
            b.run(OTHER_PHONE, 7).await;
            assert_eq!(b.fake.running(), 1);
            b.run(None, 1).await;
            assert_eq!(b.fake.running(), 0);
        }
        assert_eq!(b.reads().len(), 40);
        assert_eq!(b.fake.most_running.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_book_is_its_own_result_and_is_asked_for_again() {
        let mut b = Bench::new(720, Duration::ZERO, Ok(0));
        b.run(PHONE, 60).await;
        assert_eq!(b.outcome(), Some(Outcome::Empty));
        // The owner may turn Sync Contacts on meanwhile.
        b.run(PHONE, 30).await;
        assert_eq!(b.reads().len(), 2);
    }

    #[test]
    fn the_contacts_are_asked_for_whole_and_without_photos() {
        assert_eq!((CONTACTS.location, CONTACTS.folder), ("int", "pb"));
        assert_eq!(CONTACTS.fields, ["N", "FN", "TEL", "ADR"]);
        assert_eq!(CONTACTS.max, None);
    }

    #[test]
    fn complete_finishes_and_error_fails() {
        assert_eq!(
            transfer_outcome(Some("complete"), false),
            Some(TransferEnd::Finished)
        );
        assert_eq!(
            transfer_outcome(Some("error"), false),
            Some(TransferEnd::Failed)
        );
        // A reported status wins over the object being gone.
        assert_eq!(
            transfer_outcome(Some("error"), true),
            Some(TransferEnd::Failed)
        );
        assert_eq!(
            transfer_outcome(Some("complete"), true),
            Some(TransferEnd::Finished)
        );
    }

    #[test]
    fn running_and_unknown_statuses_keep_waiting() {
        for status in [
            None,
            Some("queued"),
            Some("active"),
            Some("suspended"),
            Some(""),
        ] {
            assert_eq!(transfer_outcome(status, false), None, "{status:?}");
        }
    }

    #[test]
    fn a_vanished_transfer_object_counts_as_finished() {
        for status in [None, Some("queued"), Some("active"), Some("something new")] {
            assert_eq!(
                transfer_outcome(status, true),
                Some(TransferEnd::Finished),
                "{status:?}"
            );
        }
    }

    #[test]
    fn only_unknown_object_and_method_mean_gone() {
        assert!(is_object_gone_error(
            "org.freedesktop.DBus.Error.UnknownObject"
        ));
        assert!(is_object_gone_error(
            "org.freedesktop.DBus.Error.UnknownMethod"
        ));
        assert!(!is_object_gone_error("org.freedesktop.DBus.Error.NoReply"));
        assert!(!is_object_gone_error("org.bluez.obex.Error.Failed"));
        assert!(!is_object_gone_error(""));
    }

    #[test]
    fn download_files_are_recognised_by_name() {
        assert!(is_download_file(&download_file_name(4242, 0)));
        assert!(is_download_file("pbap-1-17.vcf"));
        assert!(!is_download_file("pbap-.vcf"));
        assert!(!is_download_file("pbap-1.vcf"));
        assert!(!is_download_file("pbap-1-2-3.vcf"));
        assert!(!is_download_file("pbap-a-1.vcf"));
        assert!(!is_download_file("contacts.json"));
        assert!(!is_download_file("pbap-1-2.vcf.bak"));
        assert!(!is_download_file("xpbap-1-2.vcf"));
    }
}
