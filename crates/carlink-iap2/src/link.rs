//! Sans-IO iAP2 link layer, phone (device) role (spec 02 §2).
//!
//! The car originates the SYN; we answer with SYN+ACK, wait for its final
//! ACK, then exchange sequenced data packets. Time is injected: every method
//! that depends on it takes an `Instant`, so the rules are unit-testable.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::Bytes;
pub use carlink_core::config::AckSessionMode;
use carlink_core::config::Iap2Config;
use tracing::{debug, info, trace, warn};

use crate::Iap2Error;
use crate::LinkDownReason;
use crate::packet::{self, DETECT, Frame, FrameReader, Header, control};

/// Link version we accept in the LSP.
pub const LINK_VERSION: u8 = 0x01;
/// Default receive window, advertised in the SYN+ACK (spec 02 §2.6 rule 3).
pub const ADVERTISED_WINDOW: u8 = 0x7F;
/// Default receive limit, advertised in the SYN+ACK.
pub const ADVERTISED_MAX_LEN: u16 = 0xFFFF;
/// Our initial packet sequence number. Any value works.
pub const OUR_INITIAL_PSN: u8 = 0x00;
/// Lowest retransmission timeout we accept, ms.
pub const MIN_RETRANSMIT_MS: u16 = 20;
/// Out-of-order packets we buffer before dropping new ones.
pub const MAX_OUT_OF_ORDER: usize = 32;
/// Packets queued for the car before [`LinkLayer::send`] refuses with `Iap2Error::Busy`.
pub const TX_QUEUE_CAP: usize = 64;

/// Session types of the session table (spec 02 §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionType {
    /// Control session (type 0).
    Control,
    /// File transfer session (type 1).
    FileTransfer,
    /// External accessory session (type 2).
    ExternalAccessory,
}

impl SessionType {
    /// The wire value, or `None` for a type we do not know.
    pub const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Control),
            1 => Some(Self::FileTransfer),
            2 => Some(Self::ExternalAccessory),
            _ => None,
        }
    }
}

/// One entry of the session table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionDesc {
    /// Session id chosen by the car.
    pub id: u8,
    /// Session type.
    pub kind: SessionType,
    /// Session version.
    pub version: u8,
}

/// The link synchronisation payload (spec 02 §2.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lsp {
    /// Our window: how many packets the sender may leave unacknowledged.
    pub max_outstanding: u8,
    /// The sender's receive limit, bytes.
    pub max_len: u16,
    /// Retransmission timeout, ms.
    pub retx_ms: u16,
    /// Cumulative acknowledgement timeout, ms.
    pub cum_ack_ms: u16,
    /// Maximum retransmissions.
    pub max_retx: u8,
    /// Maximum cumulative acknowledgements.
    pub max_cum_ack: u8,
    /// Session table, in wire order. Unknown session types are kept as `None`
    /// and skipped by the state machine.
    pub sessions: Vec<(u8, Option<SessionDesc>)>,
}

impl Lsp {
    /// Parses an LSP payload. Fails below 10 bytes or on a version other
    /// than 1. A trailing partial session descriptor is ignored.
    pub fn parse(data: &[u8]) -> Result<Self, &'static str> {
        if data.len() < 10 {
            return Err("LSP shorter than 10 bytes");
        }
        if data[0] != LINK_VERSION {
            return Err("LSP link version is not 1");
        }
        let mut sessions = Vec::new();
        for desc in data[10..].as_chunks::<3>().0 {
            let id = desc[0];
            let kind = SessionType::from_wire(desc[1]);
            let version = desc[2];
            sessions.push((id, kind.map(|kind| SessionDesc { id, kind, version })));
        }
        Ok(Self {
            max_outstanding: data[1],
            max_len: u16::from_be_bytes([data[2], data[3]]),
            retx_ms: u16::from_be_bytes([data[4], data[5]]),
            cum_ack_ms: u16::from_be_bytes([data[6], data[7]]),
            max_retx: data[8],
            max_cum_ack: data[9],
            sessions,
        })
    }

    /// The control session id, when the table has one.
    pub fn control_session(&self) -> Option<u8> {
        self.sessions
            .iter()
            .find_map(|(_, d)| d.filter(|d| d.kind == SessionType::Control).map(|d| d.id))
    }
}

/// Timers and limits the link takes from configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkTuning {
    /// Retransmission timeout used before the car's LSP is known.
    pub initial_retransmit: Duration,
    /// Negotiation rounds before the link is abandoned.
    pub max_negotiation_rounds: u8,
    /// Our cap on the send window (`iap2.link.max_outstanding`).
    pub send_window_cap: u8,
    /// Our cap on the packet length we send (`iap2.link.max_packet_len`).
    pub send_max_len: usize,
    /// Log every packet with its decoded flags and a hex dump.
    pub trace_packets: bool,
    /// Receive window advertised in our SYN+ACK (spec 02 §12 item 5).
    pub advertised_window: u8,
    /// Receive limit advertised in our SYN+ACK (spec 02 §12 item 5).
    pub advertised_max_len: u16,
    /// Session id of ACK-only packets (spec 02 §12 item 6).
    pub ack_session: AckSessionMode,
    /// Answer the car's detect sequence while the link is open (spec 02 §2.1).
    pub echo_detect_when_open: bool,
    /// An EAK that asks for packets we no longer hold takes the link down
    /// (spec 02 §2.8). When off, such an EAK is answered with a plain ACK.
    pub eak_without_unacked_is_fatal: bool,
}

impl LinkTuning {
    /// Derives the tuning from the `[iap2]` configuration.
    pub fn from_config(cfg: &Iap2Config) -> Self {
        Self {
            initial_retransmit: Duration::from_millis(cfg.initial_retransmit_ms),
            max_negotiation_rounds: cfg.max_negotiation_rounds.max(1),
            send_window_cap: cfg.link.max_outstanding.max(1),
            send_max_len: usize::from(cfg.link.max_packet_len).max(24),
            trace_packets: cfg.trace_packets,
            advertised_window: cfg.advertised_window,
            advertised_max_len: cfg.advertised_max_len,
            ack_session: cfg.ack_session_mode,
            echo_detect_when_open: cfg.echo_detect_when_open,
            eak_without_unacked_is_fatal: cfg.eak_without_unacked_is_fatal,
        }
    }
}

/// Events the link reports to the session layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkEvent {
    /// Negotiation finished; sessions may start.
    Up {
        /// Control session id.
        control: u8,
        /// File transfer session id, when the car offered one.
        file_transfer: Option<u8>,
        /// External accessory session id, when offered.
        ea: Option<u8>,
        /// Largest payload we may send in one packet.
        peer_max_payload: usize,
    },
    /// The car restarted the link on the same transport (spec 02 §2.10).
    Restarted,
    /// One in-order payload of a session.
    Data {
        /// Session type.
        session_type: SessionType,
        /// Payload bytes, exactly once.
        payload: Bytes,
    },
    /// The link is down for good; the transport must be restarted.
    Down(LinkDownReason),
}

/// Where the link is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// Waiting for the car's SYN.
    Detecting,
    /// Our SYN+ACK is out; waiting for the car's final ACK.
    AwaitFinalAck,
    /// Sequenced data may flow.
    Open,
    /// Torn down.
    Down,
}

#[derive(Debug, Clone)]
struct Sent {
    psn: u8,
    session: u8,
    payload: Bytes,
    /// When the packet first went out. Never changed by a retransmission.
    first_sent_at: Instant,
    /// When the packet last went out.
    sent_at: Instant,
    retries: u8,
}

#[derive(Debug, Clone)]
struct Pending {
    psn: u8,
    session: u8,
    payload: Bytes,
}

/// The device-role link state machine.
#[derive(Debug)]
pub struct LinkLayer {
    tuning: LinkTuning,
    state: LinkState,
    reader: FrameReader,
    out: VecDeque<Bytes>,
    events: VecDeque<LinkEvent>,
    // negotiation
    peer: Option<Lsp>,
    peer_psn0: u8,
    our_psn0: u8,
    /// Offers answered in this negotiation. Wider than the configured limit,
    /// so a limit of 255 can still be exceeded.
    rounds: u16,
    /// Payload of the last SYN answered, to tell a repeat from a new offer.
    last_syn: Bytes,
    synack: Option<Bytes>,
    neg_retries: u8,
    neg_deadline: Option<Instant>,
    // open state
    tx_next: u8,
    tx_acked: u8,
    rx_last: u8,
    ack_pending: bool,
    unacked: VecDeque<Sent>,
    tx_queue: VecDeque<(u8, Bytes)>,
    out_of_order: Vec<Pending>,
    last_rx: Option<Instant>,
    peer_max_payload: usize,
    control_sid: u8,
    sessions: Vec<SessionDesc>,
    /// PSN of the car's final negotiation ACK, once seen (spec 02 §2.6 rule 5).
    final_ack_psn: Option<u8>,
    /// The first in-order data packet has been delivered.
    first_data_seen: bool,
    /// A valid SYN has been accepted on this transport.
    syn_seen: bool,
    /// Session id of the last data packet received (for `AckSessionMode::AckedSession`).
    last_rx_session: u8,
    /// The sleep bit was seen together with other flags; warned once.
    slp_combo_warned: bool,
}

