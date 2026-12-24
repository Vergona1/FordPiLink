//! Estimated spend and the daily budget (spec 08 section 10).
//!
//! The OpenAI client reports what it used as [`Usage`]; [`SpendMeter`] prices it with
//! `[assistant.pricing]` and books it on the local day in `assistant.usage_path`. New sessions
//! are refused once the day reaches `assistant.daily_budget_usd`. This is an estimate: the limit
//! set on the OpenAI project is the real protection.
//!
//! Amounts are kept per day instead of as one running total with a reset, because the Pi has no
//! battery-backed clock: a wrong clock at boot books a little on the wrong day, but can neither
//! wipe the totals nor block the assistant until some future date.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use carlink_core::apps::AssistantSpend;
use carlink_core::config::Config;
use carlink_core::config::assistant::{AssistantConfig, PricingConfig};
use carlink_core::fsutil::write_atomic;
use serde::{Deserialize, Serialize};

/// Days kept in the file; the oldest are dropped first.
const MAX_DAYS: usize = 400;

/// Something OpenAI bills for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Usage {
    /// One Responses request.
    Responses {
        /// Input tokens. Cached ones are priced as uncached, so the estimate errs high.
        input_tokens: u64,
        /// Output tokens, reasoning included.
        output_tokens: u64,
    },
    /// Audio sent to the transcriber.
    Transcription {
        /// Length, s.
        seconds: f64,
    },
    /// Speech received from the speech model.
    Speech {
        /// Length, s.
        seconds: f64,
    },
    /// Open time of a GPT-Live session. The service reports a running total: charge the
    /// difference since the last report.
    Live {
        /// Length, s.
        seconds: f64,
    },
}

impl Usage {
    /// The estimated price in US dollars.
    pub fn cost_usd(&self, p: &PricingConfig) -> f64 {
        let minutes = |seconds: f64, price: f32| seconds / 60.0 * f64::from(price);
        match *self {
            Self::Responses {
                input_tokens,
                output_tokens,
            } => {
                (input_tokens as f64 * f64::from(p.responses_input_usd_per_mtok)
                    + output_tokens as f64 * f64::from(p.responses_output_usd_per_mtok))
                    / 1e6
            }
            Self::Transcription { seconds } => minutes(seconds, p.transcription_usd_per_min),
            Self::Speech { seconds } => minutes(seconds, p.speech_usd_per_min),
            Self::Live { seconds } => minutes(seconds, p.live_usd_per_min),
        }
    }
}

/// The file: US dollars per local day (`YYYY-MM-DD`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    days: BTreeMap<String, f64>,
}

impl Book {
    /// Reads the file. `None` when there is none yet or it cannot be used.
    fn load(path: &Path) -> Option<Self> {
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(error = %e, "the assistant usage file cannot be read");
                }
                return None;
            }
        };
        match serde_json::from_slice::<Self>(&data) {
            Ok(mut book) => {
                book.days.retain(|_, usd| usd.is_finite() && *usd >= 0.0);
                Some(book)
            }
            Err(e) => {
                tracing::warn!(error = %e, "the assistant usage file is damaged; counting from zero");
                None
            }
        }
    }

    fn add(&mut self, day: &str, usd: f64) {
        *self.days.entry(day.to_string()).or_default() += usd;
        while self.days.len() > MAX_DAYS {
            self.days.pop_first();
        }
    }

    /// The totals of `day` and of its month.
    fn spend(&self, day: &str, daily_budget_usd: f32) -> AssistantSpend {
        let month = day.get(..7).unwrap_or(day);
        let month_usd: f64 = self
            .days
            .iter()
            .filter(|(d, _)| d.starts_with(month))
            .map(|(_, usd)| usd)
            .sum();
        AssistantSpend {
            today_usd: self.days.get(day).copied().unwrap_or_default() as f32,
            month_usd: month_usd as f32,
            daily_budget_usd,
        }
    }
}

struct Inner {
    path: PathBuf,
    pricing: PricingConfig,
    daily_budget_usd: f32,
    book: Mutex<Book>,
    /// Totals changed since the last write.
    dirty: AtomicBool,
    /// Held while writing, so an older snapshot never replaces a newer one.
    file: Mutex<()>,
}

