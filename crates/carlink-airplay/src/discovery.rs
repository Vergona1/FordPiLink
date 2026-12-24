//! Finding the car and deciding when to dial it (spec 03 §2.2, §2.3, §3).
//!
//! Sans-IO parts, unit-tested on every platform: the mDNS codec (our
//! `_carplay-ctrl._tcp` announcement, the car's `_airplay._tcp` records), the
//! `GET /ctrl-int/1/connect` parser, the decimal device id of that request and
//! the start-trigger state machine of §3.4.
//!
//! Linux-only parts (`net`): interface sysctls, the wait for a usable
//! link-local address, the UDP 5353 responder and the ctrl TCP listener, all
//! bound to the car's network interface. On other systems only the iAP2 start
//! hint can trigger a dial.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use carlink_core::config::link::{CarPlayConfig, StartTrigger};
use carlink_core::event::{CoreEvent, EventBus, LinkPhase, LinkStatus};
use carlink_core::shutdown::Shutdown;
use carlink_core::time::mono_ms;
use carlink_core::transport::{CarPlayStartHint, NetLink};
use tokio::sync::watch;

/// mDNS port.
pub const MDNS_PORT: u16 = 5353;
/// TTL of every record we announce, seconds (spec 03 §3.2).
pub const RECORD_TTL: u32 = 4500;
/// Feature bit: the car starts the session itself (spec 03 §3.1).
pub const FEATURE_CARPLAY_CONTROL: u32 = 37;
/// Feature bit: HomeKit pairing supported.
pub const FEATURE_HK_PAIRING: u32 = 38;

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_AAAA: u16 = 28;
const TYPE_SRV: u16 = 33;
const TYPE_NSEC: u16 = 47;
const CLASS_IN: u16 = 1;
const CACHE_FLUSH: u16 = 0x8000;
/// Largest mDNS message we parse.
const MAX_MESSAGE: usize = 9000;
/// Most questions or records read from one message.
const MAX_ITEMS: usize = 256;

// ---------------------------------------------------------------------------
// Identifiers
// ---------------------------------------------------------------------------

/// A MAC as `aa:bb:cc:dd:ee:ff`. The one helper behind SETUP `deviceID`,
/// `macAddress` and the mDNS `id` (spec 03 §3.2, §5.3), so they always agree.
pub fn mac_text(mac: &[u8; 6]) -> String {
    let mut out = String::with_capacity(17);
    for (i, b) in mac.iter().enumerate() {
        if i > 0 {
            out.push(':');
        }
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// The MAC behind an `AirPlay-Receiver-Device-ID` value: the 48-bit address as
/// an unsigned decimal integer (spec 03 §3.3).
pub fn mac_from_device_id(text: &str) -> Option<[u8; 6]> {
    let value: u64 = text.trim().parse().ok()?;
    if value >> 48 != 0 {
        return None;
    }
    let bytes = value.to_be_bytes();
    let mut mac = [0u8; 6];
    mac.copy_from_slice(&bytes[2..]);
    Some(mac)
}

/// The decimal device id of a MAC.
pub fn device_id_from_mac(mac: &[u8; 6]) -> u64 {
    let mut bytes = [0u8; 8];
    bytes[2..].copy_from_slice(mac);
    u64::from_be_bytes(bytes)
}

/// The address to dial from a list of address strings: the first `fe80::/10`
/// IPv6 address, then any IPv6, then IPv4 (spec 03 §2.3).
pub fn pick_address(addresses: &[String]) -> Option<IpAddr> {
    let parsed: Vec<IpAddr> = addresses
        .iter()
        .filter_map(|text| {
            // A zone index is not expected, but tolerate one.
            let bare = text.split('%').next().unwrap_or(text).trim();
            bare.parse::<IpAddr>().ok()
        })
        .collect();
    parsed
        .iter()
        .find(|a| matches!(a, IpAddr::V6(v6) if is_link_local(v6)))
        .or_else(|| parsed.iter().find(|a| a.is_ipv6()))
        .or_else(|| parsed.first())
        .copied()
}

/// `true` for `fe80::/10`.
pub fn is_link_local(addr: &Ipv6Addr) -> bool {
    (addr.segments()[0] & 0xffc0) == 0xfe80
}

/// The 64-bit feature mask of the TXT `features` value `0x<low32>,0x<high32>`.
/// A single word is the low half. `None` when it does not parse.
pub fn parse_features(text: &str) -> Option<u64> {
    let word = |part: &str| -> Option<u64> {
        let t = part.trim();
        let hex = t
            .strip_prefix("0x")
            .or_else(|| t.strip_prefix("0X"))
            .unwrap_or(t);
        if hex.is_empty() {
            return None;
        }
        u64::from_str_radix(hex, 16).ok()
    };
    let mut parts = text.split(',');
    let low = word(parts.next()?)?;
    let high = match parts.next() {
        Some(part) => word(part)?,
        None => 0,
    };
    Some((high << 32) | (low & 0xFFFF_FFFF) | if high == 0 { low & !0xFFFF_FFFF } else { 0 })
}

// ---------------------------------------------------------------------------
// mDNS: what we announce
// ---------------------------------------------------------------------------

/// Everything in our `_carplay-ctrl._tcp` announcement (spec 03 §3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announcement {
    /// Instance and host label (`iPhone`).
    pub name: String,
    /// TCP port of the ctrl listener.
    pub ctrl_port: u16,
    /// Our link-local address on the car link.
    pub v6: Ipv6Addr,
    /// Our IPv4 address on the link, when we have one.
    pub v4: Option<Ipv4Addr>,
    /// TXT `id`: the same string as SETUP `deviceID`.
    pub device_id: String,
    /// TXT `srcvers`: must equal `sourceVersion`.
    pub source_version: String,
    /// `_device-info` model.
    pub device_info_model: String,
}

fn push_name(out: &mut Vec<u8>, labels: &[&str]) {
    for label in labels {
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        if len == 0 {
            continue;
        }
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    out.push(0);
}

fn push_record(out: &mut Vec<u8>, name: &[&str], rtype: u16, flush: bool, rdata: &[u8]) {
    push_name(out, name);
    out.extend_from_slice(&rtype.to_be_bytes());
    let class = if flush {
        CLASS_IN | CACHE_FLUSH
    } else {
        CLASS_IN
    };
    out.extend_from_slice(&class.to_be_bytes());
    out.extend_from_slice(&RECORD_TTL.to_be_bytes());
    out.extend_from_slice(&(rdata.len().min(usize::from(u16::MAX)) as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

fn txt_rdata(entries: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        let bytes = entry.as_bytes();
        let len = bytes.len().min(255);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    if out.is_empty() {
        out.push(0);
    }
    out
}

/// NSEC rdata: the name itself, then one window-0 type bitmap.
fn nsec_rdata(name: &[&str], types: &[u16]) -> Vec<u8> {
    let mut out = Vec::new();
    push_name(&mut out, name);
    let top = types.iter().copied().max().unwrap_or(0).min(255);
    let len = usize::from(top / 8) + 1;
    let mut bitmap = vec![0u8; len];
    for t in types.iter().filter(|t| **t <= 255) {
        bitmap[usize::from(*t / 8)] |= 0x80 >> (*t % 8);
    }
    out.push(0);
    out.push(len as u8);
    out.extend_from_slice(&bitmap);
    out
}

impl Announcement {
    /// The host label: the name without characters a host name cannot carry.
    pub fn host_label(&self) -> String {
        let label: String = self
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        if label.is_empty() {
            "iPhone".to_owned()
        } else {
            label
        }
    }

    /// Our host name, lower case, without the trailing dot.
    pub fn host_name(&self) -> String {
        format!("{}.local", self.host_label().to_ascii_lowercase())
    }

    /// The reverse-lookup labels of our IPv6 address (32 nibbles, low first).
    fn reverse_labels(&self) -> Vec<String> {
        let mut labels = Vec::with_capacity(34);
        for byte in self.v6.octets().iter().rev() {
            labels.push(format!("{:x}", byte & 0x0F));
            labels.push(format!("{:x}", byte >> 4));
        }
        labels.push("ip6".to_owned());
        labels.push("arpa".to_owned());
        labels
    }

    /// The complete response message: header ID 0, flags `0x8400`, no
    /// question, the eight answers of §3.2 (seven without IPv4) and the NSEC
    /// additionals. Names are written uncompressed.
    pub fn encode(&self) -> Vec<u8> {
        let host = self.host_label();
        let instance = [self.name.as_str(), "_carplay-ctrl", "_tcp", "local"];
        let service = ["_carplay-ctrl", "_tcp", "local"];
        let host_name = [host.as_str(), "local"];
        let reverse = self.reverse_labels();
        let reverse: Vec<&str> = reverse.iter().map(String::as_str).collect();

        let mut host_wire = Vec::new();
        push_name(&mut host_wire, &host_name);
        let mut instance_wire = Vec::new();
        push_name(&mut instance_wire, &instance);
        let mut service_wire = Vec::new();
        push_name(&mut service_wire, &service);

        let mut body = Vec::with_capacity(768);
        let mut answers = 0u16;
        // 1. SRV
        let mut srv = Vec::with_capacity(6 + host_wire.len());
        srv.extend_from_slice(&[0, 0, 0, 0]);
        srv.extend_from_slice(&self.ctrl_port.to_be_bytes());
        srv.extend_from_slice(&host_wire);
        push_record(&mut body, &instance, TYPE_SRV, true, &srv);
        answers += 1;
        // 2. AAAA
        push_record(&mut body, &host_name, TYPE_AAAA, true, &self.v6.octets());
        answers += 1;
        // 3. A
        if let Some(v4) = self.v4 {
            push_record(&mut body, &host_name, TYPE_A, true, &v4.octets());
            answers += 1;
        }
        // 4. reverse PTR
        push_record(&mut body, &reverse, TYPE_PTR, true, &host_wire);
        answers += 1;
        // 5. instance TXT
        let txt = txt_rdata(&[
            format!("id={}", self.device_id),
            format!("srcvers={}", self.source_version),
        ]);
        push_record(&mut body, &instance, TYPE_TXT, true, &txt);
        answers += 1;
        // 6. service PTR (shared)
        push_record(&mut body, &service, TYPE_PTR, false, &instance_wire);
        answers += 1;
        // 7. service enumeration PTR (shared)
        push_record(
            &mut body,
            &["_services", "_dns-sd", "_udp", "local"],
            TYPE_PTR,
            false,
            &service_wire,
        );
        answers += 1;
        // 8. device-info TXT
        let info = txt_rdata(&[format!("model={}", self.device_info_model)]);
        push_record(
            &mut body,
            &[self.name.as_str(), "_device-info", "_tcp", "local"],
            TYPE_TXT,
            false,
            &info,
        );
        answers += 1;

        // Additionals: NSEC for the instance, the host and the reverse name.
        let host_types: &[u16] = if self.v4.is_some() {
            &[TYPE_A, TYPE_AAAA]
        } else {
            &[TYPE_AAAA]
        };
        push_record(
            &mut body,
            &instance,
            TYPE_NSEC,
            true,
            &nsec_rdata(&instance, &[TYPE_TXT, TYPE_SRV]),
        );
        push_record(
            &mut body,
            &host_name,
            TYPE_NSEC,
            true,
            &nsec_rdata(&host_name, host_types),
        );
        push_record(
            &mut body,
            &reverse,
            TYPE_NSEC,
            true,
            &nsec_rdata(&reverse, &[TYPE_PTR]),
        );

        let mut out = Vec::with_capacity(12 + body.len());
        out.extend_from_slice(&[0, 0]); // ID 0
        out.extend_from_slice(&0x8400u16.to_be_bytes());
        out.extend_from_slice(&[0, 0]); // no question
        out.extend_from_slice(&answers.to_be_bytes());
        out.extend_from_slice(&[0, 0]); // no authority
        out.extend_from_slice(&3u16.to_be_bytes());
        out.extend_from_slice(&body);
        out
    }
}

/// A one-question query for the car's `_airplay._tcp` service, asking for a
/// unicast reply (QU) so a quiet link stays quiet.
pub fn airplay_query() -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    push_name(&mut out, &["_airplay", "_tcp", "local"]);
    out.extend_from_slice(&TYPE_PTR.to_be_bytes());
    out.extend_from_slice(&(CLASS_IN | 0x8000).to_be_bytes());
    out
}

// ---------------------------------------------------------------------------
// mDNS: what we read
// ---------------------------------------------------------------------------

/// One question of a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// Lower-case dotted name without the trailing dot.
    pub name: String,
    /// Query type.
    pub qtype: u16,
}

/// The record data we understand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RData {
    /// IPv4 address.
    A(Ipv4Addr),
    /// IPv6 address.
    Aaaa(Ipv6Addr),
    /// Pointer target (lower case).
    Ptr(String),
    /// Service location.
    Srv {
        /// TCP port.
        port: u16,
        /// Target host (lower case).
        target: String,
    },
    /// TXT strings, as sent.
    Txt(Vec<String>),
    /// Anything else.
    Other,
}

/// One resource record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Lower-case dotted owner name without the trailing dot.
    pub name: String,
    /// Record type.
    pub rtype: u16,
    /// Decoded data.
    pub data: RData,
}

/// A parsed mDNS message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DnsMessage {
    /// Header flags.
    pub flags: u16,
    /// Questions.
    pub questions: Vec<Question>,
    /// Answer, authority and additional records together.
    pub records: Vec<Record>,
}

