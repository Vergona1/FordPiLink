//! The crate's error type.

use carlink_core::CoreError;
use thiserror::Error;

/// Errors of `carlink-phone`. Anything crossing a service trait is turned
/// into a `ServiceError` by the implementation; this type is for start-up
/// and for local validation.
#[derive(Debug, Error)]
pub enum PhoneError {
    /// A dial string or DTMF string cannot be sent to the telephony service.
    #[error("invalid number: {0}")]
    InvalidNumber(String),
    /// A file used by the phone book cache could not be read or written.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The shared core reported an error (persistence helpers).
    #[error(transparent)]
    Core(#[from] CoreError),
    /// Start-up could not complete.
    #[error("phone start-up failed: {0}")]
    Start(String),
}
