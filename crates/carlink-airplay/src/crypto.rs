//! Thin wrappers over the pure-Rust RustCrypto crates. Every primitive the
//! session needs goes through this file, so a crate API change touches one
//! place. Nothing here logs or stores key material.

use aes::Aes128;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, AeadInOut, KeyInit, Payload};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use rand::Rng;
use sha2::{Digest, Sha512};
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey as XPublicKey, StaticSecret};

/// Failure of an AEAD or key operation. Carries no key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    /// The authentication tag did not verify.
    #[error("authentication failed")]
    Auth,
    /// A key or signature had the wrong shape.
    #[error("malformed key material")]
    Malformed,
}

/// `N` random bytes from the thread RNG.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    rand::rng().fill_bytes(&mut out);
    out
}

/// SHA-512 over the concatenation of `parts`.
pub fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// HKDF-SHA-512 extract-then-expand to 32 bytes (spec 03 §6.1).
pub fn hkdf32(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let hk = Hkdf::<Sha512>::new(Some(salt), ikm);
    let mut out = [0u8; 32];
    // 32 bytes is far below the 255 * 64 expansion limit, so expand cannot fail.
    let _ = hk.expand(info, &mut out);
    out
}

/// ChaCha20-Poly1305 encryption; output is ciphertext followed by the 16-byte tag.
pub fn aead_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher
        .encrypt(
            nonce.into(),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| CryptoError::Malformed)
}

/// ChaCha20-Poly1305 encryption in place: `buf` becomes the ciphertext and the
/// 16-byte tag is returned, so large frames are never copied.
pub fn aead_seal_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
) -> Result<[u8; 16], CryptoError> {
    let cipher = ChaCha20Poly1305::new(key.into());
    let tag = cipher
        .encrypt_inout_detached(nonce.into(), aad, buf.into())
        .map_err(|_| CryptoError::Malformed)?;
    let mut out = [0u8; 16];
    out.copy_from_slice(&tag);
    Ok(out)
}

/// ChaCha20-Poly1305 decryption of `ciphertext || tag`.
pub fn aead_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(nonce.into(), Payload { msg: sealed, aad })
        .map_err(|_| CryptoError::Auth)
}

/// 96-bit nonce from a label: four zero bytes followed by the eight label bytes.
pub fn nonce_from_label(label: &[u8; 8]) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(label);
    n
}

/// 96-bit nonce from a counter: four zero bytes followed by the little-endian counter.
pub fn nonce_from_counter(counter: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_le_bytes());
    n
}

/// AES-128-CTR with a 128-bit big-endian counter. The keystream is continuous
/// across calls, which is what the screen stream needs (spec 03 §8.3).
pub struct AesCtr {
    inner: ctr::Ctr128BE<Aes128>,
}

impl AesCtr {
    /// Starts a keystream from `key` and `iv`.
    pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        Self {
            inner: ctr::Ctr128BE::<Aes128>::new(key.into(), iv.into()),
        }
    }

    /// XORs the next `buf.len()` keystream bytes into `buf`.
    pub fn apply(&mut self, buf: &mut [u8]) {
        self.inner.apply_keystream(buf);
    }
}

/// The stream key pair of spec 03 §8.3: `SHA-512("AirPlayStreamKey" | sid | key)[0..16]`
/// and the same with `AirPlayStreamIV`.
pub fn screen_aes_key_iv(stream_id: u64, session_key: &[u8; 16]) -> ([u8; 16], [u8; 16]) {
    let sid = stream_id.to_string();
    let k = sha512(&[b"AirPlayStreamKey", sid.as_bytes(), session_key]);
    let v = sha512(&[b"AirPlayStreamIV", sid.as_bytes(), session_key]);
    let mut key = [0u8; 16];
    let mut iv = [0u8; 16];
    key.copy_from_slice(&k[..16]);
    iv.copy_from_slice(&v[..16]);
    (key, iv)
}

/// Ed25519 signing key from a 32-byte seed.
pub fn ed25519_from_seed(seed: &[u8; 32]) -> SigningKey {
    SigningKey::from_bytes(seed)
}

/// Ed25519 public key bytes for a signing key.
pub fn ed25519_public(key: &SigningKey) -> [u8; 32] {
    key.verifying_key().to_bytes()
}

/// Ed25519 signature over `msg`.
pub fn ed25519_sign(key: &SigningKey, msg: &[u8]) -> [u8; 64] {
    let sig: Signature = key.sign(msg);
    sig.to_bytes()
}