impl DnsMessage {
    /// `true` for a response.
    pub fn is_response(&self) -> bool {
        self.flags & 0x8000 != 0
    }
}

/// Reads a possibly compressed name at `pos`. Returns it lower-cased and the
/// position after it in the original stream.
fn read_name(buf: &[u8], pos: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut at = pos;
    let mut after = None;
    let mut jumps = 0u8;
    loop {
        let len = usize::from(*buf.get(at)?);
        if len == 0 {
            at += 1;
            break;
        }
        if len & 0xC0 == 0xC0 {
            let low = usize::from(*buf.get(at + 1)?);
            if after.is_none() {
                after = Some(at + 2);
            }
            jumps += 1;
            if jumps > 16 {
                return None;
            }
            at = ((len & 0x3F) << 8) | low;
            continue;
        }
        if len > 63 {
            return None;
        }
        let label = buf.get(at + 1..at + 1 + len)?;
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&String::from_utf8_lossy(label).to_ascii_lowercase());
        if name.len() > 255 {
            return None;
        }
        at += 1 + len;
    }
    Some((name, after.unwrap_or(at)))
}

fn be16(buf: &[u8], at: usize) -> Option<u16> {
    let raw = buf.get(at..at + 2)?;
    Some(u16::from_be_bytes([raw[0], raw[1]]))
}

/// Parses an mDNS message. `None` for anything malformed; nothing in here can
/// panic on car input.
pub fn parse_message(buf: &[u8]) -> Option<DnsMessage> {
    if buf.len() < 12 || buf.len() > MAX_MESSAGE {
        return None;
    }
    let flags = be16(buf, 2)?;
    let questions = usize::from(be16(buf, 4)?);
    let records =
        usize::from(be16(buf, 6)?) + usize::from(be16(buf, 8)?) + usize::from(be16(buf, 10)?);
    if questions > MAX_ITEMS || records > MAX_ITEMS {
        return None;
    }
    let mut msg = DnsMessage {
        flags,
        ..DnsMessage::default()
    };
    let mut at = 12usize;
    for _ in 0..questions {
        let (name, next) = read_name(buf, at)?;
        let qtype = be16(buf, next)?;
        be16(buf, next + 2)?;
        at = next + 4;
        msg.questions.push(Question { name, qtype });
    }
    for _ in 0..records {
        let (name, next) = read_name(buf, at)?;
        let rtype = be16(buf, next)?;
        let rdlen = usize::from(be16(buf, next + 8)?);
        let start = next + 10;
        let rdata = buf.get(start..start + rdlen)?;
        at = start + rdlen;
        let data = match rtype {
            TYPE_A => match <[u8; 4]>::try_from(rdata) {
                Ok(octets) => RData::A(Ipv4Addr::from(octets)),
                Err(_) => RData::Other,
            },
            TYPE_AAAA => match <[u8; 16]>::try_from(rdata) {
                Ok(octets) => RData::Aaaa(Ipv6Addr::from(octets)),
                Err(_) => RData::Other,
            },
            TYPE_PTR => match read_name(buf, start) {
                Some((target, _)) => RData::Ptr(target),
                None => RData::Other,
            },
            TYPE_SRV if rdlen >= 7 => match (be16(buf, start + 4), read_name(buf, start + 6)) {
                (Some(port), Some((target, _))) => RData::Srv { port, target },
                _ => RData::Other,
            },
            TYPE_TXT => {
                let mut strings = Vec::new();
                let mut i = 0usize;
                while i < rdata.len() {
                    let len = usize::from(rdata[i]);
                    let Some(raw) = rdata.get(i + 1..i + 1 + len) else {
                        break;
                    };
                    if !raw.is_empty() {
                        strings.push(String::from_utf8_lossy(raw).into_owned());
                    }
                    i += 1 + len;
                }
                RData::Txt(strings)
            }
            _ => RData::Other,
        };
        msg.records.push(Record { name, rtype, data });
    }
    Some(msg)
}

/// `true` when a query asks about our service or host, so we must answer.
pub fn wants_our_answer(msg: &DnsMessage, host_name: &str) -> bool {
    if msg.is_response() {
        return false;
    }
    let host = host_name.to_ascii_lowercase();
    msg.questions
        .iter()
        .any(|q| q.name.contains("_carplay-ctrl") || q.name == host)
}

/// What we know about the car's `_airplay._tcp` service (spec 03 §3.1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AirPlayRecord {
    /// Instance name (lower case).
    pub instance: Option<String>,
    /// SRV port.
    pub port: Option<u16>,
    /// SRV target host.
    pub target: Option<String>,
    /// The car's IPv6 address (link-local preferred).
    pub v6: Option<Ipv6Addr>,
    /// The car's IPv4 address.
    pub v4: Option<Ipv4Addr>,
    /// TXT keys (lower case) and values.
    pub txt: BTreeMap<String, String>,
    /// The feature mask, when the TXT record carried a readable one.
    pub features: Option<u64>,
}

const AIRPLAY_SUFFIX: &str = "._airplay._tcp.local";

impl AirPlayRecord {
    /// Folds a response into the cache. `from` is the datagram's source
    /// address, used when the message carries no AAAA. Returns `true` when
    /// the message said anything about the AirPlay service.
    pub fn merge(&mut self, msg: &DnsMessage, from: Option<IpAddr>) -> bool {
        if !msg.is_response() {
            return false;
        }
        let mut seen = false;
        for record in &msg.records {
            match &record.data {
                RData::Ptr(target)
                    if record.name == "_airplay._tcp.local" && target.ends_with(AIRPLAY_SUFFIX) =>
                {
                    self.instance = Some(target.clone());
                    seen = true;
                }
                RData::Srv { port, target } if record.name.ends_with(AIRPLAY_SUFFIX) => {
                    self.instance = Some(record.name.clone());
                    self.port = Some(*port).filter(|p| *p != 0);
                    self.target = Some(target.clone());
                    seen = true;
                }
                RData::Txt(strings) if record.name.ends_with(AIRPLAY_SUFFIX) => {
                    for entry in strings {
                        let (key, value) = entry.split_once('=').unwrap_or((entry.as_str(), ""));
                        self.txt.insert(key.to_ascii_lowercase(), value.to_owned());
                    }
                    self.features = self.txt.get("features").and_then(|f| parse_features(f));
                    seen = true;
                }
                _ => {}
            }
        }
        if !seen {
            return false;
        }
        // Addresses of the SRV target; any address when the target is unknown.
        for record in &msg.records {
            let ours = match &self.target {
                Some(target) => &record.name == target,
                None => true,
            };
            if !ours {
                continue;
            }
            match record.data {
                RData::Aaaa(addr) => {
                    let better = match self.v6 {
                        None => true,
                        Some(old) => !is_link_local(&old) && is_link_local(&addr),
                    };
                    if better {
                        self.v6 = Some(addr);
                    }
                }
                RData::A(addr) => self.v4 = Some(addr),
                _ => {}
            }
        }
        match from {
            Some(IpAddr::V6(addr)) if self.v6.is_none() => self.v6 = Some(addr),
            Some(IpAddr::V4(addr)) if self.v4.is_none() => self.v4 = Some(addr),
            _ => {}
        }
        true
    }

    /// The address to dial: IPv6 even when an IPv4 address is listed (§2.3).
    pub fn address(&self) -> Option<IpAddr> {
        self.v6.map(IpAddr::V6).or(self.v4.map(IpAddr::V4))
    }

    /// Feature bit 37: `Some(true)` when the car starts the session itself.
    /// `None` when the mask is missing or unreadable.
    pub fn car_initiates(&self) -> Option<bool> {
        self.features
            .map(|f| f & (1u64 << FEATURE_CARPLAY_CONTROL) != 0)
    }

    /// The key of the stored pairing: TXT `pi`, else `deviceid`.
    pub fn car_id(&self) -> Option<&str> {
        self.txt
            .get("pi")
            .or_else(|| self.txt.get("deviceid"))
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }

    /// One line for the log: SRV port and every TXT pair.
    pub fn describe(&self) -> String {
        let txt: Vec<String> = self.txt.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!(
            "instance={} port={} v6={} v4={} txt=[{}]",
            self.instance.as_deref().unwrap_or("?"),
            self.port.map_or("?".to_owned(), |p| p.to_string()),
            self.v6.map_or("?".to_owned(), |a| a.to_string()),
            self.v4.map_or("?".to_owned(), |a| a.to_string()),
            txt.join(" ")
        )
    }
}

// ---------------------------------------------------------------------------
// The invite: GET /ctrl-int/1/connect
// ---------------------------------------------------------------------------