impl LinkLayer {
    /// A link waiting for the car's SYN.
    pub fn new(tuning: LinkTuning) -> Self {
        Self {
            tuning,
            state: LinkState::Detecting,
            reader: FrameReader::new(),
            out: VecDeque::new(),
            events: VecDeque::new(),
            peer: None,
            peer_psn0: 0,
            our_psn0: OUR_INITIAL_PSN,
            rounds: 0,
            last_syn: Bytes::new(),
            synack: None,
            neg_retries: 0,
            neg_deadline: None,
            tx_next: 0,
            tx_acked: 0,
            rx_last: 0,
            ack_pending: false,
            unacked: VecDeque::new(),
            tx_queue: VecDeque::new(),
            out_of_order: Vec::new(),
            last_rx: None,
            peer_max_payload: 0,
            control_sid: 0,
            sessions: Vec::new(),
            final_ack_psn: None,
            first_data_seen: false,
            syn_seen: false,
            last_rx_session: 0,
            slp_combo_warned: false,
        }
    }

    /// Session id for ACK-only packets, per the tuning.
    fn ack_session_id(&self) -> u8 {
        match self.tuning.ack_session {
            AckSessionMode::Zero => 0,
            AckSessionMode::AckedSession => self.last_rx_session,
        }
    }

    /// Current state.
    pub const fn state(&self) -> LinkState {
        self.state
    }

    /// Largest payload we may send in one packet; 0 before the link is open.
    pub const fn peer_max_payload(&self) -> usize {
        self.peer_max_payload
    }

    /// The control session id, once known.
    pub fn control_session(&self) -> Option<u8> {
        self.sessions
            .iter()
            .find(|s| s.kind == SessionType::Control)
            .map(|s| s.id)
    }

    /// Bytes from the car. Any fragmentation is fine.
    pub fn handle_bytes(&mut self, data: &[u8], now: Instant) {
        if self.state == LinkState::Down {
            return;
        }
        self.reader.push(data);
        while let Some(frame) = self.reader.next_frame() {
            self.on_frame(frame, now);
            if self.state == LinkState::Down {
                return;
            }
        }
    }

    /// Next block for the car, one link packet per block.
    /// Nothing is emitted once the link is down.
    pub fn poll_transmit(&mut self, now: Instant) -> Option<Bytes> {
        if self.state == LinkState::Down {
            return None;
        }
        if let Some(bytes) = self.out.pop_front() {
            return Some(bytes);
        }
        if self.state != LinkState::Open {
            return None;
        }
        let window = usize::from(
            self.peer
                .as_ref()
                .map_or(1, |p| p.max_outstanding)
                .min(self.tuning.send_window_cap)
                .max(1),
        );
        if !self.tx_queue.is_empty() && self.unacked.len() < window {
            let (session, payload) = self.tx_queue.pop_front()?;
            let psn = self.tx_next;
            self.tx_next = self.tx_next.wrapping_add(1);
            let header = Header {
                control: control::ACK,
                psn,
                pan: self.rx_last,
                session,
            };
            let bytes = packet::encode(&header, &payload).ok()?;
            self.trace("tx data", &header, &bytes[..]);
            self.unacked.push_back(Sent {
                psn,
                session,
                payload,
                first_sent_at: now,
                sent_at: now,
                retries: 0,
            });
            self.ack_pending = false;
            return Some(bytes);
        }
        if self.ack_pending {
            self.ack_pending = false;
            let header = Header {
                control: control::ACK,
                psn: self.tx_next.wrapping_sub(1),
                pan: self.rx_last,
                session: self.ack_session_id(),
            };
            let bytes = packet::encode(&header, &[]).ok()?;
            self.trace("tx ack", &header, &bytes[..]);
            return Some(bytes);
        }
        None
    }

    /// Next event for the session layer.
    pub fn poll_event(&mut self) -> Option<LinkEvent> {
        self.events.pop_front()
    }

    /// Queues one payload for a session. Only valid once open.
    pub fn send(&mut self, session_type: SessionType, payload: Bytes) -> Result<(), Iap2Error> {
        if self.state != LinkState::Open {
            return Err(Iap2Error::NotOpen);
        }
        let session = self
            .sessions
            .iter()
            .find(|s| s.kind == session_type)
            .map(|s| s.id)
            .ok_or(Iap2Error::NoSession(session_type))?;
        if payload.len() > self.peer_max_payload {
            return Err(Iap2Error::TooLarge {
                len: payload.len(),
                max: self.peer_max_payload,
            });
        }
        if self.tx_queue.len() >= TX_QUEUE_CAP {
            return Err(Iap2Error::Busy);
        }
        self.tx_queue.push_back((session, payload));
        Ok(())
    }

    /// Earliest time the link needs [`handle_timeout`](Self::handle_timeout).
    pub fn next_deadline(&self) -> Option<Instant> {
        match self.state {
            LinkState::Detecting | LinkState::Down => None,
            LinkState::AwaitFinalAck => self.neg_deadline,
            LinkState::Open => {
                let (rto, max_retx) = self.open_timers();
                let mut next: Option<Instant> = None;
                for s in &self.unacked {
                    let due = s.sent_at + rto;
                    next = Some(next.map_or(due, |n: Instant| n.min(due)));
                }
                if let Some(idle) = self.idle_deadline(rto, max_retx) {
                    next = Some(next.map_or(idle, |n: Instant| n.min(idle)));
                }
                next
            }
        }
    }

    /// Runs the timers that are due at `now`.
    pub fn handle_timeout(&mut self, now: Instant) {
        match self.state {
            LinkState::Detecting | LinkState::Down => {}
            LinkState::AwaitFinalAck => {
                let Some(deadline) = self.neg_deadline else {
                    return;
                };
                if now < deadline {
                    return;
                }
                let (rto, max_retx) = self.open_timers();
                if self.neg_retries >= max_retx {
                    self.down(LinkDownReason::NegotiationRetriesExhausted);
                    return;
                }
                self.neg_retries += 1;
                if let Some(synack) = self.synack.clone() {
                    self.out.push_back(synack);
                }
                self.neg_deadline = Some(now + rto);
                debug!(retry = self.neg_retries, "iap2 link: SYN+ACK re-sent");
            }
            LinkState::Open => {
                let (rto, max_retx) = self.open_timers();
                // A car that says nothing at all is reported as idle; the
                // retransmission budget ends the link only when the car still
                // talks but never acknowledges.
                if self
                    .idle_deadline(rto, max_retx)
                    .is_some_and(|idle| now >= idle)
                {
                    self.down(LinkDownReason::IdleTimeout);
                    return;
                }
                let mut exhausted = false;
                let rx_last = self.rx_last;
                let mut resend = Vec::new();
                for s in self.unacked.iter_mut() {
                    if now < s.sent_at + rto {
                        continue;
                    }
                    if s.retries >= max_retx {
                        exhausted = true;
                        break;
                    }
                    s.retries += 1;
                    s.sent_at = now;
                    resend.push((s.psn, s.session, s.payload.clone()));
                }
                if exhausted {
                    self.down(LinkDownReason::RetransmitExhausted);
                    return;
                }
                for (psn, session, payload) in resend {
                    let header = Header {
                        control: control::ACK,
                        psn,
                        pan: rx_last,
                        session,
                    };
                    if let Ok(bytes) = packet::encode(&header, &payload) {
                        debug!(psn, "iap2 link: retransmit");
                        self.out.push_back(bytes);
                    }
                }
            }
        }
    }

    /// When the idle timeout fires: no packet from the car for
    /// `rto * (max_retx + 1)` while data is unacknowledged (spec 02 §2.8).
    /// The clock starts at the car's last packet or at the first transmission
    /// of the oldest unacknowledged packet, whichever is later, so a car that
    /// was quiet before we had anything to send is not counted as idle.
    fn idle_deadline(&self, rto: Duration, max_retx: u8) -> Option<Instant> {
        let oldest = self.unacked.front()?;
        let base = self
            .last_rx
            .map_or(oldest.first_sent_at, |last| last.max(oldest.first_sent_at));
        Some(base + rto * (u32::from(max_retx) + 1))
    }

