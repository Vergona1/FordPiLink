//! Log output: one stream to stderr (the journal), without secrets.
//!
//! Two guards keep keys out of the log. Every line passes through
//! [`carlink_core::secret::redact`], and the network libraries never log below
//! DEBUG, because their TRACE output contains request headers.
//!
//! librespot uses the `log` crate. Its warnings and errors come here too, as
//! one short line each: it prints whole messages of the account in some.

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

/// The longest line of librespot that is kept, in characters.
const LIBRESPOT_LINE: usize = 240;

/// A run this long is a token or a key; an id in a Spotify address has 22.
const TOKEN_LEN: usize = 32;

/// Hands the warnings and errors of librespot to tracing.
struct Librespot;

impl log::Log for Librespot {
    fn enabled(&self, meta: &log::Metadata<'_>) -> bool {
        meta.level() <= log::Level::Warn && meta.target().starts_with("librespot")
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let from = record.target();
        let text = librespot_line(&record.args().to_string());
        if is_early(&text, STARTED.elapsed()) {
            tracing::info!(target: "librespot", from, "{text}");
        } else if record.level() == log::Level::Error {
            tracing::error!(target: "librespot", from, "{text}");
        } else {
            tracing::warn!(target: "librespot", from, "{text}");
        }
    }

    fn flush(&self) {}
}

/// When the daemon started, as far as the log knows.
static STARTED: std::sync::LazyLock<std::time::Instant> =
    std::sync::LazyLock::new(std::time::Instant::now);

/// The Pi gets its network later than the daemon starts.
const NETWORK_LATE: std::time::Duration = std::time::Duration::from_secs(120);

/// A message that only says that there is no network yet.
fn is_early(text: &str, up: std::time::Duration) -> bool {
    const NO_NETWORK: [&str; 8] = [
        "lookup address",
        "name resolution",
        "access point",
        "apresolve",
        "error trying to connect",
        "unreachable",
        "timed out",
        "service unavailable",
    ];
    let text = text.to_ascii_lowercase();
    up < NETWORK_LATE && NO_NETWORK.iter().any(|words| text.contains(words))
}

/// What of a librespot message may be logged: the first line up to a dumped
/// message, without user names, query strings and tokens.
fn librespot_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    let line = line.split("{\"").next().unwrap_or_default();
    let line = without_users(line);

    let mut out = String::new();
    let mut word = String::new();
    let mut in_query = false;
    let end_word = |word: &mut String, out: &mut String| {
        if word.len() >= TOKEN_LEN {
            out.push('…');
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in line.chars().take(LIBRESPOT_LINE) {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+' | '=' | '%') {
            if !in_query {
                word.push(c);
            }
            continue;
        }
        end_word(&mut word, &mut out);
        let ends_address = c.is_whitespace() || matches!(c, '"' | '\'' | '>' | ')');
        in_query = c == '?' || (in_query && !ends_address);
        if !in_query || c == '?' {
            out.push(c);
        }
    }
    end_word(&mut word, &mut out);
    out
}

/// Blanks the name in `spotify:user:<name>` and `/user/<name>`.
fn without_users(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    let next = |rest: &str| {
        rest.find("user:")
            .into_iter()
            .chain(rest.find("user/"))
            .min()
    };
    while let Some(at) = next(rest) {
        let (before, name) = rest.split_at(at + "user:".len());
        out.push_str(before);
        out.push('…');
        let ends = |c: char| c.is_whitespace() || matches!(c, ':' | '/' | '"' | '\'' | '>' | ')');
        rest = &name[name.find(ends).unwrap_or(name.len())..];
    }
    out + rest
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
    std::sync::LazyLock::force(&STARTED);
    let levels = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let safe = filter_fn(|meta: &Metadata<'_>| header_safe(meta.target(), *meta.level()));
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(Stderr)
        .with_ansi(false)
        .with_filter(levels.and(safe));
    // A second call (tests) keeps the first subscriber.
    let _ = tracing_subscriber::registry().with(layer).try_init();
    if log::set_logger(&Librespot).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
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
    fn no_network_is_no_warning_while_the_pi_starts() {
        let secs = std::time::Duration::from_secs;
        let text = "Failed to resolve all access points, using fallbacks";
        assert!(is_early(text, secs(20)));
        assert!(!is_early(text, secs(200)), "it lasts");
        assert!(!is_early("Track cannot be played", secs(20)));
    }

    #[test]
    fn only_warnings_of_librespot_pass() {
        use log::{Level, Log, Metadata};
        let passes = |target, level| {
            Librespot.enabled(&Metadata::builder().target(target).level(level).build())
        };
        assert!(passes("librespot_connect::spirc", Level::Warn));
        assert!(passes("librespot_core::session", Level::Error));
        assert!(!passes("librespot_core::session", Level::Info));
        assert!(!passes("hyper::client", Level::Error));
    }

    #[test]
    fn librespot_lines_carry_nothing_of_the_account() {
        let line = "wanted track isn't one of the 100 loaded: uri known true, index Some(3)";
        assert_eq!(librespot_line(line), line);
        assert_eq!(
            librespot_line("no <spotify:user:some.one:collection> or hm://x/user/some%20one/y"),
            "no <spotify:user:…:collection> or hm://x/user/…/y"
        );
        assert_eq!(
            librespot_line("tail spotify:user:someone"),
            "tail spotify:user:…"
        );
        assert_eq!(
            librespot_line("a user/one and user:two"),
            "a user/… and user:…"
        );
        assert_eq!(
            librespot_line("failed: https://a.example/f?token=abc&b=c/d (again)"),
            "failed: https://a.example/f? (again)"
        );
        let token = "Ab1-".repeat(12);
        assert_eq!(
            librespot_line(&format!("got {token}, sorry")),
            "got …, sorry"
        );
        assert_eq!(
            librespot_line("Message was {\"name\":\"x\"}"),
            "Message was "
        );
        assert_eq!(librespot_line("Context {\n    uri: 1\n}"), "Context {");
        assert!(librespot_line(&"é b ".repeat(500)).chars().count() <= LIBRESPOT_LINE);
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
