//! Secrets (OpenAI API key, Spotify refresh token, geocoder keys).
//!
//! Rules enforced here:
//! * the configuration file holds only the *path* of a key file, never the key;
//! * a [`Secret`] cannot be printed, logged with `{:?}`, serialised or compared
//!   by accident; the only way to the value is [`Secret::expose`];
//! * [`redact`] scrubs key-shaped text from any string before it is logged.

use std::borrow::Cow;
use std::fmt;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// What is shown instead of a secret.
pub const REDACTED: &str = "[REDACTED]";

/// Why a secret could not be loaded. Never contains the secret itself.
#[derive(Debug, Error)]
pub enum SecretError {
    /// The key file does not exist: the owner has not installed the key yet.
    #[error("secret file {} does not exist", .0.display())]
    Missing(PathBuf),
    /// The key file exists but could not be read.
    #[error("cannot read secret file {}: {source}", path.display())]
    Io {
        /// The key file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The file is empty or whitespace only.
    #[error("secret file {} is empty", .0.display())]
    Empty(PathBuf),
    /// The file is not UTF-8 text or contains control characters.
    #[error("secret file {} is not a single line of text", .0.display())]
    Malformed(PathBuf),
    /// The file can be read by group or others.
    #[error("secret file {} has mode {mode:o}; it must be 0600 or stricter", path.display())]
    TooPermissive {
        /// The key file.
        path: PathBuf,
        /// Its permission bits.
        mode: u32,
    },
}

/// A secret string that never prints its value.
///
/// No `Clone`, no `Serialize`, no `PartialEq`: share it as `Arc<Secret>`.
pub struct Secret {
    bytes: Vec<u8>,
}

impl Secret {
    /// Wraps a value obtained elsewhere (tests, OAuth responses). Surrounding
    /// whitespace is removed.
    pub fn new(value: impl Into<String>) -> Self {
        let mut raw: String = value.into();
        let trimmed = raw.trim().as_bytes().to_vec();
        wipe_string(&mut raw);
        Self { bytes: trimmed }
    }

