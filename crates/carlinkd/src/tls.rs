//! The one TLS provider of the process.

/// Installs the rustls provider every HTTPS and WSS client uses. Must run
/// before any client is built.
pub fn install() {
    #[cfg(feature = "tls-native")]
    let provider = rustls::crypto::ring::default_provider();
    #[cfg(not(feature = "tls-native"))]
    let provider = rustls_rustcrypto::provider();
    if rustls::crypto::CryptoProvider::install_default(provider).is_err() {
        tracing::debug!("a TLS provider was already installed");
    }
}