/// What a request on the ctrl port means (spec 03 §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlOutcome {
    /// A valid invite from the car with this MAC.
    Invite([u8; 6]),
    /// Right path and header, unreadable value: 200, but no invite.
    OkWithoutInvite,
    /// Any other path, or the device-id header is missing.
    NotFound,
}

impl CtrlOutcome {
    /// The exact bytes to send back before closing.
    pub fn reply(&self) -> &'static [u8] {
        match self {
            Self::Invite(_) | Self::OkWithoutInvite => b"HTTP/1.1 200 OK\r\n\r\n",
            Self::NotFound => b"HTTP/1.1 404 Not Found\r\n\r\n",
        }
    }
}

/// Parses the head of an HTTP request received on the ctrl port.
pub fn parse_ctrl_request(head: &[u8]) -> CtrlOutcome {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let mut start = lines.next().unwrap_or_default().split(' ');
    let (method, path) = (
        start.next().unwrap_or_default(),
        start.next().unwrap_or_default(),
    );
    if method != "GET" || path != "/ctrl-int/1/connect" {
        return CtrlOutcome::NotFound;
    }
    let device = lines.take_while(|line| !line.is_empty()).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("AirPlay-Receiver-Device-ID")
            .then(|| value.trim().to_owned())
    });
    match device {
        None => CtrlOutcome::NotFound,
        Some(value) => match mac_from_device_id(&value) {
            Some(mac) => CtrlOutcome::Invite(mac),
            None => CtrlOutcome::OkWithoutInvite,
        },
    }
}

// ---------------------------------------------------------------------------
// Start trigger (spec 03 §3.4)
// ---------------------------------------------------------------------------

/// Why a dial starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialSource {
    /// iAP2 `CarPlayStartSession` (0x4301).
    Iap2Hint,
    /// The car's `GET /ctrl-int/1/connect`.
    Invite,
    /// The car's record lacks feature bit 37 (or the trigger is `self_start`).
    SelfInvite,
    /// Nothing else happened in time: `[car]:port` once.
    LegacyFallback,
}

/// Where to connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialTarget {
    /// The car's address.
    pub addr: IpAddr,
    /// The AirPlay TCP port.
    pub port: u16,
    /// Key of the stored pairing, when known.
    pub car_id: Option<String>,
    /// Why we dial.
    pub source: DialSource,
    /// The car's mDNS record, when one was seen (first-contact log).
    pub record: Option<AirPlayRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Advertising { since_ms: u64 },
    Dialing,
    Streaming,
}

/// The start-trigger state machine. Sans-IO: events and the clock go in, at
/// most one [`DialTarget`] comes out per visit to `Advertising`.
#[derive(Debug)]
pub struct TriggerMachine {
    mode: StartTrigger,
    self_start_after_ms: u64,
    fallback_port: u16,
    phase: Phase,
    hint: Option<CarPlayStartHint>,
    record: Option<AirPlayRecord>,
    neighbour: Option<IpAddr>,
    invite_waiting: bool,
    self_invited: bool,
    /// Since when we may start by ourselves (triggers c and d): the time iAP2
    /// became ready. `None`: not yet.
    own_from_ms: Option<u64>,
}

impl TriggerMachine {
    /// A machine in `Advertising` since `now_ms`.
    pub fn new(
        mode: StartTrigger,
        self_start_after_ms: u64,
        fallback_port: u16,
        now_ms: u64,
    ) -> Self {
        Self {
            mode,
            self_start_after_ms,
            fallback_port,
            phase: Phase::Advertising { since_ms: now_ms },
            hint: None,
            record: None,
            neighbour: None,
            invite_waiting: false,
            self_invited: false,
            own_from_ms: Some(now_ms),
        }
    }

    /// From `[carplay]`.
    pub fn from_config(cfg: &CarPlayConfig, now_ms: u64) -> Self {
        Self::new(
            cfg.start_trigger,
            cfg.self_start_after_ms,
            cfg.fallback_port,
            now_ms,
        )
    }

    /// `true` while a dial or a session is in progress.
    pub fn busy(&self) -> bool {
        !matches!(self.phase, Phase::Advertising { .. })
    }

    /// The cached record of the car.
    pub fn record(&self) -> Option<&AirPlayRecord> {
        self.record.as_ref()
    }

    /// iAP2 delivered (or still holds) a start hint.
    #[must_use = "the machine counts a returned target as being dialled"]
    pub fn on_hint(&mut self, hint: CarPlayStartHint, now_ms: u64) -> Option<DialTarget> {
        self.hint = Some(hint);
        self.evaluate(now_ms)
    }

    /// The car took its start hint back (iAP2 started again): the old address
    /// and port no longer count.
    pub fn clear_hint(&mut self) {
        self.hint = None;
    }

    /// Since when we may start by ourselves; `None` holds that back. Hints and
    /// invites always count: they come from the car.
    pub fn set_own_start(&mut self, from_ms: Option<u64>) {
        self.own_from_ms = from_ms;
    }

    /// Notes that the car asked us to connect; the next [`Self::poll`] acts on
    /// it. During a dial it only counts when that dial fails, and it is
    /// dropped while streaming.
    pub fn note_invite(&mut self) {
        if self.phase == Phase::Streaming {
            tracing::debug!("invite dropped: a session is in progress");
        } else {
            self.invite_waiting = true;
        }
    }

    /// Notes the car's `_airplay._tcp` record; the next [`Self::poll`] acts on it.
    pub fn note_record(&mut self, record: AirPlayRecord) {
        self.record = Some(record);
    }

    /// Notes another node on the link (the car is the only one); the next
    /// [`Self::poll`] acts on it.
    pub fn note_neighbour(&mut self, addr: IpAddr) {
        let better = matches!(
            (self.neighbour, addr),
            (None, _) | (Some(IpAddr::V4(_)), IpAddr::V6(_))
        );
        if better {
            tracing::info!(%addr, "first sign of the car on the network");
            self.neighbour = Some(addr);
        }
    }

    /// [`Self::note_invite`] and [`Self::poll`] in one.
    #[must_use = "the machine counts a returned target as being dialled"]
    pub fn on_invite(&mut self, now_ms: u64) -> Option<DialTarget> {
        self.note_invite();
        self.evaluate(now_ms)
    }

    /// [`Self::note_record`] and [`Self::poll`] in one.
    #[must_use = "the machine counts a returned target as being dialled"]
    pub fn on_record(&mut self, record: AirPlayRecord, now_ms: u64) -> Option<DialTarget> {
        self.note_record(record);
        self.evaluate(now_ms)
    }

    /// [`Self::note_neighbour`] and [`Self::poll`] in one.
    #[must_use = "the machine counts a returned target as being dialled"]
    pub fn on_neighbour(&mut self, addr: IpAddr, now_ms: u64) -> Option<DialTarget> {
        self.note_neighbour(addr);
        self.evaluate(now_ms)
    }

    /// Timer check, and the decision on everything noted since the last one.
    #[must_use = "the machine counts a returned target as being dialled"]
    pub fn poll(&mut self, now_ms: u64) -> Option<DialTarget> {
        self.evaluate(now_ms)
    }

    /// When [`TriggerMachine::poll`] next has work, if that lies after `now_ms`.
    pub fn deadline_after(&self, now_ms: u64) -> Option<u64> {
        let Phase::Advertising { since_ms } = self.phase else {
            return None;
        };
        if !matches!(self.mode, StartTrigger::Auto | StartTrigger::SelfStart) {
            return None;
        }
        let since_ms = since_ms.max(self.own_from_ms?);
        let at = since_ms.saturating_add(self.self_start_after_ms);
        (at > now_ms).then_some(at)
    }

    /// The dial failed or the session ended: advertise again.
    pub fn back_to_advertising(&mut self, now_ms: u64) {
        self.phase = Phase::Advertising { since_ms: now_ms };
    }

    /// The session reached streaming.
    pub fn session_up(&mut self) {
        self.phase = Phase::Streaming;
        self.invite_waiting = false;
    }

    fn known_address(&self) -> Option<IpAddr> {
        self.hint_address()
            .or_else(|| self.record_address())
            .or(self.neighbour)
    }

    /// `true` while nothing has told us where the car is.
    pub fn needs_address(&self) -> bool {
        self.known_address().is_none()
    }

    /// What is known about the car, for the log while we wait.
    pub fn known(&self) -> String {
        let yes_no = |seen: bool| if seen { "yes" } else { "no" };
        format!(
            "car address {}, AirPlay port {}, mDNS record {}, start hint {}, invite {}",
            self.known_address()
                .map_or("unknown".to_owned(), |a| a.to_string()),
            self.hint
                .as_ref()
                .and_then(|h| h.port)
                .or_else(|| self.record_port())
                .map_or("unknown".to_owned(), |p| p.to_string()),
            yes_no(self.record.is_some()),
            yes_no(self.hint.is_some()),
            yes_no(self.invite_waiting),
        )
    }

    fn hint_address(&self) -> Option<IpAddr> {
        self.hint.as_ref().and_then(|h| pick_address(&h.addresses))
    }

    fn record_address(&self) -> Option<IpAddr> {
        self.record.as_ref().and_then(AirPlayRecord::address)
    }

    fn record_port(&self) -> Option<u16> {
        self.record.as_ref().and_then(|r| r.port)
    }

    fn car_id(&self) -> Option<String> {
        self.hint
            .as_ref()
            .and_then(|h| h.device_id.clone())
            .filter(|id| !id.is_empty())
            .or_else(|| {
                self.record
                    .as_ref()
                    .and_then(|r| r.car_id().map(str::to_owned))
            })
    }

    fn target(&self, addr: IpAddr, port: u16, source: DialSource) -> DialTarget {
        DialTarget {
            addr,
            port,
            car_id: self.car_id(),
            source,
            record: self.record.clone(),
        }
    }

    fn evaluate(&mut self, now_ms: u64) -> Option<DialTarget> {
        let Phase::Advertising { since_ms } = self.phase else {
            return None;
        };
        let iap2 = matches!(self.mode, StartTrigger::Auto | StartTrigger::Iap2);
        let invite = matches!(self.mode, StartTrigger::Auto | StartTrigger::Invite);
        let own = matches!(self.mode, StartTrigger::Auto | StartTrigger::SelfStart)
            && self.own_from_ms.is_some();
        let since_ms = since_ms.max(self.own_from_ms.unwrap_or(0));
        let mut chosen = None;

        // a) iAP2 CarPlayStartSession: address order hint, mDNS, neighbour.
        if iap2
            && let Some(hint) = &self.hint
            && let Some(addr) = self.known_address()
        {
            let port = hint
                .port
                .filter(|p| *p != 0)
                .or_else(|| self.record_port())
                .unwrap_or(self.fallback_port);
            chosen = Some(self.target(addr, port, DialSource::Iap2Hint));
        }
        // b) the invite: address and port from the record cache; wait for it.
        if chosen.is_none()
            && invite
            && self.invite_waiting
            && let (Some(addr), Some(port)) = (self.record_address(), self.record_port())
        {
            chosen = Some(self.target(addr, port, DialSource::Invite));
        }
        // c) the record shows the car will not start the session: dial once.
        if chosen.is_none()
            && own
            && !self.self_invited
            && let (Some(addr), Some(port)) = (self.record_address(), self.record_port())
        {
            let car_initiates = self.record.as_ref().and_then(AirPlayRecord::car_initiates);
            let go = match self.mode {
                StartTrigger::SelfStart => true,
                _ => car_initiates == Some(false),
            };
            if go {
                self.self_invited = true;
                chosen = Some(self.target(addr, port, DialSource::SelfInvite));
            }
        }
        // d) nothing happened in time and the car's address is known.
        if chosen.is_none()
            && own
            && now_ms.saturating_sub(since_ms) >= self.self_start_after_ms
            && let Some(addr) = self.known_address()
        {
            let port = self.record_port().unwrap_or(self.fallback_port);
            chosen = Some(self.target(addr, port, DialSource::LegacyFallback));
        }
        if chosen.is_some() {
            self.phase = Phase::Dialing;
            self.invite_waiting = false;
        }
        chosen
    }
}

