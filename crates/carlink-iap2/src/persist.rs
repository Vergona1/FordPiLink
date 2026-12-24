//! The two files of `[iap2]` that the driver owns: the start strategy that
//! worked (`strategy_path`) and the generated device UUID (`device_uuid_path`).
//!
//! No failure here is fatal: a file that cannot be read or written costs a
//! warning, and the session runs with the configuration.

use std::path::{Path, PathBuf};
use std::time::Duration;

use carlink_core::config::{Iap2Config, Iap2StartStrategy};
use carlink_core::fsutil;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::session::{generate_uuid, normalize_uuid};

/// Longest the end of a run waits for a strategy write to reach the disk.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Content of `strategy_path`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct StrategyRecord {
    /// The strategy to start with.
    strategy: Iap2StartStrategy,
    /// `iap2.start_strategy` when the record was written. When the owner has
    /// changed the setting since, the setting wins over the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    configured: Option<Iap2StartStrategy>,
}

/// Reads the remembered strategy. `None` keeps the configured one.
fn load_strategy(path: &Path, configured: Iap2StartStrategy) -> Option<Iap2StartStrategy> {
    let data = match fsutil::read_optional(path) {
        Ok(Some(data)) => data,
        Ok(None) => {
            debug!(path = %path.display(), "iap2: no remembered start strategy");
            return None;
        }
        Err(e) => {
            warn!(error = %e, "iap2: remembered start strategy not readable");
            return None;
        }
    };
    let record: StrategyRecord = match serde_json::from_slice(&data) {
        Ok(record) => record,
        Err(e) => {
            warn!(path = %path.display(), error = %e, "iap2: remembered start strategy ignored");
            return None;
        }
    };
    if record.configured.is_some_and(|c| c != configured) {
        info!(
            ?configured,
            remembered = ?record.strategy,
            "iap2: iap2.start_strategy was changed; the remembered strategy is dropped"
        );
        return None;
    }
    info!(strategy = ?record.strategy, "iap2: using the remembered start strategy");
    Some(record.strategy)
}

fn store_strategy(path: &Path, record: StrategyRecord) {
    let written = serde_json::to_vec(&record)
        .map_err(|e| e.to_string())
        .and_then(|data| fsutil::write_atomic(path, &data).map_err(|e| e.to_string()));
    match written {
        Ok(()) => info!(strategy = ?record.strategy, "iap2: start strategy remembered"),
        Err(e) => warn!(error = %e, "iap2: start strategy not stored"),
    }
}

/// Stores `strategy` for the next runs with this configuration. For a caller
/// that tried a strategy with `iap2.persist_strategy` off and saw it work.
pub async fn remember_strategy(cfg: &Iap2Config, strategy: Iap2StartStrategy) {
    if !cfg.persist_strategy {
        return;
    }
    let path = cfg.strategy_path.clone();
    let record = StrategyRecord {
        strategy,
        configured: Some(cfg.start_strategy),
    };
    let _ = tokio::task::spawn_blocking(move || store_strategy(&path, record)).await;
}

/// Reads the device UUID, or generates and stores one. `None` when it can be
/// neither read nor stored; the session then derives a stable one.
fn load_or_create_uuid(path: &Path) -> Option<String> {
    match fsutil::read_optional(path) {
        Ok(Some(data)) => {
            if let Some(uuid) = normalize_uuid(String::from_utf8_lossy(&data).trim()) {
                return Some(uuid);
            }
            warn!(path = %path.display(), "iap2: stored device UUID is damaged; making a new one");
        }
        Ok(None) => {}
        Err(e) => {
            warn!(error = %e, "iap2: device UUID not readable");
            return None;
        }
    }
    let uuid = generate_uuid();
    match fsutil::write_atomic(path, uuid.as_bytes()) {
        Ok(()) => {
            info!(path = %path.display(), "iap2: device UUID generated and stored");
            Some(uuid)
        }
        Err(e) => {
            warn!(error = %e, "iap2: device UUID not stored");
            None
        }
    }
}

/// What the files said at the start of a run.
#[derive(Debug, Default)]
pub(crate) struct Loaded {
    pub(crate) strategy: Option<Iap2StartStrategy>,
    pub(crate) device_uuid: Option<String>,
}