/// Ed25519 verification. Returns `false` for a malformed key or a bad signature.
pub fn ed25519_verify(public: &[u8], msg: &[u8], signature: &[u8]) -> bool {
    let Ok(pk) = <[u8; 32]>::try_from(public) else {
        return false;
    };
    let Ok(sig) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk) else {
        return false;
    };
    vk.verify(msg, &Signature::from_bytes(&sig)).is_ok()
}

/// An ephemeral X25519 key pair.
pub struct X25519Pair {
    secret: StaticSecret,
    public: [u8; 32],
}

impl X25519Pair {
    /// A fresh random key pair.
    pub fn generate() -> Self {
        Self::from_seed(random_bytes::<32>())
    }

    /// Key pair from fixed bytes (tests).
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let secret = StaticSecret::from(seed);
        let public = XPublicKey::from(&secret).to_bytes();
        Self { secret, public }
    }

    /// Our public key.
    pub fn public(&self) -> [u8; 32] {
        self.public
    }

    /// Diffie-Hellman with the peer's public key.
    pub fn shared(&self, peer: &[u8; 32]) -> [u8; 32] {
        let peer = XPublicKey::from(*peer);
        self.secret.diffie_hellman(&peer).to_bytes()
    }
}

/// Constant-time equality for proofs and tags.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

impl std::fmt::Debug for X25519Pair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Only the public half is printable.
        f.debug_struct("X25519Pair")
            .field("public", &hex_text(&self.public))
            .finish_non_exhaustive()
    }
}

fn hex_text(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn screen_key_vector_for_zero_session_key() {
        // Known answer from spec 03 §8.3 (stream id 0, zero session key).
        let (key, iv) = screen_aes_key_iv(0, &[0u8; 16]);
        assert_eq!(to_hex(&key), "51376cf5cf85231963cec9ba9f4806b6");
        assert_eq!(to_hex(&iv), "025641101bed4a53c861a33a234074e2");
    }

    #[test]
    fn aead_round_trip_and_tamper() {
        let key = [7u8; 32];
        let nonce = nonce_from_label(b"PS-Msg05");
        let sealed = aead_seal(&key, &nonce, b"aad", b"hello").expect("seal");
        assert_eq!(sealed.len(), 5 + 16);
        assert_eq!(
            aead_open(&key, &nonce, b"aad", &sealed).expect("open"),
            b"hello"
        );
        assert_eq!(
            aead_open(&key, &nonce, b"aab", &sealed),
            Err(CryptoError::Auth)
        );
        let mut bad = sealed.clone();
        bad[0] ^= 1;
        assert_eq!(
            aead_open(&key, &nonce, b"aad", &bad),
            Err(CryptoError::Auth)
        );
    }

    #[test]
    fn in_place_seal_matches_the_allocating_form() {
        let key = [9u8; 32];
        let nonce = nonce_from_counter(3);
        let expected = aead_seal(&key, &nonce, b"header", b"frame body").expect("seal");
        let mut buf = b"frame body".to_vec();
        let tag = aead_seal_in_place(&key, &nonce, b"header", &mut buf).expect("seal in place");
        buf.extend_from_slice(&tag);
        assert_eq!(buf, expected);
    }

    #[test]
    fn ctr_keystream_is_continuous() {
        let key = [1u8; 16];
        let iv = [2u8; 16];
        let mut whole = [0u8; 40];
        AesCtr::new(&key, &iv).apply(&mut whole);
        let mut split = [0u8; 40];
        let mut c = AesCtr::new(&key, &iv);
        c.apply(&mut split[..13]);
        c.apply(&mut split[13..]);
        assert_eq!(whole, split);
        assert_ne!(whole, [0u8; 40]);
    }

    #[test]
    fn ed25519_sign_verify() {
        let key = ed25519_from_seed(&[9u8; 32]);
        let public = ed25519_public(&key);
        let sig = ed25519_sign(&key, b"message");
        assert!(ed25519_verify(&public, b"message", &sig));
        assert!(!ed25519_verify(&public, b"massage", &sig));
        assert!(!ed25519_verify(&public[..31], b"message", &sig));
    }

    #[test]
    fn x25519_agreement() {
        let a = X25519Pair::from_seed([3u8; 32]);
        let b = X25519Pair::from_seed([4u8; 32]);
        assert_eq!(a.shared(&b.public()), b.shared(&a.public()));
    }

    #[test]
    fn nonces_have_expected_layout() {
        assert_eq!(nonce_from_counter(1), [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&nonce_from_label(b"PV-Msg02")[4..], b"PV-Msg02");
    }
}
