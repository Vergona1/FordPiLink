//! The phone-role control session (spec 02 §4-6): identification, the start
//! decision, authentication, the post-authentication burst, the car's
//! subscriptions and the feature messages.
//!
//! [`Iap2Session`] is sans-IO: bytes in with [`handle_bytes`], bytes out with
//! [`poll_transmit`], events out with [`poll_event`], and timers with
//! [`handle_timeout`] / [`next_deadline`].
//!
//! The UNCONFIRMED switches (send gate, authentication first, advertised
//! window, device UUID, ACK session id and so on) live in
//! [`SessionTunables`]; their defaults are the spec defaults.
//!
//! [`handle_bytes`]: Iap2Session::handle_bytes
//! [`poll_transmit`]: Iap2Session::poll_transmit
//! [`poll_event`]: Iap2Session::poll_event
//! [`handle_timeout`]: Iap2Session::handle_timeout
//! [`next_deadline`]: Iap2Session::next_deadline

use std::collections::{BTreeSet, VecDeque};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use carlink_core::CarPlayStartHint;
use carlink_core::config::{Iap2Config, Iap2StartStrategy};
use sha2::{Digest, Sha256};
use tracing::{debug, info, trace, warn};

use crate::csm::{self, ControlAssembler, Message, Param, build, id};
use crate::features;
use crate::guidance::RouteGuidance;
use crate::identification::CarIdentification;
use crate::link::{
    AckSessionMode, LinkEvent, LinkLayer, LinkState, LinkTuning, SessionType, hex_dump,
};
use crate::{
    CallStateUpdate, Iap2Command, Iap2Error, Iap2Event, Iap2State, LinkDownReason, NowPlayingUpdate,
};

/// How long the car has to answer a challenge before we try the next length.
pub const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(2);
/// Minimum spacing of now-playing updates.
pub const NOW_PLAYING_INTERVAL: Duration = Duration::from_millis(500);
/// Challenge lengths for certificates other than 607..=609 bytes (spec 02 §4.5).
pub const DEFAULT_RSA_LADDER: [usize; 3] = [20, 32, 16];
/// Leading bytes of a non-control session's first payload kept in the log.
const FIRST_PAYLOAD_DUMP: usize = 256;
/// Leading bytes of a control payload shown when the reassembler discards.
const DISCARD_DUMP: usize = 32;

/// Challenge lengths to try for a certificate of this length (spec 02 §4.5):
/// 32 bytes first for a 607..=609-byte certificate, otherwise `rsa_ladder`.
pub fn challenge_ladder(cert_len: usize, rsa_ladder: &[usize]) -> Vec<usize> {
    if (607..=609).contains(&cert_len) {
        vec![32, 20, 16]
    } else {
        rsa_ladder.to_vec()
    }
}

/// Small xorshift generator for challenges and identifiers. Not
/// cryptographic: the car does not care what the challenge is (spec 02 §4.5).
#[derive(Debug)]
struct Rng(u64);

impl Rng {
    fn seeded() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(0))
            .unwrap_or(0);
        // The clock may not be set at boot, so mix in the per-process keys the
        // standard library takes from the operating system.
        let keys = RandomState::new().build_hasher().finish();
        Self((nanos ^ keys) | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

/// A random version-4 UUID in upper case, as iAP2 `DeviceUUIDUpdate` wants.
fn random_uuid(rng: &mut Rng) -> String {
    let mut b = [0u8; 16];
    rng.fill(&mut b);
    format_uuid(b, 4)
}

/// A new random UUID, for a device UUID that is stored.
pub(crate) fn generate_uuid() -> String {
    random_uuid(&mut Rng::seeded())
}

/// The device UUID when none is configured or stored: always the same for the
/// same device name, so the car does not see a new phone at every plug-in.
fn derived_device_uuid(device_name: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"carlink-iap2 device uuid");
    hash.update(device_name.as_bytes());
    let digest = hash.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    format_uuid(b, 8)
}

/// `text` in the upper-case 8-4-4-4-12 form, or `None` when it is no UUID.
/// The other notations the configuration accepts (without hyphens, in braces,
/// with `urn:uuid:`) are rewritten: the car expects only this form.
pub(crate) fn normalize_uuid(text: &str) -> Option<String> {
    let text = text.strip_prefix("urn:uuid:").unwrap_or(text);
    let text = text
        .strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
        .unwrap_or(text);
    let groups: Vec<&str> = text.split('-').collect();
    let hyphenated = groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12]);
    let simple = groups.len() == 1 && text.len() == 32;
    let hex = groups.concat();
    let digits = hex.bytes().all(|b| b.is_ascii_hexdigit());
    ((hyphenated || simple) && digits).then(|| hyphenate(&hex.to_ascii_uppercase()))
}

/// Upper-case 8-4-4-4-12 text of `b` with the version and variant bits set.
fn format_uuid(mut b: [u8; 16], version: u8) -> String {
    b[6] = (b[6] & 0x0F) | (version << 4);
    b[8] = (b[8] & 0x3F) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02X}")).collect();
    hyphenate(&hex)
}

/// 32 hexadecimal digits as 8-4-4-4-12.
fn hyphenate(hex: &str) -> String {
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// The ids of a group parameter's members. Absent group means none.
fn group_ids(msg: &Message, group: u16) -> BTreeSet<u16> {
    msg.group_value(group)
        .unwrap_or_default()
        .iter()
        .map(|p| p.id)
        .collect()
}

/// The switches the spec marks UNCONFIRMED (spec 02 §4.1, §4.3, §4.6, §12).
/// The defaults match the spec. [`SessionTunables::from_config`] takes them
/// from `[iap2]`; pass other values with [`crate::run_with_tunables`] or
/// [`Iap2Session::with_tunables`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTunables {
    /// Refuse messages the car did not list as accepted (spec 02 §4.3).
    pub send_gate: bool,
    /// Authenticate before identification (spec 02 §4.1, configuration switch).
    pub auth_first: bool,
    /// Receive window advertised in the SYN+ACK (spec 02 §12 item 5).
    pub advertised_window: u8,
    /// Receive limit advertised in the SYN+ACK (spec 02 §12 item 5).
    pub advertised_max_len: u16,
    /// Session id of ACK-only packets (spec 02 §12 item 6).
    pub ack_session: AckSessionMode,
    /// Answer the car's detect sequence while the link is open (spec 02 §2.1).
    pub echo_detect_when_open: bool,
    /// An EAK that asks for packets we no longer hold takes the link down
    /// (spec 02 §2.8). When off, it is answered with a plain ACK.
    pub eak_without_unacked_is_fatal: bool,
    /// Send DeviceTimeUpdate once a clock is set (spec 02 §4.6, item 7).
    pub send_time_update: bool,
    /// Time zone offset the driver gives DeviceTimeUpdate, minutes east of UTC.
    pub tz_offset_minutes: i16,
    /// Daylight saving offset the driver gives DeviceTimeUpdate, minutes.
    pub dst_offset_minutes: i8,
    /// USB transport identifier for DeviceTransportIdentifier and CarPlayAvailability.
    pub usb_transport_identifier: Option<String>,
    /// Bluetooth address for DeviceTransportIdentifier.
    pub bluetooth_address: Option<String>,
    /// Device UUID to announce. When absent the driver takes the stored one
    /// (`iap2.device_uuid_path`), and a session without a driver derives one
    /// from the device name.
    pub device_uuid: Option<String>,
    /// Challenge lengths for certificates other than 607..=609 bytes.
    pub challenge_ladder_rsa: Vec<usize>,
}

impl Default for SessionTunables {
    fn default() -> Self {
        Self::from_config(&Iap2Config::default())
    }
}

impl SessionTunables {
    /// The tunables `[iap2]` asks for.
    pub fn from_config(cfg: &Iap2Config) -> Self {
        Self {
            send_gate: cfg.send_gate,
            auth_first: cfg.auth_first,
            advertised_window: cfg.advertised_window,
            advertised_max_len: cfg.advertised_max_len,
            ack_session: cfg.ack_session_mode,
            echo_detect_when_open: cfg.echo_detect_when_open,
            eak_without_unacked_is_fatal: cfg.eak_without_unacked_is_fatal,
            send_time_update: cfg.send_time_update,
            tz_offset_minutes: cfg.tz_offset_minutes,
            dst_offset_minutes: cfg.dst_offset_minutes,
            usb_transport_identifier: cfg.usb_transport_identifier.clone(),
            bluetooth_address: cfg.bluetooth_address.clone(),
            device_uuid: cfg.device_uuid.clone(),
            challenge_ladder_rsa: cfg.challenge_ladder_rsa.clone(),
        }
    }

    /// `true` when no usable device UUID is configured.
    pub(crate) fn needs_device_uuid(&self) -> bool {
        self.device_uuid
            .as_deref()
            .and_then(normalize_uuid)
            .is_none()
    }
}

/// The sans-IO phone-role control session. See the module documentation.
#[derive(Debug)]
pub struct Iap2Session {
    cfg: Iap2Config,
    tun: SessionTunables,
    link: LinkLayer,
    assembler: ControlAssembler,
    phase: Iap2State,
    now: Instant,
    started: Option<Instant>,
    opened: bool,
    events: VecDeque<Iap2Event>,
    rng: Rng,
    device_uuid: String,
    // identification and start decision
    ident: Option<CarIdentification>,
    accepts: Vec<u16>,
    rejections: u8,
    strategy: Iap2StartStrategy,
    ident_deadline: Option<Instant>,
    /// StartIdentification (0x1D00) has been sent in this bring-up.
    ident_requested: bool,
    /// IdentificationAccepted (0x1D02) has been sent in this bring-up.
    ident_accepted: bool,
    // authentication
    cert_len: usize,
    challenge_attempt: usize,
    challenge_deadline: Option<Instant>,
    auth_deadline: Option<Instant>,
    /// The car's challenge response was accepted and AuthenticationSucceeded sent.
    auth_done: bool,
    ready: bool,
    // subscriptions and feature state
    now_playing_on: bool,
    np: Option<NowPlayingUpdate>,
    np_pending: bool,
    np_last: Option<Instant>,
    np_media_fields: BTreeSet<u16>,
    np_playback_fields: BTreeSet<u16>,
    call_fields: Option<BTreeSet<u16>>,
    /// The calls there are, each with its UUID.
    calls: Vec<(CallStateUpdate, String)>,
    comms_fields: Option<BTreeSet<u16>>,
    /// `None` when both switches are off.
    guidance: Option<RouteGuidance>,
    /// What the daemon asked for CarPlay availability, kept until Ready.
    availability_wanted: Option<bool>,
    availability_sent: bool,
    power_sent: BTreeSet<u16>,
    carplay_hint: Option<CarPlayStartHint>,
    usb_identifier: Option<String>,
    bt_identifier: Option<String>,
    /// Unix seconds, zone offset, DST offset, and when that was the time.
    clock: Option<(u64, i16, i8, Instant)>,
    unhandled_seen: BTreeSet<u16>,
    /// Periodic message ids already logged once at info.
    periodic_seen: BTreeSet<u16>,
    gated_seen: BTreeSet<u16>,
    payloads_logged: Vec<SessionType>,
}

impl Iap2Session {
    /// A session that has not started, with the tunables from the
    /// configuration. The transport must be open before
    /// [`start`](Self::start).
    pub fn new(cfg: &Iap2Config) -> Self {
        Self::with_tunables(cfg, SessionTunables::from_config(cfg))
    }

