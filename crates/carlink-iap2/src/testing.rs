//! In-memory fake car (accessory role) for tests of this crate and of
//! `carlinkd`.
//!
//! The fake car speaks the accessory side of the link (detect, SYN, final ACK,
//! sequenced data with acknowledgements) and answers the control messages a
//! Bronco is expected to answer: identification, certificate and challenge,
//! subscriptions, vehicle status, and optionally the CarPlay start (0x4301).
//! Bytes go in and come out; nothing touches a socket.

use std::collections::VecDeque;
use std::time::Instant;

use bytes::Bytes;

use crate::Iap2Event;
use crate::csm::{ControlAssembler, Message, Param, id};
use crate::packet::{self, DETECT, Frame, FrameReader, Header, control};
use crate::session::Iap2Session;

/// Behaviour switches of the fake car.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeCarOptions {
    /// List 0x4301 (CarPlayStartSession) in the car's sent messages, and send
    /// it when the phone asks for CarPlayAvailability.
    pub offer_carplay_start: bool,
    /// Length of the certificate the car sends.
    pub cert_len: usize,
    /// Declare the location component and answer 0xFFFA with NMEA.
    pub location: bool,
    /// Declare the vehicle status component and answer 0xA100.
    pub vehicle_status: bool,
    /// Sentences the fake car emits for location (must carry checksums).
    pub nmea_sentences: Vec<String>,
    /// Ignore the phone's IdentificationRejected (spec 02 §5.3 "not honoured").
    pub ignore_rejection: bool,
}

impl Default for FakeCarOptions {
    fn default() -> Self {
        Self {
            offer_carplay_start: false,
            cert_len: 908,
            location: true,
            vehicle_status: true,
            ignore_rejection: false,
            nmea_sentences: vec![
                nmea("GPGGA,120000.00,4851.402000,N,00221.102000,E,6,17,0.8,35.0,M,44.8,M,,"),
                nmea("GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E"),
                nmea("PASCD,43200.000,C,D,1,1,0.00,10.556"),
            ],
        }
    }
}

