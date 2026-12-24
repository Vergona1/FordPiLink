//! Sealed messages from the setup page.
//!
//! The page is served over plain HTTP: the car has no name a public
//! certificate could be issued for. What must stay private on the Wi-Fi (keys,
//! the pasted Spotify address) is therefore encrypted by the page itself. Both
//! sides derive the same key from the one-time secret in the QR code, which
//! never crosses the network:
//!
//! - `proof = HKDF-SHA256(secret, salt, "pair")` is sent to pair. It shows
//!   that the QR code was seen and says nothing about the secret.
//! - `key = HKDF-SHA256(secret, salt, "device key")` seals later messages
//!   with ChaCha20-Poly1305, a random nonce, and purpose, device id and a
//!   strictly increasing counter as associated data.
//!
//! This stops somebody who listens. It does not stop somebody who can change
//! the page on its way to the phone; see the README.
//!
//! `assets/web/seal.js` is the other side. `tests/web/seal.test.mjs` checks it
//! against the RFC vectors and against the fixed vector used in the tests here.

use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::encode::{base64url, base64url_decode};

/// Protocol label: the HKDF salt and the start of the associated data.
const LABEL: &str = "carlink-setup-v1";

/// Largest counter a page may use: JavaScript numbers are exact up to here.
pub const MAX_COUNTER: u64 = (1 << 53) - 1;

/// The key of one paired browser. Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceKey([u8; 32]);

impl std::fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceKey(..)")
    }
}

impl Serialize for DeviceKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64url(&self.0))
    }
}

impl<'de> Deserialize<'de> for DeviceKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        base64url_decode(&text)
            .and_then(|bytes| bytes.try_into().ok())
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom("a device key is 32 bytes"))
    }
}

fn derive(secret: &str, info: &str) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(LABEL.as_bytes()), secret.as_bytes());
    let mut out = [0u8; 32];
    // 32 bytes is far below the 255 * 32 limit, so expand cannot fail.
    let _ = hk.expand(info.as_bytes(), &mut out);
    out
}

/// What the page sends to show that it read the QR code.
pub fn pairing_proof(secret: &str) -> String {
    base64url(&derive(secret, "pair"))
}

/// The key both sides use after pairing by QR code.
pub fn device_key(secret: &str) -> DeviceKey {
    DeviceKey(derive(secret, "device key"))
}

/// One sealed message.
#[derive(Clone, Serialize, Deserialize)]
pub struct Envelope {
    /// Greater than the counter of every earlier message of this device.
    pub counter: u64,
    /// 12 random bytes, base64url.
    pub nonce: String,
    /// Ciphertext and tag, base64url.
    #[serde(rename = "box")]
    pub sealed: String,
}

impl std::fmt::Debug for Envelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Envelope")
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

fn associated(purpose: &str, device_id: &str, counter: u64) -> String {
    format!("{LABEL}|{purpose}|{device_id}|{counter}")
}

/// Opens a message. `None` when anything about it is not as the page sealed
/// it. The caller checks the counter.
pub fn open(key: &DeviceKey, purpose: &str, device_id: &str, msg: &Envelope) -> Option<Vec<u8>> {
    if msg.counter > MAX_COUNTER {
        return None;
    }
    let nonce: [u8; 12] = base64url_decode(&msg.nonce)?.try_into().ok()?;
    let sealed = base64url_decode(&msg.sealed)?;
    let aad = associated(purpose, device_id, msg.counter);
    ChaCha20Poly1305::new((&key.0).into())
        .decrypt(
            (&nonce).into(),
            Payload {
                msg: &sealed,
                aad: aad.as_bytes(),
            },
        )
        .ok()
}

/// Seals a message as the page does.
#[cfg(test)]
pub(crate) fn seal(
    key: &DeviceKey,
    purpose: &str,
    device_id: &str,
    counter: u64,
    nonce: [u8; 12],
    text: &[u8],
) -> Envelope {
    let aad = associated(purpose, device_id, counter);
    let sealed = ChaCha20Poly1305::new((&key.0).into())
        .encrypt(
            (&nonce).into(),
            Payload {
                msg: text,
                aad: aad.as_bytes(),
            },
        )
        .unwrap();
    Envelope {
        counter,
        nonce: base64url(&nonce),
        sealed: base64url(&sealed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const NONCE: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

    #[derive(Deserialize)]
    struct Vector {
        secret: String,
        proof: String,
        key: DeviceKey,
        purpose: String,
        device_id: String,
        text: String,
        envelope: Envelope,
    }

    /// The same file is read by the test of `seal.js`.
    #[test]
    fn fixed_vector_shared_with_the_page() {
        let v: Vector = serde_json::from_str(include_str!("../tests/web/vector.json")).unwrap();
        assert_eq!(v.secret, SECRET);
        assert_eq!(pairing_proof(&v.secret), v.proof);
        assert_eq!(device_key(&v.secret), v.key);
        let made = seal(
            &v.key,
            &v.purpose,
            &v.device_id,
            v.envelope.counter,
            NONCE,
            v.text.as_bytes(),
        );
        assert_eq!(made.nonce, v.envelope.nonce);
        assert_eq!(made.sealed, v.envelope.sealed);
        assert_eq!(
            open(&v.key, &v.purpose, &v.device_id, &v.envelope).as_deref(),
            Some(v.text.as_bytes())
        );
    }

    #[test]
    fn anything_changed_is_refused() {
        let key = device_key(SECRET);
        let good = seal(&key, "key", "dev", 7, NONCE, b"value");
        assert!(open(&key, "key", "dev", &good).is_some());
        assert!(open(&key, "other", "dev", &good).is_none());
        assert!(open(&key, "key", "dev2", &good).is_none());
        assert!(open(&device_key("x"), "key", "dev", &good).is_none());
        let mut later = good.clone();
        later.counter = 8;
        assert!(open(&key, "key", "dev", &later).is_none());
        let mut broken = good.clone();
        broken.nonce = "AAAA".into();
        assert!(open(&key, "key", "dev", &broken).is_none());
        broken = good;
        broken.sealed = "!".into();
        assert!(open(&key, "key", "dev", &broken).is_none());
    }

    #[test]
    fn keys_are_never_printed() {
        let key = device_key(SECRET);
        let text = serde_json::to_string(&key).unwrap();
        assert!(!format!("{key:?}").contains(text.trim_matches('"')));
        let msg = seal(&key, "key", "dev", 7, NONCE, b"value");
        assert!(!format!("{msg:?}").contains(&msg.sealed));
        assert!(serde_json::from_str::<DeviceKey>("\"AAAA\"").is_err());
    }
}
