//! The first-contact log (spec 03 §15): what a new car said, kept in a file
//! under `general.log_dir` so the first drive can be studied afterwards.
//!
//! Callers hand over text through a bounded queue; one task appends it with
//! `tokio::fs`, so nothing here blocks the reactor. Never give this module key
//! material, the PIN or a shared secret: it writes what it is given.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::bplist::{self, Value};

/// The file stops growing here; later sessions add nothing.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Entries waiting for the writer; more are dropped.
const QUEUE: usize = 256;
/// Raw HID reports kept per device.
const REPORTS_PER_DEVICE: u8 = 8;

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
struct Inner {
    tx: mpsc::Sender<String>,
    seen: Mutex<Seen>,
    started: Instant,
    last_step: Mutex<Instant>,
}

/// Cheap handle to the log of one session. Does nothing when disabled.
#[derive(Debug, Clone, Default)]
pub(crate) struct FirstContact {
    inner: Option<Arc<Inner>>,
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
        let Some(inner) = &self.inner else {
            return;
        };
        let ms = inner.started.elapsed().as_millis();
        if inner.tx.try_send(format!("[+{ms} ms] {text}\n")).is_err() {
            tracing::debug!("first-contact log queue full; entry dropped");
        }
    }

    /// A titled block of text.
    pub(crate) fn section(&self, title: &str, body: &str) {
        if self.inner.is_some() {
            self.line(&format!("{title}\n{body}"));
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
        let Some(inner) = &self.inner else {
            return;
        };
        let now = Instant::now();
        let took = {
            let mut last = inner
                .last_step
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let took = now.duration_since(*last);
            *last = now;
            took
        };
        self.line(&format!("step {name}: {} ms", took.as_millis()));
    }

    /// A command from the car: written with its whole plist the first time
    /// each `type` is seen.
    pub(crate) fn command(&self, kind: &str, body: &Value) {
        let Some(inner) = &self.inner else {
            return;
        };
        let first = {
            let mut seen = inner
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
            let mut seen = inner
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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

async fn writer(path: PathBuf, mut rx: mpsc::Receiver<String>) {
    if let Some(dir) = path.parent()
        && let Err(error) = tokio::fs::create_dir_all(dir).await
    {
        tracing::warn!(%error, "cannot create the first-contact log directory");
        return;
    }
    let mut written = match tokio::fs::metadata(&path).await {
        Ok(meta) => meta.len(),
        Err(_) => 0,
    };
    if written >= MAX_FILE_BYTES {
        tracing::debug!(path = %path.display(), "first-contact log is full; not adding to it");
        return;
    }
    let mut file = match tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
    {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "cannot open the first-contact log");
            return;
        }
    };
    tracing::info!(path = %path.display(), "writing the first-contact log");
    while let Some(entry) = rx.recv().await {
        if written >= MAX_FILE_BYTES {
            break;
        }
        if file.write_all(entry.as_bytes()).await.is_err() || file.flush().await.is_err() {
            break;
        }
        written = written.saturating_add(entry.len() as u64);
    }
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
    async fn disabled_log_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("carlink-fc-{}", uuid::Uuid::new_v4()));
        let log = FirstContact::open(false, &dir, "CAR");
        log.section("x", "y");
        log.step("z");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!dir.exists());
    }
}
