//! Pairing and channel keys (spec 03 §6): TLV8, SRP-6a (3072-bit, SHA-512),
//! pair-setup M1..M6, pair-verify, the HKDF key schedule, and the persistent
//! pairing store.
//!
//! The PIN is configuration (`carplay.pairing_pin`), never logged. Shared
//! secrets, session keys and the PIN-derived value are never logged or stored
//! outside the owner-only pairing file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use carlink_core::fsutil::{read_optional, write_atomic_private};
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};

use crate::crypto::{
    X25519Pair, aead_open, aead_seal, ct_eq, ed25519_from_seed, ed25519_public, ed25519_sign,
    ed25519_verify, hkdf32, nonce_from_label, random_bytes, sha512,
};

/// Size of the SRP modulus in bytes (3072 bits).
pub const N_LEN: usize = 384;

/// TLV8 types (spec 03 §6.1).
pub mod tlv {
    /// Method.
    pub const METHOD: u8 = 0x00;
    /// Identifier.
    pub const IDENTIFIER: u8 = 0x01;
    /// Salt.
    pub const SALT: u8 = 0x02;
    /// Public key.
    pub const PUBLIC_KEY: u8 = 0x03;
    /// Proof.
    pub const PROOF: u8 = 0x04;
    /// Encrypted data.
    pub const ENCRYPTED_DATA: u8 = 0x05;
    /// State.
    pub const STATE: u8 = 0x06;
    /// Error code.
    pub const ERROR: u8 = 0x07;
    /// Signature.
    pub const SIGNATURE: u8 = 0x0A;
}

/// Failures of the pairing exchange. Carries no key material.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PairingError {
    /// A TLV stream is malformed.
    #[error("malformed TLV8: {0}")]
    Tlv(&'static str),
    /// A required item is missing from a reply.
    #[error("pairing reply lacks {0}")]
    Missing(&'static str),
    /// The car answered with an error code (spec 03 §6.1: 1 unknown ... 7 busy).
    #[error("car refused pairing with error {0} ({meaning})", meaning = refusal_meaning(*.0))]
    Refused(u8),
    /// A proof, signature or tag did not verify.
    #[error("pairing verification failed: {0}")]
    Verify(&'static str),
    /// The SRP public value is unusable.
    #[error("unusable SRP value")]
    BadSrpValue,
    /// Persistence failed.
    #[error("pairing store: {0}")]
    Store(String),
}

impl PairingError {
    /// `true` for the failures that mean the stored key is no longer accepted
    /// by the car: unknown (1), authentication (2) or a failed proof. It must
    /// be forgotten and pair-setup run again.
    pub fn forgets_pairing(&self) -> bool {
        matches!(self, Self::Refused(1 | 2) | Self::Verify(_))
    }

    /// `true` when the car cannot pair right now (back-off, too many tries,
    /// unavailable, busy). The stored key stays and the next try comes later.
    pub fn is_temporary(&self) -> bool {
        matches!(self, Self::Refused(3 | 5 | 6 | 7))
    }
}

/// The pairing error codes in words (spec 03 §6.1).
fn refusal_meaning(code: u8) -> &'static str {
    match code {
        1 => "unknown error",
        2 => "authentication failed: wrong PIN or key",
        3 => "wait before the next try",
        4 => "the car's list of phones is full",
        5 => "too many tries",
        6 => "unavailable",
        7 => "busy",
        _ => "not a known code",
    }
}

/// Pauses after refused pair-setups. Receivers lock pairing after a number of
/// failed tries.
const PAIRING_PAUSES_MS: [u64; 4] = [5_000, 30_000, 120_000, 600_000];
/// Longest pause when the car was only busy, or after the cable was replugged.
const SHORT_PAUSE_MS: u64 = 30_000;

/// Keeps failed pair-setups apart. Lives as long as the service, so a new USB
/// attachment does not start the tries over.
#[derive(Debug, Default)]
pub(crate) struct PairingGate {
    failures: usize,
    hold_until_ms: u64,
    /// The current pause is a long one.
    long: bool,
}

impl PairingGate {
    /// How long pair-setup still has to wait.
    pub(crate) fn remaining_ms(&self, now_ms: u64) -> Option<u64> {
        Some(self.hold_until_ms.saturating_sub(now_ms)).filter(|ms| *ms > 0)
    }

    /// End of a long pause, which the link must outlive; 0 without one. Short
    /// pauses do not count: a car that is busy for ever would otherwise never
    /// get a new USB phase.
    pub(crate) fn long_hold_until_ms(&self) -> u64 {
        if self.long { self.hold_until_ms } else { 0 }
    }

    /// The car refused a pair-setup. Returns the pause before the next one.
    /// `only_busy`: it did not judge the try, so the pauses do not grow.
    pub(crate) fn failed(&mut self, only_busy: bool, now_ms: u64) -> u64 {
        let step = self.failures.min(PAIRING_PAUSES_MS.len() - 1);
        let mut pause = PAIRING_PAUSES_MS[step];
        if only_busy {
            pause = pause.min(SHORT_PAUSE_MS);
        } else {
            self.failures += 1;
        }
        self.long = pause > SHORT_PAUSE_MS;
        self.hold_until_ms = now_ms.saturating_add(pause);
        pause
    }

    pub(crate) fn succeeded(&mut self) {
        *self = Self::default();
    }

    /// A new attachment, perhaps because somebody replugged the cable to try
    /// again: a long pause becomes a short one.
    pub(crate) fn new_link(&mut self, now_ms: u64) {
        self.hold_until_ms = self
            .hold_until_ms
            .min(now_ms.saturating_add(SHORT_PAUSE_MS));
        self.long = false;
    }
}

// ---------------------------------------------------------------------------
// TLV8
// ---------------------------------------------------------------------------

/// Encodes TLV8 items. Values longer than 255 bytes are split into consecutive
/// items of the same type (spec 03 §6.1).
pub fn tlv_encode(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (t, v) in items {
        if v.is_empty() {
            out.push(*t);
            out.push(0);
            continue;
        }
        for chunk in v.chunks(255) {
            out.push(*t);
            out.push(chunk.len() as u8);
            out.extend_from_slice(chunk);
        }
    }
    out
}

/// Decodes TLV8 items, joining consecutive items of the same type.
pub fn tlv_decode(data: &[u8]) -> Result<Vec<(u8, Vec<u8>)>, PairingError> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    // True when the previous fragment was a full 255-byte piece, so the next
    // item of the same type continues it.
    let mut previous_full = false;
    let mut i = 0usize;
    while i < data.len() {
        let t = data[i];
        let len = usize::from(*data.get(i + 1).ok_or(PairingError::Tlv("missing length"))?);
        let value = data
            .get(i + 2..i + 2 + len)
            .ok_or(PairingError::Tlv("value past end"))?;
        match out.last_mut() {
            Some((last_t, last_v)) if *last_t == t && previous_full => {
                last_v.extend_from_slice(value)
            }
            _ => out.push((t, value.to_vec())),
        }
        previous_full = len == 255;
        i += 2 + len;
    }
    Ok(out)
}