/// Reads the files off the async threads. The UUID is only looked up when
/// `need_uuid`.
pub(crate) async fn load(cfg: &Iap2Config, need_uuid: bool) -> Loaded {
    let strategy_path = cfg.persist_strategy.then(|| cfg.strategy_path.clone());
    let uuid_path = need_uuid.then(|| cfg.device_uuid_path.clone());
    let configured = cfg.start_strategy;
    tokio::task::spawn_blocking(move || Loaded {
        strategy: strategy_path.and_then(|path| load_strategy(&path, configured)),
        device_uuid: uuid_path.and_then(|path| load_or_create_uuid(&path)),
    })
    .await
    .unwrap_or_else(|e| {
        warn!(error = %e, "iap2: reading the stored state failed");
        Loaded::default()
    })
}

/// Remembers the start strategy without holding up the link: writes run in
/// the background and in order, and [`settle`](Self::settle) waits for them.
#[derive(Debug)]
pub(crate) struct StrategyStore {
    /// `None` when `iap2.persist_strategy` is off.
    path: Option<PathBuf>,
    configured: Iap2StartStrategy,
    stored: Option<Iap2StartStrategy>,
    writing: Option<JoinHandle<()>>,
}

impl StrategyStore {
    /// `loaded` is what the file held for this configuration.
    pub(crate) fn new(cfg: &Iap2Config, loaded: Option<Iap2StartStrategy>) -> Self {
        Self {
            path: cfg.persist_strategy.then(|| cfg.strategy_path.clone()),
            configured: cfg.start_strategy,
            stored: loaded,
            writing: None,
        }
    }

    /// Stores `strategy` when the file does not hold it already.
    pub(crate) fn record(&mut self, strategy: Iap2StartStrategy) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if self.stored == Some(strategy) {
            return;
        }
        self.stored = Some(strategy);
        let record = StrategyRecord {
            strategy,
            configured: Some(self.configured),
        };
        let previous = self.writing.take();
        self.writing = Some(tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let _ = tokio::task::spawn_blocking(move || store_strategy(&path, record)).await;
        }));
    }

    /// Waits, bounded, until what was recorded is on the disk.
    pub(crate) async fn settle(&mut self) {
        if let Some(writing) = self.writing.take()
            && tokio::time::timeout(WRITE_TIMEOUT, writing).await.is_err()
        {
            warn!("iap2: storing the start strategy takes too long; not waiting");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Iap2StartStrategy::{Modern, RejectStartSession};

    #[test]
    fn strategy_file_round_trips_and_yields_to_a_changed_setting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("iap2").join("strategy.json");
        assert_eq!(load_strategy(&path, RejectStartSession), None);
        store_strategy(
            &path,
            StrategyRecord {
                strategy: Modern,
                configured: Some(RejectStartSession),
            },
        );
        assert_eq!(load_strategy(&path, RejectStartSession), Some(Modern));
        // The owner edited iap2.start_strategy: the old record does not count.
        assert_eq!(load_strategy(&path, Modern), None);
    }

    #[test]
    fn strategy_file_without_the_setting_is_accepted_and_garbage_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("strategy.json");
        std::fs::write(&path, br#"{"strategy":"modern"}"#).unwrap();
        assert_eq!(load_strategy(&path, RejectStartSession), Some(Modern));
        for bad in [&b""[..], b"modern", br#"{"strategy":"other"}"#] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(load_strategy(&path, RejectStartSession), None);
        }
    }

    #[test]
    fn device_uuid_is_generated_once_and_replaced_only_when_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uuid");
        let first = load_or_create_uuid(&path).unwrap();
        assert_eq!(normalize_uuid(&first), Some(first.clone()));
        assert_eq!(load_or_create_uuid(&path), Some(first.clone()));
        std::fs::write(&path, format!("{}\n", first.to_lowercase())).unwrap();
        assert_eq!(load_or_create_uuid(&path), Some(first.clone()));
        std::fs::write(&path, b"cut off").unwrap();
        let second = load_or_create_uuid(&path).unwrap();
        assert_ne!(second, first);
        assert_eq!(load_or_create_uuid(&path), Some(second));
    }

    #[test]
    fn device_uuid_that_cannot_be_stored_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        // The parent of the path is a file, so nothing can be written there.
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(load_or_create_uuid(&file.join("uuid")), None);
    }
}
