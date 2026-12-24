//! Error types that cross crate boundaries.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::secret::SecretError;

/// Errors produced by carlink-core itself (config, files, IPC framing).
#[derive(Debug, Error)]
pub enum CoreError {
    /// A file could not be read or written.
    #[error("I/O error on {}: {source}", path.display())]
    Io {
        /// The file or directory involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The configuration file is not valid TOML or has a wrongly typed value.
    #[error("configuration parse error: {0}")]
    ConfigParse(String),
    /// The configuration parsed but contains values that cannot work.
    #[error("invalid configuration: {}", .0.join("; "))]
    ConfigInvalid(Vec<String>),
    /// A secret (API key, token) could not be loaded.
    #[error(transparent)]
    Secret(#[from] SecretError),
    /// An IPC line could not be encoded or decoded.
    #[error("IPC message error: {0}")]
    Ipc(String),
    /// A value handed to a core type breaks one of its invariants.
    #[error("invalid value: {0}")]
    Invalid(String),
}

/// The error every service trait returns.
///
/// It is `Clone + Serialize` on purpose: the same value is shown as a toast by
/// the shell, returned to the language model as a tool result and logged.
/// Messages must be short and must never contain secrets.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", content = "message", rename_all = "snake_case")]
pub enum ServiceError {
    /// The backing service is not running or not connected yet (Waydroid still
    /// booting, no phone paired, no CarPlay session, no internet).
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// Nothing matched (no such contact, no search result, no active call).
    #[error("not found: {0}")]
    NotFound(String),
    /// The caller passed something unusable.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// The operation did not finish in time.
    #[error("timed out: {0}")]
    Timeout(String),
    /// Refused by policy (motion gate with the flag off, missing credentials,
    /// account not premium, pairing closed).
    #[error("not allowed: {0}")]
    Denied(String),
    /// This implementation cannot do the operation at all.
    #[error("not supported: {0}")]
    NotSupported(String),
    /// The backing service answered with an error.
    #[error("{0}")]
    Backend(String),
}

/// Result alias used by all service traits.
pub type ServiceResult<T> = Result<T, ServiceError>;

impl ServiceError {
    /// Stable machine-readable kind, the same string serde uses.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "unavailable",
            Self::NotFound(_) => "not_found",
            Self::InvalidArgument(_) => "invalid_argument",
            Self::Timeout(_) => "timeout",
            Self::Denied(_) => "denied",
            Self::NotSupported(_) => "not_supported",
            Self::Backend(_) => "backend",
        }
    }

    /// The detail text without the kind prefix.
    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(m)
            | Self::NotFound(m)
            | Self::InvalidArgument(m)
            | Self::Timeout(m)
            | Self::Denied(m)
            | Self::NotSupported(m)
            | Self::Backend(m) => m,
        }
    }

    /// Puts what was tried in front of the detail text.
    pub fn context(mut self, what: &str) -> Self {
        let (Self::Unavailable(m)
        | Self::NotFound(m)
        | Self::InvalidArgument(m)
        | Self::Timeout(m)
        | Self::Denied(m)
        | Self::NotSupported(m)
        | Self::Backend(m)) = &mut self;
        *m = format!("{what}: {m}");
        self
    }

    /// `true` when trying again later may succeed without changing the request.
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Unavailable(_) | Self::Timeout(_))
    }

    /// Shorthand constructors.
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::Unavailable(msg.into())
    }
    /// See [`ServiceError::NotFound`].
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }
    /// See [`ServiceError::InvalidArgument`].
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidArgument(msg.into())
    }
    /// See [`ServiceError::Timeout`].
    pub fn timeout(msg: impl Into<String>) -> Self {
        Self::Timeout(msg.into())
    }
    /// See [`ServiceError::Denied`].
    pub fn denied(msg: impl Into<String>) -> Self {
        Self::Denied(msg.into())
    }
    /// See [`ServiceError::NotSupported`].
    pub fn not_supported(msg: impl Into<String>) -> Self {
        Self::NotSupported(msg.into())
    }
    /// Wraps any backend error text, with secrets redacted.
    pub fn backend(msg: impl std::fmt::Display) -> Self {
        Self::Backend(crate::secret::redact(&msg.to_string()).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_error_round_trips_as_json() {
        let e = ServiceError::denied("video is off while moving");
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"denied","message":"video is off while moving"}"#
        );
        let back: ServiceError = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e);
        assert_eq!(e.kind(), "denied");
        assert_eq!(e.message(), "video is off while moving");
    }

    #[test]
    fn backend_errors_are_redacted() {
        let e = ServiceError::backend("401 for key sk-proj-ABCDEFGH12345678");
        assert!(!e.to_string().contains("ABCDEFGH"));
    }

    #[test]
    fn context_keeps_the_kind() {
        let e = ServiceError::denied("no premium account").context("Could not play that");
        assert_eq!(
            e,
            ServiceError::denied("Could not play that: no premium account")
        );
    }

    #[test]
    fn retryable_kinds() {
        assert!(ServiceError::unavailable("x").is_retryable());
        assert!(ServiceError::timeout("x").is_retryable());
        assert!(!ServiceError::not_found("x").is_retryable());
    }
}