/// The value of the first item of this type.
pub fn tlv_get(items: &[(u8, Vec<u8>)], t: u8) -> Option<&[u8]> {
    items
        .iter()
        .find(|(k, _)| *k == t)
        .map(|(_, v)| v.as_slice())
}

/// The car's error code, if the reply carries one.
pub fn tlv_error(items: &[(u8, Vec<u8>)]) -> Option<u8> {
    tlv_get(items, tlv::ERROR).and_then(|v| v.first().copied())
}

// ---------------------------------------------------------------------------
// SRP-6a with the spec's byte forms (spec 03 §6.2)
// ---------------------------------------------------------------------------

/// The RFC 5054 3072-bit group, copied from the `srp` crate (its `BigUint` is
/// another num-bigint version, so the bytes cross the boundary).
pub fn srp_group() -> (BigUint, BigUint) {
    let n = BigUint::from_bytes_be(&srp::groups::G_3072.n.to_bytes_be());
    let g = BigUint::from_bytes_be(&srp::groups::G_3072.g.to_bytes_be());
    (n, g)
}

/// Big-endian, left-padded to the modulus length.
fn pad(v: &BigUint) -> Vec<u8> {
    let bytes = v.to_bytes_be();
    let mut out = vec![0u8; N_LEN.saturating_sub(bytes.len())];
    out.extend_from_slice(&bytes);
    out
}

/// Big-endian, no leading zeros.
fn min(v: &BigUint) -> Vec<u8> {
    v.to_bytes_be()
}

fn xor64(a: &[u8; 64], b: &[u8; 64]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (o, (x, y)) in out.iter_mut().zip(a.iter().zip(b.iter())) {
        *o = x ^ y;
    }
    out
}

fn to_big(bytes: &[u8]) -> BigUint {
    BigUint::from_bytes_be(bytes)
}

/// `k = H(MIN(N) | PAD(g))`.
fn multiplier(n: &BigUint, g: &BigUint) -> BigUint {
    to_big(&sha512(&[&min(n), &pad(g)]))
}

/// `M1 = H((H(MIN(N)) xor H(MIN(g))) | H(user) | salt | PAD(A) | PAD(B) | K)`.
fn proof_m1(
    n: &BigUint,
    g: &BigUint,
    user: &str,
    salt: &[u8],
    a_pub: &BigUint,
    b_pub: &BigUint,
    key: &[u8],
) -> [u8; 64] {
    let hn = sha512(&[&min(n)]);
    let hg = sha512(&[&min(g)]);
    let hu = sha512(&[user.as_bytes()]);
    let mix = xor64(&hn, &hg);
    sha512(&[&mix, &hu, salt, &pad(a_pub), &pad(b_pub), key])
}

/// Client (controller) side of SRP-6a.
pub struct SrpClient {
    a_secret: BigUint,
    a_pub: BigUint,
    n: BigUint,
    g: BigUint,
}

/// The result of processing the car's M2: the session key and our proof.
pub struct SrpSession {
    /// `K = H(MIN(S))`, 64 bytes.
    pub key: [u8; 64],
    /// Our proof M1, sent in M3.
    pub m1: [u8; 64],
    /// `PAD(A)`, sent in M3.
    pub a_pub: Vec<u8>,
    m2_expected: [u8; 64],
}

impl std::fmt::Debug for SrpSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrpSession").finish_non_exhaustive()
    }
}

impl SrpSession {
    /// Checks the car's proof M2 in constant time.
    pub fn verify_m2(&self, m2: &[u8]) -> bool {
        ct_eq(&self.m2_expected, m2)
    }
}

impl SrpClient {
    /// A client with a fresh 64-byte secret `a`.
    pub fn new(secret: [u8; 64]) -> Self {
        let (n, g) = srp_group();
        let a_secret = to_big(&secret);
        let a_pub = g.modpow(&a_secret, &n);
        Self {
            a_secret,
            a_pub,
            n,
            g,
        }
    }