    /// Loads a secret from a file holding exactly one line.
    ///
    /// With `enforce_mode` (the default in config) the file must not be
    /// readable by group or others on Unix; elsewhere the check is skipped.
    pub fn from_file(path: &Path, enforce_mode: bool) -> Result<Self, SecretError> {
        #[cfg(unix)]
        if enforce_mode {
            use std::os::unix::fs::PermissionsExt;
            match std::fs::metadata(path) {
                Ok(meta) => {
                    let mode = meta.permissions().mode() & 0o777;
                    if mode & 0o077 != 0 {
                        return Err(SecretError::TooPermissive {
                            path: path.to_path_buf(),
                            mode,
                        });
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(SecretError::Missing(path.to_path_buf()));
                }
                Err(source) => {
                    return Err(SecretError::Io {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            }
        }
        #[cfg(not(unix))]
        let _ = enforce_mode;

        let mut raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(SecretError::Missing(path.to_path_buf()));
            }
            Err(source) => {
                return Err(SecretError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let parsed = std::str::from_utf8(&raw).map(|text| text.trim().as_bytes().to_vec());
        wipe(&mut raw);
        let bytes = parsed.map_err(|_| SecretError::Malformed(path.to_path_buf()))?;
        if bytes.is_empty() {
            return Err(SecretError::Empty(path.to_path_buf()));
        }
        if bytes.iter().any(|b| b.is_ascii_control()) {
            let mut bytes = bytes;
            wipe(&mut bytes);
            return Err(SecretError::Malformed(path.to_path_buf()));
        }
        Ok(Self { bytes })
    }

    /// The secret value. Call it only at the point of use (building the
    /// `Authorization` header) and never store or log the result.
    pub fn expose(&self) -> &str {
        // Construction guarantees UTF-8; the fallback keeps this panic free.
        std::str::from_utf8(&self.bytes).unwrap_or("")
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// `true` for an empty secret.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// A hint safe to show in Settings: the last four characters of a long
    /// secret, otherwise nothing but the fact that it is set.
    pub fn hint(&self) -> String {
        let text = self.expose();
        let count = text.chars().count();
        if count >= 20 {
            let tail: String = text.chars().skip(count - 4).collect();
            format!("configured (ends in {tail})")
        } else {
            "configured".to_string()
        }
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.bytes);
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

fn wipe(bytes: &mut Vec<u8>) {
    bytes.fill(0);
    // Keep the optimiser from dropping the fill of a buffer about to be freed.
    std::hint::black_box(&*bytes);
    bytes.clear();
}

fn wipe_string(text: &mut String) {
    let mut bytes = std::mem::take(text).into_bytes();
    wipe(&mut bytes);
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
}

/// Removes key-shaped text from a string that is about to be logged or shown:
/// `sk-…` API keys and the token after `Bearer`. Returns the input unchanged
/// (borrowed) when nothing matched.
pub fn redact(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let mut span: Option<(usize, usize)> = None; // (keep, drop) lengths from i
        if at_boundary && rest.starts_with(b"sk-") {
            let len = rest.iter().take_while(|b| is_token_byte(**b)).count();
            if len >= 3 + 8 {
                span = Some((0, len));
            }
        } else if at_boundary && rest.len() > 7 && rest[..7].eq_ignore_ascii_case(b"bearer ") {
            let len = rest[7..].iter().take_while(|b| is_token_byte(**b)).count();
            if len >= 8 {
                span = Some((7, len));
            }
        }
        match span {
            Some((keep, drop)) => {
                let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
                buf.push_str(&text[copied..i + keep]);
                buf.push_str(REDACTED);
                i += keep + drop;
                copied = i;
            }
            None => i += 1,
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_prints() {
        let s = Secret::new("  sk-proj-abcdefghijklmnopqrstuvwxyz  ");
        assert_eq!(s.expose(), "sk-proj-abcdefghijklmnopqrstuvwxyz");
        assert_eq!(format!("{s}"), REDACTED);
        assert_eq!(format!("{s:?}"), "Secret([REDACTED])");
        assert_eq!(format!("{:?}", Some(&s)), "Some(Secret([REDACTED]))");
        assert_eq!(s.hint(), "configured (ends in wxyz)");
        assert_eq!(Secret::new("short").hint(), "configured");
    }

    #[test]
    fn loads_one_line_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("openai_api_key");
        std::fs::write(&path, "sk-test-0123456789abcdef\n").unwrap();
        let s = Secret::from_file(&path, false).unwrap();
        assert_eq!(s.expose(), "sk-test-0123456789abcdef");
        assert_eq!(s.len(), 24);
    }

    #[test]
    fn load_errors_do_not_leak() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert!(matches!(
            Secret::from_file(&missing, false),
            Err(SecretError::Missing(_))
        ));

        let empty = dir.path().join("empty");
        std::fs::write(&empty, " \n").unwrap();
        assert!(matches!(
            Secret::from_file(&empty, false),
            Err(SecretError::Empty(_))
        ));

        let multi = dir.path().join("multi");
        std::fs::write(&multi, "sk-aaaaaaaaaaaa\nsecond line").unwrap();
        let err = Secret::from_file(&multi, false).unwrap_err();
        assert!(matches!(err, SecretError::Malformed(_)));
        assert!(!err.to_string().contains("aaaa"));

        let binary = dir.path().join("binary");
        std::fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            Secret::from_file(&binary, false),
            Err(SecretError::Malformed(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_world_readable_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, "sk-test-0123456789abcdef").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            Secret::from_file(&path, true),
            Err(SecretError::TooPermissive { mode: 0o644, .. })
        ));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(Secret::from_file(&path, true).is_ok());
    }

    #[test]
    fn redacts_keys_and_bearer_tokens() {
        assert_eq!(redact("nothing to see"), "nothing to see");
        assert!(matches!(redact("nothing to see"), Cow::Borrowed(_)));
        assert_eq!(
            redact("key=sk-proj-ABCDEFGH12345678, done"),
            "key=[REDACTED], done"
        );
        assert_eq!(
            redact("Authorization: Bearer abcdefgh.ijklmnop-123 tail"),
            "Authorization: Bearer [REDACTED] tail"
        );
        // Short or embedded look-alikes are left alone.
        assert_eq!(redact("task-sk-1"), "task-sk-1");
        assert_eq!(redact("ask-me-anything-please"), "ask-me-anything-please");
        assert_eq!(redact("sk-short"), "sk-short");
        // Non-ASCII text survives.
        assert_eq!(redact("café sk-abcdefghijkl ok"), "café [REDACTED] ok");
    }
}