/// Adds up the estimated spend. Cheap to clone; all clones share the totals.
#[derive(Clone)]
pub struct SpendMeter {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SpendMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpendMeter")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

impl SpendMeter {
    /// Loads the totals from `assistant.usage_path`.
    pub fn from_config(cfg: &AssistantConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                path: cfg.usage_path.clone(),
                pricing: cfg.pricing,
                daily_budget_usd: cfg.daily_budget_usd,
                book: Mutex::new(Book::load(&cfg.usage_path).unwrap_or_default()),
                dirty: AtomicBool::new(false),
                file: Mutex::new(()),
            }),
        }
    }

    /// Books `usage` on today's total. In memory only: call [`save`](Self::save) afterwards.
    pub fn charge(&self, usage: Usage) {
        let usd = usage.cost_usd(&self.inner.pricing);
        if usd.is_finite() && usd > 0.0 {
            lock(&self.inner.book).add(&today(), usd);
            self.inner.dirty.store(true, Ordering::SeqCst);
        }
    }

    /// The totals as of now.
    pub fn spend(&self) -> AssistantSpend {
        lock(&self.inner.book).spend(&today(), self.inner.daily_budget_usd)
    }

    /// Writes the totals to disk when they changed. A failure is logged; the totals in memory
    /// keep counting and the next call tries again.
    pub async fn save(&self) {
        let inner = Arc::clone(&self.inner);
        if let Err(e) = tokio::task::spawn_blocking(move || inner.write()).await {
            tracing::warn!(error = %e, "writing the assistant usage file failed");
        }
    }
}

impl Inner {
    fn write(&self) {
        let _file = lock(&self.file);
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let snapshot = lock(&self.book).clone();
        let result = serde_json::to_vec_pretty(&snapshot)
            .map_err(|e| e.to_string())
            .and_then(|data| write_atomic(&self.path, &data).map_err(|e| e.to_string()));
        if let Err(error) = result {
            self.dirty.store(true, Ordering::SeqCst);
            tracing::warn!(%error, "the assistant usage file cannot be written");
        }
    }
}

/// Estimated cost so far, from `assistant.usage_path`. `None` when nothing has been recorded.
/// For `SettingsSnapshot.assistant_spend`.
pub fn spend(cfg: &Config) -> Option<AssistantSpend> {
    let a = &cfg.assistant;
    Book::load(&a.usage_path).map(|book| book.spend(&today(), a.daily_budget_usd))
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn usage_is_priced_from_the_configuration() {
        let p = PricingConfig {
            live_usd_per_min: 0.05,
            responses_input_usd_per_mtok: 0.10,
            responses_output_usd_per_mtok: 0.50,
            transcription_usd_per_min: 0.02,
            speech_usd_per_min: 0.03,
        };
        let tokens = Usage::Responses {
            input_tokens: 2_000_000,
            output_tokens: 1_000_000,
        };
        assert!(close(tokens.cost_usd(&p), 0.70));
        assert!(close(
            Usage::Transcription { seconds: 30.0 }.cost_usd(&p),
            0.01
        ));
        assert!(close(Usage::Speech { seconds: 120.0 }.cost_usd(&p), 0.06));
        assert!(close(Usage::Live { seconds: 60.0 }.cost_usd(&p), 0.05));
    }

    #[test]
    fn days_and_months_are_added_up_separately() {
        let mut book = Book::default();
        book.add("2026-11-30", 4.0);
        book.add("2026-12-01", 1.0);
        book.add("2026-12-23", 0.5);
        book.add("2026-12-23", 0.25);
        let s = book.spend("2026-12-23", 2.0);
        assert_eq!((s.today_usd, s.month_usd), (0.75, 1.75));
        assert!(!s.is_exhausted());
        // A new day starts at zero; a clock that jumps back finds that day's own total.
        assert_eq!(book.spend("2026-12-24", 2.0).today_usd, 0.0);
        assert!(book.spend("2026-11-30", 2.0).is_exhausted());
    }

    #[test]
    fn old_days_are_dropped() {
        let mut book = Book::default();
        for i in 0..MAX_DAYS + 5 {
            book.add(&format!("{i:04}"), 1.0);
        }
        assert_eq!(book.days.len(), MAX_DAYS);
        assert!(!book.days.contains_key("0004"));
        assert!(book.days.contains_key("0005"));
    }

    #[tokio::test]
    async fn totals_survive_a_restart() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut cfg = Config::default();
        cfg.assistant.usage_path = dir.path().join("state/usage.json");
        assert_eq!(spend(&cfg), None, "nothing recorded yet");

        let meter = SpendMeter::from_config(&cfg.assistant);
        meter.charge(Usage::Live { seconds: 600.0 });
        meter.save().await;
        assert!((spend(&cfg).expect("recorded").today_usd - 0.5).abs() < 1e-4);

        let again = SpendMeter::from_config(&cfg.assistant);
        again.charge(Usage::Live { seconds: 600.0 });
        assert!((again.spend().today_usd - 1.0).abs() < 1e-4);
    }

    #[tokio::test]
    async fn a_damaged_file_counts_from_zero_and_is_replaced() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut cfg = Config::default();
        cfg.assistant.usage_path = dir.path().join("usage.json");
        std::fs::write(&cfg.assistant.usage_path, "{\"days\":").expect("write");
        assert_eq!(spend(&cfg), None);
        let meter = SpendMeter::from_config(&cfg.assistant);
        meter.charge(Usage::Speech { seconds: 60.0 });
        meter.save().await;
        assert!(spend(&cfg).expect("replaced").today_usd > 0.0);
    }
}