    /// Our `PAD(A)`, sent in M3.
    pub fn a_pad(&self) -> Vec<u8> {
        pad(&self.a_pub)
    }

    /// Processes the car's salt and `B` for `user:password`.
    pub fn process(
        &self,
        user: &str,
        password: &str,
        salt: &[u8],
        b_pad: &[u8],
    ) -> Result<SrpSession, PairingError> {
        let n = &self.n;
        let g = &self.g;
        let b_pub = to_big(b_pad);
        if (&b_pub % n) == BigUint::from(0u8) {
            return Err(PairingError::BadSrpValue);
        }
        let u = to_big(&sha512(&[&pad(&self.a_pub), &pad(&b_pub)]));
        if u == BigUint::from(0u8) {
            return Err(PairingError::BadSrpValue);
        }
        let inner = sha512(&[format!("{user}:{password}").as_bytes()]);
        let x = to_big(&sha512(&[salt, &inner]));
        let k = multiplier(n, g);
        let gx = g.modpow(&x, n);
        let kgx = (&k * &gx) % n;
        let base = (&b_pub + n - &kgx) % n;
        let exponent = &self.a_secret + &u * &x;
        let s = base.modpow(&exponent, n);
        let key = sha512(&[&min(&s)]);
        let m1 = proof_m1(n, g, user, salt, &self.a_pub, &b_pub, &key);
        let m2_expected = sha512(&[&pad(&self.a_pub), &m1, &key]);
        Ok(SrpSession {
            key,
            m1,
            a_pub: pad(&self.a_pub),
            m2_expected,
        })
    }
}

/// Server (accessory) side of SRP-6a, used by the FakeCar.
pub struct SrpServer {
    b_secret: BigUint,
    b_pub: BigUint,
    verifier: BigUint,
    n: BigUint,
    g: BigUint,
    salt: [u8; 16],
}

/// What the server derives after receiving M3.
#[derive(Debug)]
pub struct SrpServerSession {
    /// `K = H(MIN(S))`.
    pub key: [u8; 64],
    /// M2 to send in M4.
    pub m2: [u8; 64],
}

impl SrpServer {
    /// A verifier for `user:password` with a fresh salt and secret.
    pub fn new(user: &str, password: &str, salt: [u8; 16], secret: [u8; 64]) -> Self {
        let (n, g) = srp_group();
        let inner = sha512(&[format!("{user}:{password}").as_bytes()]);
        let x = to_big(&sha512(&[&salt, &inner]));
        let verifier = g.modpow(&x, &n);
        let b_secret = to_big(&secret);
        let k = multiplier(&n, &g);
        let b_pub = ((&k * &verifier) % &n + g.modpow(&b_secret, &n)) % &n;
        Self {
            b_secret,
            b_pub,
            verifier,
            n,
            g,
            salt,
        }
    }

    /// The salt, sent in M2.
    pub fn salt(&self) -> &[u8] {
        &self.salt
    }

    /// `PAD(B)`, sent in M2.
    pub fn b_pad(&self) -> Vec<u8> {
        pad(&self.b_pub)
    }

    /// Verifies the client's M1 for `user` and returns the session.
    pub fn verify_m1(
        &self,
        user: &str,
        a_pad: &[u8],
        m1: &[u8],
    ) -> Result<SrpServerSession, PairingError> {
        let a_pub = to_big(a_pad);
        if (&a_pub % &self.n) == BigUint::from(0u8) {
            return Err(PairingError::BadSrpValue);
        }
        let u = to_big(&sha512(&[&pad(&a_pub), &pad(&self.b_pub)]));
        let s =
            (&a_pub * self.verifier.modpow(&u, &self.n) % &self.n).modpow(&self.b_secret, &self.n);
        let key = sha512(&[&min(&s)]);
        let expected = proof_m1(
            &self.n,
            &self.g,
            user,
            &self.salt,
            &a_pub,
            &self.b_pub,
            &key,
        );
        if !ct_eq(&expected, m1) {
            return Err(PairingError::Verify("SRP proof M1"));
        }
        let m2 = sha512(&[&pad(&a_pub), &expected, &key]);
        Ok(SrpServerSession { key, m2 })
    }
}

// ---------------------------------------------------------------------------
// Key schedule (spec 03 §6.3, §6.4)
// ---------------------------------------------------------------------------

/// Pair-setup signing key `X` (spec 03 §6.2 M5).
pub fn controller_sign_x(k: &[u8]) -> [u8; 32] {
    hkdf32(
        k,
        b"Pair-Setup-Controller-Sign-Salt",
        b"Pair-Setup-Controller-Sign-Info",
    )
}

/// Key of the M5/M6 encrypted payloads.
pub fn pair_setup_key(k: &[u8]) -> [u8; 32] {
    hkdf32(k, b"Pair-Setup-Encrypt-Salt", b"Pair-Setup-Encrypt-Info")
}

/// Accessory signature prefix (M6).
pub fn accessory_sign_x(k: &[u8]) -> [u8; 32] {
    hkdf32(
        k,
        b"Pair-Setup-Accessory-Sign-Salt",
        b"Pair-Setup-Accessory-Sign-Info",
    )
}

/// Key that seals the pair-verify payloads.
pub fn pair_verify_key(shared: &[u8; 32]) -> [u8; 32] {
    hkdf32(
        shared,
        b"Pair-Verify-Encrypt-Salt",
        b"Pair-Verify-Encrypt-Info",
    )
}

/// Channel keys of the control connection: `(write, read)` from the controller's side.
pub fn control_keys(shared: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    (
        hkdf32(shared, b"Control-Salt", b"Control-Write-Encryption-Key"),
        hkdf32(shared, b"Control-Salt", b"Control-Read-Encryption-Key"),
    )
}