    /// Like [`new`](Self::new), with explicit tunables.
    pub fn with_tunables(cfg: &Iap2Config, mut tun: SessionTunables) -> Self {
        let rng = Rng::seeded();
        let device_uuid = tun
            .device_uuid
            .as_deref()
            .and_then(normalize_uuid)
            .unwrap_or_else(|| derived_device_uuid(&cfg.device_name));
        tun.challenge_ladder_rsa.retain(|len| *len > 0);
        if tun.challenge_ladder_rsa.is_empty() {
            tun.challenge_ladder_rsa = DEFAULT_RSA_LADDER.to_vec();
        }
        let link_tuning = LinkTuning {
            advertised_window: tun.advertised_window,
            advertised_max_len: tun.advertised_max_len,
            ack_session: tun.ack_session,
            echo_detect_when_open: tun.echo_detect_when_open,
            eak_without_unacked_is_fatal: tun.eak_without_unacked_is_fatal,
            ..LinkTuning::from_config(cfg)
        };
        let usb_identifier = tun
            .usb_transport_identifier
            .clone()
            .filter(|s| !s.is_empty());
        let bt_identifier = tun.bluetooth_address.clone().filter(|s| !s.is_empty());
        Self {
            cfg: cfg.clone(),
            link: LinkLayer::new(link_tuning),
            assembler: ControlAssembler::new(),
            phase: Iap2State::Idle,
            now: Instant::now(),
            started: None,
            opened: false,
            events: VecDeque::new(),
            rng,
            device_uuid,
            ident: None,
            accepts: Vec::new(),
            rejections: 0,
            strategy: cfg.start_strategy,
            ident_deadline: None,
            ident_requested: false,
            ident_accepted: false,
            cert_len: 0,
            challenge_attempt: 0,
            challenge_deadline: None,
            auth_deadline: None,
            auth_done: false,
            ready: false,
            now_playing_on: false,
            np: None,
            np_pending: false,
            np_last: None,
            np_media_fields: BTreeSet::new(),
            np_playback_fields: BTreeSet::new(),
            call_fields: None,
            calls: Vec::new(),
            comms_fields: None,
            guidance: (cfg.guidance || cfg.guidance_demo).then(|| RouteGuidance::new(cfg.guidance)),
            availability_wanted: None,
            availability_sent: false,
            power_sent: BTreeSet::new(),
            carplay_hint: None,
            usb_identifier,
            bt_identifier,
            clock: None,
            unhandled_seen: BTreeSet::new(),
            periodic_seen: BTreeSet::new(),
            gated_seen: BTreeSet::new(),
            payloads_logged: Vec::new(),
            tun,
        }
    }

    /// The transport is open. Starts waiting for the car's detect and SYN.
    ///
    /// Note: on wired USB the car sends the detect first and we only echo it
    /// (spec 02 §2.1). The phone never originates a detect, because a detect we
    /// sent would be echoed back and the two sides would echo forever.
    pub fn start(&mut self, now: Instant) {
        if self.phase != Iap2State::Idle {
            return;
        }
        self.now = now;
        self.started = Some(now);
        self.phase = Iap2State::Detecting;
    }

    /// Bytes from the car's bulk IN endpoint, any fragmentation.
    pub fn handle_bytes(&mut self, data: &[u8], now: Instant) {
        if self.phase == Iap2State::Down {
            return;
        }
        self.now = now;
        self.link.handle_bytes(data, now);
        self.pump();
    }

    /// Runs every timer that is due at `now`.
    pub fn handle_timeout(&mut self, now: Instant) {
        if self.phase == Iap2State::Down {
            return;
        }
        self.now = now;
        self.link.handle_timeout(now);
        self.pump();
        if self.phase == Iap2State::Down {
            return;
        }
        if let Some(reason) = self.run_timers(now) {
            self.link.close(reason);
            self.pump();
            return;
        }
        self.try_send_now_playing();
        self.send_guidance();
        self.pump();
    }

    /// Next block for the car's bulk OUT endpoint, one link packet each.
    pub fn poll_transmit(&mut self) -> Option<Bytes> {
        self.link.poll_transmit(self.now)
    }

    /// Next event for the daemon.
    pub fn poll_event(&mut self) -> Option<Iap2Event> {
        self.events.pop_front()
    }

