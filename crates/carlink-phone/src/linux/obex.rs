//! Phone-book download over PBAP through obexd (spec 06 section 4.7).
//!
//! obexd runs on the session bus. The Pi is the PBAP client; the iPhone serves
//! its phone book once the owner enabled "Sync Contacts" for the device. The
//! download is written to the runtime directory (a tmpfs, mode 0700, owned by
//! the user that runs obexd), parsed, and removed. The file is removed by a
//! drop guard, so it also goes when the download is aborted (the phone
//! disconnects, the daemon shuts down); files a killed process left behind
//! are removed before the next download. Contacts never leave the device and
//! are never logged; only counts, byte sizes and transfer states are.
//!
//! Completion is signal driven: obexd unregisters the transfer object in the
//! same pass in which it sets `Status` to `complete`, so polling the property
//! would almost never see that value. The `PropertiesChanged` signals of the
//! session are subscribed before `PullAll`; a slow poll is the fallback and
//! treats a vanished transfer object as finished (see [`crate::pbap`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use carlink_core::{Contact, ServiceError, ServiceResult, Shutdown};
use futures_util::StreamExt;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior};
use zbus::message::Type;
use zbus::wire::{OwnedObjectPath, OwnedVariant, Str, Variant};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use super::pipewire::prop_str;
use super::{bounded, bus_error};
use crate::hfp::HfpEvent;
use crate::once::SeenOnce;
use crate::pbap::{self, TransferEnd};
use crate::service::COMMAND_TIMEOUT;
use crate::vcard::{self, MAX_VCARD_BYTES};

const OBEX: &str = "org.bluez.obex";
const CLIENT_PATH: &str = "/org/bluez/obex";
const CLIENT_IFACE: &str = "org.bluez.obex.Client1";
const PBAP_IFACE: &str = "org.bluez.obex.PhonebookAccess1";
const TRANSFER_IFACE: &str = "org.bluez.obex.Transfer1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// Longest obexd may take to open the session: it connects to the phone first.
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
/// The service in the text of a timeout.
const WHAT: &str = "obexd";
/// Longest a download may take before it is abandoned.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the transfer status is read when no signal arrives.
const STATUS_EVERY: Duration = Duration::from_millis(500);

/// Distinguishes the temporary files of overlapping downloads.
static NEXT_FILE: AtomicU32 = AtomicU32::new(0);

/// Removes the downloaded file when dropped, whichever way the download ends:
/// parsed, failed, or cancelled half way.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        // Missing is fine: the transfer may never have created it.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// An open obexd session. When dropped without [`ObexSession::close`] (the
/// download was cancelled: phone gone, shutdown) it is closed from a task of
/// its own, so obexd does not keep the link to the phone. If the runtime is
/// already stopping, obexd closes the session with our bus connection.
struct ObexSession {
    conn: Connection,
    path: Option<OwnedObjectPath>,
}

impl ObexSession {
    async fn close(mut self) {
        if let Some(path) = self.path.clone() {
            // The path stays until the answer: cancelled here, the drop retries.
            remove_session(&self.conn, path).await;
            self.path = None;
        }
    }
}

impl Drop for ObexSession {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let conn = self.conn.clone();
            runtime.spawn(async move { remove_session(&conn, path).await });
        }
    }
}

/// Asks obexd to end a session. A failure is only logged.
async fn remove_session(conn: &Connection, path: OwnedObjectPath) {
    let removed = bounded(COMMAND_TIMEOUT, WHAT, async {
        Proxy::new(conn, OBEX, CLIENT_PATH, CLIENT_IFACE)
            .await
            .map_err(bus_error)?
            .call_method("RemoveSession", &(path,))
            .await
            .map(|_| ())
            .map_err(bus_error)
    });
    if let Err(e) = removed.await {
        tracing::debug!(error = %e, "obexd session not removed");
    }
}