/// Channel keys of the event connection: `(write, read)` from the controller's
/// side. The keys look swapped because the car is the writer there (spec 03 §6.4).
pub fn event_keys(shared: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    (
        hkdf32(shared, b"Events-Salt", b"Events-Read-Encryption-Key"),
        hkdf32(shared, b"Events-Salt", b"Events-Write-Encryption-Key"),
    )
}

/// Output (phone to car) and input (car to phone) keys of a data stream (spec 03 §6.4).
pub fn data_stream_keys(shared: &[u8; 32], stream_id: u64) -> ([u8; 32], [u8; 32]) {
    let salt = format!("DataStream-Salt{stream_id}");
    (
        hkdf32(shared, salt.as_bytes(), b"DataStream-Output-Encryption-Key"),
        hkdf32(shared, salt.as_bytes(), b"DataStream-Input-Encryption-Key"),
    )
}

// ---------------------------------------------------------------------------
// Controller-side exchanges
// ---------------------------------------------------------------------------

/// Our long-term identity: a pairing id and an Ed25519 key.
#[derive(Clone, PartialEq, Eq)]
pub struct Identity {
    /// Our pairing identifier (UUID text).
    pub pairing_id: String,
    /// Ed25519 seed; never logged.
    seed: [u8; 32],
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("pairing_id", &self.pairing_id)
            .finish_non_exhaustive()
    }
}

/// Identities that could not be written, by file.
static UNSAVED: Mutex<Vec<(PathBuf, Identity)>> = Mutex::new(Vec::new());

#[derive(Serialize, Deserialize)]
struct IdentityFile {
    pairing_id: String,
    ed25519_seed: String,
}

impl Identity {
    /// A new identity from fresh randomness.
    pub fn generate() -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        Self {
            pairing_id: id,
            seed: random_bytes::<32>(),
        }
    }

    /// Loads the identity file or creates and stores one. A damaged file is
    /// replaced: the car then pairs again by itself, which beats no CarPlay.
    /// An identity that cannot be stored lasts until the process ends.
    pub fn load_or_create(path: &Path) -> Self {
        let mut unsaved = UNSAVED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, id)) = unsaved.iter().find(|(file, _)| file == path) {
            return id.clone();
        }
        match read_optional(path) {
            Ok(Some(bytes)) => match Self::parse(&bytes) {
                Some(id) => return id,
                None => tracing::error!("the pairing identity is damaged; making a new one"),
            },
            Ok(None) => {}
            Err(e) => tracing::error!(error = %e, "the pairing identity cannot be read"),
        }
        let id = Self::generate();
        if let Err(e) = id.save(path) {
            tracing::error!(error = %e, "the pairing identity is not saved; the car pairs again after a restart");
            unsaved.push((path.to_path_buf(), id.clone()));
        }
        id
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let file: IdentityFile = serde_json::from_slice(bytes).ok()?;
        Some(Self {
            seed: unhex32(&file.ed25519_seed)?,
            pairing_id: file.pairing_id,
        })
    }

    fn save(&self, path: &Path) -> Result<(), PairingError> {
        let file = IdentityFile {
            pairing_id: self.pairing_id.clone(),
            ed25519_seed: hex(&self.seed),
        };
        let bytes =
            serde_json::to_vec_pretty(&file).map_err(|e| PairingError::Store(e.to_string()))?;
        write_atomic_private(path, &bytes).map_err(|e| PairingError::Store(e.to_string()))
    }

    /// Our Ed25519 public key.
    pub fn public_key(&self) -> [u8; 32] {
        ed25519_public(&ed25519_from_seed(&self.seed))
    }

    /// Signs `msg` with our long-term key.
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        ed25519_sign(&ed25519_from_seed(&self.seed), msg)
    }
}

/// A paired accessory, as stored per car.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedCar {
    /// The car's pairing identifier.
    pub accessory_id: String,
    /// The car's Ed25519 public key, hex.
    pub public_key: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    pairings: BTreeMap<String, PairedCar>,
}

/// Pairings per car (keyed by the car's `pi` or device id), persisted owner-only.
#[derive(Debug)]
pub struct PairingStore {
    path: PathBuf,
    file: StoreFile,
}

impl PairingStore {
    /// Loads the store. A missing, damaged or unreadable file is an empty
    /// store: the car pairs again without anybody's help.
    pub fn load(path: &Path) -> Self {
        let file = match read_optional(path) {
            Ok(Some(bytes)) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                tracing::error!("the pairing store is damaged; the car has to pair again");
                StoreFile::default()
            }),
            Ok(None) => StoreFile::default(),
            Err(e) => {
                tracing::error!(error = %e, "the pairing store cannot be read");
                StoreFile::default()
            }
        };
        Self {
            path: path.to_path_buf(),
            file,
        }
    }

    /// The stored pairing for a car.
    pub fn get(&self, car_id: &str) -> Option<&PairedCar> {
        self.file.pairings.get(car_id)
    }

    /// Stores or replaces a pairing and writes the file.
    pub fn put(&mut self, car_id: &str, car: PairedCar) {
        self.file.pairings.insert(car_id.to_owned(), car);
        self.save();
    }

    /// Forgets a pairing (pair-verify failed; pair again next time).
    pub fn forget(&mut self, car_id: &str) {
        if self.file.pairings.remove(car_id).is_some() {
            self.save();
        }
    }

    /// A failed write only costs a new pairing next time; this session goes on.
    fn save(&self) {
        let written = serde_json::to_vec_pretty(&self.file)
            .map_err(|e| e.to_string())
            .and_then(|bytes| write_atomic_private(&self.path, &bytes).map_err(|e| e.to_string()));
        if let Err(e) = written {
            tracing::error!(error = %e, "the pairing with the car is not saved");
        }
    }
}

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parses exactly 32 bytes of hex.
pub fn unhex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// M1 of pair-setup: `Method 0, State 1`.
pub fn pair_setup_m1() -> Vec<u8> {
    tlv_encode(&[(tlv::METHOD, &[0]), (tlv::STATE, &[1])])
}