    /// Tears the link down from the outside (shutdown, or the owner decided).
    pub fn close(&mut self, reason: LinkDownReason) {
        if self.state != LinkState::Down {
            self.down(reason);
        }
    }

    fn open_timers(&self) -> (Duration, u8) {
        match &self.peer {
            Some(p) => (
                Duration::from_millis(u64::from(p.retx_ms.max(MIN_RETRANSMIT_MS))),
                p.max_retx.max(1),
            ),
            None => (self.tuning.initial_retransmit, 30),
        }
    }

    fn down(&mut self, reason: LinkDownReason) {
        if self.state == LinkState::Down {
            return;
        }
        warn!(?reason, "iap2 link down");
        self.state = LinkState::Down;
        self.out.clear();
        self.unacked.clear();
        self.tx_queue.clear();
        self.out_of_order.clear();
        self.events.push_back(LinkEvent::Down(reason));
    }

    /// Trace line for one packet, with the whole packet as hex when enabled.
    fn trace(&self, what: &str, header: &Header, bytes: &[u8]) {
        if self.tuning.trace_packets {
            trace!(
                what,
                control = format_args!("{:#04x}", header.control),
                psn = header.psn,
                pan = header.pan,
                session = header.session,
                len = bytes.len(),
                hex = %hex_dump(bytes),
                "iap2 packet"
            );
        }
    }

    /// Trace line for a received packet. The bytes are re-encoded from the
    /// decoded header and payload, so a length-10 empty packet shows in its
    /// 9-byte form.
    fn trace_rx(&self, header: &Header, payload: &[u8]) {
        if self.tuning.trace_packets {
            let raw = packet::encode(header, payload).unwrap_or_default();
            self.trace("rx", header, &raw[..]);
        }
    }

    fn on_frame(&mut self, frame: Frame, now: Instant) {
        match frame {
            Frame::Detect => {
                // Echo in every state unless the tuning says otherwise (spec 02 §2.1).
                if self.state == LinkState::Open && !self.tuning.echo_detect_when_open {
                    debug!("iap2 link: detect not echoed while open (tuning)");
                    return;
                }
                self.out.push_back(Bytes::from_static(&DETECT));
            }
            Frame::Iap1(bytes) => {
                if self.syn_seen {
                    warn!(
                        len = bytes.len(),
                        hex = %hex_dump(&bytes),
                        "iap2 link: iAP1-shaped bytes after the link came up; ignored"
                    );
                } else {
                    warn!(
                        len = bytes.len(),
                        "accessory speaks iAP1 (lingo) traffic; iAP1 is not supported"
                    );
                    debug!(hex = %hex_dump(&bytes), "iAP1 frame");
                    self.down(LinkDownReason::Iap1Traffic);
                }
            }
            Frame::Packet { header, payload } => self.on_packet(header, payload, now),
        }
    }

    fn on_packet(&mut self, header: Header, payload: Bytes, now: Instant) {
        // Before a SYN nothing but a SYN or SYN+ACK counts: stale packets from
        // an earlier session are ignored, including resets (0xA0 too) and
        // sleeps (spec 02 §2.6 rule 1).
        const SYN_ACK: u8 = control::SYN | control::ACK;
        if self.state == LinkState::Detecting && !matches!(header.control, control::SYN | SYN_ACK) {
            debug!(
                control = format_args!("{:#04x}", header.control),
                "iap2 link: ignoring packet before SYN"
            );
            return;
        }
        self.last_rx = Some(now);
        self.trace_rx(&header, &payload);
        // A packet longer than the limit we advertised in the SYN+ACK is a
        // link error (spec 02 §2.7). The car's SYN precedes our offer.
        let wire_len = packet::HEADER_LEN + payload.len() + 1;
        if !header.has(control::SYN)
            && !payload.is_empty()
            && wire_len > usize::from(self.tuning.advertised_max_len)
        {
            warn!(
                len = wire_len,
                limit = self.tuning.advertised_max_len,
                control = format_args!("{:#04x}", header.control),
                psn = header.psn,
                "iap2 link: packet longer than the advertised receive limit"
            );
            self.down(LinkDownReason::OversizedPacket);
            return;
        }
        if header.control == 0xA0 || header.has(control::RST) {
            self.down(LinkDownReason::PeerReset);
            return;
        }
        // Sleep is the exact control byte; other flag combinations are not sleep.
        if header.control == control::SLP {
            self.down(LinkDownReason::Sleep);
            return;
        }
        if header.has(control::SLP) && !header.has(control::SYN) && !self.slp_combo_warned {
            self.slp_combo_warned = true;
            warn!(
                control = format_args!("{:#04x}", header.control),
                "iap2 link: sleep bit set together with other flags; treated as data"
            );
        }
        if header.has(control::SYN) {
            self.on_syn(header, &payload, now);
            return;
        }
        match self.state {
            LinkState::Detecting => {
                debug!("iap2 link: ignoring packet before SYN");
            }
            LinkState::AwaitFinalAck => {
                let is_ack = header.has(control::ACK);
                if is_ack && payload.is_empty() {
                    if header.pan == self.our_psn0 {
                        self.final_ack_psn = Some(header.psn);
                        info!(
                            psn = header.psn,
                            pan = header.pan,
                            "iap2 link: final negotiation ACK (first-contact record)"
                        );
                        self.open(now);
                    } else {
                        debug!(pan = header.pan, "iap2 link: final ACK with unexpected PAN");
                    }
                } else if is_ack && !header.has(control::EAK) {
                    // First data packet before the final ACK: open and accept it
                    // (spec 02 §2.6 rule 5, defensive rule).
                    self.open(now);
                    self.on_open_packet(header, payload, now);
                }
            }
            LinkState::Open => self.on_open_packet(header, payload, now),
            LinkState::Down => {}
        }
    }

    fn on_syn(&mut self, header: Header, payload: &[u8], now: Instant) {
        let lsp = match Lsp::parse(payload) {
            Ok(lsp) => lsp,
            Err(why) => {
                warn!(why, "iap2 link: bad link synchronisation payload");
                self.down(LinkDownReason::BadLinkParameters);
                return;
            }
        };
        if lsp.control_session().is_none() {
            warn!("iap2 link: the car's SYN lists no control session");
            self.down(LinkDownReason::NoControlSession);
            return;
        }
        if self.state == LinkState::Open {
            // The same PSN is a late duplicate only while nothing has happened
            // on the link. Later it is a car that restarted its iAP2 stack and
            // always starts at the same PSN (spec 02 §2.10).
            let untouched = !self.first_data_seen && self.tx_next == self.our_psn0.wrapping_add(1);
            if header.psn == self.peer_psn0 && untouched {
                debug!("iap2 link: duplicate SYN in open state ignored");
                return;
            }
            self.restart();
        }
        // A repeat of the SYN we answered gets the same answer. The same PSN
        // with other parameters is a counter-offer (spec 02 §2.6 rule 5).
        if self.state == LinkState::AwaitFinalAck
            && header.psn == self.peer_psn0
            && self.last_syn == payload
        {
            if let Some(synack) = self.synack.clone() {
                self.out.push_back(synack);
            }
            return;
        }
        self.rounds = self.rounds.saturating_add(1);
        if self.rounds > u16::from(self.tuning.max_negotiation_rounds) {
            self.down(LinkDownReason::NegotiationRoundsExceeded);
            return;
        }
        self.last_syn = Bytes::copy_from_slice(payload);
        self.peer_psn0 = header.psn;
        self.rx_last = header.psn;
        self.our_psn0 = OUR_INITIAL_PSN;
        self.final_ack_psn = None;
        self.first_data_seen = false;
        self.syn_seen = true;
        info!(
            sessions = %describe_sessions(&lsp),
            "iap2 link: car SYN (session table, first-contact record)"
        );
        let mut reply = payload.to_vec();
        reply[1] = self.tuning.advertised_window;
        reply[2..4].copy_from_slice(&self.tuning.advertised_max_len.to_be_bytes());
        let synack_header = Header {
            control: control::SYN | control::ACK,
            psn: self.our_psn0,
            pan: header.psn,
            session: 0,
        };
        let Ok(synack) = packet::encode(&synack_header, &reply) else {
            self.down(LinkDownReason::BadLinkParameters);
            return;
        };
        self.out.push_back(synack.clone());
        self.synack = Some(synack);
        self.neg_retries = 0;
        let retx = Duration::from_millis(u64::from(lsp.retx_ms.max(MIN_RETRANSMIT_MS)));
        self.neg_deadline = Some(now + retx);
        self.sessions = lsp.sessions.iter().filter_map(|(_, d)| *d).collect();
        self.control_sid = lsp.control_session().unwrap_or(0);
        self.peer = Some(lsp);
        self.state = LinkState::AwaitFinalAck;
        debug!(
            round = self.rounds,
            control = self.control_sid,
            "iap2 link: SYN answered with SYN+ACK"
        );
    }