/// Downloads the phone book of `address` after `delay` and sends it to the
/// actor. Waits while a call is up (spec 4.7: never during a call). An empty
/// book (Sync Contacts off on the phone) is not sent, so a cache is kept.
/// Failures are logged without detail and end the attempt; `read` is set when
/// there was a book.
pub(crate) async fn sync_phonebook(
    address: String,
    runtime_dir: PathBuf,
    events: mpsc::Sender<HfpEvent>,
    delay: Duration,
    mut busy: watch::Receiver<bool>,
    read: Arc<AtomicBool>,
    mut shutdown: Shutdown,
) {
    let attempt = async {
        // Only one download runs at a time (the run loop aborts the previous
        // one first), so any download file found now is a leftover.
        let dir = runtime_dir.clone();
        match tokio::task::spawn_blocking(move || remove_stale_downloads(&dir)).await {
            Ok(0) | Err(_) => {}
            Ok(removed) => tracing::info!(removed, "stale phone book downloads removed"),
        }
        tokio::time::sleep(delay).await;
        if busy.wait_for(|b| !*b).await.is_err() {
            return;
        }
        match download(&address, &runtime_dir).await {
            Ok(contacts) if contacts.is_empty() => {
                tracing::info!("phone book empty (Sync Contacts off?)");
            }
            Ok(contacts) => {
                tracing::info!(count = contacts.len(), "phone book read");
                read.store(true, Ordering::SeqCst);
                let _ = events.send(HfpEvent::PhoneBook(contacts)).await;
            }
            Err(e) => tracing::info!(error = %e, "phone book not available"),
        }
    };
    tokio::select! {
        _ = attempt => {}
        _ = shutdown.wait() => {}
    }
}

/// Removes download files left in `dir` by an earlier run. Returns how many
/// were removed. Blocking: call from `spawn_blocking`.
fn remove_stale_downloads(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(pbap::is_download_file)
        })
        .filter(|entry| std::fs::remove_file(entry.path()).is_ok())
        .count()
}

/// One complete PBAP session: create, pull, close, parse.
async fn download(address: &str, runtime_dir: &Path) -> ServiceResult<Vec<Contact>> {
    let conn = bounded(COMMAND_TIMEOUT, "the session bus", async {
        Connection::session().await.map_err(bus_error)
    })
    .await?;
    let mut options: HashMap<String, OwnedVariant> = HashMap::new();
    options.insert("Target".into(), OwnedVariant::from(Str::from("pbap")));
    let path: OwnedObjectPath = bounded(SESSION_TIMEOUT, WHAT, async {
        Proxy::new(&conn, OBEX, CLIENT_PATH, CLIENT_IFACE)
            .await
            .map_err(bus_error)?
            .call("CreateSession", &(address, options))
            .await
            .map_err(bus_error)
    })
    .await?;
    let session = ObexSession {
        conn: conn.clone(),
        path: Some(path.clone()),
    };

    // From here on the file may exist. The guard removes it when this future
    // is dropped at any await below, and after parsing otherwise.
    let target = TempFile(next_target(runtime_dir));
    let pulled = pull(&conn, path.as_str(), &target.0).await;
    session.close().await;

    // Parsing a large file is CPU and disk work: it stays off the async workers.
    // The guard moves into the closure, so the file is removed once it has been
    // read (or right away when the pull failed).
    tokio::task::spawn_blocking(move || {
        let target = target;
        pulled.and_then(|()| read_and_parse(&target.0))
    })
    .await
    .map_err(bus_error)?
}

/// A file name no other download of this process uses.
fn next_target(runtime_dir: &Path) -> PathBuf {
    let n = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    runtime_dir.join(pbap::download_file_name(std::process::id(), n))
}

/// Pulls the main phone book into `target`.
async fn pull(conn: &Connection, session: &str, target: &Path) -> ServiceResult<()> {
    let pbap = Proxy::new(conn, OBEX, session.to_owned(), PBAP_IFACE)
        .await
        .map_err(bus_error)?;
    bounded(COMMAND_TIMEOUT, WHAT, async {
        pbap.call_method("Select", &("int", "pb"))
            .await
            .map_err(bus_error)
    })
    .await?;

    let target_text = target.to_string_lossy().into_owned();
    let mut filters: HashMap<String, OwnedVariant> = HashMap::new();
    filters.insert("Format".into(), OwnedVariant::from(Str::from("vcard30")));
    let fields: Vec<String> = ["N", "FN", "TEL", "ADR"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    filters.insert(
        "Fields".into(),
        OwnedVariant::try_from(Variant::from(fields)).map_err(bus_error)?,
    );

    // Subscribed before PullAll: the transfer object lives under the session
    // path, and a short transfer can complete before PullAll's reply is read.
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(OBEX)
        .interface(PROPERTIES)
        .member("PropertiesChanged")
        .path_namespace(session.to_owned())
        .build()
        .map_err(bus_error)?;
    let mut signals = MessageStream::for_match_rule(rule, conn, None)
        .await
        .map_err(bus_error)?;

    let (transfer, props): (OwnedObjectPath, HashMap<String, OwnedVariant>) =
        bounded(COMMAND_TIMEOUT, WHAT, async {
            pbap.call("PullAll", &(target_text, filters))
                .await
                .map_err(bus_error)
        })
        .await?;

    wait_for_transfer(
        conn,
        transfer.as_str(),
        prop_str(&props, "Status"),
        &mut signals,
    )
    .await
}

/// Logs each distinct transfer status once at info (first contact: the values
/// obexd really sends). Never logs content.
#[derive(Default)]
struct StatusLog(SeenOnce);

impl StatusLog {
    fn note(&mut self, status: &str, via: &'static str) {
        if self.0.first_time(status) {
            tracing::info!(status, via, "phone book transfer status");
        }
    }
}

/// Maps a finished transfer to the result of the pull.
fn finish(end: TransferEnd) -> ServiceResult<()> {
    match end {
        TransferEnd::Finished => Ok(()),
        TransferEnd::Failed => Err(ServiceError::backend("phone book transfer failed")),
    }
}

/// `true` when `e` says the object or its interface no longer exists.
fn object_gone(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::MethodError(name, _, _) if pbap::is_object_gone_error(name.as_str()))
}