/// Drives pair-setup from the controller side: M3 from M2, M5 from M4 ... The
/// caller sends each body and feeds the replies back in.
pub struct PairSetup {
    client: SrpClient,
    session: Option<SrpSession>,
    pin: String,
}

/// Result of pair-setup: the car's identity and key, to be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairSetupOutcome {
    /// The car's pairing identifier.
    pub accessory_id: String,
    /// The car's Ed25519 public key.
    pub accessory_key: [u8; 32],
}

impl PairSetup {
    /// Starts pair-setup with `pin` as the SRP password.
    pub fn new(pin: &str) -> Self {
        Self {
            client: SrpClient::new(random_bytes::<64>()),
            session: None,
            pin: pin.to_owned(),
        }
    }

    /// M2 -> M3.
    pub fn on_m2(&mut self, reply: &[(u8, Vec<u8>)]) -> Result<Vec<u8>, PairingError> {
        if let Some(code) = tlv_error(reply) {
            return Err(PairingError::Refused(code));
        }
        let salt = tlv_get(reply, tlv::SALT).ok_or(PairingError::Missing("salt"))?;
        let b = tlv_get(reply, tlv::PUBLIC_KEY).ok_or(PairingError::Missing("public key B"))?;
        let session = self.client.process("Pair-Setup", &self.pin, salt, b)?;
        let m3 = tlv_encode(&[
            (tlv::STATE, &[3]),
            (tlv::PUBLIC_KEY, &session.a_pub),
            (tlv::PROOF, &session.m1),
        ]);
        self.session = Some(session);
        Ok(m3)
    }

    /// M4 -> M5. Verifies the car's M2 proof and sends our identity.
    pub fn on_m4(
        &mut self,
        reply: &[(u8, Vec<u8>)],
        identity: &Identity,
    ) -> Result<Vec<u8>, PairingError> {
        if let Some(code) = tlv_error(reply) {
            return Err(PairingError::Refused(code));
        }
        let session = self
            .session
            .as_ref()
            .ok_or(PairingError::Verify("M4 before M3"))?;
        let m2 = tlv_get(reply, tlv::PROOF).ok_or(PairingError::Missing("proof M2"))?;
        if !session.verify_m2(m2) {
            return Err(PairingError::Verify("SRP proof M2"));
        }
        let key = session.key;
        let sign_x = controller_sign_x(&key);
        let mut to_sign = Vec::with_capacity(32 + identity.pairing_id.len() + 32);
        to_sign.extend_from_slice(&sign_x);
        to_sign.extend_from_slice(identity.pairing_id.as_bytes());
        to_sign.extend_from_slice(&identity.public_key());
        let signature = identity.sign(&to_sign);
        let inner = tlv_encode(&[
            (tlv::IDENTIFIER, identity.pairing_id.as_bytes()),
            (tlv::PUBLIC_KEY, &identity.public_key()),
            (tlv::SIGNATURE, &signature),
        ]);
        let sealed = aead_seal(
            &pair_setup_key(&key),
            &nonce_from_label(b"PS-Msg05"),
            &[],
            &inner,
        )
        .map_err(|_| PairingError::Verify("seal M5"))?;
        Ok(tlv_encode(&[
            (tlv::STATE, &[5]),
            (tlv::ENCRYPTED_DATA, &sealed),
        ]))
    }

    /// M6: verifies the car's identity and returns it for storage.
    pub fn on_m6(&self, reply: &[(u8, Vec<u8>)]) -> Result<PairSetupOutcome, PairingError> {
        if let Some(code) = tlv_error(reply) {
            return Err(PairingError::Refused(code));
        }
        let session = self
            .session
            .as_ref()
            .ok_or(PairingError::Verify("M6 before M5"))?;
        let sealed =
            tlv_get(reply, tlv::ENCRYPTED_DATA).ok_or(PairingError::Missing("encrypted data"))?;
        let plain = aead_open(
            &pair_setup_key(&session.key),
            &nonce_from_label(b"PS-Msg06"),
            &[],
            sealed,
        )
        .map_err(|_| PairingError::Verify("decrypt M6"))?;
        let inner = tlv_decode(&plain)?;
        let id = tlv_get(&inner, tlv::IDENTIFIER).ok_or(PairingError::Missing("accessory id"))?;
        let pk = tlv_get(&inner, tlv::PUBLIC_KEY).ok_or(PairingError::Missing("accessory key"))?;
        let sig =
            tlv_get(&inner, tlv::SIGNATURE).ok_or(PairingError::Missing("accessory signature"))?;
        let accessory_key: [u8; 32] = pk
            .try_into()
            .map_err(|_| PairingError::Verify("accessory key size"))?;
        let mut msg = Vec::with_capacity(32 + id.len() + 32);
        msg.extend_from_slice(&accessory_sign_x(&session.key));
        msg.extend_from_slice(id);
        msg.extend_from_slice(&accessory_key);
        if !ed25519_verify(&accessory_key, &msg, sig) {
            return Err(PairingError::Verify("accessory signature"));
        }
        Ok(PairSetupOutcome {
            accessory_id: String::from_utf8_lossy(id).into_owned(),
            accessory_key,
        })
    }
}

