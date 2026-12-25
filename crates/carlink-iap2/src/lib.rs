//! Sans-IO iAP2 link layer, control-session messages and phone-role state machine.
//!
//! The Raspberry Pi plays the iPhone: it answers the car's detect and SYN, runs
//! identification and accessory authentication (the car proves itself; no MFi
//! chip is needed here), sends the post-authentication burst and the answers
//! the car's subscriptions need, and reports car GPS (NMEA), vehicle status and
//! the CarPlay start hint as typed events.
//!
//! Layout:
//!
//! * [`packet`]: checksums, packet codec, resynchronising frame reader.
//! * [`link`]: the link state machine (SYN, LSP, sequencing, ACK, EAK,
//!   retransmission, restart). Sans-IO with injected time.
//! * [`csm`]: control messages: TLV codec, typed readers, builders,
//!   reassembly, message ids.
//! * [`session`]: [`Iap2Session`], the phone-role control session.
//! * [`features`]: NMEA checks, vehicle status, now playing, call and
//!   communications answers, CarPlay start parsing.
//! * `guidance`: the next turns for the car's own displays.
//! * [`identification`]: [`CarIdentification`], the car's self-description.
//! * `driver`: [`run`], a thin tokio task that pumps a session over a
//!   [`carlink_core::BytePipe`]. It also owns the files of `[iap2]`: the
//!   start strategy that worked and the device UUID.
//! * [`testing`]: a fake car for tests of this crate and of `carlinkd`.
//!
//! Everything except `driver` is platform neutral and needs no I/O.

use bytes::Bytes;
use carlink_core::config::Iap2StartStrategy;
use carlink_core::nav::Guidance;
use carlink_core::{
    CallStatus, CarCallCommand, CarHidMessage, CarPlayStartHint, Iap2VehicleStatus, SeekTo,
};

pub mod csm;
pub mod features;
pub mod identification;
pub mod link;
pub mod packet;
pub mod session;
pub mod testing;

mod driver;
mod guidance;
mod persist;

pub use driver::{run, run_with_tunables};
pub use identification::CarIdentification;
pub use persist::remember_strategy;
pub use session::{Iap2Session, SessionTunables};

use link::SessionType;

/// Errors of this crate.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Iap2Error {
    /// The link is not open yet, or it is down.
    #[error("iAP2 link is not open")]
    NotOpen,
    /// The car did not list this message in its accepted messages.
    #[error("message {0:#06x} is not accepted by the car")]
    Gated(u16),
    /// A payload does not fit the negotiated limit.
    #[error("payload of {len} bytes exceeds the limit of {max}")]
    TooLarge {
        /// Size offered.
        len: usize,
        /// Largest allowed.
        max: usize,
    },
    /// The car did not offer a session of this type.
    #[error("the car offered no {0:?} session")]
    NoSession(SessionType),
    /// A malformed value we were asked to encode or a protocol invariant.
    #[error("iAP2 protocol error: {0}")]
    Protocol(&'static str),
    /// The send queue is full; the car is not draining it.
    #[error("the iAP2 send queue is full")]
    Busy,
}

/// Why the link ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkDownReason {
    /// The car sent RST.
    PeerReset,
    /// A packet was retransmitted the maximum number of times.
    RetransmitExhausted,
    /// No packet from the car for the idle timeout while data was unacknowledged.
    IdleTimeout,
    /// The car sent a sleep (SLP) packet.
    Sleep,
    /// The car speaks iAP1 (lingo) traffic, which is not supported.
    Iap1Traffic,
    /// The car's SYN carried an invalid link synchronisation payload.
    BadLinkParameters,
    /// The car sent a packet longer than the receive limit we advertised.
    OversizedPacket,
    /// The car's SYN lists no control session.
    NoControlSession,
    /// Too many negotiation rounds.
    NegotiationRoundsExceeded,
    /// The SYN+ACK was not acknowledged in time.
    NegotiationRetriesExhausted,
    /// The link did not open within `iap2.link_open_deadline_ms`.
    LinkOpenDeadline,
    /// Identification did not finish in time.
    IdentificationTimeout,
    /// The car ignored our IdentificationRejected and never sent a revised
    /// identification. With `iap2.persist_strategy` the driver has stored
    /// `Modern` for the next attempt.
    RejectionNotHonoured,
    /// The car's authentication was missing or empty.
    AuthenticationFailed,
    /// Authentication did not finish in time.
    AuthenticationTimeout,
    /// The daemon asked the session to stop.
    Requested,
    /// The transport (USB) went away.
    TransportClosed,
    /// Shutdown was requested.
    Shutdown,
}

