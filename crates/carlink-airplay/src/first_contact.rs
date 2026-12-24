//! The first-contact log (spec 03 §15): what a new car said, kept in a file
//! under `general.log_dir` so the first drive can be studied afterwards.
//!
//! Callers hand over text through a bounded queue; one task appends it with
//! `tokio::fs`, so nothing here blocks the reactor. Never give this module key
//! material, the PIN or a shared secret: it writes what it is given.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::bplist::{self, Value};

/// A file of this size is renamed to `.1` and a new one started.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Entries waiting for the writer; more are dropped.
const QUEUE: usize = 256;
/// Raw HID reports kept per device.
const REPORTS_PER_DEVICE: u8 = 8;
/// Titles whose last text is remembered.
const MAX_TITLES: usize = 256;

/// File and title of a section, with a hash of its text.
type Written = HashMap<(PathBuf, String), u64>;

/// What the files of this run already hold: a retry every few seconds must not
/// write the same `/info` again and again.
static WRITTEN: Mutex<Option<Written>> = Mutex::new(None);

/// Whether `body` differs from what was last written to `path` under `title`.
fn is_news(path: &Path, title: &str, body: &str) -> bool {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    let hash = hasher.finish();
    let mut guard = lock(&WRITTEN);
    let written = guard.get_or_insert_default();
    if written.len() >= MAX_TITLES {
        written.clear();
    }
    written.insert((path.to_path_buf(), title.to_owned()), hash) != Some(hash)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keys whose data is an image: replaced by the length (spec 03 §15 item 4).
pub(crate) fn is_image_key(key: &str) -> bool {
    matches!(key, "oemIcon" | "imageData" | "icon" | "image")
}

/// The log file for a car: `first-contact-<car id>.log`, with every character
/// that is not safe in a file name replaced.
pub(crate) fn file_path(dir: &Path, car_id: &str) -> PathBuf {
    let mut safe: String = car_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if safe.is_empty() {
        safe.push_str("unknown");
    }
    dir.join(format!("first-contact-{safe}.log"))
}

#[derive(Debug, Default)]
struct Seen {
    commands: HashSet<String>,
    reports: HashMap<String, u8>,
}

#[derive(Debug)]
struct Entry {
    /// Time since the start of the session.
    stamp: String,
    /// Set for a section: its text is left out when the file already holds it.
    title: Option<String>,
    text: String,
    /// Force it to the disk: the truck may cut the power at any time.
    sync: bool,
}

#[derive(Debug)]
struct Inner {
    tx: mpsc::Sender<Entry>,
    seen: Mutex<Seen>,
    started: Instant,
    last_step: Mutex<Instant>,
}

/// Cheap handle to the log of one session. Writes nothing when disabled.
#[derive(Debug, Clone, Default)]
pub(crate) struct FirstContact {
    inner: Option<Arc<Inner>>,
    /// The last bootstrap step that finished, for the daemon's own log.
    reached: Arc<Mutex<String>>,
}

impl FirstContact {
    /// A handle that drops everything.
    pub(crate) fn disabled() -> Self {
        Self::default()
    }

    /// Starts the writer for this session when `enabled`.
    pub(crate) fn open(enabled: bool, dir: &Path, car_id: &str) -> Self {
        if !enabled {
            return Self::disabled();
        }
        let path = file_path(dir, car_id);
        let (tx, rx) = mpsc::channel(QUEUE);
        tokio::spawn(writer(path, rx));
        let now = Instant::now();
        let this = Self {
            inner: Some(Arc::new(Inner {
                tx,
                seen: Mutex::new(Seen::default()),
                started: now,
                last_step: Mutex::new(now),
            })),
            reached: Arc::default(),
        };
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        this.line(&format!(
            "==== session, unix time {unix}, car {car_id} ===="
        ));
        this
    }

    fn line(&self, text: &str) {
        self.write(None, text, false);
    }

    fn write(&self, title: Option<&str>, text: &str, sync: bool) {
        let Some(inner) = &self.inner else {
            return;
        };
        let entry = Entry {
            stamp: format!("[+{} ms] ", inner.started.elapsed().as_millis()),
            title: title.map(str::to_owned),
            text: text.to_owned(),
            sync,
        };
        if inner.tx.try_send(entry).is_err() {
            tracing::debug!("first-contact log queue full; entry dropped");
        }
    }

    /// A titled block of text. Only the title when the file already holds it.
    pub(crate) fn section(&self, title: &str, body: &str) {
        self.write(Some(title), body, false);
    }

    /// The session ended with this error.
    pub(crate) fn failed(&self, error: &str) {
        self.write(
            None,
            &format!("ended after {}: {error}", self.reached()),
            true,
        );
    }

    /// The last bootstrap step that finished.
    pub(crate) fn reached(&self) -> String {
        let reached = lock(&self.reached);
        if reached.is_empty() {
            "the start of the dial".to_owned()
        } else {
            reached.clone()
        }
    }

    /// A plist under a title, images replaced by their length.
    pub(crate) fn plist(&self, title: &str, value: &Value) {
        if self.inner.is_some() {
            self.section(title, &bplist::pretty_with(value, &is_image_key));
        }
    }

    /// A bootstrap step finished: its duration and the time since the start.
    pub(crate) fn step(&self, name: &str) {
        name.clone_into(&mut lock(&self.reached));
        let Some(inner) = &self.inner else {
            return;
        };
        let now = Instant::now();
        let took = {
            let mut last = lock(&inner.last_step);
            let took = now.duration_since(*last);
            *last = now;
            took
        };
        self.write(None, &format!("step {name}: {} ms", took.as_millis()), true);
    }

    /// A command from the car: written with its whole plist the first time
    /// each `type` is seen.
    pub(crate) fn command(&self, kind: &str, body: &Value) {
        let Some(inner) = &self.inner else {
            return;
        };
        let first = {
            let mut seen = lock(&inner.seen);
            seen.commands.len() < 256 && seen.commands.insert(kind.to_owned())
        };
        if first {
            self.plist(&format!("first command of type {kind:?}"), body);
        }
    }

    /// A raw HID report: the first eight of each device are written in hex.
    pub(crate) fn hid_report(&self, uuid: &str, report: &[u8]) {
        let Some(inner) = &self.inner else {
            return;
        };
        let keep = {
            let mut seen = lock(&inner.seen);
            if seen.reports.len() >= 64 && !seen.reports.contains_key(uuid) {
                false
            } else {
                let count = seen.reports.entry(uuid.to_owned()).or_insert(0);
                if *count < REPORTS_PER_DEVICE {
                    *count += 1;
                    true
                } else {
                    false
                }
            }
        };
        if keep {
            self.line(&format!("hid report {uuid}: {}", hex(report)));
        }
    }
}

/// Lower-case hex of at most 4096 bytes.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let shown = &bytes[..bytes.len().min(4096)];
    let mut out = String::with_capacity(shown.len() * 2);
    for b in shown {
        let _ = write!(out, "{b:02x}");
    }
    if shown.len() < bytes.len() {
        let _ = write!(out, "... ({} bytes)", bytes.len());
    }
    out
}

