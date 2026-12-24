//! Hand-off types between the link layers, so that `carlink-usb`,
//! `carlink-iap2` and `carlink-airplay` need not depend on each other.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Default depth of each direction of a [`BytePipe`].
pub const BYTE_PIPE_DEPTH: usize = 64;

/// A bidirectional byte channel: what `carlink-usb` hands to the iAP2 driver
/// for the car's bulk endpoints. Each `Bytes` is one USB transfer; the iAP2
/// frame reader does its own resynchronisation, so transfer boundaries carry
/// no meaning. Either side closing its channels ends the pipe.
#[derive(Debug)]
pub struct BytePipe {
    /// Bytes received from the peer.
    pub rx: mpsc::Receiver<Bytes>,
    /// Bytes to send to the peer.
    pub tx: mpsc::Sender<Bytes>,
}

impl BytePipe {
    /// Two connected ends (tests, the in-memory fake car).
    pub fn pair(depth: usize) -> (Self, Self) {
        let depth = depth.max(1);
        let (a_tx, b_rx) = mpsc::channel(depth);
        let (b_tx, a_rx) = mpsc::channel(depth);
        (Self { rx: a_rx, tx: a_tx }, Self { rx: b_rx, tx: b_tx })
    }
}

/// The IP link to the car: the TAP interface of the userspace NCM bridge, or
/// the kernel `cdc_ncm` netdev.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NetLink {
    /// Interface name.
    pub ifname: String,
    /// Interface index: the scope id of every `fe80::` address on this link.
    pub ifindex: u32,
    /// Our MAC address on the link.
    pub mac: [u8; 6],
}

/// A new attachment of the same car inside one USB host phase: the car fell
/// off the bus and came back, and `carlink-usb` claimed it again (spec 01
/// §5.2). The car starts its iAP2 link from the beginning, so the link gets a
/// new pipe and nothing of the old attachment can leak into it.
///
/// Sent on `HostSession::reattached`; the rules are in
/// `docs/ARCHITECTURE.md` section 5.2.
#[derive(Debug)]
pub struct HostReattach {
    /// Counts the re-claims of this host phase, from 1.
    pub generation: u32,
    /// The iAP2 bytes of the new attachment. The previous pipe is closed.
    pub iap2: BytePipe,
    /// The IP link. The same TAP as before with the userspace NCM bridge; the
    /// kernel may have made a new netdev.
    pub net: NetLink,
}

/// Where the car's AirPlay receiver listens, when iAP2 told us
/// (`CarPlayStartSession`, 0x4301). Discovery over mDNS fills the gap otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CarPlayStartHint {
    /// Link-local IPv6 addresses as text, without zone index.
    pub addresses: Vec<String>,
    /// TCP port, when given.
    pub port: Option<u16>,
    /// Device identifier of the car, when given.
    pub device_id: Option<String>,
    /// Public key string, when given.
    pub public_key: Option<String>,
    /// The car's source version, when given.
    pub source_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pipe_pair_is_cross_connected() {
        let (mut a, mut b) = BytePipe::pair(4);
        a.tx.send(Bytes::from_static(b"\xff\x55")).await.unwrap();
        assert_eq!(b.rx.recv().await.unwrap().as_ref(), b"\xff\x55");
        b.tx.send(Bytes::from_static(b"ok")).await.unwrap();
        assert_eq!(a.rx.recv().await.unwrap().as_ref(), b"ok");
        drop(a);
        assert!(b.rx.recv().await.is_none());
    }
}