/// Pair-verify from the controller side (spec 03 §6.3).
#[derive(Debug)]
pub struct PairVerify {
    x25519: X25519Pair,
}

/// Result of pair-verify: the shared secret all channel keys derive from.
pub struct VerifiedSession {
    /// X25519 shared secret.
    pub shared: [u8; 32],
    /// M3 body.
    pub m3: Vec<u8>,
}

impl std::fmt::Debug for VerifiedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedSession").finish_non_exhaustive()
    }
}

impl PairVerify {
    /// Fresh ephemeral key pair.
    pub fn new() -> Self {
        Self {
            x25519: X25519Pair::generate(),
        }
    }

    /// M1 body: `State 1, PublicKey`.
    pub fn m1(&self) -> Vec<u8> {
        tlv_encode(&[(tlv::STATE, &[1]), (tlv::PUBLIC_KEY, &self.x25519.public())])
    }

    /// M2 -> M3. Checks the car's identity against the stored key.
    pub fn on_m2(
        &self,
        reply: &[(u8, Vec<u8>)],
        identity: &Identity,
        stored: &PairedCar,
    ) -> Result<VerifiedSession, PairingError> {
        if let Some(code) = tlv_error(reply) {
            return Err(PairingError::Refused(code));
        }
        let car_pub: [u8; 32] = tlv_get(reply, tlv::PUBLIC_KEY)
            .ok_or(PairingError::Missing("car X25519 key"))?
            .try_into()
            .map_err(|_| PairingError::Verify("car X25519 key size"))?;
        let sealed =
            tlv_get(reply, tlv::ENCRYPTED_DATA).ok_or(PairingError::Missing("encrypted data"))?;
        let shared = self.x25519.shared(&car_pub);
        let key = pair_verify_key(&shared);
        let plain = aead_open(&key, &nonce_from_label(b"PV-Msg02"), &[], sealed)
            .map_err(|_| PairingError::Verify("decrypt M2"))?;
        let inner = tlv_decode(&plain)?;
        let id = tlv_get(&inner, tlv::IDENTIFIER).ok_or(PairingError::Missing("accessory id"))?;
        let sig =
            tlv_get(&inner, tlv::SIGNATURE).ok_or(PairingError::Missing("accessory signature"))?;
        if id != stored.accessory_id.as_bytes() {
            return Err(PairingError::Verify("accessory id mismatch"));
        }
        let accessory_key =
            unhex32(&stored.public_key).ok_or(PairingError::Verify("stored key"))?;
        let mut msg = Vec::with_capacity(64 + id.len());
        msg.extend_from_slice(&car_pub);
        msg.extend_from_slice(id);
        msg.extend_from_slice(&self.x25519.public());
        if !ed25519_verify(&accessory_key, &msg, sig) {
            return Err(PairingError::Verify("accessory signature"));
        }
        let mut ours = Vec::with_capacity(64 + identity.pairing_id.len());
        ours.extend_from_slice(&self.x25519.public());
        ours.extend_from_slice(identity.pairing_id.as_bytes());
        ours.extend_from_slice(&car_pub);
        let inner_m3 = tlv_encode(&[
            (tlv::IDENTIFIER, identity.pairing_id.as_bytes()),
            (tlv::SIGNATURE, &identity.sign(&ours)),
        ]);
        let sealed_m3 = aead_seal(&key, &nonce_from_label(b"PV-Msg03"), &[], &inner_m3)
            .map_err(|_| PairingError::Verify("seal M3"))?;
        let m3 = tlv_encode(&[(tlv::STATE, &[3]), (tlv::ENCRYPTED_DATA, &sealed_m3)]);
        Ok(VerifiedSession { shared, m3 })
    }
}

impl Default for PairVerify {
    fn default() -> Self {
        Self::new()
    }
}

/// Lower-case hex of a key, for the pairing file.
pub fn key_hex(key: &[u8; 32]) -> String {
    hex(key)
}