    /// The earliest time [`handle_timeout`](Self::handle_timeout) must run.
    /// `None` once the session is down. After a `handle_timeout(now)` the
    /// value is `None` or later than `now`.
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.phase == Iap2State::Down {
            return None;
        }
        let mut next = self.link.next_deadline();
        if !self.opened
            && let Some(started) = self.started
        {
            let open_by = started + Duration::from_millis(self.cfg.link_open_deadline_ms);
            next = earliest(next, Some(open_by));
        }
        next = earliest(next, self.ident_deadline);
        next = earliest(next, self.auth_deadline);
        next = earliest(next, self.challenge_deadline);
        if self.now_playing_on && self.np_pending && self.np.is_some() {
            let due = self
                .np_last
                .map_or(self.now, |last| last + NOW_PLAYING_INTERVAL);
            next = earliest(next, Some(due));
        }
        earliest(
            next,
            self.guidance
                .as_ref()
                .and_then(RouteGuidance::next_deadline),
        )
    }

    /// Queues a command from the daemon.
    ///
    /// This method takes no time. The caller must have called
    /// [`handle_bytes`](Self::handle_bytes) or
    /// [`handle_timeout`](Self::handle_timeout) with the current time first:
    /// packets are stamped, and the now-playing limit is measured, with the
    /// time of the last such call. A stale time makes the link retransmit the
    /// packet at once.
    ///
    /// `CarPlayAvailability` is the one command that reports a refusal: once
    /// the session is Ready and the car does not list 0x4300, the call returns
    /// `Iap2Error::Gated(0x4300)`. Before Ready the request is kept and sent
    /// with the burst. Other gated messages are logged once and dropped.
    pub fn send(&mut self, command: Iap2Command) -> Result<(), Iap2Error> {
        match command {
            Iap2Command::NowPlaying(update) => {
                self.np = Some(update);
                self.np_pending = true;
                self.try_send_now_playing();
            }
            Iap2Command::Calls(calls) => self.update_calls(calls),
            Iap2Command::CarPlayAvailability { wired } => {
                self.availability_wanted = Some(wired);
                if self.ready {
                    let result = self.announce_availability(wired);
                    self.pump();
                    return result;
                }
            }
            Iap2Command::RouteGuidance(route) => {
                if let Some(guidance) = self.guidance.as_mut() {
                    guidance.set(route, self.now);
                    self.send_guidance();
                }
            }
            Iap2Command::RequestStop => {
                self.link.close(LinkDownReason::Requested);
            }
        }
        self.pump();
        Ok(())
    }

    /// The current phase. Between the car's SYN and its final ACK this is
    /// `Negotiating`.
    pub fn state(&self) -> Iap2State {
        match self.phase {
            Iap2State::Detecting if self.link.state() == LinkState::AwaitFinalAck => {
                Iap2State::Negotiating
            }
            phase => phase,
        }
    }

    /// The car's identification once it has been accepted.
    pub fn identification(&self) -> Option<&CarIdentification> {
        self.ident.as_ref()
    }

    /// The device UUID we announce (configured, else derived from the device name).
    pub fn device_uuid(&self) -> &str {
        &self.device_uuid
    }

    /// The strategy in use, once the car's identification has been seen.
    pub const fn start_strategy(&self) -> Iap2StartStrategy {
        self.strategy
    }

    /// The tunables this session runs with.
    pub const fn tunables(&self) -> &SessionTunables {
        &self.tun
    }

    /// USB and Bluetooth transport identifiers for `DeviceTransportIdentifierNotification`
    /// and `CarPlayAvailability`. Unset values are not sent.
    pub fn set_transport_identifiers(&mut self, usb: Option<String>, bluetooth: Option<String>) {
        self.usb_identifier = usb.filter(|s| !s.is_empty());
        self.bt_identifier = bluetooth.filter(|s| !s.is_empty());
    }

    /// Records the clock for `DeviceTimeUpdate`, which is sent only when
    /// [`SessionTunables::send_time_update`] is on (spec 02 §4.6). Pass seconds
    /// since 1970-01-01 UTC, the zone offset in minutes and the DST offset in
    /// minutes. Time that passes until the update is sent is added.
    pub fn set_device_clock(
        &mut self,
        unix_seconds: u64,
        tz_offset_minutes: i16,
        dst_offset_minutes: i8,
    ) {
        self.clock = Some((
            unix_seconds,
            tz_offset_minutes,
            dst_offset_minutes,
            self.now,
        ));
    }

    /// Enables or disables the send gate (spec 02 §4.3). On by default.
    pub fn set_send_gate(&mut self, enabled: bool) {
        self.tun.send_gate = enabled;
    }

    fn ident_timeout(&self) -> Duration {
        Duration::from_millis(self.cfg.identification_deadline_ms)
    }

    fn auth_timeout(&self) -> Duration {
        Duration::from_millis(self.cfg.authentication_deadline_ms)
    }

    /// Challenge lengths to try, for the certificate we received.
    fn ladder(&self) -> Vec<usize> {
        challenge_ladder(self.cert_len, &self.tun.challenge_ladder_rsa)
    }

    /// Moves link events into the session's state and reacts to them.
    fn pump(&mut self) {
        while let Some(event) = self.link.poll_event() {
            match event {
                LinkEvent::Up {
                    peer_max_payload, ..
                } => self.on_up(peer_max_payload),
                LinkEvent::Restarted => self.on_restarted(),
                LinkEvent::Data {
                    session_type: SessionType::Control,
                    payload,
                } => self.on_control_payload(&payload),
                LinkEvent::Data {
                    session_type,
                    payload,
                } => self.on_other_session(session_type, &payload),
                LinkEvent::Down(reason) => {
                    self.phase = Iap2State::Down;
                    self.clear_deadlines();
                    self.events.push_back(Iap2Event::Down(reason));
                    return;
                }
            }
        }
    }

    /// Our IdentificationRejected is out and the car has not identified itself
    /// in a way we accepted since.
    pub(crate) fn rejection_is_open(&self) -> bool {
        self.rejections > 0 && !self.ident_accepted
    }

    fn clear_deadlines(&mut self) {
        self.ident_deadline = None;
        self.auth_deadline = None;
        self.challenge_deadline = None;
    }

    /// Runs the session's own timers at `now`. Returns the reason to go down,
    /// if one fired. A timer that fires outside the phase it belongs to is
    /// cleared, never allowed to keep the deadline in the past.
    fn run_timers(&mut self, now: Instant) -> Option<LinkDownReason> {
        if !self.opened
            && let Some(started) = self.started
            && now >= started + Duration::from_millis(self.cfg.link_open_deadline_ms)
        {
            return Some(LinkDownReason::LinkOpenDeadline);
        }
        if let Some(deadline) = self.ident_deadline
            && now >= deadline
        {
            if self.phase == Iap2State::Identifying {
                if self.rejections > 0 {
                    warn!(
                        "iap2: the car did not honour IdentificationRejected; \
                         the next attempt should use the modern start strategy"
                    );
                    return Some(LinkDownReason::RejectionNotHonoured);
                }
                warn!("iap2: identification timed out");
                return Some(LinkDownReason::IdentificationTimeout);
            }
            self.ident_deadline = None;
        }
        if let Some(deadline) = self.auth_deadline
            && now >= deadline
        {
            if self.phase == Iap2State::Authenticating {
                warn!("iap2: authentication timed out");
                return Some(LinkDownReason::AuthenticationTimeout);
            }
            self.auth_deadline = None;
        }
        if let Some(deadline) = self.challenge_deadline
            && now >= deadline
        {
            if self.phase == Iap2State::Authenticating {
                self.challenge_attempt += 1;
                let ladder = self.ladder();
                if self.challenge_attempt >= ladder.len() {
                    warn!("iap2: no authentication response to any challenge length");
                    return Some(LinkDownReason::AuthenticationTimeout);
                }
                self.send_challenge();
            } else {
                self.challenge_deadline = None;
                debug!("iap2: challenge deadline passed outside authentication; cleared");
            }
        }
        None
    }

    fn down(&mut self, reason: LinkDownReason) {
        self.link.close(reason);
    }

    fn send_or_warn(&mut self, msg: Message, what: &'static str) {
        if let Err(e) = self.send_raw(msg) {
            warn!(error = %e, what, "iap2: message not sent");
        }
    }

    fn on_up(&mut self, peer_max_payload: usize) {
        self.opened = true;
        info!(max_payload = peer_max_payload, "iap2: link up");
        self.events.push_back(Iap2Event::LinkUp {
            max_payload: peer_max_payload,
        });
        if self.tun.auth_first {
            self.phase = Iap2State::Authenticating;
            self.auth_deadline = Some(self.now + self.auth_timeout());
            info!("iap2: authentication before identification (configured)");
            self.send_or_warn(build::request_certificate(), "certificate request");
        } else {
            info!("iap2: identifying");
            self.request_identification();
        }
    }

    /// Sends StartIdentification (0x1D00) and arms the identification deadline.
    fn request_identification(&mut self) {
        self.ident_requested = true;
        self.phase = Iap2State::Identifying;
        self.ident_deadline = Some(self.now + self.ident_timeout());
        self.send_or_warn(build::start_identification(), "StartIdentification");
    }

    fn on_restarted(&mut self) {
        info!("iap2: car restarted the link; bring-up starts again");
        self.assembler = ControlAssembler::new();
        self.accepts.clear();
        self.ident = None;
        // A car that restarts in answer to our rejection must not get it again.
        if self.ready {
            self.rejections = 0;
        }
        self.cert_len = 0;
        self.challenge_attempt = 0;
        self.clear_deadlines();
        self.ident_requested = false;
        self.ident_accepted = false;
        self.auth_done = false;
        self.ready = false;
        self.now_playing_on = false;
        self.np_pending = false;
        self.np_last = None;
        self.call_fields = None;
        self.comms_fields = None;
        if let Some(guidance) = self.guidance.as_mut() {
            guidance.link_restarted();
        }
        self.availability_sent = false;
        self.power_sent.clear();
        self.carplay_hint = None;
        self.gated_seen.clear();
        self.opened = false;
        self.started = Some(self.now);
        self.phase = Iap2State::Detecting;
        self.events.push_back(Iap2Event::LinkRestarted);
    }

    fn on_control_payload(&mut self, payload: &[u8]) {
        let mut messages = Vec::new();
        let discarded_before = self.assembler.discarded();
        self.assembler.push(payload, &mut messages);
        let discarded = self.assembler.discarded() - discarded_before;
        if discarded > 0 {
            // Spec 02 §3.3: discard and log what did not start a message.
            let shown = &payload[..payload.len().min(DISCARD_DUMP)];
            warn!(
                discarded,
                payload_len = payload.len(),
                first = %hex_dump(shown),
                "iap2: control session bytes discarded, not a control message"
            );
        }
        for msg in messages {
            self.dispatch(msg);
            if self.phase == Iap2State::Down {
                return;
            }
        }
    }

    /// First payload of each non-control session, once, for first-contact.
    fn on_other_session(&mut self, session_type: SessionType, payload: &[u8]) {
        if !self.payloads_logged.contains(&session_type) {
            self.payloads_logged.push(session_type);
            let shown = &payload[..payload.len().min(FIRST_PAYLOAD_DUMP)];
            info!(
                ?session_type,
                len = payload.len(),
                first = %hex_dump(shown),
                "iap2: first payload of a non-control session (first-contact record)"
            );
        }
        debug!(
            ?session_type,
            "iap2: session type not implemented, payload ignored"
        );
    }

    fn dispatch(&mut self, msg: Message) {
        if self.cfg.trace_messages {
            // Location and vehicle status arrive all the time: one line each
            // per session is enough at the default log level.
            let periodic = matches!(msg.id, id::LOCATION_INFORMATION | id::VEHICLE_STATUS_UPDATE);
            if periodic && !self.periodic_seen.insert(msg.id) {
                trace!(
                    id = format_args!("{:#06x}", msg.id),
                    name = csm::name(msg.id),
                    params = %param_summary(&msg),
                    "iap2 <- car"
                );
            } else {
                info!(
                    id = format_args!("{:#06x}", msg.id),
                    name = csm::name(msg.id),
                    params = %param_summary(&msg),
                    periodic,
                    "iap2 <- car"
                );
            }
        }
        match msg.id {
            id::IDENTIFICATION_INFORMATION => self.on_identification(&msg),
            id::CANCEL_IDENTIFICATION | id::IDENTIFICATION_UPDATE => {
                debug!(id = msg.id, "iap2: identification housekeeping ignored");
            }
            id::AUTHENTICATION_CERTIFICATE => self.on_certificate(&msg),
            id::AUTHENTICATION_RESPONSE => self.on_auth_response(&msg),
            id::AUTHENTICATION_SERIAL_NUMBER => {
                debug!("iap2: accessory authentication serial ignored")
            }
            0xAA10 | 0xAA12 | 0xAA14 | 0xAA15 => {
                warn!(
                    id = format_args!("{:#06x}", msg.id),
                    "iap2: car requests DEVICE authentication, which a phone-role box cannot satisfy"
                );
                self.unhandled(msg);
            }
            id::START_NOW_PLAYING_UPDATES => self.on_start_now_playing(&msg),
            id::STOP_NOW_PLAYING_UPDATES => self.now_playing_on = false,
            id::START_BLUETOOTH_CONNECTION_UPDATES => self.on_start_bluetooth(&msg),
            id::STOP_BLUETOOTH_CONNECTION_UPDATES | id::BLUETOOTH_COMPONENT_INFORMATION => {}
            id::START_POWER_UPDATES => self.on_start_power(&msg),
            id::STOP_POWER_UPDATES => {
                debug!("iap2: car stopped power updates");
                self.power_sent.clear();
            }
            id::POWER_SOURCE_UPDATE => self.on_power_source(&msg),
            id::START_CALL_STATE_UPDATES => self.on_start_call_state(&msg),
            id::STOP_CALL_STATE_UPDATES => self.call_fields = None,
            id::START_COMMUNICATIONS_UPDATES => self.on_start_communications(&msg),
            id::STOP_COMMUNICATIONS_UPDATES => self.comms_fields = None,
            id::START_LIST_UPDATES => {
                let m = Message::new(id::LIST_UPDATE).bool(0, true).u16(2, 0);
                self.queue(m);
            }
            id::STOP_LIST_UPDATES => {}
            id::START_MEDIA_LIBRARY_INFORMATION => match self.media_library_information() {
                Ok(m) => self.queue(m),
                Err(e) => warn!(error = %e, "iap2: media library answer not built"),
            },
            id::STOP_MEDIA_LIBRARY_INFORMATION | id::STOP_MEDIA_LIBRARY_UPDATES => {}
            id::START_MEDIA_LIBRARY_UPDATES => {
                let library = msg.text_value(0).unwrap_or_default();
                let m = Message::new(id::MEDIA_LIBRARY_UPDATE)
                    .text(0, &library)
                    .text(1, "1");
                self.queue(m);
            }
            id::LOCATION_INFORMATION => self.on_location(&msg),
            id::STOP_LOCATION_INFORMATION => debug!("iap2: car stopped location information"),
            id::VEHICLE_STATUS_UPDATE => {
                let status = features::parse_vehicle_status(&msg);
                self.events.push_back(Iap2Event::VehicleStatus(status));
            }
            id::CARPLAY_START_SESSION => self.on_carplay_start(&msg),
            id::START_USB_DEVICE_MODE_AUDIO => {
                let m = Message::new(id::USB_DEVICE_MODE_AUDIO_INFORMATION)
                    .u8(0, 8)
                    .u32(1, 0)
                    .u32(2, 0);
                self.queue(m);
            }
            id::REQUEST_WIFI_INFORMATION => {
                let m = Message::new(id::WIFI_INFORMATION).u8(0, 2);
                self.queue(m);
            }
            id::START_ROUTE_GUIDANCE_UPDATES | id::STOP_ROUTE_GUIDANCE_UPDATES
                if self.guidance.is_some() =>
            {
                self.on_guidance_request(&msg);
            }
            id::START_ROUTE_GUIDANCE_UPDATES => {
                debug!("iap2: route guidance requested; switched off");
                self.unhandled(msg);
            }
            // Actions the car asks of the phone: the daemon gets every one.
            id::INITIATE_CALL..=id::SEND_DTMF => {
                let event = features::parse_call_control(&msg).map(Iap2Event::CallControl);
                self.action(msg, event);
            }
            id::SET_NOW_PLAYING_INFORMATION => {
                let event = features::parse_seek(&msg).map(Iap2Event::Seek);
                self.action(msg, event);
            }
            id::START_HID | id::ACCESSORY_HID_REPORT | id::STOP_HID => {
                if msg.id == id::START_HID
                    && let Some(descriptor) = msg.param(4)
                {
                    info!(
                        descriptor = %hex_dump(&descriptor.data),
                        "iap2: HID descriptor from the car (first-contact record)"
                    );
                }
                let event = features::parse_hid(&msg).map(Iap2Event::Hid);
                self.action(msg, event);
            }
            0x0D00
            | 0x10DA
            | 0x4C06..=0x4C09
            | id::STOP_ROUTE_GUIDANCE_UPDATES
            | 0xAD00
            | 0xAD02
            | 0xAE05
            | 0xAE06
            | 0xEA00
            | 0xEA02 => {
                debug!(
                    id = format_args!("{:#06x}", msg.id),
                    name = csm::name(msg.id),
                    "iap2: message acknowledged without answer"
                );
            }
            _ => self.unhandled(msg),
        }
    }

    /// Reports an action of the car. One that could not be decoded is reported
    /// raw, as `Unhandled`.
    fn action(&mut self, msg: Message, event: Option<Iap2Event>) {
        match event {
            Some(event) => self.events.push_back(event),
            None => {
                warn!(
                    id = format_args!("{:#06x}", msg.id),
                    name = csm::name(msg.id),
                    params = %param_summary(&msg),
                    "iap2: action from the car not understood"
                );
                self.unhandled(msg);
            }
        }
    }

    /// Reports a message nothing handles, once per id.
    fn unhandled(&mut self, msg: Message) {
        if self.unhandled_seen.insert(msg.id) {
            info!(
                id = format_args!("{:#06x}", msg.id),
                name = csm::name(msg.id),
                len = msg.raw.len(),
                "iap2: unhandled message (logged once)"
            );
            self.events.push_back(Iap2Event::Unhandled {
                id: msg.id,
                payload: msg.raw,
            });
        }
    }

    fn on_identification(&mut self, msg: &Message) {
        let ident = CarIdentification::parse(msg);
        info!(
            name = ?ident.name,
            model = ?ident.model,
            manufacturer = ?ident.manufacturer,
            firmware = ?ident.firmware,
            hardware = ?ident.hardware,
            language = ?ident.language,
            raw_len = ident.raw.len(),
            raw = %hex_dump(&ident.raw),
            "iap2: IdentificationInformation (first-contact record)"
        );
        self.accepts = ident.messages_received_by_accessory.clone();
        if self.ident_accepted {
            // A repeat after acceptance (spec 02 §4.1): answer it, change nothing else.
            info!("iap2: repeated IdentificationInformation answered; bring-up unchanged");
            self.ident = Some(ident);
            self.send_or_warn(build::identification_accepted(), "IdentificationAccepted");
            return;
        }
        let listed = ident.car_sends(id::CARPLAY_START_SESSION);
        let accepts_4300 = ident
            .messages_received_by_accessory
            .contains(&id::CARPLAY_AVAILABILITY);
        let chosen = if listed {
            match self.cfg.start_strategy {
                Iap2StartStrategy::RejectStartSession if self.rejections == 0 => {
                    self.rejections += 1;
                    let rejected: &[u16] = if accepts_4300 {
                        &[id::CARPLAY_AVAILABILITY]
                    } else {
                        &[]
                    };
                    info!("iap2: rejecting CarPlayStartSession (0x4301) to use the legacy start");
                    let reject =
                        build::identification_rejected(&[id::CARPLAY_START_SESSION], rejected);
                    self.send_or_warn(reject, "IdentificationRejected");
                    self.ident = Some(ident);
                    // The revised identification gets a full window (spec 02 §5.3).
                    self.ident_deadline = Some(self.now + self.ident_timeout());
                    return;
                }
                Iap2StartStrategy::RejectStartSession => {
                    warn!("iap2: car still lists 0x4301 after rejection; accepting, modern start");
                    Iap2StartStrategy::Modern
                }
                Iap2StartStrategy::Modern => Iap2StartStrategy::Modern,
            }
        } else {
            Iap2StartStrategy::RejectStartSession
        };
        self.strategy = chosen;
        if let Some(guidance) = self.guidance.as_mut() {
            guidance.set_displays(msg);
        }
        info!(strategy = ?chosen, "iap2: identification accepted");
        self.events
            .push_back(Iap2Event::Identified(Box::new(ident.clone())));
        self.ident = Some(ident);
        self.ident_deadline = None;
        self.ident_accepted = true;
        self.send_or_warn(build::identification_accepted(), "IdentificationAccepted");
        if self.auth_done {
            info!("iap2: already authenticated; no second certificate request");
            self.finish_bring_up();
            return;
        }
        self.phase = Iap2State::Authenticating;
        self.auth_deadline = Some(self.now + self.auth_timeout());
        self.send_or_warn(build::request_certificate(), "certificate request");
    }

    fn on_certificate(&mut self, msg: &Message) {
        let Some(cert) = msg
            .param(0)
            .filter(|p| !p.data.is_empty())
            .map(|p| p.data.clone())
        else {
            warn!("iap2: AuthenticationCertificate without certificate");
            self.down(LinkDownReason::AuthenticationFailed);
            return;
        };
        let digest = Sha256::digest(&cert);
        info!(
            cert_len = cert.len(),
            sha256 = %hex_dump(digest.as_slice()),
            "iap2: accessory certificate received (not verified)"
        );
        self.cert_len = cert.len();
        self.challenge_attempt = 0;
        self.send_challenge();
    }

    fn send_challenge(&mut self) {
        let ladder = self.ladder();
        let len = ladder
            .get(self.challenge_attempt)
            .or_else(|| ladder.last())
            .copied()
            .unwrap_or(DEFAULT_RSA_LADDER[0]);
        let mut challenge = vec![0u8; len];
        self.rng.fill(&mut challenge);
        info!(
            len,
            attempt = self.challenge_attempt,
            "iap2: challenge sent"
        );
        self.send_or_warn(build::request_challenge(&challenge), "challenge");
        self.challenge_deadline = Some(self.now + CHALLENGE_TIMEOUT);
    }

    fn on_auth_response(&mut self, msg: &Message) {
        let signature_len = msg.param(0).map_or(0, |p| p.data.len());
        if signature_len == 0 {
            warn!("iap2: AuthenticationResponse without signature");
            self.down(LinkDownReason::AuthenticationFailed);
            return;
        }
        // Accepted whenever a challenge is outstanding, in any phase (spec 02 §4.1).
        if self.challenge_deadline.is_none() {
            if self.auth_done {
                // A repeat after success is answered again, nothing else changes.
                info!("iap2: repeated authentication response answered again");
                self.send_or_warn(
                    build::authentication_succeeded(),
                    "AuthenticationSucceeded (repeat)",
                );
                return;
            }
            debug!("iap2: authentication response without an outstanding challenge ignored");
            return;
        }
        info!(
            signature_len,
            "iap2: authentication response (accepted without verification)"
        );
        self.challenge_deadline = None;
        self.auth_deadline = None;
        self.auth_done = true;
        self.send_or_warn(build::authentication_succeeded(), "AuthenticationSucceeded");
        if self.ready {
            return;
        }
        if self.tun.auth_first && !self.ident_requested {
            self.request_identification();
            return;
        }
        if self.ident_accepted {
            self.finish_bring_up();
        } else {
            info!("iap2: authenticated before identification; the burst waits for 0x1D02");
        }
    }

    /// Enters Ready: the post-authentication burst, then the Ready event.
    fn finish_bring_up(&mut self) {
        self.burst();
        self.ready = true;
        self.phase = Iap2State::Ready;
        info!(strategy = ?self.strategy, "iap2: ready");
        self.events.push_back(Iap2Event::Ready {
            used_strategy: self.strategy,
        });
    }

    /// Post-authentication burst, each message only if the car accepts it
    /// (spec 02 §4.6).
    fn burst(&mut self) {
        let uuid = self.device_uuid.clone();
        self.queue(features::device_uuid_message(&uuid));
        let language = self
            .ident
            .as_ref()
            .and_then(|i| i.language.clone())
            .unwrap_or_else(|| "en".to_string());
        self.queue(Message::new(id::DEVICE_LANGUAGE_UPDATE).text(0, &language));
        let name = self.cfg.device_name.clone();
        self.queue(Message::new(id::DEVICE_INFORMATION_UPDATE).text(0, &name));
        if self.usb_identifier.is_some() || self.bt_identifier.is_some() {
            let mut m = Message::new(id::DEVICE_TRANSPORT_IDENTIFIER);
            if let Some(bt) = self.bt_identifier.clone() {
                m = m.text(0, &bt);
            }
            if let Some(usb) = self.usb_identifier.clone() {
                m = m.text(1, &usb);
            }
            self.queue(m);
        }
        if self.tun.send_time_update
            && let Some((unix, tz, dst, at)) = self.clock
        {
            let elapsed = self.now.saturating_duration_since(at).as_secs();
            let m = Message::new(id::DEVICE_TIME_UPDATE)
                .u64(0, unix.saturating_add(elapsed))
                .with(1, tz.to_be_bytes())
                .with(2, dst.to_be_bytes());
            self.queue(m);
        }
        // Wired CarPlay: sent when asked for, or on Modern when nothing was asked.
        let wants_availability = self.availability_wanted == Some(true)
            || (self.availability_wanted.is_none() && self.strategy == Iap2StartStrategy::Modern);
        if !self.availability_sent
            && wants_availability
            && let Err(e) = self.announce_availability(true)
        {
            info!(error = %e, "iap2: CarPlayAvailability not sent");
        }
        self.request_location();
        self.request_vehicle_status();
    }

    fn request_location(&mut self) {
        if !self.cfg.request_location {
            return;
        }
        let Some(ident) = self.ident.as_ref() else {
            return;
        };
        if !ident.has_location_component {
            return;
        }
        let declared = ident.location_sentences.clone();
        let wanted: Vec<String> = self
            .cfg
            .location_sentences
            .iter()
            .filter(|s| declared.is_empty() || declared.contains(s))
            .cloned()
            .collect();
        let names: Vec<&str> = wanted.iter().map(String::as_str).collect();
        if let Some(m) = features::start_location(&names) {
            info!(sentences = ?wanted, "iap2: requesting NMEA location");
            self.queue(m);
        }
    }

    /// Asks for the vehicle status fields the car declared in component 21
    /// (ids 3..=6 and 9..=20 carry an 0xA100 flag; ids 7, 8, 21 and 30 do
    /// not). When the car declares none, the Jaguar's four fields are requested.
    fn request_vehicle_status(&mut self) {
        let Some(ident) = self.ident.as_ref() else {
            return;
        };
        let wanted = self.cfg.request_vehicle_status
            && ident.has_vehicle_status_component
            && ident.car_sends(id::VEHICLE_STATUS_UPDATE);
        if !wanted {
            return;
        }
        let declared: Vec<u16> = ident
            .vehicle_status_fields
            .iter()
            .copied()
            .filter(|f| matches!(f, 3..=6 | 9..=20))
            .collect();
        let fields = if declared.is_empty() {
            features::VEHICLE_STATUS_FIELDS.to_vec()
        } else {
            declared
        };
        info!(fields = ?fields, "iap2: requesting vehicle status fields");
        let mut m = Message::new(id::START_VEHICLE_STATUS_UPDATES);
        for field in fields {
            m = m.flag(field);
        }
        self.queue(m);
    }

    /// `CarPlayAvailability` (0x4300) group: available flag, then the USB identifier.
    fn carplay_availability(&self, wired: bool) -> Result<Message, Iap2Error> {
        let mut members = vec![Param::raw(0, &[u8::from(wired)])];
        if let Some(usb) = &self.usb_identifier {
            members.push(Param::text(1, usb));
        }
        Message::new(id::CARPLAY_AVAILABILITY).group(0, &members)
    }

    /// Sends CarPlayAvailability once. Refused with `Gated(0x4300)` when the
    /// car does not list it.
    fn announce_availability(&mut self, wired: bool) -> Result<(), Iap2Error> {
        if self.availability_sent {
            return Ok(());
        }
        let msg = self.carplay_availability(wired)?;
        self.send_gated(msg)?;
        self.availability_sent = true;
        Ok(())
    }

    fn on_start_now_playing(&mut self, msg: &Message) {
        self.now_playing_on = true;
        self.np_media_fields = group_ids(msg, 0);
        self.np_playback_fields = group_ids(msg, 1);
        debug!(
            media = ?self.np_media_fields,
            playback = ?self.np_playback_fields,
            "iap2: now playing fields requested"
        );
        match features::now_playing_reset() {
            Ok(m) => self.queue(m),
            Err(e) => warn!(error = %e, "iap2: now playing reset not built"),
        }
        if self.np.is_some() {
            self.np_pending = true;
            self.try_send_now_playing();
        }
    }

    fn try_send_now_playing(&mut self) {
        if !self.now_playing_on || !self.np_pending {
            return;
        }
        if self
            .np_last
            .is_some_and(|last| self.now < last + NOW_PLAYING_INTERVAL)
        {
            return;
        }
        let Some(np) = self.np.as_ref() else {
            return;
        };
        match features::now_playing_message(np, &self.np_media_fields, &self.np_playback_fields) {
            // The car asked for none of the fields we have.
            Ok(m) if m.params.is_empty() => self.np_pending = false,
            Ok(m) => {
                self.np_pending = false;
                self.np_last = Some(self.now);
                self.queue(m);
            }
            Err(e) => {
                self.np_pending = false;
                warn!(error = %e, "iap2: now playing update not built");
            }
        }
    }

    /// The car starts (0x5200) or stops (0x5203) asking for turns.
    fn on_guidance_request(&mut self, msg: &Message) {
        let Some(guidance) = self.guidance.as_mut() else {
            return;
        };
        let before = guidance.wanted();
        if msg.id == id::START_ROUTE_GUIDANCE_UPDATES {
            guidance.start(msg);
        } else {
            guidance.stop(msg);
        }
        let wanted = guidance.wanted();
        if wanted != before {
            info!(wanted, "iap2: turns for the car's own displays");
            self.events.push_back(Iap2Event::RouteGuidance { wanted });
        }
        self.send_guidance();
    }

    /// Sends what the car's displays do not know yet. A turn list never goes
    /// out without the turns it names: the first refusal ends the round.
    fn send_guidance(&mut self) {
        let Some(guidance) = self.guidance.as_mut() else {
            return;
        };
        for msg in guidance.due(self.now) {
            let Err(e) = self.send_gated(msg) else {
                continue;
            };
            warn!(error = %e, "iap2: turns not sent");
            if let Some(guidance) = self.guidance.as_mut() {
                match e {
                    Iap2Error::Gated(_) => guidance.give_up(),
                    _ => guidance.retry(self.now),
                }
            }
            return;
        }
    }

    /// Tells the car what changed since the last list. A call keeps its UUID from
    /// its first to its last update, and one that ended is told once more as
    /// Disconnected with its number and name, so the car can match it (spec 02 §6.4).
    fn update_calls(&mut self, calls: Vec<CallStateUpdate>) {
        let mut before = std::mem::take(&mut self.calls);
        let calls_before = before.len();
        // A call that kept its number goes first: two calls may trade places.
        let mut known: Vec<Option<(CallStateUpdate, String)>> = calls
            .iter()
            .map(|call| {
                let at = before
                    .iter()
                    .position(|(old, _)| old.number.is_some() && old.number == call.number)?;
                Some(before.remove(at))
            })
            .collect();
        // The number of a call may arrive after its first update.
        for (call, known) in calls.iter().zip(&mut known) {
            if known.is_none() {
                *known = before
                    .iter()
                    .position(|(old, _)| old.number.is_none() || call.number.is_none())
                    .map(|at| before.remove(at));
            }
        }
        let mut messages = Vec::new();
        let fields = self.call_fields.clone();
        let mut tell = |call: &CallStateUpdate, uuid: &str| {
            if let Some(fields) = &fields {
                messages.push(features::call_state_message(Some((call, uuid)), fields));
            }
        };
        for (mut ended, uuid) in before {
            ended.status = carlink_core::CallStatus::Idle;
            tell(&ended, &uuid);
        }
        for (call, known) in calls.into_iter().zip(known) {
            let (old, uuid) = match known {
                Some((old, uuid)) => (Some(old), uuid),
                None => (None, random_uuid(&mut self.rng)),
            };
            if old.as_ref() != Some(&call) {
                tell(&call, &uuid);
            }
            self.calls.push((call, uuid));
        }
        for message in messages {
            self.queue(message);
        }
        let calls = self.call_count();
        if self.calls.len() != calls_before
            && self.comms_fields.as_ref().is_some_and(|f| f.contains(&10))
        {
            let only_count = BTreeSet::from([10]);
            self.queue(features::communications_message(&only_count, calls));
        }
    }

    /// Current calls, for CommunicationsUpdate field 10.
    fn call_count(&self) -> u8 {
        u8::try_from(self.calls.len()).unwrap_or(u8::MAX)
    }

    fn on_start_call_state(&mut self, msg: &Message) {
        let fields: BTreeSet<u16> = msg.params.iter().map(|p| p.id).collect();
        let mut messages: Vec<Message> = self
            .calls
            .iter()
            .map(|(call, uuid)| features::call_state_message(Some((call, uuid)), &fields))
            .collect();
        if messages.is_empty() {
            messages.push(features::call_state_message(None, &fields));
        }
        self.call_fields = Some(fields);
        for message in messages {
            self.queue(message);
        }
    }

    fn on_start_communications(&mut self, msg: &Message) {
        let fields: BTreeSet<u16> = msg.params.iter().map(|p| p.id).collect();
        let m = features::communications_message(&fields, self.call_count());
        self.comms_fields = Some(fields);
        self.queue(m);
    }

    fn on_start_bluetooth(&mut self, msg: &Message) {
        for p in msg.params_with(0) {
            let Some(component) = p.as_u16() else {
                debug!(
                    len = p.data.len(),
                    "iap2: StartBluetoothConnectionUpdates with a malformed component id skipped"
                );
                continue;
            };
            let m = Message::new(id::BLUETOOTH_CONNECTION_UPDATE)
                .u16(0, component)
                .flag(1);
            self.queue(m);
        }
    }

    fn on_start_power(&mut self, msg: &Message) {
        for field in features::POWER_FIELDS {
            if msg.has(field) {
                self.send_power_field(field);
            }
        }
    }

    /// Sends one power field unless it was already answered: the full series
    /// and the requested fields never go out twice (spec 02 §4.7).
    fn send_power_field(&mut self, field: u16) {
        if self.power_sent.contains(&field) {
            return;
        }
        let max = self.cfg.power_max_current_ma;
        let battery = self.cfg.fake_battery_percent;
        if let Some(m) = features::power_update(field, max, battery) {
            self.queue(m);
            self.power_sent.insert(field);
        }
    }

    fn on_power_source(&mut self, msg: &Message) {
        if let Some(max_current_ma) = msg.u16_value(0) {
            self.events
                .push_back(Iap2Event::PowerOffered { max_current_ma });
        }
        // The series goes out on 0xAE03 only when no PowerUpdate was sent yet
        // (spec 02 §4.7, §6.1); otherwise the car has what it asked for.
        if !self.power_sent.is_empty() {
            return;
        }
        for field in features::POWER_FIELDS {
            self.send_power_field(field);
        }
    }

    fn media_library_information(&self) -> Result<Message, Iap2Error> {
        Message::new(id::MEDIA_LIBRARY_INFORMATION).group(
            0,
            &[
                Param::text(0, "iPhone"),
                Param::text(1, "1"),
                Param::raw(2, &[0]),
            ],
        )
    }

    fn on_location(&mut self, msg: &Message) {
        for p in msg.params_with(0) {
            let text = p.as_text();
            for line in text.lines() {
                let sentence = line.trim();
                if sentence.is_empty() {
                    continue;
                }
                if features::nmea_checksum_ok(sentence) {
                    self.events.push_back(Iap2Event::Nmea(sentence.to_string()));
                } else {
                    debug!(sentence, "iap2: NMEA sentence with bad checksum dropped");
                }
            }
        }
    }

    fn on_carplay_start(&mut self, msg: &Message) {
        if msg.bool_value(8) == Some(true) {
            warn!("iap2: car asks for mutual authentication on CarPlayStartSession; not honoured");
        }
        let hint = features::parse_carplay_start(msg);
        if self.carplay_hint.as_ref() == Some(&hint) {
            return;
        }
        info!(
            addresses = ?hint.addresses,
            port = ?hint.port,
            "iap2: CarPlayStartSession"
        );
        self.carplay_hint = Some(hint.clone());
        self.events.push_back(Iap2Event::CarPlayStart(hint));
    }

    /// Sends a control message if the car accepts it (the send gate).
    fn queue(&mut self, msg: Message) {
        let message_id = msg.id;
        match self.send_gated(msg) {
            Ok(()) => {}
            Err(Iap2Error::Gated(_)) => {
                if self.gated_seen.insert(message_id) {
                    info!(
                        id = format_args!("{message_id:#06x}"),
                        name = csm::name(message_id),
                        "iap2: not sent, the car does not list it as accepted"
                    );
                }
            }
            Err(e) => warn!(error = %e, id = message_id, "iap2: message not sent"),
        }
    }

    fn send_gated(&mut self, msg: Message) -> Result<(), Iap2Error> {
        let exempt = matches!(msg.id >> 8, 0x1D | 0xAA);
        if self.tun.send_gate
            && !exempt
            && !self.accepts.is_empty()
            && !self.accepts.contains(&msg.id)
        {
            return Err(Iap2Error::Gated(msg.id));
        }
        self.send_raw(msg)
    }

    fn send_raw(&mut self, msg: Message) -> Result<(), Iap2Error> {
        let bytes = msg.encode()?;
        if self.cfg.trace_messages {
            debug!(
                id = format_args!("{:#06x}", msg.id),
                name = csm::name(msg.id),
                params = %param_summary(&msg),
                "iap2 -> car"
            );
        }
        self.link.send(SessionType::Control, bytes)
    }
}