    /// Link restart on the same transport (spec 02 §2.10).
    fn restart(&mut self) {
        self.unacked.clear();
        self.tx_queue.clear();
        self.out_of_order.clear();
        // The detect that announced the new link may have come in the same
        // transfer as its SYN; it still gets its echo.
        self.out.retain(|block| block[..] == DETECT);
        self.ack_pending = false;
        self.rounds = 0;
        self.final_ack_psn = None;
        self.first_data_seen = false;
        self.state = LinkState::Detecting;
        self.events.push_back(LinkEvent::Restarted);
    }

    fn open(&mut self, now: Instant) {
        self.state = LinkState::Open;
        self.neg_deadline = None;
        self.rounds = 0;
        self.tx_next = self.our_psn0.wrapping_add(1);
        self.tx_acked = self.our_psn0;
        self.last_rx = Some(now);
        let peer_len = self.peer.as_ref().map_or(0, |p| usize::from(p.max_len));
        let limit = peer_len.min(self.tuning.send_max_len);
        self.peer_max_payload = limit.saturating_sub(packet::HEADER_LEN + 1);
        let file_transfer = self.find_session(SessionType::FileTransfer);
        let ea = self.find_session(SessionType::ExternalAccessory);
        let control = self.control_sid;
        self.events.push_back(LinkEvent::Up {
            control,
            file_transfer,
            ea,
            peer_max_payload: self.peer_max_payload,
        });
        debug!(
            control,
            max_payload = self.peer_max_payload,
            "iap2 link: open"
        );
    }

    fn find_session(&self, kind: SessionType) -> Option<u8> {
        self.sessions.iter().find(|s| s.kind == kind).map(|s| s.id)
    }

    fn on_open_packet(&mut self, header: Header, payload: Bytes, now: Instant) {
        if header.has(control::SYN) {
            // Handled by on_syn before the state dispatch.
            return;
        }
        if header.has(control::ACK) {
            self.process_ack(header.pan);
        }
        if header.has(control::EAK) {
            if self.unacked.is_empty() {
                // The car asks for packets we no longer hold (spec 02 §2.8).
                warn!(
                    psn = header.psn,
                    pan = header.pan,
                    eak = %hex_dump(&payload),
                    fatal = self.tuning.eak_without_unacked_is_fatal,
                    "iap2 link: EAK with nothing unacknowledged after its PAN (first-contact record)"
                );
                if self.tuning.eak_without_unacked_is_fatal {
                    self.down(LinkDownReason::RetransmitExhausted);
                    return;
                }
            } else {
                info!(
                    psn = header.psn,
                    pan = header.pan,
                    eak = %hex_dump(&payload),
                    "iap2 link: EAK from the car (first-contact record)"
                );
            }
            self.retransmit_after_eak(now);
            self.ack_pending = true;
            return;
        }
        if payload.is_empty() {
            return;
        }
        self.on_data(header.psn, header.session, payload);
    }

    fn process_ack(&mut self, pan: u8) {
        let last_sent = self.tx_next.wrapping_sub(1);
        if after(pan, last_sent) {
            debug!(pan, last_sent, "iap2 link: ACK for a packet never sent");
            return;
        }
        if after(pan, self.tx_acked) {
            self.tx_acked = pan;
        }
        self.unacked.retain(|s| after(s.psn, pan));
    }

    fn retransmit_after_eak(&mut self, now: Instant) {
        let (_, max_retx) = self.open_timers();
        let rx_last = self.rx_last;
        let mut exhausted = false;
        let mut resend = Vec::new();
        for s in self.unacked.iter_mut() {
            if s.retries >= max_retx {
                exhausted = true;
                break;
            }
            s.retries += 1;
            s.sent_at = now;
            resend.push((s.psn, s.session, s.payload.clone()));
        }
        if exhausted {
            self.down(LinkDownReason::RetransmitExhausted);
            return;
        }
        for (psn, session, payload) in resend {
            let header = Header {
                control: control::ACK,
                psn,
                pan: rx_last,
                session,
            };
            if let Ok(bytes) = packet::encode(&header, &payload) {
                self.out.push_back(bytes);
            }
        }
    }

    fn on_data(&mut self, psn: u8, session: u8, payload: Bytes) {
        self.last_rx_session = session;
        // Spec 02 §2.6 rule 5: the car's final-ACK PSN is unconfirmed, so the
        // first data packet may follow the final ACK rather than the SYN.
        if !self.first_data_seen
            && psn != self.rx_last.wrapping_add(1)
            && self.final_ack_psn.map(|p| p.wrapping_add(1)) == Some(psn)
        {
            warn!(
                psn,
                rx_last = self.rx_last,
                final_ack = ?self.final_ack_psn,
                "iap2 link: first data PSN follows the final ACK, not the SYN; resynchronising"
            );
            self.rx_last = psn.wrapping_sub(1);
        }
        let expected = self.rx_last.wrapping_add(1);
        if psn == expected {
            self.first_data_seen = true;
            self.deliver(session, payload);
            self.rx_last = psn;
            self.drain_out_of_order();
        } else if after(psn, self.rx_last) {
            if self.out_of_order.len() < MAX_OUT_OF_ORDER
                && !self.out_of_order.iter().any(|p| p.psn == psn)
            {
                self.out_of_order.push(Pending {
                    psn,
                    session,
                    payload,
                });
            }
        } else {
            debug!(psn, "iap2 link: duplicate data packet dropped");
        }
        self.ack_pending = true;
    }

    fn drain_out_of_order(&mut self) {
        loop {
            let next = self.rx_last.wrapping_add(1);
            let Some(idx) = self.out_of_order.iter().position(|p| p.psn == next) else {
                break;
            };
            let pending = self.out_of_order.swap_remove(idx);
            self.deliver(pending.session, pending.payload);
            self.rx_last = next;
        }
        let rx_last = self.rx_last;
        self.out_of_order.retain(|p| after(p.psn, rx_last));
    }

    fn deliver(&mut self, session: u8, payload: Bytes) {
        if payload.is_empty() {
            return;
        }
        match self
            .sessions
            .iter()
            .find(|s| s.id == session)
            .map(|s| s.kind)
        {
            Some(session_type) => self.events.push_back(LinkEvent::Data {
                session_type,
                payload,
            }),
            None => {
                debug!(session, "iap2 link: payload for an unknown session ignored");
            }
        }
    }
}