impl std::fmt::Debug for PairSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairSetup").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for SrpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrpClient").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for SrpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrpServer").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("carlink-pairing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    #[test]
    fn damaged_state_files_are_replaced() {
        let dir = scratch_dir();
        let (id_file, cars) = (dir.join("id.json"), dir.join("cars.json"));
        let car = PairedCar {
            accessory_id: "car".to_owned(),
            public_key: hex(&[7; 32]),
        };
        for junk in [&b""[..], b"{\"pairing_id\":\"x\",\"ed255", &[0; 64]] {
            std::fs::write(&id_file, junk).expect("write");
            std::fs::write(&cars, junk).expect("write");
            let id = Identity::load_or_create(&id_file);
            assert_eq!(Identity::load_or_create(&id_file), id);
            let mut store = PairingStore::load(&cars);
            assert!(store.get("car").is_none());
            store.put("car", car.clone());
            assert_eq!(PairingStore::load(&cars).get("car"), Some(&car));
        }
    }

    #[test]
    fn without_a_disk_the_identity_lasts_for_the_run() {
        let dir = scratch_dir();
        let blocker = dir.join("file");
        std::fs::write(&blocker, "x").expect("write");
        let path = blocker.join("id.json");
        let id = Identity::load_or_create(&path);
        assert_eq!(Identity::load_or_create(&path), id);
        let mut store = PairingStore::load(&blocker.join("cars.json"));
        let car = PairedCar {
            accessory_id: "car".to_owned(),
            public_key: hex(&[7; 32]),
        };
        store.put("car", car.clone());
        assert_eq!(store.get("car"), Some(&car));
    }

    #[test]
    fn tlv_fragmentation_round_trip() {
        let big: Vec<u8> = (0..600u32).map(|i| (i % 251) as u8).collect();
        let encoded = tlv_encode(&[(tlv::PUBLIC_KEY, &big), (tlv::STATE, &[2])]);
        // 255 + 255 + 90 bytes of value plus three headers, then the state item.
        assert_eq!(encoded.len(), 600 + 3 * 2 + 3);
        let decoded = tlv_decode(&encoded).expect("decode");
        assert_eq!(decoded.len(), 2, "fragments join back into one item");
        assert_eq!(tlv_get(&decoded, tlv::PUBLIC_KEY), Some(big.as_slice()));
        assert_eq!(tlv_get(&decoded, tlv::STATE), Some(&[2u8][..]));
    }

    #[test]
    fn tlv_truncated_and_error_items() {
        assert!(tlv_decode(&[0x06]).is_err());
        assert!(tlv_decode(&[0x06, 5, 1]).is_err());
        let err = tlv_decode(&tlv_encode(&[(tlv::ERROR, &[2])])).expect("decode");
        assert_eq!(tlv_error(&err), Some(2));
        let empty = tlv_decode(&tlv_encode(&[(tlv::SALT, &[])])).expect("decode");
        assert_eq!(tlv_get(&empty, tlv::SALT), Some(&[][..]));
    }

    #[test]
    fn srp_group_has_expected_size() {
        let (n, g) = srp_group();
        assert_eq!(n.to_bytes_be().len(), N_LEN);
        assert_eq!(g, BigUint::from(5u8));
    }

    #[test]
    fn srp_handshake_agrees_and_rejects_wrong_pin() {
        let salt = [7u8; 16];
        let server = SrpServer::new("Pair-Setup", "3939", salt, [9u8; 64]);
        let client = SrpClient::new([4u8; 64]);
        let session = client
            .process("Pair-Setup", "3939", server.salt(), &server.b_pad())
            .expect("process");
        let server_side = server
            .verify_m1("Pair-Setup", &session.a_pub, &session.m1)
            .expect("car accepts M1");
        assert_eq!(server_side.key, session.key);
        assert!(session.verify_m2(&server_side.m2));

        let wrong = SrpClient::new([4u8; 64])
            .process("Pair-Setup", "1234", server.salt(), &server.b_pad())
            .expect("process");
        assert!(
            server
                .verify_m1("Pair-Setup", &wrong.a_pub, &wrong.m1)
                .is_err()
        );
    }

    #[test]
    fn key_schedule_known_shapes() {
        let shared = [5u8; 32];
        let (cw, cr) = control_keys(&shared);
        assert_ne!(cw, cr);
        let (ew, er) = event_keys(&shared);
        assert_ne!(ew, er);
        assert_ne!(ew, cw, "event and control channels use different salts");
        let (out, inp) = data_stream_keys(&shared, 13_164_771_601_038_066_357);
        assert_ne!(out, inp);
        assert_eq!(
            data_stream_keys(&shared, 1),
            data_stream_keys(&shared, 1),
            "deterministic"
        );
    }

    #[test]
    fn stored_pairing_round_trip_and_hex() {
        let key = [0xABu8; 32];
        assert_eq!(unhex32(&key_hex(&key)), Some(key));
        assert_eq!(unhex32("zz"), None);
    }

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("hex"))
            .collect()
    }

    /// Known answers for fixed inputs (spec 03 §6.2): a = 01..40, salt = 10..1f,
    /// b = 80..bf, user `Pair-Setup`, PIN `3939`. The expected values were
    /// produced by a separate implementation: a Python script using only
    /// built-in big integers and `hashlib`, written from the spec's formulas.
    #[test]
    fn srp_known_answer_with_fixed_inputs() {
        const A: &str = concat!(
            "c167c43a609ed35cfc1e25197e9602a800216345d07d197ff043fcfaa20553cf",
            "6fdfe7ebad4e25f303ba10c44a069b78e1e3ca10e47b4844d7f79d6a6bc4a6e8",
            "3136f45255ed6c8536e41852923485aba4698498c567bab370bbdfb1bd5610be",
            "b5392ce01b7ebb775a37cd299e3c4ff57141092b14de94d197294eae96b33f5e",
            "a0b2ef234d6d68fc29641e3b48547161f6509b561a2e638763319750ef9d09a5",
            "89e2f1a13e3d0ab2473fe19cb429a09a05f5474b5b01b39e7beb9c015124e504",
            "0f0188626d50d0edff011db666f1891a00dd9885dd519c1e889bde1138576cb2",
            "fb64207614775ce4f11b8bdeafa38d4c65a9dbea7f6de5ab376eded273340e60",
            "62f63736304ef1cd87301d07fb9183478893f6f7e4e62e314c2a5788443e3a2b",
            "752f2d72d376134ce427d8829ca8c47b00f9e4db59e8807e886b4e39eae2b4be",
            "0fe80bdd0d009ec9fb6656b2e82cd5f8d25883276a6c563f822e0f97b163c6ef",
            "78ea47e91a20d5fbc9590caddd681c57267554ee836a808ccabc6f4e61192448",
        );
        const B: &str = concat!(
            "2def2cae9d7883523917d26d3835ec97e0bf83a571d4faa7babed020551d6675",
            "d265f616d23695009455ef126eaf99e048d3fd321160cfb94ce3fdf4051af9ec",
            "f9c4303801488aeea489496a5e3de305eabaf8a3ef5d35db103a552f8e82705c",
            "b5ccc1e897fbda8710a66a74067a5fa5a5accaef3987741a79ddea1b36c90410",
            "0c127e7490ccb5a63dbe519e9c36c2e3bafa3a53f5c61e00e0b12326918453db",
            "cae1c02de6ac07ee2a97dd37480d8951889001b93153db7b886ed015c847c9ef",
            "f2efbc08c3fabe750be4c929aee75d1090a797ebab6fd517d34385f1b1520dac",
            "83aa2c3152ae280f4250e5ca3f67149a3ab5e513d61953281ebce6621d92dd37",
            "1336a28a56065e794df6d82ff9ccef009aadb218172dbee0813214db61cbc6d3",
            "2df8af4bccafc3c29a7cc8b66314111fd209b3dc648fb85bd2d253a7d0060019",
            "82d160fd4f992c8609e6ee755c359b11a8f96c4b4a424ce5f05d52b5b7271ee8",
            "7f83a793327224341a449a4de7e37f715427e0df49ce0069e0d0c7157e470191",
        );
        const K: &str = concat!(
            "95aea4aa6a9708eaf2726edff7fb7233b2b1a12c25940e82a23357ffadc6ebd7",
            "d6bf7714e38a8476f4080d2b21a0e81dbb046d316146cb3b5dc99172d30c3dd7",
        );
        const M1: &str = concat!(
            "9a6cd7dc0c778ab5b14448adb2db727ce41bd605efc2b73c1411b006c7e2bdfd",
            "34d1fcc5044cfbfc5db0e1b945218ca9b23ae56ebd3759f9592788a495d8a136",
        );
        const M2: &str = concat!(
            "f9a6e95d6d5727911aae1bf3a3a31f7f688557b2e0210d78082ab78267499454",
            "6eb18ae9dedb810aedc901f63b2be05cc6f693f39cc24e438e47fcbd13a62e5f",
        );
        let mut a = [0u8; 64];
        for (i, byte) in a.iter_mut().enumerate() {
            *byte = i as u8 + 1;
        }
        let mut salt = [0u8; 16];
        for (i, byte) in salt.iter_mut().enumerate() {
            *byte = 0x10 + i as u8;
        }
        let client = SrpClient::new(a);
        assert_eq!(hex(&client.a_pad()), A);
        let session = client
            .process("Pair-Setup", "3939", &salt, &unhex(B))
            .expect("process");
        assert_eq!(hex(&session.key), K);
        assert_eq!(hex(&session.m1), M1);
        assert!(session.verify_m2(&unhex(M2)));
        let mut wrong = unhex(M2);
        wrong[0] ^= 1;
        assert!(!session.verify_m2(&wrong));

        // The accessory side used by the FakeCar derives the same B and M2.
        let mut b = [0u8; 64];
        for (i, byte) in b.iter_mut().enumerate() {
            *byte = 0x80 + i as u8;
        }
        let server = SrpServer::new("Pair-Setup", "3939", salt, b);
        assert_eq!(hex(&server.b_pad()), B);
        let server_side = server
            .verify_m1("Pair-Setup", &unhex(A), &unhex(M1))
            .expect("M1 accepted");
        assert_eq!(hex(&server_side.key), K);
        assert_eq!(hex(&server_side.m2), M2);
    }

    #[test]
    fn only_authentication_failures_forget_a_pairing() {
        for code in [1, 2] {
            assert!(PairingError::Refused(code).forgets_pairing());
            assert!(!PairingError::Refused(code).is_temporary());
        }
        for code in [3, 5, 6, 7] {
            assert!(!PairingError::Refused(code).forgets_pairing());
            assert!(PairingError::Refused(code).is_temporary());
        }
        assert!(PairingError::Verify("x").forgets_pairing());
        assert!(!PairingError::Missing("x").forgets_pairing());
        assert!(!PairingError::Tlv("x").forgets_pairing());
        assert!(!PairingError::Store("disk".into()).forgets_pairing());
        assert!(!PairingError::BadSrpValue.forgets_pairing());
        assert_eq!(
            PairingError::Refused(7).to_string(),
            "car refused pairing with error 7 (busy)"
        );
    }

    #[test]
    fn refused_pair_setups_are_kept_apart() {
        let mut gate = PairingGate::default();
        assert_eq!(gate.remaining_ms(0), None);
        assert_eq!(gate.failed(true, 0), 5_000);
        assert_eq!(gate.failed(true, 0), 5_000, "busy costs no try");
        assert_eq!(gate.long_hold_until_ms(), 0);
        assert_eq!(gate.failed(false, 0), 5_000);
        assert_eq!(gate.remaining_ms(4_000), Some(1_000));
        assert_eq!(gate.remaining_ms(5_000), None);
        for pause in [30_000, 120_000, 600_000, 600_000] {
            assert_eq!(gate.failed(false, 0), pause);
        }
        assert_eq!(gate.long_hold_until_ms(), 600_000);
        assert_eq!(gate.failed(true, 0), 30_000);
        assert_eq!(gate.long_hold_until_ms(), 0);
        gate.failed(false, 0);
        gate.new_link(1_000);
        assert_eq!(gate.remaining_ms(1_000), Some(30_000));
        assert_eq!(gate.long_hold_until_ms(), 0);
        gate.succeeded();
        assert_eq!(gate.failed(false, 0), 5_000);
    }
}