/// `id:size` for every parameter, for the one-line-per-message log.
fn param_summary(msg: &Message) -> String {
    msg.params
        .iter()
        .map(|p| format!("{}:{}", p.id, p.data.len()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Iap2State;
    use crate::csm::ControlAssembler;
    use crate::packet::{Frame, FrameReader};
    use crate::testing::{FakeCar, FakeCarOptions, bring_up, pump};
    use carlink_core::{CallStatus, CarCallCommand, CarHidMessage, SeekTo};

    fn cfg(strategy: Iap2StartStrategy) -> Iap2Config {
        Iap2Config {
            start_strategy: strategy,
            ..Iap2Config::default()
        }
    }

    /// The car connects and the link comes up, but the car does not answer
    /// StartIdentification.
    fn open_silent(session: &mut Iap2Session, car: &mut FakeCar, now: Instant) {
        car.silent_identification = true;
        session.start(now);
        let first = car.connect();
        pump(session, car, now, first);
    }

    /// The car sends `msg`; the exchange runs until neither side has more.
    fn car_says(
        session: &mut Iap2Session,
        car: &mut FakeCar,
        now: Instant,
        msg: &Message,
    ) -> Vec<Iap2Event> {
        car.send(msg);
        let initial = car.handle_bytes(&[]);
        pump(session, car, now, initial)
    }

    /// Delivers `msg` from the car without answering anything: the phone's
    /// replies stay in its outbox for [`phone_messages`].
    fn car_sends_unanswered(
        session: &mut Iap2Session,
        car: &mut FakeCar,
        now: Instant,
        msg: &Message,
    ) {
        car.send(msg);
        for block in car.handle_bytes(&[]) {
            session.handle_bytes(&block, now);
        }
    }

    /// Control messages the phone has queued, decoded from its link packets.
    fn phone_messages(session: &mut Iap2Session) -> Vec<Message> {
        let mut reader = FrameReader::new();
        let mut assembler = ControlAssembler::new();
        let mut out = Vec::new();
        while let Some(block) = session.poll_transmit() {
            reader.push(&block);
            while let Some(frame) = reader.next_frame() {
                if let Frame::Packet { header, payload } = frame
                    && header.session != 0
                    && !payload.is_empty()
                {
                    assembler.push(&payload, &mut out);
                }
            }
        }
        out
    }

    fn count_received(car: &FakeCar, message_id: u16) -> usize {
        car.received.iter().filter(|m| m.id == message_id).count()
    }

    fn position_received(car: &FakeCar, message_id: u16) -> Option<usize> {
        car.received.iter().position(|m| m.id == message_id)
    }

    fn has_down(events: &[Iap2Event]) -> bool {
        events.iter().any(|e| matches!(e, Iap2Event::Down(_)))
    }

    #[test]
    fn challenge_ladder_follows_the_certificate_length() {
        assert_eq!(challenge_ladder(908, &DEFAULT_RSA_LADDER), vec![20, 32, 16]);
        assert_eq!(challenge_ladder(608, &DEFAULT_RSA_LADDER), vec![32, 20, 16]);
        assert_eq!(challenge_ladder(908, &[16, 20]), vec![16, 20]);
    }

    #[test]
    fn negotiating_is_reported_between_syn_and_final_ack() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        session.start(now);
        assert_eq!(session.state(), Iap2State::Detecting);
        let blocks = car.connect();
        session.handle_bytes(&blocks[0], now);
        assert_eq!(session.state(), Iap2State::Detecting);
        session.handle_bytes(&blocks[1], now);
        assert_eq!(session.state(), Iap2State::Negotiating);
    }

    #[test]
    fn repeated_identification_while_authenticating_is_only_answered() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        open_silent(&mut session, &mut car, now);
        let ident = car.identification();
        car_sends_unanswered(&mut session, &mut car, now, &ident);
        let first = phone_messages(&mut session);
        assert!(
            first
                .iter()
                .any(|m| m.id == id::REQUEST_AUTHENTICATION_CERTIFICATE)
        );
        assert_eq!(session.state(), Iap2State::Authenticating);

        car_sends_unanswered(&mut session, &mut car, now, &ident);
        let second = phone_messages(&mut session);
        let ids: Vec<u16> = second.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![id::IDENTIFICATION_ACCEPTED]);
        assert_eq!(session.state(), Iap2State::Authenticating);
    }

    #[test]
    fn repeated_identification_in_ready_keeps_the_session_up() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(session.state(), Iap2State::Ready);
        let accepted_before = count_received(&car, id::IDENTIFICATION_ACCEPTED);
        let certs_before = count_received(&car, id::REQUEST_AUTHENTICATION_CERTIFICATE);
        let ident = car.identification();
        let _ = car_says(&mut session, &mut car, now, &ident);
        assert_eq!(
            count_received(&car, id::IDENTIFICATION_ACCEPTED),
            accepted_before + 1
        );
        assert_eq!(
            count_received(&car, id::REQUEST_AUTHENTICATION_CERTIFICATE),
            certs_before
        );
        assert_eq!(session.state(), Iap2State::Ready);

        let mut t = now;
        for _ in 0..200 {
            t += Duration::from_millis(100);
            session.handle_timeout(t);
            let events = pump(&mut session, &mut car, t, Vec::new());
            assert!(
                !has_down(&events),
                "no Down after a repeated identification"
            );
            if let Some(next) = session.next_deadline() {
                assert!(next > t, "a deadline must not lie in the past");
            }
        }
        assert_eq!(session.state(), Iap2State::Ready);
    }

    #[test]
    fn repeated_challenge_in_ready_with_silent_car_never_spins() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(session.state(), Iap2State::Ready);
        // The car asks again for a certificate, then never answers the challenge.
        let cert = Message::new(id::AUTHENTICATION_CERTIFICATE).with(0, vec![0x30u8; 908]);
        car_sends_unanswered(&mut session, &mut car, now, &cert);
        let _ = phone_messages(&mut session);
        let mut t = now;
        for _ in 0..100 {
            t += Duration::from_millis(100);
            session.handle_timeout(t);
            let _ = phone_messages(&mut session);
            while let Some(event) = session.poll_event() {
                assert!(
                    !matches!(event, Iap2Event::Down(_)),
                    "silent car went down: {event:?}"
                );
            }
            if let Some(next) = session.next_deadline() {
                assert!(next > t, "a deadline must not lie in the past");
            }
        }
        assert_eq!(session.state(), Iap2State::Ready);
    }

    #[test]
    fn auth_response_before_identification_completes_after_0x1d01() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        open_silent(&mut session, &mut car, now);
        assert_eq!(session.state(), Iap2State::Identifying);
        // Certificate and challenge come first; the car answers the challenge.
        let cert = Message::new(id::AUTHENTICATION_CERTIFICATE).with(0, vec![0x30u8; 908]);
        let _ = car_says(&mut session, &mut car, now, &cert);
        assert!(
            car.authenticated,
            "the response was accepted and acknowledged"
        );
        assert_eq!(
            session.state(),
            Iap2State::Identifying,
            "identification is still pending"
        );
        let ident = car.identification();
        let events = car_says(&mut session, &mut car, now, &ident);
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(events.iter().any(|e| matches!(e, Iap2Event::Ready { .. })));
        assert_eq!(
            count_received(&car, id::REQUEST_AUTHENTICATION_CERTIFICATE),
            0,
            "no second certificate request after the early authentication"
        );
    }

    #[test]
    fn identification_timeout_keeps_the_timer_honest() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        open_silent(&mut session, &mut car, now);
        let mut t = now;
        let mut reason = None;
        for _ in 0..200 {
            t += Duration::from_millis(100);
            session.handle_timeout(t);
            let _ = phone_messages(&mut session);
            while let Some(event) = session.poll_event() {
                if let Iap2Event::Down(r) = event {
                    reason = Some(r);
                }
            }
            match session.next_deadline() {
                None => {}
                Some(next) => assert!(next > t, "a deadline must not lie in the past"),
            }
            if session.state() == Iap2State::Down {
                break;
            }
        }
        assert_eq!(reason, Some(LinkDownReason::IdentificationTimeout));
    }

    #[test]
    fn rejection_not_honoured_is_reported_with_its_own_reason() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions {
            offer_carplay_start: true,
            ignore_rejection: true,
            ..FakeCarOptions::default()
        });
        let _ = bring_up(&mut session, &mut car, now);
        assert!(count_received(&car, id::IDENTIFICATION_REJECTED) >= 1);
        assert_eq!(session.state(), Iap2State::Identifying);
        let mut t = now;
        let mut reason = None;
        for _ in 0..200 {
            t += Duration::from_millis(100);
            session.handle_timeout(t);
            for event in pump(&mut session, &mut car, t, Vec::new()) {
                if let Iap2Event::Down(r) = event {
                    reason = Some(r);
                }
            }
            if session.state() == Iap2State::Down {
                break;
            }
        }
        assert_eq!(reason, Some(LinkDownReason::RejectionNotHonoured));
    }

    #[test]
    fn auth_first_authenticates_before_identifying() {
        let now = Instant::now();
        let tunables = SessionTunables {
            auth_first: true,
            ..SessionTunables::default()
        };
        let mut session =
            Iap2Session::with_tunables(&cfg(Iap2StartStrategy::RejectStartSession), tunables);
        let mut car = FakeCar::new(FakeCarOptions::default());
        let events = bring_up(&mut session, &mut car, now);
        assert_eq!(session.state(), Iap2State::Ready);
        let cert = position_received(&car, id::REQUEST_AUTHENTICATION_CERTIFICATE)
            .expect("certificate requested");
        let succeeded = position_received(&car, id::AUTHENTICATION_SUCCEEDED)
            .expect("authentication acknowledged");
        let start =
            position_received(&car, id::START_IDENTIFICATION).expect("identification started");
        assert!(cert < succeeded && succeeded < start);
        assert_eq!(
            count_received(&car, id::REQUEST_AUTHENTICATION_CERTIFICATE),
            1
        );
        assert!(events.iter().any(|e| matches!(e, Iap2Event::Ready { .. })));
    }

    #[test]
    fn send_gate_withholds_unlisted_messages_and_can_be_turned_off() {
        let now = Instant::now();
        let listed_only = Some(vec![id::CARPLAY_AVAILABILITY]);

        let mut gated = FakeCar::new(FakeCarOptions::default());
        gated.accepted_override = listed_only.clone();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let _ = bring_up(&mut session, &mut gated, now);
        assert_eq!(session.state(), Iap2State::Ready);
        assert_eq!(count_received(&gated, id::DEVICE_LANGUAGE_UPDATE), 0);

        let mut open = FakeCar::new(FakeCarOptions::default());
        open.accepted_override = listed_only;
        let tunables = SessionTunables {
            send_gate: false,
            ..SessionTunables::default()
        };
        let mut session =
            Iap2Session::with_tunables(&cfg(Iap2StartStrategy::RejectStartSession), tunables);
        let _ = bring_up(&mut session, &mut open, now);
        assert_eq!(session.state(), Iap2State::Ready);
        assert_eq!(count_received(&open, id::DEVICE_LANGUAGE_UPDATE), 1);
    }

    #[test]
    fn configured_device_uuid_is_announced() {
        let now = Instant::now();
        let uuid = "1A2B3C4D-0000-4000-8000-00000000BEEF";
        let tunables = SessionTunables {
            device_uuid: Some(uuid.to_string()),
            ..SessionTunables::default()
        };
        let mut session =
            Iap2Session::with_tunables(&cfg(Iap2StartStrategy::RejectStartSession), tunables);
        assert_eq!(session.device_uuid(), uuid);
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let sent = car
            .received
            .iter()
            .find(|m| m.id == id::DEVICE_UUID_UPDATE)
            .and_then(|m| m.text_value(0));
        assert_eq!(sent.as_deref(), Some(uuid));
    }

    #[test]
    fn availability_requested_before_start_is_sent_with_the_burst() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        session.start(now);
        assert!(
            session
                .send(Iap2Command::CarPlayAvailability { wired: true })
                .is_ok()
        );
        let mut car = FakeCar::new(FakeCarOptions::default());
        let first = car.connect();
        let _ = pump(&mut session, &mut car, now, first);
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(car.saw_availability);
        assert_eq!(count_received(&car, id::CARPLAY_AVAILABILITY), 1);
    }

    #[test]
    fn availability_requested_while_identifying_waits_for_the_burst() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        open_silent(&mut session, &mut car, now);
        assert_eq!(session.state(), Iap2State::Identifying);
        assert!(
            session
                .send(Iap2Command::CarPlayAvailability { wired: true })
                .is_ok()
        );
        assert!(!car.saw_availability);
        let ident = car.identification();
        let _ = car_says(&mut session, &mut car, now, &ident);
        assert_eq!(session.state(), Iap2State::Ready);
        assert_eq!(count_received(&car, id::CARPLAY_AVAILABILITY), 1);
    }

    #[test]
    fn availability_in_ready_is_sent_now_once_and_refused_when_unlisted() {
        let now = Instant::now();
        let mut car = FakeCar::new(FakeCarOptions::default());
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let _ = bring_up(&mut session, &mut car, now);
        assert!(
            session
                .send(Iap2Command::CarPlayAvailability { wired: true })
                .is_ok()
        );
        let _ = pump(&mut session, &mut car, now, Vec::new());
        assert_eq!(count_received(&car, id::CARPLAY_AVAILABILITY), 1);
        assert!(
            session
                .send(Iap2Command::CarPlayAvailability { wired: true })
                .is_ok()
        );
        let _ = pump(&mut session, &mut car, now, Vec::new());
        assert_eq!(count_received(&car, id::CARPLAY_AVAILABILITY), 1);

        let mut unlisted = FakeCar::new(FakeCarOptions::default());
        unlisted.accepted_override = Some(vec![id::DEVICE_UUID_UPDATE]);
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let _ = bring_up(&mut session, &mut unlisted, now);
        assert_eq!(
            session.send(Iap2Command::CarPlayAvailability { wired: true }),
            Err(Iap2Error::Gated(id::CARPLAY_AVAILABILITY))
        );
    }

    #[test]
    fn unwired_availability_after_ready_says_unavailable() {
        let now = Instant::now();
        let mut car = FakeCar::new(FakeCarOptions::default());
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let _ = bring_up(&mut session, &mut car, now);
        assert!(
            session
                .send(Iap2Command::CarPlayAvailability { wired: false })
                .is_ok()
        );
        let _ = pump(&mut session, &mut car, now, Vec::new());
        let message = car
            .received
            .iter()
            .rev()
            .find(|m| m.id == id::CARPLAY_AVAILABILITY)
            .expect("availability sent");
        let group = message.group_value(0).expect("group 0");
        assert_eq!(group[0].data.as_ref(), &[0u8][..]);
    }

    #[test]
    fn restart_resets_the_reassembler_and_completes_bring_up() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(session.state(), Iap2State::Ready);
        // Half of a control message is pending when the car restarts the link.
        car.send_partial(&Message::new(id::START_NOW_PLAYING_UPDATES), 3);
        for block in car.handle_bytes(&[]) {
            session.handle_bytes(&block, now);
        }
        assert_eq!(session.assembler.pending(), 3);

        let mut new_car = FakeCar::new(FakeCarOptions::default());
        let first = new_car.connect_at(0x30);
        let events = pump(&mut session, &mut new_car, now, first);
        assert!(events.iter().any(|e| matches!(e, Iap2Event::LinkRestarted)));
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(session.identification().is_some());
        assert_eq!(session.assembler.pending(), 0);
    }

    #[test]
    fn vehicle_status_requests_only_declared_fields_and_keeps_extras() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let events = bring_up(&mut session, &mut car, now);
        let request = car
            .received
            .iter()
            .find(|m| m.id == id::START_VEHICLE_STATUS_UPDATES)
            .expect("vehicle status requested");
        let asked: Vec<u16> = request.params.iter().map(|p| p.id).collect();
        assert_eq!(asked, vec![3, 4, 5, 6, 9, 18]);
        let status = events
            .iter()
            .find_map(|e| match e {
                Iap2Event::VehicleStatus(s) => Some(s.clone()),
                _ => None,
            })
            .expect("vehicle status event");
        assert!(status.other.contains(&(9, vec![1])));
        assert!(status.other.contains(&(18, vec![2])));
    }

    #[test]
    fn disconnect_keeps_the_call_uuid_and_number() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        session
            .send(Iap2Command::Calls(vec![CallStateUpdate {
                status: CallStatus::Active,
                incoming: false,
                number: Some("+15551234".into()),
                name: None,
            }]))
            .unwrap();
        let _ = pump(&mut session, &mut car, now, Vec::new());
        session.send(Iap2Command::Calls(Vec::new())).unwrap();
        let _ = pump(&mut session, &mut car, now, Vec::new());
        let last = car
            .received
            .iter()
            .rev()
            .find(|m| m.id == id::CALL_STATE_UPDATE)
            .expect("call state sent");
        assert_eq!(last.u8_value(2), Some(0));
        assert_eq!(last.text_value(0).as_deref(), Some("+15551234"));
        let uuid = last.text_value(4).expect("call UUID");
        assert!(is_uuid(&uuid), "not a UUID: {uuid}");
        let all: Vec<String> = car
            .received
            .iter()
            .filter(|m| m.id == id::CALL_STATE_UPDATE)
            .filter_map(|m| m.text_value(4))
            .collect();
        assert!(all.len() >= 2);
        assert!(all.iter().all(|u| *u == uuid), "stable for the call");

        // The next call gets a new UUID.
        session
            .send(Iap2Command::Calls(vec![CallStateUpdate {
                status: CallStatus::Active,
                incoming: true,
                number: Some("+15550000".into()),
                name: None,
            }]))
            .unwrap();
        let _ = pump(&mut session, &mut car, now, Vec::new());
        let next = car
            .received
            .iter()
            .rev()
            .find(|m| m.id == id::CALL_STATE_UPDATE)
            .and_then(|m| m.text_value(4))
            .expect("call UUID");
        assert!(is_uuid(&next));
        assert_ne!(next, uuid);
    }

    #[test]
    fn two_calls_keep_their_own_uuid_when_they_are_swapped() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let call = |number: &str, status| CallStateUpdate {
            status,
            incoming: true,
            number: (!number.is_empty()).then(|| number.into()),
            name: None,
        };
        let mut tell = |calls: Vec<CallStateUpdate>| {
            car.received.clear();
            session.send(Iap2Command::Calls(calls)).unwrap();
            let _ = pump(&mut session, &mut car, now, Vec::new());
            car.received
                .iter()
                .filter(|m| m.id == id::CALL_STATE_UPDATE)
                .map(|m| (m.text_value(4).unwrap(), m.u8_value(2).unwrap()))
                .collect::<Vec<_>>()
        };
        use CallStatus::{Active, Held, Incoming};
        // The number follows the first ring.
        let first = tell(vec![call("", Incoming)])[0].0.clone();
        assert_eq!(tell(vec![call("1", Active)]), [(first.clone(), 4)]);
        let ringing = tell(vec![call("1", Active), call("2", Incoming)]);
        let [(second, 2)] = ringing.as_slice() else {
            panic!("only the new call is told: {ringing:?}");
        };
        assert_ne!(*second, first);
        assert_eq!(
            tell(vec![call("2", Active), call("1", Held)]),
            [(second.clone(), 4), (first.clone(), 5)]
        );
        assert_eq!(
            tell(vec![call("1", Active)]),
            [(second.clone(), 0), (first.clone(), 4)]
        );
        assert_eq!(tell(Vec::new()), [(first, 0)]);
    }

    fn is_uuid(text: &str) -> bool {
        normalize_uuid(text).as_deref() == Some(text)
    }

    fn now_playing(title: &str) -> Iap2Command {
        Iap2Command::NowPlaying(NowPlayingUpdate {
            title: title.into(),
            playing: true,
            ..Default::default()
        })
    }

    #[test]
    fn command_after_a_quiet_minute_does_not_take_the_link_down() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions {
            location: false,
            ..FakeCarOptions::default()
        });
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(session.next_deadline().is_none(), "nothing pending");

        // The car is silent for a minute, then the daemon reports a track.
        let t = now + Duration::from_secs(60);
        session.handle_timeout(t);
        session.send(now_playing("Song")).unwrap();
        let mut blocks = Vec::new();
        while let Some(block) = session.poll_transmit() {
            blocks.push(block);
        }
        assert_eq!(blocks.len(), 1);
        let deadline = session.next_deadline().expect("retransmit deadline");
        assert!(deadline > t, "the deadline must not lie in the past");
        // The timer runs before the car's ACK arrives: the link stays up.
        session.handle_timeout(t);
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(session.poll_transmit().is_none());
        // The ACK arrives a little later.
        let later = t + Duration::from_millis(20);
        let mut replies = Vec::new();
        for block in blocks {
            replies.extend(car.handle_bytes(&block));
        }
        let events = pump(&mut session, &mut car, later, replies);
        assert!(!has_down(&events));
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(session.next_deadline().is_none(), "acknowledged");
        assert_eq!(count_received(&car, id::NOW_PLAYING_UPDATE), 2);
        // Still up a long time afterwards.
        session.handle_timeout(later + Duration::from_secs(60));
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(session.poll_event().is_none());
    }

    #[test]
    fn command_after_a_time_refresh_is_not_retransmitted_at_once() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let t = now + Duration::from_secs(30);
        session.handle_timeout(t);
        session.send(now_playing("Song")).unwrap();
        let mut first = 0;
        while session.poll_transmit().is_some() {
            first += 1;
        }
        assert_eq!(first, 1);
        session.handle_timeout(t);
        assert!(
            session.poll_transmit().is_none(),
            "no second copy of the packet"
        );
        assert_eq!(session.state(), Iap2State::Ready);
    }

    #[test]
    fn nothing_is_transmitted_after_the_session_is_down() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        session.send(now_playing("Song")).unwrap();
        session.send(Iap2Command::RequestStop).unwrap();
        assert_eq!(session.state(), Iap2State::Down);
        assert!(session.poll_transmit().is_none());
        assert_eq!(
            session.poll_event(),
            Some(Iap2Event::Down(LinkDownReason::Requested))
        );
    }

    #[test]
    fn second_authentication_response_after_success_is_answered_again() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(count_received(&car, id::AUTHENTICATION_SUCCEEDED), 1);
        let burst_before = count_received(&car, id::DEVICE_UUID_UPDATE);
        let response = Message::new(id::AUTHENTICATION_RESPONSE).with(0, vec![0x55u8; 64]);
        let events = car_says(&mut session, &mut car, now, &response);
        assert_eq!(count_received(&car, id::AUTHENTICATION_SUCCEEDED), 2);
        assert_eq!(count_received(&car, id::DEVICE_UUID_UPDATE), burst_before);
        assert!(!events.iter().any(|e| matches!(e, Iap2Event::Ready { .. })));
        assert_eq!(session.state(), Iap2State::Ready);
    }

    #[test]
    fn authentication_response_before_any_challenge_is_ignored() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        open_silent(&mut session, &mut car, now);
        let response = Message::new(id::AUTHENTICATION_RESPONSE).with(0, vec![0x55u8; 64]);
        let _ = car_says(&mut session, &mut car, now, &response);
        assert_eq!(count_received(&car, id::AUTHENTICATION_SUCCEEDED), 0);
        assert_eq!(session.state(), Iap2State::Identifying);
    }

    #[test]
    fn power_source_update_does_not_push_unrequested_fields() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        car.power_fields = vec![0, 1];
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(count_received(&car, id::POWER_UPDATE), 2);
        let source = Message::new(id::POWER_SOURCE_UPDATE).u16(0, 2100);
        let events = car_says(&mut session, &mut car, now, &source);
        assert!(events.iter().any(|e| matches!(
            e,
            Iap2Event::PowerOffered {
                max_current_ma: 2100
            }
        )));
        assert_eq!(
            count_received(&car, id::POWER_UPDATE),
            2,
            "exactly the two requested fields"
        );
    }

    #[test]
    fn power_source_update_alone_gets_the_series_once() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        car.power_fields = Vec::new();
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(count_received(&car, id::POWER_UPDATE), 0);
        let source = Message::new(id::POWER_SOURCE_UPDATE).u16(0, 2100);
        let _ = car_says(&mut session, &mut car, now, &source);
        let series = features::POWER_FIELDS.len();
        assert_eq!(count_received(&car, id::POWER_UPDATE), series);
        let _ = car_says(&mut session, &mut car, now, &source);
        assert_eq!(count_received(&car, id::POWER_UPDATE), series);
    }

    #[test]
    fn stop_power_updates_lets_a_later_start_be_answered() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        car.power_fields = vec![0, 1];
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(count_received(&car, id::POWER_UPDATE), 2);
        let start = Message::new(id::START_POWER_UPDATES).flag(0).flag(1);
        let _ = car_says(&mut session, &mut car, now, &start);
        assert_eq!(count_received(&car, id::POWER_UPDATE), 2, "not sent twice");
        let events = car_says(
            &mut session,
            &mut car,
            now,
            &Message::new(id::STOP_POWER_UPDATES),
        );
        assert!(events.is_empty(), "a stop is not reported as unhandled");
        let _ = car_says(&mut session, &mut car, now, &start);
        assert_eq!(count_received(&car, id::POWER_UPDATE), 4);
    }

    fn unhandled_ids(events: &[Iap2Event]) -> Vec<u16> {
        events
            .iter()
            .filter_map(|e| match e {
                Iap2Event::Unhandled { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_action_of_the_car_is_reported() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let seek = |ms| Message::new(id::SET_NOW_PLAYING_INFORMATION).u32(0, ms);
        let cases = [
            (
                Message::new(id::END_CALL).u8(0, 0),
                Iap2Event::CallControl(CarCallCommand::End { all: false }),
            ),
            (
                Message::new(id::SEND_DTMF).u8(0, 5),
                Iap2Event::CallControl(CarCallCommand::Dtmf('5')),
            ),
            (
                seek(30_000),
                Iap2Event::Seek(SeekTo::Absolute { seconds: 30.0 }),
            ),
            (
                Message::new(id::ACCESSORY_HID_REPORT)
                    .u16(0, 3)
                    .with(1, [0xCD, 0x00]),
                Iap2Event::Hid(CarHidMessage::Report {
                    component: 3,
                    report: Bytes::from_static(&[0xCD, 0x00]),
                }),
            ),
            (
                Message::new(id::STOP_HID).u16(0, 3),
                Iap2Event::Hid(CarHidMessage::Stop { component: 3 }),
            ),
        ];
        for (msg, want) in cases {
            for _ in 0..2 {
                let events = car_says(&mut session, &mut car, now, &msg);
                assert_eq!(events, vec![want.clone()], "{:#06x}", msg.id);
            }
        }
    }

    #[test]
    fn action_that_cannot_be_decoded_is_reported_raw_once() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let bad = Message::new(id::SEND_DTMF).u8(0, 99);
        let events = car_says(&mut session, &mut car, now, &bad);
        assert_eq!(
            events,
            vec![Iap2Event::Unhandled {
                id: id::SEND_DTMF,
                payload: bad.encode().unwrap(),
            }]
        );
        assert!(car_says(&mut session, &mut car, now, &bad).is_empty());
        // The next good one still arrives.
        let good = Message::new(id::SEND_DTMF).u8(0, 9);
        assert_eq!(
            car_says(&mut session, &mut car, now, &good),
            vec![Iap2Event::CallControl(CarCallCommand::Dtmf('9'))]
        );
    }

    #[test]
    fn now_playing_sends_only_the_groups_the_car_asked_for() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let playback_only = Message::new(id::START_NOW_PLAYING_UPDATES)
            .group(1, &[Param::raw(0, &[])])
            .unwrap();
        let _ = car_says(&mut session, &mut car, now, &playback_only);
        session.send(now_playing("Song")).unwrap();
        let _ = pump(&mut session, &mut car, now, Vec::new());
        let last = car.received.last().expect("an update");
        assert_eq!(last.id, id::NOW_PLAYING_UPDATE);
        assert!(!last.has(0), "no media group");
        assert_eq!(last.group_value(1).map(|g| g.len()), Some(1));

        // A request for nothing gets the reset and no update.
        let nothing = Message::new(id::START_NOW_PLAYING_UPDATES);
        let _ = car_says(&mut session, &mut car, now, &nothing);
        let before = count_received(&car, id::NOW_PLAYING_UPDATE);
        let later = now + Duration::from_secs(5);
        session.handle_timeout(later);
        session.send(now_playing("Other")).unwrap();
        let _ = pump(&mut session, &mut car, later, Vec::new());
        assert_eq!(count_received(&car, id::NOW_PLAYING_UPDATE), before);
        assert!(session.next_deadline().is_none(), "nothing left to send");
    }

    #[test]
    fn call_count_follows_the_call_state() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let subscribe = Message::new(id::START_COMMUNICATIONS_UPDATES)
            .flag(0)
            .flag(10);
        let _ = car_says(&mut session, &mut car, now, &subscribe);
        let call = |status| CallStateUpdate {
            status,
            incoming: true,
            ..Default::default()
        };
        for calls in [
            vec![call(CallStatus::Incoming)],
            vec![call(CallStatus::Active)],
            Vec::new(),
        ] {
            session.send(Iap2Command::Calls(calls)).unwrap();
            let _ = pump(&mut session, &mut car, now, Vec::new());
        }
        let updates: Vec<(usize, Option<u8>)> = car
            .received
            .iter()
            .filter(|m| m.id == id::COMMUNICATIONS_UPDATE && m.has(10))
            .map(|m| (m.params.len(), m.u8_value(10)))
            .collect();
        // The answer to the subscription, then only the changed field.
        assert_eq!(updates, vec![(2, Some(0)), (1, Some(1)), (1, Some(0))]);
    }

    #[test]
    fn every_uuid_notation_of_the_configuration_reaches_the_car_in_one_form() {
        let plain = "6F9619FF-8B86-D011-B42D-00C04FC964FF";
        for text in [
            "6f9619ff-8b86-d011-b42d-00c04fc964ff",
            "6f9619ff8b86d011b42d00c04fc964ff",
            "{6F9619FF-8B86-D011-B42D-00C04FC964FF}",
            "urn:uuid:6f9619ff-8b86-d011-b42d-00c04fc964ff",
        ] {
            let tunables = SessionTunables {
                device_uuid: Some(text.to_string()),
                ..SessionTunables::default()
            };
            assert!(!tunables.needs_device_uuid(), "{text}");
            let config = cfg(Iap2StartStrategy::RejectStartSession);
            let session = Iap2Session::with_tunables(&config, tunables);
            assert_eq!(session.device_uuid(), plain, "{text}");
        }
        for text in ["", "abc", "6f96-19ff8b86d011b42d00c04fc964ff", "\u{e9}"] {
            assert_eq!(normalize_uuid(text), None, "{text}");
        }
    }

    #[test]
    fn device_uuid_without_configuration_is_stable() {
        let config = cfg(Iap2StartStrategy::RejectStartSession);
        let first = Iap2Session::new(&config);
        let second = Iap2Session::new(&config);
        assert!(is_uuid(first.device_uuid()));
        assert_eq!(first.device_uuid(), second.device_uuid());
        let other = Iap2Session::new(&Iap2Config {
            device_name: "Other".into(),
            ..config
        });
        assert_ne!(first.device_uuid(), other.device_uuid());
    }

    #[test]
    fn every_switch_of_the_configuration_reaches_the_tunables() {
        let config = Iap2Config {
            send_gate: false,
            auth_first: true,
            advertised_window: 9,
            advertised_max_len: 2048,
            ack_session_mode: AckSessionMode::AckedSession,
            echo_detect_when_open: false,
            eak_without_unacked_is_fatal: false,
            send_time_update: true,
            tz_offset_minutes: -300,
            dst_offset_minutes: 60,
            usb_transport_identifier: Some("USB".into()),
            bluetooth_address: Some("00:11:22:33:44:55".into()),
            device_uuid: Some("1a2b3c4d-0000-4000-8000-00000000beef".into()),
            challenge_ladder_rsa: vec![32],
            ..Iap2Config::default()
        };
        let want = SessionTunables {
            send_gate: false,
            auth_first: true,
            advertised_window: 9,
            advertised_max_len: 2048,
            ack_session: AckSessionMode::AckedSession,
            echo_detect_when_open: false,
            eak_without_unacked_is_fatal: false,
            send_time_update: true,
            tz_offset_minutes: -300,
            dst_offset_minutes: 60,
            usb_transport_identifier: Some("USB".into()),
            bluetooth_address: Some("00:11:22:33:44:55".into()),
            device_uuid: Some("1a2b3c4d-0000-4000-8000-00000000beef".into()),
            challenge_ladder_rsa: vec![32],
        };
        assert_eq!(SessionTunables::from_config(&config), want);
        // The spec says upper case on the wire.
        assert_eq!(
            Iap2Session::new(&config).device_uuid(),
            "1A2B3C4D-0000-4000-8000-00000000BEEF"
        );
    }

    #[test]
    fn device_time_counts_the_seconds_until_it_is_sent() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&Iap2Config {
            send_time_update: true,
            ..Iap2Config::default()
        });
        session.start(now);
        session.set_device_clock(1_800_000_000, -300, 60);
        let later = now + Duration::from_secs(3);
        let mut car = FakeCar::new(FakeCarOptions::default());
        let first = car.connect();
        let _ = pump(&mut session, &mut car, later, first);
        let update = car
            .received
            .iter()
            .find(|m| m.id == id::DEVICE_TIME_UPDATE)
            .expect("time update");
        assert_eq!(update.param(0).and_then(Param::as_u64), Some(1_800_000_003));
        assert_eq!(update.param(1).and_then(Param::as_i16), Some(-300));
        assert_eq!(update.u8_value(2), Some(60));
    }

    #[test]
    fn car_that_comes_back_with_the_same_psn_is_brought_up_again() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions {
            offer_carplay_start: true,
            ..FakeCarOptions::default()
        });
        let _ = bring_up(&mut session, &mut car, now);
        // The car vanishes in the middle of a long packet and starts over.
        let big = Message::new(id::AUTHENTICATION_CERTIFICATE).with(0, vec![0x30u8; 900]);
        car.send(&big);
        let blocks = car.take_output();
        session.handle_bytes(&blocks[0][..100], now);
        let first = car.connect();
        let events = pump(&mut session, &mut car, now, first);
        assert_eq!(events.first(), Some(&Iap2Event::LinkRestarted));
        assert!(events.iter().any(|e| matches!(e, Iap2Event::Ready { .. })));
        assert_eq!(session.state(), Iap2State::Ready);
        assert!(car.authenticated);
        assert_eq!(count_received(&car, id::IDENTIFICATION_REJECTED), 2);
    }

    #[test]
    fn unknown_message_is_reported_once_per_id() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let unknown = Message::new(0x1234).u8(0, 1);
        let first = car_says(&mut session, &mut car, now, &unknown);
        let second = car_says(&mut session, &mut car, now, &unknown);
        assert_eq!(unhandled_ids(&first), vec![0x1234]);
        assert!(unhandled_ids(&second).is_empty());
    }

    #[test]
    fn vehicle_status_request_skips_ids_that_are_not_flags() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        open_silent(&mut session, &mut car, now);
        // The car declares ids 7 and 8 next to real status fields.
        let mut ident = car.identification();
        ident.params.retain(|p| p.id != 21);
        let members = [
            Param::raw(0, &0x0095u16.to_be_bytes()),
            Param::text(1, "VehicleStatus"),
            Param::raw(3, &[]),
            Param::raw(7, &[]),
            Param::raw(8, &[]),
            Param::raw(9, &[]),
            Param::raw(20, &[]),
            Param::raw(21, &[]),
        ];
        let ident = ident.group(21, &members).expect("group fits");
        car.silent_identification = false;
        let _ = car_says(&mut session, &mut car, now, &ident);
        assert_eq!(session.state(), Iap2State::Ready);
        let request = car
            .received
            .iter()
            .find(|m| m.id == id::START_VEHICLE_STATUS_UPDATES)
            .expect("vehicle status requested");
        let asked: Vec<u16> = request.params.iter().map(|p| p.id).collect();
        assert_eq!(asked, vec![3, 9, 20]);
    }

    #[test]
    fn malformed_bluetooth_component_id_is_skipped() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        let before = count_received(&car, id::BLUETOOTH_CONNECTION_UPDATE);
        let start = Message::new(id::START_BLUETOOTH_CONNECTION_UPDATES)
            .with(0, [0x07u8])
            .u16(0, 5);
        let _ = car_says(&mut session, &mut car, now, &start);
        let updates: Vec<Option<u16>> = car
            .received
            .iter()
            .filter(|m| m.id == id::BLUETOOTH_CONNECTION_UPDATE)
            .skip(before)
            .map(|m| m.u16_value(0))
            .collect();
        assert_eq!(updates, vec![Some(5)], "only the well-formed component");
    }

    #[test]
    fn garbage_on_the_control_session_is_discarded_and_the_session_survives() {
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg(Iap2StartStrategy::RejectStartSession));
        let mut car = FakeCar::new(FakeCarOptions::default());
        let _ = bring_up(&mut session, &mut car, now);
        assert_eq!(session.assembler.discarded(), 0);
        session.on_control_payload(&[0xDE, 0xAD, 0xBE, 0xEF, 0x00]);
        assert_eq!(session.assembler.discarded(), 5);
        assert_eq!(session.assembler.pending(), 0);
        // A good message afterwards is still understood.
        let events = car_says(&mut session, &mut car, now, &Message::new(id::END_CALL));
        assert_eq!(
            events,
            vec![Iap2Event::CallControl(CarCallCommand::End { all: false })]
        );
        assert_eq!(session.state(), Iap2State::Ready);
    }
}