/// One line per session table entry, `id:type:vN`, for the first-contact log.
fn describe_sessions(lsp: &Lsp) -> String {
    lsp.sessions
        .iter()
        .map(|(id, desc)| match desc {
            Some(d) => format!("{id}:{:?}:v{}", d.kind, d.version),
            None => format!("{id}:unknown"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `true` when `a` comes after `b` in the modulo-256 sequence space
/// (spec 02 §2.7).
pub const fn after(a: u8, b: u8) -> bool {
    let d = a.wrapping_sub(b);
    d != 0 && d < 128
}

/// Lowercase hex with spaces, for first-contact logs.
pub fn hex_dump(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYN_JAG: &[u8] = &[
        0xFF, 0x5A, 0x00, 0x1A, 0x80, 0x18, 0x00, 0x00, 0xF5, 0x01, 0x05, 0x10, 0x00, 0x01, 0xF4,
        0x00, 0xB0, 0x1E, 0x0A, 0x01, 0x00, 0x02, 0x02, 0x01, 0x01, 0x16,
    ];
    const SYNACK_EXPECTED: &[u8] = &[
        0xFF, 0x5A, 0x00, 0x1A, 0xC0, 0x00, 0x18, 0x00, 0xB5, 0x01, 0x7F, 0xFF, 0xFF, 0x01, 0xF4,
        0x00, 0xB0, 0x1E, 0x0A, 0x01, 0x00, 0x02, 0x02, 0x01, 0x01, 0xAE,
    ];

    fn tuning() -> LinkTuning {
        LinkTuning::from_config(&Iap2Config::default())
    }

    fn t0() -> Instant {
        Instant::now()
    }

    fn packet_bytes(control: u8, psn: u8, pan: u8, session: u8, payload: &[u8]) -> Vec<u8> {
        packet::encode(
            &Header {
                control,
                psn,
                pan,
                session,
            },
            payload,
        )
        .unwrap()
        .to_vec()
    }

    fn drain(link: &mut LinkLayer, now: Instant) -> Vec<Bytes> {
        let mut v = Vec::new();
        while let Some(b) = link.poll_transmit(now) {
            v.push(b);
        }
        v
    }

    fn events(link: &mut LinkLayer) -> Vec<LinkEvent> {
        let mut v = Vec::new();
        while let Some(e) = link.poll_event() {
            v.push(e);
        }
        v
    }

    /// A link that has completed negotiation with the Jaguar's SYN.
    fn open_link(now: Instant) -> LinkLayer {
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(&DETECT, now);
        link.handle_bytes(SYN_JAG, now);
        assert_eq!(link.state(), LinkState::AwaitFinalAck);
        // The Jaguar sends its final ACK with PAN = our SYN+ACK PSN (0x00).
        link.handle_bytes(&packet_bytes(control::ACK, 0x18, 0x00, 0, &[]), now);
        assert_eq!(link.state(), LinkState::Open);
        let _ = drain(&mut link, now);
        link
    }

    #[test]
    fn detect_is_echoed_and_synack_matches_spec_vector() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(&DETECT, now);
        assert_eq!(drain(&mut link, now), vec![Bytes::from_static(&DETECT)]);
        link.handle_bytes(SYN_JAG, now);
        let out = drain(&mut link, now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].as_ref(), SYNACK_EXPECTED);
        assert!(link.poll_event().is_none());
    }

    #[test]
    fn detect_echoed_in_every_state() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.handle_bytes(&DETECT, now);
        assert_eq!(drain(&mut link, now), vec![Bytes::from_static(&DETECT)]);
    }

    #[test]
    fn detect_split_across_two_reads() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(&DETECT[..3], now);
        assert!(drain(&mut link, now).is_empty());
        link.handle_bytes(&DETECT[3..], now);
        assert_eq!(drain(&mut link, now).len(), 1);
    }

    #[test]
    fn stale_data_before_syn_is_ignored() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(
            &packet_bytes(control::ACK, 0x05, 0x00, 1, &[0x40, 0x40, 0, 6, 0x1D, 0]),
            now,
        );
        assert_eq!(link.state(), LinkState::Detecting);
        assert!(drain(&mut link, now).is_empty());
        assert!(events(&mut link).is_empty());
    }

    #[test]
    fn final_ack_opens_and_first_data_is_psn_one() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(SYN_JAG, now);
        let _ = drain(&mut link, now);
        link.handle_bytes(&packet_bytes(control::ACK, 0x18, 0x00, 0, &[]), now);
        let ev = events(&mut link);
        assert!(matches!(
            ev.first(),
            Some(LinkEvent::Up {
                control: 1,
                file_transfer: Some(2),
                ea: None,
                ..
            })
        ));
        link.send(
            SessionType::Control,
            Bytes::from_static(&[0x40, 0x40, 0x00, 0x06, 0x1D, 0x00]),
        )
        .unwrap();
        let out = drain(&mut link, now);
        assert_eq!(
            out[0].as_ref(),
            &[
                0xFF, 0x5A, 0x00, 0x10, 0x40, 0x01, 0x18, 0x01, 0x3D, 0x40, 0x40, 0x00, 0x06, 0x1D,
                0x00, 0x5D
            ]
        );
    }

    #[test]
    fn car_data_first_psn_after_syn_is_accepted() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(SYN_JAG, now);
        let _ = drain(&mut link, now);
        // Car's first data is c0 + 1 = 0x19 with no final ACK seen first.
        let msg = [0x40, 0x40, 0x00, 0x06, 0x1D, 0x01];
        link.handle_bytes(&packet_bytes(control::ACK, 0x19, 0x00, 1, &msg), now);
        let ev = events(&mut link);
        assert!(ev.iter().any(|e| matches!(
            e,
            LinkEvent::Data {
                session_type: SessionType::Control,
                ..
            }
        )));
    }

    #[test]
    fn ack_only_psn_is_last_consumed_for_all_values() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        // Our data and the car's data both wrap through all 256 PSN values.
        let mut car_psn: u8 = 0x18;
        for _ in 0..=255u16 {
            link.send(SessionType::Control, Bytes::from_static(&[1, 2, 3]))
                .unwrap();
            let data = link.poll_transmit(now).unwrap();
            let our_psn = data[5];
            // The car sends one data packet, acknowledging ours.
            car_psn = car_psn.wrapping_add(1);
            let msg = [0x40, 0x40, 0x00, 0x06, 0x1D, 0x01];
            link.handle_bytes(&packet_bytes(control::ACK, car_psn, our_psn, 1, &msg), now);
            let out = drain(&mut link, now);
            assert_eq!(out.len(), 1, "exactly one ACK-only packet");
            assert_eq!(out[0].len(), 9, "ACK-only is the 9-byte form");
            // ACK-only PSN is the last consumed one, i.e. our own last PSN.
            assert_eq!(out[0][5], our_psn);
            assert_eq!(out[0][6], car_psn);
            let _ = events(&mut link);
        }
    }

    #[test]
    fn ack_only_psn_equals_last_sent() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.send(SessionType::Control, Bytes::from_static(&[1, 2, 3]))
            .unwrap();
        let data = link.poll_transmit(now).unwrap();
        assert_eq!(data[5], 1);
        // Car sends data PSN c0+1 = 0x19 to us; we must ACK with PSN = 1 (tx_next - 1).
        link.handle_bytes(
            &packet_bytes(control::ACK, 0x19, 0x01, 1, &[0x40, 0x40, 0, 6, 0x1D, 0x01]),
            now,
        );
        let ack = drain(&mut link, now);
        assert_eq!(ack.len(), 1);
        assert_eq!(ack[0][5], 1);
        assert_eq!(ack[0][6], 0x19);
        assert_eq!(ack[0].len(), 9);
    }

    #[test]
    fn duplicate_data_is_not_redelivered_and_is_acked() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        let pkt = packet_bytes(control::ACK, 0x19, 0x00, 1, &[0x40, 0x40, 0, 6, 0x1D, 0x01]);
        link.handle_bytes(&pkt, now);
        link.handle_bytes(&pkt, now);
        let data: Vec<_> = events(&mut link)
            .into_iter()
            .filter(|e| matches!(e, LinkEvent::Data { .. }))
            .collect();
        assert_eq!(data.len(), 1);
        assert!(!drain(&mut link, now).is_empty());
    }

    #[test]
    fn out_of_order_is_buffered_and_drained() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        let m1 = [0x40, 0x40, 0, 6, 0x1D, 0x01];
        let m2 = [0x40, 0x40, 0, 6, 0x1D, 0x02];
        link.handle_bytes(&packet_bytes(control::ACK, 0x1A, 0, 1, &m2), now);
        assert!(
            !events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Data { .. }))
        );
        link.handle_bytes(&packet_bytes(control::ACK, 0x19, 0, 1, &m1), now);
        let data: Vec<Bytes> = events(&mut link)
            .into_iter()
            .filter_map(|e| match e {
                LinkEvent::Data { payload, .. } => Some(payload),
                _ => None,
            })
            .collect();
        assert_eq!(data.len(), 2);
        assert_eq!(data[0][5], 0x01);
        assert_eq!(data[1][5], 0x02);
    }

    #[test]
    fn eak_retransmits_every_unacked_immediately() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.send(SessionType::Control, Bytes::from_static(&[1]))
            .unwrap();
        link.send(SessionType::Control, Bytes::from_static(&[2]))
            .unwrap();
        let a = link.poll_transmit(now).unwrap();
        let b = link.poll_transmit(now).unwrap();
        assert_eq!((a[5], b[5]), (1, 2));
        // EAK from the car: PAN 0 (nothing acked), payload lists PSNs.
        link.handle_bytes(
            &packet_bytes(control::ACK | control::EAK, 0x19, 0x00, 0, &[0x01]),
            now,
        );
        let out = drain(&mut link, now);
        assert_eq!(out[0][5], 1);
        assert_eq!(out[1][5], 2);
        // Unacked data still outstanding: tx_next did not advance.
        link.send(SessionType::Control, Bytes::from_static(&[3]))
            .unwrap();
        assert_eq!(link.poll_transmit(now).unwrap()[5], 3);
    }

    /// An ACK-only packet from the car with `pan` acknowledging nothing new.
    fn car_ack_only(psn: u8, pan: u8) -> Vec<u8> {
        packet_bytes(control::ACK, psn, pan, 0, &[])
    }

    #[test]
    fn retransmission_then_exhaustion_goes_down() {
        // The car keeps talking (ACK-only, old PAN) so the idle timer never
        // fires; only the retransmission budget can end the link.
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.send(SessionType::Control, Bytes::from_static(&[9]))
            .unwrap();
        let _ = link.poll_transmit(now).unwrap();
        let mut t = now;
        let mut retransmits = 0;
        let mut car_psn: u8 = 0x19;
        for _ in 0..400 {
            t += Duration::from_millis(100);
            link.handle_bytes(&car_ack_only(car_psn, 0x00), t);
            car_psn = car_psn.wrapping_add(1);
            link.handle_timeout(t);
            while let Some(b) = link.poll_transmit(t) {
                if b[5] == 1 && b.len() > 9 {
                    retransmits += 1;
                }
            }
            if link.state() == LinkState::Down {
                break;
            }
        }
        assert!(retransmits >= 1);
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::RetransmitExhausted)))
        );
    }

    #[test]
    fn silent_car_after_data_goes_down_on_idle_timeout() {
        // The car stops talking after the open; our data is sent later, so
        // the idle timer (measured from the car's last packet) fires before
        // the retransmission budget runs out.
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        let sent_at = now + Duration::from_secs(1);
        link.send(SessionType::Control, Bytes::from_static(&[9]))
            .unwrap();
        let _ = link.poll_transmit(sent_at).unwrap();
        let mut t = sent_at;
        for _ in 0..400 {
            t += Duration::from_millis(100);
            link.handle_timeout(t);
            let _ = drain(&mut link, t);
            if link.state() == LinkState::Down {
                break;
            }
        }
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::IdleTimeout)))
        );
    }

    #[test]
    fn quiet_car_then_send_does_not_trip_the_idle_timeout() {
        // Jaguar LSP: 500 ms x (30 + 1) = 15.5 s idle timeout.
        let idle = Duration::from_millis(15_500);
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        // The car says nothing for 20 s, then we send.
        let t1 = now + Duration::from_secs(20);
        link.send(SessionType::Control, Bytes::from_static(&[9]))
            .unwrap();
        let data = link.poll_transmit(t1).unwrap();
        let deadline = link.next_deadline().expect("retransmit deadline");
        assert!(deadline > t1, "the deadline must not lie in the past");
        link.handle_timeout(t1);
        assert_eq!(link.state(), LinkState::Open);
        assert!(drain(&mut link, t1).is_empty(), "no retransmission yet");
        // The car's ACK clears the packet; no timer is left.
        let t2 = t1 + Duration::from_millis(5);
        link.handle_bytes(&car_ack_only(0x18, data[5]), t2);
        assert_eq!(link.state(), LinkState::Open);
        assert!(link.next_deadline().is_none(), "nothing unacknowledged");
        assert!(events(&mut link).is_empty());

        // Again, and this time the car stays silent: down about 15.5 s after
        // the first transmission, not earlier.
        let t3 = t2 + Duration::from_secs(20);
        link.send(SessionType::Control, Bytes::from_static(&[10]))
            .unwrap();
        let _ = link.poll_transmit(t3).unwrap();
        let mut t = t3;
        let mut went_down_at = None;
        for _ in 0..400 {
            t += Duration::from_millis(100);
            link.handle_timeout(t);
            let _ = drain(&mut link, t);
            if link.state() == LinkState::Down {
                went_down_at = Some(t);
                break;
            }
        }
        let went_down_at = went_down_at.expect("a silent car ends the link");
        let waited = went_down_at - t3;
        assert!(waited >= idle, "down after {waited:?}, before the timeout");
        assert!(waited <= idle + Duration::from_millis(200), "{waited:?}");
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::IdleTimeout)))
        );
    }

    #[test]
    fn retransmission_does_not_move_the_idle_clock() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        let t1 = now + Duration::from_secs(20);
        link.send(SessionType::Control, Bytes::from_static(&[9]))
            .unwrap();
        let _ = link.poll_transmit(t1).unwrap();
        let before = link.idle_deadline(Duration::from_millis(500), 30);
        link.handle_timeout(t1 + Duration::from_millis(500));
        assert_eq!(drain(&mut link, t1).len(), 1, "one retransmission");
        assert_eq!(link.idle_deadline(Duration::from_millis(500), 30), before);
        assert_eq!(before, Some(t1 + Duration::from_millis(15_500)));
    }

    #[test]
    fn nothing_is_transmitted_after_down() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.send(SessionType::Control, Bytes::from_static(&[1]))
            .unwrap();
        // A detect echo and an ACK are queued, and data waits in the queue.
        link.handle_bytes(&DETECT, now);
        link.handle_bytes(
            &packet_bytes(control::ACK, 0x19, 0x00, 1, &[0x40, 0x40, 0, 6, 0x1D, 0x01]),
            now,
        );
        link.close(LinkDownReason::Requested);
        assert_eq!(link.state(), LinkState::Down);
        assert!(link.poll_transmit(now).is_none());
        assert!(link.next_deadline().is_none());
        link.handle_timeout(now + Duration::from_secs(60));
        assert!(link.poll_transmit(now + Duration::from_secs(60)).is_none());

        // The same when a timer takes the link down with a retransmission queued.
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.send(SessionType::Control, Bytes::from_static(&[1]))
            .unwrap();
        let _ = link.poll_transmit(now).unwrap();
        link.handle_timeout(now + Duration::from_millis(500));
        link.handle_timeout(now + Duration::from_secs(16));
        assert_eq!(link.state(), LinkState::Down);
        assert!(link.poll_transmit(now + Duration::from_secs(16)).is_none());
    }

    #[test]
    fn eak_with_nothing_unacked_fails_the_link() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.send(SessionType::Control, Bytes::from_static(&[1]))
            .unwrap();
        let _ = link.poll_transmit(now).unwrap();
        // The EAK acknowledges PSN 1 and still asks for a retransmission.
        link.handle_bytes(
            &packet_bytes(control::ACK | control::EAK, 0x18, 0x01, 0, &[0x01]),
            now,
        );
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            drain(&mut link, now).is_empty(),
            "no empty ACK as an answer"
        );
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::RetransmitExhausted)))
        );
    }

    #[test]
    fn eak_with_nothing_unacked_is_tolerated_when_tuned() {
        let now = t0();
        let mut link = LinkLayer::new(LinkTuning {
            eak_without_unacked_is_fatal: false,
            ..tuning()
        });
        link.handle_bytes(SYN_JAG, now);
        link.handle_bytes(&packet_bytes(control::ACK, 0x18, 0x00, 0, &[]), now);
        let _ = drain(&mut link, now);
        let _ = events(&mut link);
        link.handle_bytes(
            &packet_bytes(control::ACK | control::EAK, 0x18, 0x00, 0, &[0x01]),
            now,
        );
        assert_eq!(link.state(), LinkState::Open);
        let out = drain(&mut link, now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), 9, "answered with an ACK-only packet");
    }

    #[test]
    fn packet_longer_than_the_advertised_limit_fails_the_link() {
        let now = t0();
        let mut link = LinkLayer::new(LinkTuning {
            advertised_max_len: 0x0800,
            ..tuning()
        });
        link.handle_bytes(SYN_JAG, now);
        link.handle_bytes(&packet_bytes(control::ACK, 0x18, 0x00, 0, &[]), now);
        let _ = drain(&mut link, now);
        let _ = events(&mut link);
        // Exactly at the limit: 9 header bytes + payload + 1 checksum = 0x0800.
        let fits = vec![0x11u8; 0x0800 - packet::HEADER_LEN - 1];
        link.handle_bytes(&packet_bytes(control::ACK, 0x19, 0x00, 2, &fits), now);
        assert_eq!(link.state(), LinkState::Open);
        // One byte more is a link error.
        let too_long = vec![0x11u8; 0x0800 - packet::HEADER_LEN];
        link.handle_bytes(&packet_bytes(control::ACK, 0x1A, 0x00, 2, &too_long), now);
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::OversizedPacket)))
        );
        assert!(drain(&mut link, now).is_empty());
    }

    #[test]
    fn length_ten_empty_packet_consumes_no_psn() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        // Length 10 with a trailing zero: an empty payload, PSN 0x19.
        let head = [0xFF, 0x5A, 0x00, 0x0A, 0x40, 0x19, 0x00, 0x01];
        let mut ten = head.to_vec();
        ten.push(packet::checksum(&head));
        ten.push(0x00);
        link.handle_bytes(&ten, now);
        assert!(
            !events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Data { .. }))
        );
        // The next real packet still carries PSN 0x19 and is delivered.
        let msg = [0x40, 0x40, 0x00, 0x06, 0x1D, 0x01];
        link.handle_bytes(&packet_bytes(control::ACK, 0x19, 0x00, 1, &msg), now);
        assert!(events(&mut link).iter().any(|e| matches!(
            e,
            LinkEvent::Data {
                session_type: SessionType::Control,
                ..
            }
        )));
    }

    #[test]
    fn sleep_control_byte_takes_the_link_down() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.handle_bytes(&packet_bytes(control::SLP, 0, 0, 0, &[]), now);
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::Sleep)))
        );
    }

    #[test]
    fn sleep_bit_with_data_flags_is_data_not_sleep() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        // 0x48 is ACK|SLP with a payload: data, not sleep.
        let msg = [0x40, 0x40, 0x00, 0x06, 0x1D, 0x01];
        link.handle_bytes(
            &packet_bytes(control::ACK | control::SLP, 0x19, 0x00, 1, &msg),
            now,
        );
        assert_eq!(link.state(), LinkState::Open);
        assert!(events(&mut link).iter().any(|e| matches!(
            e,
            LinkEvent::Data {
                session_type: SessionType::Control,
                ..
            }
        )));
    }

    #[test]
    fn reset_byte_a0_takes_the_link_down() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.handle_bytes(&packet_bytes(0xA0, 0, 0, 0, &[]), now);
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::PeerReset)))
        );
    }

    #[test]
    fn reset_and_sleep_before_syn_are_ignored() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(&packet_bytes(control::RST, 0x05, 0, 0, &[]), now);
        link.handle_bytes(&packet_bytes(control::SLP, 0x06, 0, 0, &[]), now);
        for stale in [0xA0, 0x90, 0xE0] {
            link.handle_bytes(&packet_bytes(stale, 0x07, 0, 0, &[]), now);
            link.handle_bytes(&packet_bytes(stale, 0x07, 0, 0, &SYN_JAG[9..25]), now);
        }
        assert_eq!(link.state(), LinkState::Detecting);
        assert!(events(&mut link).is_empty());
        assert!(drain(&mut link, now).is_empty());
        // A real SYN still works afterwards.
        link.handle_bytes(SYN_JAG, now);
        assert_eq!(link.state(), LinkState::AwaitFinalAck);
    }

    #[test]
    fn counter_offer_syns_abort_after_the_round_limit() {
        // Each SYN with a new PSN is a counter-offer; after the configured
        // number of rounds the link gives up.
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        for i in 0..40u8 {
            let mut syn = SYN_JAG.to_vec();
            syn[5] = 0x18u8.wrapping_add(i * 2);
            syn[8] = packet::checksum(&syn[..8]);
            link.handle_bytes(&syn, now);
            if link.state() == LinkState::Down {
                break;
            }
        }
        assert_eq!(link.state(), LinkState::Down);
        assert!(events(&mut link).iter().any(|e| matches!(
            e,
            LinkEvent::Down(LinkDownReason::NegotiationRoundsExceeded)
        )));
    }

    #[test]
    fn send_window_limits_packets_in_flight() {
        let now = t0();
        // SYN_JAG offers max_outstanding 5; the window cap is 5 too.
        let mut link = open_link(now);
        let _ = events(&mut link);
        for i in 0..7u8 {
            link.send(SessionType::Control, Bytes::from(vec![i]))
                .unwrap();
        }
        let mut sent = 0;
        while link.poll_transmit(now).is_some() {
            sent += 1;
        }
        assert_eq!(sent, 5, "no more than the window in flight");
        // The car acknowledges the first two; two more may leave.
        link.handle_bytes(&packet_bytes(control::ACK, 0x19, 0x02, 0, &[]), now);
        let mut more = 0;
        while link.poll_transmit(now).is_some() {
            more += 1;
        }
        assert_eq!(more, 2);
    }

    #[test]
    fn send_queue_is_bounded() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        // Nothing is acknowledged, so the window closes and the queue fills.
        let mut refused = 0;
        for i in 0..(TX_QUEUE_CAP + 10) {
            match link.send(SessionType::Control, Bytes::from(vec![i as u8])) {
                Ok(()) => {}
                Err(Iap2Error::Busy) => refused += 1,
                Err(other) => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(refused, 10);
    }

    #[test]
    fn payload_on_unknown_session_is_acked_not_delivered() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.handle_bytes(
            &packet_bytes(control::ACK, 0x19, 0x00, 9, &[0x40, 0x40, 0, 6, 0x1D, 0x01]),
            now,
        );
        assert!(
            !events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Data { .. }))
        );
        let ack = drain(&mut link, now);
        assert_eq!(ack.len(), 1);
        assert_eq!(ack[0].len(), 9);
        assert_eq!(ack[0][6], 0x19, "the packet is acknowledged");
    }

    #[test]
    fn final_ack_psn_plus_one_is_accepted_once_as_first_data() {
        // The car's final ACK carries PSN 0x40; its first data packet is 0x41,
        // not c0 + 1 = 0x19. Accept it once and resynchronise (spec 02 §2.6 rule 5).
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(SYN_JAG, now);
        let _ = drain(&mut link, now);
        link.handle_bytes(&packet_bytes(control::ACK, 0x40, 0x00, 0, &[]), now);
        let _ = events(&mut link);
        let msg = [0x40, 0x40, 0x00, 0x06, 0x1D, 0x01];
        link.handle_bytes(&packet_bytes(control::ACK, 0x41, 0x00, 1, &msg), now);
        let data: Vec<_> = events(&mut link)
            .into_iter()
            .filter(|e| matches!(e, LinkEvent::Data { .. }))
            .collect();
        assert_eq!(data.len(), 1);
        let ack = drain(&mut link, now);
        assert_eq!(ack.len(), 1);
        assert_eq!(ack[0][6], 0x41, "ACK carries PAN 0x41");
        // A later duplicate is not delivered again.
        link.handle_bytes(&packet_bytes(control::ACK, 0x41, 0x00, 1, &msg), now);
        assert!(
            !events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Data { .. }))
        );
    }

    #[test]
    fn detect_is_not_echoed_while_open_when_tuned_off() {
        let now = t0();
        let mut link = LinkLayer::new(LinkTuning {
            echo_detect_when_open: false,
            ..tuning()
        });
        link.handle_bytes(&DETECT, now);
        assert_eq!(drain(&mut link, now).len(), 1, "echoed before open");
        link.handle_bytes(SYN_JAG, now);
        let _ = drain(&mut link, now);
        link.handle_bytes(&packet_bytes(control::ACK, 0x18, 0x00, 0, &[]), now);
        let _ = drain(&mut link, now);
        link.handle_bytes(&DETECT, now);
        assert!(drain(&mut link, now).is_empty());
    }

    #[test]
    fn advertised_window_and_length_are_tunable() {
        let now = t0();
        let mut link = LinkLayer::new(LinkTuning {
            advertised_window: 0x05,
            advertised_max_len: 0x0800,
            ..tuning()
        });
        link.handle_bytes(SYN_JAG, now);
        let out = drain(&mut link, now);
        assert_eq!(out[0][9], 0x01, "payload byte 0 is the LSP version");
        assert_eq!(out[0][10], 0x05, "window byte of the LSP");
        assert_eq!(&out[0][11..13], &[0x08, 0x00], "max length of the LSP");
    }

    #[test]
    fn ack_only_packets_can_carry_the_acked_session() {
        let now = t0();
        let mut link = LinkLayer::new(LinkTuning {
            ack_session: AckSessionMode::AckedSession,
            ..tuning()
        });
        link.handle_bytes(SYN_JAG, now);
        let _ = drain(&mut link, now);
        link.handle_bytes(&packet_bytes(control::ACK, 0x18, 0x00, 0, &[]), now);
        let _ = events(&mut link);
        let _ = drain(&mut link, now);
        let msg = [0x40, 0x40, 0x00, 0x06, 0x1D, 0x01];
        link.handle_bytes(&packet_bytes(control::ACK, 0x19, 0x00, 1, &msg), now);
        let ack = drain(&mut link, now);
        assert_eq!(ack[0][7], 1, "ACK-only packet names session 1");
    }

    #[test]
    fn iap1_corrupted_packet_containing_iap1_bytes_does_not_kill_the_link() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        // A data packet whose payload checksum is wrong and whose payload
        // contains an iAP1-looking run.
        let payload = [0x40, 0x40, 0x00, 0x06, 0x1D, 0x01];
        let mut bad = packet_bytes(control::ACK, 0x19, 0x00, 1, &payload);
        let last = bad.len() - 1;
        bad[last] ^= 0x40;
        let mut stream = bad;
        stream.extend_from_slice(&[0xFF, 0x55, 0x03, 0x00, 0x27, 0x01, 0x00]);
        stream.extend_from_slice(&packet_bytes(control::ACK, 0x19, 0x00, 1, &payload));
        link.handle_bytes(&stream, now);
        assert_eq!(link.state(), LinkState::Open);
        let data: Vec<_> = events(&mut link)
            .into_iter()
            .filter(|e| matches!(e, LinkEvent::Data { .. }))
            .collect();
        assert_eq!(data.len(), 1, "only the valid packet is delivered");
    }

    #[test]
    fn valid_iap1_before_syn_takes_the_link_down() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(&[0xFF, 0x55, 0x03, 0x00, 0x27, 0x01, 0xD5], now);
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::Iap1Traffic)))
        );
    }

    #[test]
    fn iap1_after_syn_is_ignored() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.handle_bytes(&[0xFF, 0x55, 0x03, 0x00, 0x27, 0x01, 0xD5], now);
        assert_eq!(link.state(), LinkState::Open);
    }

    #[test]
    fn detect_before_syn_is_echoed_and_keeps_detecting() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(&DETECT, now);
        assert_eq!(drain(&mut link, now).len(), 1);
        assert_eq!(link.state(), LinkState::Detecting);
    }

    #[test]
    fn syn_while_open_restarts_the_link() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        let mut new_syn = SYN_JAG.to_vec();
        // Different PSN: a new link on the same transport.
        new_syn[5] = 0x30;
        new_syn[8] = packet::checksum(&new_syn[..8]);
        link.handle_bytes(&new_syn, now);
        let ev = events(&mut link);
        assert!(ev.iter().any(|e| matches!(e, LinkEvent::Restarted)));
        assert_eq!(link.state(), LinkState::AwaitFinalAck);
    }

    #[test]
    fn duplicate_syn_right_after_open_is_ignored() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.handle_bytes(SYN_JAG, now);
        assert_eq!(link.state(), LinkState::Open);
        assert!(events(&mut link).is_empty());
        assert!(drain(&mut link, now).is_empty());
    }

    #[test]
    fn same_syn_after_traffic_restarts_the_link() {
        let now = t0();
        let mut link = open_link(now);
        link.send(SessionType::Control, Bytes::from_static(&[1]))
            .unwrap();
        assert_eq!(drain(&mut link, now).len(), 1);
        link.handle_bytes(&packet_bytes(control::ACK, 0x19, 0x01, 1, &[2]), now);
        let _ = drain(&mut link, now);
        let _ = events(&mut link);
        // The car restarted its stack and uses the same first PSN again.
        link.handle_bytes(SYN_JAG, now);
        assert_eq!(events(&mut link), vec![LinkEvent::Restarted]);
        assert_eq!(link.state(), LinkState::AwaitFinalAck);
        let out = drain(&mut link, now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].as_ref(), SYNACK_EXPECTED);
        // The new link carries data from the first PSN again.
        link.handle_bytes(&packet_bytes(control::ACK, 0x18, 0x00, 0, &[]), now);
        link.handle_bytes(&packet_bytes(control::ACK, 0x19, 0x00, 1, &[3]), now);
        assert!(events(&mut link).iter().any(|e| matches!(
            e,
            LinkEvent::Data { payload, .. } if payload.as_ref() == [3]
        )));
    }

    #[test]
    fn detect_and_syn_in_one_transfer_on_an_open_link_are_both_answered() {
        let now = t0();
        let mut link = open_link(now);
        link.send(SessionType::Control, Bytes::from_static(&[1]))
            .unwrap();
        let _ = drain(&mut link, now);
        // A retransmission of the old link is queued and must not go out.
        link.handle_timeout(now + Duration::from_millis(600));
        let mut transfer = DETECT.to_vec();
        transfer.extend_from_slice(SYN_JAG);
        link.handle_bytes(&transfer, now + Duration::from_millis(600));
        assert_eq!(
            drain(&mut link, now + Duration::from_millis(600)),
            vec![
                Bytes::from_static(&DETECT),
                Bytes::from_static(SYNACK_EXPECTED)
            ]
        );
    }

    #[test]
    fn counter_offer_with_the_same_psn_is_answered_with_its_own_parameters() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(SYN_JAG, now);
        let first = drain(&mut link, now);
        // A plain repeat gets the stored answer and counts no round.
        link.handle_bytes(SYN_JAG, now);
        assert_eq!(drain(&mut link, now), first);
        assert_eq!(link.rounds, 1);

        let mut lsp = SYN_JAG[9..25].to_vec();
        lsp[4..10].copy_from_slice(&[0x03, 0xE8, 0x00, 0x40, 0x05, 0x02]);
        link.handle_bytes(&packet_bytes(0xC0, 0x18, 0x00, 0, &lsp), now);
        assert_eq!(link.rounds, 2);
        let out = drain(&mut link, now);
        assert_eq!(out.len(), 1);
        assert_eq!(&out[0][13..19], &lsp[4..10]);
        assert_eq!(link.state(), LinkState::AwaitFinalAck);
    }

    #[test]
    fn the_largest_round_limit_neither_overflows_nor_disables_the_limit() {
        let now = t0();
        let mut link = LinkLayer::new(LinkTuning {
            max_negotiation_rounds: u8::MAX,
            ..tuning()
        });
        for i in 0..=255u8 {
            assert_ne!(link.state(), LinkState::Down, "round {i}");
            let syn = packet_bytes(control::SYN, i.wrapping_mul(3), 0, 0, &SYN_JAG[9..25]);
            link.handle_bytes(&syn, now);
        }
        assert_eq!(link.state(), LinkState::Down);
    }

    #[test]
    fn rst_takes_the_link_down() {
        let now = t0();
        let mut link = open_link(now);
        let _ = events(&mut link);
        link.handle_bytes(&packet_bytes(control::RST, 0, 0, 0, &[]), now);
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::PeerReset)))
        );
    }

    #[test]
    fn oversized_send_rejected_and_unopened_send_rejected() {
        let now = t0();
        let mut fresh = LinkLayer::new(tuning());
        assert!(matches!(
            fresh.send(SessionType::Control, Bytes::from_static(&[1])),
            Err(Iap2Error::NotOpen)
        ));
        let mut link = open_link(now);
        let too_big = Bytes::from(vec![0u8; link.peer_max_payload() + 1]);
        assert!(matches!(
            link.send(SessionType::Control, too_big),
            Err(Iap2Error::TooLarge { .. })
        ));
    }

    #[test]
    fn silent_car_drops_link_during_negotiation() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        link.handle_bytes(SYN_JAG, now);
        let mut t = now;
        for _ in 0..100 {
            t += Duration::from_millis(1000);
            link.handle_timeout(t);
            let _ = drain(&mut link, t);
            if link.state() == LinkState::Down {
                break;
            }
        }
        assert_eq!(link.state(), LinkState::Down);
    }

    #[test]
    fn bad_lsp_and_missing_control_session_fail() {
        let now = t0();
        let mut link = LinkLayer::new(tuning());
        // LSP version 2.
        let bad_version = packet_bytes(control::SYN, 0x18, 0, 0, &[0x02; 10]);
        link.handle_bytes(&bad_version, now);
        assert_eq!(link.state(), LinkState::Down);

        let mut link = LinkLayer::new(tuning());
        // Only a file transfer session.
        let no_control = packet_bytes(
            control::SYN,
            0x18,
            0,
            0,
            &[
                0x01, 0x05, 0x10, 0x00, 0x01, 0xF4, 0x00, 0xB0, 0x1E, 0x0A, 0x02, 0x01, 0x01,
            ],
        );
        link.handle_bytes(&no_control, now);
        assert_eq!(link.state(), LinkState::Down);
        assert!(
            events(&mut link)
                .iter()
                .any(|e| matches!(e, LinkEvent::Down(LinkDownReason::NoControlSession)))
        );
    }

    #[test]
    fn lsp_parsing_skips_unknown_session_types() {
        let lsp = Lsp::parse(&[
            0x01, 0x05, 0x10, 0x00, 0x01, 0xF4, 0x00, 0xB0, 0x1E, 0x0A, 0x07, 0x09, 0x01, 0x01,
            0x00, 0x02,
        ])
        .unwrap();
        assert_eq!(lsp.sessions.len(), 2);
        assert_eq!(lsp.control_session(), Some(1));
        assert_eq!(lsp.max_len, 4096);
    }

    #[test]
    fn after_is_modular() {
        assert!(after(1, 0));
        assert!(!after(0, 1));
        assert!(after(0, 255));
        assert!(!after(5, 5));
        assert!(after(10, 250));
    }
}