// ---------------------------------------------------------------------------
// Interface configuration (spec 03 §2.2)
// ---------------------------------------------------------------------------

/// The sysctl files to write for the car's network interface, with values.
pub fn netif_sysctls(ifname: &str) -> Vec<(String, &'static str)> {
    let conf = |key: &str| format!("/proc/sys/net/ipv6/conf/{ifname}/{key}");
    let neigh = |key: &str| format!("/proc/sys/net/ipv6/neigh/{ifname}/{key}");
    vec![
        (conf("accept_dad"), "0"),
        (conf("dad_transmits"), "0"),
        (conf("optimistic_dad"), "1"),
        (conf("accept_ra"), "0"),
        (conf("autoconf"), "0"),
        (conf("router_solicitations"), "0"),
        (conf("addr_gen_mode"), "0"),
        (neigh("delay_first_probe_time"), "0"),
        (neigh("retrans_time_ms"), "100"),
        (neigh("mcast_solicit"), "100"),
    ]
}

/// The first usable link-local address of `ifname` in the text of
/// `/proc/net/if_inet6`: `fe80::/10`, not tentative, DAD not failed.
pub fn link_local_from_if_inet6(text: &str, ifname: &str) -> Option<Ipv6Addr> {
    const TENTATIVE: u32 = 0x40;
    const DAD_FAILED: u32 = 0x08;
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hex = fields.next()?;
        let _index = fields.next()?;
        let _prefix = fields.next()?;
        let _scope = fields.next()?;
        let flags = u32::from_str_radix(fields.next()?, 16).ok()?;
        if fields.next()? != ifname || hex.len() != 32 {
            return None;
        }
        let addr = Ipv6Addr::from(u128::from_str_radix(hex, 16).ok()?);
        (is_link_local(&addr) && flags & (TENTATIVE | DAD_FAILED) == 0).then_some(addr)
    })
}

// ---------------------------------------------------------------------------
// The runner
// ---------------------------------------------------------------------------

/// Whether the link names a kernel interface. Index 0 never does: a simulated
/// link (`carlinkd --simulate`) has it, and then there is nothing to configure,
/// no address to wait for and nobody to answer.
#[cfg(any(target_os = "linux", test))]
fn is_real_interface(link: &NetLink) -> bool {
    link.ifindex != 0
}

/// An ICMPv6 echo request. The kernel fills in the checksum.
#[cfg(any(target_os = "linux", test))]
fn echo_request(seq: u16) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0] = 128;
    out[4..6].copy_from_slice(b"CL");
    out[6..8].copy_from_slice(&seq.to_be_bytes());
    out
}

/// Takes in one datagram from port 5353 of the link: who sent it and what it
/// says about the car go into `record` and `trigger`. Returns `true` when it
/// asks for our announcement. The trigger is only told, never asked: whoever
/// waits for a dial target polls it, so no target can get lost in here.
#[cfg(any(target_os = "linux", test))]
fn on_packet(
    data: &[u8],
    source: IpAddr,
    own: Ipv6Addr,
    host_name: &str,
    record: &mut AirPlayRecord,
    trigger: &mut TriggerMachine,
) -> bool {
    if source == IpAddr::V6(own) {
        return false;
    }
    // The car is the only other node: any packet tells us its address.
    if matches!(source, IpAddr::V6(v6) if is_link_local(&v6)) || source.is_ipv4() {
        trigger.note_neighbour(source);
    }
    let Some(msg) = parse_message(data) else {
        return false;
    };
    if record.merge(&msg, Some(source)) {
        trigger.note_record(record.clone());
    }
    wants_our_answer(&msg, host_name)
}

/// How often the log says what we are waiting for.
const STATUS_EVERY_MS: u64 = 10_000;
/// Pause between two tries to open the network side of discovery.
#[cfg(target_os = "linux")]
const REOPEN_AFTER_MS: u64 = 2_000;

/// Advertises, listens and hands out dial targets for one link.
#[derive(Debug)]
pub(crate) struct Discovery {
    trigger: TriggerMachine,
    events: EventBus,
    hint_closed: bool,
    ready_closed: bool,
    #[cfg(target_os = "linux")]
    responder: Option<net::Responder>,
    #[cfg(target_os = "linux")]
    cfg: CarPlayConfig,
    #[cfg(target_os = "linux")]
    link: NetLink,
    #[cfg(target_os = "linux")]
    reopen_at_ms: u64,
    /// The last reason why the network side did not open.
    #[cfg(target_os = "linux")]
    trouble: String,
}

impl Discovery {
    /// Prepares the link: sysctls, the link-local address, the mDNS responder
    /// and the ctrl listener (Linux). Never fails: without the network parts
    /// the iAP2 hint is still a valid trigger, and they are tried again while
    /// [`Self::next_dial`] waits.
    pub(crate) async fn start(
        cfg: &CarPlayConfig,
        link: &NetLink,
        events: EventBus,
        ended: &mut watch::Receiver<bool>,
        shutdown: &mut Shutdown,
    ) -> Self {
        #[cfg(target_os = "linux")]
        let (responder, trouble) = if is_real_interface(link) {
            match net::Responder::start(cfg, link, ended, shutdown).await {
                Ok(responder) => (Some(responder), String::new()),
                Err(reason) => {
                    tracing::warn!(ifname = %link.ifname, %reason, "no discovery on this link yet; trying again");
                    (None, reason)
                }
            }
        } else {
            tracing::warn!(ifname = %link.ifname, "no network interface behind this link; waiting for the start hint only");
            (None, String::new())
        };
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (link, ended, shutdown);
            tracing::debug!(
                "mDNS and the ctrl listener need Linux; waiting for the iAP2 start hint only"
            );
        }
        Self {
            trigger: TriggerMachine::from_config(cfg, mono_ms()),
            events,
            hint_closed: false,
            ready_closed: false,
            #[cfg(target_os = "linux")]
            responder,
            #[cfg(target_os = "linux")]
            cfg: cfg.clone(),
            #[cfg(target_os = "linux")]
            link: link.clone(),
            #[cfg(target_os = "linux")]
            reopen_at_ms: mono_ms().saturating_add(REOPEN_AFTER_MS),
            #[cfg(target_os = "linux")]
            trouble,
        }
    }

    /// Tries to open the network side when it is missing and the time has
    /// come. Returns when the next try is due.
    #[cfg(target_os = "linux")]
    async fn reopen(&mut self) -> Option<u64> {
        if self.responder.is_some() || !is_real_interface(&self.link) {
            return None;
        }
        if mono_ms() >= self.reopen_at_ms {
            self.reopen_at_ms = mono_ms().saturating_add(REOPEN_AFTER_MS);
            match net::Responder::reopen(&self.cfg, &self.link).await {
                Ok(responder) => {
                    self.responder = Some(responder);
                    return None;
                }
                Err(reason) if reason != self.trouble => {
                    tracing::warn!(%reason, "still no discovery on this link");
                    self.trouble = reason;
                }
                Err(_) => {}
            }
        }
        Some(self.reopen_at_ms)
    }

    #[cfg(not(target_os = "linux"))]
    async fn reopen(&mut self) -> Option<u64> {
        None
    }

    /// Says what we wait for, in the log and to the screen.
    fn report_waiting(&self, iap2_ready: bool) {
        let detail = format!(
            "waiting for the car: iAP2 {}, {}",
            if iap2_ready { "ready" } else { "not ready" },
            self.trigger.known()
        );
        tracing::info!("CarPlay not started yet; {detail}");
        self.events.publish(CoreEvent::Link(LinkStatus {
            phase: LinkPhase::NetworkUp,
            detail: Some(detail),
            attempt: 0,
        }));
    }

    /// Waits for a start trigger. `None` when the link ended or shutdown fired.
    pub(crate) async fn next_dial(
        &mut self,
        hint: &mut watch::Receiver<Option<CarPlayStartHint>>,
        ready: &mut watch::Receiver<Option<u64>>,
        ended: &mut watch::Receiver<bool>,
        shutdown: &mut Shutdown,
    ) -> Option<DialTarget> {
        let mut report_at = mono_ms().saturating_add(STATUS_EVERY_MS);
        loop {
            if *ended.borrow() || shutdown.is_triggered() {
                return None;
            }
            let reopen_at = self.reopen().await;
            let now = mono_ms();
            let ready_at = *ready.borrow_and_update();
            self.trigger.set_own_start(ready_at);
            let current = hint.borrow_and_update().clone();
            let target = match current {
                Some(value) => self.trigger.on_hint(value, now),
                None => {
                    self.trigger.clear_hint();
                    self.trigger.poll(now)
                }
            };
            if let Some(target) = target {
                if let Some(record) = &target.record {
                    tracing::info!(record = %record.describe(), "car AirPlay service");
                }
                tracing::info!(addr = %target.addr, port = target.port, source = ?target.source, "start trigger");
                return Some(target);
            }
            if now >= report_at {
                report_at = now.saturating_add(STATUS_EVERY_MS);
                self.report_waiting(ready_at.is_some());
            }
            let wake = [self.trigger.deadline_after(now), reopen_at]
                .into_iter()
                .flatten()
                .fold(report_at, u64::min);
            let (hint_closed, ready_closed) = (self.hint_closed, self.ready_closed);
            tokio::select! {
                () = shutdown.wait() => return None,
                changed = hint.changed(), if !hint_closed => {
                    if changed.is_err() {
                        self.hint_closed = true;
                    }
                }
                changed = ready.changed(), if !ready_closed => {
                    if changed.is_err() {
                        self.ready_closed = true;
                    }
                }
                changed = ended.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                }
                () = sleep_until_ms(wake) => {}
                () = Self::network_step(
                    #[cfg(target_os = "linux")]
                    self.responder.as_mut(),
                    &mut self.trigger,
                    true,
                ) => {}
            }
        }
    }

    /// Keeps answering queries and refusing invites while a dial or session
    /// runs. Never returns; the caller races it against the session.
    ///
    /// Announcements go on until `streaming` is set (spec 03 §3.2).
    pub(crate) async fn serve_during_session(&mut self, streaming: &std::sync::atomic::AtomicBool) {
        loop {
            let up = streaming.load(std::sync::atomic::Ordering::SeqCst);
            if up {
                self.trigger.session_up();
            }
            Self::network_step(
                #[cfg(target_os = "linux")]
                self.responder.as_mut(),
                &mut self.trigger,
                !up,
            )
            .await;
        }
    }

    /// What is known about the car, for the log.
    pub(crate) fn known(&self) -> String {
        self.trigger.known()
    }

    /// The dial failed or the session ended: back to advertising.
    pub(crate) fn back_to_advertising(&mut self) {
        self.trigger.back_to_advertising(mono_ms());
    }

    #[cfg(target_os = "linux")]
    async fn network_step(
        responder: Option<&mut net::Responder>,
        trigger: &mut TriggerMachine,
        announcing: bool,
    ) {
        match responder {
            Some(responder) => responder.step(trigger, announcing).await,
            None => std::future::pending().await,
        }
    }

    #[cfg(not(target_os = "linux"))]
    async fn network_step(_trigger: &mut TriggerMachine, _announcing: bool) {
        std::future::pending().await
    }
}