/// Coarse phase of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Iap2State {
    /// Not started.
    Idle,
    /// Waiting for the car's detect and SYN.
    Detecting,
    /// SYN answered; waiting for the final ACK.
    Negotiating,
    /// Link open; identification in progress.
    Identifying,
    /// Identification accepted; authentication in progress.
    Authenticating,
    /// Authenticated and burst sent; the service loop runs.
    Ready,
    /// Gone; the transport must be restarted.
    Down,
}

/// Something the session tells the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum Iap2Event {
    /// The link is open.
    LinkUp {
        /// Largest payload we may send in one packet.
        max_payload: usize,
    },
    /// The car's identification, decoded and raw (first-contact log).
    Identified(Box<CarIdentification>),
    /// Bring-up finished; `used_strategy` is what worked. The driver stores
    /// it when `iap2.persist_strategy` is on.
    Ready {
        /// The start path in use.
        used_strategy: Iap2StartStrategy,
    },
    /// 0x4301 from the car.
    CarPlayStart(CarPlayStartHint),
    /// One checksum-verified NMEA sentence, without line ending.
    Nmea(String),
    /// Range, temperatures and the rest of a vehicle status update.
    VehicleStatus(Iap2VehicleStatus),
    /// 0xAE03: the car's offered maximum current, informational.
    PowerOffered {
        /// Maximum current the car offers, mA.
        max_current_ma: u16,
    },
    /// 0x415A..=0x4161: call control from the car, every time it arrives.
    CallControl(CarCallCommand),
    /// 0x5003: the car seeks in the current track.
    Seek(SeekTo),
    /// 0x6800, 0x6802 and 0x6803: HID from the car over iAP2.
    Hid(CarHidMessage),
    /// 0x5200 and 0x5203: the car wants the next turns, or no longer. Only
    /// with `iap2.guidance` or `iap2.guidance_demo`.
    RouteGuidance {
        /// At least one display wants them.
        wanted: bool,
    },
    /// A message this crate does not act on, or one it could not decode: id
    /// and raw bytes, once per id and session.
    Unhandled {
        /// Message id.
        id: u16,
        /// The whole encoded message.
        payload: Bytes,
    },
    /// The car restarted the link on the same transport.
    LinkRestarted,
    /// The link is down.
    Down(LinkDownReason),
}

/// A request from the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum Iap2Command {
    /// What is playing now (rate limited to 2 per second by the daemon).
    NowPlaying(NowPlayingUpdate),
    /// Every phone call there is now; none when it is empty.
    Calls(Vec<CallStateUpdate>),
    /// Tell the car whether CarPlay is available over the wire.
    CarPlayAvailability {
        /// `true` when the wired CarPlay path is available.
        wired: bool,
    },
    /// The next turns, or no route. Ignored unless `iap2.guidance` or
    /// `iap2.guidance_demo` is on. A route that is not sent again within 8 s
    /// is taken off the car's displays.
    RouteGuidance(Option<Guidance>),
    /// Stop the session.
    RequestStop,
}

/// The now-playing state reported to the car.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NowPlayingUpdate {
    /// Title.
    pub title: String,
    /// Artist or channel.
    pub artist: Option<String>,
    /// Album.
    pub album: Option<String>,
    /// Length, ms.
    pub duration_ms: Option<u32>,
    /// Position, ms.
    pub position_ms: Option<u32>,
    /// Playing (true) or paused.
    pub playing: bool,
}

/// The call state reported to the car.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallStateUpdate {
    /// Call phase.
    pub status: CallStatus,
    /// The call is incoming (otherwise outgoing).
    pub incoming: bool,
    /// Remote number.
    pub number: Option<String>,
    /// Remote display name.
    pub name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_have_readable_messages() {
        assert_eq!(
            Iap2Error::Gated(0x4E0C).to_string(),
            "message 0x4e0c is not accepted by the car"
        );
        assert!(
            Iap2Error::NoSession(SessionType::FileTransfer)
                .to_string()
                .contains("FileTransfer")
        );
    }
}
