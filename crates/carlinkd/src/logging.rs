//! Log output: one stream to stderr (the journal), without secrets.
//!
//! Two guards keep keys out of the log. Every line passes through
//! [`carlink_core::secret::redact`], and the network libraries never log below
//! DEBUG, because their TRACE output contains request headers.

use std::io::Write;

use tracing::{Level, Metadata};
use tracing_subscriber::filter::{EnvFilter, FilterExt, filter_fn};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;

/// Crates whose TRACE output may hold request headers.
const HEADER_LOGGERS: [&str; 7] = [
    "tungstenite",
    "tokio_tungstenite",
    "hyper",
    "hyper_util",
    "h2",
    "reqwest",
    "rustls",
];

fn header_safe(target: &str, level: Level) -> bool {
    let crate_name = target.split("::").next().unwrap_or(target);
    level != Level::TRACE || !HEADER_LOGGERS.contains(&crate_name)
}

/// Writes redacted text to `W`.
struct Redacting<W: Write>(W);

impl<W: Write> Write for Redacting<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // The formatter hands over one whole event at a time.
        let text = String::from_utf8_lossy(buf);
        self.0
            .write_all(carlink_core::secret::redact(&text).as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

struct Stderr;

impl<'a> MakeWriter<'a> for Stderr {
    type Writer = Redacting<std::io::Stderr>;

    fn make_writer(&'a self) -> Self::Writer {
        Redacting(std::io::stderr())
    }
}

/// Starts logging at `level` (`RUST_LOG` wins when it is set).
pub fn init(level: &str) {
    let levels = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let safe = filter_fn(|meta: &Metadata<'_>| header_safe(meta.target(), *meta.level()));
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(Stderr)
        .with_ansi(false)
        .with_filter(levels.and(safe));
    // A second call (tests) keeps the first subscriber.
    let _ = tracing_subscriber::registry().with(layer).try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_libraries_never_log_at_trace() {
        assert!(!header_safe("tungstenite::handshake::client", Level::TRACE));
        assert!(!header_safe("tokio_tungstenite", Level::TRACE));
        assert!(header_safe("tungstenite::protocol", Level::DEBUG));
        assert!(header_safe("carlink_usb::driver", Level::TRACE));
    }

    #[test]
    fn a_key_in_a_line_is_removed() {
        let mut out = Vec::new();
        let line = "header Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123\n";
        assert_eq!(
            Redacting(&mut out).write(line.as_bytes()).ok(),
            Some(line.len())
        );
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("abcdefghijklmnop"), "{text}");
        assert!(text.ends_with('\n'));
    }
}