/// Opens the log for appending, after moving a full one out of the way.
/// Returns its size as well.
async fn open_file(path: &Path) -> std::io::Result<(tokio::fs::File, u64)> {
    let mut size = tokio::fs::metadata(path).await.map_or(0, |m| m.len());
    if size >= MAX_FILE_BYTES {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        tokio::fs::rename(path, &old).await?;
        // The new file starts complete.
        if let Some(written) = lock(&WRITTEN).as_mut() {
            written.retain(|(file, _), _| file != path);
        }
        size = 0;
    }
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    Ok((file, size))
}

async fn writer(path: PathBuf, mut rx: mpsc::Receiver<Entry>) {
    if let Err(error) = write_entries(&path, &mut rx).await {
        tracing::warn!(%error, path = %path.display(), "the first-contact log of this session is incomplete");
    }
}

async fn write_entries(path: &Path, rx: &mut mpsc::Receiver<Entry>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let (mut file, mut size) = open_file(path).await?;
    tracing::info!(path = %path.display(), "writing the first-contact log");
    while let Some(entry) = rx.recv().await {
        if size >= MAX_FILE_BYTES {
            // Closed before the rename.
            drop(file);
            (file, size) = open_file(path).await?;
        }
        let line = match &entry.title {
            None => format!("{}{}\n", entry.stamp, entry.text),
            Some(title) if is_news(path, title, &entry.text) => {
                format!("{}{title}\n{}\n", entry.stamp, entry.text)
            }
            Some(title) => format!("{}{title}: same as before\n", entry.stamp),
        };
        file.write_all(line.as_bytes()).await?;
        file.flush().await?;
        if entry.sync {
            file.sync_data().await?;
        }
        size = size.saturating_add(line.len() as u64);
    }
    file.sync_data().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn file_names_are_sanitised() {
        let dir = Path::new("logs");
        assert_eq!(
            file_path(dir, "00:E0:4C:02:8A:67"),
            dir.join("first-contact-00-E0-4C-02-8A-67.log")
        );
        assert_eq!(
            file_path(dir, "../../etc/passwd"),
            dir.join("first-contact-------etc-passwd.log")
        );
        assert_eq!(file_path(dir, ""), dir.join("first-contact-unknown.log"));
    }

    #[tokio::test]
    async fn writes_sections_commands_once_and_eight_reports() {
        let dir = std::env::temp_dir().join(format!("carlink-fc-{}", uuid::Uuid::new_v4()));
        let log = FirstContact::open(true, &dir, "CAR 1");
        log.section("first SETUP reply", "status 200");
        log.step("SETUP");
        let command = Value::dict([
            ("type", Value::text("setNightMode")),
            ("oemIcon", Value::Data(vec![1, 2, 3])),
        ]);
        log.command("setNightMode", &command);
        log.command("setNightMode", &command);
        for i in 0..12u8 {
            log.hid_report("dev-1", &[i, 0xAB]);
        }
        drop(log);
        let path = file_path(&dir, "CAR 1");
        let mut text = String::new();
        for _ in 0..100 {
            text = tokio::fs::read_to_string(&path).await.unwrap_or_default();
            if text.matches("hid report dev-1").count() == 8 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(text.contains("==== session"));
        assert!(text.contains("first SETUP reply\nstatus 200"));
        assert!(text.contains("step SETUP: "));
        assert_eq!(
            text.matches("first command of type \"setNightMode\"")
                .count(),
            1
        );
        assert!(text.contains("oemIcon: <data 3 bytes>"));
        assert_eq!(text.matches("hid report dev-1").count(), 8);
        assert!(text.contains("hid report dev-1: 07ab"));
        assert!(!text.contains("08ab"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_full_file_is_moved_away_and_repeats_are_short() {
        let dir = std::env::temp_dir().join(format!("carlink-fc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = file_path(&dir, "CAR");
        let full = std::fs::File::create(&path).expect("file");
        full.set_len(MAX_FILE_BYTES).expect("size");
        drop(full);
        let written = async |body: &str, wanted: &str| {
            let log = FirstContact::open(true, &dir, "CAR");
            log.section("/info", body);
            log.step("GET /info");
            assert_eq!(log.reached(), "GET /info");
            log.failed("gone");
            drop(log);
            let mut text = String::new();
            for _ in 0..100 {
                text = tokio::fs::read_to_string(&path).await.unwrap_or_default();
                if text.contains(wanted) && text.ends_with("ended after GET /info: gone\n") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            text
        };
        let text = written("the plist", "/info\nthe plist").await;
        assert!(text.contains("/info\nthe plist"), "{text:.200}");
        let old = dir.join("first-contact-CAR.log.1");
        assert_eq!(std::fs::metadata(old).expect("kept").len(), MAX_FILE_BYTES);
        let text = written("the plist", "/info: same as before").await;
        assert_eq!(text.matches("the plist").count(), 1);
        let text = written("another", "/info\nanother").await;
        assert!(text.contains("/info\nanother"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disabled_log_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("carlink-fc-{}", uuid::Uuid::new_v4()));
        let log = FirstContact::open(false, &dir, "CAR");
        log.section("x", "y");
        log.step("z");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!dir.exists());
    }
}