/// Builds a sentence with a correct XOR checksum from the body (without `$`
/// and `*HH`).
pub fn nmea(body: &str) -> String {
    let ck = body.bytes().fold(0u8, |acc, b| acc ^ b);
    format!("${body}*{ck:02X}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CarLink {
    Idle,
    SynSent,
    Open,
}

/// The accessory side of a link and of the control session.
#[derive(Debug)]
pub struct FakeCar {
    opts: FakeCarOptions,
    link: CarLink,
    reader: FrameReader,
    assembler: ControlAssembler,
    out: VecDeque<Bytes>,
    tx_next: u8,
    rx_last: u8,
    revised: bool,
    /// Every control message the phone sent, in order.
    pub received: Vec<Message>,
    /// The phone's 0x4300 arrived.
    pub saw_availability: bool,
    /// The phone sent AuthenticationSucceeded.
    pub authenticated: bool,
    /// Phone-side 0xAE00/0xAE03 power answers arrived.
    pub saw_power_answer: bool,
    /// Do not answer StartIdentification; the test sends identification itself.
    pub silent_identification: bool,
    /// The accepted-message list the car declares, replacing the default.
    pub accepted_override: Option<Vec<u16>>,
    /// The power fields the car asks for in StartPowerUpdates (0xAE00).
    pub power_fields: Vec<u16>,
}

const CAR_SYN_PSN: u8 = 0x18;

impl FakeCar {
    /// A car with the given behaviour, not connected yet.
    pub fn new(opts: FakeCarOptions) -> Self {
        Self {
            opts,
            link: CarLink::Idle,
            reader: FrameReader::new(),
            assembler: ControlAssembler::new(),
            out: VecDeque::new(),
            tx_next: CAR_SYN_PSN,
            rx_last: 0,
            revised: false,
            received: Vec::new(),
            saw_availability: false,
            authenticated: false,
            saw_power_answer: false,
            silent_identification: false,
            accepted_override: None,
            power_fields: vec![0, 1, 4, 5, 6],
        }
    }

    /// The car's SYN LSP, as in the Jaguar capture (window 5, 4096 bytes,
    /// control session 1, file transfer session 2).
    pub const LSP: [u8; 16] = [
        0x01, 0x05, 0x10, 0x00, 0x01, 0xF4, 0x00, 0xB0, 0x1E, 0x0A, 0x01, 0x00, 0x02, 0x02, 0x01,
        0x01,
    ];

    /// Power-on of the car: its detect and SYN, as the first transfers.
    pub fn connect(&mut self) -> Vec<Bytes> {
        self.connect_at(CAR_SYN_PSN)
    }

    /// Like [`connect`](Self::connect), with the SYN's PSN chosen by the test.
    /// A different PSN on an open link is a restart.
    pub fn connect_at(&mut self, psn: u8) -> Vec<Bytes> {
        let syn = packet::encode(
            &Header {
                control: control::SYN,
                psn,
                pan: 0,
                session: 0,
            },
            &Self::LSP,
        )
        .unwrap_or_default();
        self.link = CarLink::SynSent;
        self.tx_next = psn.wrapping_add(1);
        vec![Bytes::from_static(&DETECT), syn]
    }

    /// Queues the first `cut` bytes of `msg` as one data packet, so the phone
    /// holds a fragment of a control message.
    pub fn send_partial(&mut self, msg: &Message, cut: usize) {
        let Ok(payload) = msg.encode() else {
            return;
        };
        let cut = cut.min(payload.len());
        let header = Header {
            control: control::ACK,
            psn: self.tx_next,
            pan: self.rx_last,
            session: 1,
        };
        self.tx_next = self.tx_next.wrapping_add(1);
        if let Ok(bytes) = packet::encode(&header, &payload[..cut]) {
            self.out.push_back(bytes);
        }
    }

    /// Takes the phone's bytes and returns the car's replies.
    pub fn handle_bytes(&mut self, data: &[u8]) -> Vec<Bytes> {
        self.reader.push(data);
        while let Some(frame) = self.reader.next_frame() {
            if let Frame::Packet { header, payload } = frame {
                self.on_packet(header, &payload);
            }
        }
        self.out.drain(..).collect()
    }

    fn on_packet(&mut self, header: Header, payload: &[u8]) {
        match self.link {
            CarLink::SynSent => {
                if header.has(control::SYN) {
                    self.rx_last = header.psn;
                    self.link = CarLink::Open;
                    self.push_ack_only(header.psn);
                }
            }
            CarLink::Open => {
                if header.has(control::SYN) || payload.is_empty() {
                    return;
                }
                if header.session != 1 {
                    return;
                }
                if header.psn == self.rx_last.wrapping_add(1) {
                    self.rx_last = header.psn;
                    let mut messages = Vec::new();
                    self.assembler.push(payload, &mut messages);
                    for m in messages {
                        self.on_message(m);
                    }
                }
                self.push_ack_only(self.rx_last);
            }
            CarLink::Idle => {}
        }
    }

    fn push_ack_only(&mut self, pan: u8) {
        let header = Header {
            control: control::ACK,
            psn: self.tx_next.wrapping_sub(1),
            pan,
            session: 0,
        };
        if let Ok(bytes) = packet::encode(&header, &[]) {
            self.out.push_back(bytes);
        }
    }

    /// Sends one control message as a data packet on session 1.
    pub fn send(&mut self, msg: &Message) {
        let Ok(payload) = msg.encode() else {
            return;
        };
        let header = Header {
            control: control::ACK,
            psn: self.tx_next,
            pan: self.rx_last,
            session: 1,
        };
        self.tx_next = self.tx_next.wrapping_add(1);
        if let Ok(bytes) = packet::encode(&header, &payload) {
            self.out.push_back(bytes);
        }
    }

    /// The car's `IdentificationInformation` as it would send it now.
    pub fn identification(&self) -> Message {
        let mut sent = vec![
            id::AUTHENTICATION_CERTIFICATE,
            id::IDENTIFICATION_INFORMATION,
            id::BLUETOOTH_CONNECTION_UPDATE,
            id::BLUETOOTH_COMPONENT_INFORMATION,
            id::START_NOW_PLAYING_UPDATES,
            id::START_BLUETOOTH_CONNECTION_UPDATES,
            id::START_POWER_UPDATES,
            id::POWER_SOURCE_UPDATE,
            id::START_CALL_STATE_UPDATES,
            id::START_COMMUNICATIONS_UPDATES,
            id::START_LIST_UPDATES,
            id::START_MEDIA_LIBRARY_INFORMATION,
            id::LOCATION_INFORMATION,
            id::VEHICLE_STATUS_UPDATE,
        ];
        if self.opts.offer_carplay_start && !self.revised {
            sent.push(id::CARPLAY_START_SESSION);
        }
        let accepted = [
            id::CARPLAY_AVAILABILITY,
            id::DEVICE_UUID_UPDATE,
            id::DEVICE_LANGUAGE_UPDATE,
            id::DEVICE_INFORMATION_UPDATE,
            id::DEVICE_TIME_UPDATE,
            id::DEVICE_TRANSPORT_IDENTIFIER,
            id::BLUETOOTH_CONNECTION_UPDATE,
            id::MEDIA_LIBRARY_INFORMATION,
            id::CALL_STATE_UPDATE,
            id::COMMUNICATIONS_UPDATE,
            id::LIST_UPDATE,
            id::NOW_PLAYING_UPDATE,
            id::POWER_UPDATE,
            id::START_VEHICLE_STATUS_UPDATES,
            id::START_LOCATION_INFORMATION,
            id::AUTHENTICATION_SUCCEEDED,
            id::MEDIA_LIBRARY_UPDATE,
        ];
        let accepted: Vec<u16> = self
            .accepted_override
            .clone()
            .unwrap_or_else(|| accepted.to_vec());
        let mut m = Message::new(id::IDENTIFICATION_INFORMATION)
            .text(0, "Ford Bronco")
            .text(1, "Bronco")
            .text(2, "Ford")
            .text(3, "TESTSERIAL")
            .text(4, "S22A_TEST")
            .text(5, "H1")
            .u16_list(6, &sent)
            .u16_list(7, &accepted)
            .u8(8, 2)
            .u16(9, 2100)
            .text(12, "en")
            .text(13, "en");
        let usb = [
            Param::raw(0, &0x0016u16.to_be_bytes()),
            Param::text(1, "iAP2"),
            Param::raw(2, &[]),
            Param::raw(3, &[1]),
            Param::raw(4, &[]),
        ];
        if let Ok(next) = m.clone().group(16, &usb) {
            m = next;
        }
        if self.opts.location {
            let members = [
                Param::raw(0, &0x0089u16.to_be_bytes()),
                Param::text(1, "GPS"),
                Param::raw(17, &[]),
                Param::raw(18, &[]),
                Param::raw(20, &[]),
                Param::raw(23, &[]),
            ];
            if let Ok(next) = m.clone().group(22, &members) {
                m = next;
            }
        }
        if self.opts.vehicle_status {
            let members = [
                Param::raw(0, &0x0095u16.to_be_bytes()),
                Param::text(1, "VehicleStatus"),
                Param::raw(3, &[]),
                Param::raw(4, &[]),
                Param::raw(5, &[]),
                Param::raw(6, &[]),
                Param::raw(9, &[]),
                Param::raw(18, &[]),
            ];
            if let Ok(next) = m.clone().group(21, &members) {
                m = next;
            }
        }
        m
    }

    fn on_message(&mut self, msg: Message) {
        self.received.push(msg.clone());
        match msg.id {
            id::START_IDENTIFICATION => {
                if !self.silent_identification {
                    let ident = self.identification();
                    self.send(&ident);
                }
            }
            id::IDENTIFICATION_REJECTED => {
                if self.opts.ignore_rejection {
                    return;
                }
                self.revised = true;
                let ident = self.identification();
                self.send(&ident);
            }
            id::IDENTIFICATION_ACCEPTED => {}
            id::REQUEST_AUTHENTICATION_CERTIFICATE => {
                let cert = vec![0x30u8; self.opts.cert_len];
                self.send(&Message::new(id::AUTHENTICATION_CERTIFICATE).with(0, cert));
            }
            id::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE => {
                let sig = vec![0x55u8; 64];
                self.send(&Message::new(id::AUTHENTICATION_RESPONSE).with(0, sig));
            }
            id::AUTHENTICATION_SUCCEEDED => {
                self.authenticated = true;
                self.subscriptions();
            }
            id::CARPLAY_AVAILABILITY => {
                self.saw_availability = true;
                if self.opts.offer_carplay_start && !self.revised {
                    let mut m = Message::new(id::CARPLAY_START_SESSION);
                    let members = [Param::text(0, "fe80::1")];
                    if let Ok(next) = m.clone().group(0, &members) {
                        m = next;
                    }
                    m = m
                        .u32(2, 7000)
                        .text(3, "DEVICEID")
                        .text(4, "PUBKEY")
                        .text(5, "360.14.4");
                    self.send(&m);
                }
            }
            id::START_LOCATION_INFORMATION => {
                if self.opts.location {
                    let mut m = Message::new(id::LOCATION_INFORMATION);
                    for s in self.opts.nmea_sentences.clone() {
                        m = m.text(0, &s);
                    }
                    self.send(&m);
                }
            }
            id::START_VEHICLE_STATUS_UPDATES => {
                if self.opts.vehicle_status {
                    let m = Message::new(id::VEHICLE_STATUS_UPDATE)
                        .u16(3, 412)
                        .with(4, 12i16.to_be_bytes())
                        .with(5, 21i16.to_be_bytes())
                        .bool(6, false)
                        .u8(9, 1)
                        .u8(18, 2);
                    self.send(&m);
                }
            }
            id::POWER_UPDATE => {}
            _ => {}
        }
    }

    /// What the car sends right after authentication (spec 02 §4.7).
    fn subscriptions(&mut self) {
        let mut power = Message::new(id::START_POWER_UPDATES);
        for field in self.power_fields.clone() {
            power = power.flag(field);
        }
        let subs = [
            Message::new(id::START_BLUETOOTH_CONNECTION_UPDATES).u16(0, 1),
            Message::new(id::START_NOW_PLAYING_UPDATES),
            power,
            Message::new(id::START_MEDIA_LIBRARY_INFORMATION),
            Message::new(id::START_COMMUNICATIONS_UPDATES)
                .flag(0)
                .flag(1)
                .flag(2)
                .flag(4)
                .flag(5)
                .flag(6),
            Message::new(id::START_CALL_STATE_UPDATES)
                .flag(0)
                .flag(1)
                .flag(2)
                .flag(3)
                .flag(4),
            Message::new(id::START_LIST_UPDATES).flag(1),
        ];
        for m in subs {
            self.send(&m);
        }
    }
}

/// Runs bytes between a session and a fake car until neither has anything
/// more to say. `initial` is the first block for the phone (usually empty
/// after a session call). Returns the events the session produced.
pub fn pump(
    session: &mut Iap2Session,
    car: &mut FakeCar,
    now: Instant,
    initial: Vec<Bytes>,
) -> Vec<Iap2Event> {
    let mut events = Vec::new();
    let mut car_to_phone = initial;
    for _ in 0..10_000 {
        let mut progressed = false;
        for block in std::mem::take(&mut car_to_phone) {
            session.handle_bytes(&block, now);
            progressed = true;
        }
        while let Some(block) = session.poll_transmit() {
            progressed = true;
            car_to_phone.extend(car.handle_bytes(&block));
        }
        while let Some(event) = session.poll_event() {
            events.push(event);
        }
        if !progressed {
            break;
        }
    }
    events
}

/// Full bring-up: the car connects, the phone identifies, authenticates and
/// subscribes. Returns the events produced in order.
pub fn bring_up(session: &mut Iap2Session, car: &mut FakeCar, now: Instant) -> Vec<Iap2Event> {
    session.start(now);
    let first = car.connect();
    pump(session, car, now, first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Iap2State;
    use carlink_core::config::{Iap2Config, Iap2StartStrategy};

    fn config(strategy: Iap2StartStrategy) -> Iap2Config {
        Iap2Config {
            start_strategy: strategy,
            ..Iap2Config::default()
        }
    }

    #[test]
    fn plain_bring_up_reaches_ready_without_carplay_start() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&config(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let events = bring_up(&mut session, &mut car, now);
        assert!(events.iter().any(|e| matches!(e, Iap2Event::LinkUp { .. })));
        assert!(events.iter().any(|e| matches!(e, Iap2Event::Identified(_))));
        assert!(events.iter().any(|e| matches!(
            e,
            Iap2Event::Ready {
                used_strategy: Iap2StartStrategy::RejectStartSession
            }
        )));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Iap2Event::CarPlayStart(_)))
        );
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(car.authenticated);
        // The burst was sent in the spec order, before subscriptions answered.
        let ids: Vec<u16> = car.received.iter().map(|m| m.id).collect();
        let pos = |want: u16| ids.iter().position(|i| *i == want);
        assert!(pos(id::DEVICE_UUID_UPDATE).is_some());
        assert!(pos(id::DEVICE_LANGUAGE_UPDATE).is_some());
        assert!(pos(id::DEVICE_INFORMATION_UPDATE).is_some());
        assert!(pos(id::DEVICE_UUID_UPDATE) < pos(id::DEVICE_LANGUAGE_UPDATE));
        assert!(pos(id::DEVICE_LANGUAGE_UPDATE) < pos(id::DEVICE_INFORMATION_UPDATE));
        assert!(pos(id::START_LOCATION_INFORMATION).is_some());
        assert!(pos(id::START_VEHICLE_STATUS_UPDATES).is_some());
        assert!(!ids.contains(&id::CARPLAY_AVAILABILITY));
    }

    #[test]
    fn car_offering_carplay_start_is_rejected_then_accepted_on_revision() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&config(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions {
            offer_carplay_start: true,
            ..FakeCarOptions::default()
        });
        let events = bring_up(&mut session, &mut car, now);
        let rejected = car
            .received
            .iter()
            .any(|m| m.id == id::IDENTIFICATION_REJECTED && m.u16_value(6) == Some(0x4301));
        assert!(rejected, "phone must reject 0x4301 first");
        assert!(events.iter().any(|e| matches!(
            e,
            Iap2Event::Ready {
                used_strategy: Iap2StartStrategy::RejectStartSession
            }
        )));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Iap2Event::CarPlayStart(_)))
        );
    }

    #[test]
    fn modern_strategy_sends_availability_and_gets_carplay_start() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&config(Iap2StartStrategy::Modern));
        let mut car = FakeCar::new(FakeCarOptions {
            offer_carplay_start: true,
            ..FakeCarOptions::default()
        });
        let events = bring_up(&mut session, &mut car, now);
        assert!(car.saw_availability);
        let start = events.iter().find_map(|e| match e {
            Iap2Event::CarPlayStart(h) => Some(h.clone()),
            _ => None,
        });
        let hint = start.expect("car sends CarPlayStartSession after availability");
        assert_eq!(hint.addresses, vec!["fe80::1".to_string()]);
        assert_eq!(hint.port, Some(7000));
        assert_eq!(hint.device_id.as_deref(), Some("DEVICEID"));
        assert!(events.iter().any(|e| matches!(
            e,
            Iap2Event::Ready {
                used_strategy: Iap2StartStrategy::Modern
            }
        )));
    }

    #[test]
    fn location_sentences_arrive_as_checked_nmea() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&config(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let events = bring_up(&mut session, &mut car, now);
        let nmea_events: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                Iap2Event::Nmea(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(nmea_events.len(), 3);
        assert!(nmea_events[2].starts_with("$PASCD"));
    }

    #[test]
    fn vehicle_status_is_typed() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&config(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let events = bring_up(&mut session, &mut car, now);
        let status = events.iter().find_map(|e| match e {
            Iap2Event::VehicleStatus(s) => Some(s.clone()),
            _ => None,
        });
        let status = status.expect("vehicle status event");
        assert_eq!(status.range, Some(412));
        assert_eq!(status.outside_temperature, Some(12));
        assert_eq!(status.inside_temperature, Some(21));
    }

    #[test]
    fn car_without_location_or_status_components_gets_no_requests() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&config(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions {
            location: false,
            vehicle_status: false,
            ..FakeCarOptions::default()
        });
        let _ = bring_up(&mut session, &mut car, now);
        assert!(
            !car.received
                .iter()
                .any(|m| m.id == id::START_LOCATION_INFORMATION)
        );
        assert!(
            !car.received
                .iter()
                .any(|m| m.id == id::START_VEHICLE_STATUS_UPDATES)
        );
        assert_eq!(session.state(), Iap2State::Ready);
    }

    #[test]
    fn now_playing_flows_after_subscription_and_is_rate_limited() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&config(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        // The car subscribed to now playing during bring-up; the reset went out.
        let updates = |car: &FakeCar| {
            car.received
                .iter()
                .filter(|m| m.id == id::NOW_PLAYING_UPDATE)
                .count()
        };
        let before = updates(&car);
        assert!(before >= 1);
        let np = crate::NowPlayingUpdate {
            title: "Song".into(),
            artist: Some("Band".into()),
            playing: true,
            ..Default::default()
        };
        session
            .send(crate::Iap2Command::NowPlaying(np.clone()))
            .unwrap();
        let after_first = pump(&mut session, &mut car, now, Vec::new());
        assert!(after_first.is_empty());
        assert_eq!(updates(&car), before + 1);
        // A second change inside 500 ms is held back until the timer runs.
        session
            .send(crate::Iap2Command::NowPlaying(crate::NowPlayingUpdate {
                title: "Other".into(),
                ..np
            }))
            .unwrap();
        let _ = pump(&mut session, &mut car, now, Vec::new());
        assert_eq!(updates(&car), before + 1);
        let later = now + std::time::Duration::from_millis(600);
        session.handle_timeout(later);
        let _ = pump(&mut session, &mut car, later, Vec::new());
        assert_eq!(updates(&car), before + 2);
    }

    #[test]
    fn silent_car_times_out_during_identification() {
        use crate::packet::{self, Header, control};
        let start = Instant::now();
        let mut session = Iap2Session::new(&config(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        session.start(start);
        for block in car.connect() {
            session.handle_bytes(&block, start);
        }
        while session.poll_transmit().is_some() {}
        // The car's final ACK opens the link; after that it never answers.
        let final_ack = packet::encode(
            &Header {
                control: control::ACK,
                psn: 0x18,
                pan: 0x00,
                session: 0,
            },
            &[],
        )
        .unwrap();
        session.handle_bytes(&final_ack, start);
        while session.poll_transmit().is_some() {}
        let mut t = start;
        for _ in 0..40 {
            t += std::time::Duration::from_secs(1);
            session.handle_timeout(t);
            while session.poll_transmit().is_some() {}
            if session.state() == Iap2State::Down {
                break;
            }
        }
        assert_eq!(session.state(), Iap2State::Down);
        let mut reason = None;
        while let Some(event) = session.poll_event() {
            if let Iap2Event::Down(r) = event {
                reason = Some(r);
            }
        }
        assert_eq!(reason, Some(crate::LinkDownReason::IdentificationTimeout));
    }
    #[test]
    fn nmea_helper_builds_valid_sentences() {
        assert!(crate::features::nmea_checksum_ok(&nmea("PASCD,1,2")));
    }
}