/// The `Status` of the transfer carried by one `PropertiesChanged` signal, when
/// the signal is about `transfer` and changes it.
fn status_in_signal(msg: &zbus::message::Message, transfer: &str) -> Option<String> {
    let header = msg.header();
    if header.path().map(|p| p.as_str()) != Some(transfer) {
        return None;
    }
    let body = msg.body();
    let (iface, changed, _invalidated): (String, HashMap<String, OwnedVariant>, Vec<String>) =
        body.deserialize().ok()?;
    if iface != TRANSFER_IFACE {
        return None;
    }
    prop_str(&changed, "Status")
}

/// Waits until the transfer completes, fails or times out.
///
/// `initial` is the status `PullAll` returned. Signals drive the wait; every
/// [`STATUS_EVERY`] the property is also read, and a transfer object that is
/// gone by then counts as finished (the file decides, see
/// [`pbap::transfer_outcome`]).
async fn wait_for_transfer(
    conn: &Connection,
    transfer: &str,
    initial: Option<String>,
    signals: &mut MessageStream,
) -> ServiceResult<()> {
    let mut log = StatusLog::default();
    if let Some(status) = initial.as_deref() {
        log.note(status, "reply");
    }
    if let Some(end) = pbap::transfer_outcome(initial.as_deref(), false) {
        return finish(end);
    }

    let props = Proxy::new(conn, OBEX, transfer.to_owned(), PROPERTIES)
        .await
        .map_err(bus_error)?;
    let deadline = tokio::time::sleep_until(Instant::now() + TRANSFER_TIMEOUT);
    tokio::pin!(deadline);
    let mut poll = tokio::time::interval_at(Instant::now() + STATUS_EVERY, STATUS_EVERY);
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let (status, gone) = tokio::select! {
            () = &mut deadline => return Err(ServiceError::timeout("phone book transfer")),
            msg = signals.next() => match msg {
                None => return Err(ServiceError::unavailable("obexd signal stream ended")),
                // A message that does not decode is not ours to judge.
                Some(Err(_)) => continue,
                Some(Ok(msg)) => match status_in_signal(&msg, transfer) {
                    Some(status) => {
                        log.note(&status, "signal");
                        (Some(status), false)
                    }
                    None => continue,
                },
            },
            _ = poll.tick() => {
                let read = props.call::<_, _, OwnedVariant>("Get", &(TRANSFER_IFACE, "Status"));
                // Bounded here: the deadline is not polled while this waits.
                let Ok(read) = tokio::time::timeout(COMMAND_TIMEOUT, read).await else {
                    return Err(ServiceError::timeout("obexd did not answer"));
                };
                match read {
                    Ok(value) => {
                        let status = String::try_from(value).unwrap_or_default();
                        log.note(&status, "poll");
                        (Some(status), false)
                    }
                    Err(e) if object_gone(&e) => {
                        tracing::info!("phone book transfer object is gone; reading the file");
                        (None, true)
                    }
                    Err(e) => return Err(bus_error(e)),
                }
            }
        };
        if let Some(end) = pbap::transfer_outcome(status.as_deref(), gone) {
            return finish(end);
        }
    }
}

/// Reads the transferred file, refusing anything above the size cap, and parses
/// it. Blocking: call from `spawn_blocking`.
fn read_and_parse(path: &Path) -> ServiceResult<Vec<Contact>> {
    let meta = std::fs::metadata(path).map_err(bus_error)?;
    tracing::debug!(bytes = meta.len(), "phone book file received");
    if meta.len() > MAX_VCARD_BYTES as u64 {
        return Err(ServiceError::backend("phone book is larger than the limit"));
    }
    let bytes = std::fs::read(path).map_err(bus_error)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(vcard::parse_vcards(&text))
}
