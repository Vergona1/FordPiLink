//! The error type of `carlink-media`.

use carlink_core::ServiceError;

/// Everything that can go wrong in capture, encode, input injection and audio I/O.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    /// No H.264 encoder is compiled in or it could not be started.
    #[error("no H.264 encoder available: {0}")]
    NoEncoder(String),
    /// The encoder rejected a frame or a parameter.
    #[error("encoder failed: {0}")]
    Encoder(String),
    /// The external encoder process failed.
    #[error("external encoder: {0}")]
    ExternalEncoder(String),
    /// A frame does not match its declared geometry or format.
    #[error("invalid frame: {0}")]
    InvalidFrame(String),
    /// The capture protocol failed.
    #[error("capture: {0}")]
    Capture(String),
    /// A capture or input back end that this platform cannot provide.
    #[error("`{0}` is not available on this platform")]
    Unsupported(&'static str),
    /// The uinput device could not be created or written.
    #[error("uinput: {0}")]
    Uinput(String),
    /// A configuration value that cannot work.
    #[error("invalid media configuration: {0}")]
    Config(String),
    /// PipeWire helper processes or the audio graph failed.
    #[error("audio: {0}")]
    Audio(String),
    /// A helper process or service did not answer within its bound.
    #[error("timed out: {0}")]
    Timeout(String),
    /// An I/O error with a short description of the operation.
    #[error("I/O during {what}: {source}")]
    Io {
        /// What was being done.
        what: &'static str,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// What was being done when the compositor's socket could not be opened.
pub(crate) const CONNECTING: &str = "connecting to the compositor";

impl MediaError {
    /// The compositor has not started yet, or is starting again.
    pub(crate) fn is_compositor_absent(&self) -> bool {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        matches!(self, Self::Io { what: CONNECTING, source }
            if matches!(source.kind(), NotFound | ConnectionRefused))
    }
}

impl From<MediaError> for ServiceError {
    fn from(err: MediaError) -> Self {
        match err {
            MediaError::Unsupported(what) => Self::not_supported(what),
            MediaError::Config(msg) => Self::invalid(msg),
            MediaError::Timeout(msg) => Self::timeout(msg),
            other => Self::backend(other),
        }
    }
}
