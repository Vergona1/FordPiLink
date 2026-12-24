//! NTP-style timing responder (spec 03 §11.1).
//!
//! The car pings our timing port with 32-byte `0xD2` requests; we answer each
//! with a `0xD3` reply that echoes the request's transmit time as the origin.
//! The pure functions here are what the tests check byte for byte; the UDP
//! task only moves datagrams.

use carlink_core::shutdown::Shutdown;
use tokio::net::UdpSocket;

/// Fixed length of a timing packet.
pub const TIMING_LEN: usize = 32;
/// Seconds between 1 Jan 1900 (NTP) and 1 Jan 1970 (Unix).
pub const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

/// Pause after a socket error, so a lasting one does not spin the task.
const ERROR_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// Request type byte.
const REQUEST: u8 = 0xD2;
/// Reply type byte.
const REPLY: u8 = 0xD3;

/// Converts monotonic milliseconds to NTP 32.32 fixed point.
pub fn ntp_from_mono_ms(mono_ms: u64) -> u64 {
    let secs = mono_ms / 1000 + NTP_UNIX_OFFSET;
    let frac_ms = mono_ms % 1000;
    // frac = ms / 1000 * 2^32, computed without overflow for ms < 1000.
    let frac = (frac_ms * (1u64 << 32)) / 1000;
    (secs << 32) | frac
}

/// The current NTP time from the monotonic clock.
pub fn ntp_now() -> u64 {
    ntp_from_mono_ms(carlink_core::time::mono_ms())
}

/// The transmit timestamp of a valid request, `None` for anything else.
pub fn parse_request(datagram: &[u8]) -> Option<u64> {
    if datagram.len() < TIMING_LEN {
        return None;
    }
    if datagram.first().is_none_or(|b| b & 0xC0 != 0x80) {
        return None;
    }
    if datagram.get(1) != Some(&REQUEST) {
        return None;
    }
    if datagram.get(2..4) != Some(&[0x00, 0x07]) {
        return None;
    }
    let raw = datagram.get(24..32)?;
    let mut b = [0u8; 8];
    b.copy_from_slice(raw);
    Some(u64::from_be_bytes(b))
}

/// Builds a reply: origin = the request's transmit, receive and transmit = `now`.
pub fn build_reply(origin: u64, now: u64) -> [u8; TIMING_LEN] {
    let mut out = [0u8; TIMING_LEN];
    out[0] = 0x80;
    out[1] = REPLY;
    out[2] = 0x00;
    out[3] = 0x07;
    out[8..16].copy_from_slice(&origin.to_be_bytes());
    out[16..24].copy_from_slice(&now.to_be_bytes());
    out[24..32].copy_from_slice(&now.to_be_bytes());
    out
}

/// Full datagram-to-reply step: `None` when the datagram is not a valid request.
pub fn answer(datagram: &[u8], now: u64) -> Option<[u8; TIMING_LEN]> {
    parse_request(datagram).map(|origin| build_reply(origin, now))
}

/// Serves timing requests until shutdown. Datagrams that do not parse are dropped.
pub async fn serve(socket: UdpSocket, mut shutdown: Shutdown) -> std::io::Result<()> {
    let mut buf = [0u8; 64];
    loop {
        tokio::select! {
            () = shutdown.wait() => return Ok(()),
            received = socket.recv_from(&mut buf) => {
                let (len, from) = match received {
                    Ok(received) => received,
                    // Without this responder the car's screen SETUP hangs, so
                    // an error of one datagram must not end it.
                    Err(error) => {
                        tracing::debug!(%error, "timing socket error");
                        tokio::time::sleep(ERROR_PAUSE).await;
                        continue;
                    }
                };
                let Some(datagram) = buf.get(..len) else { continue };
                if let Some(reply) = answer(datagram, ntp_now()) {
                    // A failed reply is the car's problem to retry; nothing to unwind.
                    let _ = socket.send_to(&reply, from).await;
                }
            }
        }
        // Yield so a flood of pings cannot starve the shutdown branch.
        tokio::task::yield_now().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn request(transmit: u64) -> [u8; TIMING_LEN] {
        let mut r = [0u8; TIMING_LEN];
        r[0] = 0x80;
        r[1] = 0xD2;
        r[2] = 0x00;
        r[3] = 0x07;
        r[24..32].copy_from_slice(&transmit.to_be_bytes());
        r
    }

    #[test]
    fn reply_bytes_for_known_request() {
        let req = request(0x0102_0304_0506_0708);
        let reply = answer(&req, 0x1122_3344_5566_7788).expect("valid request");
        let expected: [u8; 32] = [
            0x80, 0xD3, 0x00, 0x07, 0, 0, 0, 0, // header
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // origin = request transmit
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, // receive
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, // transmit
        ];
        assert_eq!(reply, expected);
    }

    #[test]
    fn short_or_wrong_packets_are_ignored() {
        let mut req = request(1);
        assert!(answer(&req[..31], 0).is_none());
        req[1] = 0xD3;
        assert!(answer(&req, 0).is_none());
        req[1] = 0xD2;
        req[3] = 0x06;
        assert!(answer(&req, 0).is_none());
        req[3] = 0x07;
        req[0] = 0x40;
        assert!(answer(&req, 0).is_none());
        assert!(answer(&[], 0).is_none());
    }

    #[test]
    fn ntp_conversion_matches_spec_offset() {
        assert_eq!(ntp_from_mono_ms(0), NTP_UNIX_OFFSET << 32);
        assert_eq!(
            ntp_from_mono_ms(1500),
            ((NTP_UNIX_OFFSET + 1) << 32) | 0x8000_0000
        );
    }

    #[tokio::test]
    async fn serves_one_ping_over_loopback() {
        let server = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
        let addr = server.local_addr().expect("addr");
        let (handle, shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let task = tokio::spawn(serve(server, shutdown));
        let client = UdpSocket::bind("127.0.0.1:0").await.expect("client");
        client.send_to(&request(77), addr).await.expect("send");
        let mut buf = [0u8; 64];
        let (len, _) = tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buf))
            .await
            .expect("reply in time")
            .expect("recv");
        assert_eq!(len, 32);
        assert_eq!(&buf[1..2], &[REPLY]);
        assert_eq!(&buf[8..16], &77u64.to_be_bytes());
        handle.trigger();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }
}