async fn sleep_until_ms(at: u64) {
    let wait = at.saturating_sub(mono_ms()).max(1);
    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
}

/// Linux I/O for discovery, bound to the car's network interface.
#[cfg(target_os = "linux")]
mod net {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use carlink_core::config::link::CarPlayConfig;
    use carlink_core::shutdown::Shutdown;
    use carlink_core::transport::NetLink;
    use socket2::{Domain, InterfaceIndexOrAddress, Protocol, Socket, Type};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UdpSocket};
    use tokio::sync::{mpsc, watch};
    use tokio::time::{Instant, timeout};

    use super::{
        AirPlayRecord, Announcement, CtrlOutcome, MDNS_PORT, TriggerMachine, airplay_query,
        echo_request, is_link_local, link_local_from_if_inet6, mac_text, netif_sysctls, on_packet,
        parse_ctrl_request,
    };

    const MDNS_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
    /// Every node on the link.
    const ALL_NODES: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    const MDNS_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
    /// Wait for the link-local address (spec 03 §2.2).
    const ADDRESS_WAIT: Duration = Duration::from_secs(10);
    const ADDRESS_POLL: Duration = Duration::from_millis(100);
    /// The first announcements, then the steady repeat (spec 03 §3.2).
    const ANNOUNCE_BURST: Duration = Duration::from_millis(250);
    const ANNOUNCE_REPEAT: Duration = Duration::from_millis(1500);
    /// Pause after a socket error, which may persist (no file descriptors
    /// left, the interface gone): the loop must not spin on it.
    const ERROR_PAUSE: Duration = Duration::from_millis(100);
    /// Longest wait for the peer of a ctrl connection, in each direction.
    const CTRL_WAIT: Duration = Duration::from_secs(2);

    /// Writes the §2.2 sysctls. Failures are logged: deploy-time configuration
    /// may already have done the work, or we may lack CAP_NET_ADMIN.
    async fn configure_netif(ifname: String) {
        let result = tokio::task::spawn_blocking(move || {
            for (path, value) in netif_sysctls(&ifname) {
                if let Err(error) = std::fs::write(&path, value) {
                    tracing::warn!(%path, %error, "could not write interface sysctl");
                }
            }
        })
        .await;
        if result.is_err() {
            tracing::warn!("interface sysctl task failed");
        }
    }

    /// Polls for a non-tentative `fe80::/10` address on `ifname`.
    async fn wait_link_local(
        ifname: &str,
        ended: &mut watch::Receiver<bool>,
        shutdown: &mut Shutdown,
    ) -> Option<Ipv6Addr> {
        let deadline = Instant::now() + ADDRESS_WAIT;
        loop {
            if let Some(addr) = link_local(ifname).await {
                return Some(addr);
            }
            if Instant::now() >= deadline || *ended.borrow() {
                return None;
            }
            tokio::select! {
                () = shutdown.wait() => return None,
                () = tokio::time::sleep(ADDRESS_POLL) => {}
            }
        }
    }

    fn mdns_v6(link: &NetLink) -> std::io::Result<UdpSocket> {
        let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.set_reuse_port(true)?;
        socket.set_only_v6(true)?;
        socket.bind_device(Some(link.ifname.as_bytes()))?;
        socket.bind(
            &SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, MDNS_PORT, 0, 0)).into(),
        )?;
        socket.join_multicast_v6(&MDNS_V6, link.ifindex)?;
        socket.set_multicast_if_v6(link.ifindex)?;
        socket.set_multicast_hops_v6(255)?;
        socket.set_unicast_hops_v6(255)?;
        socket.set_multicast_loop_v6(false)?;
        socket.set_nonblocking(true)?;
        UdpSocket::from_std(socket.into())
    }

    fn mdns_v4(link: &NetLink) -> std::io::Result<UdpSocket> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.set_reuse_port(true)?;
        socket.bind_device(Some(link.ifname.as_bytes()))?;
        socket.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT)).into())?;
        socket.join_multicast_v4_n(&MDNS_V4, &InterfaceIndexOrAddress::Index(link.ifindex))?;
        socket.set_multicast_ttl_v4(255)?;
        socket.set_ttl_v4(255)?;
        socket.set_multicast_loop_v4(false)?;
        socket.set_nonblocking(true)?;
        UdpSocket::from_std(socket.into())
    }

    /// The ctrl listener: dual stack, any free port, bound to the interface.
    fn ctrl_listener(link: &NetLink) -> std::io::Result<TcpListener> {
        let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
        socket.set_reuse_address(true)?;
        socket.set_only_v6(false)?;
        socket.bind_device(Some(link.ifname.as_bytes()))?;
        socket.bind(&SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).into())?;
        socket.listen(8)?;
        socket.set_nonblocking(true)?;
        TcpListener::from_std(socket.into())
    }

    /// An ICMPv6 socket for the search with a ping (spec 03 §2.3). The raw
    /// kind also hears what the car sends by itself, such as neighbour
    /// solicitations; without the right to it the plain ping kind has to do.
    fn ping_socket(link: &NetLink) -> std::io::Result<UdpSocket> {
        let open = |kind| Socket::new(Domain::IPV6, kind, Some(Protocol::ICMPV6));
        let socket = open(Type::RAW).or_else(|_| open(Type::DGRAM))?;
        socket.bind_device(Some(link.ifname.as_bytes()))?;
        socket.set_multicast_if_v6(link.ifindex)?;
        socket.set_multicast_loop_v6(false)?;
        socket.set_nonblocking(true)?;
        // Only sendto and recvfrom are used, which are the same for ICMP.
        UdpSocket::from_std(socket.into())
    }

    /// The first usable link-local address of `ifname`, if there is one now.
    async fn link_local(ifname: &str) -> Option<Ipv6Addr> {
        let text = tokio::fs::read_to_string("/proc/net/if_inet6").await.ok()?;
        link_local_from_if_inet6(&text, ifname)
    }

    /// The mDNS responder and the ctrl listener of one link.
    #[derive(Debug)]
    pub(super) struct Responder {
        v6: UdpSocket,
        v4: Option<UdpSocket>,
        ping: Option<UdpSocket>,
        ctrl: TcpListener,
        ifindex: u32,
        own: Ipv6Addr,
        host_name: String,
        announcement: Vec<u8>,
        announced: u32,
        next_announce: Instant,
        record: AirPlayRecord,
        record_logged: bool,
        /// The first send and the first receive error were logged.
        send_failed: AtomicBool,
        receive_failed: AtomicBool,
        invites_tx: mpsc::Sender<CtrlOutcome>,
        invites_rx: mpsc::Receiver<CtrlOutcome>,
    }

    impl Responder {
        /// Sets the interface up, waits for its address and opens the sockets.
        /// The error says why discovery is not running.
        pub(super) async fn start(
            cfg: &CarPlayConfig,
            link: &NetLink,
            ended: &mut watch::Receiver<bool>,
            shutdown: &mut Shutdown,
        ) -> Result<Self, String> {
            if cfg.configure_netif {
                configure_netif(link.ifname.clone()).await;
            }
            match wait_link_local(&link.ifname, ended, shutdown).await {
                Some(own) => Self::open(cfg, link, own),
                None => Err("the interface has no usable link-local address".into()),
            }
        }

        /// A later try: one look for the address, no waiting.
        pub(super) async fn reopen(cfg: &CarPlayConfig, link: &NetLink) -> Result<Self, String> {
            match link_local(&link.ifname).await {
                Some(own) => Self::open(cfg, link, own),
                None => Err("the interface has no usable link-local address".into()),
            }
        }

        fn open(cfg: &CarPlayConfig, link: &NetLink, own: Ipv6Addr) -> Result<Self, String> {
            let v6 = mdns_v6(link).map_err(|e| format!("cannot open the mDNS socket: {e}"))?;
            let v4 = match mdns_v4(link) {
                Ok(socket) => Some(socket),
                Err(error) => {
                    tracing::debug!(%error, "no IPv4 mDNS socket");
                    None
                }
            };
            let ping = match ping_socket(link) {
                Ok(socket) => Some(socket),
                Err(error) => {
                    tracing::info!(%error, "no ping socket; the car is only found when it speaks first");
                    None
                }
            };
            let ctrl =
                ctrl_listener(link).map_err(|e| format!("cannot open the ctrl listener: {e}"))?;
            let ctrl_port = ctrl.local_addr().map(|a| a.port()).unwrap_or(0);
            let announcement = Announcement {
                name: cfg.identity.name.clone(),
                ctrl_port,
                v6: own,
                v4: None,
                device_id: mac_text(&link.mac),
                source_version: cfg.identity.source_version.clone(),
                device_info_model: cfg.identity.device_info_model.clone(),
            };
            tracing::info!(%own, ctrl_port, ifname = %link.ifname, "advertising _carplay-ctrl._tcp");
            let (invites_tx, invites_rx) = mpsc::channel(8);
            Ok(Self {
                v6,
                v4,
                ping,
                ctrl,
                ifindex: link.ifindex,
                own,
                host_name: announcement.host_name(),
                announcement: announcement.encode(),
                announced: 0,
                next_announce: Instant::now(),
                record: AirPlayRecord::default(),
                record_logged: false,
                send_failed: AtomicBool::new(false),
                receive_failed: AtomicBool::new(false),
                invites_tx,
                invites_rx,
            })
        }

        async fn multicast(&self, bytes: &[u8]) {
            let to = SocketAddr::V6(SocketAddrV6::new(MDNS_V6, MDNS_PORT, 0, self.ifindex));
            if let Err(error) = self.v6.send_to(bytes, to).await {
                if self.send_failed.swap(true, Ordering::Relaxed) {
                    tracing::debug!(%error, "mDNS send failed");
                } else {
                    tracing::warn!(%error, "mDNS send failed; the car may not see us (said once)");
                }
            }
            if let Some(v4) = &self.v4 {
                let _ = v4
                    .send_to(bytes, SocketAddr::V4(SocketAddrV4::new(MDNS_V4, MDNS_PORT)))
                    .await;
            }
        }

        /// Asks every node on the link to answer: the only other one is the car.
        async fn ping_car(&self) {
            if let Some(ping) = &self.ping {
                let to = SocketAddr::V6(SocketAddrV6::new(ALL_NODES, 0, 0, self.ifindex));
                let seq = u16::try_from(self.announced % 0xFFFF).unwrap_or(0);
                if let Err(error) = ping.send_to(&echo_request(seq), to).await {
                    tracing::debug!(%error, "ping to the car failed");
                }
            }
        }

        async fn pause(&self, what: &str, error: &std::io::Error) {
            if self.receive_failed.swap(true, Ordering::Relaxed) {
                tracing::debug!(what, %error, "discovery socket error");
            } else {
                tracing::warn!(what, %error, "discovery socket error (said once)");
            }
            tokio::time::sleep(ERROR_PAUSE).await;
        }

        /// One datagram from the link.
        async fn on_datagram(
            &mut self,
            data: &[u8],
            from: SocketAddr,
            trigger: &mut TriggerMachine,
        ) {
            let answer = on_packet(
                data,
                from.ip(),
                self.own,
                &self.host_name,
                &mut self.record,
                trigger,
            );
            if !self.record_logged && self.record.port.is_some() {
                self.record_logged = true;
                tracing::info!(record = %self.record.describe(), "first contact: _airplay._tcp record");
            }
            // Last, because the caller may cancel this step at any await.
            if answer {
                self.multicast(&self.announcement).await;
            }
        }

        /// Handles one event: a datagram, a ctrl connection, an invite or the
        /// announce timer. The trigger machine is updated; the caller polls it.
        pub(super) async fn step(&mut self, trigger: &mut TriggerMachine, announcing: bool) {
            let mut buf6 = [0u8; 2048];
            let mut buf4 = [0u8; 2048];
            let mut buf_ping = [0u8; 256];
            tokio::select! {
                received = self.v6.recv_from(&mut buf6) => {
                    match received {
                        Ok((len, from)) => {
                            let data = buf6.get(..len).unwrap_or_default();
                            self.on_datagram(data, from, trigger).await;
                        }
                        Err(error) => self.pause("mDNS over IPv6", &error).await,
                    }
                }
                received = recv_optional(self.v4.as_ref(), &mut buf4) => {
                    match received {
                        Ok((len, from)) => {
                            let data = buf4.get(..len).unwrap_or_default();
                            self.on_datagram(data, from, trigger).await;
                        }
                        Err(error) => self.pause("mDNS over IPv4", &error).await,
                    }
                }
                received = recv_optional(self.ping.as_ref(), &mut buf_ping) => match received {
                    // Who sent it is all that counts.
                    Ok((_, from)) => {
                        if let IpAddr::V6(v6) = from.ip()
                            && is_link_local(&v6)
                            && v6 != self.own
                        {
                            trigger.note_neighbour(from.ip());
                        }
                    }
                    Err(error) => self.pause("ping", &error).await,
                },
                accepted = self.ctrl.accept() => match accepted {
                    Err(error) => self.pause("ctrl listener", &error).await,
                    Ok((mut stream, peer)) => {
                        let tx = self.invites_tx.clone();
                        tokio::spawn(async move {
                            let mut head = Vec::with_capacity(512);
                            let mut chunk = [0u8; 512];
                            let read = timeout(CTRL_WAIT, async {
                                while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 4096 {
                                    match stream.read(&mut chunk).await {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                                    }
                                }
                            })
                            .await;
                            let outcome = match read {
                                Ok(()) => parse_ctrl_request(&head),
                                Err(_) => CtrlOutcome::NotFound,
                            };
                            let _ = timeout(CTRL_WAIT, async {
                                stream.write_all(outcome.reply()).await?;
                                stream.shutdown().await
                            })
                            .await;
                            tracing::info!(%peer, ?outcome, "ctrl request");
                            let _ = tx.send(outcome).await;
                        });
                    }
                },
                outcome = self.invites_rx.recv() => {
                    if let Some(CtrlOutcome::Invite(mac)) = outcome {
                        tracing::info!(car = %mac_text(&mac), "connect invite from the car");
                        trigger.note_invite();
                    }
                }
                () = tokio::time::sleep_until(self.next_announce), if announcing => {
                    self.multicast(&self.announcement).await;
                    if self.record.port.is_none() {
                        self.multicast(&airplay_query()).await;
                    }
                    if trigger.needs_address() && self.announced % 2 == 1 {
                        self.ping_car().await;
                    }
                    self.announced = self.announced.saturating_add(1);
                    let gap = if self.announced < 3 { ANNOUNCE_BURST } else { ANNOUNCE_REPEAT };
                    self.next_announce = Instant::now() + gap;
                }
            }
        }
    }

    async fn recv_optional(
        socket: Option<&UdpSocket>,
        buf: &mut [u8],
    ) -> std::io::Result<(usize, SocketAddr)> {
        match socket {
            Some(socket) => socket.recv_from(buf).await,
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announcement(v4: Option<Ipv4Addr>) -> Announcement {
        Announcement {
            name: "iPhone".into(),
            ctrl_port: 7100,
            v6: "fe80::1234:56ff:fe78:9abc".parse().expect("addr"),
            v4,
            device_id: "02:00:00:00:00:01".into(),
            source_version: "566.25.21".into(),
            device_info_model: "D84AP".into(),
        }
    }

    #[test]
    fn device_id_decimal_and_mac_known_answer() {
        let mac = mac_from_device_id("963347909223").expect("parses");
        assert_eq!(mac, [0x00, 0xE0, 0x4C, 0x02, 0x8A, 0x67]);
        assert_eq!(mac_text(&mac).to_uppercase(), "00:E0:4C:02:8A:67");
        assert_eq!(mac_text(&mac), "00:e0:4c:02:8a:67");
        assert_eq!(device_id_from_mac(&mac), 963_347_909_223);
        assert!(mac_from_device_id("281474976710656").is_none(), "49 bits");
        assert!(mac_from_device_id("00:E0").is_none());
    }

    #[test]
    fn ctrl_request_parser() {
        let ok = b"GET /ctrl-int/1/connect HTTP/1.1\r\nHost: iPhone.local\r\nAirPlay-Receiver-Device-ID: 963347909223\r\n\r\n";
        let outcome = parse_ctrl_request(ok);
        assert_eq!(
            outcome,
            CtrlOutcome::Invite([0x00, 0xE0, 0x4C, 0x02, 0x8A, 0x67])
        );
        assert_eq!(outcome.reply(), b"HTTP/1.1 200 OK\r\n\r\n");
        // Header names are case-insensitive.
        let lower = b"GET /ctrl-int/1/connect HTTP/1.1\r\nairplay-receiver-device-id: 1\r\n\r\n";
        assert_eq!(
            parse_ctrl_request(lower),
            CtrlOutcome::Invite([0, 0, 0, 0, 0, 1])
        );
        // Missing header: 404.
        let missing = b"GET /ctrl-int/1/connect HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(parse_ctrl_request(missing), CtrlOutcome::NotFound);
        assert_eq!(
            CtrlOutcome::NotFound.reply(),
            b"HTTP/1.1 404 Not Found\r\n\r\n"
        );
        // Unreadable value: 200 but no invite.
        let bad = b"GET /ctrl-int/1/connect HTTP/1.1\r\nAirPlay-Receiver-Device-ID: abc\r\n\r\n";
        assert_eq!(parse_ctrl_request(bad), CtrlOutcome::OkWithoutInvite);
        assert_eq!(
            CtrlOutcome::OkWithoutInvite.reply(),
            b"HTTP/1.1 200 OK\r\n\r\n"
        );
        // Any other path or method: 404.
        for other in [
            &b"GET / HTTP/1.1\r\nAirPlay-Receiver-Device-ID: 1\r\n\r\n"[..],
            b"POST /ctrl-int/1/connect HTTP/1.1\r\nAirPlay-Receiver-Device-ID: 1\r\n\r\n",
            b"GET /ctrl-int/1/disconnect HTTP/1.1\r\nAirPlay-Receiver-Device-ID: 1\r\n\r\n",
            b"",
            b"\xff\xfe garbage",
        ] {
            assert_eq!(parse_ctrl_request(other), CtrlOutcome::NotFound);
        }
    }

    #[test]
    fn features_low_word_first() {
        assert_eq!(parse_features("0x5A7FFFF7,0x1E"), Some(0x1E_5A7F_FFF7));
        assert_eq!(
            parse_features("0x4A7FCA00,0xBC354BD0"),
            Some(0xBC35_4BD0_4A7F_CA00)
        );
        assert_eq!(parse_features("0x20"), Some(0x20));
        assert_eq!(parse_features("5A7FFFF7, 0x1e"), Some(0x1E_5A7F_FFF7));
        assert_eq!(parse_features(""), None);
        assert_eq!(parse_features("0xZZ,0x1"), None);
        assert_eq!(parse_features("0x1,nope"), None);
    }

    #[test]
    fn announcement_header_and_records() {
        let wire = announcement(None).encode();
        // ID 0, flags 0x8400, no question, 7 answers, no authority, 3 additionals.
        assert_eq!(&wire[..12], &[0, 0, 0x84, 0x00, 0, 0, 0, 7, 0, 0, 0, 3]);
        let msg = parse_message(&wire).expect("our own message parses");
        assert!(msg.is_response());
        assert!(msg.questions.is_empty());
        assert_eq!(msg.records.len(), 10);

        let instance = "iphone._carplay-ctrl._tcp.local";
        let srv = &msg.records[0];
        assert_eq!(srv.name, instance);
        assert_eq!(
            srv.data,
            RData::Srv {
                port: 7100,
                target: "iphone.local".into()
            }
        );
        assert_eq!(msg.records[1].name, "iphone.local");
        assert_eq!(
            msg.records[1].data,
            RData::Aaaa("fe80::1234:56ff:fe78:9abc".parse().expect("addr"))
        );
        // Reverse PTR: 32 nibbles, lowest first.
        let reverse = &msg.records[2];
        assert_eq!(
            reverse.name,
            "c.b.a.9.8.7.e.f.f.f.6.5.4.3.2.1.0.0.0.0.0.0.0.0.0.0.0.0.0.8.e.f.ip6.arpa"
        );
        assert_eq!(reverse.data, RData::Ptr("iphone.local".into()));
        assert_eq!(msg.records[3].name, instance);
        assert_eq!(
            msg.records[3].data,
            RData::Txt(vec![
                "id=02:00:00:00:00:01".into(),
                "srcvers=566.25.21".into()
            ])
        );
        assert_eq!(msg.records[4].name, "_carplay-ctrl._tcp.local");
        assert_eq!(msg.records[4].data, RData::Ptr(instance.into()));
        assert_eq!(msg.records[5].name, "_services._dns-sd._udp.local");
        assert_eq!(
            msg.records[5].data,
            RData::Ptr("_carplay-ctrl._tcp.local".into())
        );
        assert_eq!(msg.records[6].name, "iphone._device-info._tcp.local");
        assert_eq!(msg.records[6].data, RData::Txt(vec!["model=D84AP".into()]));
        for nsec in &msg.records[7..] {
            assert_eq!(nsec.rtype, 47);
        }
    }

    /// Finds a record by walking the uncompressed wire form: returns
    /// `(class, ttl, rdata)` of record number `index` (0-based).
    fn raw_record(wire: &[u8], index: usize) -> (u16, u32, Vec<u8>) {
        let mut at = 12usize;
        for i in 0.. {
            while wire[at] != 0 {
                at += 1 + usize::from(wire[at]);
            }
            at += 1;
            let class = u16::from_be_bytes([wire[at + 2], wire[at + 3]]);
            let ttl = u32::from_be_bytes([wire[at + 4], wire[at + 5], wire[at + 6], wire[at + 7]]);
            let len = usize::from(u16::from_be_bytes([wire[at + 8], wire[at + 9]]));
            let rdata = wire[at + 10..at + 10 + len].to_vec();
            at += 10 + len;
            if i == index {
                return (class, ttl, rdata);
            }
        }
        unreachable!("loop returns")
    }

    #[test]
    fn announcement_ttl_cache_flush_and_nsec_bitmaps() {
        let wire = announcement(Some(Ipv4Addr::new(192, 168, 50, 2))).encode();
        assert_eq!(&wire[6..8], &[0, 8], "eight answers with IPv4");
        // Unique records carry the cache-flush bit, shared PTRs do not; TTL 4500.
        let flush = [
            true, true, true, true, true, false, false, false, true, true, true,
        ];
        for (index, expect) in flush.iter().enumerate() {
            let (class, ttl, _) = raw_record(&wire, index);
            assert_eq!(ttl, 4500, "record {index}");
            assert_eq!(class & 0x8000 != 0, *expect, "record {index}");
            assert_eq!(class & 0x7FFF, 1, "record {index}");
        }
        // A record.
        assert_eq!(raw_record(&wire, 2).2, vec![192, 168, 50, 2]);
        // SRV rdata: priority 0, weight 0, port 7100, then the target.
        let srv = raw_record(&wire, 0).2;
        assert_eq!(&srv[..6], &[0, 0, 0, 0, 0x1B, 0xBC]);
        assert_eq!(&srv[6..], b"\x06iPhone\x05local\x00");
        // NSEC bitmaps (window 0): instance {TXT 16, SRV 33}, host {A 1, AAAA 28}, reverse {PTR 12}.
        let instance = raw_record(&wire, 8).2;
        assert_eq!(
            &instance[instance.len() - 7..],
            &[0, 5, 0x00, 0x00, 0x80, 0x00, 0x40]
        );
        let host = raw_record(&wire, 9).2;
        assert_eq!(&host[host.len() - 6..], &[0, 4, 0x40, 0x00, 0x00, 0x08]);
        let reverse = raw_record(&wire, 10).2;
        assert_eq!(&reverse[reverse.len() - 4..], &[0, 2, 0x00, 0x08]);
        // Without IPv4 the host bitmap lists AAAA only.
        let wire = announcement(None).encode();
        let host = raw_record(&wire, 8).2;
        assert_eq!(&host[host.len() - 6..], &[0, 4, 0x00, 0x00, 0x00, 0x08]);
    }

    /// The car's answer, built with name compression as real responders do.
    fn car_response(features: Option<&str>) -> Vec<u8> {
        let mut out = vec![0, 0, 0x84, 0x00, 0, 0, 0, 4, 0, 0, 0, 0];
        // 12: "_airplay._tcp.local" PTR -> "CarPlay" + pointer to 12.
        let service_at = out.len() as u8;
        push_name(&mut out, &["_airplay", "_tcp", "local"]);
        out.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0x11, 0x94]);
        let instance_at = out.len() + 2;
        out.extend_from_slice(&[0, 10, 7]);
        out.extend_from_slice(b"CarPlay");
        out.extend_from_slice(&[0xC0, service_at]);
        // SRV at the instance name (pointer), target "sync.local".
        out.extend_from_slice(&[0xC0, instance_at as u8, 0, 33, 0x80, 1, 0, 0, 0x11, 0x94]);
        let target = b"\x04sync\x05local\x00";
        out.extend_from_slice(&((6 + target.len()) as u16).to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 0, 0x1B, 0x58]);
        let target_at = out.len();
        out.extend_from_slice(target);
        // TXT at the instance name.
        let mut txt = Vec::new();
        let mut entries = vec![
            "srcvers=320.17.3".to_owned(),
            "deviceid=00:E0:4C:02:8A:67".to_owned(),
            "pi=0A1B2C3D-0000-1111-2222-333344445555".to_owned(),
        ];
        if let Some(f) = features {
            entries.push(format!("features={f}"));
        }
        for entry in &entries {
            txt.push(entry.len() as u8);
            txt.extend_from_slice(entry.as_bytes());
        }
        out.extend_from_slice(&[0xC0, instance_at as u8, 0, 16, 0x80, 1, 0, 0, 0x11, 0x94]);
        out.extend_from_slice(&(txt.len() as u16).to_be_bytes());
        out.extend_from_slice(&txt);
        // AAAA at the target.
        out.extend_from_slice(&[
            0xC0,
            target_at as u8,
            0,
            28,
            0x80,
            1,
            0,
            0,
            0x11,
            0x94,
            0,
            16,
        ]);
        let addr: Ipv6Addr = "fe80::2e0:4cff:fe02:8a67".parse().expect("addr");
        out.extend_from_slice(&addr.octets());
        out
    }

    #[test]
    fn airplay_record_from_a_compressed_response() {
        let msg = parse_message(&car_response(Some("0x4A7FCA00,0xBC354BF0"))).expect("parse");
        let mut record = AirPlayRecord::default();
        assert!(record.merge(&msg, None));
        assert_eq!(
            record.instance.as_deref(),
            Some("carplay._airplay._tcp.local")
        );
        assert_eq!(record.port, Some(7000));
        assert_eq!(
            record.address(),
            Some("fe80::2e0:4cff:fe02:8a67".parse().expect("addr"))
        );
        assert_eq!(
            record.txt.get("srcvers").map(String::as_str),
            Some("320.17.3")
        );
        assert_eq!(record.features, Some(0xBC35_4BF0_4A7F_CA00));
        assert_eq!(record.car_initiates(), Some(true), "bit 37 set");
        assert_eq!(
            record.car_id(),
            Some("0A1B2C3D-0000-1111-2222-333344445555")
        );
        assert!(record.describe().contains("port=7000"));

        // Missing or malformed features are tolerated.
        for features in [None, Some("garbage")] {
            let msg = parse_message(&car_response(features)).expect("parse");
            let mut record = AirPlayRecord::default();
            assert!(record.merge(&msg, None));
            assert_eq!(record.features, None);
            assert_eq!(record.car_initiates(), None);
            assert_eq!(record.port, Some(7000));
        }
        // A response about something else changes nothing.
        let other = parse_message(&announcement(None).encode()).expect("parse");
        let mut record = AirPlayRecord::default();
        assert!(!record.merge(&other, None));
        assert_eq!(record, AirPlayRecord::default());
    }

    #[test]
    fn source_address_fills_a_missing_aaaa_and_ipv6_wins() {
        let mut wire = car_response(None);
        // Drop the AAAA record: 4 answers become 3, cut the last 28 bytes.
        wire[7] = 3;
        let cut = wire.len() - 28;
        wire.truncate(cut);
        let msg = parse_message(&wire).expect("parse");
        let mut record = AirPlayRecord::default();
        let from: IpAddr = "fe80::1".parse().expect("addr");
        assert!(record.merge(&msg, Some(from)));
        assert_eq!(record.address(), Some(from));
        record.v4 = Some(Ipv4Addr::new(192, 168, 1, 1));
        assert!(record.address().is_some_and(|a| a.is_ipv6()));
    }

    #[test]
    fn malformed_messages_are_refused_without_panic() {
        assert!(parse_message(&[]).is_none());
        assert!(parse_message(&[0; 11]).is_none());
        // A compression loop.
        let looped = [0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xC0, 12, 0, 12, 0, 1];
        assert!(parse_message(&looped).is_none());
        // Counts larger than the data.
        let short = [0, 0, 0x84, 0, 0, 0, 0, 9, 0, 0, 0, 0];
        assert!(parse_message(&short).is_none());
        let good = car_response(None);
        for cut in 0..good.len() {
            let _ = parse_message(&good[..cut]);
        }
    }

    #[test]
    fn queries_for_our_service_or_host_are_answered() {
        let mut query = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        push_name(&mut query, &["_carplay-ctrl", "_tcp", "local"]);
        query.extend_from_slice(&[0, 12, 0x80, 1]);
        let msg = parse_message(&query).expect("parse");
        assert!(wants_our_answer(&msg, "iphone.local"));
        let mut host = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        push_name(&mut host, &["iPhone", "local"]);
        host.extend_from_slice(&[0, 28, 0, 1]);
        assert!(wants_our_answer(
            &parse_message(&host).expect("parse"),
            "iPhone.local"
        ));
        let ours = parse_message(&airplay_query()).expect("parse");
        assert_eq!(ours.questions[0].name, "_airplay._tcp.local");
        assert_eq!(ours.questions[0].qtype, 12);
        assert!(!wants_our_answer(&ours, "iphone.local"));
        // Responses are never answered.
        let response = parse_message(&announcement(None).encode()).expect("parse");
        assert!(!wants_our_answer(&response, "iphone.local"));
    }

    fn record(features: Option<u64>) -> AirPlayRecord {
        AirPlayRecord {
            port: Some(7000),
            v6: Some("fe80::2".parse().expect("addr")),
            features,
            ..AirPlayRecord::default()
        }
    }

    fn hint() -> CarPlayStartHint {
        CarPlayStartHint {
            addresses: vec!["192.168.1.1".into(), "fe80::9".into()],
            port: Some(7001),
            device_id: Some("CAR".into()),
            ..CarPlayStartHint::default()
        }
    }

    /// What the Linux responder does with datagrams and invites, without its
    /// sockets: the target must come out of the poll that follows.
    #[test]
    fn what_the_responder_hears_reaches_the_next_poll() {
        const HOST: &str = "iphone.local";
        let own: Ipv6Addr = "fe80::1".parse().expect("addr");
        let car: IpAddr = "fe80::2e0:4cff:fe02:8a67".parse().expect("addr");
        let start = || {
            (
                AirPlayRecord::default(),
                TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 0),
            )
        };

        // Bit 37 set: the car invites us. No iAP2 hint is involved.
        let (mut record, mut t) = start();
        let heard = car_response(Some("0x4A7FCA00,0xBC354BF0"));
        assert!(!on_packet(&heard, car, own, HOST, &mut record, &mut t));
        assert_eq!(t.poll(10), None, "the car will invite us");
        t.note_invite();
        assert!(!t.busy(), "noting alone dials nothing");
        let target = t.poll(20).expect("the invite leads to a dial");
        assert_eq!((target.addr, target.port), (car, 7000));
        assert_eq!(target.source, DialSource::Invite);

        // Bit 37 clear: we invite ourselves as soon as the record is seen.
        let (mut record, mut t) = start();
        let heard = car_response(Some("0x4A7FCA00,0x0"));
        on_packet(&heard, car, own, HOST, &mut record, &mut t);
        assert!(!t.busy(), "hearing the record alone dials nothing");
        assert_eq!(t.poll(10).map(|t| t.source), Some(DialSource::SelfInvite));

        // A query is answered, and its sender is the fallback target even when
        // it is first heard after the deadline.
        let (mut record, mut t) = start();
        let mut query = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        push_name(&mut query, &["_carplay-ctrl", "_tcp", "local"]);
        query.extend_from_slice(&[0, 12, 0, 1]);
        assert_eq!(t.poll(4_000), None);
        assert!(on_packet(&query, car, own, HOST, &mut record, &mut t));
        let target = t.poll(4_010).expect("fallback dial");
        assert_eq!(
            (target.addr, target.source),
            (car, DialSource::LegacyFallback)
        );

        // Our own packets say nothing about the car.
        let (mut record, mut t) = start();
        let us = IpAddr::V6(own);
        assert!(!on_packet(&query, us, own, HOST, &mut record, &mut t));
        assert_eq!(t.poll(10_000), None);
    }

    #[test]
    fn address_choice_prefers_link_local_ipv6() {
        let pick =
            |list: &[&str]| pick_address(&list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert_eq!(
            pick(&["192.168.1.1", "2001:db8::1", "fe80::9"]),
            "fe80::9".parse().ok()
        );
        assert_eq!(
            pick(&["192.168.1.1", "2001:db8::1"]),
            "2001:db8::1".parse().ok()
        );
        assert_eq!(pick(&["192.168.1.1"]), "192.168.1.1".parse().ok());
        assert_eq!(pick(&["fe80::9%usb0"]), "fe80::9".parse().ok());
        assert_eq!(pick(&["nonsense"]), None);
    }

    #[test]
    fn hint_dials_with_its_own_address_and_port() {
        let mut t = TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 0);
        let target = t.on_hint(hint(), 10).expect("dial");
        assert_eq!(target.addr, "fe80::9".parse::<IpAddr>().expect("addr"));
        assert_eq!(target.port, 7001);
        assert_eq!(target.source, DialSource::Iap2Hint);
        assert_eq!(target.car_id.as_deref(), Some("CAR"));
        // Never two dials at once.
        assert!(t.busy());
        assert!(t.on_hint(hint(), 20).is_none());
        assert!(t.on_invite(30).is_none());
        assert!(t.poll(60_000).is_none());
        assert_eq!(t.deadline_after(30), None);
    }

    #[test]
    fn hint_without_address_uses_mdns_then_the_neighbour() {
        let bare = CarPlayStartHint {
            port: None,
            ..CarPlayStartHint::default()
        };
        let mut t = TriggerMachine::new(StartTrigger::Iap2, 3_000, 7000, 0);
        assert!(t.on_hint(bare.clone(), 0).is_none(), "no address yet");
        let target = t
            .on_neighbour("fe80::5".parse().expect("addr"), 5)
            .expect("dial");
        assert_eq!((target.port, target.source), (7000, DialSource::Iap2Hint));
        let mut t = TriggerMachine::new(StartTrigger::Iap2, 3_000, 7000, 0);
        t.note_neighbour("fe80::5".parse().expect("addr"));
        t.note_record(record(Some(1 << 37)));
        let target = t.on_hint(bare, 1).expect("dial");
        assert_eq!(
            target.addr,
            "fe80::2".parse::<IpAddr>().expect("addr"),
            "mDNS before neighbour"
        );
        assert_eq!(target.port, 7000);
    }

    #[test]
    fn invite_waits_for_the_record() {
        let mut t = TriggerMachine::new(StartTrigger::Invite, 3_000, 7000, 0);
        assert!(t.on_invite(100).is_none(), "cache empty: wait");
        let target = t.on_record(record(Some(1 << 37)), 200).expect("dial");
        assert_eq!(target.source, DialSource::Invite);
        assert_eq!(target.port, 7000);
        // Invite mode has no timer and ignores hints.
        let mut t = TriggerMachine::new(StartTrigger::Invite, 3_000, 7000, 0);
        assert!(t.on_hint(hint(), 0).is_none());
        assert!(t.on_record(record(Some(0)), 0).is_none());
        assert!(t.poll(60_000).is_none());
        assert_eq!(t.deadline_after(0), None);
    }

    #[test]
    fn self_invite_only_when_bit_37_is_clear() {
        let mut t = TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 0);
        assert!(
            t.on_record(record(Some(1 << 37)), 10).is_none(),
            "the car will invite us"
        );
        assert!(
            t.on_record(record(None), 20).is_none(),
            "unknown features: wait"
        );
        let target = t.on_record(record(Some(1 << 38)), 30).expect("dial");
        assert_eq!(target.source, DialSource::SelfInvite);
        // Once: after a failure the same record does not dial again at once.
        t.back_to_advertising(100);
        assert!(t.on_record(record(Some(1 << 38)), 110).is_none());
        // The timer does, self_start_after_ms after returning to advertising.
        assert_eq!(t.deadline_after(110), Some(3_100));
        assert!(t.poll(3_099).is_none());
        let again = t.poll(3_100).expect("fallback dial");
        assert_eq!(again.source, DialSource::LegacyFallback);
        assert_eq!(again.port, 7000);
    }

    #[test]
    fn self_start_mode_dials_as_soon_as_the_service_is_seen() {
        let mut t = TriggerMachine::new(StartTrigger::SelfStart, 3_000, 7000, 0);
        assert!(
            t.on_hint(hint(), 0).is_none(),
            "hints are not a trigger in this mode"
        );
        let target = t.on_record(record(Some(1 << 37)), 5).expect("dial");
        assert_eq!(target.source, DialSource::SelfInvite);
    }

    #[test]
    fn legacy_fallback_after_the_timer_with_a_known_address() {
        let mut t = TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 1_000);
        assert_eq!(t.deadline_after(1_000), Some(4_000));
        assert!(t.poll(4_000).is_none(), "no address known: nothing to dial");
        assert_eq!(
            t.deadline_after(4_000),
            None,
            "a passed deadline does not spin"
        );
        // The address arrives later: the dial follows at once.
        let target = t
            .on_neighbour("fe80::7".parse().expect("addr"), 4_500)
            .expect("dial");
        assert_eq!(target.source, DialSource::LegacyFallback);
        assert_eq!(target.port, 7000);
        assert_eq!(target.addr, "fe80::7".parse::<IpAddr>().expect("addr"));
        // Iap2 mode never falls back.
        let mut t = TriggerMachine::new(StartTrigger::Iap2, 3_000, 7000, 0);
        t.note_neighbour("fe80::7".parse().expect("addr"));
        assert!(t.poll(10_000).is_none());
    }

    #[test]
    fn invites_are_dropped_while_streaming_and_accepted_again_after() {
        let mut t = TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 0);
        t.note_record(record(Some(1 << 37)));
        assert!(t.on_invite(1).is_some());
        t.session_up();
        assert!(t.on_invite(2).is_none());
        assert!(t.on_record(record(Some(1 << 37)), 3).is_none());
        t.back_to_advertising(10);
        // The dropped invite is not remembered.
        assert!(t.poll(11).is_none());
        assert_eq!(t.on_invite(12).map(|d| d.source), Some(DialSource::Invite));
    }

    #[test]
    fn an_invite_during_a_dial_counts_when_the_dial_fails() {
        let mut t = TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 0);
        t.note_record(record(Some(1 << 37)));
        assert!(t.on_invite(1).is_some());
        assert!(t.on_invite(2).is_none(), "never two dials at once");
        t.back_to_advertising(10);
        assert_eq!(t.poll(11).map(|d| d.source), Some(DialSource::Invite));
        t.back_to_advertising(20);
        assert!(t.poll(21).is_none(), "each invite counts once");
    }

    #[test]
    fn we_start_by_ourselves_only_once_iap2_is_ready() {
        let mut t = TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 0);
        t.set_own_start(None);
        t.note_neighbour("fe80::7".parse().expect("addr"));
        assert!(t.on_record(record(Some(0)), 10).is_none());
        assert!(t.poll(60_000).is_none());
        assert_eq!(t.deadline_after(10), None);
        // Ready: the record counts at once, the timer starts now.
        t.set_own_start(Some(60_000));
        assert_eq!(t.deadline_after(60_001), Some(63_000));
        assert_eq!(
            t.poll(60_001).map(|d| d.source),
            Some(DialSource::SelfInvite)
        );

        // What the car itself asks for does not wait for that.
        let mut t = TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 0);
        t.set_own_start(None);
        assert!(t.on_hint(hint(), 5).is_some());
    }

    #[test]
    fn a_hint_taken_back_no_longer_counts() {
        let mut t = TriggerMachine::new(StartTrigger::Auto, 3_000, 7000, 0);
        assert!(t.on_hint(hint(), 1).is_some());
        t.back_to_advertising(10);
        t.clear_hint();
        assert!(t.poll(11).is_none());
        assert!(t.needs_address());
        assert!(t.known().contains("car address unknown"), "{}", t.known());
    }

    #[test]
    fn echo_request_carries_type_and_sequence() {
        let ping = echo_request(0x0102);
        assert_eq!(ping[..4], [128, 0, 0, 0]);
        assert_eq!(ping[6..8], [1, 2]);
    }

    #[test]
    fn sysctl_list_and_if_inet6_parser() {
        let list = netif_sysctls("usb0");
        assert_eq!(list.len(), 10);
        assert!(list.contains(&("/proc/sys/net/ipv6/conf/usb0/accept_dad".to_owned(), "0")));
        assert!(list.contains(&(
            "/proc/sys/net/ipv6/conf/usb0/optimistic_dad".to_owned(),
            "1"
        )));
        assert!(list.contains(&(
            "/proc/sys/net/ipv6/neigh/usb0/retrans_time_ms".to_owned(),
            "100"
        )));
        assert!(list.contains(&(
            "/proc/sys/net/ipv6/neigh/usb0/mcast_solicit".to_owned(),
            "100"
        )));
        let text = "00000000000000000000000000000001 01 80 10 80       lo\n\
                    fe80000000000000123456fffe789abc 05 40 20 c0     usb0\n\
                    fe800000000000000000000000000002 06 40 20 80    wlan0\n\
                    fe80000000000000123456fffe789abd 05 40 20 80     usb0\n";
        assert_eq!(
            link_local_from_if_inet6(text, "usb0"),
            "fe80::1234:56ff:fe78:9abd".parse().ok(),
            "the tentative address (flag 0x40) is skipped"
        );
        assert_eq!(link_local_from_if_inet6(text, "eth9"), None);
        assert_eq!(link_local_from_if_inet6("garbage line\n", "usb0"), None);
    }

    #[test]
    fn a_simulated_link_has_no_interface() {
        let mut link = NetLink {
            ifname: "sim0".into(),
            ifindex: 0,
            mac: [2, 0, 0, 0, 0, 1],
        };
        assert!(!is_real_interface(&link));
        link.ifindex = 3;
        assert!(is_real_interface(&link));
    }
}
