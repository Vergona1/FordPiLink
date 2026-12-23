//! Recent destinations, persisted atomically with owner-only permissions.
//!
//! Destinations are personal data: the file is written 0600 and never logged.
//!
//! Writes happen on one dedicated thread, fed by a channel. The caller holds
//! the list lock only for the in-memory change, never for disk I/O, and writes
//! land in the order they were made (the newest list always wins on disk).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};

use carlink_core::CoreError;
use carlink_core::fsutil;
use carlink_core::nav::Destination;

/// What the writer thread receives.
#[derive(Debug)]
enum Job {
    /// Write this list.
    Save(Snapshot),
    /// Reply once every earlier job is on disk.
    Flush(SyncSender<()>),
}

/// The file contents to write, taken while the list is locked.
#[derive(Debug)]
struct Snapshot {
    path: PathBuf,
    bytes: Vec<u8>,
}

/// The recents list shared by the car screen, the web app and the assistant.
#[derive(Debug)]
pub struct RecentStore {
    path: PathBuf,
    limit: usize,
    items: Vec<Destination>,
    writer: Sender<Job>,
}

impl RecentStore {
    /// Loads the list. A missing or unreadable file starts empty; a corrupt
    /// file is set aside so the next save does not overwrite evidence.
    pub fn load(path: &Path, limit: usize) -> Self {
        let mut items = match fsutil::read_optional(path) {
            Ok(Some(bytes)) => match serde_json::from_slice::<Vec<Destination>>(&bytes) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "recents file is corrupt; starting empty");
                    let mut aside = path.as_os_str().to_owned();
                    aside.push(".corrupt");
                    let _ = std::fs::rename(path, PathBuf::from(aside));
                    Vec::new()
                }
            },
            Ok(None) => Vec::new(),
            Err(e) => {
                tracing::warn!(error = %e, "recents file unreadable; starting empty");
                Vec::new()
            }
        };
        items.truncate(limit);
        Self {
            path: path.to_path_buf(),
            limit,
            items,
            writer: spawn_writer(),
        }
    }

    /// Inserts `dest` at the top, replacing an earlier entry with the same
    /// label and place. The file is written in the background; call
    /// [`RecentStore::flush`] to wait for it.
    pub fn push(&mut self, dest: Destination) -> Result<(), CoreError> {
        self.items
            .retain(|d| !(d.label.eq_ignore_ascii_case(&dest.label) && d.coords == dest.coords));
        self.items.insert(0, dest);
        self.items.truncate(self.limit);
        let bytes = serde_json::to_vec_pretty(&self.items)
            .map_err(|e| CoreError::Ipc(format!("recents encode: {e}")))?;
        self.writer
            .send(Job::Save(Snapshot {
                path: self.path.clone(),
                bytes,
            }))
            .map_err(|_| CoreError::Ipc("recents writer stopped".into()))
    }

    /// Blocks until every save made so far is on disk.
    pub fn flush(&self) {
        let (tx, rx) = mpsc::sync_channel(0);
        if self.writer.send(Job::Flush(tx)).is_ok() {
            let _ = rx.recv();
        }
    }

    /// The newest `limit` entries.
    pub fn list(&self, limit: usize) -> Vec<Destination> {
        self.items.iter().take(limit).cloned().collect()
    }
}

/// Starts the one thread that writes the recents file, in order. It stops
/// when the store is dropped.
fn spawn_writer() -> Sender<Job> {
    let (tx, rx): (Sender<Job>, Receiver<Job>) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("recents-writer".into())
        .spawn(move || {
            for job in rx {
                match job {
                    Job::Save(snap) => {
                        if let Err(e) = fsutil::write_atomic_private(&snap.path, &snap.bytes) {
                            tracing::warn!(error = %e, "could not save recent destinations");
                        }
                    }
                    Job::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
    if let Err(e) = spawned {
        // Without the thread, pushes fail with a clear error instead of hanging.
        tracing::error!(error = %e, "could not start the recents writer");
    }
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::nav::{DestinationSource, GeoPoint};

    #[test]
    fn push_dedupes_truncates_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dest.json");
        let mut store = RecentStore::load(&path, 2);
        let a = Destination::from_coords("A", GeoPoint::new(1.0, 1.0), DestinationSource::Screen);
        let b = Destination::from_query("B", DestinationSource::Screen);
        let a2 = Destination::from_coords("a", GeoPoint::new(1.0, 1.0), DestinationSource::Screen);
        store.push(a).unwrap();
        store.push(b).unwrap();
        store.push(a2).unwrap();
        let labels: Vec<String> = store.list(10).into_iter().map(|d| d.label).collect();
        assert_eq!(labels, vec!["a".to_string(), "B".to_string()]);

        store.flush();
        let reloaded = RecentStore::load(&path, 2);
        assert_eq!(reloaded.list(10).len(), 2);
    }

    #[test]
    fn the_last_save_wins_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dest.json");
        let mut store = RecentStore::load(&path, 10);
        for i in 0..20 {
            let d = Destination::from_query(format!("place {i}"), DestinationSource::Screen);
            store.push(d).unwrap();
        }
        store.flush();
        let reloaded = RecentStore::load(&path, 10);
        assert_eq!(reloaded.list(1)[0].label, "place 19");
    }

    #[test]
    fn corrupt_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dest.json");
        std::fs::write(&path, b"{not json").unwrap();
        let store = RecentStore::load(&path, 5);
        assert!(store.list(5).is_empty());
        assert!(dir.path().join("dest.json.corrupt").exists());
    }
}
